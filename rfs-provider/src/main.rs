//! rfs-provider：运行在你自己的电脑上。
//! 主动连向服务器，然后应答服务器发来的文件请求。
//! 按 Ctrl-C 退出时会通知服务器“我是主动离开的”，服务器立刻清空缓存并拒绝访问。

use anyhow::{anyhow, Result};
use rfs_proto::{
    check_mount_name, read_frame, write_frame, Code, Entry, Hello, Op, Reply, Request, Response,
    BYE_CODE, MAX_READ, PROTO_VERSION, REFUSED_CODE, REPLACED_CODE, VERSION_CODE,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, UNIX_EPOCH};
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
        Ok(Self { root, state_file, conflict_dir, applied_seq })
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

    // ---- 只读操作（可并发，持读锁）----

    fn handle_read(&self, op: Op) -> Reply {
        match self.read_inner(op) {
            Ok(r) => r,
            Err(f) => Reply::Failed { code: f.code, msg: f.msg },
        }
    }

    fn read_inner(&self, op: Op) -> R<Reply> {
        match op {
            Op::Stat { path } => Ok(Reply::Stat(entry_of(&self.safe(&path)?)?)),
            Op::ListDir { path } => {
                let dir = self.safe(&path)?;
                let mut out = BTreeMap::new();
                for ent in std::fs::read_dir(dir)? {
                    let ent = ent?;
                    let p = ent.path();
                    if ent.file_type()?.is_symlink() {
                        // 指向导出目录之外的符号链接直接隐藏
                        match std::fs::canonicalize(&p) {
                            Ok(t) if t.starts_with(&self.root) => {}
                            _ => continue,
                        }
                    }
                    let md = match std::fs::metadata(&p) {
                        Ok(m) => m,
                        Err(_) => continue,
                    };
                    out.insert(ent.file_name().to_string_lossy().into_owned(), entry_from(&md));
                }
                Ok(Reply::Entries(out))
            }
            Op::Read { path, offset, len } => {
                let p = self.safe(&path)?;
                let mut f = File::open(&p)?;
                let mtime = mtime_ns(&f.metadata()?);
                f.seek(SeekFrom::Start(offset))?;
                let mut data = Vec::new();
                f.take(len.min(MAX_READ) as u64).read_to_end(&mut data)?;
                Ok(Reply::Data { data, mtime_ns: mtime })
            }
            Op::Sync { path } => {
                let p = self.safe(&path)?;
                if let Ok(f) = OpenOptions::new().write(true).open(&p) {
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
        let entry = self.safe(path).ok().and_then(|p| entry_of(&p).ok());
        Ok(Reply::Done { dup: true, entry })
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
                match std::fs::rename(&a, &b) {
                    Ok(()) => {}
                    // 源已经不在、目标已经在：说明上一次已经执行成功，只是应答丢了
                    Err(e)
                        if e.kind() == std::io::ErrorKind::NotFound
                            && std::fs::symlink_metadata(&b).is_ok() => {}
                    Err(e) => return Err(e.into()),
                }
                self.commit(seq);
                Ok(Reply::Done { dup: false, entry: entry_of(&b).ok() })
            }
            Op::SetLen { path, len, seq } => {
                if seq <= self.applied_seq {
                    return self.dup(&path);
                }
                let p = self.safe(&path)?;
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
                        // 否则就是你在本地改过这个文件：不覆盖，把被拒绝的数据另存一份
                        self.save_conflict(seq, &path, offset, &data);
                        return Ok(Reply::Conflict { current_mtime_ns: cur });
                    }
                }
                let mut f = OpenOptions::new().write(true).open(&p)?;
                f.seek(SeekFrom::Start(offset))?;
                f.write_all(&data)?;
                drop(f);
                self.commit(seq);
                Ok(Reply::Done { dup: false, entry: Some(entry_of(&p)?) })
            }
            _ => Err(Fail::new(Code::Invalid, "not a modifying op")),
        }
    }
}

// ------------------------------------------------------------------ QUIC 客户端

/// 开发阶段：跳过服务器证书校验（链路仍然是加密的，但没有身份认证）。
/// 认证做好之后必须删掉这一段，换成证书指纹固定或双向认证。
#[derive(Debug)]
struct SkipVerify(Arc<rustls::crypto::CryptoProvider>);

impl ServerCertVerifier for SkipVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn client_config() -> Result<quinn::ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(SkipVerify(provider)))
        .with_no_client_auth();
    let quic = quinn::crypto::rustls::QuicClientConfig::try_from(tls)?;
    let mut cfg = quinn::ClientConfig::new(Arc::new(quic));
    let mut tc = quinn::TransportConfig::default();
    tc.keep_alive_interval(Some(Duration::from_secs(5)));
    tc.max_idle_timeout(Some(Duration::from_secs(30).try_into()?));
    cfg.transport_config(Arc::new(tc));
    Ok(cfg)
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

