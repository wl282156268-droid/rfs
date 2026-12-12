//! 测试用的 UDP 延迟代理（只用标准库）：本机没有 tc netem 时，用它模拟网络往返延迟和丢包。
//! 用法：rustc -O scripts/udp-delay.rs -o /tmp/udp-delay
//!       /tmp/udp-delay <监听端口> <目标 主机:端口> <单向延迟毫秒> [丢包百分比] [抖动毫秒]
//! 每个方向的每个包都延迟同样的时间（往返增加 2×延迟），顺序不变。只服务一个客户端（最近发包的那个地址）。
//! 给了抖动时，每个包的延迟在 延迟±抖动 之间随机，包和包之间会乱序——和 `tc netem delay 50ms 10ms` 一样
//! （netem 的抖动也会让包乱序，QUIC 会把乱序当成丢包，见 docs/perf/write-read-report.md 第 11 节）。
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::net::{SocketAddr, UdpSocket};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

fn pump(rx: mpsc::Receiver<(Instant, Vec<u8>)>, out: Arc<UdpSocket>, to: Arc<Mutex<Option<SocketAddr>>>) {
    // 按到期时间发出；到期时间相同的按收到的顺序（没有抖动时顺序不变）
    let mut heap: BinaryHeap<Reverse<(Instant, u64, Vec<u8>)>> = BinaryHeap::new();
    let mut n = 0u64;
    loop {
        let wait = heap.peek().map(|Reverse((due, _, _))| due.saturating_duration_since(Instant::now()));
        let got = match wait {
            Some(w) if w.is_zero() => Err(mpsc::RecvTimeoutError::Timeout),
            Some(w) => rx.recv_timeout(w),
            None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        match got {
            Ok((due, buf)) => {
                n += 1;
                heap.push(Reverse((due, n, buf)));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        let now = Instant::now();
        while heap.peek().is_some_and(|Reverse((due, _, _))| *due <= now) {
            let Reverse((_, _, buf)) = heap.pop().unwrap();
            let dst = *to.lock().unwrap();
            if let Some(d) = dst {
                let _ = out.send_to(&buf, d);
            }
        }
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 4 {
        eprintln!("用法：udp-delay <监听端口> <目标 主机:端口> <单向延迟毫秒> [丢包百分比] [抖动毫秒]");
        std::process::exit(2);
    }
    let port: u16 = a[1].parse().unwrap();
    let target: SocketAddr = a[2].parse().unwrap();
    let delay = Duration::from_millis(a[3].parse().unwrap());
    let loss: f64 = a.get(4).map(|s| s.parse().unwrap()).unwrap_or(0.0) / 100.0;
    let jitter_ms: u64 = a.get(5).map(|s| s.parse().unwrap()).unwrap_or(0);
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
    // 每个包的延迟：delay ± jitter（均匀分布）
    let mut jseed: u64 = 0x2545f4914f6cdd1d;
    let mut lag = move || {
        if jitter_ms == 0 {
            return delay;
        }
        jseed ^= jseed << 13;
        jseed ^= jseed >> 7;
        jseed ^= jseed << 17;
        let span = 2 * jitter_ms * 1000 + 1;
        let us = delay.as_micros() as u64 + (jseed % span) - jitter_ms * 1000;
        Duration::from_micros(us)
    };
    let mut lag2 = lag.clone();
    {
        let back = back.clone();
        thread::spawn(move || {
            let mut buf = vec![0u8; 65536];
            while let Ok((n, _)) = back.recv_from(&mut buf) {
                if !drop2() {
                    let _ = tx_down.send((Instant::now() + lag2(), buf[..n].to_vec()));
                }
            }
        });
    }
    let mut buf = vec![0u8; 65536];
    while let Ok((n, from)) = front.recv_from(&mut buf) {
        *client.lock().unwrap() = Some(from);
        if !drop_it() {
            let _ = tx_up.send((Instant::now() + lag(), buf[..n].to_vec()));
        }
    }
}
