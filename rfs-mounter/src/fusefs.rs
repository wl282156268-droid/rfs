//! FUSE 文件系统（Linux）：把内核的文件操作翻译成对 Core 的调用。
//!
//! fuser 的回调是同步的、并且在单线程上依次调用。这里每个回调都把工作丢给 tokio
//! 异步执行，处理完再从任务里应答（fuser 的 Reply 对象可以跨线程使用），
//! 这样一个慢请求不会堵住整个文件系统。

use crate::cache::{join, parent_of, TTL};
use crate::fscore::{Core, FsErr};
use crate::hub::Owner;
use fuser::{
    FileAttr, FileType, Filesystem, KernelConfig, ReplyAttr, ReplyCreate, ReplyData,
    ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, ReplyXattr, Request, TimeOrNow,
};
use rfs_proto::{Entry, SetTime};
use std::ffi::OsStr;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::runtime::Handle;
use tracing::warn;

/// “没有这个扩展属性”的错误码：macOS 是 ENOATTR（93），Linux 是 ENODATA。
#[cfg(target_os = "macos")]
const ENOATTR: i32 = libc::ENOATTR;
#[cfg(not(target_os = "macos"))]
const ENOATTR: i32 = libc::ENODATA;

fn errno(e: FsErr) -> i32 {
    match e {
        FsErr::NotFound => libc::ENOENT,
        FsErr::Exists => libc::EEXIST,
        FsErr::Denied => libc::EACCES,
        FsErr::NotEmpty => libc::ENOTEMPTY,
        FsErr::Invalid => libc::EINVAL,
        FsErr::Io => libc::EIO,
        FsErr::IsDir => libc::EISDIR,
        FsErr::Stale => libc::ESTALE,
        FsErr::NotConn => libc::ENOTCONN,
    }
}

fn file_type(e: &Entry) -> FileType {
    if e.is_symlink() {
        FileType::Symlink
    } else if e.is_dir {
        FileType::Directory
    } else {
        FileType::RegularFile
    }
}

