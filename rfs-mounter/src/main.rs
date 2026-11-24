//! rfs-mounter：运行在 Linux 服务器上。
//! 监听端口，等本地端连进来；同时把一个目录挂载成文件系统，让 Claude Code 之类的程序像读写本地磁盘一样使用你的文件。
//! 按 Ctrl-C：先锁住访问并清空缓存，再卸载。

mod cache;
#[cfg(target_os = "linux")]
mod fusefs;
mod net;

use anyhow::{anyhow, Result};
#[cfg(target_os = "linux")]
use fusefs::{Core, RfsFs};
#[cfg(target_os = "linux")]
use fuser::MountOption;
use net::Net;
#[cfg(target_os = "linux")]
use rfs_proto::{read_frame, Hello, BYE_CODE, PROTO_VERSION};
#[cfg(target_os = "linux")]
use std::net::SocketAddr;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::time::Duration;
#[cfg(target_os = "linux")]
use tracing::{info, warn};

/// 开发用自签证书。认证稳定后再换成指纹固定或双向认证。
#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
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

#[cfg(not(target_os = "linux"))]
#[tokio::main]
async fn main() -> Result<()> {
    Err(anyhow!(
        "rfs-mounter 只能在 Linux 上运行（它要挂载 FUSE 文件系统）。请在服务器上构建它；本地端 rfs-provider 可以在任何平台运行。"
    ))
}

#[cfg(target_os = "linux")]
#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt::init();
    let mut args = std::env::args().skip(1);
    let usage = "usage: rfs-mounter <listen-addr:port> <mountpoint>";
    let bind: SocketAddr = args.next().ok_or_else(|| anyhow!(usage))?.parse()?;
    let mountpoint = PathBuf::from(args.next().ok_or_else(|| anyhow!(usage))?);

    // 块缓存上限（MB），默认 256。内存很小的机器（如 286MB 可用的 Alpine）可设为 32–64。
    let cache_bytes = match std::env::var("RFS_CACHE_MB") {
        Ok(v) => v.trim().parse::<usize>().map_err(|_| anyhow!("RFS_CACHE_MB 必须是整数（MB）"))? * 1024 * 1024,
        Err(_) => cache::DEFAULT_CAP_BYTES,
    };
    info!("block cache limit {} MB", cache_bytes / 1024 / 1024);

    let net = Arc::new(Net::new());
    let core = Arc::new(Core::new(net.clone(), cache_bytes));

    // 先挂载：目录马上出现，本地端还没连上时，访问会等待一段时间再报错
    let fs = RfsFs::new(core.clone(), tokio::runtime::Handle::current());
    let options = vec![
        MountOption::FSName("rfs".to_string()),
        MountOption::DefaultPermissions,
    ];
    let session = fuser::spawn_mount2(fs, &mountpoint, &options)?;
    info!("mounted at {}", mountpoint.display());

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
            _ = tokio::signal::ctrl_c() => {
                info!("shutting down");
                break;
            }
        }
    }

    // 一键断开：先锁住并清空缓存，再关连接、卸载
    net.set_locked(true);
    if let Some(c) = net.replace_conn(None) {
        c.close(0u32.into(), b"mounter exit");
    }
    core.reset_caches();
    endpoint.close(0u32.into(), b"mounter exit");
    tokio::task::spawn_blocking(move || drop(session)).await?; // 丢弃会话 = 卸载
    info!("unmounted, cache wiped");
    Ok(())
}
