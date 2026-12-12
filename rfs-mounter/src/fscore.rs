//! 与平台无关的核心逻辑：inode 表、缓存、预读、重试、冲突检测。
//! Linux 的 FUSE 后端（fusefs.rs）和 Windows 的 WinFsp 后端（winfs.rs）都建立在它之上。
//!
//! 少走往返的几处（对照 docs/perf 第 11 节）：
//! - 本地端推送目录树和改动（[`Core::apply_notice`]），属性和目录列表大多直接命中缓存；
//! - 同时缺的多个属性合成一个 `StatMany` 请求（[`StatBatch`]）；
//! - 读文件时要读的那段和预读的那段分成 1MB 的小段同时取（[`Fetcher`]），预读在后台进行，不挡住这次读。
#![allow(dead_code)]

use crate::cache::{join, Cache, BLOCK};
use crate::net::{Net, NetErr};
use lru::LruCache;
use rfs_proto::{Code, Entry, IgnoreRules, Notice, Op, Reply, SetTime, MAX_STAT_MANY};
use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, watch, Semaphore};
use tracing::{debug, info, warn};

const READ_DEADLINE: Duration = Duration::from_secs(30);
const MUTATE_DEADLINE: Duration = Duration::from_secs(60);
/// 预读策略（按文件大小与访问模式选择，块单位为 BLOCK）。
/// 小文件（不超过 SMALL_FILE_BLOCKS 块，即 8MB）首次缺失时整个文件一次取回。
const SMALL_FILE_BLOCKS: u64 = 64;
/// 大文件随机访问时的预读块数。
const RA_START: u64 = 2;
/// 大文件顺序访问时预读窗口的上限。必须满足 RA_MAX * BLOCK <= rfs_proto::MAX_READ（8MB），
/// 否则本地端会截断读取。
const RA_MAX: u64 = 64;
/// 单次读 RPC 最多取的块数（8 块 = 1MB）。RPC 必须在 READ_DEADLINE 内完成：
/// 丢包 5% 时 5MB 单次 RPC 会超时返回 EIO（见 docs/perf/write-read-report.md），所以把大预读拆成多个 RPC。
/// 这些 RPC 同时发出（各走一条 QUIC 流），见 [`Fetcher`]。块按 MAX_RPC_BLOCKS 对齐分段，同一段同一时间只取一次。
const MAX_RPC_BLOCKS: u64 = 8;
/// 同时在途的读 RPC 上限（全部文件合计）。8 个 1MB 的请求同时在途，延迟 50 毫秒时也能把带宽用满。
const MAX_READS_IN_FLIGHT: usize = 16;
/// 预读最多领先要读的位置几段（每段 MAX_RPC_BLOCKS 块）。网络很差时会自动减少，见 [`Fetcher::adjust_ahead`]。
const AHEAD_MAX: u64 = RA_MAX / MAX_RPC_BLOCKS;
/// 一个读请求超过这个时间才回来：带宽不够分，预读段数减半；不到 FAST_READ：加一段。
const SLOW_READ: Duration = Duration::from_secs(4);
const FAST_READ: Duration = Duration::from_secs(1);
/// 同时在途的批量 stat 请求上限。
const MAX_STAT_BATCHES: usize = 4;

/// 与平台无关的错误类别。FUSE 后端把它翻成 errno，WinFsp 后端把它翻成 NTSTATUS。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsErr {
    NotFound,
    Exists,
    Denied,
    NotEmpty,
    Invalid,
    Io,
    IsDir,
    /// 写入时发现本地文件已被改过（冲突）。
    Stale,
    /// 本地端主动离开，访问已锁住。
    NotConn,
}

impl From<Code> for FsErr {
    fn from(c: Code) -> Self {
        match c {
            Code::NotFound => FsErr::NotFound,
            Code::Exists => FsErr::Exists,
            Code::Denied => FsErr::Denied,
            Code::NotEmpty => FsErr::NotEmpty,
            Code::Invalid => FsErr::Invalid,
            Code::Io => FsErr::Io,
        }
    }
}

fn net_err(e: NetErr) -> FsErr {
    match e {
        NetErr::Locked => FsErr::NotConn,
        NetErr::Down => FsErr::Io,
    }
}

