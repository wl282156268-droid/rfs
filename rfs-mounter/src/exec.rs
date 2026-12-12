//! 命令转发（Linux、macOS 与 Windows 服务端）：本机上的 `rfs-run` 把“在某个目录里运行某命令”的请求发到这里，
//! 这里判断它是否在挂载目录之内，是的话就通过 QUIC 交给对应的本地端去执行，并把输出实时转回去。
//!
//! 能不能在本地执行，完全由本地端在握手里声明的白名单（`rfs-provider --exec-allow`）决定；
//! 不在挂载目录里、没开启、不在白名单里，一律回复 `Fallback`，由 `rfs-run` 在服务器上照常运行——
//! 所以没有开启这个功能时，服务器上的体验和以前完全一样。`RFS_EXEC_STRICT=1` 时，挂载目录里本该在本地执行的命令
//! 在本地端不可用时报错，不退回服务器（见 [`strict`]）。
//!
//! 第一个开启了命令执行的本地端连上来时，自动运行一次 `rfs-mounter run setup --auto`（[`ensure_setup`]），不用再手动设置。
//!
//! 本机通道：
//!   - Linux：unix socket，默认权限 0600（只有运行 rfs-mounter 的用户能用）。
//!     如果 rfs-mounter 用 root 运行、而你用另一个用户登录，设置 `RFS_EXEC_SOCK_MODE=666`（或 660 加合适的组）。
//!   - Windows：命名管道 `\\.\pipe\rfs-exec-<用户名>`（`RFS_EXEC_PIPE` 可改）。管道的默认权限只允许
//!     创建者、管理员和 SYSTEM 写入，并且拒绝远程客户端，所以只有同一台机器上的同一用户（或管理员）能用。

use crate::hub::{Hub, Slot};
use crate::net::NetErr;
use anyhow::{anyhow, Result};
use rfs_proto::{
    check_mount_name, exec_cmd_name, exec_routes_local, locate_windows, read_frame, write_frame, ExecIn, ExecOut, ExecSpec,
    Op, Request, ShimRequest, PROTO_VERSION,
};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tracing::{info, warn};

pub struct ExecServer {
    task: tokio::task::JoinHandle<()>,
    /// 退出时要删掉的文件（Linux 的 socket 文件和它旁边的 .root 文件）。
    cleanup: Vec<PathBuf>,
}

