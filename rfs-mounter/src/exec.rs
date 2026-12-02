//! 命令转发（Linux 与 Windows 服务端）：本机上的 `rfs-run` 把“在某个目录里运行某命令”的请求发到这里，
//! 这里判断它是否在挂载目录之内，是的话就通过 QUIC 交给对应的本地端去执行，并把输出实时转回去。
//!
//! 能不能在本地执行，完全由本地端在握手里声明的白名单（`rfs-provider --exec-allow`）决定；
//! 不在挂载目录里、没开启、不在白名单里，一律回复 `Fallback`，由 `rfs-run` 在服务器上照常运行——
//! 所以没有开启这个功能时，服务器上的体验和以前完全一样。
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

/// 只在服务器上运行的命令的追加清单（`RFS_SERVER_ONLY=a,b`），在默认清单之外。
pub fn server_only_extra() -> Vec<String> {
    std::env::var("RFS_SERVER_ONLY")
        .map(|v| v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect())
        .unwrap_or_default()
}

/// macOS：SIP 会让系统自带的 shell（/bin/zsh、/bin/bash）丢掉 DYLD_INSERT_LIBRARIES，钩子管不到它们启动的命令，
/// 所以和 Windows 一样，按本地的命令清单给每个命令生成一个同名的符号链接（指向 rfs-run），放在 `rfs-run setup` 建好并加进 PATH 的目录里
/// （`RFS_SHIM_DIR` 可改，默认 `~/.rfs/bin`）。位于系统目录（/bin、/usr/bin、/sbin、/usr/sbin）里的命令默认不生成，
/// 免得盖掉系统命令；确实想让某个系统命令也走本地，设置 `RFS_SHIM_FORCE=git,python3`。`RFS_NO_PROXIES=1` 完全关掉。
/// Linux 上不需要：LD_PRELOAD 钩子直接拦截“启动程序”，不用任何代理。
#[cfg(target_os = "macos")]
pub fn sync_shims(allow: Vec<String>, deny: Vec<String>, cmds: Vec<String>) {
    if std::env::var_os("RFS_NO_PROXIES").is_some() {
        return;
    }
    tokio::task::spawn_blocking(move || {
        let dir = match std::env::var_os("RFS_SHIM_DIR") {
            Some(d) => PathBuf::from(d),
            None => match std::env::var_os("HOME") {
                Some(h) => PathBuf::from(h).join(".rfs").join("bin"),
                None => return,
            },
        };
        if !dir.join("rfs-run").is_file() {
            warn!("没有找到 {}：请先在这台 Mac 上运行 rfs-run setup", dir.join("rfs-run").display());
            return;
        }
        let extra = server_only_extra();
        let force: Vec<String> = std::env::var("RFS_SHIM_FORCE")
            .map(|v| v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect())
            .unwrap_or_default();
        let sys_dirs = ["/bin", "/usr/bin", "/sbin", "/usr/sbin"];
        let mut made = 0;
        for c in &cmds {
            if !exec_routes_local(&allow, &deny, &extra, c) {
                continue;
            }
            let link = dir.join(c);
            if std::fs::symlink_metadata(&link).is_ok() {
                continue;
            }
            if !force.iter().any(|f| f == c) && sys_dirs.iter().any(|d| Path::new(d).join(c).exists()) {
                continue;
            }
            if std::os::unix::fs::symlink("rfs-run", &link).is_ok() {
                made += 1;
            }
        }
        if made > 0 {
            info!("为本地的 {made} 个命令生成了代理（{}）", dir.display());
        }
    });
}

