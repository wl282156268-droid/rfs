//! rfs 的网络层。两种连接方式，对上层提供同一套接口（[`Conn`]、[`SendS`]、[`RecvS`]、[`Listener`]）：
//!
//! - **iroh（默认）**：按公钥拨号。两端都不需要公网 IP：能打洞就直连，打不通走中继（默认用 n0 的公共中继，
//!   也可以 `--relay <URL>` 用自建的 iroh-relay）。双方身份都由公钥确认，中继只转发加密后的数据。
//! - **直连 QUIC（`rfs-mounter --quic`）**：原来的方式。服务器监听一个 UDP 端口，本地端用 `rfs://…#指纹` 连过去。
//!   服务器身份靠证书指纹确认；本地端出示自己的客户端证书，服务器靠它的指纹认出是哪台配对过的电脑。
//!
//! 两种方式下“这台电脑是谁”都是一个 32 字节的标识（[`Conn::peer_id`]）：iroh 下是对方的公钥，
//! 直连 QUIC 下是对方客户端证书的 SHA-256。服务器用它判断能不能用某个名字（见 rfs-mounter 的 auth 模块）。

use anyhow::{anyhow, Context, Result};
use rfs_proto::RelayChoice;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskCx, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

pub use iroh;

/// 心跳间隔和空闲超时：断线 30 秒内能发现，NAT 映射也不会因为长时间没流量而失效。
const KEEP_ALIVE: Duration = Duration::from_secs(5);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

// ------------------------------------------------------------------ 连接和流

/// 一条连接（iroh 或直连 QUIC）。克隆很便宜，克隆出来的是同一条连接。
#[derive(Clone, Debug)]
pub enum Conn {
    Quic(quinn::Connection),
    Iroh(iroh::endpoint::Connection),
}

/// 发送方向的流。
#[derive(Debug)]
pub enum SendS {
    Quic(quinn::SendStream),
    Iroh(iroh::endpoint::SendStream),
}

/// 接收方向的流。
#[derive(Debug)]
pub enum RecvS {
    Quic(quinn::RecvStream),
    Iroh(iroh::endpoint::RecvStream),
}

/// 连接为什么关闭了。
#[derive(Debug, Clone)]
pub enum Closed {
    /// 对方（或我们自己）用应用层错误码主动关闭。
    App { code: u64, reason: Vec<u8> },
    /// 其他原因：超时、网络断开、本地关闭等。
    Other(String),
}

impl Closed {
    pub fn app_code(&self) -> Option<u64> {
        match self {
            Closed::App { code, .. } => Some(*code),
            Closed::Other(_) => None,
        }
    }

    pub fn reason_text(&self) -> String {
        match self {
            Closed::App { reason, .. } => String::from_utf8_lossy(reason).into_owned(),
            Closed::Other(s) => s.clone(),
        }
    }
}

impl std::fmt::Display for Closed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Closed::App { code, reason } => write!(f, "closed by peer: {} (code {code})", String::from_utf8_lossy(reason)),
            Closed::Other(s) => write!(f, "{s}"),
        }
    }
}

impl std::error::Error for Closed {}

impl From<quinn::ConnectionError> for Closed {
    fn from(e: quinn::ConnectionError) -> Self {
        match e {
            quinn::ConnectionError::ApplicationClosed(ac) => {
                Closed::App { code: ac.error_code.into_inner(), reason: ac.reason.to_vec() }
            }
            other => Closed::Other(other.to_string()),
        }
    }
}

impl From<iroh::endpoint::ConnectionError> for Closed {
    fn from(e: iroh::endpoint::ConnectionError) -> Self {
        match e {
            iroh::endpoint::ConnectionError::ApplicationClosed(ac) => {
                Closed::App { code: ac.error_code.into_inner(), reason: ac.reason.to_vec() }
            }
            other => Closed::Other(other.to_string()),
        }
    }
}

impl Conn {
    pub async fn open_bi(&self) -> Result<(SendS, RecvS), Closed> {
        match self {
            Conn::Quic(c) => {
                let (t, r) = c.open_bi().await?;
                Ok((SendS::Quic(t), RecvS::Quic(r)))
            }
            Conn::Iroh(c) => {
                let (t, r) = c.open_bi().await?;
                Ok((SendS::Iroh(t), RecvS::Iroh(r)))
            }
        }
    }

