//! Windows 文件系统后端：基于 WinFsp（https://winfsp.dev），对应 Linux 上的 fusefs.rs。
//!
//! ⚠️ 状态：这份代码是对照 winfsp-rs 的接口写的，**还没有编译过**。
//! winfsp-rs 的 trait 方法签名在不同版本之间有出入（见各方法上方的“版本相关”注释），
//! 第一次编译时很可能需要按报错微调签名。所有业务逻辑都在 fscore.rs（已被 Linux 验证过），
//! 这里只是薄薄一层翻译，改起来是局部的。
//!
//! WinFsp 的回调跑在它自己的线程池里（不是 tokio 线程），所以直接用 `Handle::block_on`
//! 等待异步的 Core，不需要像 FUSE 那样把 reply 搬进任务里。

use crate::fscore::{Core, FsErr};
use crate::winutil::{alloc_size, filetime_from_ns, split_path, to_rfs_path, wild_match};
use anyhow::anyhow;
use rfs_proto::Entry;
use std::ffi::c_void;
use std::future::Future;
use std::sync::{Arc, Mutex};
use tokio::runtime::Handle;
use tracing::{debug, info, warn};
use windows::Win32::Security::PSECURITY_DESCRIPTOR;
use windows::Win32::Storage::FileSystem::{FILE_ACCESS_RIGHTS, FILE_FLAGS_AND_ATTRIBUTES};
use winfsp::filesystem::{
    DirBuffer, DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext, IoResult,
    OpenFileInfo, VolumeInfo, WideNameInfo,
};
use winfsp::host::{FileSystemHost, VolumeParams};
use winfsp::{FspError, U16CStr};

type FspResult<T> = std::result::Result<T, FspError>;

// ---- NTSTATUS（用数字写死，避免依赖 windows crate 的版本细节）----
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

/// 一个打开的文件或目录。
pub struct RfsFile {
    /// 重命名之后要更新，所以放在锁里。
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
    core: Arc<Core>,
    rt: Handle,
}

impl RfsContext {
    fn run<F: Future>(&self, f: F) -> F::Output {
        self.rt.block_on(f)
    }

    fn stat(&self, path: &str) -> FspResult<Entry> {
        self.run(self.core.stat(path)).map_err(nt)
    }

    fn info_for(&self, path: &str, out: &mut FileInfo) -> FspResult<()> {
        let e = self.stat(path)?;
        fill(out, &e, self.core.ino_for(path));
        Ok(())
    }
}

impl FileSystemContext for RfsContext {
    type FileContext = RfsFile;

