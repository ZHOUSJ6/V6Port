//! 出站连接：把派生出的 IPv6 绑定为源地址后再发起 TCP 连接。
//!
//! 这是 V6Port 的关键一步——同一台机器上不同端口的连接会带着不同的源地址出网。

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use tokio::net::{TcpSocket, TcpStream};
use tracing::{debug, trace};

/// 出站目标：已解析的地址，或需要交给 DNS 的域名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Addr(SocketAddr),
    Domain(String, u16),
}

impl Target {
    /// 从 SOCKS5 / HTTP 解析出的主机字符串构造目标，IP 字面量直接免去 DNS。
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        let host = host.into();
        let trimmed = host.trim_start_matches('[').trim_end_matches(']');
        match trimmed.parse::<IpAddr>() {
            Ok(ip) => Target::Addr(SocketAddr::new(ip, port)),
            Err(_) => Target::Domain(host, port),
        }
    }

    pub fn port(&self) -> u16 {
        match self {
            Target::Addr(addr) => addr.port(),
            Target::Domain(_, port) => *port,
        }
    }

    /// 用于日志与上游连接复用的键。
    pub fn key(&self) -> String {
        match self {
            Target::Addr(addr) => addr.to_string(),
            Target::Domain(host, port) => format!("{host}:{port}"),
        }
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.key())
    }
}

/// 一个端口对应一个连接器，`bind_v6` 就是该端口的固定出口地址。
#[derive(Debug, Clone)]
pub struct Connector {
    /// 出站绑定的源 IPv6；`None` 表示交给系统默认路由（主要用于测试）。
    pub bind_v6: Option<Ipv6Addr>,
    /// IPv4 回退时绑定的源地址。
    pub bind_v4: Option<Ipv4Addr>,
    /// 目标只有 IPv4 时是否允许回退。
    pub ipv4_fallback: bool,
    pub connect_timeout: Duration,
    pub tcp_nodelay: bool,
    pub tcp_keepalive: Option<Duration>,
    /// Linux: 绑定尚未配置到网卡的地址。
    pub freebind: bool,
}

impl Default for Connector {
    fn default() -> Self {
        Self {
            bind_v6: None,
            bind_v4: None,
            ipv4_fallback: true,
            connect_timeout: Duration::from_secs(10),
            tcp_nodelay: true,
            tcp_keepalive: None,
            freebind: false,
        }
    }
}

