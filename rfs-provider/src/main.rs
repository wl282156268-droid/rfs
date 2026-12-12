//! rfs-provider：运行在你自己的电脑上。
//! 主动连向服务器，然后应答服务器发来的文件请求。
//! 按 Ctrl-C 退出时会通知服务器“我是主动离开的”，服务器立刻清空缓存并拒绝访问。

mod exec;
mod profile;
mod watch;

use anyhow::{anyhow, Result};
use rfs_proto::{
    check_exec_cmd, check_exec_entry, check_mount_name, read_frame, InventoryUpdate, write_frame, Code, Entry, Hello, IgnoreRules, MountAt, Op, Reply,
    Request, Response, SetTime, UniHead, BYE_CODE, MAX_READ, MAX_STAT_MANY, PROTO_VERSION, REFUSED_CODE, REPLACED_CODE, VERSION_CODE,
};
use rfs_net::{Conn, Dialer};
use rfs_proto::{ConnectCode, TOKEN_LEN};
use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

// ------------------------------------------------------------------ 错误

#[derive(Debug)]
struct Fail {
    code: Code,
    msg: String,
}

impl Fail {
    fn new(code: Code, msg: impl Into<String>) -> Self {
        Self { code, msg: msg.into() }
    }
}

impl From<std::io::Error> for Fail {
    fn from(e: std::io::Error) -> Self {
        let code = match e.kind() {
            std::io::ErrorKind::NotFound => Code::NotFound,
            std::io::ErrorKind::AlreadyExists => Code::Exists,
            std::io::ErrorKind::PermissionDenied => Code::Denied,
            _ => Code::Io,
        };
        Fail { code, msg: e.to_string() }
    }
}

type R<T> = std::result::Result<T, Fail>;

// ------------------------------------------------------------------ 小工具

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// `YYYYMMDD-HHMMSS`（UTC）。不引入日期库：按公历换算天数。
fn utc_stamp(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // Howard Hinnant 的 civil_from_days
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}{m:02}{d:02}-{:02}{:02}{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

fn mtime_ns(md: &std::fs::Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn mode_of(md: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    md.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn mode_of(md: &std::fs::Metadata) -> u32 {
    if md.is_dir() {
        0o755
    } else {
        0o644
    }
}

fn entry_from(md: &std::fs::Metadata) -> Entry {
    Entry {
        size: md.len(),
        mtime_ns: mtime_ns(md),
        is_dir: md.is_dir(),
        mode: mode_of(md),
        link_target: None,
    }
}

/// 符号链接自身的属性（不跟随）。大小是目标字符串的字节数，权限位按惯例报 0o777。
fn entry_from_link(md: &std::fs::Metadata, target: String) -> Entry {
    Entry {
        size: md.len(),
        mtime_ns: mtime_ns(md),
        is_dir: false,
        mode: 0o777,
        link_target: Some(target),
    }
}

fn entry_of(p: &Path) -> R<Entry> {
    Ok(entry_from(&std::fs::metadata(p)?))
}

/// 创建文件但不截断：已存在时什么都不做，所以重放是安全的。
#[cfg(unix)]
fn create_file(p: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .write(true)
        .create(true)
        .mode(mode & 0o7777)
        .open(p)
        .map(|_| ())
}

#[cfg(not(unix))]
fn create_file(p: &Path, _mode: u32) -> std::io::Result<()> {
    OpenOptions::new().write(true).create(true).open(p).map(|_| ())
}

/// chmod：只取低 9 位。setuid / setgid / sticky 一律丢弃：
/// 服务器上的程序不应该能在你的电脑上造出可提权的文件。非 Unix 没有权限位，接受并忽略。
#[cfg(unix)]
fn set_mode_bits(p: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode & 0o777))
}

#[cfg(not(unix))]
fn set_mode_bits(_p: &Path, _mode: u32) -> std::io::Result<()> {
    Ok(())
}

fn to_system_time(t: SetTime) -> Option<SystemTime> {
    match t {
        SetTime::Omit => None,
        SetTime::Now => Some(SystemTime::now()),
        SetTime::At(ns) if ns >= 0 => Some(UNIX_EPOCH + Duration::from_nanos(ns as u64)),
        SetTime::At(ns) => Some(UNIX_EPOCH - Duration::from_nanos(ns.unsigned_abs())),
    }
}

/// 改访问时间 / 修改时间。Unix 上文件和目录都行；Windows 上只改文件（目录接受并忽略）。
fn apply_times(p: &Path, is_dir: bool, atime: SetTime, mtime: SetTime) -> std::io::Result<()> {
    let mut times = std::fs::FileTimes::new();
    let mut any = false;
    if let Some(t) = to_system_time(atime) {
        times = times.set_accessed(t);
        any = true;
    }
    if let Some(t) = to_system_time(mtime) {
        times = times.set_modified(t);
        any = true;
    }
    if !any {
        return Ok(());
    }
    #[cfg(unix)]
    {
        let _ = is_dir;
        File::open(p)?.set_times(times)
    }
    #[cfg(not(unix))]
    {
        if is_dir {
            return Ok(());
        }
        OpenOptions::new().write(true).open(p)?.set_times(times)
    }
}

/// 创建符号链接。已经存在同样的链接（同一个目标）就当作成功，所以重放是安全的。
#[cfg(unix)]
fn make_symlink(target: &str, p: &Path) -> std::io::Result<()> {
    match std::os::unix::fs::symlink(target, p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => match std::fs::read_link(p) {
            Ok(t) if t.as_os_str() == std::ffi::OsStr::new(target) => Ok(()),
            _ => Err(e),
        },
        Err(e) => Err(e),
    }
}

#[cfg(not(unix))]
fn make_symlink(_target: &str, _p: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "symlinks are not supported here"))
}

/// 文件在 offset 处的内容是否已经等于 data。
fn range_equals(p: &Path, offset: u64, data: &[u8]) -> R<bool> {
    let mut f = File::open(p)?;
    f.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; data.len()];
    match f.read_exact(&mut buf) {
        Ok(()) => Ok(buf == data),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' })
        .collect()
}

/// Windows 文件名规则。服务器端传来的名字来自 Linux，在 Windows 上可能有特殊含义：
/// `:` 会打开 NTFS 备用数据流，`CON`、`NUL` 等是设备名，`\` 是路径分隔符，
/// 结尾的点和空格会被系统悄悄去掉（两个不同的名字变成同一个文件）。一律拒绝。
/// 这个函数本身与平台无关，方便在任何系统上跑测试；只有 Windows 上才会用它过滤。
#[cfg_attr(not(windows), allow(dead_code))]
fn win_name_ok(s: &str) -> bool {
    if s.is_empty() || s.ends_with('.') || s.ends_with(' ') {
        return false;
    }
    if s.chars().any(|c| {
        c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
    }) {
        return false;
    }
    let stem = s
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        return false;
    }
    let b = stem.as_bytes();
    if b.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && b[3].is_ascii_digit()
    {
        return false;
    }
    true
}

#[cfg(windows)]
fn name_ok(n: &std::ffi::OsStr) -> bool {
    n.to_str().map(win_name_ok).unwrap_or(false)
}

#[cfg(not(windows))]
fn name_ok(_: &std::ffi::OsStr) -> bool {
    true
}

