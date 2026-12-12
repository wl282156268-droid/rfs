//! rfs-mounter：运行在服务器上（Linux 用 FUSE 挂载，macOS 用 macFUSE / FUSE-T，Windows 用 WinFsp 挂载）。
//! 等本地端连进来（默认用 iroh：两端都不需要公网 IP；`-q` 用原来的直连 QUIC）；同时把文件系统挂载出来，
//! 让 Claude Code 之类的程序像读写本地磁盘一样使用你的文件。只接受配对过的电脑（见 auth.rs）。
//!
//! 多用户（Linux）：每个本地端连上时用 `--name` 指定自己的名字。服务器默认把它挂载到和本地导出目录相同的路径
//! （见 mountpath.rs），做不到时挂载到 `<mount-root>/<名字>`（`--mount-at` 可选）。
//! 不同名字各自拥有独立的连接、缓存和锁定状态，互不影响。名字在第一次连接时才创建挂载点。
//! Windows 上只有一个盘符，因此同一时间只服务第一个连上的名字。
//!
//! 按 Ctrl-C（Windows 上还包括关闭窗口、注销、关机）：先锁住所有用户的访问并清空缓存，再逐个卸载。

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod auth;
mod cache;
mod cli;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod exec;
mod fscore;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod fusefs;
mod hub;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod mountpath;
mod net;
mod run;
#[cfg(windows)]
mod winacl;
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
    check_exec_cmd, check_exec_entry, check_mount_name, read_frame, read_frame_max, Hello, Notice, UniHead, BYE_CODE, MAX_HELLO_FRAME,
    PROTO_VERSION, REFUSED_CODE, REPLACED_CODE, VERSION_CODE,
};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use rfs_net::{Conn, Listener, Pending};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use hub::Owner;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::sync::Arc;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::time::Duration;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use tracing::{info, warn};

/// 服务器这一端的 `--mount-at`（启动时设置一次）。
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
static SERVER_MOUNT_AT: std::sync::OnceLock<rfs_proto::MountAt> = std::sync::OnceLock::new();

/// 服务器身份（iroh 私钥、直连用的自签证书）和配对记录存放的目录：环境变量 RFS_IDENTITY_DIR，默认 `~/.rfs-mounter`。
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn identity_dir() -> Result<std::path::PathBuf> {
    if let Some(d) = std::env::var_os("RFS_IDENTITY_DIR") {
        return Ok(std::path::PathBuf::from(d));
    }
    let vars = if cfg!(windows) { ["USERPROFILE", "HOME"] } else { ["HOME", "USERPROFILE"] };
    let home = vars
        .iter()
        .find_map(|v| std::env::var_os(v))
        .ok_or_else(|| anyhow!("找不到用户主目录；请设置环境变量 RFS_IDENTITY_DIR 指定身份存放目录"))?;
    Ok(std::path::PathBuf::from(home).join(".rfs-mounter"))
}

/// 日志同时写到终端（标准错误）和一个文件：环境变量 RFS_LOG_FILE 指定路径，默认 `<identity_dir>/rfs-mounter.log`。
/// 文件日志在终端卡住或被关掉时仍然保留。
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn init_logging() {
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use tracing::Level;

    struct Tee(Arc<Mutex<std::fs::File>>);

    impl Write for Tee {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let _ = std::io::stderr().write_all(buf);
            if let Ok(mut f) = self.0.lock() {
                let _ = f.write_all(buf);
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            if let Ok(mut f) = self.0.lock() {
                f.flush()
            } else {
                Ok(())
            }
        }
    }

    // 排查问题时用 RFS_LOG=debug：fuser 会把收到的每个 FUSE 请求记一行，卡住时最后一行就是出事的请求。
    let log_level = match std::env::var("RFS_LOG").ok().as_deref() {
        Some("trace") => Level::TRACE,
        Some("debug") => Level::DEBUG,
        Some("warn") => Level::WARN,
        Some("error") => Level::ERROR,
        _ => Level::INFO,
    };
    let path = std::env::var_os("RFS_LOG_FILE")
        .map(std::path::PathBuf::from)
        .or_else(|| identity_dir().ok().map(|d| d.join("rfs-mounter.log")));
    let file = path.and_then(|p| {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        std::fs::OpenOptions::new().create(true).append(true).open(&p).ok().map(|f| (p, f))
    });
    match file {
        Some((p, f)) => {
            let f = Arc::new(Mutex::new(f));
            tracing_subscriber::fmt()
                .with_max_level(log_level)
                .with_ansi(false)
                .with_writer(move || Tee(f.clone()))
                .init();
            info!("日志同时写入 {}", p.display());
        }
        None => {
            tracing_subscriber::fmt().with_max_level(log_level).init();
            warn!("无法打开日志文件，日志只输出到终端");
        }
    }
}

