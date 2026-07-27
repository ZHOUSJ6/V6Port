//! SOCKS5 服务端（RFC 1928 / RFC 1929），支持 CONNECT 命令。

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tracing::debug;

use crate::outbound::Target;
use crate::relay;
use crate::server::PortCtx;

const VERSION: u8 = 0x05;
const AUTH_NONE: u8 = 0x00;
const AUTH_PASSWORD: u8 = 0x02;
const AUTH_UNACCEPTABLE: u8 = 0xFF;

const CMD_CONNECT: u8 = 0x01;

const ATYP_IPV4: u8 = 0x01;
const ATYP_DOMAIN: u8 = 0x03;
const ATYP_IPV6: u8 = 0x04;

const REP_SUCCESS: u8 = 0x00;
const REP_GENERAL_FAILURE: u8 = 0x01;
const REP_NOT_ALLOWED: u8 = 0x02;
const REP_NETWORK_UNREACHABLE: u8 = 0x03;
const REP_HOST_UNREACHABLE: u8 = 0x04;
const REP_CONNECTION_REFUSED: u8 = 0x05;
const REP_CMD_NOT_SUPPORTED: u8 = 0x07;
const REP_ATYP_NOT_SUPPORTED: u8 = 0x08;

/// 处理一条 SOCKS5 连接，直到中继结束。
pub async fn serve(mut client: TcpStream, ctx: Arc<PortCtx>) -> io::Result<()> {
    let handshake = tokio::time::timeout(ctx.handshake_timeout, negotiate(&mut client, &ctx));
    let target = match handshake.await {
        Ok(result) => result?,
        Err(_) => return Err(io::Error::new(io::ErrorKind::TimedOut, "SOCKS5 握手超时")),
    };
    let Some(target) = target else {
        return Ok(()); // 协商阶段已按协议回复过错误
    };

    let upstream = match ctx.connector.connect(&target).await {
        Ok(stream) => stream,
        Err(err) => {
            reply(&mut client, error_to_reply(&err), None).await?;
            return Err(err);
        }
    };

    ctx.stats.established.fetch_add(1, Ordering::Relaxed);
    let bound = upstream.local_addr().ok();
    reply(&mut client, REP_SUCCESS, bound).await?;
    debug!(
        port = ctx.port,
        egress = %ctx.egress_label(),
        target = %target,
        "SOCKS5 隧道建立"
    );

    let (_transfer, result) = relay::relay_streams(
        client,
        upstream,
        ctx.idle_timeout,
        Some(Arc::clone(&ctx.stats)),
    )
    .await;
    result
}

/// 完成方法协商 + 认证 + 请求解析。返回 `None` 表示已经回复了错误、无需继续。
async fn negotiate(client: &mut TcpStream, ctx: &PortCtx) -> io::Result<Option<Target>> {
    let mut head = [0u8; 2];
    client.read_exact(&mut head).await?;
    if head[0] != VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("不支持的 SOCKS 版本 0x{:02x}", head[0]),
        ));
    }
    let count = usize::from(head[1]);
    if count == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SOCKS5 方法列表为空",
        ));
    }
    let mut methods = vec![0u8; count];
    client.read_exact(&mut methods).await?;

    let required = if ctx.auth.is_some() {
        AUTH_PASSWORD
    } else {
        AUTH_NONE
    };
    if !methods.contains(&required) {
        client.write_all(&[VERSION, AUTH_UNACCEPTABLE]).await?;
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "客户端不支持所需的 SOCKS5 认证方式",
        ));
    }
    client.write_all(&[VERSION, required]).await?;

    if required == AUTH_PASSWORD && !authenticate(client, ctx).await? {
        ctx.stats.auth_failed.fetch_add(1, Ordering::Relaxed);
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "SOCKS5 认证失败",
        ));
    }

    let mut request = [0u8; 4];
    client.read_exact(&mut request).await?;
    if request[0] != VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SOCKS5 请求版本错误",
        ));
    }

    let target = match request[3] {
        ATYP_IPV4 => {
            let mut raw = [0u8; 4];
            client.read_exact(&mut raw).await?;
            let port = read_port(client).await?;
            Target::Addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(raw)), port))
        }
        ATYP_IPV6 => {
            let mut raw = [0u8; 16];
            client.read_exact(&mut raw).await?;
            let port = read_port(client).await?;
            Target::Addr(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(raw)), port))
        }
        ATYP_DOMAIN => {
            let mut len = [0u8; 1];
            client.read_exact(&mut len).await?;
            let mut raw = vec![0u8; usize::from(len[0])];
            client.read_exact(&mut raw).await?;
            let port = read_port(client).await?;
            let host = String::from_utf8(raw)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "域名不是合法 UTF-8"))?;
            Target::new(host, port)
        }
        other => {
            reply(client, REP_ATYP_NOT_SUPPORTED, None).await?;
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("不支持的地址类型 0x{other:02x}"),
            ));
        }
    };

    if request[1] != CMD_CONNECT {
        reply(client, REP_CMD_NOT_SUPPORTED, None).await?;
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("仅支持 CONNECT，收到命令 0x{:02x}", request[1]),
        ));
    }
    if target.port() == 0 {
        reply(client, REP_GENERAL_FAILURE, None).await?;
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "目标端口不能为 0",
        ));
    }

    Ok(Some(target))
}

