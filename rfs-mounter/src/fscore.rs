//! 与平台无关的核心逻辑：inode 表、缓存、预读、重试、冲突检测。
//! Linux 的 FUSE 后端（fusefs.rs）和 Windows 的 WinFsp 后端（winfs.rs）都建立在它之上。
#![allow(dead_code)]

use crate::cache::{join, parent_of, Cache, BLOCK};
use crate::net::{Net, NetErr};
use lru::LruCache;
use rfs_proto::{Code, Entry, Op, Reply, SetTime};
use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{debug, warn};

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
const MAX_RPC_BLOCKS: u64 = 8;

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

pub struct Core {
    net: Arc<Net>,
    cache: Mutex<Cache>,
    inodes: Mutex<Inodes>,
    /// 每个文件上一次读取的 (结束位置, 预读窗口)，用来判断是否顺序读。
    ra: Mutex<LruCache<String, (u64, u64)>>,
    /// 每个路径一把读取锁：同一文件的并发读只取一次块，后到的读请求等待后直接命中缓存。
    /// 否则内核并发发出的读各自算缺失块，区间会重叠，重复拉取（见 docs/perf/write-read-report.md）。
    fetch_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// 写类操作的“读基准版本 → 发送 → 更新基准版本”必须整体串行。
    /// 否则两个并发写（FUSE-T / NFS 客户端会并行发 WRITE）读到同一个旧基准，
    /// 后到的那个会被本地端当成“文件被改过”而拒绝（ESTALE），数据被丢进冲突目录。
    write_gate: tokio::sync::Mutex<()>,
}

impl Core {
    pub fn new(net: Arc<Net>, cache_bytes: usize) -> Self {
        Self {
            net,
            cache: Mutex::new(Cache::with_capacity(cache_bytes)),
            inodes: Mutex::new(Inodes::new()),
            ra: Mutex::new(LruCache::new(NonZeroUsize::new(4096).unwrap())),
            fetch_locks: Mutex::new(HashMap::new()),
            write_gate: tokio::sync::Mutex::new(()),
        }
    }

