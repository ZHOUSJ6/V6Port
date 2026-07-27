//! 端到端测试：真实 TCP 连接穿过 V6Port，验证 SOCKS5 与 HTTP 两条链路。
//!
//! 出口地址统一用 `::1`（前缀 `::1/128` 派生的唯一地址），
//! 这样在开发机上也能验证「出站绑定派生地址」这条关键路径。

use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use v6port::addr::{Ipv6Prefix, Strategy};
use v6port::config::{Auth, Config};
use v6port::server::{self, RunningServer};
use v6port::stats::Stats;

const LOCAL_V6: Ipv6Addr = Ipv6Addr::LOCALHOST;
const QUIET: Duration = Duration::from_millis(400);

// ---------------------------------------------------------------- 测试脚手架

/// 取一个当前空闲的端口号。
async fn free_port() -> u16 {
    let listener = TcpListener::bind("[::1]:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

fn base_config(port: u16) -> Config {
    Config {
        listen: IpAddr::V6(LOCAL_V6),
        prefix: Some(Ipv6Prefix::parse("::1/128").unwrap()),
        port_start: port,
        port_end: port,
        strategy: Strategy::Sequential,
        ..Config::default()
    }
}

/// 启动一个只监听单端口、出口固定为 `::1` 的 V6Port 实例。
async fn start_proxy(cfg: &Config) -> (RunningServer, SocketAddr, Arc<Stats>) {
    let map: Vec<(u16, Ipv6Addr)> = (cfg.port_start..=cfg.port_end)
        .map(|port| (port, LOCAL_V6))
        .collect();
    let stats = Arc::new(Stats::default());
    let running = server::start(cfg, &map, Arc::clone(&stats)).await.unwrap();
    let addr = running.addrs()[0];
    (running, addr, stats)
}

/// echo 服务：把收到的字节原样回写，并记录每个连接的源地址。
async fn spawn_echo() -> (SocketAddr, Arc<Mutex<Vec<IpAddr>>>) {
    let listener = TcpListener::bind("[::1]:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peers = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::clone(&peers);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, peer)) = listener.accept().await else {
                break;
            };
            recorder.lock().unwrap().push(peer.ip());
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if stream.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
    });
    (addr, peers)
}

/// 迷你 HTTP/1.1 源站：支持 keep-alive、Content-Length 与 chunked 响应。
struct Origin {
    addr: SocketAddr,
    /// 收到的请求首行 + Host 头
    requests: Arc<Mutex<Vec<String>>>,
    /// 建立过的 TCP 连接数，用于验证代理是否复用上游连接
    connections: Arc<AtomicUsize>,
}

async fn spawn_origin() -> Origin {
    let listener = TcpListener::bind("[::1]:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let connections = Arc::new(AtomicUsize::new(0));

    let log = Arc::clone(&requests);
    let counter = Arc::clone(&connections);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            counter.fetch_add(1, Ordering::SeqCst);
            let log = Arc::clone(&log);
            tokio::spawn(async move {
                loop {
                    let head = match read_head(&mut stream).await {
                        Some(head) if !head.is_empty() => head,
                        _ => break,
                    };
                    let first = head.lines().next().unwrap_or_default().to_string();
                    let host = head
                        .lines()
                        .find(|line| line.to_ascii_lowercase().starts_with("host:"))
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    log.lock().unwrap().push(format!("{first} | {host}"));

                    let target = first.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let response: Vec<u8> = match target.as_str() {
                        "/chunked" => b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n".to_vec(),
                        "/close" => b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec(),
                        "/echo-headers" => {
                            let body = head.clone();
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: text/plain\r\n\r\n{body}",
                                body.len()
                            )
                            .into_bytes()
                        }
                        _ => b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Type: text/plain\r\n\r\nhello".to_vec(),
                    };
                    if stream.write_all(&response).await.is_err() {
                        break;
                    }
                    if target == "/close" {
                        break;
                    }
                }
            });
        }
    });

    Origin {
        addr,
        requests,
        connections,
    }
}

/// 逐字节读到空行，返回请求/响应头（含结尾 CRLFCRLF）。
async fn read_head(stream: &mut TcpStream) -> Option<String> {
    let mut out: Vec<u8> = Vec::new();
    let mut byte = [0u8; 1];
    while !out.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte).await {
            Ok(0) | Err(_) => {
                if out.is_empty() {
                    return None;
                }
                break;
            }
            Ok(_) => out.push(byte[0]),
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

/// 读取所有可读数据，直到对端关闭或静默 `QUIET`。
async fn read_available(stream: &mut TcpStream) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match tokio::time::timeout(QUIET, stream.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(n)) => out.extend_from_slice(&buf[..n]),
        }
    }
    out
}