/// 服务器正在用的“连接方式模板”（不带口令的连接码或连接地址）保存在这里，`rfs-mounter pair` 读它来生成新的连接码。
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn endpoint_addr_path() -> Result<std::path::PathBuf> {
    Ok(identity_dir()?.join("endpoint.addr"))
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn write_template(t: &str) {
    if let Ok(p) = endpoint_addr_path() {
        let tmp = p.with_extension("tmp");
        if std::fs::write(&tmp, format!("{t}\n")).and_then(|_| std::fs::rename(&tmp, &p)).is_err() {
            warn!("无法写入 {}（rfs-mounter pair 会用不了）", p.display());
        }
    }
}

/// 建好监听端点。返回 (监听器, 连接方式模板, 要提醒用户的话)。
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
async fn open_listener(margs: &cli::MounterArgs) -> Result<(Listener, String, Option<String>)> {
    let dir = identity_dir()?;
    if margs.quic {
        // 直连：沿用原来的证书文件，指纹不变，以前的连接地址照样能用（第一次还要配对一次）
        let (cert, key) = rfs_net::load_or_create_cert(&dir.join("cert.der"), &dir.join("key.der"))?;
        let (ep, fp) = rfs_net::quic_server(margs.bind, cert, key)?;
        info!("直连 QUIC 监听 UDP {}，证书指纹 {fp}", margs.bind);
        let env_host = std::env::var("RFS_PUBLIC_HOST").ok();
        let (host, warn) = cli::host_for_url(margs, env_host.as_deref(), cli::guess_local_ip());
        let t = rfs_proto::format_rfs_url(None, &host, margs.bind.port(), &fp, None);
        return Ok((Listener::Quic(ep), t, warn));
    }
    let key = rfs_net::load_or_create_secret(&dir.join("endpoint.key"))?;
    let id = *key.public().as_bytes();
    let ep = rfs_net::iroh_endpoint(key, &margs.relay, Some(margs.bind), false).await?;
    info!("iroh 已启动，公钥 {}，UDP {}", rfs_proto::hex32(&id), margs.bind);
    let wait = if margs.relay == rfs_proto::RelayChoice::Disabled { Duration::from_millis(500) } else { Duration::from_secs(10) };
    let (relay, addrs) = rfs_net::iroh_self_addr(&ep, wait).await;
    let mut warn = None;
    match (&margs.relay, relay) {
        (rfs_proto::RelayChoice::Disabled, _) => {}
        (_, Some(r)) => info!("已连上中继 {r}"),
        (_, None) => {
            warn = Some("还没连上中继（网络不通或中继地址不对）。同一内网可以直连；其他情况先检查服务器能否访问外网。".to_string());
        }
    }
    let t = cli::iroh_template(id, &margs.relay, iroh_addrs(margs, addrs));
    // 地址会变（换网络、NAT 映射变化）：定时刷新模板，`rfs-mounter pair` 总能拿到新的
    {
        let (ep, margs) = (ep.clone(), margs.clone());
        tokio::spawn(async move {
            let mut last = String::new();
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                let (_, addrs) = rfs_net::iroh_self_addr(&ep, Duration::from_millis(1)).await;
                let t = cli::iroh_template(id, &margs.relay, iroh_addrs(&margs, addrs));
                if t != last {
                    write_template(&t);
                    last = t;
                }
            }
        });
    }
    Ok((Listener::Iroh(ep), t, warn))
}

/// 连接码里的直连地址：iroh 发现的 + `--public-host`（解析成 IP）。
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn iroh_addrs(margs: &cli::MounterArgs, found: Vec<std::net::SocketAddr>) -> Vec<std::net::SocketAddr> {
    use std::net::ToSocketAddrs;
    let mut v = Vec::new();
    let host = margs.public_host.clone().or_else(|| std::env::var("RFS_PUBLIC_HOST").ok());
    if let Some(h) = host.map(|h| h.trim().to_string()).filter(|h| !h.is_empty()) {
        let hp = if h.contains(':') && !h.starts_with('[') { format!("[{h}]:{}", margs.bind.port()) } else { format!("{h}:{}", margs.bind.port()) };
        if let Ok(it) = hp.to_socket_addrs() {
            v.extend(it);
        }
    }
    v.extend(found);
    rfs_net::pick_addrs(v)
}