// ------------------------------------------------------------------ inode 表

struct Inodes {
    by_ino: HashMap<u64, String>,
    by_path: HashMap<String, u64>,
    next: u64,
}

impl Inodes {
    fn new() -> Self {
        let mut s = Self { by_ino: HashMap::new(), by_path: HashMap::new(), next: 2 };
        s.by_ino.insert(1, "/".to_string());
        s.by_path.insert("/".to_string(), 1);
        s
    }

    pub fn ino_for(&mut self, path: &str) -> u64 {
        if let Some(i) = self.by_path.get(path) {
            return *i;
        }
        let i = self.next;
        self.next += 1;
        self.by_ino.insert(i, path.to_string());
        self.by_path.insert(path.to_string(), i);
        i
    }

    pub fn path_of(&self, ino: u64) -> Option<String> {
        self.by_ino.get(&ino).cloned()
    }

    fn forget_subtree(&mut self, path: &str) {
        let prefix = format!("{}/", path.trim_end_matches('/'));
        let gone: Vec<(u64, String)> = self
            .by_ino
            .iter()
            .filter(|(_, p)| p.as_str() == path || p.starts_with(&prefix))
            .map(|(i, p)| (*i, p.clone()))
            .collect();
        for (i, p) in gone {
            if i == 1 {
                continue;
            }
            self.by_ino.remove(&i);
            self.by_path.remove(&p);
        }
    }

    /// 重命名：inode 号保持不变，只改它们对应的路径。
    fn rename(&mut self, from: &str, to: &str) {
        self.forget_subtree(to);
        let prefix = format!("{}/", from);
        let moved: Vec<(u64, String)> = self
            .by_ino
            .iter()
            .filter(|(_, p)| p.as_str() == from || p.starts_with(&prefix))
            .map(|(i, p)| (*i, p.clone()))
            .collect();
        for (ino, old) in moved {
            let new = format!("{}{}", to, &old[from.len()..]);
            self.by_path.remove(&old);
            self.by_path.insert(new.clone(), ino);
            self.by_ino.insert(ino, new);
        }
    }
}

// ------------------------------------------------------------------ 核心逻辑（异步）

/// 只读请求。本地端返回的错误转成 FsErr。
async fn rpc_query(net: &Net, op: Op) -> Result<Reply, FsErr> {
    let desc = match &op {
        Op::Stat { path } => format!("stat {path}"),
        Op::StatMany { paths } => format!("stat×{}", paths.len()),
        Op::ListDir { path } => format!("listdir {path}"),
        Op::Read { path, offset, len } => format!("read {path} off={offset} len={len}"),
        Op::Sync { path } => format!("sync {path}"),
        _ => String::from("other"),
    };
    let t0 = std::time::Instant::now();
    debug!("rpc → {desc}");
    let res = net.rpc(op, READ_DEADLINE).await;
    debug!("rpc ← {desc}（{} 毫秒，{}）", t0.elapsed().as_millis(), if res.is_ok() { "ok" } else { "失败" });
    match res {
        Ok(Reply::Failed { code, msg }) => {
            debug!("provider error: {msg}");
            Err(FsErr::from(code))
        }
        Ok(r) => Ok(r),
        Err(e) => Err(net_err(e)),
    }
}

/// 把同时在等的 stat 合成一个 `StatMany` 请求（学 SMB 的复合请求）：第一个缺失马上发出去，
/// 它在路上的时候进来的缺失攒成一批，等前一批回来（或者在途批数没到上限）就一起发。
/// 单个缺失不多等，所以不会比原来慢；`git status`、`ls -l` 这类同时查很多文件的场景少很多往返。
struct StatBatch {
    net: Arc<Net>,
    q: Mutex<(Vec<(String, oneshot::Sender<Result<Entry, FsErr>>)>, usize)>,
}

impl StatBatch {
    async fn stat(self: &Arc<Self>, path: &str) -> Result<Entry, FsErr> {
        let (tx, rx) = oneshot::channel();
        let spawn = {
            let mut q = self.q.lock().unwrap();
            q.0.push((path.to_string(), tx));
            if q.1 < MAX_STAT_BATCHES {
                q.1 += 1;
                true
            } else {
                false
            }
        };
        if spawn {
            let me = self.clone();
            tokio::spawn(async move { me.run().await });
        }
        rx.await.unwrap_or(Err(FsErr::Io))
    }

