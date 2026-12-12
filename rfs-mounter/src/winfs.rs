//! Windows 文件系统后端：基于 WinFsp（https://winfsp.dev），对应 Linux 上的 fusefs.rs。
//!
//! 接口已按 winfsp-rs **0.12.6** 的真实源码逐项核对（docs.rs 上 `winfsp/filesystem/context.rs`）：
//! - `FILE_ACCESS_RIGHTS` / `FILE_FLAGS_AND_ATTRIBUTES` 在 winfsp-sys 里就是 `u32`，
//!   所以这里直接写 `u32`，不再依赖 `windows` crate（之前用 windows crate 的同名结构体会类型不匹配）。
//! - `get_security_by_name` 的第二个参数是 `Option<&mut [c_void]>`，没有 `descriptor_len`。
//! - `read` / `write` 直接返回 `Result<u32>`（已处理的字节数），没有 `IoResult`。
//! - `FspError::NTSTATUS` 接受 `i32`。
//!
//! 业务逻辑全部在 fscore.rs（Linux 上验证过），这里只是薄薄一层翻译。
//!
//! 多用户：整个服务器只有一个 WinFsp 卷（盘符 `R:` 或一个目录，如 `C:\rfs`），卷上的第一级目录就是名字
//! （`R:\alice\…`、`R:\bob\…`），和 Linux 的 `<挂载根目录>/<名字>` 一样。每个名字有自己的 Core，
//! 互不影响。卷根目录是虚拟的、只读的，列出当前连着的名字。每个名字的目录带一个安全描述符：
//! 只有它的主人（配对时 `--owner` 指定的账号，默认是运行 rfs-mounter.exe 的账号）、SYSTEM 和管理员能访问。
//! WinFsp 的回调跑在它自己的线程池里（不是 tokio 线程），所以直接用 `Handle::block_on`
//! 等待异步的 Core，不需要像 FUSE 那样把 reply 搬进任务里。
//!
//! 升级 winfsp 大版本（0.13 起）时，trait 签名可能再变，请对照 docs.rs 重新核对。

use crate::fscore::{Core, FsErr};
use crate::winutil::{
    alloc_size, filetime_from_ns, slot_index, split_path, split_route, to_rfs_path, unix_ns_from_filetime,
    wild_match, ROOT_INDEX,
};
use anyhow::anyhow;
use rfs_proto::{Entry, SetTime};
use std::ffi::{c_void, OsStr};
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tokio::runtime::Handle;
use tracing::{debug, info, warn};
use winfsp::filesystem::{
    DirBuffer, DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext, OpenFileInfo,
    VolumeInfo, WideNameInfo,
};
use winfsp::host::{FileSystemHost, VolumeParams};
use winfsp::{FspError, U16CStr};

type FspResult<T> = std::result::Result<T, FspError>;

// ---- NTSTATUS（用数字写死，避免依赖 windows crate）----
const STATUS_END_OF_FILE: i32 = 0xC000_0011u32 as i32;
const STATUS_ACCESS_DENIED: i32 = 0xC000_0022u32 as i32;
const STATUS_OBJECT_NAME_NOT_FOUND: i32 = 0xC000_0034u32 as i32;
const STATUS_OBJECT_NAME_COLLISION: i32 = 0xC000_0035u32 as i32;
const STATUS_INVALID_PARAMETER: i32 = 0xC000_000Du32 as i32;
const STATUS_INVALID_DEVICE_REQUEST: i32 = 0xC000_0010u32 as i32;
const STATUS_FILE_IS_A_DIRECTORY: i32 = 0xC000_00BAu32 as i32;
const STATUS_NOT_A_DIRECTORY: i32 = 0xC000_0103u32 as i32;
const STATUS_DIRECTORY_NOT_EMPTY: i32 = 0xC000_0101u32 as i32;
const STATUS_FILE_INVALID: i32 = 0xC000_0098u32 as i32;
const STATUS_IO_DEVICE_ERROR: i32 = 0xC000_0185u32 as i32;
const STATUS_DEVICE_NOT_CONNECTED: i32 = 0xC000_009Du32 as i32;
const STATUS_NOT_SAME_DEVICE: i32 = 0xC000_00D4u32 as i32;

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x20;
const FILE_DIRECTORY_FILE: u32 = 0x1;
const FILE_NON_DIRECTORY_FILE: u32 = 0x40;
const FSP_CLEANUP_DELETE: u32 = 0x1;