    pub async fn open_uni(&self) -> Result<SendS, Closed> {
        match self {
            Conn::Quic(c) => Ok(SendS::Quic(c.open_uni().await?)),
            Conn::Iroh(c) => Ok(SendS::Iroh(c.open_uni().await?)),
        }
    }

    pub async fn accept_bi(&self) -> Result<(SendS, RecvS), Closed> {
        match self {
            Conn::Quic(c) => {
                let (t, r) = c.accept_bi().await?;
                Ok((SendS::Quic(t), RecvS::Quic(r)))
            }
            Conn::Iroh(c) => {
                let (t, r) = c.accept_bi().await?;
                Ok((SendS::Iroh(t), RecvS::Iroh(r)))
            }
        }
    }

    pub async fn accept_uni(&self) -> Result<RecvS, Closed> {
        match self {
            Conn::Quic(c) => Ok(RecvS::Quic(c.accept_uni().await?)),
            Conn::Iroh(c) => Ok(RecvS::Iroh(c.accept_uni().await?)),
        }
    }

    pub fn close(&self, code: u32, reason: &[u8]) {
        match self {
            Conn::Quic(c) => c.close(code.into(), reason),
            Conn::Iroh(c) => c.close(code.into(), reason),
        }
    }

    /// 等到连接关闭，返回原因。
    pub async fn closed(&self) -> Closed {
        match self {
            Conn::Quic(c) => c.closed().await.into(),
            Conn::Iroh(c) => c.closed().await.into(),
        }
    }

    /// 已经关闭了吗？关闭了就给出原因。
    pub fn close_reason(&self) -> Option<Closed> {
        match self {
            Conn::Quic(c) => c.close_reason().map(Into::into),
            Conn::Iroh(c) => c.close_reason().map(Into::into),
        }
    }

    /// 同一进程里唯一标识这条连接（用来判断“是不是当前那条”）。
    pub fn stable_id(&self) -> usize {
        match self {
            Conn::Quic(c) => c.stable_id().wrapping_mul(2),
            Conn::Iroh(c) => c.stable_id().wrapping_mul(2).wrapping_add(1),
        }
    }

    /// 对方是谁：iroh 下是对方的公钥；直连 QUIC 下是对方客户端证书的 SHA-256（没有出示证书则为 None）。
    pub fn peer_id(&self) -> Option<[u8; 32]> {
        match self {
            Conn::Iroh(c) => Some(*c.remote_id().as_bytes()),
            Conn::Quic(c) => {
                let any = c.peer_identity()?;
                let certs = any.downcast::<Vec<rustls::pki_types::CertificateDer<'static>>>().ok()?;
                let first = certs.first()?;
                Some(cert_id(first.as_ref()))
            }
        }
    }

    /// 一句话描述这条连接现在走的路径（日志用）：直连还是中继、往返时延。
    pub fn path_summary(&self) -> String {
        match self {
            Conn::Quic(c) => format!("direct QUIC {} rtt {}ms", c.remote_address(), c.rtt().as_millis()),
            Conn::Iroh(c) => {
                let paths = c.paths();
                let sel = paths.iter().find(|p| p.is_selected());
                match sel {
                    Some(p) if p.is_relay() => format!("via relay, rtt {}ms", p.rtt().as_millis()),
                    Some(p) => format!("direct {:?}, rtt {}ms", p.remote_addr(), p.rtt().as_millis()),
                    None => "path not selected yet".to_string(),
                }
            }
        }
    }

    /// 当前是否经由中继（iroh）。直连 QUIC 永远是 false。
    pub fn is_relayed(&self) -> Option<bool> {
        match self {
            Conn::Quic(_) => Some(false),
            Conn::Iroh(c) => c.paths().iter().find(|p| p.is_selected()).map(|p| p.is_relay()),
        }
    }
}

impl SendS {
    /// 写完了：告诉对方这个方向不会再有数据。
    pub fn finish(&mut self) -> Result<()> {
        match self {
            SendS::Quic(s) => s.finish().map_err(|e| anyhow!("{e}")),
            SendS::Iroh(s) => s.finish().map_err(|e| anyhow!("{e}")),
        }
    }

