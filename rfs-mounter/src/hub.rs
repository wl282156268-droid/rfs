//! 多用户：每个本地端按“名字”拥有一套独立的 Net（连接与序号）+ Core（inode 与缓存）+ 挂载点。
//!
//! 名字由本地端在握手（Hello.mount）里指定。第一次见到某个名字时才创建并挂载，
//! 之后同名的本地端重连会复用同一套状态（挂载点不变，正在读写的程序不会被打断）。
//! 不同名字之间完全隔离：缓存、序号、锁定状态互不影响，一个人 Ctrl-C 只会锁住自己的目录。
//!
//! 平台：Linux / macOS 为每个名字挂载一个目录：默认和本地导出目录同路径（见 mountpath.rs），做不到时 `<mount-root>/<名字>`；
//! Windows 只有一个 WinFsp 卷，每个名字是卷上的一个目录（`R:\<名字>`，见 winfs.rs 的 Router）。
//! 两者都走 `Hub::multi`，区别只在挂载函数。`Hub::fixed`（固定单槽）现在没有平台使用，留给测试和以后。
#![allow(dead_code)]

use crate::fscore::Core;
use crate::net::Net;
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{info, warn};

/// 挂载句柄。丢弃它就是卸载（具体做什么由各平台的挂载函数决定）。
pub type Guard = Box<dyn Send>;

/// 挂载点归谁：只有这个用户（和 root）能访问，文件也显示成归他所有。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Owner {
    pub uid: u32,
    pub gid: u32,
}

/// 本地端希望挂在哪里（来自握手，不能信任；挂载函数自己检查）。
#[derive(Debug, Clone, Default)]
pub struct Wish {
    pub local_root: String,
    pub local_win: bool,
    /// 两端的 `--mount-at` 合起来以后的结果。
    pub mode: rfs_proto::MountAt,
    /// 本地导出目录的 (设备号, inode)；(0, 0) 表示不知道。
    pub local_id: (u64, u64),
}

/// 挂载函数收到的请求。
pub struct MountReq<'a> {
    pub name: &'a str,
    pub owner: Owner,
    pub wish: &'a Wish,
    /// 别的名字已经在用的挂载点（Linux / macOS 的路径）。
    pub taken: Vec<std::path::PathBuf>,
}

/// 挂载结果。
pub struct Mounted {
    pub guard: Guard,
    /// 实际的挂载点（服务器上的写法）。
    pub path: String,
    /// 是不是和本地同路径。
    pub same: bool,
    /// 给本地端看的一句话（实际挂在哪里、为什么没用同路径）。
    pub note: String,
}

/// `--mount-at same` 而做不到同路径：拒绝连接，原因会告诉本地端。
#[derive(Debug)]
pub struct SamePathRefused(pub String);

impl fmt::Display for SamePathRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for SamePathRefused {}

/// 按名字创建挂载点的函数。会在阻塞线程里调用。
pub type Mounter = Arc<dyn Fn(&MountReq, Arc<Core>) -> Result<Mounted> + Send + Sync>;

/// 一个名字对应的全部状态。
pub struct Slot {
    pub name: String,
    pub net: Arc<Net>,
    pub core: Arc<Core>,
    /// 实际的挂载点（Windows 是 `R:\名字` 这样的写法；固定单槽为空）。
    pub path: String,
    /// 是不是和本地同路径。
    pub same: bool,
    /// 给本地端看的一句话（每次连上都发一次）。
    pub note: String,
    /// 创建时本地导出目录的路径（之后同名重连换了目录也不会搬家，只在日志里提醒）。
    pub local_root: String,
    guard: std::sync::Mutex<Option<Guard>>,
}

impl Slot {
    pub fn new(name: &str, net: Arc<Net>, core: Arc<Core>, guard: Option<Guard>) -> Self {
        Self {
            name: name.to_string(),
            net,
            core,
            path: String::new(),
            same: false,
            note: String::new(),
            local_root: String::new(),
            guard: std::sync::Mutex::new(guard),
        }
    }

    /// 锁住访问、关掉连接、清空缓存。挂载点仍然在，之后的访问返回 ENOTCONN。
    pub fn lock_down(&self, why: &'static [u8]) {
        self.net.set_locked(true);
        if let Some(c) = self.net.replace_conn(None) {
            c.close(0, why);
        }
        self.core.reset_caches();
    }

    fn take_guard(&self) -> Option<Guard> {
        self.guard.lock().unwrap().take()
    }
}

