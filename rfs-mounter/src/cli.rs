//! rfs-mounter 的命令行解析，以及启动时打印给用户的“怎么连上来”横幅。
//! 这个文件不依赖任何平台特有的东西，所以三个平台共用，也能在任何系统上跑测试。

use anyhow::{anyhow, Result};
use rfs_proto::{encode_code, format_rfs_url, ConnectCode, RelayChoice, DEFAULT_PORT, TOKEN_LEN};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

pub const USAGE: &str = concat!(
    "用法：\n",
    "  rfs-mounter [挂载根目录] [选项]       启动服务器，打印连接码\n",
    "  rfs-mounter pair [--name 名字] [--owner 用户] [--ttl 分钟]\n",
    "                                        再配对一台电脑：打印一个新的连接码（服务器要在运行）\n",
    "  rfs-mounter unpair <名字>             取消用过这个名字的电脑的配对（它之后连不上来）\n",
    "  rfs-mounter paired                    列出配对过的电脑\n",
    "  rfs-mounter run <参数>                命令代理（就是 rfs-run）：setup、doctor、history、again、-- <命令> …\n",
    "                                        rfs-mounter run --help 看详细用法\n",
    "\n",
    "什么都不给也行：用 iroh 连接（两端都不需要公网 IP，能打洞就直连，打不通走中继），\n",
    "挂载根目录用默认值（Linux/macOS 是 ~/rfs，Windows 是 R:）。启动后打印一行 rfs-provider rfs1… 命令，\n",
    "在你电脑上的项目目录里运行它就行。连接码 10 分钟内有效、只能配对一台电脑；配对过的电脑以后不用再配。\n",
    "\n",
    "选项：\n",
    "  -q, --quic          用原来的直连方式（QUIC + rfs://…#指纹 连接地址）。服务器需要本地电脑能直接访问的\n",
    "                      UDP 端口（公网 IP、端口映射或同一内网）\n",
    "  --relay 中继        iroh 用哪个中继：default（默认，n0 的公共中继）、none（不用中继，只能直连）、\n",
    "                      或自建 iroh-relay 的地址，如 https://relay.example.com\n",
    "  --owner 用户        挂载点归谁（服务器上的用户名或 uid；Windows 是账号名、DOMAIN\\账号 或 SID）：只有这个用户（和 root / 管理员）能访问。\n",
    "                      默认：以 root 运行时是挂载根目录的主人，否则是运行 rfs-mounter 的用户\n",
    "  --port N            UDP 端口（默认 7000）\n",
    "  --bind IP[:端口]    监听的地址（默认 0.0.0.0）\n",
    "  --mount-at 位置     每个名字挂在哪里：auto（默认）= 和本地电脑上的路径相同（如 /Users/coffee/proj），做不到\n",
    "                      （本地是 Windows、路径已被占用、建不了目录……）就退回 <挂载根目录>/<名字>，原因写进日志；\n",
    "                      same = 只用相同路径，做不到就拒绝连接；name = 总是 <挂载根目录>/<名字>（以前的做法）。\n",
    "                      本地端也有 --mount-at：任一端是 name 就用 name，否则任一端是 same 就用 same\n",
    "  --public-host 主机  服务器的公网地址或域名（也可以用环境变量 RFS_PUBLIC_HOST）：直连方式写进连接地址；\n",
    "                      iroh 方式作为额外的直连地址写进连接码\n",
    "\n",
    "服务器上只需要 rfs-mounter 这一个程序：以 rfs-run 的名字调用它（setup 会把它以这个名字放进 PATH），\n",
    "或者以 cargo、npm 这些命令的名字调用（setup 建的符号链接），它就是命令代理。改名时请保留 rfs-mounter 开头。\n",
    "旧写法仍然可用：rfs-mounter <监听地址:端口> <挂载根目录>\n",
    "每个本地端连上来后，默认挂载到和它本地目录相同的路径，做不到时挂载到 <挂载根目录>/<名字>\n",
    "同路径的限制：新建目录只能在名字主人自己的目录里，或在 /Users、/home 下（RFS_SAME_PATH_ROOTS=/a:/b 可改；\n",
    "          Linux 上第一次建 /Users 需要 root，否则请管理员执行一次 sudo mkdir -p /Users/名字 && sudo chown 名字 /Users/名字）；\n",
    "          已存在的路径必须是空目录；以 . 开头的目录、和别的挂载点重叠的路径都不用同路径。Windows 服务器暂不支持同路径\n",
    "环境变量：RFS_ALLOW=a,b 只允许这些名字；RFS_MAX_MOUNTS=16 名字数量上限；\n",
    "          RFS_CACHE_MB=256 每个名字的块缓存上限；RFS_IDENTITY_DIR 身份和配对记录目录（默认 ~/.rfs-mounter）；\n",
    "          RFS_OWNER 同 --owner；RFS_EXEC_SOCK / RFS_EXEC_SOCK_MODE 命令转发的本机 socket 路径和权限；\n",
    "          RFS_SERVER_ONLY=a,b 追加“只在服务器上运行”的命令"
);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MounterArgs {
    pub bind: SocketAddr,
    pub root: String,
    pub public_host: Option<String>,
    /// 用原来的直连 QUIC 方式（`-q` / `--quic`），而不是 iroh。
    pub quic: bool,
    pub relay: RelayChoice,
    pub owner: Option<String>,
    /// 挂载位置（`--mount-at`，也可以用环境变量 RFS_MOUNT_AT）：默认 auto = 和本地同路径，做不到就退回 `<挂载根目录>/<名字>`。
    pub mount_at: rfs_proto::MountAt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairArgs {
    pub name: Option<String>,
    pub owner: Option<String>,
    pub ttl_min: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    Serve(MounterArgs),
    Pair(PairArgs),
    Unpair(String),
    Paired,
}

/// 默认的配对口令有效期（分钟）。
pub const DEFAULT_TTL_MIN: u64 = 10;

fn value(long: &str, a: &str, it: &mut std::vec::IntoIter<String>) -> Result<Option<String>> {
    if a == long {
        return it.next().map(Some).ok_or_else(|| anyhow!("{long} 后面需要一个值\n{USAGE}"));
    }
    Ok(a.strip_prefix(format!("{long}=").as_str()).map(String::from))
}

/// `--relay` 的值。
pub fn parse_relay(s: &str) -> Result<RelayChoice> {
    let t = s.trim();
    match t.to_ascii_lowercase().as_str() {
        "default" | "n0" => Ok(RelayChoice::Default),
        "none" | "off" | "disabled" => Ok(RelayChoice::Disabled),
        _ if t.starts_with("https://") || t.starts_with("http://") => {
            if t.len() > 256 || t.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return Err(anyhow!("--relay 地址不合法"));
            }
            Ok(RelayChoice::Custom(t.to_string()))
        }
        _ => Err(anyhow!("--relay 只能是 default、none 或 http(s):// 开头的中继地址")),
    }
}

