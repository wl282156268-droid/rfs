//! rfs-mounter：运行在服务器上（Linux 用 FUSE 挂载，Windows 用 WinFsp 挂载）。
//! 监听端口，等本地端连进来；同时把文件系统挂载出来，让 Claude Code 之类的程序像读写本地磁盘一样使用你的文件。
//!
//! 多用户（Linux）：每个本地端连上时用 `--name` 指定自己的名字，服务器把它挂载到 `<mount-root>/<名字>`。
//! 不同名字各自拥有独立的连接、缓存和锁定状态，互不影响。名字在第一次连接时才创建挂载点。
//! Windows 上只有一个盘符，因此同一时间只服务第一个连上的名字。
//!
//! 按 Ctrl-C（Windows 上还包括关闭窗口、注销、关机）：先锁住所有用户的访问并清空缓存，再逐个卸载。

mod cache;
mod cli;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod exec;
mod fscore;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod fusefs;
mod hub;
mod net;
#[cfg(windows)]
mod winfs;
mod winutil;

use anyhow::{anyhow, Result};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use fscore::Core;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use hub::Hub;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use rfs_proto::{
    check_exec_cmd, check_exec_entry, check_mount_name, read_frame, Hello, InventoryUpdate, BYE_CODE, PROTO_VERSION, REFUSED_CODE, REPLACED_CODE,
    VERSION_CODE,
};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::net::SocketAddr;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::sync::Arc;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::time::Duration;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use tracing::{info, warn};

/// 服务器身份（自签证书 + 私钥）存放的目录：环境变量 RFS_IDENTITY_DIR，默认 `~/.rfs-mounter`。
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn identity_dir() -> Result<std::path::PathBuf> {
    if let Some(d) = std::env::var_os("RFS_IDENTITY_DIR") {
        return Ok(std::path::PathBuf::from(d));
    }
    let vars = if cfg!(windows) { ["USERPROFILE", "HOME"] } else { ["HOME", "USERPROFILE"] };
    let home = vars
        .iter()
        .find_map(|v| std::env::var_os(v))
        .ok_or_else(|| anyhow!("找不到用户主目录；请设置环境变量 RFS_IDENTITY_DIR 指定证书存放目录"))?;
    Ok(std::path::PathBuf::from(home).join(".rfs-mounter"))
}