/// 等待“用户要我们退出”的信号。
/// Windows 上除了 Ctrl-C，还要处理 Ctrl-Break、关闭控制台窗口、注销和关机：
/// 否则直接点叉关掉窗口时，服务器只会当成掉线并继续等重连，而不是立刻锁住访问。
async fn shutdown_signal() {
    #[cfg(windows)]
    {
        use tokio::signal::windows;
        match (
            windows::ctrl_break(),
            windows::ctrl_close(),
            windows::ctrl_logoff(),
            windows::ctrl_shutdown(),
        ) {
            (Ok(mut brk), Ok(mut close), Ok(mut logoff), Ok(mut down)) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = brk.recv() => {}
                    _ = close.recv() => {}
                    _ = logoff.recv() => {}
                    _ = down.recv() => {}
                }
            }
            _ => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

// ------------------------------------------------------------------ Provider

struct Provider {
    /// 规范化后的导出根目录。
    root: PathBuf,
    /// 记录已处理的最大写序号的文件，放在导出目录之外。
    state_file: PathBuf,
    /// 发生冲突时，被拒绝的写入内容存放的目录，放在导出目录之外。
    conflict_dir: PathBuf,
    applied_seq: u64,
    /// 导出根目录所在设备。其他设备上的目录（挂载在导出目录里的文件系统）不导出，
    /// 否则把 rfs 自己的挂载点导出就会递归。
    #[cfg(unix)]
    root_dev: u64,
    /// `--exclude`：不导出的路径（服务器上看不到，也不能创建）。
    exclude: IgnoreRules,
    /// 冲突时放在原文件旁边的副本：(路径, 基准版本) → (副本的相对路径, 最近一次写入的时间)。
    /// 同一次“整个文件写一遍”被拒绝的多个写入块拼进同一个副本，副本就是服务器想写的内容。
    beside: HashMap<(String, i64), (String, std::time::Instant)>,
}

impl Provider {
    fn new(root: &str, state_dir: &Path) -> Result<Self> {
        let root = std::fs::canonicalize(root)?;
        if !root.is_dir() {
            return Err(anyhow!("export root {} is not a directory", root.display()));
        }
        std::fs::create_dir_all(state_dir)?;
        let state_dir = std::fs::canonicalize(state_dir)?;
        if state_dir.starts_with(&root) {
            return Err(anyhow!(
                "state dir {} must be outside the export root {}",
                state_dir.display(),
                root.display()
            ));
        }
        let conflict_dir = state_dir.join("conflicts");
        std::fs::create_dir_all(&conflict_dir)?;
        let state_file = state_dir.join(format!(
            "{:016x}.seq",
            fnv1a(root.to_string_lossy().as_bytes())
        ));
        let applied_seq = std::fs::read_to_string(&state_file)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        #[cfg(unix)]
        let root_dev = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(&root)?.dev()
        };
        Ok(Self {
            root,
            state_file,
            conflict_dir,
            applied_seq,
            #[cfg(unix)]
            root_dev,
            exclude: IgnoreRules::default(),
            beside: HashMap::new(),
        })
    }

    fn with_exclude(mut self, pats: &[String]) -> Self {
        self.exclude = IgnoreRules::new(pats);
        self
    }

    /// 目录 `rel` 的完整列表（含每项属性）：`ListDir` 和改动推送共用。
    fn list_entries(&self, rel: &str) -> R<BTreeMap<String, Entry>> {
        let dir = self.safe(rel)?;
        let mut out = BTreeMap::new();
        for ent in std::fs::read_dir(&dir)? {
            let ent = ent?;
            let name = ent.file_name().to_string_lossy().into_owned();
            if !self.exclude.is_empty() && self.exclude.matches(&format!("{}/{name}", rel.trim_end_matches('/'))) {
                continue;
            }
            // 符号链接按链接本身列出；目标越界的、读不出属性的直接隐藏
            if let Ok(e) = self.entry_nofollow(&ent.path()) {
                out.insert(name, e);
            }
        }
        Ok(out)
    }

    /// 记录“这个序号已经处理过”。先写临时文件再原子替换，断电不会留下半截文件。
    /// 这里没有对每次操作都 fsync：序号只是去重的优化，真正的保护来自
    /// “所有操作本身幂等”加上“写入前的版本检查”。
    fn commit(&mut self, seq: u64) {
        if seq > self.applied_seq {
            self.applied_seq = seq;
        }
        if let Err(e) = self.persist() {
            warn!("could not persist applied_seq: {e}");
        }
    }

    fn persist(&self) -> std::io::Result<()> {
        let tmp = self.state_file.with_extension("tmp");
        std::fs::write(&tmp, self.applied_seq.to_string())?;
        std::fs::rename(&tmp, &self.state_file)
    }

    // ---- 路径安全 ----

    /// 拒绝 `..`、盘符、绝对路径，返回导出根目录下的拼接路径（尚未解析符号链接）。
    fn join_checked(&self, rel: &str) -> R<PathBuf> {
        if !self.exclude.is_empty() && self.exclude.matches(rel) {
            return Err(Fail::new(Code::NotFound, "no such file"));
        }
        let rel = rel.trim_start_matches('/');
        for c in Path::new(rel).components() {
            match c {
                Component::Normal(name) => {
                    if !name_ok(name) {
                        return Err(Fail::new(Code::Invalid, "file name not allowed on Windows"));
                    }
                }
                Component::CurDir => {}
                _ => return Err(Fail::new(Code::Denied, "path escapes export root")),
            }
        }
        Ok(self.root.join(rel))
    }

    /// 解析符号链接后，必须仍然在导出根目录之内。目标不存在时检查它的父目录。
    fn safe(&self, rel: &str) -> R<PathBuf> {
        let joined = self.join_checked(rel)?;
        let resolved = match std::fs::symlink_metadata(&joined) {
            // 已存在（含符号链接）：完整解析；悬空的符号链接会在这里报 NotFound
            Ok(_) => std::fs::canonicalize(&joined)?,
            Err(_) => {
                let parent = joined
                    .parent()
                    .ok_or_else(|| Fail::new(Code::Invalid, "bad path"))?;
                let name = joined
                    .file_name()
                    .ok_or_else(|| Fail::new(Code::Invalid, "bad path"))?;
                std::fs::canonicalize(parent)?.join(name)
            }
        };
        if !resolved.starts_with(&self.root) {
            return Err(Fail::new(Code::Denied, "path escapes export root"));
        }
        Ok(resolved)
    }

    /// 删除、重命名要作用在“这一项本身”，不能跟随符号链接：只解析父目录。
    fn safe_leaf(&self, rel: &str) -> R<PathBuf> {
        let joined = self.join_checked(rel)?;
        let name = joined
            .file_name()
            .ok_or_else(|| Fail::new(Code::Denied, "cannot operate on the export root"))?;
        let parent = joined
            .parent()
            .ok_or_else(|| Fail::new(Code::Invalid, "bad path"))?;
        let parent = std::fs::canonicalize(parent)?;
        if !parent.starts_with(&self.root) {
            return Err(Fail::new(Code::Denied, "path escapes export root"));
        }
        Ok(parent.join(name))
    }

    // ---- 符号链接与“不跟随”的属性 ----

    /// 符号链接的目标按字面解析后，是否仍然在导出目录之内。
    /// `link_parent`：链接所在的目录，必须是已经规范化、位于导出目录之内的路径。
    /// `strict`（创建时用）：只允许开头的 `..`，之后不能再出现 `..`。
    /// 否则可以先造一个指向根目录的链接 `a/up -> ..`，再造 `s -> a/up/..`，字面上没越界，实际绕出了导出目录，
    /// 被你电脑上跟随链接的程序带到目录之外。显示已有链接时 `strict = false`：字面解析不越界就行。
    fn link_target_inside(&self, link_parent: &Path, target: &Path, strict: bool) -> bool {
        if target.is_absolute() || target.has_root() {
            return false;
        }
        let mut depth: i64 = match link_parent.strip_prefix(&self.root) {
            Ok(rel) => rel.components().count() as i64,
            Err(_) => return false,
        };
        let mut seen_normal = false;
        for c in target.components() {
            match c {
                Component::Normal(_) => {
                    depth += 1;
                    seen_normal = true;
                }
                Component::CurDir => {}
                Component::ParentDir => {
                    if strict && seen_normal {
                        return false;
                    }
                    depth -= 1;
                    if depth < 0 {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        true
    }

    /// 位于 `new_parent` 目录里的链接 `target` 是否安全（不会把跟随它的程序带出导出目录）。
    /// - 严格的字面检查通过（只有开头的 `..`）：安全；
    /// - 绝对路径：只看它实际解析到哪里（`link` 是链接现在的位置，位置不影响绝对路径的解析）；
    /// - 其余（中间带 `..`）：字面不越界、并且从新位置实际解析也在导出目录里（`check_real` 时）。
    fn link_ok_at(&self, link: &Path, new_parent: &Path, target: &Path, check_real: bool) -> bool {
        if target.is_absolute() || target.has_root() {
            return std::fs::canonicalize(link).map(|t| t.starts_with(&self.root)).unwrap_or(false);
        }
        if self.link_target_inside(new_parent, target, true) {
            return true;
        }
        check_real
            && self.link_target_inside(new_parent, target, false)
            && std::fs::canonicalize(new_parent.join(target)).map(|t| t.starts_with(&self.root)).unwrap_or(false)
    }

    /// 重命名 `a` → `b` 之前检查：挪过去之后，它（或它里面）的符号链接还在导出目录之内。
    fn check_links_after_move(&self, a: &Path, b: &Path) -> R<()> {
        let md = std::fs::symlink_metadata(a)?;
        let bparent = b.parent().ok_or_else(|| Fail::new(Code::Invalid, "bad path"))?;
        let denied = |what: &Path| {
            Fail::new(
                Code::Denied,
                format!(
                    "rename refused: symlink {} would point outside the export root at its new location",
                    what.strip_prefix(&self.root).unwrap_or(what).display()
                ),
            )
        };
        if md.file_type().is_symlink() {
            let target = std::fs::read_link(a)?;
            if !self.link_ok_at(a, bparent, &target, true) {
                return Err(denied(a));
            }
            return Ok(());
        }
        if !md.is_dir() {
            return Ok(());
        }
        // 目录：只有挪到更浅的地方，里面链接开头的 `..` 才可能越界；同一层或更深不会。
        let depth = |p: &Path| p.strip_prefix(&self.root).map(|r| r.components().count()).unwrap_or(0);
        if depth(b) >= depth(a) {
            return Ok(());
        }
        #[cfg(unix)]
        let dev = {
            use std::os::unix::fs::MetadataExt;
            md.dev()
        };
        let mut stack = vec![a.to_path_buf()];
        let mut seen = 0usize;
        while let Some(dir) = stack.pop() {
            for ent in std::fs::read_dir(&dir)? {
                let ent = ent?;
                seen += 1;
                if seen > 200_000 {
                    return Err(Fail::new(Code::Denied, "rename refused: directory too large to check for symlinks"));
                }
                let path = ent.path();
                let m = std::fs::symlink_metadata(&path)?;
                if m.file_type().is_symlink() {
                    let target = std::fs::read_link(&path)?;
                    let rel_parent = dir.strip_prefix(a).unwrap_or(Path::new(""));
                    let new_parent = b.join(rel_parent);
                    // 新位置的父目录还不存在，无法实际解析：只接受严格的字面检查（或绝对路径）
                    if !self.link_ok_at(&path, &new_parent, &target, false) {
                        return Err(denied(&path));
                    }
                } else if m.is_dir() {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        if m.dev() != dev {
                            continue; // 挂着别的文件系统：不导出，也不往里走
                        }
                    }
                    stack.push(path);
                }
            }
        }
        Ok(())
    }

    /// 创建符号链接前检查目标。
    fn validate_link_target(&self, link_parent: &Path, target: &str) -> R<()> {
        if target.is_empty() || target.len() > 4096 || target.contains('\0') {
            return Err(Fail::new(Code::Invalid, "bad symlink target"));
        }
        let t = Path::new(target);
        if t.is_absolute() || t.has_root() {
            return Err(Fail::new(Code::Denied, "absolute symlink targets are not allowed"));
        }
        if !self.link_target_inside(link_parent, t, true) {
            return Err(Fail::new(
                Code::Denied,
                "symlink target must stay inside the export root (only leading `..` is allowed)",
            ));
        }
        Ok(())
    }

    /// 指向“这一项本身”的路径；导出根目录本身也算（`safe_leaf` 会拒绝根目录）。
    fn leaf_or_root(&self, rel: &str) -> R<PathBuf> {
        let joined = self.join_checked(rel)?;
        if joined == self.root {
            return Ok(self.root.clone());
        }
        self.safe_leaf(rel)
    }

    /// 不跟随符号链接的属性。目标越界的符号链接当作不存在（隐藏）。
    /// 绝对路径的链接只要实际解析后还在导出目录里，也照常显示（与之前的行为一致）。
    fn entry_nofollow(&self, p: &Path) -> R<Entry> {
        let md = std::fs::symlink_metadata(p)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if md.is_dir() && md.dev() != self.root_dev {
                // 导出目录里挂着别的文件系统（最常见的是 rfs 自己的挂载点）：不导出，避免递归
                return Err(Fail::new(Code::NotFound, "no such file"));
            }
        }
        if md.file_type().is_symlink() {
            let target = std::fs::read_link(p)?;
            let parent = p
                .parent()
                .ok_or_else(|| Fail::new(Code::Invalid, "bad path"))?;
            let inside = self.link_target_inside(parent, &target, false)
                || (target.is_absolute()
                    && std::fs::canonicalize(p)
                        .map(|t| t.starts_with(&self.root))
                        .unwrap_or(false));
            if !inside {
                return Err(Fail::new(Code::NotFound, "no such file"));
            }
            return Ok(entry_from_link(&md, target.to_string_lossy().into_owned()));
        }
        Ok(entry_from(&md))
    }

    fn lstat_entry(&self, rel: &str) -> R<Entry> {
        let p = self.leaf_or_root(rel)?;
        self.entry_nofollow(&p)
    }

    // ---- 只读操作（可并发，持读锁）----

    fn handle_read(&self, op: Op) -> Reply {
        match self.read_inner(op) {
            Ok(r) => r,
            Err(f) => Reply::Failed { code: f.code, msg: f.msg },
        }
    }

    fn read_inner(&self, op: Op) -> R<Reply> {
        match op {
            Op::Stat { path } => Ok(Reply::Stat(self.lstat_entry(&path)?)),
            Op::ListDir { path } => Ok(Reply::Entries(self.list_entries(&path)?)),
            Op::StatMany { paths } => {
                if paths.len() > MAX_STAT_MANY {
                    return Err(Fail::new(Code::Invalid, "too many paths"));
                }
                Ok(Reply::Stats(paths.iter().map(|p| self.lstat_entry(p).map_err(|f| f.code)).collect()))
            }
            Op::Read { path, offset, len } => {
                let p = self.safe(&path)?;
                let mut f = File::open(&p)?;
                let md = f.metadata()?;
                let mtime = mtime_ns(&md);
                f.seek(SeekFrom::Start(offset))?;
                let mut data = Vec::new();
                f.take(len.min(MAX_READ) as u64).read_to_end(&mut data)?;
                Ok(Reply::Data { data, mtime_ns: mtime, size: md.len() })
            }
            Op::Sync { path } => {
                let p = self.safe(&path)?;
                if let Ok(f) = OpenOptions::new().write(true).open(&p) {
                    // std 的 sync_all 在 macOS 上是 F_FULLFSYNC（强制刷盘并清设备缓存），单次可能要几秒，
                    // 还会在持读锁时卡住后面的写入；普通 fsync 就够用。
                    #[cfg(target_os = "macos")]
                    {
                        use std::os::unix::io::AsRawFd;
                        if unsafe { libc::fsync(f.as_raw_fd()) } != 0 {
                            return Err(std::io::Error::last_os_error().into());
                        }
                    }
                    #[cfg(not(target_os = "macos"))]
                    f.sync_all()?;
                }
                Ok(Reply::Done { dup: false, entry: None })
            }
            _ => Err(Fail::new(Code::Invalid, "not a read-only op")),
        }
    }

    // ---- 修改操作（串行，持写锁）----

    fn handle_mut(&mut self, op: Op) -> Reply {
        match self.mut_inner(op) {
            Ok(r) => r,
            Err(f) => Reply::Failed { code: f.code, msg: f.msg },
        }
    }

    /// 序号已处理过：只确认，不再执行。
    fn dup(&self, path: &str) -> R<Reply> {
        let entry = self.lstat_entry(path).ok();
        Ok(Reply::Done { dup: true, entry })
    }

    /// 把被拒绝的写入块放进原文件旁边的 `文件名.rfs-conflict-时间`（UTC），返回它的相对路径。
    /// 同一个文件、同一个基准版本 10 分钟内的被拒写入都拼进同一个副本（按偏移写），
    /// 服务器把整个文件写一遍时，副本就是它想写的完整内容。你在本地、Claude Code 在服务器上都能直接看到它。
    fn save_conflict_beside(&mut self, path: &str, base: i64, offset: u64, data: &[u8]) -> Option<String> {
        let key = (path.to_string(), base);
        let now = std::time::Instant::now();
        self.beside.retain(|_, v| now.duration_since(v.1) < Duration::from_secs(600));
        let rel = match self.beside.get(&key) {
            Some((r, _)) => r.clone(),
            None => {
                let (parent, name) = match path.rsplit_once('/') {
                    Some((p, n)) if !n.is_empty() => (p.to_string(), n.to_string()),
                    _ => return None,
                };
                let stamp = utc_stamp(SystemTime::now());
                let mut chosen = None;
                for i in 0..20 {
                    let suffix = if i == 0 { String::new() } else { format!("-{i}") };
                    let cand = format!("{parent}/{name}.rfs-conflict-{stamp}{suffix}");
                    match self.safe(&cand) {
                        Ok(p) if std::fs::symlink_metadata(&p).is_err() => {
                            chosen = Some(cand);
                            break;
                        }
                        Ok(_) => continue,
                        Err(_) => return None,
                    }
                }
                chosen?
            }
        };
        let abs = self.safe(&rel).ok()?;
        let res = (|| -> std::io::Result<()> {
            let mut f = OpenOptions::new().create(true).write(true).open(&abs)?;
            f.seek(SeekFrom::Start(offset))?;
            f.write_all(data)
        })();
        match res {
            Ok(()) => {
                self.beside.insert(key, (rel.clone(), now));
                Some(rel)
            }
            Err(e) => {
                warn!("could not write the conflict copy next to {path}: {e}");
                None
            }
        }
    }

    fn save_conflict(&self, seq: u64, path: &str, offset: u64, data: &[u8]) {
        let f = self
            .conflict_dir
            .join(format!("{seq}-{offset}-{}", sanitize(path)));
        match std::fs::write(&f, data) {
            Ok(()) => warn!("write conflict on {path}; rejected data saved to {}", f.display()),
            Err(e) => warn!("write conflict on {path}; could not save rejected data: {e}"),
        }
    }

    fn mut_inner(&mut self, op: Op) -> R<Reply> {
        match op {
            Op::Create { path, mode, seq } => {
                if seq <= self.applied_seq {
                    return self.dup(&path);
                }
                let p = self.safe(&path)?;
                create_file(&p, mode)?;
                self.commit(seq);
                Ok(Reply::Done { dup: false, entry: Some(entry_of(&p)?) })
            }
            Op::Mkdir { path, mode, seq } => {
                let _ = mode;
                if seq <= self.applied_seq {
                    return self.dup(&path);
                }
                let p = self.safe(&path)?;
                match std::fs::create_dir(&p) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && p.is_dir() => {}
                    Err(e) => return Err(e.into()),
                }
                self.commit(seq);
                Ok(Reply::Done { dup: false, entry: Some(entry_of(&p)?) })
            }
            Op::Unlink { path, seq } => {
                if seq <= self.applied_seq {
                    return self.dup(&path);
                }
                let p = self.safe_leaf(&path)?;
                match std::fs::remove_file(&p) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
                self.commit(seq);
                Ok(Reply::Done { dup: false, entry: None })
            }
            Op::Rmdir { path, seq } => {
                if seq <= self.applied_seq {
                    return self.dup(&path);
                }
                let p = self.safe_leaf(&path)?;
                match std::fs::read_dir(&p) {
                    Ok(mut it) => {
                        if it.next().is_some() {
                            return Err(Fail::new(Code::NotEmpty, "directory not empty"));
                        }
                        std::fs::remove_dir(&p)?;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
                self.commit(seq);
                Ok(Reply::Done { dup: false, entry: None })
            }
            Op::Rename { from, to, seq } => {
                if seq <= self.applied_seq {
                    return self.dup(&to);
                }
                let a = self.safe_leaf(&from)?;
                let b = self.safe_leaf(&to)?;
                // 搬家之后符号链接的相对目标要从新位置算：原来在里面的链接，挪到浅一层的地方可能就指到了
                // 导出目录之外（你电脑上跟随链接的程序会被带出去）。这种重命名直接拒绝。
                if std::fs::symlink_metadata(&a).is_ok() {
                    self.check_links_after_move(&a, &b)?;
                }
                match std::fs::rename(&a, &b) {
                    Ok(()) => {}
                    // 源已经不在、目标已经在：说明上一次已经执行成功，只是应答丢了
                    Err(e)
                        if e.kind() == std::io::ErrorKind::NotFound
                            && std::fs::symlink_metadata(&b).is_ok() => {}
                    Err(e) => return Err(e.into()),
                }
                self.commit(seq);
                Ok(Reply::Done { dup: false, entry: self.entry_nofollow(&b).ok() })
            }
            Op::SetLen { path, len, base_mtime_ns, seq } => {
                if seq <= self.applied_seq {
                    return self.dup(&path);
                }
                let p = self.safe(&path)?;
                let md = std::fs::metadata(&p)?;
                if let Some(base) = base_mtime_ns {
                    let cur = mtime_ns(&md);
                    if cur != base {
                        // 长度已经是目标值：多半是上一次其实已经执行了，只是序号没来得及保存
                        if md.len() == len {
                            self.commit(seq);
                            return Ok(Reply::Done { dup: true, entry: Some(entry_of(&p)?) });
                        }
                        // 你在本地改过这个文件：不截断（截断会把你的修改清掉），留一个记录
                        self.save_conflict(seq, &path, len, b"");
                        return Ok(Reply::Conflict { current_mtime_ns: cur, saved_as: None });
                    }
                }
                OpenOptions::new().write(true).open(&p)?.set_len(len)?;
                self.commit(seq);
                Ok(Reply::Done { dup: false, entry: Some(entry_of(&p)?) })
            }
            Op::Write { path, offset, data, base_mtime_ns, seq } => {
                if seq <= self.applied_seq {
                    return self.dup(&path);
                }
                let p = self.safe(&path)?;
                let cur = mtime_ns(&std::fs::metadata(&p)?);
                if let Some(base) = base_mtime_ns {
                    if cur != base {
                        // 版本对不上。先看是不是“这次写入其实早就落盘了，只是序号没来得及保存”：
                        if range_equals(&p, offset, &data)? {
                            self.commit(seq);
                            return Ok(Reply::Done { dup: true, entry: Some(entry_of(&p)?) });
                        }
                        // 否则就是你在本地改过这个文件：不覆盖，把被拒绝的数据另存一份，
                        // 并放一份在原文件旁边（看得见的地方）
                        self.save_conflict(seq, &path, offset, &data);
                        let saved_as = self.save_conflict_beside(&path, base, offset, &data);
                        if let Some(s) = &saved_as {
                            warn!("write conflict on {path}: the server's version is in {s}");
                        }
                        return Ok(Reply::Conflict { current_mtime_ns: cur, saved_as });
                    }
                }
                let mut f = OpenOptions::new().write(true).open(&p)?;
                f.seek(SeekFrom::Start(offset))?;
                f.write_all(&data)?;
                drop(f);
                self.commit(seq);
                Ok(Reply::Done { dup: false, entry: Some(entry_of(&p)?) })
            }
            Op::SetMode { path, mode, seq } => {
                if seq <= self.applied_seq {
                    return self.dup(&path);
                }
                let p = self.safe_leaf(&path)?;
                if std::fs::symlink_metadata(&p)?.file_type().is_symlink() {
                    return Err(Fail::new(Code::Invalid, "cannot change the mode of a symlink"));
                }
                set_mode_bits(&p, mode)?;
                self.commit(seq);
                Ok(Reply::Done { dup: false, entry: Some(entry_of(&p)?) })
            }
            Op::SetTimes { path, atime, mtime, base_mtime_ns, seq } => {
                if seq <= self.applied_seq {
                    return self.dup(&path);
                }
                let p = self.leaf_or_root(&path)?;
                let md = std::fs::symlink_metadata(&p)?;
                if md.file_type().is_symlink() {
                    return Err(Fail::new(Code::Invalid, "cannot change the times of a symlink"));
                }
                let cur = mtime_ns(&md);
                if !matches!(mtime, SetTime::Omit) {
                    if let Some(base) = base_mtime_ns {
                        if cur != base {
                            // 版本对不上。先看是不是“其实早就设好了，只是序号没来得及保存”：
                            if let SetTime::At(want) = mtime {
                                if cur == want {
                                    self.commit(seq);
                                    return Ok(Reply::Done { dup: true, entry: Some(entry_of(&p)?) });
                                }
                            }
                            // 否则就是你在本地改过这个文件：不动它
                            return Ok(Reply::Conflict { current_mtime_ns: cur, saved_as: None });
                        }
                    }
                }
                apply_times(&p, md.is_dir(), atime, mtime)?;
                self.commit(seq);
                Ok(Reply::Done { dup: false, entry: Some(entry_of(&p)?) })
            }
            Op::Symlink { path, target, seq } => {
                if seq <= self.applied_seq {
                    return self.dup(&path);
                }
                if cfg!(not(unix)) {
                    return Err(Fail::new(
                        Code::Invalid,
                        "creating symlinks is not supported on this platform",
                    ));
                }
                let p = self.safe_leaf(&path)?;
                let parent = p
                    .parent()
                    .ok_or_else(|| Fail::new(Code::Invalid, "bad path"))?;
                self.validate_link_target(parent, &target)?;
                make_symlink(&target, &p)?;
                self.commit(seq);
                Ok(Reply::Done { dup: false, entry: Some(self.entry_nofollow(&p)?) })
            }
            _ => Err(Fail::new(Code::Invalid, "not a modifying op")),
        }
    }
}

// ------------------------------------------------------------------ QUIC 客户端

/// 解析 `--pin`（实现在 rfs-proto 里，和连接地址共用）。
fn parse_pin(s: &str) -> Result<[u8; 32]> {
    rfs_proto::parse_pin(s).map_err(|e| anyhow!("--pin：{e}"))
}

/// 服务器明确拒绝了我们（协议版本不对、名字被拒、被同名连接顶掉）。
/// 这种情况重试没有意义（还可能和另一个同名的本地端互相顶来顶去），所以直接退出。
#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for Refused {}

/// 拨一次号。直连方式每次都重新解析服务器地址（服务器换了 IP、DNS 刚生效，都不用重启）。
async fn dial(d: &Dialer, target: &Target) -> Result<Conn> {
    match (d, target) {
        (Dialer::Iroh(ep), Target::Iroh(code)) => rfs_net::iroh_connect(ep, code).await,
        (Dialer::Quic(ep), Target::Quic { server, .. }) => {
            let addr = resolve_server(server).await?;
            rfs_net::quic_connect(ep, addr).await
        }
        _ => Err(anyhow!("internal: dialer and target do not match")),
    }
}

/// 服务器该把目录挂在哪里：本地导出目录的绝对路径 + `--mount-at`。
struct MountPlace {
    local_root: String,
    mount_at: MountAt,
    /// 导出目录的 (设备号, inode)，Windows 上是 (0, 0)。
    local_id: (u64, u64),
}

#[cfg(unix)]
fn root_id(root: &Path) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(root).map(|m| (m.dev(), m.ino())).unwrap_or((0, 0))
}
#[cfg(not(unix))]
fn root_id(_root: &Path) -> (u64, u64) {
    (0, 0)
}

/// 本地导出目录的绝对路径，按本地系统平常的写法（Windows 去掉 canonicalize 加的 `\\?\`）。
fn local_root_string(root: &Path) -> String {
    let s = root.to_string_lossy().into_owned();
    if cfg!(windows) {
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{rest}");
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return rest.to_string();
        }
    }
    s
}

/// 单次连接。返回 Ok(true) 表示用户按了 Ctrl-C，应该退出。
async fn session(
    d: &Dialer,
    target: &Target,
    name: &str,
    p: Arc<RwLock<Provider>>,
    ex: Arc<exec::ExecCfg>,
    ignore: &[String],
    watch: bool,
    place: &MountPlace,
    delay: &mut Duration,
) -> Result<bool> {
    let conn = tokio::select! {
        c = dial(d, target) => c?,
        _ = shutdown_signal() => return Ok(true),
    };
    *delay = Duration::from_secs(1); // 连上了，退避时间复位
    info!("connected to {} as {name:?} ({})", target.describe(), conn.path_summary());
    {
        // iroh 可能先走中继，打洞成功后换成直连：过一会儿再记一下实际走的路径
        let c = conn.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            if c.close_reason().is_none() {
                info!("path after 5s: {}", c.path_summary());
            }
        });
    }

    let applied_seq = p.read().unwrap().applied_seq;
    // 本地 PATH 里有哪些命令：服务器据此判断哪些命令在本地跑。扫描 PATH 是磁盘操作，放到阻塞线程
    let mut last_inv = if ex.enabled() {
        tokio::task::spawn_blocking(exec::inventory).await.unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut hello_tx = conn.open_uni().await?;
    write_frame(
        &mut hello_tx,
        &Hello {
            version: PROTO_VERSION,
            applied_seq,
            mount: name.to_string(),
            exec_allow: ex.allow.clone(),
            exec_deny: ex.deny.clone(),
            local_cmds: last_inv.clone(),
            pair_token: target.token(),
            watch,
            ignore: ignore.to_vec(),
            local_root: place.local_root.clone(),
            local_win: cfg!(windows),
            mount_at: place.mount_at,
            local_dev: place.local_id.0,
            local_ino: place.local_id.1,
        },
    )
    .await?;
    hello_tx.finish()?;

    // 改动推送：整棵目录树 + 之后的改动，按顺序走同一条单向流（见 watch.rs）
    if watch {
        let mut notices = watch::start(p.clone(), IgnoreRules::new(ignore));
        let mut wtx = conn.open_uni().await?;
        tokio::spawn(async move {
            if write_frame(&mut wtx, &UniHead::Watch).await.is_err() {
                return;
            }
            while let Some(n) = notices.recv().await {
                if let Err(e) = write_frame(&mut wtx, &n).await {
                    tracing::debug!("推送流结束：{e}");
                    return;
                }
            }
        });
    }

    // 之后每 30 秒看一眼 PATH，装了新工具就告诉服务器（新装的工具不用重启 rfs-provider）
    let mut refresh = tokio::time::interval(Duration::from_secs(30));
    refresh.tick().await; // 第一次立刻返回，跳过

    loop {
        tokio::select! {
            acc = conn.accept_bi() => {
                // 连接断开时这里返回错误，上层会触发重连；
                // 但服务器明确拒绝我们时（见 Refused）不重连，直接把原因告诉用户
                let (mut tx, mut rx) = match acc {
                    Ok(s) => s,
                    Err(closed) => {
                        let fatal = closed
                            .app_code()
                            .map(|code| [VERSION_CODE, REPLACED_CODE, REFUSED_CODE].iter().any(|c| u64::from(*c) == code))
                            .unwrap_or(false);
                        if fatal {
                            return Err(Refused(format!("服务器关闭了连接：{}", closed.reason_text())).into());
                        }
                        return Err(closed.into());
                    }
                };
                let p = p.clone();
                let ex = ex.clone();
                tokio::spawn(async move {
                    let res: Result<()> = async {
                        let req: Request = read_frame(&mut rx).await?;
                        let id = req.id;
                        // 执行命令是一条长流（持续收发），不走下面“一问一答”的路径
                        let op = match req.op {
                            Op::Exec(spec) => {
                                return exec::run(ex, spec, tx, rx).await;
                            }
                            // 服务器的通知（比如实际挂载在哪里）：打印出来就行，不碰文件
                            Op::Note { text } => {
                                info!("服务器：{}", text.chars().filter(|c| !c.is_control()).take(500).collect::<String>());
                                write_frame(&mut tx, &Response { id, reply: Reply::Done { dup: false, entry: None } }).await?;
                                tx.finish()?;
                                return Ok(());
                            }
                            other => other,
                        };
                        // 磁盘读写是阻塞调用，放到阻塞线程池；只读操作并发，修改操作串行
                        let reply = match tokio::task::spawn_blocking(move || {
                            if op.is_read_only() {
                                p.read().unwrap_or_else(|e| e.into_inner()).handle_read(op)
                            } else {
                                p.write().unwrap_or_else(|e| e.into_inner()).handle_mut(op)
                            }
                        })
                        .await
                        {
                            Ok(r) => r,
                            Err(e) => {
                                // 处理函数 panic：立刻回一个错误。否则对端什么也等不到，会反复重试到超时
                                warn!("处理请求时 panic：{e}");
                                Reply::Failed {
                                    code: Code::Io,
                                    msg: format!("provider internal error: {e}"),
                                }
                            }
                        };
                        write_frame(&mut tx, &Response { id, reply }).await?;
                        tx.finish()?;
                        Ok(())
                    }
                    .await;
                    if let Err(e) = res {
                        warn!("request failed: {e}");
                    }
                });
            }
            _ = refresh.tick(), if ex.enabled() => {
                let inv = tokio::task::spawn_blocking(exec::inventory).await.unwrap_or_default();
                if inv != last_inv {
                    last_inv = inv.clone();
                    if let Ok(mut utx) = conn.open_uni().await {
                        let _ = write_frame(&mut utx, &UniHead::Inventory(InventoryUpdate { local_cmds: inv })).await;
                        let _ = utx.finish();
                    }
                }
            }
            _ = shutdown_signal() => {
                info!("leaving on purpose; telling the server to lock down");
                conn.close(BYE_CODE, b"bye");
                d.shutdown().await;
                return Ok(true);
            }
        }
    }
}