fn nt(e: FsErr) -> FspError {
    FspError::NTSTATUS(match e {
        FsErr::NotFound => STATUS_OBJECT_NAME_NOT_FOUND,
        FsErr::Exists => STATUS_OBJECT_NAME_COLLISION,
        FsErr::Denied => STATUS_ACCESS_DENIED,
        FsErr::NotEmpty => STATUS_DIRECTORY_NOT_EMPTY,
        FsErr::Invalid => STATUS_INVALID_PARAMETER,
        FsErr::Io => STATUS_IO_DEVICE_ERROR,
        FsErr::IsDir => STATUS_FILE_IS_A_DIRECTORY,
        FsErr::Stale => STATUS_FILE_INVALID,
        FsErr::NotConn => STATUS_DEVICE_NOT_CONNECTED,
    })
}

fn status(code: i32) -> FspError {
    FspError::NTSTATUS(code)
}

fn fill(info: &mut FileInfo, e: &Entry, id: u64) {
    info.file_attributes = if e.is_dir { FILE_ATTRIBUTE_DIRECTORY } else { FILE_ATTRIBUTE_ARCHIVE };
    info.reparse_tag = 0;
    info.file_size = if e.is_dir { 0 } else { e.size };
    info.allocation_size = if e.is_dir { 0 } else { alloc_size(e.size) };
    let t = filetime_from_ns(e.mtime_ns);
    info.creation_time = t;
    info.last_access_time = t;
    info.last_write_time = t;
    info.change_time = t;
    info.index_number = id;
    info.hard_links = 0;
    info.ea_size = 0;
}

/// 卷根目录（虚拟目录，只读）。
fn fill_root(info: &mut FileInfo, born: u64) {
    info.file_attributes = FILE_ATTRIBUTE_DIRECTORY;
    info.reparse_tag = 0;
    info.file_size = 0;
    info.allocation_size = 0;
    info.creation_time = born;
    info.last_access_time = born;
    info.last_write_time = born;
    info.change_time = born;
    info.index_number = ROOT_INDEX;
    info.hard_links = 0;
    info.ea_size = 0;
}

/// 一个名字在卷上的部分。
pub struct SlotFs {
    /// 序号，用来让不同名字的文件编号不重复（见 `slot_index`）。
    id: u64,
    core: Arc<Core>,
    /// 这个名字下所有文件共用的安全描述符；None = 不限制访问。
    sd: Option<Vec<u8>>,
}

/// 名字 → SlotFs。Hub 每创建一个名字就登记一个（见 `Router::add`），服务器退出时才去掉。
pub struct Router {
    slots: RwLock<HashMap<String, Arc<SlotFs>>>,
    next: AtomicU64,
    root_sd: Option<Vec<u8>>,
    born: u64,
}

impl Router {
    pub fn new(root_sd: Option<Vec<u8>>) -> Arc<Self> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);
        Arc::new(Self { slots: RwLock::new(HashMap::new()), next: AtomicU64::new(1), root_sd, born: filetime_from_ns(now) })
    }

    /// 让 `R:\<name>` 出现在卷上。丢弃返回值就把它去掉（Hub 卸载时）。
    pub fn add(self: &Arc<Self>, name: &str, core: Arc<Core>, sd: Option<Vec<u8>>) -> RouteGuard {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.slots.write().unwrap().insert(name.to_string(), Arc::new(SlotFs { id, core, sd }));
        RouteGuard { router: self.clone(), name: name.to_string() }
    }

    fn get(&self, name: &str) -> Option<Arc<SlotFs>> {
        self.slots.read().unwrap().get(name).cloned()
    }

    fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.slots.read().unwrap().keys().cloned().collect();
        v.sort();
        v
    }
}

