//! 测试用的 UDP 延迟代理（只用标准库）：本机没有 tc netem 时，用它模拟网络往返延迟和丢包。
//! 用法：rustc -O scripts/udp-delay.rs -o /tmp/udp-delay
//!       /tmp/udp-delay <监听端口> <目标 主机:端口> <单向延迟毫秒> [丢包百分比]
//! 每个方向的每个包都延迟同样的时间（往返增加 2×延迟），顺序不变。只服务一个客户端（最近发包的那个地址）。
use std::net::{SocketAddr, UdpSocket};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

fn pump(rx: mpsc::Receiver<(Instant, Vec<u8>)>, out: Arc<UdpSocket>, to: Arc<Mutex<Option<SocketAddr>>>) {
    for (due, buf) in rx {
        let now = Instant::now();
        if due > now {
            thread::sleep(due - now);
        }
        let dst = *to.lock().unwrap();
        if let Some(d) = dst {
            let _ = out.send_to(&buf, d);
        }
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 4 {
        eprintln!("用法：udp-delay <监听端口> <目标 主机:端口> <单向延迟毫秒> [丢包百分比]");
        std::process::exit(2);
    }
    let port: u16 = a[1].parse().unwrap();
    let target: SocketAddr = a[2].parse().unwrap();
    let delay = Duration::from_millis(a[3].parse().unwrap());
    let loss: f64 = a.get(4).map(|s| s.parse().unwrap()).unwrap_or(0.0) / 100.0;
    let front = Arc::new(UdpSocket::bind(("0.0.0.0", port)).unwrap());
    let back = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let client: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
    let server = Arc::new(Mutex::new(Some(target)));
    let (tx_up, rx_up) = mpsc::channel();
    let (tx_down, rx_down) = mpsc::channel();
    {
        let (b, s) = (back.clone(), server.clone());
        thread::spawn(move || pump(rx_up, b, s));
        let (f, c) = (front.clone(), client.clone());
        thread::spawn(move || pump(rx_down, f, c));
    }
    let mut seed: u64 = 0x9e3779b97f4a7c15;
    let mut drop_it = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        loss > 0.0 && (seed % 1_000_000) as f64 / 1_000_000.0 < loss
    };
    let mut drop2 = drop_it.clone();
    {
        let back = back.clone();
        thread::spawn(move || {
            let mut buf = vec![0u8; 65536];
            while let Ok((n, _)) = back.recv_from(&mut buf) {
                if !drop2() {
                    let _ = tx_down.send((Instant::now() + delay, buf[..n].to_vec()));
                }
            }
        });
    }
    let mut buf = vec![0u8; 65536];
    while let Ok((n, from)) = front.recv_from(&mut buf) {
        *client.lock().unwrap() = Some(from);
        if !drop_it() {
            let _ = tx_up.send((Instant::now() + delay, buf[..n].to_vec()));
        }
    }
}