/// 解析命令行（第一个参数是子命令时按子命令解析）。
pub fn parse_cmd(args: Vec<String>, default_root: &str) -> Result<Cmd> {
    match args.first().map(String::as_str) {
        Some("pair") => parse_pair(args[1..].to_vec()).map(Cmd::Pair),
        Some("unpair") => match &args[1..] {
            [n] if !n.starts_with('-') => Ok(Cmd::Unpair(n.clone())),
            _ => Err(anyhow!("用法：rfs-mounter unpair <名字>")),
        },
        Some("paired") if args.len() == 1 => Ok(Cmd::Paired),
        _ => parse_args(args, default_root).map(Cmd::Serve),
    }
}

pub fn parse_pair(args: Vec<String>) -> Result<PairArgs> {
    let mut p = PairArgs { name: None, owner: None, ttl_min: DEFAULT_TTL_MIN };
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        if let Some(v) = value("--name", &a, &mut it)? {
            rfs_proto::check_mount_name(&v).map_err(|e| anyhow!("--name {v:?} 不合法：{e}"))?;
            p.name = Some(v);
        } else if let Some(v) = value("--owner", &a, &mut it)? {
            p.owner = Some(v);
        } else if let Some(v) = value("--ttl", &a, &mut it)? {
            p.ttl_min = v
                .trim()
                .parse::<u64>()
                .ok()
                .filter(|m| (1..=7 * 24 * 60).contains(m))
                .ok_or_else(|| anyhow!("--ttl 是分钟数，1 到 10080"))?;
        } else {
            return Err(anyhow!("不认识的参数 {a}\n{USAGE}"));
        }
    }
    Ok(p)
}