/// 最小 SOCKS5 客户端：完成协商并返回 (连接, 回复码, BND.ADDR)。
async fn socks5_handshake(
    proxy: SocketAddr,
    credentials: Option<(&str, &str)>,
    target: SocketAddr,
) -> io::Result<(TcpStream, u8, Option<SocketAddr>)> {
    let mut stream = TcpStream::connect(proxy).await?;
    match credentials {
        Some(_) => stream.write_all(&[0x05, 0x01, 0x02]).await?,
        None => stream.write_all(&[0x05, 0x01, 0x00]).await?,
    }
    let mut selected = [0u8; 2];
    stream.read_exact(&mut selected).await?;
    assert_eq!(selected[0], 0x05);

    if let Some((user, pass)) = credentials {
        assert_eq!(selected[1], 0x02, "服务端应选择用户名/口令认证");
        let mut request = vec![0x01, user.len() as u8];
        request.extend_from_slice(user.as_bytes());
        request.push(pass.len() as u8);
        request.extend_from_slice(pass.as_bytes());
        stream.write_all(&request).await?;
        let mut reply = [0u8; 2];
        stream.read_exact(&mut reply).await?;
        if reply[1] != 0x00 {
            return Err(io::Error::other("认证被拒绝"));
        }
    } else {
        assert_eq!(selected[1], 0x00);
    }

    let mut request = vec![0x05, 0x01, 0x00];
    match target.ip() {
        IpAddr::V6(ip) => {
            request.push(0x04);
            request.extend_from_slice(&ip.octets());
        }
        IpAddr::V4(ip) => {
            request.push(0x01);
            request.extend_from_slice(&ip.octets());
        }
    }
    request.extend_from_slice(&target.port().to_be_bytes());
    stream.write_all(&request).await?;

    let mut header = [0u8; 4];
    stream.read_exact(&mut header).await?;
    assert_eq!(header[0], 0x05);
    let bound = match header[3] {
        0x01 => {
            let mut raw = [0u8; 6];
            stream.read_exact(&mut raw).await?;
            let ip = std::net::Ipv4Addr::new(raw[0], raw[1], raw[2], raw[3]);
            Some(SocketAddr::new(
                IpAddr::V4(ip),
                u16::from_be_bytes([raw[4], raw[5]]),
            ))
        }
        0x04 => {
            let mut raw = [0u8; 18];
            stream.read_exact(&mut raw).await?;
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&raw[..16]);
            Some(SocketAddr::new(
                IpAddr::V6(Ipv6Addr::from(octets)),
                u16::from_be_bytes([raw[16], raw[17]]),
            ))
        }
        _ => None,
    };
    Ok((stream, header[1], bound))
}

// ---------------------------------------------------------------- SOCKS5

#[tokio::test]
async fn socks5_relays_traffic_and_binds_derived_egress() {
    let (echo, peers) = spawn_echo().await;
    let mut cfg = base_config(free_port().await);
    cfg.auth = Some(Auth {
        username: "alice".into(),
        password: "s3cret".into(),
    });
    let (running, proxy, stats) = start_proxy(&cfg).await;

    let (mut stream, code, bound) = socks5_handshake(proxy, Some(("alice", "s3cret")), echo)
        .await
        .unwrap();
    assert_eq!(code, 0x00, "CONNECT 应成功");
    assert_eq!(
        bound.unwrap().ip(),
        IpAddr::V6(LOCAL_V6),
        "BND.ADDR 必须是该端口的出口地址"
    );

    stream.write_all(b"hello v6port").await.unwrap();
    let mut buf = [0u8; 12];
    stream.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"hello v6port");

    // 源站看到的源地址必须是派生出的出口地址
    assert_eq!(peers.lock().unwrap().as_slice(), [IpAddr::V6(LOCAL_V6)]);

    drop(stream);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let snapshot = stats.snapshot();
    assert_eq!(snapshot.accepted, 1);
    assert_eq!(snapshot.established, 1);
    assert_eq!(snapshot.bytes_up, 12);
    assert_eq!(snapshot.bytes_down, 12);
    running.shutdown().await;
}