    pub fn reset_caches(&self) {
        self.cache.lock().unwrap().clear();
        self.ra.lock().unwrap().clear();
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
        let desc = match &op {
            Op::Stat { path } => format!("stat {path}"),
            Op::ListDir { path } => format!("listdir {path}"),
            Op::Read { path, offset, len } => format!("read {path} off={offset} len={len}"),
            Op::Sync { path } => format!("sync {path}"),
            _ => String::from("other"),
        };
        let t0 = std::time::Instant::now();
        debug!("rpc → {desc}");
        let res = self.net.rpc(op, READ_DEADLINE).await;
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

    /// 修改请求。冲突映射成 ESTALE。
    pub async fn mutate_entry(&self, make: impl FnOnce(u64) -> Op) -> Result<Option<Entry>, FsErr> {
        match self.net.mutate(MUTATE_DEADLINE, make).await {
            Ok(Reply::Done { entry, .. }) => Ok(entry),
            Ok(Reply::Conflict { current_mtime_ns }) => {
                warn!(
                    "change rejected: the file was changed on your computer (version {current_mtime_ns}); \
                     rejected write data is kept on the provider side in its conflicts folder"
                );
                Err(FsErr::Stale)
            }
            Ok(Reply::Failed { code, msg }) => {
                debug!("provider error: {msg}");
                Err(FsErr::from(code))
            }
            Ok(_) => Err(FsErr::Io),
            Err(e) => Err(net_err(e)),
        }
    }

    pub async fn stat(&self, path: &str) -> Result<Entry, FsErr> {
        if let Some(e) = self.cache.lock().unwrap().attr_fresh(path) {
            return Ok(e);
        }
        match self.query(Op::Stat { path: path.to_string() }).await {
            Ok(Reply::Stat(e)) => {
                self.cache.lock().unwrap().put_attr(path, e.clone());
                Ok(e)
            }
            Ok(_) => Err(FsErr::Io),
            Err(en) => {
                if en == FsErr::NotFound {
                    self.cache.lock().unwrap().forget_subtree(path);
                }
                Err(en)
            }
        }
    }

    pub async fn list(&self, path: &str) -> Result<Arc<BTreeMap<String, Entry>>, FsErr> {
        if let Some(d) = self.cache.lock().unwrap().dir_fresh(path) {
            return Ok(d);
        }
        match self.query(Op::ListDir { path: path.to_string() }).await {
            Ok(Reply::Entries(m)) => Ok(self.cache.lock().unwrap().put_dir(path, m)),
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

    /// 按块读取。缺的块合并成连续的一段，一次请求取回，顺带预读。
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
            let ra = self.readahead(path, offset, offset + size as u64, last_block_of_file + 1);

            let mut stale = false;
            let mut idx = first;
            while idx <= last {
                if self.cache.lock().unwrap().block(path, idx).is_some() {
                    idx += 1;
                    continue;
                }
                let fetch_lock = self
                    .fetch_locks
                    .lock()
                    .unwrap()
                    .entry(path.to_string())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                    .clone();
                let _fetching = fetch_lock.lock().await;
                // 等锁期间别的读请求可能已经取回了这一块
                if self.cache.lock().unwrap().block(path, idx).is_some() {
                    idx += 1;
                    continue;
                }
                // 从 idx 开始，取一段连续缺失的块 [start, stop]。
                // 上限是“请求末尾”与“预读窗口末尾”的较大者，但在遇到第一个已缓存的块时停止，
                // 避免把已缓存的块重复拉取。
                let start = idx;
                let fetch_end = (start + ra - 1)
                    .max(last)
                    .min(last_block_of_file)
                    .min(start + MAX_RPC_BLOCKS - 1);
                let mut stop = start;
                while stop + 1 <= fetch_end
                    && self.cache.lock().unwrap().block(path, stop + 1).is_none()
                {
                    stop += 1;
                }
                let len = ((stop - start + 1) * BLOCK) as u32;
                let op = Op::Read { path: path.to_string(), offset: start * BLOCK, len };
                debug!("read rpc path={} off={} len={}", path, start * BLOCK, len);
                match self.query(op).await? {
                    Reply::Data { data, mtime_ns } => {
                        let mut c = self.cache.lock().unwrap();
                        if mtime_ns != attr.mtime_ns {
                            // 文件在我们上次 stat 之后变了：丢掉旧缓存，重新来
                            c.drop_attr(path);
                            stale = true;
                            break;
                        }
                        for (i, chunk) in data.chunks(BLOCK as usize).enumerate() {
                            c.put_block(path, start + i as u64, chunk.to_vec());
                        }
                    }
                    _ => return Err(FsErr::Io),
                }
                idx = stop + 1;
            }
            if stale {
                continue;
            }

            // 从块里拼出请求的那一段
            let mut out = Vec::with_capacity((end - offset) as usize);
            for i in first..=last {
                let blk = self.cache.lock().unwrap().block(path, i);
                let blk = match blk {
                    Some(b) => b,
                    None => {
                        stale = true; // 刚取回就被淘汰了（缓存压力很大），重来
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
            Ok(Some(e)) => {
                let mut c = self.cache.lock().unwrap();
                c.invalidate_blocks(path);
                c.put_attr(path, e.clone());
                c.set_version(path, e.mtime_ns);
                Ok(len)
            }
            Ok(None) => Err(FsErr::Io),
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
        let e = match self
            .mutate_entry(move |seq| Op::SetLen { path: p, len, base_mtime_ns: base, seq })
            .await
        {
            Ok(e) => e.ok_or(FsErr::Io)?,
            Err(en) => {
                if en == FsErr::Stale {
                    self.cache.lock().unwrap().drop_attr(path);
                }
                return Err(en);
            }
        };
        let mut c = self.cache.lock().unwrap();
        c.invalidate_blocks(path);
        c.put_attr(path, e.clone());
        c.set_version(path, e.mtime_ns);
        Ok(e)
    }

    /// chmod。权限位不改变修改时间，所以**不动基准版本**：
    /// 如果你在本地改过这个文件（本地修改时间已经不是基准版本），之后的写入照样会被发现是冲突。
    pub async fn set_mode(&self, path: &str, mode: u32) -> Result<Entry, FsErr> {
        let p = path.to_string();
        let e = self
            .mutate_entry(move |seq| Op::SetMode { path: p, mode, seq })
            .await?
            .ok_or(FsErr::Io)?;
        let mut c = self.cache.lock().unwrap();
        c.put_attr(path, e.clone());
        c.drop_dir(&parent_of(path)); // 目录列表里的权限位也过期了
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
            Ok(Some(e)) => {
                let mut c = self.cache.lock().unwrap();
                // 修改时间变了，put_attr 会让已缓存的内容块作废（内容没变，但读路径靠修改时间核对版本）
                c.put_attr(path, e.clone());
                if sets_mtime && !e.is_dir {
                    c.set_version(path, e.mtime_ns);
                }
                c.drop_dir(&parent_of(path));
                Ok(e)
            }
            Ok(None) => Err(FsErr::Io),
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
        let e = self
            .mutate_entry(move |seq| Op::Symlink { path: p, target: t, seq })
            .await?
            .ok_or(FsErr::Io)?;
        {
            let mut c = self.cache.lock().unwrap();
            c.drop_dir(parent);
            c.put_attr(&path, e.clone());
        }
        Ok((self.ino_for(&path), e))
    }

    /// 读符号链接的目标。目标在属性里（走属性缓存），不需要额外的请求。
    pub async fn readlink(&self, path: &str) -> Result<String, FsErr> {
        self.stat(path).await?.link_target.ok_or(FsErr::Invalid)
    }

    pub async fn create(&self, parent: &str, name: &str, mode: u32) -> Result<(u64, Entry), FsErr> {
        let path = join(parent, name);
        let p = path.clone();
        let e = self
            .mutate_entry(move |seq| Op::Create { path: p, mode, seq })
            .await?
            .ok_or(FsErr::Io)?;
        {
            let mut c = self.cache.lock().unwrap();
            c.drop_dir(parent);
            c.put_attr(&path, e.clone());
            c.open_inc(&path, e.mtime_ns); // create 同时也是 open，之后内核会调用 release
        }
        Ok((self.ino_for(&path), e))
    }

    pub async fn mkdir(&self, parent: &str, name: &str, mode: u32) -> Result<(u64, Entry), FsErr> {
        let path = join(parent, name);
        let p = path.clone();
        let e = self
            .mutate_entry(move |seq| Op::Mkdir { path: p, mode, seq })
            .await?
            .ok_or(FsErr::Io)?;
        {
            let mut c = self.cache.lock().unwrap();
            c.drop_dir(parent);
            c.put_attr(&path, e.clone());
        }
        Ok((self.ino_for(&path), e))
    }

    pub async fn unlink(&self, parent: &str, name: &str, dir: bool) -> Result<(), FsErr> {
        let path = join(parent, name);
        let p = path.clone();
        self.mutate_entry(move |seq| {
            if dir {
                Op::Rmdir { path: p, seq }
            } else {
                Op::Unlink { path: p, seq }
            }
        })
        .await?;
        {
            let mut c = self.cache.lock().unwrap();
            c.drop_dir(parent);
            c.forget_subtree(&path);
        }
        self.inodes.lock().unwrap().forget_subtree(&path);
        Ok(())
    }

    pub async fn rename(&self, pp: &str, name: &str, np: &str, nname: &str) -> Result<(), FsErr> {
        let from = join(pp, name);
        let to = join(np, nname);
        let (f, t) = (from.clone(), to.clone());
        self.mutate_entry(move |seq| Op::Rename { from: f, to: t, seq })
            .await?;
        {
            let mut c = self.cache.lock().unwrap();
            c.drop_dir(pp);
            c.drop_dir(np);
            c.forget_subtree(&from);
            c.forget_subtree(&to);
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