    /// 放弃这个流（对方读到的是错误，而不是正常结束）。
    pub fn reset(&mut self, code: u32) {
        match self {
            SendS::Quic(s) => {
                let _ = s.reset(code.into());
            }
            SendS::Iroh(s) => {
                let _ = s.reset(code.into());
            }
        }
    }
}

impl AsyncWrite for SendS {
    fn poll_write(self: Pin<&mut Self>, cx: &mut TaskCx<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            SendS::Quic(s) => AsyncWrite::poll_write(Pin::new(s), cx, buf),
            SendS::Iroh(s) => AsyncWrite::poll_write(Pin::new(s), cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskCx<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            SendS::Quic(s) => AsyncWrite::poll_flush(Pin::new(s), cx),
            SendS::Iroh(s) => AsyncWrite::poll_flush(Pin::new(s), cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskCx<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            SendS::Quic(s) => AsyncWrite::poll_shutdown(Pin::new(s), cx),
            SendS::Iroh(s) => AsyncWrite::poll_shutdown(Pin::new(s), cx),
        }
    }
}

impl AsyncRead for RecvS {
    fn poll_read(self: Pin<&mut Self>, cx: &mut TaskCx<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            RecvS::Quic(s) => AsyncRead::poll_read(Pin::new(s), cx, buf),
            RecvS::Iroh(s) => AsyncRead::poll_read(Pin::new(s), cx, buf),
        }
    }
}

/// 证书标识：证书 DER 的 SHA-256。
pub fn cert_id(der: &[u8]) -> [u8; 32] {
    let d = ring::digest::digest(&ring::digest::SHA256, der);
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

// ------------------------------------------------------------------ 身份文件

/// 写一个只有自己能读的文件（私钥用）。
fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).with_context(|| format!("创建目录 {}", d.display()))?;
    }
    let tmp = path.with_extension("tmp");
    #[cfg(unix)]
    let mut f = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?
    };
    #[cfg(not(unix))]
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// iroh 私钥（32 字节）：有就读，没有就生成并保存。公钥就是这台机器在 iroh 里的“地址”和身份。
pub fn load_or_create_secret(path: &Path) -> Result<iroh::SecretKey> {
    if let Ok(b) = std::fs::read(path) {
        let arr: [u8; 32] = b
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("{} 不是有效的私钥文件（应为 32 字节）；删掉它会生成新的身份", path.display()))?;
        return Ok(iroh::SecretKey::from_bytes(&arr));
    }
    let k = iroh::SecretKey::generate();
    write_private(path, &k.to_bytes())?;
    Ok(k)
}

/// 直连 QUIC 用的自签证书 + 私钥：有就读，没有就生成并保存。返回 (证书 DER, PKCS#8 私钥 DER)。
pub fn load_or_create_cert(cert_path: &Path, key_path: &Path) -> Result<(Vec<u8>, Vec<u8>)> {
    if let (Ok(c), Ok(k)) = (std::fs::read(cert_path), std::fs::read(key_path)) {
        return Ok((c, k));
    }
    let ck = rcgen::generate_simple_self_signed(vec!["rfs".to_string()])?;
    let cert: Vec<u8> = ck.cert.der().to_vec();
    let key: Vec<u8> = ck.key_pair.serialize_der();
    if let Some(d) = cert_path.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(cert_path, &cert)?;
    write_private(key_path, &key)?;
    Ok((cert, key))
}

// ------------------------------------------------------------------ iroh

/// 把连接码里的中继选择转成 iroh 的设置。
pub fn relay_mode(r: &RelayChoice) -> Result<iroh::RelayMode> {
    Ok(match r {
        RelayChoice::Default => iroh::RelayMode::Default,
        RelayChoice::Disabled => iroh::RelayMode::Disabled,
        RelayChoice::Custom(u) => {
            let url: iroh::RelayUrl = u.parse().map_err(|e| anyhow!("中继地址 {u:?} 不合法：{e}"))?;
            iroh::RelayMode::Custom(iroh::RelayMap::from(url))
        }
    })
}