#[tokio::test]
async fn socks5_without_auth_configured_uses_no_auth_method() {
    let (echo, _peers) = spawn_echo().await;
    let cfg = base_config(free_port().await);
    let (running, proxy, _stats) = start_proxy(&cfg).await;

    let (mut stream, code, _) = socks5_handshake(proxy, None, echo).await.unwrap();
    assert_eq!(code, 0x00);
    stream.write_all(b"ping").await.unwrap();
    let mut buf = [0u8; 4];
    stream.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"ping");
    drop(stream);
    running.shutdown().await;
}

#[tokio::test]
async fn socks5_rejects_wrong_password() {
    let (echo, _peers) = spawn_echo().await;
    let mut cfg = base_config(free_port().await);
    cfg.auth = Some(Auth {
        username: "alice".into(),
        password: "s3cret".into(),
    });
    let (running, proxy, stats) = start_proxy(&cfg).await;

    let err = socks5_handshake(proxy, Some(("alice", "wrong")), echo)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("认证被拒绝"), "{err}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(stats.snapshot().auth_failed, 1);
    running.shutdown().await;
}

#[tokio::test]
async fn socks5_rejects_unsupported_method_selection() {
    let cfg = {
        let mut cfg = base_config(free_port().await);
        cfg.auth = Some(Auth {
            username: "alice".into(),
            password: "s3cret".into(),
        });
        cfg
    };
    let (running, proxy, _stats) = start_proxy(&cfg).await;

    // 只提供「无认证」，服务端要求口令认证 → 0xFF
    let mut stream = TcpStream::connect(proxy).await.unwrap();
    stream.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut reply = [0u8; 2];
    stream.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply, [0x05, 0xFF]);
    running.shutdown().await;
}

#[tokio::test]
async fn socks5_rejects_udp_associate() {
    let cfg = base_config(free_port().await);
    let (running, proxy, _stats) = start_proxy(&cfg).await;

    let mut stream = TcpStream::connect(proxy).await.unwrap();
    stream.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut selected = [0u8; 2];
    stream.read_exact(&mut selected).await.unwrap();

    // CMD = 0x03 (UDP ASSOCIATE)
    let mut request = vec![0x05, 0x03, 0x00, 0x01, 127, 0, 0, 1];
    request.extend_from_slice(&1080u16.to_be_bytes());
    stream.write_all(&request).await.unwrap();

    let mut reply = [0u8; 4];
    stream.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply[1], 0x07, "应返回 command not supported");
    running.shutdown().await;
}

#[tokio::test]
async fn socks5_reports_refused_target() {
    let dead_port = free_port().await;
    let cfg = base_config(free_port().await);
    let (running, proxy, _stats) = start_proxy(&cfg).await;

    let target = SocketAddr::new(IpAddr::V6(LOCAL_V6), dead_port);
    let (_stream, code, _) = socks5_handshake(proxy, None, target).await.unwrap();
    assert_eq!(code, 0x05, "连接被拒应回 0x05");
    running.shutdown().await;
}

// ---------------------------------------------------------------- HTTP