const USAGE: &str = concat!(
    "用法：\n",
    "  rfs-provider <连接码> [项目目录] [选项]     第一次：粘贴服务器 rfs-mounter 打印的那一行\n",
    "  rfs-provider                              以后：在连接过的目录里直接运行，沿用上次的设置\n",
    "  rfs-provider history [条数]               列出服务器让你的电脑执行过的命令\n",
    "  rfs-provider rerun [序号]                 在你的电脑上重新运行其中一条（不给序号 = 最后一条；-2 = 倒数第二条）\n",
    "\n",
    "连接码有两种，都由服务器打印，原样粘贴就行（项目目录省略就是当前目录）：\n",
    "  rfs1…                    默认方式（iroh）：两端都不需要公网 IP，能打洞就直连，打不通走中继\n",
    "  rfs://…                  直连方式（服务器用 rfs-mounter -q 启动时）：你的电脑要能访问服务器的 UDP 端口\n",
    "第一次的连接码里带着一次性配对口令（几分钟内有效）；配对过以后不再需要。\n",
    "旧写法仍然可用：rfs-provider <主机:端口> <项目目录> --name <名字> [--pin 指纹]（只能用于已经配对过的电脑）\n",
    "\n",
    "选项：\n",
    "  -n, --name     你的目录在服务器上的名字（没法同路径挂载时出现在 <mount-root>/<名字>）；也可以用环境变量 RFS_NAME。\n",
    "                 都不给就用连接码里的名字或你的系统用户名。只允许字母、数字、-、_、.，且以字母或数字开头\n",
    "  --pin          （直连方式）服务器证书的 SHA-256 指纹；连接地址里已经带了就不用再给。也可以用环境变量 RFS_PIN\n",
    "  --exec         允许服务器在你的电脑上执行【任何命令】（等同于 --exec-allow '*'）\n",
    "  --exec-allow   只允许这些命令，逗号分隔，例如 cargo,npm；写 '*' 表示任何命令。直连方式必须有指纹\n",
    "  --exec-deny    不允许执行的命令，逗号分隔；优先于 --exec-allow（包括 '*'）\n",
    "  --exec-env     除默认清单外，额外放行的环境变量名，逗号分隔（默认只放行 CI、NO_COLOR、RUST_BACKTRACE 等）\n",
    "  --exec-max     同时执行的命令数上限，默认 4\n",
    "  --ignore       再加几条忽略规则，逗号分隔（默认已忽略 node_modules、target、.git/objects 等，none = 不用默认规则）：\n",
    "                 匹配的目录照常能访问，只是不推送改动、不预读，服务器对它们的缓存只信任 1 秒\n",
    "  --exclude      不导出的路径，逗号分隔，例如 secrets,*.pem：服务器上看不到，也不能在那里创建\n",
    "                 规则写法：一段段用 / 分隔，可以含 *；以 / 开头表示从项目目录的根开始，否则任何一层都算\n",
    "  --no-watch     不监视项目目录、不推送改动（服务器照旧每秒重新确认一次文件属性）\n",
    "  --mount-at     服务器上把目录挂在哪里：auto（默认）= 和你电脑上的路径相同，做不到（比如你是 Windows、服务器上\n",
    "                 那个路径已被占用或建不了）就退回 <mount-root>/<名字>；same = 只用相同路径，做不到就不连；\n",
    "                 name = 总是 <mount-root>/<名字>。也可以用环境变量 RFS_MOUNT_AT。服务器也可以用自己的 --mount-at 限制\n",
    "  --no-save      不记住这次的设置\n",
    "  --forget       忘掉这个目录记住的设置，然后退出\n",
    "\n",
    "本机的身份（私钥）保存在 ~/.rfs/endpoint.key（直连方式是 client-cert.der / client-key.der），不要拷给别人。"
);