/// RFC 1929 用户名/口令子协商。
async fn authenticate(client: &mut TcpStream, ctx: &PortCtx) -> io::Result<bool> {
    let mut head = [0u8; 2];
    client.read_exact(&mut head).await?;
    if head[0] != 0x01 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("不支持的认证子协议版本 0x{:02x}", head[0]),
        ));
    }
    let mut username = vec![0u8; usize::from(head[1])];
    client.read_exact(&mut username).await?;

    let mut plen = [0u8; 1];
    client.read_exact(&mut plen).await?;
    let mut password = vec![0u8; usize::from(plen[0])];
    client.read_exact(&mut password).await?;

    let ok = ctx
        .auth
        .as_ref()
        .map(|cred| cred.verify(&username, &password))
        .unwrap_or(true);
    client
        .write_all(&[0x01, if ok { 0x00 } else { 0x01 }])
        .await?;
    Ok(ok)
}

async fn read_port(client: &mut TcpStream) -> io::Result<u16> {
    let mut raw = [0u8; 2];
    client.read_exact(&mut raw).await?;
    Ok(u16::from_be_bytes(raw))
}

/// 回复客户端；`bound` 是出站 socket 的本地地址，客户端可据此确认实际出口 IP。
async fn reply(client: &mut TcpStream, code: u8, bound: Option<SocketAddr>) -> io::Result<()> {
    let mut buf = Vec::with_capacity(22);
    buf.extend_from_slice(&[VERSION, code, 0x00]);
    match bound {
        Some(SocketAddr::V4(addr)) => {
            buf.push(ATYP_IPV4);
            buf.extend_from_slice(&addr.ip().octets());
            buf.extend_from_slice(&addr.port().to_be_bytes());
        }
        Some(SocketAddr::V6(addr)) => {
            buf.push(ATYP_IPV6);
            buf.extend_from_slice(&addr.ip().octets());
            buf.extend_from_slice(&addr.port().to_be_bytes());
        }
        None => {
            buf.push(ATYP_IPV4);
            buf.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        }
    }
    client.write_all(&buf).await
}

fn error_to_reply(err: &io::Error) -> u8 {
    match err.kind() {
        io::ErrorKind::ConnectionRefused => REP_CONNECTION_REFUSED,
        io::ErrorKind::TimedOut | io::ErrorKind::NotFound => REP_HOST_UNREACHABLE,
        io::ErrorKind::PermissionDenied => REP_NOT_ALLOWED,
        io::ErrorKind::AddrNotAvailable | io::ErrorKind::AddrInUse => REP_NETWORK_UNREACHABLE,
        _ => REP_GENERAL_FAILURE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_io_errors_to_socks_codes() {
        let cases = [
            (io::ErrorKind::ConnectionRefused, REP_CONNECTION_REFUSED),
            (io::ErrorKind::TimedOut, REP_HOST_UNREACHABLE),
            (io::ErrorKind::NotFound, REP_HOST_UNREACHABLE),
            (io::ErrorKind::PermissionDenied, REP_NOT_ALLOWED),
            (io::ErrorKind::AddrNotAvailable, REP_NETWORK_UNREACHABLE),
            (io::ErrorKind::BrokenPipe, REP_GENERAL_FAILURE),
        ];
        for (kind, expected) in cases {
            assert_eq!(error_to_reply(&io::Error::new(kind, "x")), expected);
        }
    }
}