pub struct RouteGuard {
    router: Arc<Router>,
    name: String,
}

impl Drop for RouteGuard {
    fn drop(&mut self) {
        self.router.slots.write().unwrap().remove(&self.name);
    }
}

/// 一个打开的文件或目录。
pub struct RfsFile {
    /// 属于哪个名字；None = 卷根目录。
    slot: Option<Arc<SlotFs>>,
    /// 名字内部的路径（名字的目录本身是 `/`）。重命名之后要更新，所以放在锁里。
    path: Mutex<String>,
    is_dir: bool,
    /// 在 Core 里登记过“打开”（close 时要对应地 release）。
    opened: bool,
    dir_buffer: DirBuffer,
}

impl RfsFile {
    fn path(&self) -> String {
        self.path.lock().unwrap().clone()
    }
}

pub struct RfsContext {
    router: Arc<Router>,
    rt: Handle,
}

/// 一个文件名落在卷上的哪里。
enum Loc {
    Root,
    In(Arc<SlotFs>, String),
}

impl RfsContext {
    fn run<F: Future>(&self, f: F) -> F::Output {
        self.rt.block_on(f)
    }

    fn locate(&self, file_name: &U16CStr) -> FspResult<Loc> {
        let p = to_rfs_path(&file_name.to_string_lossy());
        match split_route(&p) {
            None => Ok(Loc::Root),
            Some((name, inner)) => match self.router.get(name) {
                Some(s) => Ok(Loc::In(s, inner)),
                None => Err(status(STATUS_OBJECT_NAME_NOT_FOUND)),
            },
        }
    }

    /// Windows 服务端看不到符号链接（把它当作不存在）：Windows 没有可以直接对应的语义，
    /// 硬把它显示成普通文件会让大小和内容对不上。
    fn stat(&self, s: &SlotFs, path: &str) -> FspResult<Entry> {
        let e = self.run(s.core.stat(path)).map_err(nt)?;
        if e.is_symlink() {
            return Err(status(STATUS_OBJECT_NAME_NOT_FOUND));
        }
        Ok(e)
    }

    fn index(s: &SlotFs, path: &str) -> u64 {
        slot_index(s.id, s.core.ino_for(path))
    }

    fn info_for(&self, s: &SlotFs, path: &str, out: &mut FileInfo) -> FspResult<()> {
        let e = self.stat(s, path)?;
        fill(out, &e, Self::index(s, path));
        Ok(())
    }

    /// 打开的句柄的属性（卷根目录是虚拟的）。
    fn info_of(&self, f: &RfsFile, out: &mut FileInfo) -> FspResult<()> {
        match &f.slot {
            Some(s) => self.info_for(s, &f.path(), out),
            None => {
                fill_root(out, self.router.born);
                Ok(())
            }
        }
    }

    /// 只有名字里面的普通文件、目录可以改；卷根目录和名字的目录本身不能删、不能改名。
    fn slot_of<'a>(&self, f: &'a RfsFile) -> FspResult<&'a Arc<SlotFs>> {
        f.slot.as_ref().ok_or_else(|| status(STATUS_ACCESS_DENIED))
    }
}

/// 把安全描述符交给 WinFsp。`buf` 为 None 时只报大小。
fn put_sd(sd: Option<&[u8]>, buf: Option<&mut [c_void]>) -> FspResult<u64> {
    let Some(sd) = sd else { return Ok(0) };
    if let Some(buf) = buf {
        if buf.len() < sd.len() {
            // WinFsp 给的缓冲区（通常 1KB 以上）放不下几十字节的描述符，实际不会发生；万一发生，拒绝访问而不是放行
            warn!("security descriptor buffer too small ({} < {})", buf.len(), sd.len());
            return Err(status(STATUS_ACCESS_DENIED));
        }
        // c_void 在 Rust 里占 1 字节，所以切片长度就是字节数
        let dst = unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut u8, sd.len()) };
        dst.copy_from_slice(sd);
    }
    Ok(sd.len() as u64)
}