impl Connector {
    /// 解析目标并逐个候选地址尝试连接，IPv6 优先。
    pub async fn connect(&self, target: &Target) -> io::Result<TcpStream> {
        let candidates = self.resolve(target).await?;
        let mut last_err: Option<io::Error> = None;

        for addr in candidates {
            match self.connect_addr(addr).await {
                Ok(stream) => {
                    trace!(%addr, local = ?stream.local_addr().ok(), "出站连接建立");
                    return Ok(stream);
                }
                Err(err) => {
                    debug!(%addr, error = %err, "出站连接失败，尝试下一个地址");
                    last_err = Some(err);
                }
            }
        }

        Err(last_err.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!("{target} 没有可用的出站地址"),
            )
        }))
    }

    /// 解析目标为候选 socket 地址列表：IPv6 在前，IPv4 仅在允许回退时保留。
    pub async fn resolve(&self, target: &Target) -> io::Result<Vec<SocketAddr>> {
        let all = match target {
            Target::Addr(addr) => vec![*addr],
            Target::Domain(host, port) => {
                let query = format!("{}:{}", host.trim_matches(|c| c == '[' || c == ']'), port);
                let resolved = tokio::net::lookup_host(query.as_str())
                    .await
                    .map_err(|err| {
                        io::Error::new(io::ErrorKind::NotFound, format!("解析 {host} 失败: {err}"))
                    })?;
                resolved.collect()
            }
        };
        self.order_candidates(all, &target.key())
    }

    /// 出口是 IPv6，因此优先 AAAA；A 记录只有在允许回退时才保留。
    fn order_candidates(
        &self,
        mut all: Vec<SocketAddr>,
        label: &str,
    ) -> io::Result<Vec<SocketAddr>> {
        all.sort_by_key(|addr| u8::from(addr.is_ipv4()));
        if !self.ipv4_fallback {
            all.retain(|addr| addr.is_ipv6());
            if all.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    format!("{label} 没有可用的 IPv6 地址（ipv4_fallback 已关闭）"),
                ));
            }
        }
        if all.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!("{label} 没有解析到任何地址"),
            ));
        }
        Ok(all)
    }

    async fn connect_addr(&self, addr: SocketAddr) -> io::Result<TcpStream> {
        let socket = match addr {
            SocketAddr::V6(_) => {
                let socket = TcpSocket::new_v6()?;
                if let Some(source) = self.bind_v6 {
                    if self.freebind {
                        apply_freebind(&socket);
                    }
                    socket
                        .bind(SocketAddr::new(IpAddr::V6(source), 0))
                        .map_err(|err| {
                            io::Error::new(
                                err.kind(),
                                format!(
                                    "绑定出口地址 {source} 失败: {err}（前缀是否已路由到本机？）"
                                ),
                            )
                        })?;
                }
                socket
            }
            SocketAddr::V4(_) => {
                let socket = TcpSocket::new_v4()?;
                if let Some(source) = self.bind_v4 {
                    socket.bind(SocketAddr::new(IpAddr::V4(source), 0))?;
                }
                socket
            }
        };

        if let Some(interval) = self.tcp_keepalive {
            let keepalive = socket2::TcpKeepalive::new().with_time(interval);
            if let Err(err) = socket2::SockRef::from(&socket).set_tcp_keepalive(&keepalive) {
                debug!(error = %err, "设置 TCP keepalive 失败");
            }
        }

        let stream = tokio::time::timeout(self.connect_timeout, socket.connect(addr))
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("连接 {addr} 超时（{:?}）", self.connect_timeout),
                )
            })??;

        if self.tcp_nodelay {
            let _ = stream.set_nodelay(true);
        }
        Ok(stream)
    }
}