/// 单次连接。返回 Ok(true) 表示用户按了 Ctrl-C，应该退出。
async fn session(
    endpoint: &quinn::Endpoint,
    addr: SocketAddr,
    name: &str,
    p: Arc<RwLock<Provider>>,
    delay: &mut Duration,
) -> Result<bool> {
    let conn = tokio::select! {
        c = async { Ok::<quinn::Connection, anyhow::Error>(endpoint.connect(addr, "rfs")?.await?) } => c?,
        _ = shutdown_signal() => return Ok(true),
    };
    *delay = Duration::from_secs(1); // 连上了，退避时间复位
    info!("connected to {addr} as {name:?}");

    let applied_seq = p.read().unwrap().applied_seq;
    let mut hello_tx = conn.open_uni().await?;
    write_frame(
        &mut hello_tx,
        &Hello { version: PROTO_VERSION, applied_seq, mount: name.to_string() },
    )
    .await?;
    hello_tx.finish()?;

    loop {
        tokio::select! {
            acc = conn.accept_bi() => {
                // 连接断开时这里返回错误，上层会触发重连；
                // 但服务器明确拒绝我们时（见 Refused）不重连，直接把原因告诉用户
                let (mut tx, mut rx) = match acc {
                    Ok(s) => s,
                    Err(quinn::ConnectionError::ApplicationClosed(ac)) => {
                        let code = ac.error_code.into_inner();
                        let fatal = [VERSION_CODE, REPLACED_CODE, REFUSED_CODE]
                            .iter()
                            .any(|c| u64::from(*c) == code);
                        if fatal {
                            let why = String::from_utf8_lossy(&ac.reason).into_owned();
                            return Err(Refused(format!("服务器关闭了连接：{why}（代码 {code}）")).into());
                        }
                        return Err(quinn::ConnectionError::ApplicationClosed(ac).into());
                    }
                    Err(e) => return Err(e.into()),
                };
                let p = p.clone();
                tokio::spawn(async move {
                    let res: Result<()> = async {
                        let req: Request = read_frame(&mut rx).await?;
                        let id = req.id;
                        let op = req.op;
                        // 磁盘读写是阻塞调用，放到阻塞线程池；只读操作并发，修改操作串行
                        let reply = tokio::task::spawn_blocking(move || {
                            if op.is_read_only() {
                                p.read().unwrap().handle_read(op)
                            } else {
                                p.write().unwrap().handle_mut(op)
                            }
                        })
                        .await?;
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
            _ = shutdown_signal() => {
                info!("leaving on purpose; telling the server to lock down");
                conn.close(BYE_CODE.into(), b"bye");
                endpoint.wait_idle().await;
                return Ok(true);
            }
        }
    }
}

const USAGE: &str = "usage: rfs-provider <server-host:port> <export-root> --name <名字> [state-dir]\n\
  --name   你的目录在服务器上的名字，会出现在 <mount-root>/<名字>；也可以用环境变量 RFS_NAME 代替\n\
           只允许字母、数字、-、_、.，且以字母或数字开头。多个人共用一台服务器时请各用各的名字";

/// 命令行参数。
#[derive(Debug)]
struct Cli {
    addr: SocketAddr,
    root: String,
    state_dir: Option<PathBuf>,
    name: String,
}

/// 解析命令行。`--name`（或 `-n`、`--name=x`）可以出现在任意位置；其余按位置：服务器地址、导出目录、可选的状态目录。
/// `env_name` 是环境变量 RFS_NAME 的值，命令行没给 `--name` 时使用。
fn parse_cli(args: Vec<String>, env_name: Option<String>) -> Result<Cli> {
    let mut name: Option<String> = None;
    let mut pos: Vec<String> = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        if a == "--name" || a == "-n" {
            name = Some(it.next().ok_or_else(|| anyhow!("--name 后面需要一个名字\n{USAGE}"))?);
        } else if let Some(v) = a.strip_prefix("--name=") {
            name = Some(v.to_string());
        } else {
            pos.push(a);
        }
    }
    if pos.len() < 2 || pos.len() > 3 {
        return Err(anyhow!(USAGE));
    }
    let name = name
        .or(env_name)
        .ok_or_else(|| anyhow!("缺少 --name（也可以设置环境变量 RFS_NAME）\n{USAGE}"))?;
    check_mount_name(&name).map_err(|e| anyhow!("--name {name:?} 不合法：{e}"))?;

    let mut pos = pos.into_iter();
    let addr: SocketAddr = pos.next().unwrap().parse()?;
    let root = pos.next().unwrap();
    let state_dir = pos.next().map(PathBuf::from);
    Ok(Cli { addr, root, state_dir, name })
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
    tracing_subscriber::fmt::init();
    let cli = parse_cli(std::env::args().skip(1).collect(), std::env::var("RFS_NAME").ok())?;
    let state_dir = match cli.state_dir {
        Some(d) => d,
        None => default_state_dir()?,
    };
    let provider = Arc::new(RwLock::new(Provider::new(&cli.root, &state_dir)?));
    info!(
        "exporting {} as {:?}; state in {}; applied_seq={}",
        cli.root,
        cli.name,
        state_dir.display(),
        provider.read().unwrap().applied_seq
    );

    let local: SocketAddr = if cli.addr.is_ipv6() { "[::]:0".parse()? } else { "0.0.0.0:0".parse()? };
    let mut endpoint = quinn::Endpoint::client(local)?;
    endpoint.set_default_client_config(client_config()?);

    // 指数退避加抖动：1 秒起步，每次翻倍，上限 60 秒；连上之后在 session 里复位
    let mut delay = Duration::from_secs(1);
    loop {
        match session(&endpoint, cli.addr, &cli.name, provider.clone(), &mut delay).await {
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
        let c = parse_cli(v(&["1.2.3.4:7000", "/proj", "--name=carol"]), None).unwrap();
        assert_eq!(c.name, "carol");
        // 命令行优先于环境变量；没有命令行时用环境变量
        let c = parse_cli(v(&["1.2.3.4:7000", "/proj", "--name", "x1"]), Some("envname".into())).unwrap();
        assert_eq!(c.name, "x1");
        let c = parse_cli(v(&["1.2.3.4:7000", "/proj"]), Some("envname".into())).unwrap();
        assert_eq!(c.name, "envname");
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