#[tokio::test]
async fn http_connect_tunnel_relays_traffic() {
    let (echo, peers) = spawn_echo().await;
    let cfg = base_config(free_port().await);
    let (running, proxy, stats) = start_proxy(&cfg).await;

    let mut stream = TcpStream::connect(proxy).await.unwrap();
    stream
        .write_all(
            format!(
                "CONNECT [::1]:{} HTTP/1.1\r\nHost: [::1]:{}\r\n\r\n",
                echo.port(),
                echo.port()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let head = read_head(&mut stream).await.unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");

    stream.write_all(b"tunnel-data").await.unwrap();
    let mut buf = [0u8; 11];
    stream.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"tunnel-data");
    assert_eq!(peers.lock().unwrap().as_slice(), [IpAddr::V6(LOCAL_V6)]);

    drop(stream);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(stats.snapshot().established, 1);
    running.shutdown().await;
}

#[tokio::test]
async fn http_connect_returns_502_for_dead_target() {
    let dead_port = free_port().await;
    let cfg = base_config(free_port().await);
    let (running, proxy, _stats) = start_proxy(&cfg).await;

    let mut stream = TcpStream::connect(proxy).await.unwrap();
    stream
        .write_all(format!("CONNECT [::1]:{dead_port} HTTP/1.1\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let response = String::from_utf8_lossy(&read_available(&mut stream).await).into_owned();
    assert!(response.starts_with("HTTP/1.1 502"), "{response}");
    running.shutdown().await;
}

#[tokio::test]
async fn http_forwards_absolute_uri_and_reuses_upstream() {
    let origin = spawn_origin().await;
    let cfg = base_config(free_port().await);
    let (running, proxy, stats) = start_proxy(&cfg).await;

    let mut stream = TcpStream::connect(proxy).await.unwrap();
    let request = format!(
        "GET http://[::1]:{}/hello HTTP/1.1\r\nHost: [::1]:{}\r\nProxy-Connection: keep-alive\r\n\r\n",
        origin.addr.port(),
        origin.addr.port()
    );
    stream.write_all(request.as_bytes()).await.unwrap();

    let head = read_head(&mut stream).await.unwrap();
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert!(head.contains("Content-Length: 5"), "{head}");
    let mut body = [0u8; 5];
    stream.read_exact(&mut body).await.unwrap();
    assert_eq!(&body, b"hello");

    // 同一客户端连接上的第二个请求应复用同一条上游连接
    stream.write_all(request.as_bytes()).await.unwrap();
    let head = read_head(&mut stream).await.unwrap();
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    let mut body = [0u8; 5];
    stream.read_exact(&mut body).await.unwrap();
    assert_eq!(&body, b"hello");

    let logged = origin.requests.lock().unwrap().clone();
    assert_eq!(logged.len(), 2, "{logged:?}");
    assert!(
        logged[0].starts_with("GET /hello HTTP/1.1"),
        "请求行必须改写为 origin-form: {logged:?}"
    );
    assert!(logged[0].contains(&format!("Host: [::1]:{}", origin.addr.port())));
    assert_eq!(
        origin.connections.load(Ordering::SeqCst),
        1,
        "keep-alive 应复用上游连接"
    );
    assert_eq!(stats.snapshot().established, 1);

    drop(stream);
    running.shutdown().await;
}

#[tokio::test]
async fn http_strips_hop_by_hop_headers() {
    let origin = spawn_origin().await;
    let mut cfg = base_config(free_port().await);
    cfg.auth = Some(Auth {
        username: "u".into(),
        password: "p".into(),
    });
    let (running, proxy, _stats) = start_proxy(&cfg).await;

    let mut stream = TcpStream::connect(proxy).await.unwrap();
    // base64("u:p") = dTpw
    let request = format!(
        "GET http://[::1]:{}/echo-headers HTTP/1.1\r\nHost: [::1]:{}\r\nProxy-Authorization: Basic dTpw\r\nProxy-Connection: keep-alive\r\nConnection: X-Remove\r\nX-Remove: secret\r\nX-Keep: yes\r\n\r\n",
        origin.addr.port(),
        origin.addr.port()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let response = String::from_utf8_lossy(&read_available(&mut stream).await).into_owned();

    assert!(response.contains("HTTP/1.1 200 OK"), "{response}");
    let echoed = response.split("\r\n\r\n").nth(1).unwrap_or_default();
    assert!(echoed.contains("X-Keep: yes"), "普通头应转发: {echoed}");
    assert!(
        !echoed.to_ascii_lowercase().contains("proxy-authorization"),
        "认证头不得泄露给源站: {echoed}"
    );
    assert!(
        !echoed.to_ascii_lowercase().contains("proxy-connection"),
        "逐跳头不得转发: {echoed}"
    );
    assert!(
        !echoed.to_ascii_lowercase().contains("x-remove"),
        "Connection 点名的头不得转发: {echoed}"
    );
    drop(stream);
    running.shutdown().await;
}

#[tokio::test]
async fn http_passes_through_chunked_response() {
    let origin = spawn_origin().await;
    let cfg = base_config(free_port().await);
    let (running, proxy, stats) = start_proxy(&cfg).await;

    let mut stream = TcpStream::connect(proxy).await.unwrap();
    stream
        .write_all(
            format!(
                "GET http://[::1]:{}/chunked HTTP/1.1\r\nHost: [::1]:{}\r\n\r\n",
                origin.addr.port(),
                origin.addr.port()
            )
            .as_bytes(),
        )
        .await
        .unwrap();

    let response = String::from_utf8_lossy(&read_available(&mut stream).await).into_owned();
    assert!(
        response.contains("Transfer-Encoding: chunked"),
        "{response}"
    );
    assert!(
        response.ends_with("5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"),
        "chunked 帧必须原样透传: {response:?}"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(stats.snapshot().bytes_down, 11, "只统计有效载荷");
    drop(stream);
    running.shutdown().await;
}

#[tokio::test]
async fn http_requires_proxy_authentication() {
    let origin = spawn_origin().await;
    let mut cfg = base_config(free_port().await);
    cfg.auth = Some(Auth {
        username: "u".into(),
        password: "p".into(),
    });
    let (running, proxy, stats) = start_proxy(&cfg).await;

    let mut stream = TcpStream::connect(proxy).await.unwrap();
    stream
        .write_all(
            format!(
                "GET http://[::1]:{}/hello HTTP/1.1\r\nHost: [::1]:{}\r\n\r\n",
                origin.addr.port(),
                origin.addr.port()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let response = String::from_utf8_lossy(&read_available(&mut stream).await).into_owned();
    assert!(
        response.starts_with("HTTP/1.1 407 Proxy Authentication Required"),
        "{response}"
    );
    assert!(response.contains("Proxy-Authenticate: Basic"), "{response}");
    assert!(
        origin.requests.lock().unwrap().is_empty(),
        "未认证不得触达源站"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(stats.snapshot().auth_failed, 1);
    running.shutdown().await;
}

#[tokio::test]
async fn http_rejects_relative_request_without_host() {
    let cfg = base_config(free_port().await);
    let (running, proxy, _stats) = start_proxy(&cfg).await;

    let mut stream = TcpStream::connect(proxy).await.unwrap();
    stream
        .write_all(b"GET /only-path HTTP/1.1\r\n\r\n")
        .await
        .unwrap();
    let response = String::from_utf8_lossy(&read_available(&mut stream).await).into_owned();
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    running.shutdown().await;
}

#[tokio::test]
async fn http_honours_upstream_connection_close() {
    let origin = spawn_origin().await;
    let cfg = base_config(free_port().await);
    let (running, proxy, _stats) = start_proxy(&cfg).await;

    let mut stream = TcpStream::connect(proxy).await.unwrap();
    stream
        .write_all(
            format!(
                "GET http://[::1]:{}/close HTTP/1.1\r\nHost: [::1]:{}\r\n\r\n",
                origin.addr.port(),
                origin.addr.port()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let response = String::from_utf8_lossy(&read_available(&mut stream).await).into_owned();
    assert!(response.contains("Connection: close"), "{response}");
    assert!(response.ends_with("ok"), "{response}");

    // 上游要求关闭时，代理也应关闭客户端连接
    let mut buf = [0u8; 1];
    let n = stream.read(&mut buf).await.unwrap_or(0);
    assert_eq!(n, 0, "客户端连接应已关闭");
    running.shutdown().await;
}

// ---------------------------------------------------------------- 端口与协议策略

#[tokio::test]
async fn single_port_serves_socks5_and_http() {
    let (echo, _peers) = spawn_echo().await;
    let origin = spawn_origin().await;
    let cfg = base_config(free_port().await);
    let (running, proxy, stats) = start_proxy(&cfg).await;

    // 同一个监听端口，先按 SOCKS5 用一次
    let (mut socks, code, _) = socks5_handshake(proxy, None, echo).await.unwrap();
    assert_eq!(code, 0x00);
    socks.write_all(b"abc").await.unwrap();
    let mut buf = [0u8; 3];
    socks.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"abc");

    // 再按 HTTP 用一次
    let mut http = TcpStream::connect(proxy).await.unwrap();
    http.write_all(
        format!(
            "GET http://[::1]:{}/hello HTTP/1.1\r\nHost: [::1]:{}\r\nConnection: close\r\n\r\n",
            origin.addr.port(),
            origin.addr.port()
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let response = String::from_utf8_lossy(&read_available(&mut http).await).into_owned();
    assert!(response.ends_with("hello"), "{response}");

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(stats.snapshot().accepted, 2);
    drop(socks);
    drop(http);
    running.shutdown().await;
}

#[tokio::test]
async fn disabled_protocol_is_refused() {
    let origin = spawn_origin().await;
    let mut cfg = base_config(free_port().await);
    cfg.protocols.http = false;
    let (running, proxy, stats) = start_proxy(&cfg).await;

    let mut stream = TcpStream::connect(proxy).await.unwrap();
    stream
        .write_all(
            format!(
                "GET http://[::1]:{}/hello HTTP/1.1\r\n\r\n",
                origin.addr.port()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let response = read_available(&mut stream).await;
    assert!(response.is_empty(), "HTTP 已关闭，连接应被直接断开");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(stats.snapshot().failed, 1);
    running.shutdown().await;
}

#[tokio::test]
async fn unknown_protocol_is_dropped() {
    let cfg = base_config(free_port().await);
    let (running, proxy, _stats) = start_proxy(&cfg).await;

    let mut stream = TcpStream::connect(proxy).await.unwrap();
    // 直接对代理端口发 TLS ClientHello 的首字节
    stream.write_all(&[0x16, 0x03, 0x01, 0x00]).await.unwrap();
    assert!(read_available(&mut stream).await.is_empty());
    running.shutdown().await;
}

#[tokio::test]
async fn max_connections_limit_is_enforced() {
    let (echo, _peers) = spawn_echo().await;
    let mut cfg = base_config(free_port().await);
    cfg.limits.max_connections = 1;
    let (running, proxy, stats) = start_proxy(&cfg).await;

    let (first, code, _) = socks5_handshake(proxy, None, echo).await.unwrap();
    assert_eq!(code, 0x00);

    let mut second = TcpStream::connect(proxy).await.unwrap();
    second.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    assert!(
        read_available(&mut second).await.is_empty(),
        "超出上限的连接应被拒绝"
    );
    assert_eq!(stats.snapshot().rejected, 1);
    drop(first);
    drop(second);
    running.shutdown().await;
}

#[tokio::test]
async fn plan_derives_egress_from_prefix_and_port() {
    let port = free_port().await;
    let cfg = base_config(port);
    let map = server::plan(&cfg).unwrap();
    assert_eq!(
        map,
        vec![(port, LOCAL_V6)],
        "::1/128 只含一个地址，应派生出 ::1"
    );

    // 真正用派生结果启动，并确认出站源地址就是它
    let (echo, peers) = spawn_echo().await;
    let stats = Arc::new(Stats::default());
    let running = server::start(&cfg, &map, Arc::clone(&stats)).await.unwrap();
    let proxy = running.addrs()[0];
    assert_eq!(proxy.port(), port);

    let (mut stream, code, bound) = socks5_handshake(proxy, None, echo).await.unwrap();
    assert_eq!(code, 0x00);
    assert_eq!(bound.unwrap().ip(), IpAddr::V6(LOCAL_V6));
    stream.write_all(b"x").await.unwrap();
    let mut buf = [0u8; 1];
    stream.read_exact(&mut buf).await.unwrap();
    assert_eq!(peers.lock().unwrap().as_slice(), [IpAddr::V6(LOCAL_V6)]);
    drop(stream);
    running.shutdown().await;
}

#[tokio::test]
async fn shutdown_stops_accepting() {
    let cfg = base_config(free_port().await);
    let (running, proxy, _stats) = start_proxy(&cfg).await;
    let stream = TcpStream::connect(proxy).await.unwrap();
    drop(stream);
    running.shutdown().await;

    // 端口已释放：要么连接被拒，要么连上后立即 EOF
    match TcpStream::connect(proxy).await {
        Err(_) => {}
        Ok(mut stream) => {
            let mut buf = [0u8; 1];
            assert_eq!(stream.read(&mut buf).await.unwrap_or(0), 0);
        }
    }
}

#[tokio::test]
async fn shutdown_waits_for_active_connections() {
    let cfg = base_config(free_port().await);
    let (running, proxy, stats) = start_proxy(&cfg).await;
    let client = TcpStream::connect(proxy).await.unwrap();

    tokio::time::timeout(Duration::from_secs(1), async {
        while stats.snapshot().active == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let mut shutdown = tokio::spawn(async move {
        running.shutdown().await;
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut shutdown)
            .await
            .is_err(),
        "活跃连接存在时，shutdown 不应提前返回"
    );

    drop(client);
    tokio::time::timeout(Duration::from_secs(1), shutdown)
        .await
        .expect("客户端关闭后 shutdown 应及时完成")
        .unwrap();
}

#[tokio::test]
async fn start_fails_when_all_ports_busy() {
    let port = free_port().await;
    let blocker = TcpListener::bind(SocketAddr::new(IpAddr::V6(LOCAL_V6), port))
        .await
        .unwrap();
    let cfg = base_config(port);
    let map = vec![(port, LOCAL_V6)];
    let err = server::start(&cfg, &map, Arc::new(Stats::default()))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("监听失败"), "{err}");
    drop(blocker);
}