impl FileSystemContext for RfsContext {
    type FileContext = RfsFile;

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        security_descriptor: Option<&mut [c_void]>,
        _reparse_point_resolver: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> FspResult<FileSecurity> {
        let (sd, is_dir) = match self.locate(file_name)? {
            Loc::Root => (self.router.root_sd.clone(), true),
            Loc::In(s, p) => (s.sd.clone(), self.stat(&s, &p)?.is_dir),
        };
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: put_sd(sd.as_deref(), security_descriptor)?,
            attributes: if is_dir { FILE_ATTRIBUTE_DIRECTORY } else { FILE_ATTRIBUTE_ARCHIVE },
        })
    }

    fn get_security(&self, context: &RfsFile, security_descriptor: Option<&mut [c_void]>) -> FspResult<u64> {
        let sd = match &context.slot {
            Some(s) => s.sd.as_deref(),
            None => self.router.root_sd.as_deref(),
        };
        match sd {
            Some(sd) => put_sd(Some(sd), security_descriptor),
            None => Err(status(STATUS_INVALID_DEVICE_REQUEST)),
        }
    }

    fn open(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        _granted_access: u32,
        file_info: &mut OpenFileInfo,
    ) -> FspResult<RfsFile> {
        let (s, path) = match self.locate(file_name)? {
            Loc::Root => {
                if create_options & FILE_NON_DIRECTORY_FILE != 0 {
                    return Err(status(STATUS_FILE_IS_A_DIRECTORY));
                }
                fill_root(file_info.as_mut(), self.router.born);
                return Ok(RfsFile {
                    slot: None,
                    path: Mutex::new("/".to_string()),
                    is_dir: true,
                    opened: false,
                    dir_buffer: DirBuffer::default(),
                });
            }
            Loc::In(s, p) => (s, p),
        };
        let e = self.stat(&s, &path)?;
        if e.is_dir && create_options & FILE_NON_DIRECTORY_FILE != 0 {
            return Err(status(STATUS_FILE_IS_A_DIRECTORY));
        }
        if !e.is_dir && create_options & FILE_DIRECTORY_FILE != 0 {
            return Err(status(STATUS_NOT_A_DIRECTORY));
        }
        if !e.is_dir {
            self.run(s.core.open(&path)).map_err(nt)?;
        }
        fill(file_info.as_mut(), &e, Self::index(&s, &path));
        Ok(RfsFile {
            slot: Some(s),
            path: Mutex::new(path),
            is_dir: e.is_dir,
            opened: !e.is_dir,
            dir_buffer: DirBuffer::default(),
        })
    }

    fn close(&self, context: RfsFile) {
        if let (true, Some(s)) = (context.opened, &context.slot) {
            s.core.release(&context.path());
        }
    }

    fn cleanup(&self, context: &RfsFile, _file_name: Option<&U16CStr>, flags: u32) {
        if flags & FSP_CLEANUP_DELETE == 0 {
            return;
        }
        // WinFsp 先通过 set_delete 确认可以删除，这里才真正执行
        let Some(s) = &context.slot else { return };
        let path = context.path();
        if path == "/" {
            return;
        }
        let (parent, name) = split_path(&path);
        if let Err(e) = self.run(s.core.unlink(&parent, &name, context.is_dir)) {
            warn!("delete {path} failed: {e:?}");
        }
    }

    fn set_delete(
        &self,
        context: &RfsFile,
        _file_name: &U16CStr,
        delete_file: bool,
    ) -> FspResult<()> {
        if !delete_file {
            return Ok(());
        }
        let s = self.slot_of(context)?;
        let path = context.path();
        if path == "/" {
            return Err(status(STATUS_ACCESS_DENIED)); // 名字的目录本身不能删
        }
        if context.is_dir {
            let list = self.run(s.core.list(&path)).map_err(nt)?;
            if !list.is_empty() {
                return Err(status(STATUS_DIRECTORY_NOT_EMPTY));
            }
        }
        Ok(())
    }

    fn get_file_info(&self, context: &RfsFile, file_info: &mut FileInfo) -> FspResult<()> {
        self.info_of(context, file_info)
    }

    // 支持改访问时间和修改时间（WinFsp 传 0 表示不改）；属性、创建时间忽略，不报错。
    fn set_basic_info(
        &self,
        context: &RfsFile,
        _file_attributes: u32,
        _creation_time: u64,
        last_access_time: u64,
        last_write_time: u64,
        _last_change_time: u64,
        file_info: &mut FileInfo,
    ) -> FspResult<()> {
        let Some(s) = &context.slot else {
            return self.info_of(context, file_info); // 卷根目录：忽略
        };
        let to_set = |ft: u64| match unix_ns_from_filetime(ft) {
            Some(ns) => SetTime::At(ns),
            None => SetTime::Omit,
        };
        let (atime, mtime) = (to_set(last_access_time), to_set(last_write_time));
        let path = context.path();
        if !matches!(atime, SetTime::Omit) || !matches!(mtime, SetTime::Omit) {
            self.run(s.core.set_times(&path, atime, mtime)).map_err(nt)?;
        }
        self.info_for(s, &path, file_info)
    }

    fn set_file_size(
        &self,
        context: &RfsFile,
        new_size: u64,
        set_allocation_size: bool,
        file_info: &mut FileInfo,
    ) -> FspResult<()> {
        let s = self.slot_of(context)?;
        let path = context.path();
        // 只改“分配大小”不影响内容，忽略；只有真正改文件大小才截断/扩展
        if !set_allocation_size {
            self.run(s.core.set_len(&path, new_size)).map_err(nt)?;
        }
        self.info_for(s, &path, file_info)
    }

    // O_TRUNC 语义（CREATE_ALWAYS / TRUNCATE_EXISTING）。
    fn overwrite(
        &self,
        context: &RfsFile,
        _file_attributes: u32,
        _replace_file_attributes: bool,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        file_info: &mut FileInfo,
    ) -> FspResult<()> {
        let s = self.slot_of(context)?;
        let path = context.path();
        self.run(s.core.set_len(&path, 0)).map_err(nt)?;
        self.info_for(s, &path, file_info)
    }

    fn read(&self, context: &RfsFile, buffer: &mut [u8], offset: u64) -> FspResult<u32> {
        let s = context.slot.as_ref().ok_or_else(|| status(STATUS_INVALID_DEVICE_REQUEST))?;
        let path = context.path();
        let data = self
            .run(s.core.read(&path, offset, buffer.len() as u32))
            .map_err(nt)?;
        if data.is_empty() && !buffer.is_empty() {
            return Err(status(STATUS_END_OF_FILE));
        }
        let n = data.len().min(buffer.len());
        buffer[..n].copy_from_slice(&data[..n]);
        Ok(n as u32)
    }

    fn write(
        &self,
        context: &RfsFile,
        buffer: &[u8],
        offset: u64,
        write_to_eof: bool,
        constrained_io: bool,
        file_info: &mut FileInfo,
    ) -> FspResult<u32> {
        let s = self.slot_of(context)?;
        let path = context.path();
        let mut off = offset;
        let mut data = buffer;
        if constrained_io || write_to_eof {
            let size = self.stat(s, &path)?.size;
            if constrained_io {
                // 受限写：不能超出当前文件大小
                if off >= size {
                    self.info_for(s, &path, file_info)?;
                    return Ok(0);
                }
                let room = (size - off) as usize;
                data = &buffer[..buffer.len().min(room)];
            } else {
                off = size;
            }
        }
        let n = if data.is_empty() {
            0
        } else {
            self.run(s.core.write(&path, off, data.to_vec())).map_err(nt)?
        };
        self.info_for(s, &path, file_info)?;
        Ok(n as u32)
    }

    fn flush(&self, context: Option<&RfsFile>, file_info: &mut FileInfo) -> FspResult<()> {
        if let Some(ctx) = context {
            if let (false, Some(s)) = (ctx.is_dir, &ctx.slot) {
                // 写入本来就是直写；这里让本地端 fsync 一下，对应 FlushFileBuffers
                let _ = self.run(s.core.sync(&ctx.path()));
            }
            self.info_of(ctx, file_info)?;
        }
        Ok(())
    }

    fn create(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        _granted_access: u32,
        _file_attributes: u32,
        _security_descriptor: Option<&[c_void]>,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        extra_buffer_is_reparse_point: bool,
        file_info: &mut OpenFileInfo,
    ) -> FspResult<RfsFile> {
        if extra_buffer_is_reparse_point {
            return Err(status(STATUS_INVALID_DEVICE_REQUEST)); // 不支持符号链接 / 重解析点
        }
        // 卷根目录里不能新建（名字由本地端连上来时自动出现）；不存在的名字下面也不能建
        let path = to_rfs_path(&file_name.to_string_lossy());
        let (s, path) = match split_route(&path) {
            None => return Err(status(STATUS_ACCESS_DENIED)),
            Some((_, inner)) if inner == "/" => return Err(status(STATUS_ACCESS_DENIED)),
            Some((name, inner)) => match self.router.get(name) {
                Some(s) => (s, inner),
                None => return Err(status(STATUS_ACCESS_DENIED)),
            },
        };
        let (parent, name) = split_path(&path);
        let is_dir = create_options & FILE_DIRECTORY_FILE != 0;
        let (ino, e) = if is_dir {
            self.run(s.core.mkdir(&parent, &name, 0o755)).map_err(nt)?
        } else {
            self.run(s.core.create(&parent, &name, 0o644)).map_err(nt)?
        };
        fill(file_info.as_mut(), &e, slot_index(s.id, ino));
        Ok(RfsFile {
            slot: Some(s),
            path: Mutex::new(path),
            is_dir,
            opened: !is_dir, // Core::create 已登记了“打开”
            dir_buffer: DirBuffer::default(),
        })
    }

    fn rename(
        &self,
        context: &RfsFile,
        file_name: &U16CStr,
        new_file_name: &U16CStr,
        replace_if_exists: bool,
    ) -> FspResult<()> {
        let s = self.slot_of(context)?;
        let from_full = to_rfs_path(&file_name.to_string_lossy());
        let to_full = to_rfs_path(&new_file_name.to_string_lossy());
        let (Some((fname, from)), Some((tname, to))) = (split_route(&from_full), split_route(&to_full)) else {
            return Err(status(STATUS_ACCESS_DENIED));
        };
        if from == "/" || to == "/" {
            return Err(status(STATUS_ACCESS_DENIED)); // 名字的目录本身不能改名，也不能被顶替
        }
        if fname != tname {
            return Err(status(STATUS_NOT_SAME_DEVICE)); // 不同名字之间：让程序改用复制 + 删除
        }
        if !replace_if_exists && self.stat(s, &to).is_ok() {
            return Err(status(STATUS_OBJECT_NAME_COLLISION));
        }
        let (pp, name) = split_path(&from);
        let (np, nname) = split_path(&to);
        self.run(s.core.rename(&pp, &name, &np, &nname)).map_err(nt)?;
        *context.path.lock().unwrap() = to;
        Ok(())
    }

    fn read_directory(
        &self,
        context: &RfsFile,
        pattern: Option<&U16CStr>,
        marker: DirMarker,
        buffer: &mut [u8],
    ) -> FspResult<u32> {
        // 只在第一次（没有 marker）时把目录内容填进句柄自带的缓冲区；
        // 后面的分页请求直接从缓冲区读。
        if let Ok(lock) = context.dir_buffer.acquire(marker.is_none(), None) {
            let pat = pattern.map(|p| p.to_string_lossy());
            let add = |name: &str, fill_info: &dyn Fn(&mut FileInfo)| -> FspResult<()> {
                if let Some(p) = &pat {
                    if !wild_match(p, name) {
                        return Ok(());
                    }
                }
                let mut di: DirInfo<255> = DirInfo::new();
                fill_info(di.file_info_mut());
                di.set_name(name)?;
                lock.write(&mut di)
            };
            let born = self.router.born;
            match &context.slot {
                None => {
                    // 卷根目录：当前有哪些名字
                    for name in self.router.names() {
                        let Some(s) = self.router.get(&name) else { continue };
                        // 名字的目录对不是主人的人也列出来（进不进得去由它的安全描述符决定）；
                        // 本地端暂时断开时拿不到属性，就显示成一个空目录
                        match self.run(s.core.stat("/")) {
                            Ok(e) => add(&name, &|i| fill(i, &e, Self::index(&s, "/")))?,
                            Err(_) => add(&name, &|i| {
                                fill_root(i, born);
                                i.index_number = Self::index(&s, "/");
                            })?,
                        }
                    }
                }
                Some(s) => {
                    let path = context.path();
                    let entries = self.run(s.core.list(&path)).map_err(nt)?;
                    // 卷上的每个目录都不是根目录，都要列出 "." 和 ".."
                    let me = self.stat(s, &path)?;
                    add(".", &|i| fill(i, &me, Self::index(s, &path)))?;
                    if path == "/" {
                        add("..", &|i| fill_root(i, born))?;
                    } else {
                        let parent = split_path(&path).0;
                        let up = self.stat(s, &parent)?;
                        add("..", &|i| fill(i, &up, Self::index(s, &parent)))?;
                    }
                    for (name, e) in entries.iter() {
                        if e.is_symlink() {
                            continue; // 见 stat() 的说明
                        }
                        let child = if path == "/" { format!("/{name}") } else { format!("{path}/{name}") };
                        add(name.as_str(), &|i| fill(i, e, Self::index(s, &child)))?;
                    }
                }
            }
        }
        Ok(context.dir_buffer.read(marker, buffer))
    }

    // 本地端磁盘的真实容量还没传过来，先报一个很大的假值，免得程序因为“没有空间”拒绝写入。
    fn get_volume_info(&self, out: &mut VolumeInfo) -> FspResult<()> {
        out.total_size = 1 << 40;
        out.free_size = 1 << 39;
        Ok(())
    }
}

