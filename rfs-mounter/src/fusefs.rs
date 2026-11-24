//! FUSE 文件系统：把内核的文件操作翻译成发给本地端的请求。
//!
//! fuser 的回调是同步的、并且在单线程上依次调用。这里每个回调都把工作丢给 tokio
//! 异步执行，处理完再从任务里应答（fuser 的 Reply 对象可以跨线程使用），
//! 这样一个慢请求不会堵住整个文件系统。

use crate::cache::{join, parent_of, Cache, BLOCK, TTL};
use crate::net::{Net, NetErr};
use fuser::{
    FileAttr, FileType, Filesystem, KernelConfig, ReplyAttr, ReplyCreate, ReplyData,
    ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Request, TimeOrNow,
};
use rfs_proto::{Code, Entry, Op, Reply};
use lru::LruCache;
use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroUsize;
use std::ffi::OsStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::runtime::Handle;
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

fn errno(code: Code) -> i32 {
    match code {
        Code::NotFound => libc::ENOENT,
        Code::Exists => libc::EEXIST,
        Code::Denied => libc::EACCES,
        Code::NotEmpty => libc::ENOTEMPTY,
        Code::Invalid => libc::EINVAL,
        Code::Io => libc::EIO,
    }
}

fn net_errno(e: NetErr) -> i32 {
    match e {
        NetErr::Locked => libc::ENOTCONN,
        NetErr::Down => libc::EIO,
    }
}