/// 建一个 iroh 端点。
///
/// - 默认中继：用 n0 的公共中继，并用 n0 的 DNS 服务发布 / 查询“这个公钥现在在哪个中继、哪些地址”，
///   服务器换了网络或换了中继，本地端仍然找得到它。
/// - 自建中继 / 不用中继：不做任何发布和查询（不依赖任何第三方），地址全靠连接码里写的。
///
/// `bind`：服务器固定一个 UDP 端口（便于放行防火墙、做端口映射）；本地端用随机端口。
/// `relay_only`：测试用，只走中继、不用任何直连路径。
pub async fn iroh_endpoint(
    key: iroh::SecretKey,
    relay: &RelayChoice,
    bind: Option<SocketAddr>,
    relay_only: bool,
) -> Result<iroh::Endpoint> {
    let mut tcb = iroh::endpoint::QuicTransportConfig::builder()
        .keep_alive_interval(KEEP_ALIVE)
        .max_idle_timeout(Some(IDLE_TIMEOUT.try_into()?));
    if let Some(w) = initial_window() {
        let mut cc = noq_proto::congestion::CubicConfig::default();
        cc.initial_window(w);
        tcb = tcb.congestion_controller_factory(Arc::new(cc));
    }
    if let Some(n) = packet_threshold() {
        tcb = tcb.packet_threshold(n);
    }
    if let Some(t) = time_threshold() {
        tcb = tcb.time_threshold(t);
    }
    let tc = tcb.build();
    let b = match relay {
        RelayChoice::Default => iroh::Endpoint::builder(iroh::endpoint::presets::N0),
        _ => iroh::Endpoint::builder(iroh::endpoint::presets::Minimal),
    };
    let mut b = b
        .secret_key(key)
        .alpns(vec![rfs_proto::ALPN.to_vec()])
        .relay_mode(relay_mode(relay)?)
        .transport_config(tc);
    // 有 HTTPS_PROXY / HTTP_PROXY 时经代理连中继。iroh 自己不看 NO_PROXY，所以自建中继在 NO_PROXY 里
    // （比如内网地址、127.0.0.1）时不走代理，否则会被送到连不到它的代理上。
    if !relay_bypasses_proxy(relay, std::env::var("NO_PROXY").or_else(|_| std::env::var("no_proxy")).ok().as_deref()) {
        b = b.proxy_from_env();
    }
    if relay_only {
        b = b.clear_ip_transports();
    } else if let Some(addr) = bind {
        b = b.bind_addr(addr).map_err(|e| anyhow!("无法使用地址 {addr}：{e}"))?;
    }
    let ep = b.bind().await.map_err(|e| anyhow!("启动 iroh 失败：{e}"))?;
    Ok(ep)
}

/// 自建中继的主机是否被 NO_PROXY 排除在代理之外。支持 `*`、主机名、域名后缀（`.example.com` 或 `example.com`）、
/// IP 和 CIDR（`10.0.0.0/8`）。
fn relay_bypasses_proxy(relay: &RelayChoice, no_proxy: Option<&str>) -> bool {
    let (RelayChoice::Custom(url), Some(list)) = (relay, no_proxy) else { return false };
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let authority = rest.split('/').next().unwrap_or("");
    let authority = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    let host = if let Some(v6) = authority.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    }
    .to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    let ip: Option<std::net::IpAddr> = host.parse().ok();
    list.split(',').map(|e| e.trim().to_ascii_lowercase()).filter(|e| !e.is_empty()).any(|e| {
        if e == "*" || e == host {
            return true;
        }
        if let (Some(ip), Some((net, bits))) = (ip, e.split_once('/')) {
            if let (Ok(net), Ok(bits)) = (net.parse::<std::net::IpAddr>(), bits.parse::<u32>()) {
                return in_cidr(ip, net, bits);
            }
        }
        if ip.is_some() {
            return false;
        }
        let suffix = e.trim_start_matches("*.").trim_start_matches('.');
        host.ends_with(&format!(".{suffix}")) || host == suffix
    })
}

fn in_cidr(ip: std::net::IpAddr, net: std::net::IpAddr, bits: u32) -> bool {
    use std::net::IpAddr::*;
    match (ip, net) {
        (V4(a), V4(n)) if bits <= 32 => {
            let m = if bits == 0 { 0 } else { u32::MAX << (32 - bits) };
            u32::from(a) & m == u32::from(n) & m
        }
        (V6(a), V6(n)) if bits <= 128 => {
            let m = if bits == 0 { 0 } else { u128::MAX << (128 - bits) };
            u128::from(a) & m == u128::from(n) & m
        }
        _ => false,
    }
}