/// 连到哪里、怎么连。
#[derive(Debug, Clone)]
enum Target {
    /// 默认方式：iroh 连接码
    Iroh(ConnectCode),
    /// 直连 QUIC（`rfs://…` 或旧写法的 主机:端口）
    Quic {
        /// `主机:端口`，主机可以是域名；每次重连都会重新解析
        server: String,
        pin: Option<[u8; 32]>,
        token: Option<[u8; TOKEN_LEN]>,
    },
}

impl Target {
    fn token(&self) -> Option<[u8; TOKEN_LEN]> {
        match self {
            Target::Iroh(c) => c.token,
            Target::Quic { token, .. } => *token,
        }
    }

    fn describe(&self) -> String {
        match self {
            Target::Iroh(c) => format!("server {}", &rfs_proto::hex32(&c.server)[..16]),
            Target::Quic { server, .. } => server.clone(),
        }
    }
}

/// 命令行参数。
#[derive(Debug)]
struct Cli {
    target: Target,
    /// 是否把这次的设置记下来（`--no-save` 关掉）。
    save: bool,
    root: String,
    state_dir: Option<PathBuf>,
    name: String,
    exec_allow: Vec<String>,
    exec_deny: Vec<String>,
    exec_env: Vec<String>,
    exec_max: usize,
    /// `--ignore` 给的规则（不含默认规则；`none` 表示不要默认规则）。
    ignore: Vec<String>,
    /// `--exclude` 给的规则：这些路径不导出。
    exclude: Vec<String>,
    /// `--no-watch`：不监视、不推送改动（服务器照旧只信任 1 秒的缓存）。
    watch: bool,
    /// `--mount-at`：服务器上挂在哪里（默认 auto：同路径，做不到就退回 `<挂载根目录>/<名字>`）。
    mount_at: MountAt,
}

impl Cli {
    /// 实际生效的忽略规则：默认规则 + `--ignore`；`--ignore none` 去掉默认规则。
    fn ignore_rules(&self) -> Vec<String> {
        let mut v: Vec<String> = if self.ignore.iter().any(|x| x == "none") {
            Vec::new()
        } else {
            rfs_proto::DEFAULT_IGNORE.iter().map(|s| s.to_string()).collect()
        };
        v.extend(self.ignore.iter().filter(|x| *x != "none").cloned());
        v
    }
}

/// 取选项的值：`--x v`、`-x v`、`--x=v` 三种写法。不是这个选项返回 `Ok(None)`。
fn opt_value(
    a: &str,
    long: &str,
    short: Option<&str>,
    it: &mut std::vec::IntoIter<String>,
) -> Result<Option<String>> {
    if a == long || short == Some(a) {
        return it
            .next()
            .map(Some)
            .ok_or_else(|| anyhow!("{long} 后面需要一个值\n{USAGE}"));
    }
    if let Some(v) = a.strip_prefix(format!("{long}=").as_str()) {
        return Ok(Some(v.to_string()));
    }
    Ok(None)
}

fn split_list(v: &str) -> Vec<String> {
    v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()
}