    async fn run(&self) {
        loop {
            let batch: Vec<(String, oneshot::Sender<Result<Entry, FsErr>>)> = {
                let mut q = self.q.lock().unwrap();
                if q.0.is_empty() {
                    q.1 -= 1;
                    return;
                }
                let n = q.0.len().min(MAX_STAT_MANY);
                q.0.drain(..n).collect()
            };
            if batch.len() == 1 {
                let (path, tx) = batch.into_iter().next().unwrap();
                let r = match rpc_query(&self.net, Op::Stat { path }).await {
                    Ok(Reply::Stat(e)) => Ok(e),
                    Ok(_) => Err(FsErr::Io),
                    Err(e) => Err(e),
                };
                let _ = tx.send(r);
                continue;
            }
            let paths: Vec<String> = batch.iter().map(|(p, _)| p.clone()).collect();
            match rpc_query(&self.net, Op::StatMany { paths }).await {
                Ok(Reply::Stats(v)) if v.len() == batch.len() => {
                    for ((_, tx), r) in batch.into_iter().zip(v) {
                        let _ = tx.send(r.map_err(FsErr::from));
                    }
                }
                Ok(_) => {
                    for (_, tx) in batch {
                        let _ = tx.send(Err(FsErr::Io));
                    }
                }
                Err(e) => {
                    for (_, tx) in batch {
                        let _ = tx.send(Err(e));
                    }
                }
            }
        }
    }
}

/// 取文件内容块（学 SMB3 的大窗口 / 多通道）：把一段块按 MAX_RPC_BLOCKS 对齐切成小段，各段同时取，
/// 每段一条 QUIC 流。同一段正在取时，别的读请求和预读等它取完，不重复取。
/// 可以整个克隆进后台任务（预读不挡住当前这次读）。
#[derive(Clone)]
struct Fetcher {
    net: Arc<Net>,
    cache: Arc<Mutex<Cache>>,
    inflight: Arc<Mutex<HashMap<(String, u64), watch::Receiver<bool>>>>,
    slots: Arc<Semaphore>,
    /// 预读最多领先几段。丢包严重、带宽只有每秒几百 KB 时，同时取 8 段会让每段都慢到超过 READ_DEADLINE（应用看到 EIO），
    /// 所以按读请求的耗时增减：慢了减半，快了加一（类似拥塞控制的加性增、乘性减）。
    ahead: Arc<AtomicU64>,
}

/// 正在取的段：结束时（成功、失败或被取消）从表里去掉，并叫醒在等它的读请求。
struct InflightGuard {
    map: Arc<Mutex<HashMap<(String, u64), watch::Receiver<bool>>>>,
    key: (String, u64),
    tx: watch::Sender<bool>,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.map.lock().unwrap().remove(&self.key);
        let _ = self.tx.send(true);
    }
}