fn to_attr(ino: u64, e: &Entry, uid: u32, gid: u32) -> FileAttr {
    let t = UNIX_EPOCH + Duration::from_nanos(e.mtime_ns.max(0) as u64);
    FileAttr {
        ino,
        size: e.size,
        blocks: (e.size + 511) / 512,
        atime: t,
        mtime: t,
        ctime: t,
        crtime: t,
        kind: if e.is_dir { FileType::Directory } else { FileType::RegularFile },
        perm: (e.mode & 0o7777) as u16,
        nlink: if e.is_dir { 2 } else { 1 },
        uid,
        gid,
        rdev: 0,
        blksize: 4096,
        flags: 0,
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

    fn ino_for(&mut self, path: &str) -> u64 {
        if let Some(i) = self.by_path.get(path) {
            return *i;
        }
        let i = self.next;
        self.next += 1;
        self.by_ino.insert(i, path.to_string());
        self.by_path.insert(path.to_string(), i);
        i
    }

    fn path_of(&self, ino: u64) -> Option<String> {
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
}

impl Core {
    pub fn new(net: Arc<Net>, cache_bytes: usize) -> Self {
        Self {
            net,
            cache: Mutex::new(Cache::with_capacity(cache_bytes)),
            inodes: Mutex::new(Inodes::new()),
            ra: Mutex::new(LruCache::new(NonZeroUsize::new(4096).unwrap())),
            fetch_locks: Mutex::new(HashMap::new()),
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

    fn path_of(&self, ino: u64) -> Option<String> {
        self.inodes.lock().unwrap().path_of(ino)
    }

    fn ino_for(&self, path: &str) -> u64 {
        self.inodes.lock().unwrap().ino_for(path)
    }

    /// 只读请求。本地端返回的错误转成 errno。
    async fn query(&self, op: Op) -> Result<Reply, i32> {
        match self.net.rpc(op, READ_DEADLINE).await {
            Ok(Reply::Failed { code, msg }) => {
                debug!("provider error: {msg}");
                Err(errno(code))
            }
            Ok(r) => Ok(r),
            Err(e) => Err(net_errno(e)),
        }
    }

    /// 修改请求。冲突映射成 ESTALE。
    async fn mutate_entry(&self, make: impl FnOnce(u64) -> Op) -> Result<Option<Entry>, i32> {
        match self.net.mutate(MUTATE_DEADLINE, make).await {
            Ok(Reply::Done { entry, .. }) => Ok(entry),
            Ok(Reply::Conflict { current_mtime_ns }) => {
                warn!(
                    "write rejected: the file was changed on your computer (version {current_mtime_ns}); \
                     the rejected data is kept on the provider side in its conflicts folder"
                );
                Err(libc::ESTALE)
            }
            Ok(Reply::Failed { code, msg }) => {
                debug!("provider error: {msg}");
                Err(errno(code))
            }
            Ok(_) => Err(libc::EIO),
            Err(e) => Err(net_errno(e)),
        }
    }

    async fn stat(&self, path: &str) -> Result<Entry, i32> {
        if let Some(e) = self.cache.lock().unwrap().attr_fresh(path) {
            return Ok(e);
        }
        match self.query(Op::Stat { path: path.to_string() }).await {
            Ok(Reply::Stat(e)) => {
                self.cache.lock().unwrap().put_attr(path, e.clone());
                Ok(e)
            }
            Ok(_) => Err(libc::EIO),
            Err(en) => {
                if en == libc::ENOENT {
                    self.cache.lock().unwrap().forget_subtree(path);
                }
                Err(en)
            }
        }
    }

    async fn list(&self, path: &str) -> Result<Arc<BTreeMap<String, Entry>>, i32> {
        if let Some(d) = self.cache.lock().unwrap().dir_fresh(path) {
            return Ok(d);
        }
        match self.query(Op::ListDir { path: path.to_string() }).await {
            Ok(Reply::Entries(m)) => Ok(self.cache.lock().unwrap().put_dir(path, m)),
            Ok(_) => Err(libc::EIO),
            Err(en) => Err(en),
        }
    }

    async fn open(&self, path: &str) -> Result<(), i32> {
        let e = self.stat(path).await?;
        if e.is_dir {
            return Err(libc::EISDIR);
        }
        self.cache.lock().unwrap().open_inc(path, e.mtime_ns);
        Ok(())
    }

    fn release(&self, path: &str) {
        self.cache.lock().unwrap().open_dec(path);
    }

    /// 按块读取。缺的块合并成连续的一段，一次请求取回，顺带预读。
    async fn read(&self, path: &str, offset: u64, size: u32) -> Result<Vec<u8>, i32> {
        for _attempt in 0..3 {
            let attr = self.stat(path).await?;
            if attr.is_dir {
                return Err(libc::EISDIR);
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
                    _ => return Err(libc::EIO),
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
        Err(libc::EIO)
    }

    /// 直写：等本地端确认写好再返回。带上基准版本做冲突检测。
    async fn write(&self, path: &str, offset: u64, data: Vec<u8>) -> Result<usize, i32> {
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
            Ok(None) => Err(libc::EIO),
            Err(en) => {
                if en == libc::ESTALE {
                    self.cache.lock().unwrap().drop_attr(path);
                }
                Err(en)
            }
        }
    }

    async fn set_len(&self, path: &str, len: u64) -> Result<Entry, i32> {
        let p = path.to_string();
        let e = self
            .mutate_entry(move |seq| Op::SetLen { path: p, len, seq })
            .await?
            .ok_or(libc::EIO)?;
        let mut c = self.cache.lock().unwrap();
        c.invalidate_blocks(path);
        c.put_attr(path, e.clone());
        c.set_version(path, e.mtime_ns);
        Ok(e)
    }

    async fn create(&self, parent: &str, name: &str, mode: u32) -> Result<(u64, Entry), i32> {
        let path = join(parent, name);
        let p = path.clone();
        let e = self
            .mutate_entry(move |seq| Op::Create { path: p, mode, seq })
            .await?
            .ok_or(libc::EIO)?;
        {
            let mut c = self.cache.lock().unwrap();
            c.drop_dir(parent);
            c.put_attr(&path, e.clone());
            c.open_inc(&path, e.mtime_ns); // create 同时也是 open，之后内核会调用 release
        }
        Ok((self.ino_for(&path), e))
    }

    async fn mkdir(&self, parent: &str, name: &str, mode: u32) -> Result<(u64, Entry), i32> {
        let path = join(parent, name);
        let p = path.clone();
        let e = self
            .mutate_entry(move |seq| Op::Mkdir { path: p, mode, seq })
            .await?
            .ok_or(libc::EIO)?;
        {
            let mut c = self.cache.lock().unwrap();
            c.drop_dir(parent);
            c.put_attr(&path, e.clone());
        }
        Ok((self.ino_for(&path), e))
    }

    async fn unlink(&self, parent: &str, name: &str, dir: bool) -> Result<(), i32> {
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

    async fn rename(&self, pp: &str, name: &str, np: &str, nname: &str) -> Result<(), i32> {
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

    async fn sync(&self, path: &str) -> Result<(), i32> {
        match self.query(Op::Sync { path: path.to_string() }).await {
            Ok(_) => Ok(()),
            Err(en) => Err(en),
        }
    }
}

// ------------------------------------------------------------------ FUSE 回调

pub struct RfsFs {
    core: Arc<Core>,
    rt: Handle,
}

impl RfsFs {
    pub fn new(core: Arc<Core>, rt: Handle) -> Self {
        Self { core, rt }
    }
}

/// 单次写请求的上限。fuser 默认值是 16MB，但内核实际按 4KB 拆分写入，
/// 所以这里显式协商一个较大的值，让大写入以更少的请求到达。
const MAX_WRITE: u32 = 1024 * 1024;

impl Filesystem for RfsFs {
    fn init(&mut self, _req: &Request<'_>, config: &mut KernelConfig) -> Result<(), libc::c_int> {
        match config.set_max_write(MAX_WRITE) {
            Ok(prev) => tracing::info!("fuse max_write set to {MAX_WRITE} (was {prev})"),
            Err(nearest) => warn!("fuse max_write {MAX_WRITE} rejected, nearest allowed {nearest}"),
        }
        Ok(())
    }

    fn lookup(&mut self, req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let core = self.core.clone();
        let (uid, gid) = (req.uid(), req.gid());
        let name = name.to_string_lossy().into_owned();
        self.rt.spawn(async move {
            let Some(pp) = core.path_of(parent) else {
                reply.error(libc::ENOENT);
                return;
            };
            let path = join(&pp, &name);
            match core.stat(&path).await {
                Ok(e) => {
                    let ino = core.ino_for(&path);
                    reply.entry(&TTL, &to_attr(ino, &e, uid, gid), 0);
                }
                Err(en) => reply.error(en),
            }
        });
    }

    fn getattr(&mut self, req: &Request<'_>, ino: u64, reply: ReplyAttr) {
        let core = self.core.clone();
        let (uid, gid) = (req.uid(), req.gid());
        self.rt.spawn(async move {
            let Some(path) = core.path_of(ino) else {
                reply.error(libc::ENOENT);
                return;
            };
            match core.stat(&path).await {
                Ok(e) => reply.attr(&TTL, &to_attr(ino, &e, uid, gid)),
                Err(en) => reply.error(en),
            }
        });
    }

    fn setattr(
        &mut self,
        req: &Request<'_>,
        ino: u64,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<u64>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        // 目前只支持截断（O_TRUNC、truncate）。改权限、改时间戳先忽略，返回当前属性。
        let core = self.core.clone();
        let (uid, gid) = (req.uid(), req.gid());
        self.rt.spawn(async move {
            let Some(path) = core.path_of(ino) else {
                reply.error(libc::ENOENT);
                return;
            };
            let res = match size {
                Some(len) => core.set_len(&path, len).await,
                None => core.stat(&path).await,
            };
            match res {
                Ok(e) => reply.attr(&TTL, &to_attr(ino, &e, uid, gid)),
                Err(en) => reply.error(en),
            }
        });
    }

    fn open(&mut self, _req: &Request<'_>, ino: u64, _flags: i32, reply: ReplyOpen) {
        let core = self.core.clone();
        self.rt.spawn(async move {
            let Some(path) = core.path_of(ino) else {
                reply.error(libc::ENOENT);
                return;
            };
            match core.open(&path).await {
                Ok(()) => reply.opened(0, 0),
                Err(en) => reply.error(en),
            }
        });
    }

    fn release(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        _flags: i32,
        _lock_owner: Option<u64>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        if let Some(path) = self.core.path_of(ino) {
            self.core.release(&path);
        }
        reply.ok();
    }

    fn read(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        let core = self.core.clone();
        self.rt.spawn(async move {
            let Some(path) = core.path_of(ino) else {
                reply.error(libc::ENOENT);
                return;
            };
            match core.read(&path, offset.max(0) as u64, size).await {
                Ok(buf) => reply.data(&buf),
                Err(en) => reply.error(en),
            }
        });
    }

    fn write(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        data: &[u8],
        _write_flags: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyWrite,
    ) {
        let core = self.core.clone();
        let data = data.to_vec();
        self.rt.spawn(async move {
            let Some(path) = core.path_of(ino) else {
                reply.error(libc::ENOENT);
                return;
            };
            match core.write(&path, offset.max(0) as u64, data).await {
                Ok(n) => reply.written(n as u32),
                Err(en) => reply.error(en),
            }
        });
    }

    fn flush(
        &mut self,
        _req: &Request<'_>,
        _ino: u64,
        _fh: u64,
        _lock_owner: u64,
        reply: ReplyEmpty,
    ) {
        // 直写，数据早已在本地端
        reply.ok();
    }

    fn fsync(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        let core = self.core.clone();
        self.rt.spawn(async move {
            let Some(path) = core.path_of(ino) else {
                reply.error(libc::ENOENT);
                return;
            };
            match core.sync(&path).await {
                Ok(()) => reply.ok(),
                Err(en) => reply.error(en),
            }
        });
    }

    fn readdir(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let core = self.core.clone();
        self.rt.spawn(async move {
            let Some(path) = core.path_of(ino) else {
                reply.error(libc::ENOENT);
                return;
            };
            match core.list(&path).await {
                Ok(entries) => {
                    let parent_ino = core.ino_for(&parent_of(&path));
                    let mut items: Vec<(u64, FileType, String)> = vec![
                        (ino, FileType::Directory, ".".to_string()),
                        (parent_ino, FileType::Directory, "..".to_string()),
                    ];
                    for (name, e) in entries.iter() {
                        let kind = if e.is_dir { FileType::Directory } else { FileType::RegularFile };
                        items.push((core.ino_for(&join(&path, name)), kind, name.clone()));
                    }
                    for (i, (cino, kind, name)) in
                        items.into_iter().enumerate().skip(offset.max(0) as usize)
                    {
                        if reply.add(cino, (i + 1) as i64, kind, name) {
                            break; // 缓冲区满了，内核会带着新的 offset 再来
                        }
                    }
                    reply.ok();
                }
                Err(en) => reply.error(en),
            }
        });
    }

    fn create(
        &mut self,
        req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _flags: i32,
        reply: ReplyCreate,
    ) {
        let core = self.core.clone();
        let (uid, gid) = (req.uid(), req.gid());
        let name = name.to_string_lossy().into_owned();
        self.rt.spawn(async move {
            let Some(pp) = core.path_of(parent) else {
                reply.error(libc::ENOENT);
                return;
            };
            match core.create(&pp, &name, mode & !umask).await {
                Ok((ino, e)) => reply.created(&TTL, &to_attr(ino, &e, uid, gid), 0, 0, 0),
                Err(en) => reply.error(en),
            }
        });
    }

    fn mkdir(
        &mut self,
        req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        umask: u32,
        reply: ReplyEntry,
    ) {
        let core = self.core.clone();
        let (uid, gid) = (req.uid(), req.gid());
        let name = name.to_string_lossy().into_owned();
        self.rt.spawn(async move {
            let Some(pp) = core.path_of(parent) else {
                reply.error(libc::ENOENT);
                return;
            };
            match core.mkdir(&pp, &name, mode & !umask).await {
                Ok((ino, e)) => reply.entry(&TTL, &to_attr(ino, &e, uid, gid), 0),
                Err(en) => reply.error(en),
            }
        });
    }

    fn unlink(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let core = self.core.clone();
        let name = name.to_string_lossy().into_owned();
        self.rt.spawn(async move {
            let Some(pp) = core.path_of(parent) else {
                reply.error(libc::ENOENT);
                return;
            };
            match core.unlink(&pp, &name, false).await {
                Ok(()) => reply.ok(),
                Err(en) => reply.error(en),
            }
        });
    }

    fn rmdir(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let core = self.core.clone();
        let name = name.to_string_lossy().into_owned();
        self.rt.spawn(async move {
            let Some(pp) = core.path_of(parent) else {
                reply.error(libc::ENOENT);
                return;
            };
            match core.unlink(&pp, &name, true).await {
                Ok(()) => reply.ok(),
                Err(en) => reply.error(en),
            }
        });
    }

    fn rename(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        flags: u32,
        reply: ReplyEmpty,
    ) {
        if flags != 0 {
            reply.error(libc::EINVAL); // 暂不支持 RENAME_EXCHANGE / RENAME_NOREPLACE
            return;
        }
        let core = self.core.clone();
        let name = name.to_string_lossy().into_owned();
        let newname = newname.to_string_lossy().into_owned();
        self.rt.spawn(async move {
            let (Some(pp), Some(np)) = (core.path_of(parent), core.path_of(newparent)) else {
                reply.error(libc::ENOENT);
                return;
            };
            match core.rename(&pp, &name, &np, &newname).await {
                Ok(()) => reply.ok(),
                Err(en) => reply.error(en),
            }
        });
    }

    fn statfs(&mut self, _req: &Request<'_>, _ino: u64, reply: ReplyStatfs) {
        // 本地端磁盘的真实容量还没有传过来，这里先报一个足够大的假值，避免有的程序因为“没有空间”而拒绝写入
        reply.statfs(1 << 24, 1 << 23, 1 << 23, 1 << 20, 1 << 19, 4096, 255, 4096);
    }
}