impl ExecServer {
    pub fn stop(self) {
        self.task.abort();
        for p in &self.cleanup {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// 当前所有挂载点（Linux / macOS），`listen::start` 时从 Hub 取来；hook_watch 用它。
#[cfg(unix)]
static MOUNT_PATHS: std::sync::OnceLock<tokio::sync::watch::Receiver<Vec<String>>> = std::sync::OnceLock::new();

#[cfg(target_os = "linux")]
fn mount_paths() -> Vec<PathBuf> {
    MOUNT_PATHS.get().map(|r| r.borrow().iter().map(PathBuf::from).collect()).unwrap_or_default()
}

/// 只在服务器上运行的命令的追加清单（`RFS_SERVER_ONLY=a,b`），在默认清单之外。
pub fn server_only_extra() -> Vec<String> {
    env_list("RFS_SERVER_ONLY")
}

fn env_list(var: &str) -> Vec<String> {
    std::env::var(var)
        .map(|v| v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect())
        .unwrap_or_default()
}

/// 环境变量是不是“打开”（设置了，并且不是 0 / false / no / off / 空）。
fn env_on(var: &str) -> bool {
    match std::env::var(var) {
        Ok(v) => !matches!(v.trim().to_ascii_lowercase().as_str(), "" | "0" | "false" | "no" | "off"),
        Err(_) => false,
    }
}

/// 严格模式（`RFS_EXEC_STRICT=1`）：当前目录在挂载里、命令也该在本地执行，但本地端没连上 / 没开启命令执行时，
/// 直接报错，而不是悄悄在服务器上运行。shell、包装器这类“只在服务器上运行”的命令不受影响（否则 `bash -c` 都跑不了）。
pub fn strict() -> bool {
    env_on("RFS_EXEC_STRICT")
}

// ------------------------------------------------------------------ 自动设置

/// 自动设置只做一次（同一个 rfs-mounter 进程里）；完成后才能生成代理（代理目录和 rfs-run 都是 setup 建的）。
static SETUP: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

/// rfs-mounter 自己：命令代理（原来的 rfs-run）已经合并进来，`rfs-mounter run setup` 就是原来的 `rfs-run setup`。
fn self_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    exe.is_file().then_some(exe)
}

/// 第一个开启了命令执行的本地端连上来时调用：自动运行一次 `rfs-mounter run setup --auto`
/// （把自己复制一份到代理目录、命名为 rfs-run；Linux 编译并启用钩子；三个平台都会写好 PATH / shell 集成脚本）。
/// setup 可以重复运行，`--auto` 在内容没变时什么都不做。`RFS_AUTO_SETUP=0` 关掉，改为手动运行 `rfs-mounter run setup`。
/// `mount_root`：挂载根目录（Linux / macOS 的钩子、Windows PowerShell 的命令查找回调要拦截的目录）。
pub async fn ensure_setup(mount_root: Option<PathBuf>) {
    SETUP
        .get_or_init(|| async move {
            run_auto_setup(mount_root.clone()).await;
            #[cfg(target_os = "linux")]
            if let Some(root) = mount_root {
                hook_watch::start(root);
            }
        })
        .await;
}

async fn run_auto_setup(mount_root: Option<PathBuf>) {
    if std::env::var("RFS_AUTO_SETUP").map(|v| matches!(v.trim(), "0" | "false" | "no" | "off")).unwrap_or(false) {
        info!("RFS_AUTO_SETUP=0：不自动设置；需要时请手动运行 rfs-mounter run setup");
        return;
    }
    let Some(bin) = self_exe() else {
        warn!("找不到 rfs-mounter 自己的路径，没法自动设置“在本地执行命令”；请手动运行 rfs-mounter run setup");
        return;
    };
    let mut cmd = tokio::process::Command::new(&bin);
    cmd.arg("run");
    cmd.arg("setup").arg("--auto");
    if let Some(r) = &mount_root {
        cmd.arg("--mount-root").arg(r);
    }
    cmd.stdin(std::process::Stdio::null()).kill_on_drop(true);
    info!("自动设置“在本地执行命令”：{} run setup --auto", bin.display());
    // 编译钩子可能要几秒；给足时间，但不能让它永远挂着
    match tokio::time::timeout(Duration::from_secs(180), cmd.output()).await {
        Ok(Ok(out)) => {
            for line in String::from_utf8_lossy(&out.stdout).lines().chain(String::from_utf8_lossy(&out.stderr).lines()) {
                if !line.trim().is_empty() {
                    info!("rfs-run setup: {line}");
                }
            }
            if !out.status.success() {
                warn!("自动设置没有完成（rfs-run setup 退出码 {:?}），见上面的输出；可以手动运行 rfs-mounter run setup 重试", out.status.code());
            }
        }
        Ok(Err(e)) => warn!("无法运行 {}：{e}", bin.display()),
        Err(_) => warn!("rfs-run setup 超过 180 秒没有结束，已放弃；可以手动运行 rfs-mounter run setup 重试"),
    }
}

/// Linux：找出“工作目录在挂载里、却没有加载钩子”的进程（典型的是 rfs-run setup 之前就启动的 Claude Code、终端），
/// 在日志里点名提醒重启它们——否则它们启动的命令会悄悄在服务器上运行。只看同一用户的进程；
/// 静态链接的程序（没有动态加载器，本来就加载不了钩子）不算。每个进程只提醒一次。`RFS_HOOK_WATCH=0` 关闭。
#[cfg(target_os = "linux")]
mod hook_watch {
    use super::*;
    use std::collections::HashSet;
    use std::os::unix::fs::MetadataExt;

    pub fn start(root: PathBuf) {
        if std::env::var("RFS_HOOK_WATCH").map(|v| v.trim() == "0").unwrap_or(false) {
            return;
        }
        tokio::task::spawn_blocking(move || {
            let mut told: HashSet<u32> = HashSet::new();
            loop {
                let found = scan(Path::new("/proc"), &root, &mount_paths(), unsafe { libc::geteuid() }, std::process::id());
                // 进程退出后 pid 可能被复用：只记着还活着的
                told.retain(|p| Path::new(&format!("/proc/{p}")).exists());
                for p in found.into_iter().filter(|p| !p.hooked) {
                    if !told.insert(p.pid) {
                        continue;
                    }
                    warn!(
                        "进程 {}（pid {}）在 {} 里工作，但没有加载 rfs 钩子：它启动的命令都会在服务器上运行，而不是你的电脑上。\
                         它多半是在 rfs-run setup 之前启动的——请新开一个终端（或 `. ~/.profile`）后重新启动它（Claude Code / VS Code 服务端同理）",
                        p.comm,
                        p.pid,
                        p.cwd.display()
                    );
                }
                std::thread::sleep(Duration::from_secs(30));
            }
        });
    }

    #[derive(Debug)]
    pub struct Proc {
        pub pid: u32,
        pub comm: String,
        pub cwd: PathBuf,
        pub hooked: bool,
    }

    /// 扫描 `proc`（测试时可以换成假的目录），返回工作目录在 `root/<名字>/...` 或某个挂载点（`mounts`，含挂载点本身）里、
    /// 属于 `uid` 的动态链接进程。
    pub fn scan(proc: &Path, root: &Path, mounts: &[PathBuf], uid: u32, me: u32) -> Vec<Proc> {
        let mut out = Vec::new();
        let Ok(rd) = std::fs::read_dir(proc) else { return out };
        for e in rd.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
            if pid == me {
                continue;
            }
            let dir = e.path();
            match std::fs::metadata(&dir) {
                Ok(m) if m.uid() == uid => {}
                _ => continue,
            }
            let Ok(cwd) = std::fs::read_link(dir.join("cwd")) else { continue };
            let under_root = matches!(cwd.strip_prefix(root), Ok(rest) if rest.components().next().is_some());
            if !under_root && !mounts.iter().any(|m| cwd.starts_with(m)) {
                continue;
            }
            let Ok(maps) = std::fs::read_to_string(dir.join("maps")) else { continue };
            // 没有动态加载器（ld-linux*.so、ld-musl*.so）= 静态链接，本来就加载不了钩子
            let dynamic = maps.lines().any(|l| {
                l.rsplit('/').next().map(|f| f.starts_with("ld-linux") || f.starts_with("ld-musl") || f.starts_with("ld.so")).unwrap_or(false)
            });
            if !dynamic {
                continue;
            }
            let hooked = maps.contains("librfs_hook");
            let comm = std::fs::read_to_string(dir.join("comm")).map(|s| s.trim().to_string()).unwrap_or_default();
            out.push(Proc { pid, comm, cwd, hooked });
        }
        out
    }
}

// ------------------------------------------------------------------ 自动生成的代理（macOS / Windows）

/// 代理目录：`RFS_SHIM_DIR`，默认 `~/.rfs/bin`（Windows 是 `%USERPROFILE%\.rfs\bin`）。和 `rfs-run setup` 的默认目录一致。
#[cfg(any(target_os = "macos", windows))]
fn shim_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("RFS_SHIM_DIR") {
        return Some(PathBuf::from(d));
    }
    // root 运行时 rfs-run setup 用 /usr/local/bin（macOS）
    #[cfg(unix)]
    if unsafe { libc::geteuid() } == 0 {
        return Some(PathBuf::from("/usr/local/bin"));
    }
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })?;
    Some(PathBuf::from(home).join(".rfs").join("bin"))
}