/// 服务器拒绝某个名字的原因。`Display` 的文字会原样发给本地端显示给用户，
/// 所以这里不放服务器内部细节；详细错误只写在服务器日志里（用 `{:?}`）。
#[derive(Debug)]
pub enum Refusal {
    NotAllowed,
    TooMany(usize),
    Busy(String),
    Closing,
    Mount(String),
    SamePath(String),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::NotAllowed => write!(f, "服务器不允许使用这个名字（不在 RFS_ALLOW 白名单里）"),
            Refusal::TooMany(n) => write!(f, "服务器上的名字数量已达上限（{n}）"),
            Refusal::Busy(n) => write!(f, "这台服务器当前只支持一个用户，已被 {n:?} 占用"),
            Refusal::Closing => write!(f, "服务器正在退出"),
            Refusal::Mount(_) => write!(f, "服务器挂载失败，详情见服务器日志"),
            Refusal::SamePath(why) => write!(f, "服务器没法把目录挂在和你电脑相同的路径（--mount-at same）：{why}"),
        }
    }
}

pub struct Hub {
    slots: Mutex<HashMap<String, Arc<Slot>>>,
    /// 按名字挂载的函数。
    mounter: Option<Mounter>,
    /// 固定单槽（目前没有平台使用）。
    fixed: Option<Arc<Slot>>,
    /// 固定单槽被哪个名字占用了。
    bound: std::sync::Mutex<Option<String>>,
    /// 白名单：设置后只允许这些名字。
    allow: Option<HashSet<String>>,
    /// 名字数量上限（防止被灌满挂载点）。
    max: usize,
    /// 每个名字各自的块缓存上限。
    cache_bytes: usize,
    closing: AtomicBool,
    /// 当前所有挂载点（Linux / macOS 的路径），给钩子的挂载清单文件和 hook_watch 用。
    paths: tokio::sync::watch::Sender<Vec<String>>,
}