impl Fetcher {
    fn adjust_ahead(&self, took: Option<Duration>) {
        let _ = self.ahead.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |a| {
            Some(match took {
                None => 0,
                Some(t) if t > SLOW_READ => a / 2,
                Some(t) if t < FAST_READ => (a + 1).min(AHEAD_MAX),
                Some(_) => a,
            })
        });
    }

    /// 取 [from, to] 中缺的块。返回 true = 文件在这期间变了（缓存已作废，调用方要重新 stat）。
    async fn fetch(&self, path: &str, from: u64, to: u64, mtime: i64, size: u64) -> Result<bool, FsErr> {
        let mut set = tokio::task::JoinSet::new();
        let mut c = from / MAX_RPC_BLOCKS;
        while c * MAX_RPC_BLOCKS <= to {
            let lo = (c * MAX_RPC_BLOCKS).max(from);
            let hi = ((c + 1) * MAX_RPC_BLOCKS - 1).min(to);
            if self.missing(path, lo, hi).is_some() {
                let (f, p) = (self.clone(), path.to_string());
                set.spawn(async move { f.fetch_chunk(&p, c, lo, hi, mtime, size).await });
            }
            c += 1;
        }
        let (mut stale, mut err) = (false, None);
        while let Some(r) = set.join_next().await {
            match r {
                Ok(Ok(s)) => stale |= s,
                Ok(Err(e)) => err = Some(e),
                Err(_) => err = Some(FsErr::Io),
            }
        }
        if stale {
            return Ok(true);
        }
        match err {
            Some(e) => Err(e),
            None => Ok(false),
        }
    }

    /// [lo, hi] 里第一个和最后一个缺的块。
    fn missing(&self, path: &str, lo: u64, hi: u64) -> Option<(u64, u64)> {
        let c = self.cache.lock().unwrap();
        let first = (lo..=hi).find(|i| !c.has_block(path, *i))?;
        let last = (first..=hi).rev().find(|i| !c.has_block(path, *i)).unwrap_or(first);
        Some((first, last))
    }

    async fn fetch_chunk(&self, path: &str, chunk: u64, lo: u64, hi: u64, mtime: i64, size: u64) -> Result<bool, FsErr> {
        let key = (path.to_string(), chunk);
        for _ in 0..4 {
            if self.missing(path, lo, hi).is_none() {
                return Ok(false);
            }
            let mine = {
                let mut m = self.inflight.lock().unwrap();
                match m.get(&key) {
                    Some(rx) => Err(rx.clone()),
                    None => {
                        let (tx, rx) = watch::channel(false);
                        m.insert(key.clone(), rx);
                        Ok(tx)
                    }
                }
            };
            let tx = match mine {
                Err(mut rx) => {
                    // 别人正在取这一段：等它取完再看还缺不缺
                    let _ = rx.changed().await;
                    continue;
                }
                Ok(tx) => tx,
            };
            let _guard = InflightGuard { map: self.inflight.clone(), key: key.clone(), tx };
            let _slot = self.slots.acquire().await.map_err(|_| FsErr::Io)?;
            // 排队期间可能有一部分已经取回来了
            let Some((start, stop)) = self.missing(path, lo, hi) else { return Ok(false) };
            let gen = self.cache.lock().unwrap().gen(path);
            let len = ((stop - start + 1) * BLOCK) as u32;
            let op = Op::Read { path: path.to_string(), offset: start * BLOCK, len };
            let t0 = Instant::now();
            let reply = rpc_query(&self.net, op).await;
            self.adjust_ahead(reply.is_ok().then(|| t0.elapsed()));
            match reply? {
                Reply::Data { data, mtime_ns, size: now_size } => {
                    let mut c = self.cache.lock().unwrap();
                    if mtime_ns != mtime || now_size != size {
                        // 文件在我们上次 stat 之后变了（修改时间或大小不同）：丢掉旧缓存，重新来
                        c.drop_attr(path);
                        return Ok(true);
                    }
                    for (i, piece) in data.chunks(BLOCK as usize).enumerate() {
                        c.put_block_gen(path, gen, start + i as u64, piece.to_vec());
                    }
                    return Ok(false);
                }
                _ => return Err(FsErr::Io),
            }
        }
        Ok(false)
    }
}

pub struct Core {
    net: Arc<Net>,
    cache: Arc<Mutex<Cache>>,
    inodes: Mutex<Inodes>,
    /// 每个文件上一次读取的 (结束位置, 预读窗口)，用来判断是否顺序读。
    ra: Mutex<LruCache<String, (u64, u64)>>,
    fetcher: Fetcher,
    stats: Arc<StatBatch>,
    /// 写类操作的“读基准版本 → 发送 → 更新基准版本”必须整体串行。
    /// 否则两个并发写（FUSE-T / NFS 客户端会并行发 WRITE）读到同一个旧基准，
    /// 后到的那个会被本地端当成“文件被改过”而拒绝（ESTALE），数据被丢进冲突文件。
    write_gate: tokio::sync::Mutex<()>,
}

impl Core {
    pub fn new(net: Arc<Net>, cache_bytes: usize) -> Self {
        let cache = Arc::new(Mutex::new(Cache::with_capacity(cache_bytes)));
        Self {
            fetcher: Fetcher {
                net: net.clone(),
                cache: cache.clone(),
                inflight: Arc::new(Mutex::new(HashMap::new())),
                slots: Arc::new(Semaphore::new(MAX_READS_IN_FLIGHT)),
                ahead: Arc::new(AtomicU64::new(AHEAD_MAX)),
            },
            stats: Arc::new(StatBatch { net: net.clone(), q: Mutex::new((Vec::new(), 0)) }),
            net,
            cache,
            inodes: Mutex::new(Inodes::new()),
            ra: Mutex::new(LruCache::new(NonZeroUsize::new(4096).unwrap())),
            write_gate: tokio::sync::Mutex::new(()),
        }
    }