/// 自动生成的代理记在这个清单里：只有清单里的才会被自动删掉，你用 `rfs-run setup --proxies/--add` 建的、
/// 或者目录里别的文件，一律不动。
#[cfg(any(target_os = "macos", windows))]
const SHIM_MANIFEST: &str = ".rfs-auto-shims";

/// 同一时间只做一次同步（连接和清单更新可能同时触发）。
#[cfg(any(target_os = "macos", windows))]
static SHIM_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 按本地的命令清单同步代理：该有的补上，清单里有、但本地已经没有（或不再允许）的删掉。
/// 做不到时（目录或 rfs-run 不在）只警告，不影响文件挂载。
#[cfg(any(target_os = "macos", windows))]
pub fn sync_shims(allow: Vec<String>, deny: Vec<String>, cmds: Vec<String>) {
    if env_on("RFS_NO_PROXIES") {
        return;
    }
    tokio::task::spawn_blocking(move || {
        let _g = SHIM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(dir) = shim_dir() else { return };
        let me = dir.join(if cfg!(windows) { "rfs-run.exe" } else { "rfs-run" });
        if !me.is_file() {
            warn!(
                "没有找到 {}：本地命令的代理没有生成。自动设置失败了（见上面的日志），或者设置了 RFS_AUTO_SETUP=0；请运行 rfs-mounter run setup",
                me.display()
            );
            return;
        }
        let extra = server_only_extra();
        let force = env_list("RFS_SHIM_FORCE");
        let wanted: Vec<String> = cmds
            .iter()
            .filter(|c| exec_routes_local(&allow, &deny, &extra, c))
            .filter(|c| force.iter().any(|f| f == *c) || !shadows_system(c))
            .cloned()
            .collect();
        let old = read_manifest(&dir);
        let (made, removed, kept) = sync_dir(&dir, &me, &wanted, &old);
        write_manifest(&dir, &kept);
        if made > 0 || removed > 0 {
            info!("本地命令的代理：新增 {made} 个，删除 {removed} 个，共 {} 个（{}）", kept.len(), dir.display());
        }
    });
}

#[cfg(any(target_os = "macos", windows))]
fn read_manifest(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join(SHIM_MANIFEST))
        .map(|s| s.lines().map(str::trim).filter(|l| rfs_proto::check_exec_cmd(l).is_ok()).map(String::from).collect())
        .unwrap_or_default()
}

#[cfg(any(target_os = "macos", windows))]
fn write_manifest(dir: &Path, names: &[String]) {
    let mut s = names.join("\n");
    s.push('\n');
    let _ = std::fs::write(dir.join(SHIM_MANIFEST), s);
}

/// 盖住系统自带的命令（macOS 的 /bin、/usr/bin……，Windows 的 System32）的代理默认不生成。
#[cfg(target_os = "macos")]
fn shadows_system(c: &str) -> bool {
    ["/bin", "/usr/bin", "/sbin", "/usr/sbin"].iter().any(|d| Path::new(d).join(c).exists())
}