impl Hub {
    /// 多用户（Linux / macOS / Windows）。
    pub fn multi(
        mounter: Mounter,
        cache_bytes: usize,
        max: usize,
        allow: Option<HashSet<String>>,
    ) -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
            mounter: Some(mounter),
            fixed: None,
            bound: std::sync::Mutex::new(None),
            allow,
            max,
            cache_bytes,
            closing: AtomicBool::new(false),
            paths: tokio::sync::watch::channel(Vec::new()).0,
        }
    }

    /// 固定单槽：挂载由调用方在外面做好。
    pub fn fixed(slot: Arc<Slot>) -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
            mounter: None,
            fixed: Some(slot),
            bound: std::sync::Mutex::new(None),
            allow: None,
            max: 1,
            cache_bytes: 0,
            closing: AtomicBool::new(false),
            paths: tokio::sync::watch::channel(Vec::new()).0,
        }
    }

    /// 取得某个名字的状态，没有就创建并挂载（归 `owner` 所有，位置按 `wish`）。名字必须已经通过 `check_mount_name`。
    /// 名字已经挂载着时 `owner`、`wish` 不起作用：挂载点的归属和位置在创建时就定了。
    pub async fn slot_for(&self, name: &str, owner: Owner, wish: &Wish) -> std::result::Result<Arc<Slot>, Refusal> {
        if self.closing.load(Ordering::SeqCst) {
            return Err(Refusal::Closing);
        }

        if let Some(f) = &self.fixed {
            let mut bound = self.bound.lock().unwrap();
            let current = bound.clone();
            match current {
                Some(n) if n != name => return Err(Refusal::Busy(n)),
                Some(_) => {}
                None => *bound = Some(name.to_string()),
            }
            return Ok(f.clone());
        }

        // 创建过程（含挂载）串行进行；已有名字的查询只持锁很短时间。
        let mut slots = self.slots.lock().await;
        if self.closing.load(Ordering::SeqCst) {
            return Err(Refusal::Closing);
        }
        if let Some(s) = slots.get(name) {
            return Ok(s.clone());
        }
        if let Some(allow) = &self.allow {
            if !allow.contains(name) {
                return Err(Refusal::NotAllowed);
            }
        }
        if slots.len() >= self.max {
            return Err(Refusal::TooMany(self.max));
        }
        let mounter = self
            .mounter
            .clone()
            .ok_or_else(|| Refusal::Mount("no mounter configured".to_string()))?;

        let net = Arc::new(Net::new());
        let core = Arc::new(Core::new(net.clone(), self.cache_bytes));
        let taken: Vec<std::path::PathBuf> = slots.values().filter(|s| !s.path.is_empty()).map(|s| std::path::PathBuf::from(&s.path)).collect();
        let done = {
            let (n, c, w) = (name.to_string(), core.clone(), wish.clone());
            tokio::task::spawn_blocking(move || (*mounter)(&MountReq { name: &n, owner, wish: &w, taken }, c))
                .await
                .map_err(|e| Refusal::Mount(e.to_string()))?
                .map_err(|e| match e.downcast_ref::<SamePathRefused>() {
                    Some(r) => Refusal::SamePath(r.0.clone()),
                    None => Refusal::Mount(format!("{e:#}")),
                })?
        };
        info!("[{name}] new user slot ({} of max {}), owner uid {} gid {}", slots.len() + 1, self.max, owner.uid, owner.gid);
        let mut slot = Slot::new(name, net, core, Some(done.guard));
        slot.path = done.path;
        slot.same = done.same;
        slot.note = done.note;
        slot.local_root = wish.local_root.clone();
        let slot = Arc::new(slot);
        slots.insert(name.to_string(), slot.clone());
        let mut all: Vec<String> = slots.values().map(|s| s.path.clone()).filter(|p| !p.is_empty()).collect();
        all.sort();
        self.paths.send_replace(all);
        Ok(slot)
    }

    /// 当前所有挂载点的列表（有变化时通知）。
    pub fn watch_paths(&self) -> tokio::sync::watch::Receiver<Vec<String>> {
        self.paths.subscribe()
    }

    /// Linux / macOS：服务器上的绝对路径 `cwd` 在哪个名字的挂载点里（挂载点本身也算），
    /// 返回 (槽位, 相对共享目录的路径，以 `/` 开头)。挂载点互不重叠，但还是取最长的那个。
    pub async fn locate_path(&self, cwd: &str) -> Option<(Arc<Slot>, String)> {
        use std::path::{Component, Path};
        let slots = self.slots.lock().await;
        let mut best: Option<(Arc<Slot>, String, usize)> = None;
        for s in slots.values() {
            if s.path.is_empty() || !s.path.starts_with('/') {
                continue;
            }
            let Ok(rest) = Path::new(cwd).strip_prefix(&s.path) else { continue };
            let mut rel = String::new();
            let mut ok = true;
            for c in rest.components() {
                match c {
                    Component::Normal(x) => match x.to_str() {
                        Some(x) => {
                            rel.push('/');
                            rel.push_str(x);
                        }
                        None => ok = false,
                    },
                    _ => ok = false,
                }
            }
            if !ok {
                continue;
            }
            if rel.is_empty() {
                rel.push('/');
            }
            if best.as_ref().map(|b| s.path.len() > b.2).unwrap_or(true) {
                best = Some((s.clone(), rel, s.path.len()));
            }
        }
        best.map(|(s, r, _)| (s, r))
    }

    /// 固定单槽：返回那个唯一的槽位（多用户时没有，返回 None）。
    pub fn fixed_slot(&self) -> Option<Arc<Slot>> {
        self.fixed.clone()
    }

    /// 只查询，不创建：这个名字现在有没有挂载。
    pub async fn existing(&self, name: &str) -> Option<Arc<Slot>> {
        self.slots.lock().await.get(name).cloned()
    }

    /// 一键断开：不再接受新名字，并锁住所有名字、清空缓存。可以重复调用。
    pub async fn lock_all(&self) -> Vec<Arc<Slot>> {
        self.closing.store(true, Ordering::SeqCst);
        let mut all: Vec<Arc<Slot>> = self.slots.lock().await.values().cloned().collect();
        if let Some(f) = &self.fixed {
            all.push(f.clone());
        }
        for s in &all {
            s.lock_down(b"mounter exit");
        }
        all
    }
}

/// 逐个卸载（丢弃挂载句柄）。放在阻塞线程里做，因为卸载会等待 FUSE 线程退出。
/// 固定单槽没有句柄（由调用方自己卸载），这里会跳过。
pub async fn unmount_all(slots: Vec<Arc<Slot>>) {
    for s in slots {
        let Some(g) = s.take_guard() else { continue };
        let name = s.name.clone();
        match tokio::task::spawn_blocking(move || drop(g)).await {
            Ok(()) => info!("[{name}] unmounted"),
            Err(e) => warn!("[{name}] unmount task failed: {e}"),
        }
    }
}