/// 读取已保存的服务器身份；没有就生成一份并保存。
/// 固定下来是为了让证书指纹不随重启变化，本地端才能用 `--pin` 固定它、识别冒充者。
/// 想换证书（比如私钥泄露）：删掉这个目录里的 cert.der 和 key.der，重启后会生成新的，本地端要换新指纹。
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn load_or_create_identity() -> Result<(Vec<u8>, Vec<u8>)> {
    use std::io::Write;
    let dir = identity_dir()?;
    let (cp, kp) = (dir.join("cert.der"), dir.join("key.der"));
    if let (Ok(c), Ok(k)) = (std::fs::read(&cp), std::fs::read(&kp)) {
        return Ok((c, k));
    }
    std::fs::create_dir_all(&dir)?;
    let ck = rcgen::generate_simple_self_signed(vec!["rfs".to_string()])?;
    let cert: Vec<u8> = ck.cert.der().to_vec();
    let key: Vec<u8> = ck.key_pair.serialize_der();
    std::fs::write(&cp, &cert)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&kp)?;
        f.write_all(&key)?;
    }
    #[cfg(not(unix))]
    {
        let mut f = std::fs::File::create(&kp)?;
        f.write_all(&key)?;
    }
    info!("generated a new server identity in {}", dir.display());
    Ok((cert, key))
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// 自签证书。身份靠本地端的 `--pin` 指纹固定来确认。
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn server_config() -> Result<(quinn::ServerConfig, String)> {
    let (cert, key) = load_or_create_identity()?;
    let fp = ring::digest::digest(&ring::digest::SHA256, &cert);
    let fp_hex = hex(fp.as_ref());
    info!("server certificate fingerprint (rfs-provider --pin): {fp_hex}");
    let cert = rustls::pki_types::CertificateDer::from(cert);
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(key);
    let mut cfg = quinn::ServerConfig::with_single_cert(vec![cert], key.into())?;
    let mut tc = quinn::TransportConfig::default();
    tc.keep_alive_interval(Some(Duration::from_secs(5)));
    tc.max_idle_timeout(Some(Duration::from_secs(30).try_into()?));
    cfg.transport_config(Arc::new(tc));
    Ok((cfg, fp_hex))
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
async fn handle_connection(hub: Arc<Hub>, incoming: quinn::Incoming) -> Result<()> {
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
        conn.close(VERSION_CODE.into(), b"protocol version mismatch");
        return Err(anyhow!(
            "protocol version mismatch: provider {} vs mounter {}",
            hello.version,
            PROTO_VERSION
        ));
    }

    // 名字来自对端，不能信任：先检查再用（它会变成目录名）
    let name = hello.mount.clone();
    if let Err(why) = check_mount_name(&name) {
        conn.close(
            REFUSED_CODE.into(),
            format!("挂载名不合法：{why}").as_bytes(),
        );
        return Err(anyhow!("refused invalid mount name {name:?}: {why}"));
    }

    let slot = match hub.slot_for(&name).await {
        Ok(s) => s,
        Err(r) => {
            conn.close(REFUSED_CODE.into(), r.to_string().as_bytes());
            return Err(anyhow!("[{name}] refused: {r:?}"));
        }
    };
    let (net, core) = (&slot.net, &slot.core);
    info!("[{name}] provider connected, applied_seq={}", hello.applied_seq);

    // 新连接取代旧连接。断线期间本地文件可能变过，所以先清空可重新获取的缓存。
    core.reset_caches();
    net.bump_seq(hello.applied_seq);
    net.set_locked(false);
    // 本地端声明的“允许在本地执行的命令”。断线重连后以最新一次握手为准；断线期间保留旧值，
    // 这样命令可以等本地端重连，而不是立刻退回服务器。名字来自对端，数量和格式都要限制。
    let allow: Vec<String> = hello
        .exec_allow
        .iter()
        .take(64)
        .filter(|n| check_exec_entry(n).is_ok())
        .cloned()
        .collect();
    let deny: Vec<String> = hello
        .exec_deny
        .iter()
        .take(256)
        .filter(|n| check_exec_cmd(n).is_ok())
        .cloned()
        .collect();
    let cmds = sanitize_cmds(hello.local_cmds.clone());
    if !allow.is_empty() {
        info!(
            "[{name}] local command execution enabled for: {} ({} commands available locally)",
            allow.join(","),
            cmds.len()
        );
    }
    net.set_exec_allow(allow.clone());
    net.set_exec_deny(deny.clone());
    net.set_local_cmds(cmds.clone());
    #[cfg(any(windows, target_os = "macos"))]
    exec::sync_shims(allow.clone(), deny.clone(), cmds);
    #[cfg(not(any(windows, target_os = "macos")))]
    drop(cmds);
    if let Some(old) = net.replace_conn(Some(conn.clone())) {
        old.close(REPLACED_CODE.into(), b"replaced by a new connection with the same name");
    }
    // 本地端装了新工具时会另开一条单向流发来更新；连接断开时这个循环自然结束
    if !allow.is_empty() {
        let (upd_conn, upd_net) = (conn.clone(), slot.net.clone());
        tokio::spawn(async move {
            while let Ok(mut urx) = upd_conn.accept_uni().await {
                let u: Result<InventoryUpdate> = read_frame(&mut urx).await;
                if let Ok(u) = u {
                    if upd_net.is_current(&upd_conn) {
                        let cmds = sanitize_cmds(u.local_cmds);
                        upd_net.set_local_cmds(cmds.clone());
                        #[cfg(any(windows, target_os = "macos"))]
                        exec::sync_shims(allow.clone(), deny.clone(), cmds);
                        #[cfg(not(any(windows, target_os = "macos")))]
                        drop(cmds);
                    }
                }
            }
        });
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
            info!("[{name}] provider left on purpose; access is locked until it reconnects");
        } else {
            warn!("[{name}] provider connection lost ({reason}); waiting for it to reconnect");
        }
        net.replace_conn(None);
        core.reset_caches();
    }
    Ok(())
}

