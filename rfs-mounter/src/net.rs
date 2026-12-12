//! 与本地端之间的连接状态（iroh 或直连 QUIC，见 rfs-net），以及“带重试的请求/应答”。
//!
//! 重试思路：每个请求带着固定的序号反复发，直到成功或超时。
//! 本地端对重复序号只确认、不重复执行，所以重发是安全的。

use rfs_net::{Conn, RecvS, SendS};
use rfs_proto::{read_frame, write_frame, Op, Reply, Request, Response};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{watch, Mutex};

const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetErr {
    /// 没连上或请求失败，超过了等待期限。
    Down,
    /// 本地端主动离开了：立刻拒绝，不等待。
    Locked,
}

pub struct Net {
    conn_tx: watch::Sender<Option<Conn>>,
    conn_rx: watch::Receiver<Option<Conn>>,
    locked: AtomicBool,
    next_seq: AtomicU64,
    /// 修改操作串行发送，保证序号按顺序到达本地端。
    write_lock: Mutex<()>,
    /// 本地端在握手里声明的“允许在本地执行的命令”白名单；空 = 没有开启命令执行。
    exec_allow: std::sync::Mutex<Vec<String>>,
    /// 本地端明确拒绝的命令。
    exec_deny: std::sync::Mutex<Vec<String>>,
    /// 本地 PATH 里有哪些命令（规范化后的名字）；空 = 不知道（旧版本或没开启）。
    local_cmds: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl Net {
    pub fn new() -> Self {
        let (tx, rx) = watch::channel(None);
        Self {
            conn_tx: tx,
            conn_rx: rx,
            locked: AtomicBool::new(false),
            next_seq: AtomicU64::new(0),
            write_lock: Mutex::new(()),
            exec_allow: std::sync::Mutex::new(Vec::new()),
            exec_deny: std::sync::Mutex::new(Vec::new()),
            local_cmds: std::sync::Mutex::new(std::collections::HashSet::new()),
        }
    }

    pub fn set_exec_deny(&self, v: Vec<String>) {
        *self.exec_deny.lock().unwrap() = v;
    }

    pub fn exec_deny(&self) -> Vec<String> {
        self.exec_deny.lock().unwrap().clone()
    }

    pub fn set_local_cmds(&self, v: Vec<String>) {
        *self.local_cmds.lock().unwrap() = v.into_iter().collect();
    }

    /// 本地有没有这个命令（`name` 要先用 `exec_cmd_name` 规范化）。`None` = 不知道。
    pub fn has_local_cmd(&self, name: &str) -> Option<bool> {
        let s = self.local_cmds.lock().unwrap();
        if s.is_empty() {
            None
        } else {
            Some(s.contains(name))
        }
    }

    pub fn set_exec_allow(&self, v: Vec<String>) {
        *self.exec_allow.lock().unwrap() = v;
    }

    pub fn exec_allow(&self) -> Vec<String> {
        self.exec_allow.lock().unwrap().clone()
    }

    pub fn is_locked(&self) -> bool {
        self.locked.load(Ordering::SeqCst)
    }

    /// 在当前连接上开一条新的双向流（执行命令用，不重试：命令不是幂等的）。
    /// 还没连上时最多等 10 秒（本地端可能正在重连）。
    pub async fn open_stream(&self) -> Result<(SendS, RecvS), NetErr> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let conn = self.conn(deadline).await?;
        conn.open_bi().await.map_err(|_| NetErr::Down)
    }

    pub fn replace_conn(&self, new: Option<Conn>) -> Option<Conn> {
        self.conn_tx.send_replace(new)
    }

    pub fn is_current(&self, c: &Conn) -> bool {
        self.conn_rx.borrow().as_ref().map(|cur| cur.stable_id()) == Some(c.stable_id())
    }

    /// 当前连接（还活着的话）。
    pub fn current(&self) -> Option<Conn> {
        self.conn_rx.borrow().clone().filter(|c| c.close_reason().is_none())
    }

    pub fn set_locked(&self, v: bool) {
        self.locked.store(v, Ordering::SeqCst);
    }

    /// 本地端上报它已处理的最大序号；我们的序号要在它之后继续往前走，
    /// 否则服务器端重启后新操作会被当成“已处理过”而丢掉。
    pub fn bump_seq(&self, at_least: u64) {
        self.next_seq.fetch_max(at_least, Ordering::SeqCst);
    }

    async fn conn(&self, deadline: Instant) -> Result<Conn, NetErr> {
        let mut rx = self.conn_rx.clone();
        loop {
            if self.locked.load(Ordering::SeqCst) {
                return Err(NetErr::Locked);
            }
            let cur = rx.borrow().clone();
            if let Some(c) = cur {
                if c.close_reason().is_none() {
                    return Ok(c);
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(NetErr::Down);
            }
            match tokio::time::timeout(left, rx.changed()).await {
                Ok(Ok(())) => {}
                _ => return Err(NetErr::Down),
            }
        }
    }

    async fn attempt(&self, op: &Op, deadline: Instant) -> Result<Reply, NetErr> {
        if self.locked.load(Ordering::SeqCst) {
            return Err(NetErr::Locked);
        }
        let conn = self.conn(deadline).await?;
        let left = deadline
            .saturating_duration_since(Instant::now())
            .min(ATTEMPT_TIMEOUT);
        let fut = async {
            // 每个请求一条独立的流：慢请求不会拖住别的请求
            let (mut tx, mut rx) = conn.open_bi().await?;
            write_frame(
                &mut tx,
                &Request {
                    id: 0,
                    op: op.clone(),
                },
            )
            .await?;
            tx.finish()?;
            let resp: Response = read_frame(&mut rx).await?;
            Ok::<Reply, anyhow::Error>(resp.reply)
        };
        match tokio::time::timeout(left, fut).await {
            Ok(Ok(r)) => Ok(r),
            Ok(Err(e)) => {
                tracing::debug!("请求出错：{e:#}");
                Err(NetErr::Down)
            }
            Err(_) => {
                tracing::debug!("请求超时（{} 秒内没有应答）", left.as_secs());
                Err(NetErr::Down)
            }
        }
    }

    /// 发一个请求，失败就等一下重发，直到 `total` 用完。
    pub async fn rpc(&self, op: Op, total: Duration) -> Result<Reply, NetErr> {
        let deadline = Instant::now() + total;
        let mut warned = false;
        loop {
            match self.attempt(&op, deadline).await {
                Ok(r) => return Ok(r),
                Err(NetErr::Locked) => return Err(NetErr::Locked),
                Err(NetErr::Down) => {
                    if Instant::now() >= deadline {
                        return Err(NetErr::Down);
                    }
                    if !warned {
                        warned = true;
                        tracing::warn!("请求失败，每 200 毫秒重试一次（最多 {} 秒）：本地端没有及时应答", total.as_secs());
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    }

    /// 修改类请求：先取一个新序号，串行发送，重试时序号不变。返回 (序号, 应答)。
    pub async fn mutate(
        &self,
        total: Duration,
        make: impl FnOnce(u64) -> Op,
    ) -> Result<(u64, Reply), NetErr> {
        let _guard = self.write_lock.lock().await;
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst) + 1;
        self.rpc(make(seq), total).await.map(|r| (seq, r))
    }
}
