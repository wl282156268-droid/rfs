//! rfs-mounter：运行在服务器上（Linux 用 FUSE 挂载，Windows 用 WinFsp 挂载）。
//! 监听端口，等本地端连进来；同时把文件系统挂载出来，让 Claude Code 之类的程序像读写本地磁盘一样使用你的文件。
//! 按 Ctrl-C（Windows 上还包括关闭窗口、注销、关机）：先锁住访问并清空缓存，再卸载。

mod cache;
mod fscore;
#[cfg(target_os = "linux")]
mod fusefs;
mod net;
#[cfg(windows)]
mod winfs;
mod winutil;

use anyhow::{anyhow, Result};
#[cfg(any(target_os = "linux", windows))]
use fscore::Core;
#[cfg(any(target_os = "linux", windows))]
use net::Net;
#[cfg(any(target_os = "linux", windows))]
use rfs_proto::{read_frame, Hello, BYE_CODE, PROTO_VERSION};
#[cfg(any(target_os = "linux", windows))]
use std::net::SocketAddr;
#[cfg(any(target_os = "linux", windows))]
use std::sync::Arc;
#[cfg(any(target_os = "linux", windows))]
use std::time::Duration;
#[cfg(any(target_os = "linux", windows))]
use tracing::{info, warn};

/// 开发用自签证书。认证稳定后再换成指纹固定或双向认证。
#[cfg(any(target_os = "linux", windows))]
fn server_config() -> Result<quinn::ServerConfig> {
    let ck = rcgen::generate_simple_self_signed(vec!["rfs".to_string()])?;
    let cert = ck.cert.der().clone();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(ck.key_pair.serialize_der());
    let mut cfg = quinn::ServerConfig::with_single_cert(vec![cert], key.into())?;
    let mut tc = quinn::TransportConfig::default();
    tc.keep_alive_interval(Some(Duration::from_secs(5)));
    tc.max_idle_timeout(Some(Duration::from_secs(30).try_into()?));
    cfg.transport_config(Arc::new(tc));
    Ok(cfg)
}

#[cfg(any(target_os = "linux", windows))]
async fn handle_connection(net: Arc<Net>, core: Arc<Core>, incoming: quinn::Incoming) -> Result<()> {
    let conn = incoming.await?;

    // 握手限时，防止陌生连接一直占着
    let hello = tokio::time::timeout(Duration::from_secs(5), async {
        let mut rx = conn.accept_uni().await?;
        let h: Hello = read_frame(&mut rx).await?;
        Ok::<Hello, anyhow::Error>(h)
    })
    .await
    .map_err(|_| anyhow!("hello timed out"))??;

    if hello.version != PROTO_VERSION {
        conn.close(2u32.into(), b"protocol version mismatch");
        return Err(anyhow!(
            "protocol version mismatch: provider {} vs mounter {}",
            hello.version,
            PROTO_VERSION
        ));
    }
    info!("provider connected, applied_seq={}", hello.applied_seq);

    // 新连接取代旧连接。断线期间本地文件可能变过，所以先清空可重新获取的缓存。
    core.reset_caches();
    net.bump_seq(hello.applied_seq);
    net.set_locked(false);
    if let Some(old) = net.replace_conn(Some(conn.clone())) {
        old.close(3u32.into(), b"replaced");
    }

    let reason = conn.closed().await;
    let deliberate = matches!(
        &reason,
        quinn::ConnectionError::ApplicationClosed(ac)
            if ac.error_code == quinn::VarInt::from_u32(BYE_CODE)
    );
    // 只有“当前这条”连接断开才需要善后；被新连接顶掉的旧连接不用
    if net.is_current(&conn) {
        if deliberate {
            // 本地端主动离开：先上锁，正在等待的请求会立刻失败，而不是白等
            net.set_locked(true);
            info!("provider left on purpose; access is locked until it reconnects");
        } else {
            warn!("provider connection lost ({reason}); waiting for it to reconnect");
        }
        net.replace_conn(None);
        core.reset_caches();
    }
    Ok(())
}

/// 块缓存上限（MB），默认 256。内存很小的机器（如 286MB 可用的 Alpine）可设为 32–64。
#[cfg(any(target_os = "linux", windows))]
fn cache_bytes() -> Result<usize> {
    let bytes = match std::env::var("RFS_CACHE_MB") {
        Ok(v) => v.trim().parse::<usize>().map_err(|_| anyhow!("RFS_CACHE_MB 必须是整数（MB）"))? * 1024 * 1024,
        Err(_) => cache::DEFAULT_CAP_BYTES,
    };
    info!("block cache limit {} MB", bytes / 1024 / 1024);
    Ok(bytes)
}