/// 解析命令行。`--name`（或 `-n`、`--name=x`）可以出现在任意位置；其余按位置：服务器地址、导出目录、可选的状态目录。
/// `env_name` 是环境变量 RFS_NAME 的值，命令行没给 `--name` 时使用。
fn parse_cli(args: Vec<String>, env_name: Option<String>) -> Result<Cli> {
    let mut name: Option<String> = None;
    let mut pin: Option<String> = None;
    let mut exec_allow: Option<String> = None;
    let mut exec_deny: Option<String> = None;
    let mut exec_env: Option<String> = None;
    let mut exec_max: Option<String> = None;
    let mut exec_flag = false;
    let mut no_save = false;
    let mut no_watch = false;
    let mut ignore: Option<String> = None;
    let mut exclude: Option<String> = None;
    let mut mount_at: Option<String> = None;
    let mut pos: Vec<String> = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        if a == "--exec" {
            exec_flag = true;
        } else if a == "--no-save" {
            no_save = true;
        } else if a == "--no-watch" {
            no_watch = true;
        } else if let Some(v) = opt_value(&a, "--ignore", None, &mut it)? {
            ignore = Some(v);
        } else if let Some(v) = opt_value(&a, "--exclude", None, &mut it)? {
            exclude = Some(v);
        } else if let Some(v) = opt_value(&a, "--mount-at", None, &mut it)? {
            mount_at = Some(v);
        } else if let Some(v) = opt_value(&a, "--name", Some("-n"), &mut it)? {
            name = Some(v);
        } else if let Some(v) = opt_value(&a, "--pin", None, &mut it)? {
            pin = Some(v);
        } else if let Some(v) = opt_value(&a, "--exec-allow", None, &mut it)? {
            exec_allow = Some(v);
        } else if let Some(v) = opt_value(&a, "--exec-deny", None, &mut it)? {
            exec_deny = Some(v);
        } else if let Some(v) = opt_value(&a, "--exec-env", None, &mut it)? {
            exec_env = Some(v);
        } else if let Some(v) = opt_value(&a, "--exec-max", None, &mut it)? {
            exec_max = Some(v);
        } else {
            pos.push(a);
        }
    }
    if pos.is_empty() || pos.len() > 3 {
        return Err(anyhow!(USAGE));
    }
    // 第一个位置参数：iroh 连接码（rfs1…）、rfs:// 连接地址，或者旧写法的 主机:端口
    let first = pos[0].trim();
    let is_code = first.get(..4).map(|p| p.eq_ignore_ascii_case(rfs_proto::CODE_PREFIX)).unwrap_or(false)
        && !first.contains(':');
    let is_url = first.get(..6).map(|p| p.eq_ignore_ascii_case("rfs://")).unwrap_or(false);
    let (target, code_name, root, state_dir) = if is_code {
        let c = rfs_proto::decode_code(first).map_err(|e| anyhow!("{e}\n{USAGE}"))?;
        if pin.is_some() {
            return Err(anyhow!("--pin 只用于直连方式（rfs://…）；连接码本身已经能确认服务器的身份"));
        }
        let n = c.name.clone();
        (Target::Iroh(c), n, pos.get(1).cloned().unwrap_or_else(|| ".".to_string()), pos.get(2).map(PathBuf::from))
    } else if is_url {
        let u = rfs_proto::parse_rfs_url(first).map_err(|e| anyhow!("{e}\n{USAGE}"))?;
        let server = if u.host.contains(':') { format!("[{}]:{}", u.host, u.port) } else { format!("{}:{}", u.host, u.port) };
        let pin = pin.or(u.pin);
        let pin = pin.as_deref().map(parse_pin).transpose()?;
        let t = Target::Quic { server, pin, token: u.token };
        (t, u.name, pos.get(1).cloned().unwrap_or_else(|| ".".to_string()), pos.get(2).map(PathBuf::from))
    } else {
        if pos.len() < 2 {
            return Err(anyhow!(
                "看不懂 {first:?}：请粘贴服务器 rfs-mounter 打印的那一行（rfs1… 或 rfs://…）。\n\
                 旧写法 主机:端口 后面必须跟项目目录\n{USAGE}"
            ));
        }
        let pin = pin.as_deref().map(parse_pin).transpose()?;
        let t = Target::Quic { server: normalize_server(first)?, pin, token: None };
        (t, None, pos[1].clone(), pos.get(2).map(PathBuf::from))
    };

    let name = name
        .or(code_name)
        .or(env_name)
        .ok_or_else(|| anyhow!("缺少名字：用 --name 指定（也可以设置环境变量 RFS_NAME）\n{USAGE}"))?;
    check_mount_name(&name).map_err(|e| anyhow!("名字 {name:?} 不合法：{e}"))?;

    if exec_allow.is_none() && exec_flag {
        exec_allow = Some("*".to_string());
    }
    let exec_allow = exec_allow.as_deref().map(split_list).unwrap_or_default();
    for c in &exec_allow {
        check_exec_entry(c).map_err(|e| anyhow!("--exec-allow 里的 {c:?} 不合法：{e}"))?;
    }
    let exec_deny = exec_deny.as_deref().map(split_list).unwrap_or_default();
    for c in &exec_deny {
        check_exec_cmd(c).map_err(|e| anyhow!("--exec-deny 里的 {c:?} 不合法：{e}"))?;
    }
    let exec_env = exec_env.as_deref().map(split_list).unwrap_or_default();
    for e in &exec_env {
        let ok = !e.is_empty()
            && e.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !e.starts_with(|c: char| c.is_ascii_digit());
        if !ok {
            return Err(anyhow!("--exec-env 里的 {e:?} 不是合法的环境变量名"));
        }
    }
    let exec_max = match exec_max {
        None => 4,
        Some(v) => v
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| anyhow!("--exec-max 必须是正整数"))?,
    };

    let ignore = ignore.as_deref().map(split_list).unwrap_or_default();
    let exclude = exclude.as_deref().map(split_list).unwrap_or_default();
    for (flag, list) in [("--ignore", &ignore), ("--exclude", &exclude)] {
        for x in list {
            if *x != "none" && IgnoreRules::new(&[x]).is_empty() {
                return Err(anyhow!("{flag} 里的 {x:?} 不是合法的规则（不能含 ..、反斜杠或控制字符）"));
            }
        }
    }

    let mount_at = mount_at.or_else(|| std::env::var("RFS_MOUNT_AT").ok().filter(|v| !v.trim().is_empty()));
    let mount_at = match mount_at {
        None => MountAt::Auto,
        Some(v) => MountAt::parse(&v).map_err(|e| anyhow!("--mount-at：{e}"))?,
    };

    Ok(Cli {
        target,
        mount_at,
        save: !no_save,
        ignore,
        exclude,
        watch: !no_watch,
        root,
        state_dir,
        name,
        exec_allow,
        exec_deny,
        exec_env,
        exec_max,
    })
}

/// `rfs-provider history [条数]`
fn history_cmd(args: &[String]) -> Result<()> {
    let n = match args.first() {
        None => 30,
        Some(s) => s.parse::<usize>().ok().filter(|n| *n > 0).ok_or_else(|| anyhow!("用法：rfs-provider history [条数]"))?,
    };
    let f = exec::history_path().ok_or_else(|| anyhow!("找不到用户主目录"))?;
    let entries = rfs_proto::history_read(&f);
    if entries.is_empty() {
        println!("还没有命令历史（{}）。", f.display());
        return Ok(());
    }
    print!("{}", rfs_proto::history_format(&entries, n, rfs_proto::history_now()));
    println!("（这些都是服务器让你的电脑执行过的命令；重新运行：rfs-provider rerun [序号]）");
    Ok(())
}

/// `rfs-provider rerun [序号]`：在你的电脑上，在记录时的目录里重新运行一条。
fn rerun_cmd(args: &[String]) -> Result<()> {
    let f = exec::history_path().ok_or_else(|| anyhow!("找不到用户主目录"))?;
    let entries = rfs_proto::history_read(&f);
    let spec = args.first().map(String::as_str).unwrap_or("");
    let i = rfs_proto::history_pick(entries.len(), spec)
        .ok_or_else(|| anyhow!("没有这一条历史（共 {} 条）。先用 rfs-provider history 看看序号。", entries.len()))?;
    let e = &entries[i];
    eprintln!("重新运行 #{}：{}", i + 1, e.cmdline);
    let mut cmd = match rfs_proto::shell_split(&e.cmdline) {
        Some(argv) if !argv.is_empty() => {
            let mut c = std::process::Command::new(&argv[0]);
            c.args(&argv[1..]);
            c
        }
        // 命令行里有我们不认识的写法：交给系统的 shell
        _ => {
            #[cfg(windows)]
            let mut c = std::process::Command::new("cmd");
            #[cfg(windows)]
            c.args(["/C", &e.cmdline]);
            #[cfg(not(windows))]
            let mut c = std::process::Command::new("sh");
            #[cfg(not(windows))]
            c.args(["-c", &e.cmdline]);
            c
        }
    };
    if std::path::Path::new(&e.cwd).is_dir() {
        cmd.current_dir(&e.cwd);
    }
    let status = cmd.status().map_err(|err| anyhow!("无法运行：{err}"))?;
    std::process::exit(status.code().unwrap_or(1));
}

/// 旧写法里的 `主机:端口`：IP 或域名都行，端口必须有。
fn normalize_server(s: &str) -> Result<String> {
    if s.parse::<SocketAddr>().is_ok() {
        return Ok(s.to_string());
    }
    let (h, p) = s
        .rsplit_once(':')
        .ok_or_else(|| anyhow!("服务器地址要写成 主机:端口（或者 rfs:// 连接地址），当前是 {s:?}\n{USAGE}"))?;
    let host_ok = !h.is_empty()
        && h.len() <= 253
        && h.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'));
    if !host_ok || p.parse::<u16>().ok().filter(|p| *p != 0).is_none() {
        return Err(anyhow!("服务器地址 {s:?} 不合法（要写成 主机:端口）\n{USAGE}"));
    }
    Ok(s.to_string())
}

/// 没有给名字时的默认值：系统用户名（只保留合法的字符）。拿不到或不合法就返回 None，由用户自己给。
fn default_name() -> Option<String> {
    let raw = ["USER", "USERNAME", "LOGNAME"].iter().find_map(|v| std::env::var(v).ok())?;
    let n: String = raw
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '-' })
        .collect();
    check_mount_name(&n).ok().map(|_| n)
}

/// 命令行里有没有位置参数（连接地址或目录）。没有的话，说明用户想沿用这个目录上次的设置。
fn has_positional(args: &[String]) -> bool {
    let takes_value = ["--name", "-n", "--pin", "--exec-allow", "--exec-deny", "--exec-env", "--exec-max"];
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if takes_value.contains(&a.as_str()) {
            it.next();
        } else if !a.starts_with('-') {
            return true;
        }
    }
    false
}

/// 解析服务器地址（含域名）。每次重连都重新解析：服务器换了 IP、DNS 刚生效，都不用重启。优先 IPv4。
async fn resolve_server(server: &str) -> Result<SocketAddr> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host(server)
        .await
        .map_err(|e| anyhow!("无法解析服务器地址 {server}：{e}"))?
        .collect();
    addrs
        .iter()
        .find(|a| a.is_ipv4())
        .or_else(|| addrs.first())
        .copied()
        .ok_or_else(|| anyhow!("服务器地址 {server} 没有解析出任何 IP"))
}

impl Cli {
    /// 转成可以记下来的设置：连接码 / 连接地址（含名字，不含一次性口令）+ 目录 + 选项。
    fn to_profile(&self, root_abs: &str) -> profile::Profile {
        let url = match &self.target {
            Target::Iroh(c) => {
                let mut c = c.clone();
                c.token = None;
                c.name = Some(self.name.clone());
                rfs_proto::encode_code(&c)
            }
            Target::Quic { server, pin, .. } => {
                let (host, port) = match server.rsplit_once(':') {
                    Some((h, p)) => (h.trim_start_matches('[').trim_end_matches(']'), p.parse::<u16>().unwrap_or(rfs_proto::DEFAULT_PORT)),
                    None => (server.as_str(), rfs_proto::DEFAULT_PORT),
                };
                let pin_hex = pin.as_ref().map(rfs_proto::pin_to_hex).unwrap_or_default();
                rfs_proto::format_rfs_url(Some(&self.name), host, port, &pin_hex, None)
            }
        };
        let join = |v: &Vec<String>| if v.is_empty() { None } else { Some(v.join(",")) };
        profile::Profile {
            url,
            root: root_abs.to_string(),
            exec_allow: join(&self.exec_allow),
            exec_deny: join(&self.exec_deny),
            exec_env: join(&self.exec_env),
            exec_max: if self.exec_max == 4 { None } else { Some(self.exec_max.to_string()) },
            ignore: join(&self.ignore),
            exclude: join(&self.exclude),
            mount_at: if self.mount_at == MountAt::Auto { None } else { Some(self.mount_at.as_str().to_string()) },
        }
    }
}