/// 内核给的时间 → 协议里的取法。`Now` 交给本地端取，避免服务器和你的电脑时钟不一致。
fn to_set_time(t: Option<TimeOrNow>) -> SetTime {
    match t {
        None => SetTime::Omit,
        Some(TimeOrNow::Now) => SetTime::Now,
        Some(TimeOrNow::SpecificTime(st)) => SetTime::At(match st.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as i64,
            Err(e) => -(e.duration().as_nanos() as i64),
        }),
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
        kind: file_type(e),
        perm: if e.is_symlink() { 0o777 } else { (e.mode & 0o7777) as u16 },
        nlink: if e.is_dir { 2 } else { 1 },
        uid,
        gid,
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

// ------------------------------------------------------------------ FUSE 回调

pub struct RfsFs {
    core: Arc<Core>,
    rt: Handle,
    /// 挂载点的主人：所有文件都显示成归他所有，也只有他（和 root）能访问。
    owner: Owner,
}

impl RfsFs {
    pub fn new(core: Arc<Core>, rt: Handle, owner: Owner) -> Self {
        Self { core, rt, owner }
    }

    /// 服务器上的其他账号不能碰这个挂载点：它代表的是某个人自己电脑上的文件。
    /// （以前所有文件都显示成“归访问者所有”，再加上 allow_other，等于服务器上的任何账号都能读写。）
    fn allowed(&self, req: &Request<'_>) -> bool {
        may_access(self.owner, req.uid())
    }

    /// 把一次文件操作交给 tokio 执行。任务如果 panic 会记一条错误日志
    /// （Reply 被丢弃时 fuser 会自动回 EIO，所以内核不会一直等下去）。
    fn go<F>(&self, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let start = std::time::Instant::now();
        let h = self.rt.spawn(async move {
            fut.await;
            let d = start.elapsed();
            if d > Duration::from_secs(2) {
                tracing::warn!("有一个 fuse 请求耗时 {:.1} 秒", d.as_secs_f32());
            }
        });
        self.rt.spawn(async move {
            if let Err(e) = h.await {
                tracing::error!("fuse 请求处理任务异常退出：{e}");
            }
        });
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
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        let core = self.core.clone();
        let (uid, gid) = (self.owner.uid, self.owner.gid);
        let name = name.to_string_lossy().into_owned();
        self.go(async move {
            let Some(pp) = core.path_of(parent) else {
                reply.error(libc::ENOENT);
                return;
            };
            // FUSE-T（NFS）会对目录发 LOOKUP "." / ".."（NFS 的 LOOKUPP），内核 FUSE 不会。
            // ".." 要回上一级目录的属性，根目录的上一级还是它自己；以前把 ".." 当成越界路径，回了 EACCES。
            let path = match name.as_str() {
                "." => pp.clone(),
                ".." => parent_of(&pp),
                _ => join(&pp, &name),
            };
            match core.stat(&path).await {
                Ok(e) => {
                    let ino = core.ino_for(&path);
                    reply.entry(&TTL, &to_attr(ino, &e, uid, gid), 0);
                }
                Err(en) => reply.error(errno(en)),
            }
        });
    }

    fn getattr(&mut self, req: &Request<'_>, ino: u64, reply: ReplyAttr) {
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        let core = self.core.clone();
        let (uid, gid) = (self.owner.uid, self.owner.gid);
        self.go(async move {
            let Some(path) = core.path_of(ino) else {
                reply.error(libc::ENOENT);
                return;
            };
            match core.stat(&path).await {
                Ok(e) => reply.attr(&TTL, &to_attr(ino, &e, uid, gid)),
                Err(en) => reply.error(errno(en)),
            }
        });
    }

    fn setattr(
        &mut self,
        req: &Request<'_>,
        ino: u64,
        mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<u64>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        // 支持：截断、chmod、改访问/修改时间。chown（uid/gid）忽略：所有文件在这里都显示为挂载点主人所有。
        // 顺序：先截断，再改权限，最后改时间——这样 `cp -p` / `tar` 设好的修改时间不会被截断冲掉。
        let core = self.core.clone();
        let (uid, gid) = (self.owner.uid, self.owner.gid);
        let (atime, mtime) = (to_set_time(atime), to_set_time(mtime));
        self.go(async move {
            let Some(path) = core.path_of(ino) else {
                reply.error(libc::ENOENT);
                return;
            };
            let mut entry: Option<Entry> = None;
            if let Some(len) = size {
                match core.set_len(&path, len).await {
                    Ok(e) => entry = Some(e),
                    Err(en) => return reply.error(errno(en)),
                }
            }
            if let Some(m) = mode {
                match core.set_mode(&path, m & 0o7777).await {
                    Ok(e) => entry = Some(e),
                    Err(en) => return reply.error(errno(en)),
                }
            }
            if !matches!(atime, SetTime::Omit) || !matches!(mtime, SetTime::Omit) {
                match core.set_times(&path, atime, mtime).await {
                    Ok(e) => entry = Some(e),
                    Err(en) => return reply.error(errno(en)),
                }
            }
            let e = match entry {
                Some(e) => e,
                None => match core.stat(&path).await {
                    Ok(e) => e,
                    Err(en) => return reply.error(errno(en)),
                },
            };
            reply.attr(&TTL, &to_attr(ino, &e, uid, gid));
        });
    }

    fn readlink(&mut self, req: &Request<'_>, ino: u64, reply: ReplyData) {
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        let core = self.core.clone();
        self.go(async move {
            let Some(path) = core.path_of(ino) else {
                reply.error(libc::ENOENT);
                return;
            };
            match core.readlink(&path).await {
                Ok(target) => reply.data(target.as_bytes()),
                Err(en) => reply.error(errno(en)),
            }
        });
    }

    fn symlink(
        &mut self,
        req: &Request<'_>,
        parent: u64,
        link_name: &OsStr,
        target: &Path,
        reply: ReplyEntry,
    ) {
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        let core = self.core.clone();
        let (uid, gid) = (self.owner.uid, self.owner.gid);
        let name = link_name.to_string_lossy().into_owned();
        let target = target.to_string_lossy().into_owned();
        self.go(async move {
            let Some(pp) = core.path_of(parent) else {
                reply.error(libc::ENOENT);
                return;
            };
            match core.symlink(&pp, &name, &target).await {
                Ok((ino, e)) => reply.entry(&TTL, &to_attr(ino, &e, uid, gid), 0),
                Err(en) => reply.error(errno(en)),
            }
        });
    }

    fn open(&mut self, req: &Request<'_>, ino: u64, _flags: i32, reply: ReplyOpen) {
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        let core = self.core.clone();
        self.go(async move {
            let Some(path) = core.path_of(ino) else {
                reply.error(libc::ENOENT);
                return;
            };
            match core.open(&path).await {
                Ok(()) => reply.opened(0, 0),
                Err(en) => reply.error(errno(en)),
            }
        });
    }

    fn release(
        &mut self,
        req: &Request<'_>,
        ino: u64,
        _fh: u64,
        _flags: i32,
        _lock_owner: Option<u64>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        if let Some(path) = self.core.path_of(ino) {
            self.core.release(&path);
        }
        reply.ok();
    }

    fn read(
        &mut self,
        req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        let core = self.core.clone();
        self.go(async move {
            let Some(path) = core.path_of(ino) else {
                reply.error(libc::ENOENT);
                return;
            };
            match core.read(&path, offset.max(0) as u64, size).await {
                Ok(buf) => reply.data(&buf),
                Err(en) => reply.error(errno(en)),
            }
        });
    }

    fn write(
        &mut self,
        req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        data: &[u8],
        _write_flags: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyWrite,
    ) {
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        let core = self.core.clone();
        let data = data.to_vec();
        self.go(async move {
            let Some(path) = core.path_of(ino) else {
                reply.error(libc::ENOENT);
                return;
            };
            match core.write(&path, offset.max(0) as u64, data).await {
                Ok(n) => reply.written(n as u32),
                Err(en) => reply.error(errno(en)),
            }
        });
    }

    fn flush(
        &mut self,
        req: &Request<'_>,
        _ino: u64,
        _fh: u64,
        _lock_owner: u64,
        reply: ReplyEmpty,
    ) {
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        // 直写，数据早已在本地端
        reply.ok();
    }

    fn fsync(
        &mut self,
        req: &Request<'_>,
        ino: u64,
        _fh: u64,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        let core = self.core.clone();
        self.go(async move {
            let Some(path) = core.path_of(ino) else {
                reply.error(libc::ENOENT);
                return;
            };
            match core.sync(&path).await {
                Ok(()) => reply.ok(),
                Err(en) => reply.error(errno(en)),
            }
        });
    }

    fn readdir(
        &mut self,
        req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        let core = self.core.clone();
        self.go(async move {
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
                        let kind = file_type(e);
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
                Err(en) => reply.error(errno(en)),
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
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        let core = self.core.clone();
        let (uid, gid) = (self.owner.uid, self.owner.gid);
        let name = name.to_string_lossy().into_owned();
        self.go(async move {
            let Some(pp) = core.path_of(parent) else {
                reply.error(libc::ENOENT);
                return;
            };
            match core.create(&pp, &name, mode & !umask).await {
                Ok((ino, e)) => reply.created(&TTL, &to_attr(ino, &e, uid, gid), 0, 0, 0),
                Err(en) => reply.error(errno(en)),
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
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        let core = self.core.clone();
        let (uid, gid) = (self.owner.uid, self.owner.gid);
        let name = name.to_string_lossy().into_owned();
        self.go(async move {
            let Some(pp) = core.path_of(parent) else {
                reply.error(libc::ENOENT);
                return;
            };
            match core.mkdir(&pp, &name, mode & !umask).await {
                Ok((ino, e)) => reply.entry(&TTL, &to_attr(ino, &e, uid, gid), 0),
                Err(en) => reply.error(errno(en)),
            }
        });
    }

    fn unlink(&mut self, req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        let core = self.core.clone();
        let name = name.to_string_lossy().into_owned();
        self.go(async move {
            let Some(pp) = core.path_of(parent) else {
                reply.error(libc::ENOENT);
                return;
            };
            match core.unlink(&pp, &name, false).await {
                Ok(()) => reply.ok(),
                Err(en) => reply.error(errno(en)),
            }
        });
    }

    fn rmdir(&mut self, req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        let core = self.core.clone();
        let name = name.to_string_lossy().into_owned();
        self.go(async move {
            let Some(pp) = core.path_of(parent) else {
                reply.error(libc::ENOENT);
                return;
            };
            match core.unlink(&pp, &name, true).await {
                Ok(()) => reply.ok(),
                Err(en) => reply.error(errno(en)),
            }
        });
    }

    fn rename(
        &mut self,
        req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        flags: u32,
        reply: ReplyEmpty,
    ) {
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        if flags != 0 {
            reply.error(libc::EINVAL); // 暂不支持 RENAME_EXCHANGE / RENAME_NOREPLACE
            return;
        }
        let core = self.core.clone();
        let name = name.to_string_lossy().into_owned();
        let newname = newname.to_string_lossy().into_owned();
        self.go(async move {
            let (Some(pp), Some(np)) = (core.path_of(parent), core.path_of(newparent)) else {
                reply.error(libc::ENOENT);
                return;
            };
            match core.rename(&pp, &name, &np, &newname).await {
                Ok(()) => reply.ok(),
                Err(en) => reply.error(errno(en)),
            }
        });
    }

    fn destroy(&mut self) {
        // 内核 / FUSE-T 结束会话时会走到这里。日志里出现它，说明挂载是被对端拆掉的，不是我们主动退出。
        tracing::warn!("fuse 会话已结束（destroy）：挂载点被卸载，或 FUSE-T 断开了连接");
    }

    fn forget(&mut self, _req: &Request<'_>, _ino: u64, _nlookup: u64) {}

    // 访达、预览、NFS 客户端会频繁调用下面这些；fuser 默认回 ENOSYS，FUSE-T 对此很敏感，所以显式回应。
    fn access(&mut self, req: &Request<'_>, _ino: u64, _mask: i32, reply: ReplyEmpty) {
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        reply.ok();
    }

    fn fsyncdir(
        &mut self,
        req: &Request<'_>,
        _ino: u64,
        _fh: u64,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        reply.ok();
    }

    fn getxattr(
        &mut self,
        req: &Request<'_>,
        _ino: u64,
        _name: &OsStr,
        _size: u32,
        reply: ReplyXattr,
    ) {
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        reply.error(ENOATTR);
    }

    fn listxattr(&mut self, req: &Request<'_>, _ino: u64, size: u32, reply: ReplyXattr) {
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        if size == 0 {
            reply.size(0);
        } else {
            reply.data(&[]);
        }
    }

    // 不保存扩展属性：设置时假装成功（访达新建文件夹、拷贝文件时会写 FinderInfo 等），读取时报“没有”。
    fn setxattr(
        &mut self,
        req: &Request<'_>,
        _ino: u64,
        _name: &OsStr,
        _value: &[u8],
        _flags: i32,
        _position: u32,
        reply: ReplyEmpty,
    ) {
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        reply.ok();
    }

    fn removexattr(&mut self, req: &Request<'_>, _ino: u64, _name: &OsStr, reply: ReplyEmpty) {
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        reply.error(ENOATTR);
    }

    fn statfs(&mut self, req: &Request<'_>, _ino: u64, reply: ReplyStatfs) {
        if !self.allowed(req) {
            reply.error(libc::EACCES);
            return;
        }
        // 本地端磁盘的真实容量还没有传过来，这里先报一个足够大的假值，避免有的程序因为“没有空间”而拒绝写入
        reply.statfs(1 << 24, 1 << 23, 1 << 23, 1 << 20, 1 << 19, 4096, 255, 4096);
    }
}

/// 只有挂载点的主人（和 root）能访问：服务器上的其他账号一律拒绝。
fn may_access(owner: Owner, uid: u32) -> bool {
    uid == owner.uid || uid == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_owner_and_root_get_in() {
        let o = Owner { uid: 1000, gid: 1000 };
        assert!(may_access(o, 1000));
        assert!(may_access(o, 0));
        assert!(!may_access(o, 1001));
        assert!(!may_access(o, 65534));
    }
}