/// 等待“用户要我们退出”的信号。
/// Windows 上除了 Ctrl-C，还要处理 Ctrl-Break、关闭控制台窗口、注销和关机，
/// 否则直接点叉关窗口时不会走“锁住 + 清缓存 + 卸载”的流程。
#[cfg(any(target_os = "linux", windows))]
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

/// 监听 QUIC、接受本地端连接，直到收到退出信号；退出前先锁住访问并清空缓存。
/// 挂载/卸载由各平台的 main 负责。
#[cfg(any(target_os = "linux", windows))]
async fn serve(net: Arc<Net>, core: Arc<Core>, bind: SocketAddr) -> Result<()> {
    let endpoint = quinn::Endpoint::server(server_config()?, bind)?;
    info!("QUIC listening on {bind}; waiting for the provider to connect");

    loop {
        tokio::select! {
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                let (net, core) = (net.clone(), core.clone());
                tokio::spawn(async move {
                    if let Err(e) = handle_connection(net, core, incoming).await {
                        warn!("connection ended: {e}");
                    }
                });
            }
            _ = shutdown_signal() => {
                info!("shutting down");
                break;
            }
        }
    }

    // 一键断开：先锁住并清空缓存，再关连接
    net.set_locked(true);
    if let Some(c) = net.replace_conn(None) {
        c.close(0u32.into(), b"mounter exit");
    }
    core.reset_caches();
    endpoint.close(0u32.into(), b"mounter exit");
    Ok(())
}

#[cfg(not(any(target_os = "linux", windows)))]
#[tokio::main]
async fn main() -> Result<()> {
    Err(anyhow!(
        "rfs-mounter 只支持 Linux（FUSE）和 Windows（WinFsp）。请在服务器上构建它；本地端 rfs-provider 可以在任何平台运行。"
    ))
}

#[cfg(target_os = "linux")]
#[tokio::main]
async fn main() -> Result<()> {
    use std::path::PathBuf;

    tracing_subscriber::fmt::init();
    let mut args = std::env::args().skip(1);
    let usage = "usage: rfs-mounter <listen-addr:port> <mountpoint>";
    let bind: SocketAddr = args.next().ok_or_else(|| anyhow!(usage))?.parse()?;
    let mountpoint = PathBuf::from(args.next().ok_or_else(|| anyhow!(usage))?);

    let net = Arc::new(Net::new());
    let core = Arc::new(Core::new(net.clone(), cache_bytes()?));

    // 先挂载：目录马上出现，本地端还没连上时，访问会等待一段时间再报错
    let fs = fusefs::RfsFs::new(core.clone(), tokio::runtime::Handle::current());
    let options = vec![
        fuser::MountOption::FSName("rfs".to_string()),
        fuser::MountOption::DefaultPermissions,
        // 允许非挂载者（如 alpine 用户）访问；需要 /etc/fuse.conf 中 user_allow_other（或以 root 运行）
        fuser::MountOption::AllowOther,
    ];
    let session = fuser::spawn_mount2(fs, &mountpoint, &options)?;
    info!("mounted at {}", mountpoint.display());

    let res = serve(net, core, bind).await;
    tokio::task::spawn_blocking(move || drop(session)).await?; // 丢弃会话 = 卸载
    info!("unmounted, cache wiped");
    res
}

#[cfg(windows)]
#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt::init();
    let mut args = std::env::args().skip(1);
    let usage = "usage: rfs-mounter.exe <listen-addr:port> <drive-letter, e.g. X:>";
    let bind: SocketAddr = args.next().ok_or_else(|| anyhow!(usage))?.parse()?;
    let mountpoint = args.next().ok_or_else(|| anyhow!(usage))?;

    // 没装 WinFsp 时给出明确提示后退出
    let _init = winfsp::winfsp_init_or_die();

    let net = Arc::new(Net::new());
    let core = Arc::new(Core::new(net.clone(), cache_bytes()?));

    let mounted = winfs::mount(core.clone(), tokio::runtime::Handle::current(), &mountpoint)?;

    let res = serve(net, core, bind).await;
    tokio::task::block_in_place(|| mounted.unmount());
    info!("unmounted, cache wiped");
    res
}