/// 本地端是谁、能不能用这个名字。返回挂载点该归谁（None = 用默认主人）。
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn check_peer(auth: &auth::Auth, conn: &Conn, hello: &Hello) -> std::result::Result<Option<String>, String> {
    let Some(id) = conn.peer_id() else {
        return Err("服务器要求本地端出示身份（新版 rfs-provider 会自动出示）：请升级 rfs-provider".to_string());
    };
    let rec = auth.authorize(&id, &hello.mount, hello.pair_token.as_ref())?;
    Ok(rec.owner)
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
async fn handle_connection(
    hub: Arc<Hub>,
    auth: Arc<auth::Auth>,
    default_owner: Owner,
    incoming: Pending,
    setup_root: Option<std::path::PathBuf>,
) -> Result<()> {
    let from = incoming.remote();
    let conn = incoming.connect().await?;

    // 握手限时，防止陌生连接一直占着；还没确认身份之前，消息大小也要限制
    let hello = tokio::time::timeout(Duration::from_secs(10), async {
        let mut rx = conn.accept_uni().await?;
        let h: Hello = read_frame_max(&mut rx, MAX_HELLO_FRAME).await?;
        Ok::<Hello, anyhow::Error>(h)
    })
    .await
    .map_err(|_| anyhow!("hello timed out ({from})"))?;
    let hello = match hello {
        Ok(h) => h,
        Err(e) => {
            // 多半是两端版本不一致（握手消息的格式变了）
            conn.close(VERSION_CODE, "协议版本不一致：请把 rfs-provider 和 rfs-mounter 升级到同一版本".as_bytes());
            return Err(anyhow!("bad hello from {from}: {e}"));
        }
    };

    if hello.version != PROTO_VERSION {
        conn.close(VERSION_CODE, "协议版本不一致：请把 rfs-provider 和 rfs-mounter 升级到同一版本".as_bytes());
        return Err(anyhow!(
            "protocol version mismatch: provider {} vs mounter {}",
            hello.version,
            PROTO_VERSION
        ));
    }

    // 名字来自对端，不能信任：先检查再用（它会变成目录名）
    let name = hello.mount.clone();
    if let Err(why) = check_mount_name(&name) {
        conn.close(REFUSED_CODE, format!("挂载名不合法：{why}").as_bytes());
        return Err(anyhow!("refused invalid mount name {name:?}: {why}"));
    }

    // 只接受配对过的电脑（第一次凭连接码里的一次性口令配对）
    let owner_spec = {
        let (auth, conn2, h) = (auth.clone(), conn.clone(), hello.clone());
        tokio::task::spawn_blocking(move || check_peer(&auth, &conn2, &h)).await?
    };
    let owner_spec = match owner_spec {
        Ok(o) => o,
        Err(why) => {
            conn.close(REFUSED_CODE, why.as_bytes());
            return Err(anyhow!("[{name}] refused {from}: {why}"));
        }
    };
    let owner = match owner_spec.as_deref() {
        Some(spec) => match resolve_owner(spec) {
            Ok(o) => o,
            Err(e) => {
                warn!("[{name}] 配对记录里的主人 {spec:?} 无效（{e:#}），改用默认主人");
                default_owner
            }
        },
        None => default_owner,
    };

    let server_mode = SERVER_MOUNT_AT.get().copied().unwrap_or_default();
    let wish = hub::Wish {
        local_root: hello.local_root.chars().take(4096).collect(),
        local_win: hello.local_win,
        mode: rfs_proto::MountAt::combine(server_mode, hello.mount_at),
        local_id: (hello.local_dev, hello.local_ino),
    };
    let slot = match hub.slot_for(&name, owner, &wish).await {
        Ok(s) => s,
        Err(r) => {
            conn.close(REFUSED_CODE, r.to_string().as_bytes());
            return Err(anyhow!("[{name}] refused: {r:?}"));
        }
    };
    let (net, core) = (&slot.net, &slot.core);

    // 同一个名字正被另一台（也配对过的）电脑用着：拒绝新的，而不是把原来的挤掉
    if let Some(cur) = net.current() {
        if cur.peer_id() != conn.peer_id() {
            conn.close(REFUSED_CODE, format!("名字 {name:?} 正被另一台电脑使用；换个名字（--name）再连").as_bytes());
            return Err(anyhow!("[{name}] refused {from}: name in use by another computer"));
        }
    }
    info!("[{name}] provider connected from {from}, applied_seq={}", hello.applied_seq);
    {
        // 连接刚建立时 iroh 可能先走中继，打洞成功后再换成直连：过一会儿记一下实际走的路径
        let c = conn.clone();
        let n = name.clone();
        tokio::spawn(async move {
            info!("[{n}] path: {}", c.path_summary());
            tokio::time::sleep(Duration::from_secs(5)).await;
            if c.close_reason().is_none() {
                info!("[{n}] path after 5s: {}", c.path_summary());
            }
        });
    }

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
    if !allow.is_empty() {
        // 第一次有本地端开启命令执行时，自动完成服务器这边的设置（钩子、代理目录、shell 集成），然后再生成代理。
        // 不阻塞这条连接：文件访问马上就能用。
        let (allow, deny, setup_root) = (allow.clone(), deny.clone(), setup_root.clone());
        tokio::spawn(async move {
            exec::ensure_setup(setup_root).await;
            #[cfg(any(windows, target_os = "macos"))]
            exec::sync_shims(allow, deny, cmds);
            #[cfg(not(any(windows, target_os = "macos")))]
            drop((allow, deny, cmds));
        });
    }
    if let Some(old) = net.replace_conn(Some(conn.clone())) {
        // 同一台电脑重连（旧连接还没超时）：新的取代旧的
        old.close(REPLACED_CODE, b"replaced by a new connection from the same computer");
    }
    // 告诉本地端实际挂在哪里（每次连上都说一次）。同名重连换了目录不会搬家：挂载点在第一次连上时就定了
    {
        let mut note = slot.note.clone();
        if !slot.local_root.is_empty() && slot.local_root != wish.local_root {
            warn!("[{name}] 本地目录从 {} 换成了 {}；挂载点不变（{}），要换位置请重启 rfs-mounter", slot.local_root, wish.local_root, slot.path);
            note.push_str(&format!("。注意：这个名字第一次连上时的本地目录是 {}，挂载点按那时定下，没有跟着换", slot.local_root));
        }
        if !note.is_empty() {
            let n = slot.net.clone();
            tokio::spawn(async move {
                let _ = n.rpc(rfs_proto::Op::Note { text: note }, Duration::from_secs(10)).await;
            });
        }
    }
    // 连接上后来开的单向流：第一帧说明用途。
    //  - Watch：本地端推送目录树和改动（v8），整条流按顺序应用到缓存；
    //  - Inventory：本地端装了新工具，更新“本地有哪些命令”。
    // 连接断开时这个循环自然结束。
    core.set_ignore(&hello.ignore);
    if hello.watch {
        info!("[{name}] provider will push its directory tree and changes ({} ignore rules)", hello.ignore.len());
    }
    {
        let (upd_conn, upd_net, core, name) = (conn.clone(), slot.net.clone(), core.clone(), name.clone());
        #[cfg(not(any(windows, target_os = "macos")))]
        drop(setup_root);
        tokio::spawn(async move {
            while let Ok(mut urx) = upd_conn.accept_uni().await {
                let head: Result<UniHead> = read_frame(&mut urx).await;
                match head {
                    Ok(UniHead::Watch) => {
                        let (c, n, core) = (upd_conn.clone(), upd_net.clone(), core.clone());
                        let name = name.clone();
                        tokio::spawn(async move {
                            loop {
                                let f: Result<Notice> = read_frame(&mut urx).await;
                                let Ok(f) = f else { break };
                                if !n.is_current(&c) {
                                    break;
                                }
                                core.apply_notice(&name, f);
                            }
                            // 推送流断了而连接还在（本地端的监视出了问题）：缓存回到每秒确认
                            if n.is_current(&c) && c.close_reason().is_none() {
                                core.apply_notice(&name, Notice::Lost { reason: "push stream ended".into() });
                            }
                        });
                    }
                    Ok(UniHead::Inventory(u)) => {
                        if allow.is_empty() || !upd_net.is_current(&upd_conn) {
                            continue;
                        }
                        let cmds = sanitize_cmds(u.local_cmds);
                        upd_net.set_local_cmds(cmds.clone());
                        #[cfg(any(windows, target_os = "macos"))]
                        {
                            exec::ensure_setup(setup_root.clone()).await; // 设置已经在进行或完成了：这里只是等它
                            exec::sync_shims(allow.clone(), deny.clone(), cmds);
                        }
                        #[cfg(not(any(windows, target_os = "macos")))]
                        drop(cmds);
                    }
                    Err(_) => {}
                }
            }
        });
    }

    let reason = conn.closed().await;
    let deliberate = reason.app_code() == Some(u64::from(BYE_CODE));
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

/// 服务器上的用户（用户名或 uid）→ uid/gid。
#[cfg(unix)]
fn resolve_owner(spec: &str) -> Result<Owner> {
    use std::ffi::{CStr, CString};
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    let rc = if let Ok(uid) = spec.parse::<u32>() {
        unsafe { libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut out) }
    } else {
        let c = CString::new(spec).map_err(|_| anyhow!("用户名不合法"))?;
        unsafe { libc::getpwnam_r(c.as_ptr(), &mut pwd, buf.as_mut_ptr(), buf.len(), &mut out) }
    };
    if rc != 0 || out.is_null() {
        // 纯数字的 uid 即使没有账号也可以用（组用同一个数字）
        if let Ok(uid) = spec.parse::<u32>() {
            return Ok(Owner { uid, gid: uid });
        }
        return Err(anyhow!("服务器上没有用户 {spec:?}"));
    }
    let _ = unsafe { CStr::from_ptr(pwd.pw_name) };
    Ok(Owner { uid: pwd.pw_uid, gid: pwd.pw_gid })
}

/// Windows：账号名（alice、DOMAIN\alice、alice@corp）或 SID → Owner（SID 记在 winacl 的表里）。
#[cfg(windows)]
fn resolve_owner(spec: &str) -> Result<Owner> {
    winacl::resolve(spec)
}

/// Windows 的默认主人：`--owner` / `RFS_OWNER`；否则是运行 rfs-mounter.exe 的账号。
/// 以系统服务账号运行时（普通用户进不去），以及查不到当前账号时，不限制访问（和以前一样）。
#[cfg(windows)]
fn default_owner(spec: Option<&str>) -> Result<Owner> {
    if let Some(s) = spec.map(str::to_string).or_else(|| std::env::var("RFS_OWNER").ok()).filter(|s| !s.trim().is_empty()) {
        auth::check_owner(s.trim())?;
        return resolve_owner(s.trim());
    }
    match winacl::process_sid() {
        Ok(sid) if !winutil::is_service_sid(&sid) => Ok(winacl::owner_for_sid(&sid)),
        Ok(_) => Ok(winacl::ANYONE),
        Err(e) => {
            warn!("查不到运行 rfs-mounter.exe 的账号（{e:#}），挂载的文件不限制访问");
            Ok(winacl::ANYONE)
        }
    }
}

/// 默认的主人：`--owner` / `RFS_OWNER`；否则以 root 运行时是挂载根目录的主人，其他情况是运行 rfs-mounter 的用户。
#[cfg(unix)]
fn default_owner(spec: Option<&str>, root: &std::path::Path) -> Result<Owner> {
    if let Some(s) = spec.map(str::to_string).or_else(|| std::env::var("RFS_OWNER").ok()).filter(|s| !s.trim().is_empty()) {
        auth::check_owner(s.trim())?;
        return resolve_owner(s.trim());
    }
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    if uid == 0 {
        use std::os::unix::fs::MetadataExt;
        if let Ok(md) = std::fs::metadata(root) {
            return Ok(Owner { uid: md.uid(), gid: md.gid() });
        }
    }
    Ok(Owner { uid, gid })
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
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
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
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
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
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
}

/// 监听、接受本地端连接，直到收到退出信号；退出前先锁住所有用户的访问并清空缓存。
/// 挂载/卸载由各平台的 main 负责。
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
async fn serve(
    hub: Arc<Hub>,
    margs: &cli::MounterArgs,
    default_owner: Owner,
    setup_root: Option<std::path::PathBuf>,
) -> Result<()> {
    let auth = Arc::new(auth::Auth::new(&identity_dir()?));
    let (listener, template, warn) = open_listener(margs).await?;
    write_template(&template);
    // 启动时就生成一个一次性口令，把“怎么连上来”直接打印出来：一行可以粘贴的命令
    let token = auth.new_token(None, None, Duration::from_secs(cli::DEFAULT_TTL_MIN * 60))?;
    let connect = cli::fill_template(&template, &token, None)?;
    info!("waiting for providers to connect (owner uid {} gid {})", default_owner.uid, default_owner.gid);
    println!("{}", cli::banner(margs, &connect, warn.as_deref(), cli::DEFAULT_TTL_MIN));

    loop {
        tokio::select! {
            incoming = listener.accept() => {
                let Some(incoming) = incoming else { break };
                let (hub, auth, setup_root) = (hub.clone(), auth.clone(), setup_root.clone());
                tokio::spawn(async move {
                    if let Err(e) = handle_connection(hub, auth, default_owner, incoming, setup_root).await {
                        warn!("connection ended: {e:#}");
                    }
                });
            }
            _ = shutdown_signal() => {
                info!("shutting down（再按一次 Ctrl-C 或发送 SIGTERM 可强制退出）");
                tokio::spawn(async {
                    shutdown_signal().await;
                    warn!("收到第二次退出信号，不再等待卸载，强制退出");
                    std::process::exit(130);
                });
                break;
            }
        }
    }

    // 一键断开：先锁住所有用户并清空缓存、关掉他们的连接，再关端点
    hub.lock_all().await;
    if let Ok(p) = endpoint_addr_path() {
        let _ = std::fs::remove_file(p);
    }
    listener.close().await;
    Ok(())
}

/// `rfs-mounter pair / unpair / paired`：管理哪些电脑可以连上来。
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn run_admin(cmd: cli::Cmd) -> Result<()> {
    let auth = auth::Auth::new(&identity_dir()?);
    match cmd {
        cli::Cmd::Pair(p) => {
            if let Some(o) = &p.owner {
                auth::check_owner(o)?;
                #[cfg(unix)]
                resolve_owner(o)?;
            }
            let t = std::fs::read_to_string(endpoint_addr_path()?).map_err(|_| {
                anyhow!("rfs-mounter 好像没有在运行（找不到 {}）。先启动 rfs-mounter，再运行 pair", endpoint_addr_path().map(|p| p.display().to_string()).unwrap_or_default())
            })?;
            let token = auth.new_token(p.name.as_deref(), p.owner.as_deref(), Duration::from_secs(p.ttl_min * 60))?;
            let connect = cli::fill_template(&t, &token, p.name.as_deref())?;
            println!("在【你的电脑】上，进入要共享的项目目录，运行：\n\n    rfs-provider {connect}\n");
            println!("这一行 {} 分钟内有效，只能配对一台电脑。", p.ttl_min);
            Ok(())
        }
        cli::Cmd::Unpair(name) => {
            let n = auth.unpair(&name)?;
            if n == 0 {
                println!("没有找到名字 {name:?} 的配对记录");
            } else {
                println!("已取消用过 {name:?} 的电脑的配对（共删掉 {n} 条记录）。它们正在用的连接下次断开后就连不上了；要立刻断开请重启 rfs-mounter");
            }
            Ok(())
        }
        cli::Cmd::Paired => {
            let rs = auth.records();
            if rs.is_empty() {
                println!("还没有配对过的电脑。运行 rfs-mounter pair 生成连接码");
            }
            for r in rs {
                println!("{:<24} {}  主人 {}", r.name, &rfs_proto::hex32(&r.id)[..16], r.owner.as_deref().unwrap_or("（默认）"));
            }
            Ok(())
        }
        cli::Cmd::Serve(_) => unreachable!(),
    }
}

/// Linux 的挂载句柄：丢弃时先卸载 FUSE，再删掉我们创建的空目录。
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct LinuxMount {
    session: Option<fuser::BackgroundSession>,
    path: std::path::PathBuf,
    /// 为了挂载而新建的目录（按新建顺序）；卸载后从深到浅删掉（只删空的）。
    created: Vec<std::path::PathBuf>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for LinuxMount {
    fn drop(&mut self) {
        drop(self.session.take()); // 丢弃会话 = 卸载
        // 有进程的当前目录还在挂载点里时，上面的卸载会因为“设备忙”失败；rfs-mounter 退出后它就成了
        // “Transport endpoint is not connected”的残留挂载，下次启动会直接失败。所以再做一次延迟卸载：
        // 挂载点马上从目录树里摘掉，等占用它的进程离开后内核再真正释放。没有残留时这一步什么也不做。
        #[cfg(target_os = "linux")]
        lazy_unmount(&self.path);
        for d in self.created.iter().rev() {
            let _ = std::fs::remove_dir(d); // 只会删掉空目录；失败就留着
        }
    }
}

/// 挂载点如果还挂着，就延迟卸载（root 用 umount2(MNT_DETACH)，普通用户用 fusermount3 -uz）。
#[cfg(target_os = "linux")]
fn lazy_unmount(path: &std::path::Path) {
    use std::os::unix::ffi::OsStrExt;
    let still_mounted = std::fs::read_to_string("/proc/self/mountinfo")
        .map(|m| {
            let want = path.as_os_str().as_bytes();
            // mountinfo 第 5 列是挂载点（空格等字符被转义成 \040，我们的挂载名不含这些字符）
            m.lines().any(|l| l.split(' ').nth(4).map(|p| p.as_bytes() == want).unwrap_or(false))
        })
        .unwrap_or(false);
    if !still_mounted {
        return;
    }
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return };
    let ok = unsafe { libc::umount2(c.as_ptr(), libc::MNT_DETACH) } == 0
        || std::process::Command::new("fusermount3")
            .args(["-u", "-z"])
            .arg(path)
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    if ok {
        warn!("{} 正被进程占用（当前目录还在里面），已改为延迟卸载：这些进程离开后自动释放", path.display());
    } else {
        warn!("没能卸载 {}；之后可执行 fusermount3 -u {} 清理", path.display(), path.display());
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn default_root() -> String {
    std::env::var("HOME").map(|h| format!("{h}/rfs")).unwrap_or_else(|_| "./rfs".to_string())
}

/// 给一个名字挂载 FUSE 文件系统（Linux 用 fusermount3，macOS 用 macFUSE 或 FUSE-T）。
/// 位置：按 `req.wish.mode`，默认先试和本地相同的路径（mountpath.rs 检查能不能用），做不到退回 `<root>/<名字>`。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn linux_mount(
    root: &std::path::Path,
    req: &hub::MountReq,
    core: Arc<Core>,
    rt: tokio::runtime::Handle,
) -> Result<hub::Mounted> {
    use rfs_proto::MountAt;
    let name = req.name;
    let owner = req.owner;
    let mut why_not = match req.wish.mode {
        MountAt::Name => "按设置使用 <挂载根目录>/<名字>（--mount-at name）".to_string(),
        _ if req.wish.local_root.is_empty() => "本地端没有报告目录路径".to_string(),
        _ => {
            let allowed = mountpath::allowed_roots();
            let am_root = unsafe { libc::geteuid() } == 0;
            let w = mountpath::Want {
                local_root: &req.wish.local_root,
                local_win: req.wish.local_win,
                owner_uid: owner.uid,
                root,
                taken: &req.taken,
                allowed: &allowed,
                am_root,
                source_id: req.wish.local_id,
            };
            let attempt = mountpath::plan(&w).and_then(|plan| {
                let made = mountpath::create_dirs(&plan, owner.uid, owner.gid, &owner_desc(owner))?;
                match fuse_mount(&plan.path, name, core.clone(), owner, rt.clone()) {
                    Ok(session) => Ok((plan.path, session, made)),
                    Err(e) => {
                        for d in made.iter().rev() {
                            let _ = std::fs::remove_dir(d);
                        }
                        Err(format!("挂载失败：{e:#}"))
                    }
                }
            });
            match attempt {
                Ok((path, session, created)) => {
                    info!("[{name}] mounted at {}（和本地同路径）", path.display());
                    let note = format!("已挂载在服务器的 {}，和你电脑上的路径相同", path.display());
                    return Ok(hub::Mounted {
                        path: path.to_string_lossy().into_owned(),
                        guard: Box::new(LinuxMount { session: Some(session), path, created }),
                        same: true,
                        note,
                    });
                }
                Err(why) => {
                    if req.wish.mode == MountAt::Same {
                        warn!("[{name}] 不能同路径挂载 {}：{why}；按 --mount-at same 拒绝连接", req.wish.local_root);
                        return Err(hub::SamePathRefused(why).into());
                    }
                    why
                }
            }
        }
    };
    if why_not.len() > 400 {
        why_not.truncate(why_not.char_indices().take_while(|(i, _)| *i < 400).last().map(|(i, c)| i + c.len_utf8()).unwrap_or(0));
    }
    let path = root.join(name);
    if req.wish.mode != MountAt::Name {
        info!("[{name}] 没有用同路径（{}）：{why_not}；退回 {}", req.wish.local_root, path.display());
    }
    std::fs::create_dir_all(&path).map_err(|e| {
        anyhow!(
            "cannot create mount point {}: {e} (如果提示 Transport endpoint is not connected，\
             说明上次异常退出留下了残留挂载，请先执行 {} {})",
            path.display(),
            if cfg!(target_os = "macos") { "umount -f" } else { "fusermount3 -u" },
            path.display()
        )
    })?;
    let session = match fuse_mount(&path, name, core, owner, rt) {
        Ok(s) => s,
        Err(e) => {
            let _ = std::fs::remove_dir(&path);
            return Err(e);
        }
    };
    info!("[{name}] mounted at {}", path.display());
    let note = format!("已挂载在服务器的 {}（没有用和你电脑相同的路径：{why_not}）", path.display());
    Ok(hub::Mounted {
        path: path.to_string_lossy().into_owned(),
        guard: Box::new(LinuxMount { session: Some(session), path: path.clone(), created: vec![path] }),
        same: false,
        note,
    })
}

/// 管理员命令里怎么称呼主人：用户名（查得到时），否则 uid。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn owner_desc(o: Owner) -> String {
    unsafe {
        let pw = libc::getpwuid(o.uid);
        if !pw.is_null() && !(*pw).pw_name.is_null() {
            if let Ok(n) = std::ffi::CStr::from_ptr((*pw).pw_name).to_str() {
                return n.to_string();
            }
        }
    }
    o.uid.to_string()
}

/// 在已经存在的目录 `path` 上挂载 FUSE。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn fuse_mount(
    path: &std::path::Path,
    name: &str,
    core: Arc<Core>,
    owner: Owner,
    rt: tokio::runtime::Handle,
) -> Result<fuser::BackgroundSession> {
    let fs = fusefs::RfsFs::new(core, rt, owner);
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
        // 额外的挂载选项（逗号分隔，原样传给 FUSE-T / macFUSE），用于试验，例如 RFS_MOUNT_OPTS=backend=smb。
        // 写错的选项会让挂载失败，错误会写进日志。
        if let Ok(extra) = std::env::var("RFS_MOUNT_OPTS") {
            for opt in extra.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                tracing::info!("额外挂载选项：{opt}");
                o.push(fuser::MountOption::CUSTOM(opt.to_string()));
            }
        }
        o
    };
    #[cfg(target_os = "linux")]
    let _ = name;
    fuser::spawn_mount2(fs, path, &options).map_err(|e| anyhow!("mount at {} failed: {e}", path.display()))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