/// 按连接码拨号。
pub async fn iroh_connect(ep: &iroh::Endpoint, code: &rfs_proto::ConnectCode) -> Result<Conn> {
    let id = iroh::PublicKey::from_bytes(&code.server).map_err(|e| anyhow!("连接码里的服务器公钥无效：{e}"))?;
    let mut addr = iroh::EndpointAddr::new(id);
    if let RelayChoice::Custom(u) = &code.relay {
        addr = addr.with_relay_url(u.parse().map_err(|e| anyhow!("中继地址无效：{e}"))?);
    }
    // 默认中继：服务器当前在哪个中继由 DNS 查到，这里不用写
    for a in &code.addrs {
        addr = addr.with_ip_addr(*a);
    }
    let c = ep.connect(addr, rfs_proto::ALPN).await.map_err(|e| anyhow!("{e}"))?;
    Ok(Conn::Iroh(c))
}

// ------------------------------------------------------------------ 直连 QUIC

/// 服务器校验本地端的客户端证书：任何自签证书都接受（身份由证书指纹决定，交给上层按配对记录判断），
/// 但握手签名照常校验，证明对方确实持有这张证书的私钥。
#[derive(Debug)]
struct AnyClientCert(Arc<rustls::crypto::CryptoProvider>);

impl rustls::server::danger::ClientCertVerifier for AnyClientCert {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        // 不强制：老版本的本地端不带证书也能握手成功，然后在上层收到清楚的“请升级 / 请配对”提示
        false
    }

    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<rustls::server::danger::ClientCertVerified, rustls::Error> {
        Ok(rustls::server::danger::ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// QUIC 的初始拥塞窗口（字节）。默认 1 MiB；环境变量 `RFS_QUIC_IW` 可改，0 = 用 QUIC 库自己的默认值（约 12 KB）。
///
/// 为什么改：rfs 的写入是直写，一次 128 KB 写完要等应答，链路大部分时间空着，拥塞控制把这算作“应用不够快”，
/// 窗口不再增长；而发送节奏（pacing）按“窗口 ÷ 往返时间”的速度发。窗口停在一两百 KB 时，128 KB 光是发出去就要半个往返，
/// 延迟 50 毫秒（往返 100 毫秒）时每次写要 2 个往返（实测 190 毫秒）。初始窗口 1 MiB 后是 1.2 个往返（120 毫秒）。
/// 发送节奏仍然把这 1 MiB 摊开在一个往返里发，不是一下子打出去；真的丢包了，拥塞控制照常把窗口降下来。
fn initial_window() -> Option<u64> {
    match std::env::var("RFS_QUIC_IW").ok().and_then(|v| v.trim().parse::<u64>().ok()) {
        Some(0) => None,
        Some(w) => Some(w.max(12_000)),
        None => Some(1024 * 1024),
    }
}

fn quinn_transport() -> Result<quinn::TransportConfig> {
    let mut tc = quinn::TransportConfig::default();
    tc.keep_alive_interval(Some(KEEP_ALIVE));
    tc.max_idle_timeout(Some(IDLE_TIMEOUT.try_into()?));
    if let Some(w) = initial_window() {
        let mut cc = quinn::congestion::CubicConfig::default();
        cc.initial_window(w);
        tc.congestion_controller_factory(Arc::new(cc));
    }
    if let Some(n) = packet_threshold() {
        tc.packet_threshold(n);
    }
    if let Some(t) = time_threshold() {
        tc.time_threshold(t);
    }
    Ok(tc)
}

/// QUIC 判定丢包的规则：主要按时间——一个包发出 1.5 个往返还没被确认、而它后面发的包已经确认了，才算丢了
/// （QUIC 默认 1.125 个往返，或者后面已经有 3 个包被确认）。环境变量 `RFS_QUIC_REORDER_T` 可改倍数。
///
/// 为什么改：网络让包乱序时（比如 `tc netem delay 50ms 10ms` 的抖动，或者多条路径的移动网络），默认规则把乱序当成丢包，
/// 每次都重传、把拥塞窗口减半。延迟 50±10 毫秒时写 5 MB 要 57–115 秒、还会超时出错（文档里“每次写约 1 秒”就是它）；
/// 改了以后 4.9 秒，和不乱序时一样。真丢包 1% 时两种规则测出来差不多（见 docs/perf/write-read-report.md 第 11 节）。
fn time_threshold() -> Option<f32> {
    let t = std::env::var("RFS_QUIC_REORDER_T").ok().and_then(|v| v.trim().parse::<f32>().ok()).unwrap_or(1.5);
    Some(t.max(1.125))
}

/// 按包数判丢包的阈值：设得很大，等于只按时间判（见 [`time_threshold`]）。环境变量 `RFS_QUIC_REORDER` 可改，最小 3（QUIC 默认）。
fn packet_threshold() -> Option<u32> {
    let n = std::env::var("RFS_QUIC_REORDER").ok().and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(1000);
    Some(n.max(3))
}

/// 直连 QUIC 服务器端点。返回端点和服务器证书指纹（十六进制）。
pub fn quic_server(bind: SocketAddr, cert: Vec<u8>, key: Vec<u8>) -> Result<(quinn::Endpoint, String)> {
    let fp = rfs_proto::hex32(&cert_id(&cert));
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(Arc::new(AnyClientCert(provider)))
        .with_single_cert(
            vec![rustls::pki_types::CertificateDer::from(cert)],
            rustls::pki_types::PrivatePkcs8KeyDer::from(key).into(),
        )?;
    let quic = quinn::crypto::rustls::QuicServerConfig::try_from(tls)?;
    let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(quic));
    cfg.transport_config(Arc::new(quinn_transport()?));
    let ep = quinn::Endpoint::server(cfg, bind).with_context(|| format!("无法监听 UDP {bind}"))?;
    Ok((ep, fp))
}

/// 本地端校验服务器证书：必须和指纹一致（握手签名照常校验）。没给指纹时不校验身份（链路仍然加密）。
#[derive(Debug)]
struct PinVerify(Arc<rustls::crypto::CryptoProvider>, Option<[u8; 32]>);

impl rustls::client::danger::ServerCertVerifier for PinVerify {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if let Some(pin) = &self.1 {
            if &cert_id(end_entity.as_ref()) != pin {
                return Err(rustls::Error::General(
                    "服务器证书指纹与连接地址里的不一致（可能连到了别的机器，或有人在中途冒充服务器）".into(),
                ));
            }
        }
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// 直连 QUIC 客户端端点：出示自己的客户端证书（服务器靠它认出这台电脑），按指纹校验服务器。
pub fn quic_client(local: SocketAddr, pin: Option<[u8; 32]>, cert: Vec<u8>, key: Vec<u8>) -> Result<quinn::Endpoint> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinVerify(provider, pin)))
        .with_client_auth_cert(
            vec![rustls::pki_types::CertificateDer::from(cert)],
            rustls::pki_types::PrivatePkcs8KeyDer::from(key).into(),
        )?;
    let quic = quinn::crypto::rustls::QuicClientConfig::try_from(tls)?;
    let mut cfg = quinn::ClientConfig::new(Arc::new(quic));
    cfg.transport_config(Arc::new(quinn_transport()?));
    let mut ep = quinn::Endpoint::client(local)?;
    ep.set_default_client_config(cfg);
    Ok(ep)
}