#[cfg(windows)]
fn shadows_system(c: &str) -> bool {
    let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    [root.join("System32"), root].iter().any(|d| d.join(format!("{c}.exe")).exists())
}

#[cfg(unix)]
fn shim_path(dir: &Path, c: &str) -> PathBuf {
    dir.join(c)
}

#[cfg(windows)]
fn shim_path(dir: &Path, c: &str) -> PathBuf {
    dir.join(format!("{c}.exe"))
}

/// 这个文件是不是我们生成的、而且是最新的代理。
#[cfg(unix)]
fn shim_state(p: &Path, _me: &Path) -> Option<bool> {
    // 符号链接指向同目录的 rfs-run：永远是最新的
    std::fs::read_link(p).ok().map(|t| t == Path::new("rfs-run"))
}

/// Windows：代理是 rfs-run.exe 的硬链接（或副本）。rfs-run.exe 升级后旧代理还是旧内容，要换掉。
/// 返回 None = 文件不存在；Some(true) = 最新；Some(false) = 旧的（或别的文件，由调用方按清单判断）。
#[cfg(windows)]
fn shim_state(p: &Path, me: &Path) -> Option<bool> {
    let a = std::fs::metadata(p).ok()?;
    let b = std::fs::metadata(me).ok()?;
    Some(a.len() == b.len() && a.modified().ok() == b.modified().ok())
}

#[cfg(unix)]
fn make_shim(p: &Path, _me: &Path) -> bool {
    std::os::unix::fs::symlink("rfs-run", p).is_ok()
}

#[cfg(windows)]
fn make_shim(p: &Path, me: &Path) -> bool {
    // 硬链接几乎不占空间；不支持时才复制
    std::fs::hard_link(me, p).is_ok() || std::fs::copy(me, p).is_ok()
}

/// 返回 (新增数, 删除数, 现在清单里的名字)。
#[cfg(any(unix, windows))]
fn sync_dir(dir: &Path, me: &Path, wanted: &[String], old: &[String]) -> (usize, usize, Vec<String>) {
    let (mut made, mut removed) = (0, 0);
    let mut kept: Vec<String> = Vec::new();
    // 1. 不再需要的：只删清单里记着的（我们自己生成的）
    for c in old {
        if wanted.contains(c) {
            continue;
        }
        let p = shim_path(dir, c);
        match shim_state(&p, me) {
            None => {}                                  // 已经没了
            Some(false) if cfg!(unix) => {}             // macOS：已经不是指向 rfs-run 的链接（被你换掉了），不动它
            Some(_) => {
                if std::fs::remove_file(&p).is_ok() {
                    removed += 1;
                } else {
                    kept.push(c.clone()); // 删不掉（Windows 上正在运行）：下次再试
                }
            }
        }
    }
    // 2. 需要的：没有就生成；是我们以前生成的旧代理就换新的；别的同名文件不动
    for c in wanted {
        let p = shim_path(dir, c);
        match shim_state(&p, me) {
            None => {
                if make_shim(&p, me) {
                    made += 1;
                    kept.push(c.clone());
                }
            }
            Some(true) => {
                if old.contains(c) {
                    kept.push(c.clone());
                }
            }
            Some(false) if old.contains(c) => {
                if std::fs::remove_file(&p).is_ok() && make_shim(&p, me) {
                    kept.push(c.clone());
                } else if p.exists() {
                    kept.push(c.clone()); // 正在运行，下次再换
                }
            }
            Some(false) => {} // 不是我们的文件
        }
    }
    kept.sort();
    kept.dedup();
    (made, removed, kept)
}

/// 命令转发作用在哪里。
#[derive(Clone)]
#[allow(dead_code)]
pub enum Target {
    /// Linux：多用户，`<挂载根目录>/<名字>`。
    Root(PathBuf),
    /// Windows：一个卷（盘符 `X:` 或目录），每个名字是卷上的一个目录 `X:\<名字>`。
    Mount(String),
}

// ------------------------------------------------------------------ 平台相关：监听

#[cfg(unix)]
mod listen {
    use super::*;
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use tokio::net::UnixListener;

    /// 本机 socket 的路径：`RFS_EXEC_SOCK`，默认 `/tmp/rfs-exec-<运行 rfs-mounter 的用户 id>.sock`。
    /// `rfs-run` 用同样的规则找它（先找自己用户 id 的，再找 root 的）。
    pub fn socket_path() -> PathBuf {
        if let Some(p) = std::env::var_os("RFS_EXEC_SOCK") {
            return PathBuf::from(p);
        }
        PathBuf::from(format!("/tmp/rfs-exec-{}.sock", unsafe { libc::geteuid() }))
    }