/// 解析启动服务器的命令行。支持：
///   `rfs-mounter`                           默认监听地址和默认挂载根目录
///   `rfs-mounter <root>`                    只给挂载根目录
///   `rfs-mounter <addr:port>`               只给监听地址（旧写法省略了目录时）
///   `rfs-mounter <addr:port> <root>`        旧写法
///   `rfs-mounter [<root>] -q --port N --bind IP[:端口] --public-host 主机 --relay R --owner U`
pub fn parse_args(args: Vec<String>, default_root: &str) -> Result<MounterArgs> {
    let mut port: Option<u16> = None;
    let mut bind_opt: Option<String> = None;
    let mut public_host: Option<String> = None;
    let mut quic = false;
    let mut relay: Option<RelayChoice> = None;
    let mut owner: Option<String> = None;
    let mut mount_at: Option<String> = None;
    let mut pos: Vec<String> = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        if let Some(v) = value("--port", &a, &mut it)? {
            port = Some(
                v.trim()
                    .parse::<u16>()
                    .ok()
                    .filter(|p| *p != 0)
                    .ok_or_else(|| anyhow!("--port 必须是 1–65535 的数字"))?,
            );
        } else if let Some(v) = value("--bind", &a, &mut it)? {
            bind_opt = Some(v);
        } else if let Some(v) = value("--public-host", &a, &mut it)? {
            public_host = Some(v);
        } else if let Some(v) = value("--relay", &a, &mut it)? {
            relay = Some(parse_relay(&v)?);
        } else if let Some(v) = value("--owner", &a, &mut it)? {
            owner = Some(v);
        } else if let Some(v) = value("--mount-at", &a, &mut it)? {
            mount_at = Some(v);
        } else if a == "-q" || a == "--quic" {
            quic = true;
        } else if a == "-h" || a == "--help" {
            return Err(anyhow!(USAGE));
        } else if a.starts_with('-') && a.len() > 1 {
            return Err(anyhow!("不认识的选项 {a}\n{USAGE}"));
        } else {
            pos.push(a);
        }
    }
    if quic && relay.is_some() {
        return Err(anyhow!("--relay 只用于 iroh 连接，和 -q/--quic 不能一起用"));
    }

    let mut bind: Option<SocketAddr> = None;
    let mut root: Option<String> = None;
    match pos.len() {
        0 => {}
        1 => match pos[0].parse::<SocketAddr>() {
            Ok(b) => bind = Some(b), // 旧写法，只给了监听地址
            Err(_) => root = Some(pos[0].clone()),
        },
        2 => {
            bind = Some(
                pos[0]
                    .parse::<SocketAddr>()
                    .map_err(|_| anyhow!("{:?} 不是 地址:端口（旧写法是 rfs-mounter <地址:端口> <挂载根目录>）\n{USAGE}", pos[0]))?,
            );
            root = Some(pos[1].clone());
        }
        _ => return Err(anyhow!(USAGE)),
    }

    // --bind 可以是 IP 也可以是 IP:端口；--port 覆盖端口
    let mut bind = match (bind, bind_opt) {
        (Some(_), Some(_)) => return Err(anyhow!("监听地址给了两次（位置参数和 --bind）\n{USAGE}")),
        (Some(b), None) => b,
        (None, Some(s)) => match s.parse::<SocketAddr>() {
            Ok(b) => b,
            Err(_) => SocketAddr::new(
                s.parse::<IpAddr>().map_err(|_| anyhow!("--bind {s:?} 不是 IP 或 IP:端口"))?,
                DEFAULT_PORT,
            ),
        },
        (None, None) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), DEFAULT_PORT),
    };
    if let Some(p) = port {
        bind.set_port(p);
    }
    let mount_at = match mount_at.or_else(|| std::env::var("RFS_MOUNT_AT").ok().filter(|v| !v.trim().is_empty())) {
        None => rfs_proto::MountAt::Auto,
        Some(v) => rfs_proto::MountAt::parse(&v).map_err(|e| anyhow!("--mount-at：{e}"))?,
    };
    Ok(MounterArgs {
        mount_at,
        bind,
        root: root.unwrap_or_else(|| default_root.to_string()),
        public_host,
        quic,
        relay: relay.unwrap_or(RelayChoice::Default),
        owner,
    })
}