/// Windows 服务器没有办法在“启动进程”这一步拦截，所以按本地的命令清单给每个命令生成一个同名代理（rfs-run.exe 的硬链接），
/// 放在 `rfs-run.exe setup` 建好并加进 PATH 的目录里（`RFS_SHIM_DIR` 可改，默认 `%USERPROFILE%\.rfs\bin`）。
/// Windows 自带的命令（System32 里已经有的）不生成，免得盖掉系统命令。
#[cfg(windows)]
pub fn sync_shims(allow: Vec<String>, deny: Vec<String>, cmds: Vec<String>) {
    tokio::task::spawn_blocking(move || {
        let dir = match std::env::var_os("RFS_SHIM_DIR") {
            Some(d) => PathBuf::from(d),
            None => match std::env::var_os("USERPROFILE") {
                Some(h) => PathBuf::from(h).join(".rfs").join("bin"),
                None => return,
            },
        };
        let me = dir.join("rfs-run.exe");
        if !me.is_file() {
            warn!(
                "没有找到 {}：请先在这台服务器上运行 rfs-run.exe setup，否则本地命令的代理不会自动生成",
                me.display()
            );
            return;
        }
        let extra = server_only_extra();
        let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let sys_dirs = [root.join("System32"), root.clone()];
        let mut made = 0;
        for c in &cmds {
            if !exec_routes_local(&allow, &deny, &extra, c) {
                continue;
            }
            let link = dir.join(format!("{c}.exe"));
            if link.exists() || sys_dirs.iter().any(|d| d.join(format!("{c}.exe")).exists()) {
                continue;
            }
            if std::fs::hard_link(&me, &link).is_ok() || std::fs::copy(&me, &link).is_ok() {
                made += 1;
            }
        }
        if made > 0 {
            info!("为本地的 {made} 个命令生成了代理（{}）", dir.display());
        }
    });
}

/// 命令转发作用在哪里。
#[derive(Clone)]
#[allow(dead_code)]
pub enum Target {
    /// Linux：多用户，`<挂载根目录>/<名字>`。
    Root(PathBuf),
    /// Windows：固定单槽，挂载点是盘符（`X:`）或目录。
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
        Ok(ExecServer { task, cleanup: vec![path, root_file] })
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

async fn plan(hub: &Hub, target: &Target, req: &ShimRequest) -> Plan {
    let Some(first) = req.argv.first() else {
        return Plan::Fallback("空命令".into());
    };
    let (slot, rel, server_prefix, server_win, mount_dir) = match target {
        Target::Root(root) => {
            let Some((name, rel)) = locate(root, &req.cwd) else {
                return Plan::Fallback(rfs_proto::FALLBACK_OUTSIDE.into());
            };
            let Some(slot) = hub.existing(&name).await else {
                return Plan::Fallback(format!("{name} 还没有本地端连上来"));
            };
            let dir = root.join(&name);
            (slot, rel, dir.to_string_lossy().into_owned(), false, Some(dir))
        }
        Target::Mount(mp) => {
            let Some(rel) = locate_windows(mp, &req.cwd) else {
                return Plan::Fallback(rfs_proto::FALLBACK_OUTSIDE.into());
            };
            let Some(slot) = hub.fixed_slot() else {
                return Plan::Fallback("没有可用的挂载".into());
            };
            (slot, rel, mp.trim_end_matches(['/', '\\']).to_string(), true, None)
        }
    };

    // rfs-run 对带路径的命令发来的是服务器上的绝对路径。
    //   - 在挂载目录里（./gradlew、target/debug/app）：原样交给本地端，它会换成本地路径；
    //   - 在挂载目录之外（/usr/bin/python3）：服务器上的路径在本地没有意义，改成按名字在本地找。
    let mut argv = req.argv.clone();
    let has_sep = first.contains(['/', '\\']);
    let inside_mount = has_sep
        && match &mount_dir {
            Some(d) => Path::new(first).starts_with(d),
            None => false,
        };
    if has_sep && !inside_mount {
        argv[0] = first.rsplit(['/', '\\']).next().unwrap_or(first).to_string();
    }

    let allow = slot.net.exec_allow();
    let deny = slot.net.exec_deny();
    if !exec_routes_local(&allow, &deny, &server_only_extra(), &argv[0]) {
        return Plan::Fallback("本地端没有开启命令执行，或这个命令不允许在本地执行".into());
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

    match plan(&hub, &target, &req).await {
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
    let _ = qtx.reset(0u32.into());

    // 命令可能改了很多本地文件（target/、node_modules/ ……）：丢掉缓存，之后重新读取
    slot.core.reset_caches();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
