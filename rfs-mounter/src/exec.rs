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
    check_mount_name, exec_allowed, locate_windows, read_frame, write_frame, ExecIn, ExecOut, ExecSpec,
    Op, Request, ShimRequest, PROTO_VERSION,
};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tracing::{info, warn};

pub struct ExecServer {
    task: tokio::task::JoinHandle<()>,
    /// 退出时要删掉的文件（Linux 的 socket 文件）。
    cleanup: Option<PathBuf>,
}

impl ExecServer {
    pub fn stop(self) {
        self.task.abort();
        if let Some(p) = &self.cleanup {
            let _ = std::fs::remove_file(p);
        }
    }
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
        Ok(ExecServer { task, cleanup: Some(path) })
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
        Ok(ExecServer { task, cleanup: None })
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
    let Some(arg0) = req.argv.first() else {
        return Plan::Fallback("空命令".into());
    };
    let (slot, rel, server_prefix, server_win) = match target {
        Target::Root(root) => {
            let Some((name, rel)) = locate(root, &req.cwd) else {
                return Plan::Fallback("当前目录不在 rfs 挂载目录里".into());
            };
            let Some(slot) = hub.existing(&name).await else {
                return Plan::Fallback(format!("{name} 还没有本地端连上来"));
            };
            (slot, rel, root.join(&name).to_string_lossy().into_owned(), false)
        }
        Target::Mount(mp) => {
            let Some(rel) = locate_windows(mp, &req.cwd) else {
                return Plan::Fallback("当前目录不在 rfs 挂载点里".into());
            };
            let Some(slot) = hub.fixed_slot() else {
                return Plan::Fallback("没有可用的挂载".into());
            };
            (slot, rel, mp.trim_end_matches(['/', '\\']).to_string(), true)
        }
    };
    if !exec_allowed(&slot.net.exec_allow(), arg0) {
        return Plan::Fallback("本地端没有开启命令执行，或这个命令不在它的白名单里".into());
    }
    if slot.net.is_locked() {
        return Plan::Fail(
            "你的电脑已经主动断开（rfs-provider 已退出），命令没有执行。重新启动 rfs-provider 后再试。".into(),
        );
    }
    Plan::Run {
        slot,
        spec: ExecSpec {
            argv: req.argv.clone(),
            cwd: rel,
            env: req.env.clone(),
            server_prefix,
            server_win,
        },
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