fn is_private(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            v.is_loopback()
                || v.is_private()
                || v.is_link_local()
                || (o[0] == 100 && (64..=127).contains(&o[1])) // 运营商级 NAT
        }
        IpAddr::V6(v) => {
            let s = v.segments();
            v.is_loopback() || (s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfe80
        }
    }
}

/// 猜一个本机地址：本机对外的那块网卡的 IP（不会真的发出任何数据包）。
pub fn guess_local_ip() -> Option<IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("8.8.8.8:80").ok()?;
    s.local_addr().ok().map(|a| a.ip())
}

/// 直连地址里该写什么主机：返回 (主机, 提醒)。
/// 优先级：`--public-host` / `RFS_PUBLIC_HOST` > 监听地址（如果不是 0.0.0.0）> 检测到的本机公网地址；
/// 检测到的是内网地址时照用（同一内网、Tailscale 里能直接连），并提醒从外网连接要换地址；什么都检测不到时写成占位符。
pub fn host_for_url(args: &MounterArgs, env_host: Option<&str>, guessed: Option<IpAddr>) -> (String, Option<String>) {
    if let Some(h) = args.public_host.as_deref().or(env_host).map(str::trim).filter(|h| !h.is_empty()) {
        return (h.to_string(), None);
    }
    if !args.bind.ip().is_unspecified() {
        return (args.bind.ip().to_string(), None);
    }
    match guessed {
        Some(ip) if !is_private(&ip) => (ip.to_string(), None),
        Some(ip) => (
            ip.to_string(),
            Some(format!(
                "上面的 {ip} 是内网地址：只有同一内网（或 Tailscale 等虚拟网）里的电脑能直接用它连上来；\
                 从别处连接请把它换成这台服务器的公网 IP 或域名，下次可以用 --public-host 或环境变量 RFS_PUBLIC_HOST 直接写进去。\
                 没有公网 IP 的话，去掉 -q 改用 iroh 连接（默认），不需要公网 IP。"
            )),
        ),
        None => (
            "<服务器地址>".to_string(),
            Some("没能检测到本机地址，请把 <服务器地址> 换成这台服务器的 IP 或域名。".to_string()),
        ),
    }
}

/// 把口令和名字填进“连接方式”模板（服务器运行时保存在身份目录的 endpoint.addr 里）：
/// iroh 下模板是不带口令的连接码，直连下是不带口令的 rfs:// 地址。
pub fn fill_template(template: &str, token: &[u8; TOKEN_LEN], name: Option<&str>) -> Result<String> {
    let t = template.trim();
    if t.get(..6).map(|p| p.eq_ignore_ascii_case("rfs://")).unwrap_or(false) {
        let u = rfs_proto::parse_rfs_url(t).map_err(|e| anyhow!("endpoint.addr 内容不对：{e}"))?;
        let pin = u.pin.ok_or_else(|| anyhow!("endpoint.addr 里没有证书指纹"))?;
        Ok(format_rfs_url(name, &u.host, u.port, &pin, Some(token)))
    } else {
        let mut c = rfs_proto::decode_code(t).map_err(|e| anyhow!("endpoint.addr 内容不对：{e}"))?;
        c.token = Some(*token);
        c.name = name.map(String::from);
        Ok(encode_code(&c))
    }
}

