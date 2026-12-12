//! 监视导出目录，把改动推送给服务器（学 SMB lease / NFSv4 delegation：有人改了就通知，而不是让对方每秒来问）。
//!
//! 每次连上服务器都新开一个监视：
//! 1. 先把整棵目录树（被忽略的目录不往下走）的名字和属性按目录发过去（`Notice::Dir`），最后一个 `MirrorDone`；
//! 2. 之后本地有改动，攒 30 毫秒、去重，读出最新属性发 `Notice::Changed`；新出现的目录再发它的整棵子树。
//!
//! 服务器收到 `MirrorDone` 之后才把缓存放心地留几十秒；监视出问题（事件丢失、监视数超限、目录树太大）就发 `Lost`，
//! 服务器退回“只信任 1 秒”，和没有这个功能时一样。
//!
//! Linux（inotify）逐个目录监视，被忽略的目录（node_modules、target……）不监视，省掉大量监视名额；
//! macOS（FSEvents）、Windows（ReadDirectoryChangesW）本身就能监视整棵树，只在收到事件后按规则过滤。
//! 先建监视再读目录：读之后的改动一定会有事件，不会漏。

use crate::Provider;
use notify::{RecursiveMode, Watcher};
use rfs_proto::{IgnoreRules, Notice, MIRROR_DIR_MAX, MIRROR_MAX_ENTRIES};
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// 收到第一个事件后再等多久，把一批改动合在一起发。
const DEBOUNCE: Duration = Duration::from_millis(30);
/// 一帧 `Changed` 最多带多少项。
const CHANGED_CHUNK: usize = 2000;

/// inotify 只能逐个目录监视；其他平台的监视本身覆盖整棵树。
const PER_DIR: bool = cfg!(target_os = "linux");

/// 本地时间（纳秒，和文件修改时间同一个时钟）。属性是在这之前读的，所以“修改时间离它不到 2 秒”判断得偏保守。
fn now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

fn join(parent: &str, name: &str) -> String {
    if parent == "/" {
        format!("/{name}")
    } else {
        format!("{parent}/{name}")
    }
}

fn parent_of(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) | None => "/",
        Some(i) => &path[..i],
    }
}

/// 开始监视。返回的通道里依次是要发给服务器的推送；通道被丢弃（连接断了）后，监视线程会自己退出。
pub fn start(p: Arc<RwLock<Provider>>, ignore: IgnoreRules) -> mpsc::Receiver<Notice> {
    let (tx, rx) = mpsc::channel(64);
    std::thread::Builder::new()
        .name("rfs-watch".into())
        .spawn(move || {
            let mut w = match W::new(p, ignore, tx.clone()) {
                Ok(w) => w,
                Err(e) => {
                    warn!("无法监视项目目录（{e}）；服务器会照旧每秒重新确认文件属性");
                    let _ = tx.blocking_send(Notice::Lost { reason: format!("无法监视项目目录：{e}") });
                    return;
                }
            };
            if let Err(why) = w.run() {
                warn!("停止推送改动：{why}；服务器会照旧每秒重新确认文件属性");
                let _ = tx.blocking_send(Notice::Lost { reason: why });
            }
        })
        .expect("启动监视线程");
    rx
}

struct W {
    p: Arc<RwLock<Provider>>,
    root: PathBuf,
    ignore: IgnoreRules,
    tx: mpsc::Sender<Notice>,
    watcher: notify::RecommendedWatcher,
    events: std::sync::mpsc::Receiver<notify::Result<notify::Event>>,
    /// 已经在监视的目录（相对路径；只在逐个目录监视时用）。
    watched: HashSet<String>,
    /// 镜像里一共发了多少项。
    total: u64,
}

/// 停止推送的原因（会告诉服务器）。
type Stop = String;

impl W {
    fn new(p: Arc<RwLock<Provider>>, ignore: IgnoreRules, tx: mpsc::Sender<Notice>) -> notify::Result<Self> {
        let root = p.read().unwrap_or_else(|e| e.into_inner()).root.clone();
        let (etx, events) = std::sync::mpsc::channel();
        let mut watcher = notify::recommended_watcher(etx)?;
        if !PER_DIR {
            watcher.watch(&root, RecursiveMode::Recursive)?;
        }
        Ok(Self { p, root, ignore, tx, watcher, events, watched: HashSet::new(), total: 0 })
    }

    fn send(&self, n: Notice) -> Result<(), Stop> {
        // 连接断了（接收端被丢弃）：安静地结束，不算出错
        self.tx.blocking_send(n).map_err(|_| String::new())
    }

    fn run(&mut self) -> Result<(), Stop> {
        let t0 = Instant::now();
        match self.walk("/".to_string()) {
            Ok(()) => {}
            Err(e) if e.is_empty() => return Ok(()),
            Err(e) => return Err(e),
        }
        let dirs = if PER_DIR { self.watched.len() as u64 } else { 0 };
        info!(
            "已把目录树发给服务器：{} 项（{} 毫秒）{}；之后本地的改动会推送过去",
            self.total,
            t0.elapsed().as_millis(),
            if PER_DIR { format!("，监视 {dirs} 个目录") } else { String::new() }
        );
        if self.send(Notice::MirrorDone { dirs, entries: self.total }).is_err() {
            return Ok(());
        }
        loop {
            if self.tx.is_closed() {
                return Ok(());
            }
            let first = match self.events.recv_timeout(Duration::from_secs(1)) {
                Ok(e) => e,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Err("监视意外停止".into()),
            };
            let mut batch = vec![first];
            let until = Instant::now() + DEBOUNCE;
            while let Some(left) = until.checked_duration_since(Instant::now()) {
                match self.events.recv_timeout(left) {
                    Ok(e) => batch.push(e),
                    Err(_) => break,
                }
            }
            match self.handle(batch) {
                Ok(()) => {}
                Err(e) if e.is_empty() => return Ok(()),
                Err(e) => return Err(e),
            }
        }
    }