    pub fn reset_caches(&self) {
        self.cache.lock().unwrap().clear();
        self.ra.lock().unwrap().clear();
    }

    /// 本地端在握手里说的忽略规则（命中的路径没有推送、不预读）。
    pub fn set_ignore(&self, rules: &[String]) {
        self.cache.lock().unwrap().set_ignore(IgnoreRules::new(rules));
    }

    /// 本地端推送来的一帧（目录树镜像或改动）。
    pub fn apply_notice(&self, name: &str, n: Notice) {
        let mut c = self.cache.lock().unwrap();
        match n {
            Notice::Dir { path, entries, seq, now_ns } => c.apply_dir_notice(&path, entries, seq, now_ns),
            Notice::MirrorDone { dirs, entries } => {
                c.set_watch_on(true);
                info!("[{name}] provider pushed its directory tree ({dirs} folders, {entries} entries); changes are pushed from now on");
            }
            Notice::Changed { items, seq, now_ns } => {
                for (path, e) in items {
                    c.apply_change(&path, e, seq, now_ns);
                }
                c.note_notice_seq(seq);
            }
            Notice::Lost { reason } => {
                c.set_watch_on(false);
                warn!("[{name}] provider stopped pushing changes ({reason}); falling back to re-checking every second");
            }
        }
    }

    /// 决定本次读取多取几块（预读窗口）。
    /// 小文件：整个文件一次取回。大文件：顺序读（上次结束位置 == 这次起始位置）时窗口翻倍到 RA_MAX，
    /// 否则回到 RA_START。同时记录这次的结束位置，供下一次判断。
    fn readahead(&self, path: &str, offset: u64, end: u64, file_blocks: u64) -> u64 {
        if file_blocks <= SMALL_FILE_BLOCKS {
            return file_blocks;
        }
        let mut m = self.ra.lock().unwrap();
        let ra = match m.get(path) {
            Some(&(prev_end, prev_ra)) if prev_end == offset => (prev_ra * 2).min(RA_MAX),
            _ => RA_START,
        };
        m.put(path.to_string(), (end, ra));
        ra
    }

    pub fn path_of(&self, ino: u64) -> Option<String> {
        self.inodes.lock().unwrap().path_of(ino)
    }

    pub fn ino_for(&self, path: &str) -> u64 {
        self.inodes.lock().unwrap().ino_for(path)
    }

    /// 只读请求。本地端返回的错误转成 FsErr。
    pub async fn query(&self, op: Op) -> Result<Reply, FsErr> {
        rpc_query(&self.net, op).await
    }

    /// 修改请求。成功时返回 (序号, 新属性)。冲突映射成 ESTALE。
    async fn mutate_entry(&self, make: impl FnOnce(u64) -> Op) -> Result<(u64, Option<Entry>), FsErr> {
        match self.net.mutate(MUTATE_DEADLINE, make).await {
            Ok((seq, Reply::Done { entry, .. })) => Ok((seq, entry)),
            Ok((_, Reply::Conflict { current_mtime_ns, saved_as })) => {
                match saved_as {
                    Some(p) => warn!(
                        "change rejected: the file was changed on your computer (version {current_mtime_ns}); \
                         the rejected data was saved next to it as {p}"
                    ),
                    None => warn!(
                        "change rejected: the file was changed on your computer (version {current_mtime_ns}); nothing was changed"
                    ),
                }
                Err(FsErr::Stale)
            }
            Ok((_, Reply::Failed { code, msg })) => {
                debug!("provider error: {msg}");
                Err(FsErr::from(code))
            }
            Ok(_) => Err(FsErr::Io),
            Err(e) => Err(net_err(e)),
        }
    }