fn default_state_dir() -> Result<PathBuf> {
    // Windows 上优先 USERPROFILE：在 Git Bash 里 HOME 是 /c/Users/xx 这种 POSIX 风格路径，Windows 不认。
    let vars = if cfg!(windows) { ["USERPROFILE", "HOME"] } else { ["HOME", "USERPROFILE"] };
    let home = vars
        .iter()
        .find_map(|v| std::env::var_os(v))
        .ok_or_else(|| anyhow!("cannot find the home directory; pass a state-dir argument"))?;
    Ok(PathBuf::from(home).join(".rfs"))
}

#[tokio::main]
async fn main() -> Result<()> {
    // 日志输出到终端（标准错误）。RFS_LOG=debug / trace 看更详细的日志，和 rfs-mounter 用法一致。
    let level = match std::env::var("RFS_LOG").ok().as_deref() {
        Some("trace") => tracing::Level::TRACE,
        Some("debug") => tracing::Level::DEBUG,
        Some("warn") => tracing::Level::WARN,
        Some("error") => tracing::Level::ERROR,
        _ => tracing::Level::INFO,
    };
    tracing_subscriber::fmt().with_max_level(level).init();
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let cwd = std::fs::canonicalize(".").ok();

    // 命令历史：`history` 列出，`rerun` 在本地重新运行
    match args.first().map(String::as_str) {
        Some("history") => return history_cmd(&args[1..]),
        Some("rerun") => return rerun_cmd(&args[1..]),
        _ => {}
    }

    // `--forget`：忘掉这个目录记住的设置
    if args.iter().any(|a| a == "--forget") {
        let dir = profile::default_dir().ok_or_else(|| anyhow!("找不到用户主目录"))?;
        let target = cwd.clone().ok_or_else(|| anyhow!("无法读取当前目录"))?;
        println!(
            "{}",
            if profile::forget_in(&dir, &target) { "已忘掉这个目录记住的连接设置。" } else { "这个目录没有记住任何设置。" }
        );
        return Ok(());
    }

    // 没有给连接地址和目录：沿用当前目录上次的设置（命令行上的选项排在后面，可以覆盖它们）
    let mut from_profile = false;
    if !has_positional(&args) {
        let saved = match (profile::default_dir(), &cwd) {
            (Some(dir), Some(c)) => profile::load_in(&dir, c),
            _ => None,
        };
        match saved {
            Some(p) => {
                let mut full = p.to_args();
                full.extend(args);
                args = full;
                from_profile = true;
            }
            None => {
                return Err(anyhow!(
                    "这个目录还没有连接过，第一次需要给连接码。\n\
                     在服务器上启动 rfs-mounter（已经在运行就执行 rfs-mounter pair），它会打印一行 rfs-provider rfs1…，\n\
                     在这个目录里把那一行粘贴运行就行。\n\n{USAGE}"
                ));
            }
        }
    }
    let cli = parse_cli(args, std::env::var("RFS_NAME").ok().or_else(default_name))?;
    let state_dir = match cli.state_dir.clone() {
        Some(d) => d,
        None => default_state_dir()?,
    };
    let provider = Arc::new(RwLock::new(Provider::new(&cli.root, &state_dir)?.with_exclude(&cli.exclude)));
    if from_profile {
        info!("沿用这个目录上次的连接设置（{}）；想换：直接给新的连接码；想忘掉：rfs-provider --forget", cli.target.describe());
    }
    // 记住这次的设置（目录用规范化后的绝对路径），下次在这个目录里直接运行 rfs-provider 就行
    if cli.save {
        let root_abs = provider.read().unwrap().root.to_string_lossy().into_owned();
        if let (Some(dir), Ok(real)) = (profile::default_dir(), std::fs::canonicalize(&root_abs)) {
            if let Err(e) = profile::save_in(&dir, &real, &cli.to_profile(&root_abs)) {
                warn!("没能记住这次的设置：{e}");
            }
        }
    }
    info!(
        "exporting {} as {:?}; state in {}; applied_seq={}",
        cli.root,
        cli.name,
        state_dir.display(),
        provider.read().unwrap().applied_seq
    );

    // 直连方式的证书指纹：命令行 / 连接地址优先，其次环境变量 RFS_PIN
    let mut target = cli.target.clone();
    if let Target::Quic { pin, .. } = &mut target {
        if pin.is_none() {
            *pin = std::env::var("RFS_PIN").ok().map(|v| parse_pin(&v)).transpose()?;
        }
        if !cli.exec_allow.is_empty() && pin.is_none() {
            return Err(anyhow!(
                "直连方式下开启命令执行（--exec / --exec-allow）时必须有服务器的证书指纹（连接地址 # 后面那段，或 --pin / RFS_PIN）：\n\
                 没有它就无法确认对面真的是你的服务器，任何人都可能冒充服务器在你的电脑上执行命令。"
            ));
        }
        if pin.is_none() {
            warn!("没有服务器证书指纹：不会验证服务器的身份（只加密链路）。建议用 rfs-mounter 打印的完整连接地址");
        }
    }
    let root_for_exec = provider.read().unwrap().root.clone();
    let ex = Arc::new(exec::ExecCfg::new(
        cli.exec_allow.clone(),
        cli.exec_deny.clone(),
        cli.exec_env.clone(),
        root_for_exec,
        cli.exec_max,
    ));
    if ex.any() {
        warn!(
            "命令执行已开启，范围是【任何命令】：服务器可以在你的电脑上、共享目录里运行任何程序（除了 --exec-deny 里的：{}），\
             相当于让服务器以你的身份执行代码。请只在完全信任服务器、并且已经设置 --pin 时使用。并发上限 {}。",
            if ex.deny.is_empty() { "无".to_string() } else { ex.deny.join(",") },
            cli.exec_max
        );
    } else if ex.enabled() {
        warn!(
            "命令执行已开启：服务器可以在你的电脑上、共享目录里运行这些命令：{}（并发上限 {}）。\
             这些工具本身会执行项目里的任意代码，请只在信任服务器时使用。",
            ex.allow.join(","),
            cli.exec_max
        );
    }

    // 本机身份：iroh 私钥 / 直连用的客户端证书，都存在状态目录里，第一次自动生成
    let dialer = match &target {
        Target::Iroh(code) => {
            let key = rfs_net::load_or_create_secret(&state_dir.join("endpoint.key"))?;
            info!("本机 iroh 公钥 {}", rfs_proto::hex32(key.public().as_bytes()));
            // 只用于测试：强制走中继（不打洞），用来验证中继路径
            let relay_only = std::env::var("RFS_TEST_RELAY_ONLY").map(|v| v == "1").unwrap_or(false);
            Dialer::Iroh(rfs_net::iroh_endpoint(key, &code.relay, None, relay_only).await?)
        }
        Target::Quic { server, pin, .. } => {
            let (cert, key) = rfs_net::load_or_create_cert(&state_dir.join("client-cert.der"), &state_dir.join("client-key.der"))?;
            // 本地端口的地址族跟着服务器走；启动时解析不了（DNS 还没生效、网络没通）不要紧，先按 IPv4，之后每次重连再解析
            let first = resolve_server(server).await;
            if let Err(e) = &first {
                warn!("{e}；会一直重试");
            }
            let local: SocketAddr = if matches!(&first, Ok(a) if a.is_ipv6()) { "[::]:0".parse()? } else { "0.0.0.0:0".parse()? };
            Dialer::Quic(rfs_net::quic_client(local, *pin, cert, key)?)
        }
    };

    // 指数退避加抖动：1 秒起步，每次翻倍，上限 60 秒；连上之后在 session 里复位
    let mut delay = Duration::from_secs(1);
    let ignore = cli.ignore_rules();
    if cli.watch {
        info!("忽略规则（不推送改动、不预读）：{}", if ignore.is_empty() { "无".to_string() } else { ignore.join(", ") });
    }
    let place = {
        let root = provider.read().unwrap().root.clone();
        MountPlace { local_root: local_root_string(&root), mount_at: cli.mount_at, local_id: root_id(&root) }
    };
    match place.mount_at {
        MountAt::Name => info!("服务器上的位置：<挂载根目录>/{}（--mount-at name）", cli.name),
        MountAt::Same => info!("服务器上的位置：和本地相同的 {}，做不到就不连（--mount-at same）", place.local_root),
        MountAt::Auto => info!("服务器上的位置：尽量和本地相同（{}），做不到时退回 <挂载根目录>/{}；连上后服务器会告诉你实际位置", place.local_root, cli.name),
    }
    loop {
        let attempt = async {
            session(&dialer, &target, &cli.name, provider.clone(), ex.clone(), &ignore, cli.watch, &place, &mut delay).await
        }
        .await;
        match attempt {
            Ok(true) => break,
            Ok(false) => {}
            Err(e) => {
                // 服务器明确拒绝：重试没有意义，带着原因退出
                if e.downcast_ref::<Refused>().is_some() {
                    return Err(e);
                }
                warn!("session ended: {e}");
            }
        }
        let jitter_ms = (std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_millis())
            .unwrap_or(0) as u64)
            % (delay.as_millis() as u64 / 5 + 1);
        tokio::select! {
            _ = tokio::time::sleep(delay + Duration::from_millis(jitter_ms)) => {}
            _ = shutdown_signal() => break,
        }
        delay = (delay * 2).min(Duration::from_secs(60));
    }
    Ok(())
}

// ------------------------------------------------------------------ 测试