/// 本地端报上来的命令清单来自对端，不能信任：限制数量，逐个检查格式。
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn sanitize_cmds(v: Vec<String>) -> Vec<String> {
    v.into_iter().take(8192).filter(|n| check_exec_cmd(n).is_ok()).collect()
}

/// 每个名字各自的块缓存上限（MB），默认 256。内存很小的机器（如 286MB 可用的 Alpine）可设为 32–64。
/// 多用户时总占用 = 上限 × 同时使用的名字数，名字多的话请相应调小。
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn cache_bytes() -> Result<usize> {
    let bytes = match std::env::var("RFS_CACHE_MB") {
        Ok(v) => v.trim().parse::<usize>().map_err(|_| anyhow!("RFS_CACHE_MB 必须是整数（MB）"))? * 1024 * 1024,
        Err(_) => cache::DEFAULT_CAP_BYTES,
    };
    info!("block cache limit {} MB (per user)", bytes / 1024 / 1024);
    Ok(bytes)
}

/// 名字数量上限，默认 16。环境变量 RFS_MAX_MOUNTS。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn max_mounts() -> Result<usize> {
    let n = match std::env::var("RFS_MAX_MOUNTS") {
        Ok(v) => v.trim().parse::<usize>().map_err(|_| anyhow!("RFS_MAX_MOUNTS 必须是正整数"))?,
        Err(_) => 16,
    };
    if n == 0 {
        return Err(anyhow!("RFS_MAX_MOUNTS 必须大于 0"));
    }
    Ok(n)
}

/// 名字白名单：环境变量 RFS_ALLOW=alice,bob。不设置则允许任何合法的名字。
/// 在加上身份认证之前，这是限制“谁能在服务器上创建挂载点”的唯一手段。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn allow_list() -> Result<Option<std::collections::HashSet<String>>> {
    let Ok(v) = std::env::var("RFS_ALLOW") else {
        return Ok(None);
    };
    let mut set = std::collections::HashSet::new();
    for n in v.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        check_mount_name(n).map_err(|e| anyhow!("RFS_ALLOW 里的名字 {n:?} 不合法：{e}"))?;
        set.insert(n.to_string());
    }
    if set.is_empty() {
        return Err(anyhow!("RFS_ALLOW 已设置但没有任何名字"));
    }
    let mut names: Vec<&String> = set.iter().collect();
    names.sort();
    info!("only these names are allowed: {names:?}");
    Ok(Some(set))
}

/// 等待“用户要我们退出”的信号。
/// Windows 上除了 Ctrl-C，还要处理 Ctrl-Break、关闭控制台窗口、注销和关机，
/// 否则直接点叉关窗口时不会走“锁住 + 清缓存 + 卸载”的流程。
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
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

