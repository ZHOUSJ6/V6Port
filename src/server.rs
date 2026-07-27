//! 监听服务：每个端口一个 listener，首字节嗅探后分流到 SOCKS5 或 HTTP。

use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tracing::{debug, error, info, warn};

use crate::auth::Credentials;
use crate::config::Config;
use crate::outbound::Connector;
use crate::stats::Stats;
use crate::{http, socks5};

/// 单个端口的运行上下文：出口地址 + 协议开关 + 认证信息。
#[derive(Debug)]
pub struct PortCtx {
    pub port: u16,
    pub egress: Option<Ipv6Addr>,
    pub connector: Connector,
    pub auth: Option<Credentials>,
    pub allow_socks5: bool,
    pub allow_http: bool,
    pub idle_timeout: Option<Duration>,
    pub handshake_timeout: Duration,
    pub stats: Arc<Stats>,
}

impl PortCtx {
    /// 出口地址的可读形式，用于日志。
    pub fn egress_label(&self) -> String {
        match self.egress {
            Some(addr) => addr.to_string(),
            None => "default".to_string(),
        }
    }
}

/// 嗅探结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Socks5,
    Http,
    Unknown(u8),
}

/// 读取（但不消费）首字节判断协议：SOCKS5 以 0x05 开头，HTTP 请求以方法名的字母开头。
pub async fn sniff(stream: &TcpStream, timeout: Duration) -> io::Result<Protocol> {
    let mut probe = [0u8; 1];
    let read = tokio::time::timeout(timeout, stream.peek(&mut probe))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "等待客户端首字节超时"))??;
    if read == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "客户端未发送任何数据",
        ));
    }
    Ok(match probe[0] {
        0x05 => Protocol::Socks5,
        b if b.is_ascii_alphabetic() => Protocol::Http,
        other => Protocol::Unknown(other),
    })
}

/// 已启动的服务实例。
#[derive(Debug)]
pub struct RunningServer {
    listeners: Vec<(Arc<PortCtx>, SocketAddr)>,
    tasks: Vec<JoinHandle<()>>,
    shutdown: watch::Sender<bool>,
    pub stats: Arc<Stats>,
}

impl RunningServer {
    /// 实际绑定成功的监听地址。
    pub fn addrs(&self) -> Vec<SocketAddr> {
        self.listeners.iter().map(|(_, addr)| *addr).collect()
    }

    pub fn port_contexts(&self) -> Vec<Arc<PortCtx>> {
        self.listeners
            .iter()
            .map(|(ctx, _)| Arc::clone(ctx))
            .collect()
    }

    /// 通知所有 listener 停止接受新连接，并等待它们退出。
    pub async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        for task in self.tasks {
            let _ = task.await;
        }
    }
}

/// 按 `端口 → IPv6` 映射启动全部监听端口。
pub async fn start(
    cfg: &Config,
    map: &[(u16, Ipv6Addr)],
    stats: Arc<Stats>,
) -> Result<RunningServer> {
    if map.is_empty() {
        bail!("端口映射为空，没有可监听的端口");
    }

    let limiter = match cfg.limits.max_connections {
        0 => None,
        n => Some(Arc::new(Semaphore::new(n))),
    };
    let credentials = cfg.auth.as_ref().map(Credentials::from);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let mut listeners = Vec::with_capacity(map.len());
    let mut tasks = Vec::with_capacity(map.len());
    let mut bind_errors = 0usize;

    for (port, egress) in map {
        let listen_addr = SocketAddr::new(cfg.listen, *port);
        let listener = match TcpListener::bind(listen_addr).await {
            Ok(listener) => listener,
            Err(err) => {
                bind_errors += 1;
                warn!(%listen_addr, error = %err, "端口监听失败，已跳过");
                continue;
            }
        };
        let local_addr = listener.local_addr().unwrap_or(listen_addr);

        let ctx = Arc::new(PortCtx {
            port: *port,
            egress: Some(*egress),
            connector: Connector {
                bind_v6: Some(*egress),
                bind_v4: cfg.outbound.ipv4_bind,
                ipv4_fallback: cfg.outbound.ipv4_fallback,
                connect_timeout: cfg.connect_timeout(),
                tcp_nodelay: cfg.outbound.tcp_nodelay,
                tcp_keepalive: cfg.tcp_keepalive(),
                freebind: cfg.outbound.freebind,
            },
            auth: credentials.clone(),
            allow_socks5: cfg.protocols.socks5,
            allow_http: cfg.protocols.http,
            idle_timeout: cfg.idle_timeout(),
            handshake_timeout: cfg.handshake_timeout(),
            stats: Arc::clone(&stats),
        });

        tasks.push(tokio::spawn(accept_loop(
            listener,
            Arc::clone(&ctx),
            limiter.clone(),
            shutdown_rx.clone(),
        )));
        listeners.push((ctx, local_addr));
    }

    if listeners.is_empty() {
        bail!("所有 {} 个端口都监听失败", map.len());
    }
    if bind_errors > 0 {
        warn!(
            bound = listeners.len(),
            failed = bind_errors,
            "部分端口未能监听"
        );
    }

    Ok(RunningServer {
        listeners,
        tasks,
        shutdown: shutdown_tx,
        stats,
    })
}