pub async fn quic_connect(ep: &quinn::Endpoint, addr: SocketAddr) -> Result<Conn> {
    let c = ep.connect(addr, "rfs")?.await?;
    Ok(Conn::Quic(c))
}

// ------------------------------------------------------------------ 服务器监听

/// 服务器端的监听器：iroh 端点或直连 QUIC 端点。
#[derive(Clone, Debug)]
pub enum Listener {
    Quic(quinn::Endpoint),
    Iroh(iroh::Endpoint),
}

/// 一个还没完成握手的连接。
pub enum Pending {
    Quic(quinn::Incoming),
    Iroh(iroh::endpoint::Incoming),
}

impl Pending {
    pub async fn connect(self) -> Result<Conn> {
        match self {
            Pending::Quic(i) => Ok(Conn::Quic(i.await?)),
            Pending::Iroh(i) => Ok(Conn::Iroh(i.await.map_err(|e| anyhow!("{e}"))?)),
        }
    }

    /// 对方的网络地址（日志用）。
    pub fn remote(&self) -> String {
        match self {
            Pending::Quic(i) => i.remote_address().to_string(),
            Pending::Iroh(i) => format!("{:?}", i.remote_addr()),
        }
    }
}

impl Listener {
    pub async fn accept(&self) -> Option<Pending> {
        match self {
            Listener::Quic(e) => e.accept().await.map(Pending::Quic),
            Listener::Iroh(e) => e.accept().await.map(Pending::Iroh),
        }
    }