    pub async fn stat(&self, path: &str) -> Result<Entry, FsErr> {
        let since = {
            let mut c = self.cache.lock().unwrap();
            match c.attr_fresh(path) {
                Some(Some(e)) => return Ok(e),
                Some(None) => return Err(FsErr::NotFound),
                None => c.tick(),
            }
        };
        match self.stats.stat(path).await {
            Ok(e) => {
                self.cache.lock().unwrap().put_attr_rpc(path, Some(e.clone()), since);
                Ok(e)
            }
            Err(en) => {
                if en == FsErr::NotFound {
                    let mut c = self.cache.lock().unwrap();
                    c.forget_subtree(path);
                    c.put_attr_rpc(path, None, since);
                }
                Err(en)
            }
        }
    }

    pub async fn list(&self, path: &str) -> Result<Arc<BTreeMap<String, Entry>>, FsErr> {
        let since = {
            let mut c = self.cache.lock().unwrap();
            if let Some(d) = c.dir_fresh(path) {
                return Ok(d);
            }
            c.tick()
        };
        match self.query(Op::ListDir { path: path.to_string() }).await {
            Ok(Reply::Entries(m)) => Ok(self.cache.lock().unwrap().put_dir_rpc(path, m, since)),
            Ok(_) => Err(FsErr::Io),
            Err(en) => Err(en),
        }
    }

    pub async fn open(&self, path: &str) -> Result<(), FsErr> {
        let e = self.stat(path).await?;
        if e.is_dir {
            return Err(FsErr::IsDir);
        }
        self.cache.lock().unwrap().open_inc(path, e.mtime_ns);
        Ok(())
    }

    pub fn release(&self, path: &str) {
        self.cache.lock().unwrap().open_dec(path);
    }

    /// 按块读取。要读的那段（补齐到所在 1MB 段的末尾）同时取回；预读的部分在后台取，不挡住这次读。
    pub async fn read(&self, path: &str, offset: u64, size: u32) -> Result<Vec<u8>, FsErr> {
        for _attempt in 0..3 {
            let attr = self.stat(path).await?;
            if attr.is_dir {
                return Err(FsErr::IsDir);
            }
            if offset >= attr.size || size == 0 {
                return Ok(Vec::new());
            }
            let end = (offset + size as u64).min(attr.size);
            let first = offset / BLOCK;
            let last = (end - 1) / BLOCK;
            let last_block_of_file = (attr.size - 1) / BLOCK;
            let ignored = self.cache.lock().unwrap().ignored(path);
            // 忽略规则命中的文件（编译产物、依赖包……）不预读：只取要读的那段
            let ra = if ignored { 1 } else { self.readahead(path, offset, offset + size as u64, last_block_of_file + 1) };
            let want_end = (first + ra - 1).max(last).min(last_block_of_file);
            // 这次要等的：到 last 所在的 1MB 段末尾（不超过预读窗口），这样同一段不会拆成两个请求
            let need_end = if ignored {
                last
            } else {
                ((last / MAX_RPC_BLOCKS + 1) * MAX_RPC_BLOCKS - 1).min(want_end).max(last)
            };
            // 预读不超过当前允许的段数（网络很差时为 0：只取要读的这段）
            let want_end = want_end.min(need_end + self.fetcher.ahead.load(Ordering::Relaxed) * MAX_RPC_BLOCKS);
            if want_end > need_end && self.fetcher.missing(path, need_end + 1, want_end).is_some() {
                let (f, p, m, sz) = (self.fetcher.clone(), path.to_string(), attr.mtime_ns, attr.size);
                tokio::spawn(async move {
                    let _ = f.fetch(&p, need_end + 1, want_end, m, sz).await;
                });
            }
            if self.fetcher.fetch(path, first, need_end, attr.mtime_ns, attr.size).await? {
                continue; // 文件变了，重新 stat
            }

            // 从块里拼出请求的那一段
            let mut out = Vec::with_capacity((end - offset) as usize);
            let mut stale = false;
            for i in first..=last {
                let blk = self.cache.lock().unwrap().block(path, i);
                let blk = match blk {
                    Some(b) => b,
                    None => {
                        stale = true; // 刚取回就被淘汰了（缓存压力很大），或者文件刚被改过，重来
                        break;
                    }
                };
                let blk_start = i * BLOCK;
                let to = ((end.min(blk_start + BLOCK) - blk_start) as usize).min(blk.len());
                let from = ((offset.max(blk_start) - blk_start) as usize).min(to);
                out.extend_from_slice(&blk[from..to]);
            }
            if stale {
                continue;
            }
            return Ok(out);
        }
        Err(FsErr::Io)
    }

