//! rfs-mounter 的命令行解析，以及启动时打印给用户的“连接地址”横幅。
//! 这个文件不依赖任何平台特有的东西，所以三个平台共用，也能在任何系统上跑测试。

use anyhow::{anyhow, Result};
use rfs_proto::{format_rfs_url, DEFAULT_PORT};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

pub const USAGE: &str = concat!(
    "用法：\n",
    "  rfs-mounter [挂载根目录] [选项]\n",
    "\n",
    "什么都不给也行：监听 0.0.0.0:7000，挂载根目录用默认值（Linux/macOS 是 ~/rfs，Windows 是 R:）。\n",
    "启动后会打印一行 rfs://… 连接地址，把它粘贴给你电脑上的 rfs-provider 就能连上。\n",
    "\n",
    "选项：\n",
    "  --port N            监听端口（默认 7000，UDP）\n",
    "  --bind IP[:端口]    监听的地址（默认 0.0.0.0）\n",
    "  --public-host 主机  打印在连接地址里的服务器公网地址或域名（也可以用环境变量 RFS_PUBLIC_HOST）；\n",
    "                      不给就用检测到的本机地址，检测到的是内网地址时会提醒你换成公网地址\n",
    "\n",
    "旧写法仍然可用：rfs-mounter <监听地址:端口> <挂载根目录>\n",
    "每个本地端连上来后，会被挂载到 <挂载根目录>/<名字>\n",
    "环境变量：RFS_ALLOW=a,b 只允许这些名字；RFS_MAX_MOUNTS=16 名字数量上限；\n",
    "          RFS_CACHE_MB=256 每个名字的块缓存上限；RFS_IDENTITY_DIR 证书存放目录（默认 ~/.rfs-mounter）；\n",
    "          RFS_EXEC_SOCK / RFS_EXEC_SOCK_MODE 命令转发的本机 socket 路径和权限；\n",
    "          RFS_SERVER_ONLY=a,b 追加“只在服务器上运行”的命令"
);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MounterArgs {
    pub bind: SocketAddr,
    pub root: String,
    pub public_host: Option<String>,
}

/// 解析命令行。支持：
///   `rfs-mounter`                           默认监听地址和默认挂载根目录
///   `rfs-mounter <root>`                    只给挂载根目录
///   `rfs-mounter <addr:port>`               只给监听地址（旧写法省略了目录时）
///   `rfs-mounter <addr:port> <root>`        旧写法
///   `rfs-mounter [<root>] --port N --bind IP[:端口] --public-host 主机`
pub fn parse_args(args: Vec<String>, default_root: &str) -> Result<MounterArgs> {
    let mut port: Option<u16> = None;
    let mut bind_opt: Option<String> = None;
    let mut public_host: Option<String> = None;
    let mut pos: Vec<String> = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let value = |long: &str, a: &str, it: &mut std::vec::IntoIter<String>| -> Result<Option<String>> {
            if a == long {
                return it.next().map(Some).ok_or_else(|| anyhow!("{long} 后面需要一个值\n{USAGE}"));
            }
            Ok(a.strip_prefix(format!("{long}=").as_str()).map(String::from))
        };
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
        } else if a == "-h" || a == "--help" {
            return Err(anyhow!(USAGE));
        } else if a.starts_with("--") {
            return Err(anyhow!("不认识的选项 {a}\n{USAGE}"));
        } else {
            pos.push(a);
        }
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
    Ok(MounterArgs { bind, root: root.unwrap_or_else(|| default_root.to_string()), public_host })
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
fn guess_local_ip() -> Option<IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("8.8.8.8:80").ok()?;
    s.local_addr().ok().map(|a| a.ip())
}

/// 连接地址里该写什么主机：返回 (主机, 提醒)。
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
                 从别处连接请把它换成这台服务器的公网 IP 或域名，下次可以用 --public-host 或环境变量 RFS_PUBLIC_HOST 直接写进去。"
            )),
        ),
        None => (
            "<服务器地址>".to_string(),
            Some("没能检测到本机地址，请把 <服务器地址> 换成这台服务器的 IP 或域名。".to_string()),
        ),
    }
}

/// 启动成功后打印的横幅：一行可以直接粘贴的连接地址 + 最常见的连不上的原因。
pub fn banner(args: &MounterArgs, fingerprint_hex: &str, env_host: Option<&str>) -> String {
    let (host, warn) = host_for_url(args, env_host, guess_local_ip());
    let url = format_rfs_url(None, &host, args.bind.port(), fingerprint_hex);
    let line = "─".repeat(66);
    let mut s = String::new();
    s.push_str(&format!("{line}\n"));
    s.push_str("rfs-mounter 已启动。在【你的电脑】上，进入要共享的项目目录，运行：\n\n");
    s.push_str(&format!("    rfs-provider {url}\n\n"));
    s.push_str("想让服务器上的命令也在你的电脑上执行，再加一个  --exec  ：服务器这边会在它连上时自动设置好（见 README）。\n");
    if let Some(w) = warn {
        s.push_str(&format!("注意：{w}\n"));
    }
    s.push_str(&format!(
        "连不上时先检查：服务器的防火墙 / 云服务商的安全组有没有放行 UDP {}（不是 TCP）。\n",
        args.bind.port()
    ));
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
        // 只给目录
        let a = parse_args(v(&["/srv/rfs"]), "/d").unwrap();
        assert_eq!((a.bind.port(), a.root.as_str()), (7000, "/srv/rfs"));
        // Windows 盘符
        assert_eq!(parse_args(v(&["X:"]), "R:").unwrap().root, "X:");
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
        ] {
            assert!(parse_args(v(bad), "/d").is_err(), "{bad:?}");
        }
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
    fn banner_contains_a_pasteable_url() {
        let mut a = parse_args(v(&["--port", "7100"]), "/d").unwrap();
        a.public_host = Some("203.0.113.5".into());
        let fp = "ab".repeat(32);
        let b = banner(&a, &fp, None);
        assert!(b.contains(&format!("rfs-provider rfs://203.0.113.5:7100#{fp}")), "{b}");
        assert!(b.contains("UDP 7100"));
        // 横幅里的地址能被协议层原样解析回来
        let line = b.lines().find(|l| l.contains("rfs://")).unwrap();
        let url = line.split_whitespace().last().unwrap();
        let u = rfs_proto::parse_rfs_url(url).unwrap();
        assert_eq!((u.host.as_str(), u.port, u.pin.as_deref()), ("203.0.113.5", 7100, Some(fp.as_str())));
    }
}