    /// 清理上次异常退出留下的 socket 文件；如果有另一个 rfs-mounter 正在用它，就报错。
    fn prepare_path(path: &Path) -> Result<()> {
        let md = match std::fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(_) => return Ok(()),
        };
        if !md.file_type().is_socket() {
            return Err(anyhow!("{} 已存在，而且不是 socket；请换一个路径（RFS_EXEC_SOCK）", path.display()));
        }
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
            return Err(anyhow!(
                "{} 正被另一个 rfs-mounter 使用；同一台机器上第二个实例请设置不同的 RFS_EXEC_SOCK",
                path.display()
            ));
        }
        std::fs::remove_file(path)?;
        Ok(())
    }

    /// 开始监听（Linux）。必须在 tokio 运行时里调用。
    pub fn start(hub: Arc<Hub>, root: PathBuf) -> Result<ExecServer> {
        let path = socket_path();
        prepare_path(&path)?;
        let listener =
            UnixListener::bind(&path).map_err(|e| anyhow!("无法监听 {}：{e}", path.display()))?;
        let mode = match std::env::var("RFS_EXEC_SOCK_MODE") {
            Ok(v) => u32::from_str_radix(v.trim(), 8)
                .map_err(|_| anyhow!("RFS_EXEC_SOCK_MODE 必须是八进制权限，例如 600 或 666"))?,
            Err(_) => 0o600,
        };
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))?;
        // 把挂载根目录记在 socket 旁边：`rfs-run setup` 据此知道要拦截哪个目录，不用你再手动指定
        let root_file = PathBuf::from(format!("{}.root", path.display()));
        let _ = std::fs::write(&root_file, root.to_string_lossy().as_bytes());
        info!("exec socket: {} (mode {:o})；服务器上的 rfs-run 通过它把命令交给本地电脑", path.display(), mode);
        // 挂载清单：同路径挂载的目录散在各处，钩子（rfs_hook.c）和 shell 集成脚本读这个文件判断“当前目录在不在挂载里”。
        // 一行一个挂载点；有新名字挂上时整份重写（先写临时文件再改名，读的一方不会读到半份）。
        let mounts_file = PathBuf::from(format!("{}.mounts", path.display()));
        write_mounts(&mounts_file, &[]);
        let mut paths_rx = hub.watch_paths();
        let _ = MOUNT_PATHS.set(paths_rx.clone());
        let mf = mounts_file.clone();
        let mounts_task = tokio::spawn(async move {
            while paths_rx.changed().await.is_ok() {
                let v = paths_rx.borrow_and_update().clone();
                write_mounts(&mf, &v);
            }
        });

        let target = Target::Root(root);
        let task = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((sock, _)) => {
                        let (hub, target) = (hub.clone(), target.clone());
                        tokio::spawn(async move {
                            if let Err(e) = handle(hub, target, sock).await {
                                warn!("exec request ended: {e:#}");
                            }
                        });
                    }
                    Err(e) => {
                        warn!("exec socket accept failed: {e}");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        });
        let task = tokio::spawn(async move {
            let _ = task.await;
            mounts_task.abort();
        });
        Ok(ExecServer { task, cleanup: vec![path, root_file, mounts_file] })
    }

    /// 写挂载清单（权限 644：别的用户的钩子也要读；内容只是路径）。
    fn write_mounts(file: &Path, paths: &[String]) {
        let mut text = String::new();
        for p in paths.iter().filter(|p| p.starts_with('/') && !p.contains('\n')) {
            text.push_str(p);
            text.push('\n');
        }
        let tmp = PathBuf::from(format!("{}.tmp", file.display()));
        let res = std::fs::write(&tmp, text)
            .and_then(|_| std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)))
            .and_then(|_| std::fs::rename(&tmp, file));
        if let Err(e) = res {
            warn!("没能写挂载清单 {}：{e}（同路径挂载的目录里，命令可能不会转到你的电脑）", file.display());
        }
    }
}

#[cfg(windows)]
mod listen {
    use super::*;
    use tokio::net::windows::named_pipe::ServerOptions;

    /// 开始监听（Windows）：命名管道。必须在 tokio 运行时里调用。
    pub fn start(hub: Arc<Hub>, mountpoint: String) -> Result<ExecServer> {
        let name = rfs_proto::exec_pipe_name();
        let mut server = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&name)
            .map_err(|e| {
                anyhow!("无法创建命名管道 {name}：{e}（同名管道已被别的 rfs-mounter 占用？可用 RFS_EXEC_PIPE 改名）")
            })?;
        info!("exec pipe: {name}；服务器上的 rfs-run.exe 通过它把命令交给本地电脑");