    /// 直写：等本地端确认写好再返回。带上基准版本做冲突检测。
    pub async fn write(&self, path: &str, offset: u64, data: Vec<u8>) -> Result<usize, FsErr> {
        let _gate = self.write_gate.lock().await;
        let len = data.len();
        let base = self.cache.lock().unwrap().version(path);
        let p = path.to_string();
        let e = self
            .mutate_entry(move |seq| Op::Write {
                path: p,
                offset,
                data,
                base_mtime_ns: base,
                seq,
            })
            .await;
        match e {
            Ok((seq, Some(e))) => {
                let mut c = self.cache.lock().unwrap();
                c.invalidate_blocks(path);
                c.put_mut(path, Some(e.clone()), seq);
                c.set_version(path, e.mtime_ns);
                Ok(len)
            }
            Ok((_, None)) => Err(FsErr::Io),
            Err(en) => {
                if en == FsErr::Stale {
                    self.cache.lock().unwrap().drop_attr(path);
                }
                Err(en)
            }
        }
    }

    /// 截断 / 改长度。和写入一样带基准版本：本地文件在我们读过之后被改过，就拒绝（报冲突），
    /// 免得 `echo x > 文件` 这类“先截断再写”的操作把你本地刚改的内容清掉。
    /// 基准优先用打开时确立的版本；没打开过就用最近一次看到的属性（程序截断前总会先查看文件）。
    pub async fn set_len(&self, path: &str, len: u64) -> Result<Entry, FsErr> {
        let _gate = self.write_gate.lock().await;
        let base = {
            let c = self.cache.lock().unwrap();
            c.version(path).or_else(|| c.attr_any(path).map(|e| e.mtime_ns))
        };
        let p = path.to_string();
        let (seq, e) = match self
            .mutate_entry(move |seq| Op::SetLen { path: p, len, base_mtime_ns: base, seq })
            .await
        {
            Ok((seq, e)) => (seq, e.ok_or(FsErr::Io)?),
            Err(en) => {
                if en == FsErr::Stale {
                    self.cache.lock().unwrap().drop_attr(path);
                }
                return Err(en);
            }
        };
        let mut c = self.cache.lock().unwrap();
        c.invalidate_blocks(path);
        c.put_mut(path, Some(e.clone()), seq);
        c.set_version(path, e.mtime_ns);
        Ok(e)
    }

    /// chmod。权限位不改变修改时间，所以**不动基准版本**：
    /// 如果你在本地改过这个文件（本地修改时间已经不是基准版本），之后的写入照样会被发现是冲突。
    pub async fn set_mode(&self, path: &str, mode: u32) -> Result<Entry, FsErr> {
        let p = path.to_string();
        let (seq, e) = self.mutate_entry(move |seq| Op::SetMode { path: p, mode, seq }).await?;
        let e = e.ok_or(FsErr::Io)?;
        self.cache.lock().unwrap().put_mut(path, Some(e.clone()), seq); // 目录列表里的那一项一起改
        Ok(e)
    }

    /// 改时间戳。修改时间同时是冲突检测的“版本号”，所以：
    /// - 要改修改时间时，带上基准版本让本地端检查（你在本地改过就拒绝，报 ESTALE）；
    /// - 改成功后把基准版本更新成新的修改时间，否则下一次写入会被误判为冲突；
    /// - 只改访问时间不影响版本，基准版本不动。
    pub async fn set_times(&self, path: &str, atime: SetTime, mtime: SetTime) -> Result<Entry, FsErr> {
        let _gate = self.write_gate.lock().await;
        let sets_mtime = !matches!(mtime, SetTime::Omit);
        let base = if sets_mtime { self.cache.lock().unwrap().version(path) } else { None };
        let p = path.to_string();
        let r = self
            .mutate_entry(move |seq| Op::SetTimes { path: p, atime, mtime, base_mtime_ns: base, seq })
            .await;
        match r {
            Ok((seq, Some(e))) => {
                let mut c = self.cache.lock().unwrap();
                // 修改时间变了，已缓存的内容块会作废（内容没变，但读路径靠修改时间核对版本）
                c.put_mut(path, Some(e.clone()), seq);
                if sets_mtime && !e.is_dir {
                    c.set_version(path, e.mtime_ns);
                }
                Ok(e)
            }
            Ok((_, None)) => Err(FsErr::Io),
            Err(en) => {
                if en == FsErr::Stale {
                    self.cache.lock().unwrap().drop_attr(path);
                }
                Err(en)
            }
        }
    }