/// 监听 QUIC、接受本地端连接，直到收到退出信号；退出前先锁住所有用户的访问并清空缓存。
/// 挂载/卸载由各平台的 main 负责。
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
async fn serve(hub: Arc<Hub>, margs: &cli::MounterArgs) -> Result<()> {
    let (cfg, fingerprint) = server_config()?;
    let endpoint = quinn::Endpoint::server(cfg, margs.bind)?;
    info!("QUIC listening on {}; waiting for providers to connect", margs.bind);
    // 把“怎么连上来”直接打印出来：一行可以粘贴的连接地址
    println!("{}", cli::banner(margs, &fingerprint, std::env::var("RFS_PUBLIC_HOST").ok().as_deref()));

    loop {
        tokio::select! {
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                let hub = hub.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_connection(hub, incoming).await {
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

    // 一键断开：先锁住所有用户并清空缓存、关掉他们的连接，再关端点
    hub.lock_all().await;
    endpoint.close(0u32.into(), b"mounter exit");
    Ok(())
}

/// Linux 的挂载句柄：丢弃时先卸载 FUSE，再删掉我们创建的空目录。
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct LinuxMount {
    session: Option<fuser::BackgroundSession>,
    path: std::path::PathBuf,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for LinuxMount {
    fn drop(&mut self) {
        drop(self.session.take()); // 丢弃会话 = 卸载
        let _ = std::fs::remove_dir(&self.path); // 只会删掉空目录；失败就留着
    }
}

/// 在 `<root>/<name>` 上挂载一个 FUSE 文件系统。`name` 已经通过 `check_mount_name`，所以只是单层的安全目录名。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn default_root() -> String {
    std::env::var("HOME").map(|h| format!("{h}/rfs")).unwrap_or_else(|_| "./rfs".to_string())
}

/// 在 `<root>/<n>` 上挂载一个 FUSE 文件系统（Linux 用 fusermount3，macOS 用 macFUSE 或 FUSE-T）。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn linux_mount(
    root: &std::path::Path,
    name: &str,
    core: Arc<Core>,
    rt: tokio::runtime::Handle,
) -> Result<hub::Guard> {
    let path = root.join(name);
    std::fs::create_dir_all(&path).map_err(|e| {
        anyhow!(
            "cannot create mount point {}: {e} (如果提示 Transport endpoint is not connected，\
             说明上次异常退出留下了残留挂载，请先执行 {} {})",
            path.display(),
            if cfg!(target_os = "macos") { "umount -f" } else { "fusermount3 -u" },
            path.display()
        )
    })?;
    let fs = fusefs::RfsFs::new(core, rt);
    #[cfg(target_os = "linux")]
    let options = vec![
        fuser::MountOption::FSName("rfs".to_string()),
        fuser::MountOption::DefaultPermissions,
        // 允许非挂载者（如 alpine 用户）访问；需要 /etc/fuse.conf 中 user_allow_other（或以 root 运行）
        fuser::MountOption::AllowOther,
    ];
    // macOS：卷名让 Finder 里显示成 rfs-<名字>；不生成 ._ 开头的 AppleDouble 文件和扩展属性，免得污染你的项目目录。
    // allow_other 在 macFUSE 上需要先在系统里放开（sysctl vfs.generic.macfuse.tunables.allow_other=1），所以默认不加：
    // 只有运行 rfs-mounter 的这个用户能访问挂载点。需要别的用户访问时设置环境变量 RFS_ALLOW_OTHER=1。
    #[cfg(target_os = "macos")]
    let options = {
        let mut o = vec![
            fuser::MountOption::FSName("rfs".to_string()),
            fuser::MountOption::DefaultPermissions,
            fuser::MountOption::CUSTOM(format!("volname=rfs-{name}")),
            fuser::MountOption::CUSTOM("noappledouble".to_string()),
            fuser::MountOption::CUSTOM("noapplexattr".to_string()),
        ];
        if std::env::var_os("RFS_ALLOW_OTHER").is_some() {
            o.push(fuser::MountOption::AllowOther);
        }
        o
    };
    let session = match fuser::spawn_mount2(fs, &path, &options) {
        Ok(s) => s,
        Err(e) => {
            let _ = std::fs::remove_dir(&path);
            return Err(anyhow!("mount at {} failed: {e}", path.display()));
        }
    };
    info!("[{name}] mounted at {}", path.display());
    Ok(Box::new(LinuxMount { session: Some(session), path }))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
#[tokio::main]
async fn main() -> Result<()> {
    Err(anyhow!(
        "rfs-mounter 只支持 Linux（FUSE）和 Windows（WinFsp）。请在服务器上构建它；本地端 rfs-provider 可以在任何平台运行。"
    ))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::main]
async fn main() -> Result<()> {
    use std::path::PathBuf;

    tracing_subscriber::fmt::init();
    let margs = cli::parse_args(std::env::args().skip(1).collect(), &default_root())?;
    let root = PathBuf::from(&margs.root);
    std::fs::create_dir_all(&root)?;
    let root = std::fs::canonicalize(&root)?;
    info!("mount root: {}", root.display());

    // 各个名字的挂载点在第一次有本地端用这个名字连上来时才创建
    let rt = tokio::runtime::Handle::current();
    let mounter: hub::Mounter = {
        let root = root.clone();
        Arc::new(move |name: &str, core: Arc<Core>| linux_mount(&root, name, core, rt.clone()))
    };
    let hub = Arc::new(Hub::multi(mounter, cache_bytes()?, max_mounts()?, allow_list()?));

    // 命令转发：失败只警告（文件挂载不受影响，只是没法把命令交给本地电脑）
    let exec_srv = match exec::start(hub.clone(), root.clone()) {
        Ok(s) => Some(s),
        Err(e) => {
            warn!("命令转发没有启动：{e:#}");
            None
        }
    };

    let res = serve(hub.clone(), &margs).await;
    if let Some(s) = exec_srv {
        s.stop();
    }
    let slots = hub.lock_all().await; // serve 出错提前返回时，也要保证先锁住再卸载
    hub::unmount_all(slots).await;
    info!("unmounted, cache wiped");
    res
}

/// 把 WinFsp 的安装目录（…\\WinFsp\\bin）临时加到本进程的 PATH 前面：
/// 这样即使 winfsp-x64.dll 没有放在 exe 旁边，只要本机装了 WinFsp，也有机会按名字找到它。
#[cfg(windows)]
fn add_winfsp_to_path() {
    use std::path::PathBuf;
    let mut dirs: Vec<PathBuf> = Vec::new();
    for var in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Some(pf) = std::env::var_os(var) {
            let bin = PathBuf::from(pf).join("WinFsp").join("bin");
            if bin.is_dir() {
                dirs.push(bin);
            }
        }
    }
    if dirs.is_empty() {
        return;
    }
    let old = std::env::var_os("PATH").unwrap_or_default();
    dirs.extend(std::env::split_paths(&old));
    if let Ok(joined) = std::env::join_paths(dirs) {
        std::env::set_var("PATH", joined);
    }
}

#[cfg(windows)]
#[tokio::main]
async fn main() -> Result<()> {
    use net::Net;

    tracing_subscriber::fmt::init();
    // Windows 上同一时间只服务一个名字（第一个连上来的本地端），其他名字会被拒绝；挂载点默认 R:
    let margs = cli::parse_args(std::env::args().skip(1).collect(), "R:")?;
    let mountpoint = margs.root.clone();

    // 没装 WinFsp 时给出明确提示后退出
    add_winfsp_to_path();
    let _init = winfsp::winfsp_init_or_die();

    let net = Arc::new(Net::new());
    let core = Arc::new(Core::new(net.clone(), cache_bytes()?));

    let mounted = winfs::mount(core.clone(), tokio::runtime::Handle::current(), &mountpoint)?;

    // 固定单槽：挂载已经在上面做好，卸载由这里负责（Hub 不持有挂载句柄）
    let hub = Arc::new(Hub::fixed(Arc::new(hub::Slot::new("windows", net, core, None))));

    // 命令转发：失败只警告（文件挂载不受影响，只是没法把命令交给本地电脑）
    let exec_srv = match exec::start(hub.clone(), mountpoint.clone()) {
        Ok(s) => Some(s),
        Err(e) => {
            warn!("命令转发没有启动：{e:#}");
            None
        }
    };

    let res = serve(hub.clone(), &margs).await;
    if let Some(s) = exec_srv {
        s.stop();
    }
    hub.lock_all().await;
    tokio::task::block_in_place(|| mounted.unmount());
    info!("unmounted, cache wiped");
    res
}