/// Linux 上允许绑定尚未添加到网卡的地址（配合 `ip route add local <prefix> dev lo` 或 ndp 代理）。
#[cfg(any(target_os = "linux", target_os = "android"))]
fn apply_freebind(socket: &TcpSocket) {
    let sock = socket2::SockRef::from(socket);
    if let Err(err) = sock.set_freebind_ipv6(true) {
        trace!(error = %err, "IPV6_FREEBIND 不可用");
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn apply_freebind(_socket: &TcpSocket) {
    // 仅 Linux 支持 freebind，其他平台需要地址已存在于网卡上。
}

/// 试着绑定某个出口地址，用于启动前自检。
pub fn probe_bind(addr: Ipv6Addr, freebind: bool) -> io::Result<()> {
    let socket = TcpSocket::new_v6()?;
    if freebind {
        apply_freebind(&socket);
    }
    socket.bind(SocketAddr::new(IpAddr::V6(addr), 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_detects_ip_literals() {
        assert_eq!(
            Target::new("192.0.2.1", 80),
            Target::Addr("192.0.2.1:80".parse().unwrap())
        );
        assert_eq!(
            Target::new("[2a01:db8::1]", 443),
            Target::Addr("[2a01:db8::1]:443".parse().unwrap())
        );
        assert_eq!(
            Target::new("2a01:db8::1", 443),
            Target::Addr("[2a01:db8::1]:443".parse().unwrap())
        );
        assert_eq!(
            Target::new("example.com", 8080),
            Target::Domain("example.com".to_string(), 8080)
        );
    }

    #[test]
    fn target_key_and_port() {
        let t = Target::new("example.com", 8080);
        assert_eq!(t.key(), "example.com:8080");
        assert_eq!(t.port(), 8080);
        assert_eq!(Target::new("2a01:db8::1", 443).port(), 443);
    }

    #[tokio::test]
    async fn resolve_prefers_ipv6() {
        let connector = Connector::default();
        let addrs = connector
            .resolve(&Target::Domain("localhost".into(), 80))
            .await
            .unwrap();
        assert!(!addrs.is_empty());
        // localhost 通常同时有 ::1 与 127.0.0.1；若两者都在，v6 必须排在前面。
        if addrs.iter().any(|a| a.is_ipv6()) {
            assert!(addrs[0].is_ipv6(), "{addrs:?}");
        }
    }

    #[tokio::test]
    async fn resolve_drops_ipv4_when_fallback_disabled() {
        let connector = Connector {
            ipv4_fallback: false,
            ..Connector::default()
        };
        let err = connector
            .resolve(&Target::Addr("127.0.0.1:80".parse().unwrap()))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrNotAvailable);
    }

    #[tokio::test]
    async fn connect_binds_requested_source_address() {
        let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept = tokio::spawn(async move { listener.accept().await.unwrap().0 });

        let connector = Connector {
            bind_v6: Some(Ipv6Addr::LOCALHOST),
            ..Connector::default()
        };
        let stream = connector
            .connect(&Target::new("::1", port))
            .await
            .expect("应能绑定 ::1 并连接成功");

        let peer = accept.await.unwrap();
        assert_eq!(
            stream.local_addr().unwrap().ip(),
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        );
        assert_eq!(
            peer.peer_addr().unwrap().ip(),
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        );
    }

    #[tokio::test]
    async fn connect_reports_unusable_source_address() {
        // 2001:db8::/32 是文档用前缀，本机不可能持有它。
        let connector = Connector {
            bind_v6: Some("2001:db8:dead:beef::1".parse().unwrap()),
            freebind: false,
            ..Connector::default()
        };
        let err = connector.connect(&Target::new("::1", 9)).await.unwrap_err();
        assert!(
            err.to_string().contains("绑定出口地址") || err.kind() == io::ErrorKind::TimedOut,
            "{err}"
        );
    }

    #[test]
    fn orders_candidates_ipv6_first() {
        let connector = Connector::default();
        let input: Vec<SocketAddr> = vec![
            "127.0.0.1:80".parse().unwrap(),
            "[2a01:db8::1]:80".parse().unwrap(),
            "192.0.2.7:80".parse().unwrap(),
            "[2a01:db8::2]:80".parse().unwrap(),
        ];
        let ordered = connector.order_candidates(input.clone(), "t").unwrap();
        assert!(ordered[0].is_ipv6() && ordered[1].is_ipv6());
        assert!(ordered[2].is_ipv4() && ordered[3].is_ipv4());
        assert_eq!(ordered.len(), 4, "允许回退时不丢弃 IPv4");

        let strict = Connector {
            ipv4_fallback: false,
            ..Connector::default()
        };
        let ordered = strict.order_candidates(input, "t").unwrap();
        assert_eq!(ordered.len(), 2);
        assert!(ordered.iter().all(SocketAddr::is_ipv6));

        let err = strict
            .order_candidates(vec!["127.0.0.1:80".parse().unwrap()], "t")
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrNotAvailable);
        let err = connector.order_candidates(Vec::new(), "t").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrNotAvailable);
    }

    #[tokio::test]
    async fn connect_returns_error_for_refused_port() {
        // 先占一个端口再释放，得到一个大概率无人监听的端口号。
        let probe = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let connector = Connector {
            bind_v6: Some(Ipv6Addr::LOCALHOST),
            connect_timeout: Duration::from_secs(2),
            ..Connector::default()
        };
        let err = connector
            .connect(&Target::new("::1", port))
            .await
            .unwrap_err();
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::TimedOut
            ),
            "{err}"
        );
    }
}