    pub async fn close(&self) {
        match self {
            Listener::Quic(e) => {
                e.close(0u32.into(), b"mounter exit");
                let _ = tokio::time::timeout(Duration::from_secs(2), e.wait_idle()).await;
            }
            Listener::Iroh(e) => {
                let _ = tokio::time::timeout(Duration::from_secs(3), e.close()).await;
            }
        }
    }
}

/// 等 iroh 端点连上中继、知道自己的地址（最多 `wait`）。返回 (中继地址, 直连地址)。
/// 等不到也没关系：码里少几个地址，iroh 仍会尝试其他办法；但最好先等它，生成的连接码更完整。
pub async fn iroh_self_addr(ep: &iroh::Endpoint, wait: Duration) -> (Option<String>, Vec<SocketAddr>) {
    let _ = tokio::time::timeout(wait, ep.online()).await;
    let a = ep.addr();
    let relay = a.relay_urls().next().map(|u| u.to_string());
    let mut ips: Vec<SocketAddr> = a.ip_addrs().copied().collect();
    if ips.is_empty() {
        ips = ep.bound_sockets();
    }
    (relay, ips)
}

/// 确认这是一个可以直接拨号的 IP 地址（拒绝 0.0.0.0 之类）。
pub fn usable_ip(a: &SocketAddr) -> bool {
    !a.ip().is_unspecified() && a.port() != 0
}

/// 给连接码挑地址：去掉无法拨号的、重复的，最多 8 个。
pub fn pick_addrs(v: impl IntoIterator<Item = SocketAddr>) -> Vec<SocketAddr> {
    let mut out: Vec<SocketAddr> = Vec::new();
    for a in v {
        if usable_ip(&a) && !out.contains(&a) {
            out.push(a);
        }
        if out.len() >= 8 {
            break;
        }
    }
    out
}

/// 简单的检查：iroh 公钥字节是否有效。
pub fn check_public_key(b: &[u8; 32]) -> Result<()> {
    iroh::PublicKey::from_bytes(b).map(|_| ()).map_err(|e| anyhow!("公钥无效：{e}"))
}


/// 本地端用来拨号的端点（iroh 或直连 QUIC）。同一个端点反复用于重连。
pub enum Dialer {
    Quic(quinn::Endpoint),
    Iroh(iroh::Endpoint),
}

impl Dialer {
    /// 主动离开时调用：等对端收到关闭消息（最多几秒）。
    pub async fn shutdown(&self) {
        match self {
            Dialer::Quic(e) => {
                let _ = tokio::time::timeout(Duration::from_secs(3), e.wait_idle()).await;
            }
            Dialer::Iroh(e) => {
                let _ = tokio::time::timeout(Duration::from_secs(3), e.close()).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_hosted_relay_listed_in_no_proxy_skips_the_proxy() {
        let r = |u: &str| RelayChoice::Custom(u.to_string());
        let np = Some("localhost,127.0.0.0/8,.corp.example,relay.lan,10.0.0.0/8");
        assert!(relay_bypasses_proxy(&r("http://127.0.0.1:3340"), np));
        assert!(relay_bypasses_proxy(&r("https://relay.corp.example/"), np));
        assert!(relay_bypasses_proxy(&r("https://RELAY.lan:443"), np));
        assert!(relay_bypasses_proxy(&r("https://10.2.3.4"), np));
        assert!(!relay_bypasses_proxy(&r("https://relay.example.com"), np));
        assert!(!relay_bypasses_proxy(&r("https://11.0.0.1"), np));
        assert!(relay_bypasses_proxy(&r("https://anything"), Some("*")));
        assert!(!relay_bypasses_proxy(&r("https://relay.example.com"), None));
        assert!(!relay_bypasses_proxy(&RelayChoice::Default, Some("*")));
    }
}