    /// 创建符号链接 `parent/name -> target`。
    pub async fn symlink(&self, parent: &str, name: &str, target: &str) -> Result<(u64, Entry), FsErr> {
        let path = join(parent, name);
        let (p, t) = (path.clone(), target.to_string());
        let (seq, e) = self.mutate_entry(move |seq| Op::Symlink { path: p, target: t, seq }).await?;
        let e = e.ok_or(FsErr::Io)?;
        self.cache.lock().unwrap().put_mut(&path, Some(e.clone()), seq);
        Ok((self.ino_for(&path), e))
    }

    /// 读符号链接的目标。目标在属性里（走属性缓存），不需要额外的请求。
    pub async fn readlink(&self, path: &str) -> Result<String, FsErr> {
        self.stat(path).await?.link_target.ok_or(FsErr::Invalid)
    }

    pub async fn create(&self, parent: &str, name: &str, mode: u32) -> Result<(u64, Entry), FsErr> {
        let path = join(parent, name);
        let p = path.clone();
        let (seq, e) = self.mutate_entry(move |seq| Op::Create { path: p, mode, seq }).await?;
        let e = e.ok_or(FsErr::Io)?;
        {
            let mut c = self.cache.lock().unwrap();
            c.put_mut(&path, Some(e.clone()), seq);
            c.open_inc(&path, e.mtime_ns); // create 同时也是 open，之后内核会调用 release
        }
        Ok((self.ino_for(&path), e))
    }

    pub async fn mkdir(&self, parent: &str, name: &str, mode: u32) -> Result<(u64, Entry), FsErr> {
        let path = join(parent, name);
        let p = path.clone();
        let (seq, e) = self.mutate_entry(move |seq| Op::Mkdir { path: p, mode, seq }).await?;
        let e = e.ok_or(FsErr::Io)?;
        {
            let mut c = self.cache.lock().unwrap();
            c.put_mut(&path, Some(e.clone()), seq);
            c.put_empty_dir(&path);
        }
        Ok((self.ino_for(&path), e))
    }

    pub async fn unlink(&self, parent: &str, name: &str, dir: bool) -> Result<(), FsErr> {
        let path = join(parent, name);
        let p = path.clone();
        let (seq, _) = self
            .mutate_entry(move |seq| if dir { Op::Rmdir { path: p, seq } } else { Op::Unlink { path: p, seq } })
            .await?;
        self.cache.lock().unwrap().put_mut(&path, None, seq);
        self.inodes.lock().unwrap().forget_subtree(&path);
        Ok(())
    }

    pub async fn rename(&self, pp: &str, name: &str, np: &str, nname: &str) -> Result<(), FsErr> {
        let from = join(pp, name);
        let to = join(np, nname);
        let (f, t) = (from.clone(), to.clone());
        let (seq, e) = self.mutate_entry(move |seq| Op::Rename { from: f, to: t, seq }).await?;
        {
            let mut c = self.cache.lock().unwrap();
            let was_dir = c.attr_any(&from).is_some_and(|e| e.is_dir);
            c.put_mut(&from, None, seq);
            c.forget_subtree(&to);
            match e {
                Some(e) => c.put_mut(&to, Some(e), seq),
                None => c.drop_dir(np),
            }
            if was_dir {
                c.drop_dir(&to); // 搬过来的目录内容下次重新列
            }
        }
        self.inodes.lock().unwrap().rename(&from, &to);
        Ok(())
    }

    pub async fn sync(&self, path: &str) -> Result<(), FsErr> {
        match self.query(Op::Sync { path: path.to_string() }).await {
            Ok(_) => Ok(()),
            Err(en) => Err(en),
        }
    }
}