async fn accept_loop(
    listener: TcpListener,
    ctx: Arc<PortCtx>,
    limiter: Option<Arc<Semaphore>>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut connections = JoinSet::new();
    loop {
        let accepted = tokio::select! {
            biased;
            _ = shutdown.changed() => break,
            _ = connections.join_next(), if !connections.is_empty() => None,
            result = listener.accept() => Some(result),
        };
        let Some(accepted) = accepted else {
            continue;
        };

        match accepted {
            Ok((stream, peer)) => {
                let permit = match &limiter {
                    Some(sem) => match Arc::clone(sem).try_acquire_owned() {
                        Ok(permit) => Some(permit),
                        Err(_) => {
                            ctx.stats.rejected.fetch_add(1, Ordering::Relaxed);
                            warn!(port = ctx.port, %peer, "达到并发上限，拒绝连接");
                            continue;
                        }
                    },
                    None => None,
                };
                connections.spawn(handle_connection(stream, peer, Arc::clone(&ctx), permit));
            }
            Err(err) => {
                // EMFILE 之类的错误不该让 listener 直接退出。
                error!(port = ctx.port, error = %err, "accept 失败");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
    debug!(
        port = ctx.port,
        active = connections.len(),
        "监听已停止，等待活跃连接结束"
    );
    while connections.join_next().await.is_some() {}
    debug!(port = ctx.port, "该端口的连接已全部结束");
}

async fn handle_connection(
    stream: TcpStream,
    peer: SocketAddr,
    ctx: Arc<PortCtx>,
    permit: Option<OwnedSemaphorePermit>,
) {
    let _permit = permit;
    ctx.stats.accepted.fetch_add(1, Ordering::Relaxed);
    ctx.stats.active.fetch_add(1, Ordering::Relaxed);
    let _active = ActiveGuard(Arc::clone(&ctx.stats));

    let _ = stream.set_nodelay(true);

    let result = match sniff(&stream, ctx.handshake_timeout).await {
        Ok(Protocol::Socks5) if ctx.allow_socks5 => socks5::serve(stream, Arc::clone(&ctx)).await,
        Ok(Protocol::Http) if ctx.allow_http => http::serve(stream, Arc::clone(&ctx)).await,
        Ok(Protocol::Socks5) => Err(io::Error::other("该端口未启用 SOCKS5")),
        Ok(Protocol::Http) => Err(io::Error::other("该端口未启用 HTTP 代理")),
        Ok(Protocol::Unknown(byte)) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("无法识别的协议，首字节 0x{byte:02x}"),
        )),
        Err(err) => Err(err),
    };

    if let Err(err) = result {
        ctx.stats.failed.fetch_add(1, Ordering::Relaxed);
        debug!(port = ctx.port, %peer, error = %err, "连接结束（异常）");
    }
}

struct ActiveGuard(Arc<Stats>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

/// 出口地址绑定自检的结果。
#[derive(Debug)]
pub enum BindProbe {
    /// 地址已存在于本机，直接绑定成功。
    Local,
    /// 仅在开启 freebind 后才能绑定：地址不在网卡上，能否出网取决于前缀路由与 NDP 代答。
    Freebind,
    /// 无论如何都绑不上。
    Failed(io::Error),
}

/// 启动前自检：逐个尝试绑定出口地址。
pub fn probe_egress(map: &[(u16, Ipv6Addr)], freebind: bool) -> Vec<(u16, Ipv6Addr, BindProbe)> {
    map.iter()
        .map(|(port, addr)| {
            let outcome = match crate::outbound::probe_bind(*addr, false) {
                Ok(()) => BindProbe::Local,
                Err(err) => {
                    if freebind {
                        match crate::outbound::probe_bind(*addr, true) {
                            Ok(()) => BindProbe::Freebind,
                            Err(err) => BindProbe::Failed(err),
                        }
                    } else {
                        BindProbe::Failed(err)
                    }
                }
            };
            (*port, *addr, outcome)
        })
        .collect()
}

/// 校验配置并生成端口映射，供 `run` / `list` / `check` 共用。
pub fn plan(cfg: &Config) -> Result<Vec<(u16, Ipv6Addr)>> {
    let derivation = cfg.validate()?;
    crate::addr::build_map(&derivation, &cfg.seed).context("生成端口 → IPv6 映射失败")
}

/// 打印启动摘要。
pub fn log_summary(cfg: &Config, map: &[(u16, Ipv6Addr)], bound: usize) {
    let protocols = match (cfg.protocols.socks5, cfg.protocols.http) {
        (true, true) => "SOCKS5 + HTTP",
        (true, false) => "SOCKS5",
        (false, true) => "HTTP",
        (false, false) => "无",
    };
    let listen = match cfg.listen {
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
    };
    info!(
        prefix = %cfg.prefix.map(|p| p.to_string()).unwrap_or_default(),
        strategy = %cfg.strategy,
        ports = format!("{}-{}", cfg.port_start, cfg.port_end),
        bound,
        auth = cfg.auth.is_some(),
        "V6Port 已启动：{listen}:{}-{} → {protocols}，共 {} 个出口",
        cfg.port_start,
        cfg.port_end,
        map.len()
    );
    if cfg.auth.is_none() {
        warn!("未配置 auth，当前为开放代理；若监听地址可被公网访问，请务必设置用户名与口令");
    }
    match (map.first(), map.last()) {
        (Some((port, addr)), Some((last_port, last_addr))) if port != last_port => {
            info!("出口示例：{port} → {addr} … {last_port} → {last_addr}");
        }
        (Some((port, addr)), _) => info!("出口：{port} → {addr}"),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    async fn sniff_first_byte(payload: &[u8]) -> io::Result<Protocol> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let payload = payload.to_vec();
        tokio::spawn(async move {
            let mut client = TcpStream::connect(addr).await.unwrap();
            if !payload.is_empty() {
                client.write_all(&payload).await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        });
        let (stream, _) = listener.accept().await.unwrap();
        sniff(&stream, Duration::from_secs(2)).await
    }

    #[tokio::test]
    async fn sniffs_socks5() {
        assert_eq!(
            sniff_first_byte(&[0x05, 0x01, 0x00]).await.unwrap(),
            Protocol::Socks5
        );
    }

    #[tokio::test]
    async fn sniffs_http() {
        assert_eq!(
            sniff_first_byte(b"GET / HTTP/1.1\r\n").await.unwrap(),
            Protocol::Http
        );
        assert_eq!(
            sniff_first_byte(b"CONNECT example.com:443 HTTP/1.1\r\n")
                .await
                .unwrap(),
            Protocol::Http
        );
    }

    #[tokio::test]
    async fn rejects_unknown_protocol() {
        // 0x16 = TLS handshake，直接对代理端口发 TLS 不受支持。
        assert_eq!(
            sniff_first_byte(&[0x16, 0x03, 0x01]).await.unwrap(),
            Protocol::Unknown(0x16)
        );
    }

    #[tokio::test]
    async fn empty_connection_is_eof() {
        let err = sniff_first_byte(b"").await.unwrap_err();
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::UnexpectedEof | io::ErrorKind::TimedOut
            ),
            "{err}"
        );
    }
}