        let target = Target::Mount(mountpoint);
        let task = tokio::spawn(async move {
            loop {
                match server.connect().await {
                    Ok(()) => {
                        let connected = server;
                        server = match ServerOptions::new().reject_remote_clients(true).create(&name) {
                            Ok(s) => s,
                            Err(e) => {
                                warn!("exec pipe: 无法创建下一个管道实例：{e}；命令转发停止");
                                return;
                            }
                        };
                        let (hub, target) = (hub.clone(), target.clone());
                        tokio::spawn(async move {
                            if let Err(e) = handle(hub, target, connected).await {
                                warn!("exec request ended: {e:#}");
                            }
                        });
                    }
                    Err(e) => {
                        warn!("exec pipe connect failed: {e}");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        });
        Ok(ExecServer { task, cleanup: Vec::new() })
    }
}

#[cfg(any(unix, windows))]
pub use listen::start;

// ------------------------------------------------------------------ 通用：判断去哪里执行

enum Plan {
    /// 请 rfs-run 在服务器上照常运行。
    Fallback(String),
    /// 应该在本地执行，但现在做不到：给出原因，不要退回服务器（那样会在断开的挂载里失败得更难懂）。
    Fail(String),
    Run { slot: Arc<Slot>, spec: ExecSpec },
}

/// Linux：从服务器上的绝对工作目录里取出 (挂载名, 相对共享目录的路径)。
fn locate(root: &Path, cwd: &str) -> Option<(String, String)> {
    let rest = Path::new(cwd).strip_prefix(root).ok()?;
    let mut comps = rest.components();
    let name = match comps.next()? {
        Component::Normal(n) => n.to_str()?.to_string(),
        _ => return None,
    };
    check_mount_name(&name).ok()?;
    let mut rel = String::new();
    for c in comps {
        match c {
            Component::Normal(s) => {
                rel.push('/');
                rel.push_str(s.to_str()?);
            }
            _ => return None,
        }
    }
    if rel.is_empty() {
        rel.push('/');
    }
    Some((name, rel))
}

/// 严格模式下“本该在本地执行、但本地端不可用”时的处理：shell、包装器等只在服务器上运行的命令照常退回服务器，其余报错。
fn unavailable(arg0: &str, why: String, strict: bool) -> Plan {
    if strict && !rfs_proto::is_server_only(arg0, &server_only_extra()) {
        Plan::Fail(format!("{why}，命令没有执行（RFS_EXEC_STRICT=1：挂载目录里的命令不会退回服务器运行）"))
    } else {
        Plan::Fallback(why)
    }
}

fn slot_path_string(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

async fn plan(hub: &Hub, target: &Target, req: &ShimRequest, strict: bool) -> Plan {
    let Some(first) = req.argv.first() else {
        return Plan::Fallback("空命令".into());
    };
    let (slot, rel, server_prefix, server_win, inside_mount) = match target {
        Target::Root(root) => {
            // 先按实际挂载点找（同路径挂载的目录不在挂载根目录下），找不到再按 <挂载根目录>/<名字> 的写法认名字
            let (slot, rel) = match hub.locate_path(&req.cwd).await {
                Some(x) => x,
                None => {
                    let Some((name, _)) = locate(root, &req.cwd) else {
                        return Plan::Fallback(rfs_proto::FALLBACK_OUTSIDE.into());
                    };
                    return match hub.existing(&name).await {
                        // 这个名字挂在了别处（同路径）：<挂载根目录>/<名字> 只是个普通目录
                        Some(_) => Plan::Fallback(rfs_proto::FALLBACK_OUTSIDE.into()),
                        None => unavailable(first, format!("{name} 还没有本地端连上来"), strict),
                    };
                }
            };
            // 本地端把参数里的这个前缀换成本地路径（同路径时两边一样，替换不改变任何东西）
            let dir = PathBuf::from(&slot.path);
            let inside = first.contains('/') && Path::new(first).starts_with(&dir);
            (slot, rel, slot_path_string(&dir), false, inside)
        }
        Target::Mount(mp) => {
            let Some((name, rel)) = locate_windows(mp, &req.cwd)
                .and_then(|r| crate::winutil::split_route(&r).map(|(n, inner)| (n.to_string(), inner)))
            else {
                return Plan::Fallback(rfs_proto::FALLBACK_OUTSIDE.into());
            };
            if check_mount_name(&name).is_err() {
                return Plan::Fallback(rfs_proto::FALLBACK_OUTSIDE.into());
            }
            let Some(slot) = hub.existing(&name).await else {
                return unavailable(first, format!("{name} 还没有本地端连上来"), strict);
            };
            let dir = format!("{}\\{name}", mp.trim_end_matches(['/', '\\']));
            // rfs-run.exe 对带路径的程序发来的是绝对路径（X:\alice\tools\app.exe）
            let inside = first.contains(['/', '\\']) && locate_windows(&dir, first).is_some();
            (slot, rel, dir, true, inside)
        }
    };

    // rfs-run 对带路径的命令发来的是服务器上的绝对路径。
    //   - 在挂载目录里（./gradlew、target/debug/app、.\app.exe）：原样交给本地端，它会换成本地路径；
    //   - 在挂载目录之外（/usr/bin/python3）：服务器上的路径在本地没有意义，改成按名字在本地找。
    let mut argv = req.argv.clone();
    if first.contains(['/', '\\']) && !inside_mount {
        argv[0] = first.rsplit(['/', '\\']).next().unwrap_or(first).to_string();
    }

    let allow = slot.net.exec_allow();
    if allow.is_empty() {
        return unavailable(&argv[0], "本地端没有开启命令执行（rfs-provider 要加 --exec）".into(), strict);
    }
    let deny = slot.net.exec_deny();
    if !exec_routes_local(&allow, &deny, &server_only_extra(), &argv[0]) {
        // 你的 --exec-deny / 明确的白名单 / 只在服务器上运行的清单：这是有意的安排，严格模式也照常退回服务器
        return Plan::Fallback("这个命令按设置留在服务器上运行".into());
    }
    // 按名字找的命令：本地要真的有它。没有（比如只装在服务器上的程序）就留在服务器上运行
    if !inside_mount && slot.net.has_local_cmd(&exec_cmd_name(&argv[0])) == Some(false) {
        return Plan::Fallback("你的电脑上没有这个命令".into());
    }
    if slot.net.is_locked() {
        return Plan::Fail(
            "你的电脑已经主动断开（rfs-provider 已退出），命令没有执行。重新启动 rfs-provider 后再试。".into(),
        );
    }
    Plan::Run {
        slot,
        spec: ExecSpec { argv, cwd: rel, env: req.env.clone(), server_prefix, server_win },
    }
}

async fn handle<S>(hub: Arc<Hub>, target: Target, sock: S) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut sr, mut sw) = tokio::io::split(sock);
    let req: ShimRequest = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut sr))
        .await
        .map_err(|_| anyhow!("等待 rfs-run 的请求超时"))??;

    if req.version != PROTO_VERSION {
        // rfs-run 和 rfs-mounter 版本不一致：别让它挡住用户的命令，退回服务器照常运行
        write_frame(&mut sw, &ExecOut::Fallback("rfs-run 与 rfs-mounter 版本不一致".into())).await?;
        return Ok(());
    }

    match plan(&hub, &target, &req, strict()).await {
        Plan::Fallback(why) => {
            write_frame(&mut sw, &ExecOut::Fallback(why)).await?;
            Ok(())
        }
        Plan::Fail(msg) => {
            write_frame(&mut sw, &ExecOut::Error(msg)).await?;
            Ok(())
        }
        Plan::Run { slot, spec } => run(slot, spec, sr, sw).await,
    }
}