    // 版本相关：较新的 winfsp-rs 多一个 resolve_reparse_points 参数；较旧的没有，删掉即可。
    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        _security_descriptor: PSECURITY_DESCRIPTOR,
        _descriptor_len: Option<u64>,
        _resolve_reparse_points: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> FspResult<FileSecurity> {
        let path = to_rfs_path(&file_name.to_string_lossy());
        let e = self.stat(&path)?;
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: 0,
            attributes: if e.is_dir { FILE_ATTRIBUTE_DIRECTORY } else { FILE_ATTRIBUTE_ARCHIVE },
        })
    }

    fn open(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        _granted_access: FILE_ACCESS_RIGHTS,
        file_info: &mut OpenFileInfo,
    ) -> FspResult<RfsFile> {
        let path = to_rfs_path(&file_name.to_string_lossy());
        let e = self.stat(&path)?;
        if e.is_dir && create_options & FILE_NON_DIRECTORY_FILE != 0 {
            return Err(status(STATUS_FILE_IS_A_DIRECTORY));
        }
        if !e.is_dir && create_options & FILE_DIRECTORY_FILE != 0 {
            return Err(status(STATUS_NOT_A_DIRECTORY));
        }
        if !e.is_dir {
            self.run(self.core.open(&path)).map_err(nt)?;
        }
        fill(file_info.as_mut(), &e, self.core.ino_for(&path));
        Ok(RfsFile {
            path: Mutex::new(path),
            is_dir: e.is_dir,
            opened: !e.is_dir,
            dir_buffer: DirBuffer::new(),
        })
    }

    fn close(&self, context: RfsFile) {
        if context.opened {
            self.core.release(&context.path());
        }
    }

    // 版本相关：有的版本里 context 是 &mut。
    fn cleanup(&self, context: &RfsFile, _file_name: Option<&U16CStr>, flags: u32) {
        if flags & FSP_CLEANUP_DELETE == 0 {
            return;
        }
        // WinFsp 先通过 set_delete 确认可以删除，这里才真正执行
        let path = context.path();
        let (parent, name) = split_path(&path);
        if let Err(e) = self.run(self.core.unlink(&parent, &name, context.is_dir)) {
            warn!("delete {path} failed: {e:?}");
        }
    }

    fn set_delete(
        &self,
        context: &RfsFile,
        _file_name: &U16CStr,
        delete_file: bool,
    ) -> FspResult<()> {
        if delete_file && context.is_dir {
            let list = self.run(self.core.list(&context.path())).map_err(nt)?;
            if !list.is_empty() {
                return Err(status(STATUS_DIRECTORY_NOT_EMPTY));
            }
        }
        Ok(())
    }

    fn get_file_info(&self, context: &RfsFile, file_info: &mut FileInfo) -> FspResult<()> {
        self.info_for(&context.path(), file_info)
    }

    // 版本相关：只回传 Windows 不会因此出错的“已处理”。时间、属性我们不支持修改，原样返回当前值。
    fn set_basic_info(
        &self,
        context: &RfsFile,
        _file_attributes: u32,
        _creation_time: u64,
        _last_access_time: u64,
        _last_write_time: u64,
        _change_time: u64,
        file_info: &mut FileInfo,
    ) -> FspResult<()> {
        self.info_for(&context.path(), file_info)
    }

    fn set_file_size(
        &self,
        context: &RfsFile,
        new_size: u64,
        set_allocation_size: bool,
        file_info: &mut FileInfo,
    ) -> FspResult<()> {
        let path = context.path();
        // 只改“分配大小”不影响内容，忽略；只有真正改文件大小才截断/扩展
        if !set_allocation_size {
            self.run(self.core.set_len(&path, new_size)).map_err(nt)?;
        }
        self.info_for(&path, file_info)
    }

    // 版本相关：O_TRUNC 语义（CREATE_ALWAYS / TRUNCATE_EXISTING）。
    fn overwrite(
        &self,
        context: &RfsFile,
        _file_attributes: FILE_FLAGS_AND_ATTRIBUTES,
        _replace_file_attributes: bool,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        file_info: &mut FileInfo,
    ) -> FspResult<()> {
        let path = context.path();
        self.run(self.core.set_len(&path, 0)).map_err(nt)?;
        self.info_for(&path, file_info)
    }

    // 版本相关：返回值有的版本是 Result<u32>，较新的是 Result<IoResult>。
    fn read(&self, context: &RfsFile, buffer: &mut [u8], offset: u64) -> FspResult<IoResult> {
        let path = context.path();
        let data = self
            .run(self.core.read(&path, offset, buffer.len() as u32))
            .map_err(nt)?;
        if data.is_empty() && !buffer.is_empty() {
            return Err(status(STATUS_END_OF_FILE));
        }
        let n = data.len().min(buffer.len());
        buffer[..n].copy_from_slice(&data[..n]);
        Ok(IoResult { bytes_transferred: n as u32, io_pending: false })
    }

    fn write(
        &self,
        context: &RfsFile,
        buffer: &[u8],
        offset: u64,
        write_to_eof: bool,
        constrained_io: bool,
        file_info: &mut FileInfo,
    ) -> FspResult<IoResult> {
        let path = context.path();
        let mut off = offset;
        let mut data = buffer;
        if constrained_io || write_to_eof {
            let size = self.stat(&path)?.size;
            if constrained_io {
                // 受限写：不能超出当前文件大小
                if off >= size {
                    self.info_for(&path, file_info)?;
                    return Ok(IoResult { bytes_transferred: 0, io_pending: false });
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
            self.run(self.core.write(&path, off, data.to_vec())).map_err(nt)?
        };
        self.info_for(&path, file_info)?;
        Ok(IoResult { bytes_transferred: n as u32, io_pending: false })
    }

    fn flush(&self, context: Option<&RfsFile>, file_info: &mut FileInfo) -> FspResult<()> {
        if let Some(ctx) = context {
            if !ctx.is_dir {
                // 写入本来就是直写；这里让本地端 fsync 一下，对应 FlushFileBuffers
                let _ = self.run(self.core.sync(&ctx.path()));
            }
            self.info_for(&ctx.path(), file_info)?;
        }
        Ok(())
    }

    fn create(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        _granted_access: FILE_ACCESS_RIGHTS,
        _file_attributes: FILE_FLAGS_AND_ATTRIBUTES,
        _security_descriptor: Option<&[c_void]>,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        extra_buffer_is_reparse_point: bool,
        file_info: &mut OpenFileInfo,
    ) -> FspResult<RfsFile> {
        if extra_buffer_is_reparse_point {
            return Err(status(STATUS_INVALID_DEVICE_REQUEST)); // 不支持符号链接 / 重解析点
        }
        let path = to_rfs_path(&file_name.to_string_lossy());
        let (parent, name) = split_path(&path);
        let is_dir = create_options & FILE_DIRECTORY_FILE != 0;
        let (ino, e) = if is_dir {
            self.run(self.core.mkdir(&parent, &name, 0o755)).map_err(nt)?
        } else {
            self.run(self.core.create(&parent, &name, 0o644)).map_err(nt)?
        };
        fill(file_info.as_mut(), &e, ino);
        Ok(RfsFile {
            path: Mutex::new(path),
            is_dir,
            opened: !is_dir, // Core::create 已登记了“打开”
            dir_buffer: DirBuffer::new(),
        })
    }

    fn rename(
        &self,
        context: &RfsFile,
        file_name: &U16CStr,
        new_file_name: &U16CStr,
        replace_if_exists: bool,
    ) -> FspResult<()> {
        let from = to_rfs_path(&file_name.to_string_lossy());
        let to = to_rfs_path(&new_file_name.to_string_lossy());
        if !replace_if_exists && self.stat(&to).is_ok() {
            return Err(status(STATUS_OBJECT_NAME_COLLISION));
        }
        let (pp, name) = split_path(&from);
        let (np, nname) = split_path(&to);
        self.run(self.core.rename(&pp, &name, &np, &nname)).map_err(nt)?;
        *context.path.lock().unwrap() = to;
        Ok(())
    }

    // 版本相关：有的版本 context 是 &mut，pattern 的类型也可能是泛型。
    fn read_directory(
        &self,
        context: &RfsFile,
        pattern: Option<&U16CStr>,
        marker: DirMarker,
        buffer: &mut [u8],
    ) -> FspResult<u32> {
        if let Ok(mut lock) = context.dir_buffer.acquire(marker.is_none(), None) {
            let path = context.path();
            let entries = self.run(self.core.list(&path)).map_err(nt)?;
            let pat = pattern.map(|p| p.to_string_lossy());
            let mut add = |name: &str, e: &Entry, id: u64| -> FspResult<()> {
                if let Some(p) = &pat {
                    if !wild_match(p, name) {
                        return Ok(());
                    }
                }
                let mut di = DirInfo::<255>::new();
                fill(di.file_info_mut(), e, id);
                di.set_name(name)?;
                lock.write(&mut di)
            };
            if path != "/" {
                // 非根目录要列出 "." 和 ".."
                let me = self.stat(&path)?;
                add(".", &me, self.core.ino_for(&path))?;
                let parent = split_path(&path).0;
                let up = self.stat(&parent)?;
                add("..", &up, self.core.ino_for(&parent))?;
            }
            for (name, e) in entries.iter() {
                let child = if path == "/" { format!("/{name}") } else { format!("{path}/{name}") };
                add(name, e, self.core.ino_for(&child))?;
            }
        }
        Ok(context.dir_buffer.read(marker, buffer))
    }

    // 版本相关：本地端磁盘的真实容量还没传过来，先报一个很大的假值，免得程序因为“没有空间”拒绝写入。
    fn get_volume_info(&self, out: &mut VolumeInfo) -> FspResult<()> {
        out.total_size = 1 << 40;
        out.free_size = 1 << 39;
        out.set_volume_label("rfs");
        Ok(())
    }
}

// ------------------------------------------------------------------ 挂载

pub struct Mounted {
    host: FileSystemHost<RfsContext>,
}

impl Mounted {
    /// 先停止分发请求，再卸载。
    pub fn unmount(mut self) {
        self.host.stop();
        self.host.unmount();
    }
}

/// `mountpoint` 是盘符（如 `X:`）。调用前要先 `winfsp::winfsp_init_or_die()`。
pub fn mount(core: Arc<Core>, rt: Handle, mountpoint: &str) -> anyhow::Result<Mounted> {
    let mut p = VolumeParams::new();
    p.filesystem_name("rfs")
        .sector_size(4096)
        .sectors_per_allocation_unit(1)
        .max_component_length(255)
        // 与本地端（尤其 Linux）一致：名字区分大小写、保留大小写
        .case_sensitive_search(true)
        .case_preserved_names(true)
        .unicode_on_disk(true)
        // 不做 ACL：所有人可访问
        .persistent_acls(false)
        .post_cleanup_when_modified_only(true)
        // 属性缓存 1 秒，与 Core 的 TTL 一致
        .file_info_timeout(1000);
    debug!("volume params ready");

    let ctx = RfsContext { core, rt };
    // 版本相关：有的版本是 FileSystemHost::new(params, ctx)，有的要先包成 FileSystemParams。
    let mut host = FileSystemHost::new(p, ctx).map_err(|e| anyhow!("create filesystem: {e:?}"))?;
    host.mount(mountpoint).map_err(|e| anyhow!("mount {mountpoint}: {e:?}"))?;
    host.start().map_err(|e| anyhow!("start dispatcher: {e:?}"))?;
    info!("mounted at {mountpoint}");
    Ok(Mounted { host })
}