async fn serve_main() -> Result<()> {
    Err(anyhow!(
        "rfs-mounter 只支持 Linux（FUSE）、macOS（macFUSE / FUSE-T）和 Windows（WinFsp）。请在服务器上构建它；本地端 rfs-provider 可以在任何平台运行。"
    ))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn serve_main() -> Result<()> {
    use std::path::PathBuf;

    init_logging();
    let margs = match cli::parse_cmd(std::env::args().skip(1).collect(), &default_root())? {
        cli::Cmd::Serve(m) => m,
        other => return run_admin(other),
    };
    let _ = SERVER_MOUNT_AT.set(margs.mount_at);
    info!(
        "rfs-mounter 启动（pid {}），挂载位置 {}（{}），退回时用挂载根目录 {}",
        std::process::id(),
        margs.mount_at.as_str(),
        match margs.mount_at {
            rfs_proto::MountAt::Auto => "和本地同路径，做不到就退回",
            rfs_proto::MountAt::Same => "只用和本地相同的路径",
            rfs_proto::MountAt::Name => "总是 <挂载根目录>/<名字>",
        },
        margs.root
    );
    let path = PathBuf::from(&margs.root);
    // 残留的 FUSE 挂载会让 stat 永远阻塞，所以放进阻塞线程并限时
    let canon = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&path)?;
            std::fs::canonicalize(&path)
        }),
    )
    .await;
    let canon = match canon {
        Ok(r) => r,
        Err(_) => {
            eprintln!(
                "访问挂载根目录 {} 超时（5 秒），它很可能是上次异常退出留下的残留挂载。请先执行 {} {}，然后重试",
                margs.root,
                if cfg!(target_os = "macos") { "umount -f" } else { "fusermount3 -u" },
                margs.root
            );
            // 卡住的线程在内核里，tokio 运行时收尾会一直等它，所以这里直接退出
            std::process::exit(1);
        }
    };
    let root = canon??;
    info!("mount root: {}", root.display());

    // 各个名字的挂载点在第一次有本地端用这个名字连上来时才创建
    let rt = tokio::runtime::Handle::current();
    let mounter: hub::Mounter = {
        let root = root.clone();
        Arc::new(move |req: &hub::MountReq, core: Arc<Core>| linux_mount(&root, req, core, rt.clone()))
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

    let owner = default_owner(margs.owner.as_deref(), &root)?;
    let res = serve(hub.clone(), &margs, owner, Some(root.clone())).await;
    if let Some(s) = exec_srv {
        s.stop();
    }
    let slots = hub.lock_all().await; // serve 出错提前返回时，也要保证先锁住再卸载
    match tokio::time::timeout(Duration::from_secs(10), hub::unmount_all(slots)).await {
        Ok(()) => info!("unmounted, cache wiped"),
        Err(_) => warn!("卸载超时（10 秒），挂载点可能正被占用；放弃等待。之后可执行 umount -f <挂载点> 清理"),
    }
    // 卸载线程若还卡在内核里，tokio 运行时收尾会一直等它，所以直接退出
    match res {
        Ok(()) => std::process::exit(0),
        Err(e) => {
            eprintln!("Error: {e:?}");
            std::process::exit(1)
        }
    }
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
async fn serve_main() -> Result<()> {
    init_logging();
    // 一个 WinFsp 卷（默认 R:，也可以是一个还不存在的目录，如 C:\rfs），每个名字是卷上的一个目录：R:\<名字>
    let margs = match cli::parse_cmd(std::env::args().skip(1).collect(), "R:")? {
        cli::Cmd::Serve(m) => m,
        other => return run_admin(other),
    };
    let _ = SERVER_MOUNT_AT.set(margs.mount_at);
    let mountpoint = margs.root.clone();
    let owner = default_owner(margs.owner.as_deref())?;
    info!("default owner: {}", winacl::describe(owner));

    // 没装 WinFsp 时给出明确提示后退出
    add_winfsp_to_path();
    let _init = winfsp::winfsp_init_or_die();

    let root_sd = winacl::sd_from_sddl(winutil::ROOT_SDDL)?;
    let router = winfs::Router::new(Some(root_sd));
    let mounted = winfs::mount(router.clone(), tokio::runtime::Handle::current(), &mountpoint)?;

    // 每个名字第一次连上来时登记到卷上（R:\<名字>），并按它的主人生成安全描述符
    let mp = mountpoint.trim_end_matches(['/', '\\']).to_string();
    // Windows 服务器暂不支持同路径挂载（一个 WinFsp 卷，每个名字是卷上的一个目录）：auto 退回 R:\<名字>，same 拒绝连接
    let mounter: hub::Mounter = Arc::new(move |req: &hub::MountReq, core: Arc<Core>| {
        let (name, owner) = (req.name, req.owner);
        let why = "Windows 服务器暂不支持同路径挂载";
        if req.wish.mode == rfs_proto::MountAt::Same {
            warn!("[{name}] {why}；按 --mount-at same 拒绝连接");
            return Err(hub::SamePathRefused(why.to_string()).into());
        }
        let sd = match winacl::owner_sid(owner) {
            Some(sid) => Some(winacl::sd_from_sddl(&winutil::owner_sddl(&sid))?),
            None => None,
        };
        info!("[{name}] available at {mp}\\{name}, access: {}", winacl::describe(owner));
        let path = format!("{mp}\\{name}");
        let note = if req.wish.mode == rfs_proto::MountAt::Name {
            format!("已挂载在服务器的 {path}")
        } else {
            format!("已挂载在服务器的 {path}（{why}）")
        };
        Ok(hub::Mounted { guard: Box::new(router.add(name, core, sd)) as hub::Guard, path, same: false, note })
    });
    let hub = Arc::new(Hub::multi(mounter, cache_bytes()?, max_mounts()?, allow_list()?));

    // 命令转发：失败只警告（文件挂载不受影响，只是没法把命令交给本地电脑）
    let exec_srv = match exec::start(hub.clone(), mountpoint.clone()) {
        Ok(s) => Some(s),
        Err(e) => {
            warn!("命令转发没有启动：{e:#}");
            None
        }
    };

    let res = serve(hub.clone(), &margs, owner, Some(std::path::PathBuf::from(&mountpoint))).await;
    if let Some(s) = exec_srv {
        s.stop();
    }
    let slots = hub.lock_all().await;
    hub::unmount_all(slots).await;
    tokio::task::block_in_place(|| mounted.unmount());
    info!("unmounted, cache wiped");
    res
}

/// 入口：先按调用名字分流（见 `run`）。以 rfs-run 或代理的名字被调用时，在这里就跑完退出——
/// 每条被拦截的命令都要经过这条路径，所以不初始化日志、多线程运行时、iroh 或 FUSE。
fn main() -> Result<()> {
    run::dispatch();
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(serve_main())
}