async fn run<R, W>(slot: Arc<Slot>, spec: ExecSpec, mut sr: R, mut sw: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (mut qtx, mut qrx) = match slot.net.open_stream().await {
        Ok(s) => s,
        Err(e) => {
            let msg = match e {
                NetErr::Locked => "你的电脑已经主动断开（rfs-provider 已退出），命令没有执行。",
                NetErr::Down => "你的电脑当前没有连上（rfs-provider 没有运行，或网络断开了），命令没有执行。",
            };
            write_frame(&mut sw, &ExecOut::Error(msg.into())).await?;
            return Ok(());
        }
    };
    // 从这一刻起命令会在本地执行：rfs-run 不能再退回服务器，也可以开始转发 stdin
    write_frame(&mut sw, &ExecOut::Accepted).await?;
    if write_frame(&mut qtx, &Request { id: 0, op: Op::Exec(spec) }).await.is_err() {
        write_frame(&mut sw, &ExecOut::Error("无法把命令发给本地电脑（连接中断）".into())).await?;
        return Ok(());
    }

    {
        // rfs-run → 本地端：stdin、信号
        let up = async {
            loop {
                let m: Result<ExecIn> = read_frame(&mut sr).await;
                match m {
                    Ok(m) => {
                        if write_frame(&mut qtx, &m).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => break, // rfs-run 没了（被杀、终端关了）
                }
            }
        };
        // 本地端 → rfs-run：输出、退出码
        let down = async {
            loop {
                let m: Result<ExecOut> = read_frame(&mut qrx).await;
                match m {
                    Ok(m) => {
                        let end = matches!(m, ExecOut::Exit(_) | ExecOut::Error(_));
                        if write_frame(&mut sw, &m).await.is_err() || end {
                            break;
                        }
                    }
                    Err(_) => {
                        let _ = write_frame(
                            &mut sw,
                            &ExecOut::Error("与你的电脑的连接中断，命令已被终止".into()),
                        )
                        .await;
                        break;
                    }
                }
            }
        };
        tokio::select! {
            _ = up => {}
            _ = down => {}
        }
    }
    // 不论谁先结束，都重置这条流：本地端读到错误就会终止还没结束的命令
    qtx.reset(0);

    // 命令可能改了很多本地文件（target/、node_modules/ ……）：丢掉缓存，之后重新读取
    slot.core.reset_caches();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn finds_processes_without_the_hook() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!("rfs-hookwatch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let proc = base.join("proc");
        let root = base.join("mnt");
        std::fs::create_dir_all(root.join("alice/src")).unwrap();
        let mk = |pid: u32, cwd: &Path, maps: &str, comm: &str| {
            let d = proc.join(pid.to_string());
            std::fs::create_dir_all(&d).unwrap();
            symlink(cwd, d.join("cwd")).unwrap();
            std::fs::write(d.join("maps"), maps).unwrap();
            std::fs::write(d.join("comm"), format!("{comm}\n")).unwrap();
        };
        let dynamic = "7f00 r-xp 0 08:01 1 /usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2\n";
        let hooked = format!("{dynamic}7f01 r-xp 0 08:01 2 /home/u/.rfs/lib/librfs_hook.so\n");
        mk(10, &root.join("alice/src"), dynamic, "claude"); // 没钩子：要提醒
        mk(11, &root.join("alice"), &hooked, "bash"); // 有钩子
        mk(12, &root.join("alice"), "7f00 r-xp 0 08:01 1 /usr/bin/gopls\n", "gopls"); // 静态链接：不算
        mk(13, &base, dynamic, "vim"); // 不在挂载里
        mk(14, &root, dynamic, "ls"); // 挂载根目录本身不算
        mk(15, &root.join("alice"), dynamic, "self"); // 自己
        std::fs::create_dir_all(proc.join("self")).unwrap(); // 不是数字
        let uid = unsafe { libc::geteuid() };
        let mut got = hook_watch::scan(&proc, &root, &[], uid, 15);
        got.sort_by_key(|p| p.pid);
        let v: Vec<(u32, &str, bool)> = got.iter().map(|p| (p.pid, p.comm.as_str(), p.hooked)).collect();
        assert_eq!(v, vec![(10, "claude", false), (11, "bash", true)]);
        // 别的用户的进程不看
        assert!(hook_watch::scan(&proc, &root, &[], uid + 1, 0).is_empty());
        // 同路径挂载：挂载点本身也算
        let same = base.join("same");
        std::fs::create_dir_all(&same).unwrap();
        mk(16, &same, dynamic, "make");
        let got = hook_watch::scan(&proc, &root, &[same.clone()], uid, 15);
        assert!(got.iter().any(|p| p.pid == 16));
        assert!(!hook_watch::scan(&proc, &root, &[], uid, 15).iter().any(|p| p.pid == 16));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 代理的同步（macOS 的做法，Linux 上同样能跑）：只增删清单里记着的，别的文件不动。
    #[cfg(unix)]
    #[test]
    fn shim_sync_adds_and_removes_only_its_own() {
        let dir = std::env::temp_dir().join(format!("rfs-shims-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let me = dir.join("rfs-run");
        std::fs::write(&me, "x").unwrap();
        std::fs::write(dir.join("mine"), "user file").unwrap(); // 你自己放的同名文件
        std::os::unix::fs::symlink("rfs-run", dir.join("manual")).unwrap(); // setup --add 建的
        let w = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        let (made, removed, kept) = sync_dir(&dir, &me, &w(&["cargo", "zig", "mine", "manual"]), &[]);
        assert_eq!((made, removed), (2, 0));
        assert_eq!(kept, w(&["cargo", "zig"]));
        assert_eq!(std::fs::read_link(dir.join("zig")).unwrap(), Path::new("rfs-run"));
        assert_eq!(std::fs::read_to_string(dir.join("mine")).unwrap(), "user file");

        // zig 卸载了、manual 不再需要：只删 zig（manual 不是自动生成的）
        let (made, removed, kept) = sync_dir(&dir, &me, &w(&["cargo"]), &kept);
        assert_eq!((made, removed), (0, 1));
        assert_eq!(kept, w(&["cargo"]));
        assert!(std::fs::symlink_metadata(dir.join("zig")).is_err());
        assert!(std::fs::symlink_metadata(dir.join("manual")).is_ok());

        // 清单里的名字被你换成了别的文件：不删它，也不再管它
        std::fs::remove_file(dir.join("cargo")).unwrap();
        std::fs::write(dir.join("cargo"), "real").unwrap();
        let (_, removed, kept) = sync_dir(&dir, &me, &[], &kept);
        assert_eq!(removed, 0);
        assert!(kept.is_empty());
        assert_eq!(std::fs::read_to_string(dir.join("cargo")).unwrap(), "real");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn locates_mount_and_relative_dir() {
        let root = Path::new("/srv/rfs");
        assert_eq!(locate(root, "/srv/rfs/alice"), Some(("alice".into(), "/".into())));
        assert_eq!(
            locate(root, "/srv/rfs/alice/src/a"),
            Some(("alice".into(), "/src/a".into()))
        );
        // 不在挂载根里 / 就是挂载根本身 / 名字不合法
        assert_eq!(locate(root, "/home/x"), None);
        assert_eq!(locate(root, "/srv/rfs"), None);
        assert_eq!(locate(root, "/srv/rfs/.hidden/x"), None);
        assert_eq!(locate(root, "/srv/rfs/a b/x"), None);
        // 只是前缀相同的目录
        assert_eq!(locate(root, "/srv/rfs2/alice"), None);
    }
}