/// iroh 方式的连接码模板（不带口令）。
pub fn iroh_template(server: [u8; 32], relay: &RelayChoice, addrs: Vec<SocketAddr>) -> String {
    encode_code(&ConnectCode { server, relay: relay.clone(), addrs, token: None, name: None })
}

/// 启动成功后打印的横幅：一行可以直接粘贴的命令 + 有效期 + 常见问题。
/// `connect`：已经带好口令的连接码（iroh）或连接地址（直连）；`warn`：要提醒用户的话。
pub fn banner(args: &MounterArgs, connect: &str, warn: Option<&str>, ttl_min: u64) -> String {
    let line = "─".repeat(66);
    let mut s = String::new();
    s.push_str(&format!("{line}\n"));
    if args.quic {
        s.push_str("rfs-mounter 已启动（直连方式）。在【你的电脑】上，进入要共享的项目目录，运行：\n\n");
    } else {
        s.push_str("rfs-mounter 已启动。在【你的电脑】上，进入要共享的项目目录，运行：\n\n");
    }
    s.push_str(&format!("    rfs-provider {connect}\n\n"));
    s.push_str(&format!(
        "这一行 {ttl_min} 分钟内有效，只能配对一台电脑；配对过的电脑以后在项目目录里直接运行 rfs-provider 就行。\n"
    ));
    s.push_str("要再配对一台电脑：rfs-mounter pair    想让服务器上的命令在你的电脑上执行：再加 --exec（见 README）。\n");
    if let Some(w) = warn {
        s.push_str(&format!("注意：{w}\n"));
    }
    if args.quic {
        s.push_str(&format!(
            "连不上时先检查：服务器的防火墙 / 云服务商的安全组有没有放行 UDP {}（不是 TCP）。\n",
            args.bind.port()
        ));
    } else {
        match &args.relay {
            RelayChoice::Disabled => s.push_str(&format!(
                "没有用中继（--relay none）：你的电脑要能直接访问这台服务器的 UDP {}。\n",
                args.bind.port()
            )),
            RelayChoice::Custom(u) => s.push_str(&format!("中继：{u}\n")),
            RelayChoice::Default => {}
        }
    }
    s.push_str(&format!("{line}\n"));
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn defaults_and_old_forms() {
        let a = parse_args(v(&[]), "/home/x/rfs").unwrap();
        assert_eq!((a.bind, a.root.as_str(), a.public_host), ("0.0.0.0:7000".parse().unwrap(), "/home/x/rfs", None));
        assert!(!a.quic);
        assert_eq!(a.relay, RelayChoice::Default);
        // 只给目录
        let a = parse_args(v(&["/srv/rfs"]), "/d").unwrap();
        assert_eq!((a.bind.port(), a.root.as_str()), (7000, "/srv/rfs"));
        // Windows 盘符
        assert_eq!(parse_args(v(&["X:"]), "R:").unwrap().root, "X:");
        assert_eq!(parse_args(v(&[]), "/d").unwrap().mount_at, rfs_proto::MountAt::Auto);
        assert_eq!(parse_args(v(&["--mount-at", "same"]), "/d").unwrap().mount_at, rfs_proto::MountAt::Same);
        assert_eq!(parse_args(v(&["--mount-at=name", "/srv/rfs"]), "/d").unwrap().mount_at, rfs_proto::MountAt::Name);
        assert!(parse_args(v(&["--mount-at", "elsewhere"]), "/d").is_err());
        // 旧写法：地址:端口 目录
        let a = parse_args(v(&["0.0.0.0:7001", "/srv/rfs"]), "/d").unwrap();
        assert_eq!((a.bind, a.root.as_str()), ("0.0.0.0:7001".parse().unwrap(), "/srv/rfs"));
        // 旧写法只给了地址：目录用默认值
        let a = parse_args(v(&["127.0.0.1:9000"]), "/d").unwrap();
        assert_eq!((a.bind, a.root.as_str()), ("127.0.0.1:9000".parse().unwrap(), "/d"));
        // 选项
        let a = parse_args(v(&["--port", "7100", "/r", "--public-host=ex.com"]), "/d").unwrap();
        assert_eq!((a.bind.port(), a.root.as_str(), a.public_host.as_deref()), (7100, "/r", Some("ex.com")));
        let a = parse_args(v(&["--bind", "10.0.0.5"]), "/d").unwrap();
        assert_eq!(a.bind, "10.0.0.5:7000".parse().unwrap());
        let a = parse_args(v(&["--bind=10.0.0.5:9", "--port=10"]), "/d").unwrap();
        assert_eq!(a.bind, "10.0.0.5:10".parse().unwrap());
        // 不合法
        for bad in [
            &["--port", "0"][..], &["--port", "x"], &["--port"], &["--bind", "nothost"], &["--wat"],
            &["a", "b", "c"], &["notaddr", "/r"], &["0.0.0.0:7000", "/r", "--bind", "1.2.3.4"], &["-h"],
            &["-x"], &["--relay", "ftp://x"], &["-q", "--relay", "none"],
        ] {
            assert!(parse_args(v(bad), "/d").is_err(), "{bad:?}");
        }
    }

    #[test]
    fn quic_flag_relay_owner() {
        // 直连方式：短参数和长参数一样
        for f in ["-q", "--quic"] {
            let a = parse_args(v(&[f, "/r"]), "/d").unwrap();
            assert!(a.quic, "{f}");
            assert_eq!(a.root, "/r");
        }
        let a = parse_args(v(&["--relay", "none"]), "/d").unwrap();
        assert_eq!(a.relay, RelayChoice::Disabled);
        let a = parse_args(v(&["--relay=https://relay.example.com", "--owner", "alice"]), "/d").unwrap();
        assert_eq!(a.relay, RelayChoice::Custom("https://relay.example.com".into()));
        assert_eq!(a.owner.as_deref(), Some("alice"));
    }

    #[test]
    fn subcommands() {
        assert_eq!(parse_cmd(v(&["paired"]), "/d").unwrap(), Cmd::Paired);
        assert_eq!(parse_cmd(v(&["unpair", "bob"]), "/d").unwrap(), Cmd::Unpair("bob".into()));
        assert!(parse_cmd(v(&["unpair"]), "/d").is_err());
        let p = parse_cmd(v(&["pair", "--name", "alice", "--ttl", "30", "--owner=alice"]), "/d").unwrap();
        assert_eq!(p, Cmd::Pair(PairArgs { name: Some("alice".into()), owner: Some("alice".into()), ttl_min: 30 }));
        assert_eq!(parse_cmd(v(&["pair"]), "/d").unwrap(), Cmd::Pair(PairArgs { name: None, owner: None, ttl_min: 10 }));
        for bad in [&["pair", "--ttl", "0"][..], &["pair", "--name", "a b"], &["pair", "x"]] {
            assert!(parse_cmd(v(bad), "/d").is_err(), "{bad:?}");
        }
        // 目录叫 pair 的话要写成 ./pair
        assert!(matches!(parse_cmd(v(&["./pair"]), "/d").unwrap(), Cmd::Serve(_)));
    }

    #[test]
    fn private_addresses() {
        for ip in ["10.1.2.3", "172.16.0.9", "172.31.255.1", "192.168.1.5", "127.0.0.1", "169.254.1.1", "100.64.0.1", "100.127.1.1", "::1", "fd00::1", "fe80::1"] {
            assert!(is_private(&ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "203.0.113.5", "172.32.0.1", "100.128.0.1", "2001:db8::1"] {
            assert!(!is_private(&ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn url_host_selection() {
        let base = parse_args(v(&[]), "/d").unwrap();
        // 明确指定的优先；命令行优先于环境变量
        let mut a = base.clone();
        a.public_host = Some("srv.example.com".into());
        assert_eq!(host_for_url(&a, Some("env.example.com"), None), ("srv.example.com".to_string(), None));
        assert_eq!(host_for_url(&base, Some("env.example.com"), None).0, "env.example.com");
        // 监听在具体地址上就用它
        let b = parse_args(v(&["--bind", "203.0.113.9"]), "/d").unwrap();
        assert_eq!(host_for_url(&b, None, None).0, "203.0.113.9");
        // 检测到公网地址：直接用
        assert_eq!(host_for_url(&base, None, Some("203.0.113.5".parse().unwrap())), ("203.0.113.5".to_string(), None));
        // 检测到内网地址：照用，但提醒；什么都检测不到：占位符 + 提醒
        let (h, w) = host_for_url(&base, None, Some("172.16.3.4".parse().unwrap()));
        assert_eq!(h, "172.16.3.4");
        assert!(w.unwrap().contains("172.16.3.4"));
        let (h, w) = host_for_url(&base, None, None);
        assert!(h.starts_with('<') && w.is_some());
    }

    #[test]
    fn templates_get_token_and_name() {
        let tok = [0x11u8; TOKEN_LEN];
        // 直连
        let fp = "ab".repeat(32);
        let t = format_rfs_url(None, "203.0.113.5", 7100, &fp, None);
        let s = fill_template(&t, &tok, Some("alice")).unwrap();
        let u = rfs_proto::parse_rfs_url(&s).unwrap();
        assert_eq!((u.name.as_deref(), u.host.as_str(), u.port), (Some("alice"), "203.0.113.5", 7100));
        assert_eq!((u.pin.as_deref(), u.token), (Some(fp.as_str()), Some(tok)));
        // iroh
        let t = iroh_template([9u8; 32], &RelayChoice::Disabled, vec!["10.0.0.2:7000".parse().unwrap()]);
        let s = fill_template(&t, &tok, None).unwrap();
        let c = rfs_proto::decode_code(&s).unwrap();
        assert_eq!((c.server, c.token, c.name), ([9u8; 32], Some(tok), None));
        assert_eq!(c.addrs.len(), 1);
    }

    #[test]
    fn banner_contains_a_pasteable_command() {
        let a = parse_args(v(&["-q", "--port", "7100"]), "/d").unwrap();
        let fp = "ab".repeat(32);
        let url = format_rfs_url(None, "203.0.113.5", 7100, &fp, Some(&[1u8; TOKEN_LEN]));
        let b = banner(&a, &url, None, 10);
        assert!(b.contains(&format!("rfs-provider {url}")), "{b}");
        assert!(b.contains("UDP 7100") && b.contains("直连"));
        // 横幅里的地址能被协议层原样解析回来
        let line = b.lines().find(|l| l.contains("rfs://")).unwrap();
        let u = rfs_proto::parse_rfs_url(line.split_whitespace().last().unwrap()).unwrap();
        assert_eq!((u.host.as_str(), u.port, u.pin.as_deref()), ("203.0.113.5", 7100, Some(fp.as_str())));
        // iroh
        let a = parse_args(v(&[]), "/d").unwrap();
        let code = fill_template(&iroh_template([2u8; 32], &RelayChoice::Default, vec![]), &[3u8; TOKEN_LEN], None).unwrap();
        let b = banner(&a, &code, None, 10);
        let line = b.lines().find(|l| l.contains("rfs1")).unwrap();
        assert!(rfs_proto::decode_code(line.split_whitespace().last().unwrap()).is_ok());
    }
}