// ------------------------------------------------------------------ 挂载

pub struct Mounted {
    host: FileSystemHost<RfsContext>,
}

impl Mounted {
    /// 丢弃 host 就是停止分发请求并卸载（winfsp-rs 的 Drop 负责）。
    pub fn unmount(self) {
        drop(self.host);
    }
}

/// `mountpoint` 是盘符（如 `X:`）或一个不存在的目录。调用前要先 `winfsp::winfsp_init_or_die()`。
/// 名字由 `router.add` 随时加进来。
pub fn mount(router: Arc<Router>, rt: Handle, mountpoint: &str) -> anyhow::Result<Mounted> {
    let mut p = VolumeParams::new();
    p.filesystem_name("rfs")
        .sector_size(4096)
        .sectors_per_allocation_unit(1)
        .max_component_length(255)
        // 与本地端（尤其 Linux）一致：名字区分大小写、保留大小写
        .case_sensitive_search(true)
        .case_preserved_names(true)
        .unicode_on_disk(true)
        // 访问控制：每个名字的目录只给它的主人（安全描述符见 Router / SlotFs）
        .persistent_acls(true)
        .post_cleanup_when_modified_only(true)
        // 属性缓存 1 秒，与 Core 的 TTL 一致
        .file_info_timeout(1000);
    debug!("volume params ready");

    let ctx = RfsContext { router, rt };
    let mut host = FileSystemHost::new(p, ctx).map_err(|e| anyhow!("create filesystem: {e:?}"))?;
    host.mount(OsStr::new(mountpoint))
        .map_err(|e| anyhow!("mount {mountpoint}: {e:?}"))?;
    host.start().map_err(|e| anyhow!("start dispatcher: {e:?}"))?;
    info!("mounted at {mountpoint}");
    Ok(Mounted { host })
}