#[cfg(test)]
impl Cli {
    fn server(&self) -> String {
        match &self.target {
            Target::Quic { server, .. } => server.clone(),
            Target::Iroh(_) => String::new(),
        }
    }
    fn pin(&self) -> Option<[u8; 32]> {
        match &self.target {
            Target::Quic { pin, .. } => *pin,
            Target::Iroh(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!("rfs-test-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn setup() -> (Provider, PathBuf, PathBuf) {
        let root = tmp("root");
        let state = tmp("state");
        let p = Provider::new(root.to_str().unwrap(), &state).unwrap();
        (p, root, state)
    }

    #[test]
    fn windows_name_rules() {
        for bad in ["a:b", "CON", "nul.txt", "com1", "LPT9.log", "x.", "x ", "a\\b", "a*b", ""] {
            assert!(!win_name_ok(bad), "{bad:?} should be rejected");
        }
        for good in ["a.txt", "Console.rs", "com10", "comma", "报告 v2.md", ".gitignore"] {
            assert!(win_name_ok(good), "{good:?} should be accepted");
        }
    }

    #[test]
    fn rejects_parent_dir_escape() {
        let (p, _r, _s) = setup();
        assert!(p.safe("/../etc/passwd").is_err());
        assert!(p.safe("/a/../../x").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape() {
        let (p, root, _s) = setup();
        let outside = tmp("outside");
        std::fs::write(outside.join("secret.txt"), "x").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        assert!(p.safe("/link/secret.txt").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn chmod_strips_special_bits_and_is_idempotent() {
        use std::os::unix::fs::PermissionsExt;
        let (mut p, root, _s) = setup();
        p.handle_mut(Op::Create { path: "/f.sh".into(), mode: 0o644, seq: 1 });
        let r = p.handle_mut(Op::SetMode { path: "/f.sh".into(), mode: 0o4755, seq: 2 });
        let Reply::Done { dup: false, entry: Some(e) } = r else { panic!("{r:?}") };
        assert_eq!(e.mode & 0o7777, 0o755, "setuid 位必须被丢弃");
        let disk = |root: &PathBuf| {
            std::fs::metadata(root.join("f.sh")).unwrap().permissions().mode() & 0o7777
        };
        assert_eq!(disk(&root), 0o755);
        // 重放同一个序号：只确认，不重做
        std::fs::set_permissions(root.join("f.sh"), std::fs::Permissions::from_mode(0o600)).unwrap();
        let r = p.handle_mut(Op::SetMode { path: "/f.sh".into(), mode: 0o755, seq: 2 });
        assert!(matches!(r, Reply::Done { dup: true, .. }));
        assert_eq!(disk(&root), 0o600);
        // 不能改导出根目录的权限
        let r = p.handle_mut(Op::SetMode { path: "/".into(), mode: 0o000, seq: 3 });
        assert!(matches!(r, Reply::Failed { .. }));
    }

    #[test]
    fn set_times_sets_mtime_checks_base_and_recognises_already_applied() {
        let (mut p, root, _s) = setup();
        p.handle_mut(Op::Create { path: "/t.txt".into(), mode: 0o644, seq: 1 });
        let base = mtime_ns(&std::fs::metadata(root.join("t.txt")).unwrap());
        let want: i64 = 1_000_000_000_000_000_000; // 整秒，避免文件系统时间精度的影响
        let set = |mtime: SetTime, seq: u64| Op::SetTimes {
            path: "/t.txt".into(),
            atime: SetTime::Omit,
            mtime,
            base_mtime_ns: Some(base),
            seq,
        };
        let r = p.handle_mut(set(SetTime::At(want), 2));
        let Reply::Done { dup: false, entry: Some(e) } = r else { panic!("{r:?}") };
        assert_eq!(e.mtime_ns, want);
        // 版本对不上（你在本地改过）：拒绝，文件原样
        let r = p.handle_mut(set(SetTime::At(want + 1_000_000_000), 3));
        assert!(matches!(r, Reply::Conflict { .. }), "{r:?}");
        assert_eq!(mtime_ns(&std::fs::metadata(root.join("t.txt")).unwrap()), want);
        // “其实早就设好了，只是序号没来得及保存”：当作已完成
        let r = p.handle_mut(set(SetTime::At(want), 4));
        assert!(matches!(r, Reply::Done { dup: true, .. }), "{r:?}");
        // 只改访问时间不检查版本、也不改修改时间
        let r = p.handle_mut(Op::SetTimes {
            path: "/t.txt".into(),
            atime: SetTime::At(want - 1_000_000_000),
            mtime: SetTime::Omit,
            base_mtime_ns: Some(base),
            seq: 5,
        });
        let Reply::Done { entry: Some(e), .. } = r else { panic!("{r:?}") };
        assert_eq!(e.mtime_ns, want);
    }

    #[cfg(unix)]
    #[test]
    fn set_times_works_on_directories() {
        let (mut p, root, _s) = setup();
        p.handle_mut(Op::Mkdir { path: "/d".into(), mode: 0o755, seq: 1 });
        let want: i64 = 1_000_000_000_000_000_000;
        let r = p.handle_mut(Op::SetTimes {
            path: "/d".into(),
            atime: SetTime::At(want),
            mtime: SetTime::At(want),
            base_mtime_ns: None,
            seq: 2,
        });
        assert!(matches!(r, Reply::Done { dup: false, .. }), "{r:?}");
        assert_eq!(mtime_ns(&std::fs::metadata(root.join("d")).unwrap()), want);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_create_stat_list_and_rules() {
        let (mut p, root, _s) = setup();
        p.handle_mut(Op::Create { path: "/real.txt".into(), mode: 0o644, seq: 1 });
        p.handle_mut(Op::Mkdir { path: "/d".into(), mode: 0o755, seq: 2 });
        let mut seq = 10;
        // 允许：同目录、向下、开头的 ..
        for (path, target) in [("/l1", "real.txt"), ("/d/l2", "../real.txt"), ("/l4", "d")] {
            seq += 1;
            let r = p.handle_mut(Op::Symlink { path: path.into(), target: target.into(), seq });
            let Reply::Done { entry: Some(e), .. } = r else { panic!("{path}: {r:?}") };
            assert_eq!(e.link_target.as_deref(), Some(target));
            assert_eq!(e.size, target.len() as u64);
            assert!(!e.is_dir);
        }
        // 拒绝：绝对路径、越界、先进入再 ..、空目标
        for (path, target) in [
            ("/b1", "/etc/passwd"),
            ("/b2", "../x"),
            ("/b3", "d/../real.txt"),
            ("/d/b4", "../../x"),
            ("/b5", ""),
        ] {
            seq += 1;
            let r = p.handle_mut(Op::Symlink { path: path.into(), target: target.into(), seq });
            assert!(matches!(r, Reply::Failed { .. }), "{path} -> {target:?} 应被拒绝: {r:?}");
            assert!(std::fs::symlink_metadata(root.join(path.trim_start_matches('/'))).is_err());
        }
        // Stat 不跟随链接
        let Reply::Stat(e) = p.handle_read(Op::Stat { path: "/l1".into() }) else { panic!() };
        assert_eq!(e.link_target.as_deref(), Some("real.txt"));
        // 列目录：链接按链接列出
        let Reply::Entries(m) = p.handle_read(Op::ListDir { path: "/".into() }) else { panic!() };
        assert!(m["l1"].is_symlink() && m["l4"].is_symlink() && !m["real.txt"].is_symlink());
        // 同一个序号重放：只确认；同名同目标再建一次：幂等；同名不同目标：已存在
        let r = p.handle_mut(Op::Symlink { path: "/l1".into(), target: "real.txt".into(), seq: 11 });
        assert!(matches!(r, Reply::Done { dup: true, .. }));
        let r = p.handle_mut(Op::Symlink { path: "/l1".into(), target: "real.txt".into(), seq: 90 });
        assert!(matches!(r, Reply::Done { dup: false, .. }), "{r:?}");
        let r = p.handle_mut(Op::Symlink { path: "/l1".into(), target: "d".into(), seq: 91 });
        assert!(matches!(r, Reply::Failed { code: Code::Exists, .. }), "{r:?}");
        // 删除链接只删链接本身
        let r = p.handle_mut(Op::Unlink { path: "/l1".into(), seq: 92 });
        assert!(matches!(r, Reply::Done { .. }));
        assert!(root.join("real.txt").exists());
        assert!(std::fs::symlink_metadata(root.join("l1")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn escaping_local_symlinks_are_hidden_but_inside_ones_are_shown() {
        let (p, root, _s) = setup();
        let outside = tmp("outside2");
        std::os::unix::fs::symlink(&outside, root.join("evil")).unwrap();
        std::os::unix::fs::symlink("../../etc", root.join("evil2")).unwrap();
        std::os::unix::fs::symlink("inside", root.join("ok")).unwrap(); // 悬空，但在目录内
        let Reply::Entries(m) = p.handle_read(Op::ListDir { path: "/".into() }) else { panic!() };
        assert!(!m.contains_key("evil") && !m.contains_key("evil2"));
        assert!(m.contains_key("ok"));
        for n in ["/evil", "/evil2"] {
            let r = p.handle_read(Op::Stat { path: n.into() });
            assert!(matches!(r, Reply::Failed { code: Code::NotFound, .. }), "{n}: {r:?}");
        }
    }

    #[test]
    fn state_dir_inside_root_is_refused() {
        let root = tmp("root2");
        let inner = root.join("state");
        assert!(Provider::new(root.to_str().unwrap(), &inner).is_err());
    }

    #[test]
    fn replayed_seq_is_acknowledged_not_reapplied_and_survives_restart() {
        let (mut p, root, state) = setup();
        let r = p.handle_mut(Op::Create { path: "/a.txt".into(), mode: 0o644, seq: 1 });
        assert!(matches!(r, Reply::Done { dup: false, .. }));
        let w = Op::Write {
            path: "/a.txt".into(),
            offset: 0,
            data: b"hello".to_vec(),
            base_mtime_ns: None,
            seq: 2,
        };
        assert!(matches!(p.handle_mut(w.clone()), Reply::Done { dup: false, .. }));

        // 你之后在本地改了文件；服务器端重放同一个序号，不能覆盖你的修改
        std::fs::write(root.join("a.txt"), "local edit").unwrap();
        assert!(matches!(p.handle_mut(w), Reply::Done { dup: true, .. }));
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "local edit");

        // 本地端重启后，序号从磁盘恢复
        let p2 = Provider::new(root.to_str().unwrap(), &state).unwrap();
        assert_eq!(p2.applied_seq, 2);
    }

    #[test]
    fn stale_base_version_is_a_conflict_and_nothing_is_overwritten() {
        let (mut p, root, state) = setup();
        std::fs::write(root.join("b.txt"), "original").unwrap();
        let cur = entry_of(&root.join("b.txt")).ok().unwrap().mtime_ns;
        let r = p.handle_mut(Op::Write {
            path: "/b.txt".into(),
            offset: 0,
            data: b"server".to_vec(),
            base_mtime_ns: Some(cur - 1_000_000_000), // 服务器端以为的版本比实际旧
            seq: 1,
        });
        assert!(matches!(r, Reply::Conflict { .. }));
        assert_eq!(std::fs::read_to_string(root.join("b.txt")).unwrap(), "original");
        let saved: Vec<_> = std::fs::read_dir(state.join("conflicts")).unwrap().collect();
        assert_eq!(saved.len(), 1);
        // 被拒绝的内容同时放在原文件旁边，应答里带着它的路径
        let Reply::Conflict { saved_as: Some(rel), .. } = r else { panic!("{r:?}") };
        assert!(rel.starts_with("/b.txt.rfs-conflict-"), "{rel}");
        assert_eq!(std::fs::read_to_string(root.join(rel.trim_start_matches('/'))).unwrap(), "server");
    }

    #[test]
    fn truncate_with_stale_base_is_a_conflict_and_keeps_local_changes() {
        let (mut p, root, state) = setup();
        std::fs::write(root.join("t.txt"), "your local edit").unwrap();
        let cur = entry_of(&root.join("t.txt")).ok().unwrap().mtime_ns;
        // 服务器以为的版本比实际旧（你在本地改过）：不截断
        let r = p.handle_mut(Op::SetLen { path: "/t.txt".into(), len: 0, base_mtime_ns: Some(cur - 1_000_000_000), seq: 1 });
        assert!(matches!(r, Reply::Conflict { .. }), "{r:?}");
        assert_eq!(std::fs::read_to_string(root.join("t.txt")).unwrap(), "your local edit");
        assert_eq!(std::fs::read_dir(state.join("conflicts")).unwrap().count(), 1);
        // 版本对得上：照常截断
        let r = p.handle_mut(Op::SetLen { path: "/t.txt".into(), len: 4, base_mtime_ns: Some(cur), seq: 2 });
        assert!(matches!(r, Reply::Done { .. }), "{r:?}");
        assert_eq!(std::fs::read_to_string(root.join("t.txt")).unwrap(), "your");
    }

    #[cfg(unix)]
    #[test]
    fn rename_that_would_make_a_symlink_escape_is_refused() {
        use std::os::unix::fs::symlink;
        let (mut p, root, _s) = setup();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("x"), "x").unwrap();
        symlink("../x", root.join("a/link")).unwrap(); // a/link -> x（在里面）
        // 挪到根目录后 ../x 就指到导出目录外面了
        let r = p.handle_mut(Op::Rename { from: "/a/link".into(), to: "/link".into(), seq: 1 });
        assert!(matches!(r, Reply::Failed { code: Code::Denied, .. }), "{r:?}");
        assert!(root.join("a/link").symlink_metadata().is_ok());
        // 同一层里改名没问题
        let r = p.handle_mut(Op::Rename { from: "/a/link".into(), to: "/a/link2".into(), seq: 2 });
        assert!(matches!(r, Reply::Done { .. }), "{r:?}");
        // 目录里的链接：整个目录挪浅一层也会让它越界
        symlink("../../x", root.join("a/b/deep")).unwrap();
        let r = p.handle_mut(Op::Rename { from: "/a/b".into(), to: "/b".into(), seq: 3 });
        assert!(matches!(r, Reply::Failed { code: Code::Denied, .. }), "{r:?}");
        assert!(root.join("a/b/deep").symlink_metadata().is_ok());
        // 挪到同样深的地方可以
        std::fs::create_dir_all(root.join("c")).unwrap();
        let r = p.handle_mut(Op::Rename { from: "/a/b".into(), to: "/c/b".into(), seq: 4 });
        assert!(matches!(r, Reply::Done { .. }), "{r:?}");
    }

    #[test]
    fn cli_connection_code_form_and_saved_settings_drop_the_token() {
        let code = ConnectCode {
            server: [5; 32],
            relay: rfs_proto::RelayChoice::Default,
            addrs: vec!["192.0.2.1:7000".parse().unwrap()],
            token: Some([9; TOKEN_LEN]),
            name: Some("alice".into()),
        };
        let c = parse_cli(vec![rfs_proto::encode_code(&code)], None).unwrap();
        assert_eq!((c.name.as_str(), c.root.as_str()), ("alice", "."));
        assert!(matches!(&c.target, Target::Iroh(x) if x == &code));
        assert_eq!(c.target.token(), Some([9; TOKEN_LEN]));
        // --name 优先于连接码里的名字；--pin 不能和连接码一起用
        let c2 = parse_cli(vec![rfs_proto::encode_code(&code), "-n".into(), "bob".into()], None).unwrap();
        assert_eq!(c2.name, "bob");
        assert!(parse_cli(vec![rfs_proto::encode_code(&code), "--pin".into(), "ab".repeat(32)], None).is_err());
        // 记住的设置里没有一次性口令，但有名字
        let again = parse_cli(c2.to_profile("/p").to_args(), None).unwrap();
        assert_eq!((again.name.as_str(), again.root.as_str(), again.target.token()), ("bob", "/p", None));
        // 抄错一个字也能发现
        let mut bad = rfs_proto::encode_code(&code);
        bad.replace_range(10..11, if &bad[10..11] == "a" { "b" } else { "a" });
        assert!(parse_cli(vec![bad], None).is_err());
        // 直连地址里的口令
        let tok = "0f".repeat(TOKEN_LEN);
        let u = format!("rfs://carol@h.example:7001#{}.{tok}", "ab".repeat(32));
        let c3 = parse_cli(vec![u], None).unwrap();
        assert_eq!((c3.server(), c3.target.token()), ("h.example:7001".to_string(), Some([0x0f; TOKEN_LEN])));
        assert_eq!(parse_cli(c3.to_profile("/p").to_args(), None).unwrap().target.token(), None);
    }

    #[test]
    fn rename_and_unlink_are_idempotent() {
        let (mut p, root, _s) = setup();
        std::fs::write(root.join("x.txt"), "1").unwrap();
        let r = p.handle_mut(Op::Rename { from: "/x.txt".into(), to: "/y.txt".into(), seq: 1 });
        assert!(matches!(r, Reply::Done { .. }));
        assert!(root.join("y.txt").exists() && !root.join("x.txt").exists());
        let r = p.handle_mut(Op::Unlink { path: "/y.txt".into(), seq: 2 });
        assert!(matches!(r, Reply::Done { .. }));
        // 再来一次（序号更大，模拟应答丢失后以新序号重试的最坏情况）：删除不存在的文件也应成功
        let r = p.handle_mut(Op::Unlink { path: "/y.txt".into(), seq: 3 });
        assert!(matches!(r, Reply::Done { .. }));
    }

    #[test]
    fn cli_name_anywhere() {
        let v = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let c = parse_cli(v(&["1.2.3.4:7000", "/proj", "--name", "alice"]), None).unwrap();
        assert_eq!((c.name.as_str(), c.root.as_str()), ("alice", "/proj"));
        assert!(c.state_dir.is_none());
        let c = parse_cli(v(&["-n", "bob", "1.2.3.4:7000", "/proj", "/st"]), None).unwrap();
        assert_eq!(c.name, "bob");
        assert_eq!(c.state_dir, Some(PathBuf::from("/st")));
        let c0 = parse_cli(v(&["1.2.3.4:7000", "/proj", "--name=x"]), None).unwrap();
        assert_eq!(c0.mount_at, MountAt::Auto);
        let c0 = parse_cli(v(&["1.2.3.4:7000", "/proj", "--name=x", "--mount-at", "name"]), None).unwrap();
        assert_eq!(c0.mount_at, MountAt::Name);
        assert!(parse_cli(v(&["1.2.3.4:7000", "/proj", "--name=x", "--mount-at=nowhere"]), None).is_err());
        let c = parse_cli(v(&["1.2.3.4:7000", "/proj", "--name=carol"]), None).unwrap();
        assert_eq!(c.name, "carol");
        // 命令行优先于环境变量；没有命令行时用环境变量
        let c = parse_cli(v(&["1.2.3.4:7000", "/proj", "--name", "x1"]), Some("envname".into())).unwrap();
        assert_eq!(c.name, "x1");
        let c = parse_cli(v(&["1.2.3.4:7000", "/proj"]), Some("envname".into())).unwrap();
        assert_eq!(c.name, "envname");
    }

    #[test]
    fn cli_exec_and_pin_flags() {
        let v = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let hex = "ab".repeat(32);
        let c = parse_cli(
            v(&[
                "1.2.3.4:7000", "/proj", "--name", "a", "--pin", hex.as_str(),
                "--exec-allow=cargo, npm", "--exec-env", "MY_VAR,B2", "--exec-max=2",
            ]),
            None,
        )
        .unwrap();
        assert_eq!(c.pin(), Some([0xab; 32]));
        assert_eq!(c.exec_allow, vec!["cargo".to_string(), "npm".to_string()]);
        assert_eq!(c.exec_env, vec!["MY_VAR".to_string(), "B2".to_string()]);
        assert_eq!(c.exec_max, 2);
        // 默认：不开启
        let c = parse_cli(v(&["1.2.3.4:7000", "/proj", "--name", "a"]), None).unwrap();
        assert!(c.exec_allow.is_empty() && c.pin().is_none() && c.exec_max == 4);
        // 带前缀和冒号分隔的指纹
        let colon = (0..32).map(|_| "ab").collect::<Vec<_>>().join(":");
        assert_eq!(parse_pin(&format!("sha256:{colon}")).unwrap(), [0xab; 32]);
        // 非法输入
        for bad in [
            &["1.2.3.4:7000", "/p", "--name", "a", "--pin", "abc"][..],
            &["1.2.3.4:7000", "/p", "--name", "a", "--exec-allow", "a/b"][..],
            &["1.2.3.4:7000", "/p", "--name", "a", "--exec-allow", "./x"][..],
            &["1.2.3.4:7000", "/p", "--name", "a", "--exec-env", "A-B"][..],
            &["1.2.3.4:7000", "/p", "--name", "a", "--exec-max", "0"][..],
            &["1.2.3.4:7000", "/p", "--name", "a", "--pin"][..],
        ] {
            assert!(parse_cli(v(bad), None).is_err(), "{bad:?}");
        }
        assert!(parse_pin(&"zz".repeat(32)).is_err());
    }

    #[test]
    fn cli_url_form_and_defaults() {
        let v = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let pin = "cd".repeat(32);
        // 最简单的写法：只有连接地址，目录默认是当前目录；名字和指纹都在地址里
        let c = parse_cli(v(&[&format!("rfs://alice@example.com:7001#{pin}")]), None).unwrap();
        assert_eq!((c.server().as_str(), c.name.as_str(), c.root.as_str()), ("example.com:7001", "alice", "."));
        assert_eq!(c.pin(), Some([0xcd; 32]));
        assert!(c.save && c.exec_allow.is_empty());
        // 指定目录和 state-dir；默认端口
        let c = parse_cli(v(&["rfs://alice@host", "/proj", "/st"]), None).unwrap();
        assert_eq!((c.server().as_str(), c.root.as_str(), c.state_dir), ("host:7000", "/proj", Some(PathBuf::from("/st"))));
        // 没有名字：用后备名字（main 里是系统用户名）；都没有就报错
        assert_eq!(parse_cli(v(&["rfs://host"]), Some("me".into())).unwrap().name, "me");
        assert!(parse_cli(v(&["rfs://host"]), None).is_err());
        // 命令行覆盖地址里的名字和指纹
        let other = "11".repeat(32);
        let c = parse_cli(v(&[&format!("rfs://alice@host#{pin}"), "--name", "bob", "--pin", &other]), None).unwrap();
        assert_eq!((c.name.as_str(), c.pin()), ("bob", Some([0x11; 32])));
        // IPv6
        let c = parse_cli(v(&["rfs://bob@[2001:db8::1]:7000"]), None).unwrap();
        assert_eq!(c.server(), "[2001:db8::1]:7000");
        // --exec = 任何命令；明确的 --exec-allow 优先；--no-save
        let c = parse_cli(v(&[&format!("rfs://a@h#{pin}"), "--exec", "--no-save"]), None).unwrap();
        assert_eq!(c.exec_allow, vec!["*".to_string()]);
        assert!(!c.save);
        let c = parse_cli(v(&[&format!("rfs://a@h#{pin}"), "--exec", "--exec-allow", "cargo"]), None).unwrap();
        assert_eq!(c.exec_allow, vec!["cargo".to_string()]);
        // 旧写法：域名也行
        let c = parse_cli(v(&["srv.example.com:7000", "/proj", "--name", "a"]), None).unwrap();
        assert_eq!(c.server(), "srv.example.com:7000");
        for bad in ["srv.example.com", "srv:0", "srv:99999", "bad host:7000", ":7000"] {
            assert!(parse_cli(v(&[bad, "/proj", "--name", "a"]), None).is_err(), "{bad:?}");
        }
        assert!(parse_cli(v(&["rfs://", "--name", "a"]), None).is_err());
        assert!(parse_cli(v(&["http://x", "/p", "--name", "a"]), None).is_err());
    }

    #[test]
    fn positional_detection_for_saved_settings() {
        let v = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(!has_positional(&v(&[])));
        assert!(!has_positional(&v(&["--exec"])));
        assert!(!has_positional(&v(&["--exec-deny", "rm", "--no-save"])));
        assert!(!has_positional(&v(&["--name", "bob", "--pin", "xx"])));
        assert!(has_positional(&v(&["rfs://h"])));
        assert!(has_positional(&v(&["--exec", "/proj"])));
        assert!(has_positional(&v(&["h:7000", "/p", "--name", "a"])));
    }

    #[test]
    fn saved_profile_reproduces_the_same_settings() {
        let v = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let pin = "ef".repeat(32);
        let c = parse_cli(
            v(&[&format!("rfs://alice@srv.example.com:7001#{pin}"), "/proj", "--exec", "--exec-deny", "rm", "--exec-max", "8"]),
            None,
        )
        .unwrap();
        let p = c.to_profile("/proj");
        // 记下来的东西，原样喂回命令行，得到同样的设置
        let c2 = parse_cli(p.to_args(), None).unwrap();
        assert_eq!((c2.server().as_str(), c2.name.as_str(), c2.root.as_str()), ("srv.example.com:7001", "alice", "/proj"));
        assert_eq!((c2.pin(), c2.exec_allow, c2.exec_deny, c2.exec_max), (c.pin(), c.exec_allow, c.exec_deny, 8));
        // 没有给选项时，不会凭空多出命令执行的权限
        let plain = parse_cli(v(&[&format!("rfs://a@h#{pin}")]), None).unwrap().to_profile("/p");
        assert!(plain.exec_allow.is_none());
        assert!(parse_cli(plain.to_args(), None).unwrap().exec_allow.is_empty());
        // IPv6 地址来回不变
        let c = parse_cli(v(&["rfs://a@[::1]:9"]), None).unwrap();
        assert_eq!(parse_cli(c.to_profile("/p").to_args(), None).unwrap().server(), "[::1]:9");
    }

    #[test]
    fn cli_exec_any_and_deny() {
        let v = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let c = parse_cli(
            v(&["1.2.3.4:7000", "/proj", "--name", "a", "--exec-allow", "*", "--exec-deny", "rm,git"]),
            None,
        )
        .unwrap();
        assert_eq!(c.exec_allow, vec!["*".to_string()]);
        assert_eq!(c.exec_deny, vec!["rm".to_string(), "git".to_string()]);
        // deny 里不能写 *，也不能带路径
        for bad in [
            &["1.2.3.4:7000", "/p", "--name", "a", "--exec-deny", "*"][..],
            &["1.2.3.4:7000", "/p", "--name", "a", "--exec-deny", "a/b"][..],
        ] {
            assert!(parse_cli(v(bad), None).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn cli_rejects_bad_input() {
        let v = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // 缺名字
        assert!(parse_cli(v(&["1.2.3.4:7000", "/proj"]), None).is_err());
        // 名字不合法（路径穿越、含斜杠、空）
        assert!(parse_cli(v(&["1.2.3.4:7000", "/proj", "--name", "../x"]), None).is_err());
        assert!(parse_cli(v(&["1.2.3.4:7000", "/proj", "--name", "a/b"]), None).is_err());
        assert!(parse_cli(v(&["1.2.3.4:7000", "/proj", "--name="]), None).is_err());
        // --name 后面没有值；位置参数个数不对
        assert!(parse_cli(v(&["1.2.3.4:7000", "/proj", "--name"]), None).is_err());
        assert!(parse_cli(v(&["--name", "a"]), None).is_err());
        assert!(parse_cli(v(&["1.2.3.4:7000", "/p", "/s", "/extra", "--name", "a"]), None).is_err());
    }
}