    /// 绝对路径 → 相对导出目录的路径（`/a/b`）。不在导出目录里的返回 None。
    fn rel(&self, abs: &Path) -> Option<String> {
        let r = abs.strip_prefix(&self.root).ok()?;
        let mut s = String::new();
        for c in r.components() {
            s.push('/');
            s.push_str(&c.as_os_str().to_string_lossy());
        }
        Some(if s.is_empty() { "/".to_string() } else { s })
    }

    fn handle(&mut self, batch: Vec<notify::Result<notify::Event>>) -> Result<(), Stop> {
        let mut paths = BTreeSet::new();
        for ev in batch {
            let ev = match ev {
                Ok(ev) => ev,
                Err(e) => {
                    if matches!(e.kind, notify::ErrorKind::MaxFilesWatch) {
                        return Err("监视的目录数超过了系统上限".into());
                    }
                    debug!("监视出错：{e}");
                    continue;
                }
            };
            if ev.need_rescan() {
                return Err("系统丢掉了一部分文件改动事件".into());
            }
            if matches!(ev.kind, notify::EventKind::Access(_)) {
                continue;
            }
            for p in &ev.paths {
                if let Some(r) = self.rel(p) {
                    // 被忽略的目录本身要推送（上一级的列表里会出现 / 消失），它里面的东西不推送
                    if r != "/" && !self.ignore.matches(parent_of(&r)) {
                        // 上一级目录的修改时间也跟着变了，一起推送
                        paths.insert(parent_of(&r).to_string());
                        paths.insert(r);
                    }
                }
            }
        }
        if paths.is_empty() {
            return Ok(());
        }
        let (items, seq) = {
            let g = self.p.read().unwrap_or_else(|e| e.into_inner());
            let items: Vec<(String, Option<rfs_proto::Entry>)> =
                paths.into_iter().map(|r| { let e = g.lstat_entry(&r).ok(); (r, e) }).collect();
            (items, g.applied_seq)
        };
        let mut new_dirs = Vec::new();
        for (r, e) in &items {
            match e {
                Some(e) if e.is_dir && e.link_target.is_none() && !self.ignore.matches(r) => {
                    if !PER_DIR || !self.watched.contains(r) {
                        new_dirs.push(r.clone());
                    }
                }
                None if PER_DIR => {
                    let prefix = format!("{r}/");
                    self.watched.retain(|w| w != r && !w.starts_with(&prefix));
                }
                _ => {}
            }
        }
        debug!("推送 {} 项改动", items.len());
        for chunk in items.chunks(CHANGED_CHUNK) {
            self.send(Notice::Changed { items: chunk.to_vec(), seq, now_ns: now_ns() })?;
        }
        for d in new_dirs {
            self.walk(d)?;
        }
        Ok(())
    }

    /// 从 `start` 往下：建监视、读目录、发 `Dir`。被忽略的目录不往下走。
    fn walk(&mut self, start: String) -> Result<(), Stop> {
        let mut queue = VecDeque::from([start]);
        while let Some(d) = queue.pop_front() {
            if PER_DIR && !self.watched.contains(&d) {
                let abs = if d == "/" { self.root.clone() } else { self.root.join(d.trim_start_matches('/')) };
                match self.watcher.watch(&abs, RecursiveMode::NonRecursive) {
                    Ok(()) => {
                        self.watched.insert(d.clone());
                    }
                    Err(e) if matches!(e.kind, notify::ErrorKind::MaxFilesWatch) => {
                        return Err(format!(
                            "要监视的目录超过了系统上限（Linux 上可以调大 fs.inotify.max_user_watches，或者用 --ignore 忽略大目录），已监视 {} 个",
                            self.watched.len()
                        ));
                    }
                    Err(e) => {
                        debug!("监视 {d} 失败：{e}");
                        continue; // 多半是刚被删掉
                    }
                }
            }
            let (list, seq) = {
                let g = self.p.read().unwrap_or_else(|e| e.into_inner());
                (g.list_entries(&d), g.applied_seq)
            };
            let Ok(list) = list else { continue };
            self.total += list.len() as u64;
            if self.total > MIRROR_MAX_ENTRIES {
                return Err(format!("项目目录超过 {MIRROR_MAX_ENTRIES} 项，不做整树镜像（可以用 --ignore 忽略大目录）"));
            }
            for (name, e) in &list {
                if e.is_dir && e.link_target.is_none() {
                    let c = join(&d, name);
                    if !self.ignore.matches(&c) {
                        queue.push_back(c);
                    }
                }
            }
            if list.len() <= MIRROR_DIR_MAX {
                self.send(Notice::Dir { path: d, entries: list, seq, now_ns: now_ns() })?;
            }
        }
        Ok(())
    }
}
