//! HTTP 代理：`CONNECT` 隧道 + 明文请求转发（含 keep-alive、chunked、101 升级）。

use std::io;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter,
};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tracing::debug;

use crate::outbound::Target;
use crate::relay;
use crate::server::PortCtx;

const MAX_LINE: usize = 8 * 1024;
const MAX_HEADERS: usize = 128;
const BUF_CAPACITY: usize = 16 * 1024;
/// keep-alive 空闲等待上限（配置未设置空闲超时时使用）。
const MAX_KEEPALIVE_IDLE: Duration = Duration::from_secs(3600);

type Reader = BufReader<OwnedReadHalf>;
type Writer = BufWriter<OwnedWriteHalf>;

/// 处理一条 HTTP 代理连接。
pub async fn serve(client: TcpStream, ctx: Arc<PortCtx>) -> io::Result<()> {
    let (client_read, client_write) = client.into_split();
    let mut reader = BufReader::with_capacity(BUF_CAPACITY, client_read);
    let mut writer = BufWriter::with_capacity(BUF_CAPACITY, client_write);

    match pipeline(&mut reader, &mut writer, &ctx).await {
        Ok(Outcome::Done) => Ok(()),
        Ok(Outcome::Tunnel {
            reader: upstream_reader,
            writer: upstream_writer,
        }) => {
            let (_transfer, result) = relay::relay(
                reader,
                writer,
                upstream_reader,
                upstream_writer,
                ctx.idle_timeout,
                Some(Arc::clone(&ctx.stats)),
            )
            .await;
            result
        }
        Err(err) => Err(err),
    }
}

/// 请求处理结束后的走向。
enum Outcome {
    /// 连接已处理完毕。
    Done,
    /// 转为透明隧道（CONNECT 或 101 升级），由调用方接管双向中继。
    Tunnel { reader: Reader, writer: Writer },
}

/// 依次处理同一连接上的多个请求（HTTP/1.1 keep-alive）。
async fn pipeline(reader: &mut Reader, writer: &mut Writer, ctx: &PortCtx) -> io::Result<Outcome> {
    let mut upstream: Option<(String, Reader, Writer)> = None;
    let mut first = true;

    loop {
        let wait = if first {
            ctx.handshake_timeout
        } else {
            ctx.idle_timeout.unwrap_or(MAX_KEEPALIVE_IDLE)
        };
        let head = match tokio::time::timeout(wait, read_head(reader)).await {
            Ok(Ok(Some(head))) => head,
            // 客户端正常关闭连接
            Ok(Ok(None)) => return Ok(Outcome::Done),
            Ok(Err(err)) => {
                let _ = respond(writer, 400, "Bad Request", "请求格式错误").await;
                return Err(err);
            }
            Err(_) if first => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "等待 HTTP 请求超时",
                ))
            }
            Err(_) => return Ok(Outcome::Done),
        };
        first = false;

        let request = match RequestLine::parse(&head.first) {
            Ok(request) => request,
            Err(err) => {
                let _ = respond(writer, 400, "Bad Request", "无法解析请求行").await;
                return Err(err);
            }
        };

        if let Some(credentials) = &ctx.auth {
            let ok = head
                .get("proxy-authorization")
                .map(|value| credentials.verify_basic(value))
                .unwrap_or(false);
            if !ok {
                ctx.stats.auth_failed.fetch_add(1, Ordering::Relaxed);
                let _ = respond_with(
                    writer,
                    407,
                    "Proxy Authentication Required",
                    &["Proxy-Authenticate: Basic realm=\"v6port\""],
                    "需要代理认证",
                )
                .await;
                return Ok(Outcome::Done);
            }
        }

        if request.method.eq_ignore_ascii_case("CONNECT") {
            drop(upstream); // CONNECT 之后不再复用旧连接
            let Some((host, port)) = split_host_port(&request.target, 443) else {
                let _ = respond(writer, 400, "Bad Request", "CONNECT 目标格式错误").await;
                return Err(invalid(format!("非法 CONNECT 目标: {}", request.target)));
            };
            let target = Target::new(host, port);
            let upstream_stream = match ctx.connector.connect(&target).await {
                Ok(stream) => stream,
                Err(err) => {
                    let _ =
                        respond(writer, 502, "Bad Gateway", &format!("无法连接目标: {err}")).await;
                    return Err(err);
                }
            };
            ctx.stats.established.fetch_add(1, Ordering::Relaxed);
            writer
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await?;
            writer.flush().await?;
            debug!(
                port = ctx.port,
                egress = %ctx.egress_label(),
                target = %target,
                "HTTP CONNECT 隧道建立"
            );
            let (up_read, up_write) = upstream_stream.into_split();
            return Ok(Outcome::Tunnel {
                reader: BufReader::with_capacity(BUF_CAPACITY, up_read),
                writer: BufWriter::with_capacity(BUF_CAPACITY, up_write),
            });
        }

        let route = match Route::resolve(&request, &head) {
            Ok(route) => route,
            Err(err) => {
                let _ = respond(
                    writer,
                    400,
                    "Bad Request",
                    "代理请求需要绝对 URI 或 Host 头",
                )
                .await;
                return Err(err);
            }
        };

        let request_framing = match framing_for_request(&head) {
            Ok(framing) => framing,
            Err(err) => {
                let _ = respond(writer, 400, "Bad Request", "无法确定请求体长度").await;
                return Err(err);
            }
        };

        let (mut up_reader, mut up_writer) = match upstream.take() {
            Some((key, up_reader, up_writer)) if key == route.key => (up_reader, up_writer),
            _ => {
                let target = Target::new(route.host.clone(), route.port);
                match ctx.connector.connect(&target).await {
                    Ok(stream) => {
                        ctx.stats.established.fetch_add(1, Ordering::Relaxed);
                        debug!(
                            port = ctx.port,
                            egress = %ctx.egress_label(),
                            target = %target,
                            method = %request.method,
                            "HTTP 请求转发"
                        );
                        let (up_read, up_write) = stream.into_split();
                        (
                            BufReader::with_capacity(BUF_CAPACITY, up_read),
                            BufWriter::with_capacity(BUF_CAPACITY, up_write),
                        )
                    }
                    Err(err) => {
                        let _ =
                            respond(writer, 502, "Bad Gateway", &format!("无法连接目标: {err}"))
                                .await;
                        return Err(err);
                    }
                }
            }
        };

        // 转发请求
        let upgrade = head.get("upgrade").map(str::to_string);
        let mut out = String::with_capacity(256);
        out.push_str(&format!("{} {} HTTP/1.1\r\n", request.method, route.path));
        for (name, value) in &head.headers {
            if name.eq_ignore_ascii_case("host") || !should_forward_header(&head, name) {
                continue;
            }
            out.push_str(name);
            out.push_str(": ");
            out.push_str(value);
            out.push_str("\r\n");
        }
        // 代理请求的绝对 URI 才是路由依据；始终重建 Host，避免 URI 与 Host 不一致。
        out.push_str(&format!("Host: {}\r\n", route.host_header()));
        if let Some(upgrade) = &upgrade {
            out.push_str("Upgrade: ");
            out.push_str(upgrade);
            out.push_str("\r\n");
            out.push_str("Connection: upgrade\r\n");
        } else {
            out.push_str("Connection: keep-alive\r\n");
        }
        out.push_str("\r\n");
        up_writer.write_all(out.as_bytes()).await?;
        let body_up = copy_body(reader, &mut up_writer, request_framing).await?;
        ctx.stats.add_traffic(body_up, 0);
        up_writer.flush().await?;

        // 读取并转发响应
        let response = read_head(&mut up_reader)
            .await?
            .ok_or_else(|| eof("上游未返回响应"))?;
        let status = StatusLine::parse(&response.first)?;
        let response_framing = framing_for_response(&request.method, status.code, &response)?;

        let client_wants_close = wants_close(&head, request.version);
        let upstream_wants_close = wants_close(&response, status.version)
            || matches!(response_framing, Framing::Eof)
            || status.code == 101;
        let close_client = client_wants_close || upstream_wants_close;

        let response_upgrade = response.get("upgrade").map(str::to_string);
        let mut out = String::with_capacity(256);
        out.push_str(&format!("HTTP/1.1 {} {}\r\n", status.code, status.reason));
        for (name, value) in &response.headers {
            if !should_forward_header(&response, name) {
                continue;
            }
            out.push_str(name);
            out.push_str(": ");
            out.push_str(value);
            out.push_str("\r\n");
        }
        if status.code == 101 {
            if let Some(upgrade) = &response_upgrade {
                out.push_str("Upgrade: ");
                out.push_str(upgrade);
                out.push_str("\r\n");
            }
            out.push_str("Connection: upgrade\r\n");
        } else if close_client {
            out.push_str("Connection: close\r\n");
        } else {
            out.push_str("Connection: keep-alive\r\n");
        }
        out.push_str("\r\n");
        writer.write_all(out.as_bytes()).await?;
        writer.flush().await?;

        if status.code == 101 {
            debug!(port = ctx.port, "HTTP 协议升级，转为隧道");
            return Ok(Outcome::Tunnel {
                reader: up_reader,
                writer: up_writer,
            });
        }

        let body_down = copy_body(&mut up_reader, writer, response_framing).await?;
        ctx.stats.add_traffic(0, body_down);
        writer.flush().await?;

        if !upstream_wants_close {
            upstream = Some((route.key, up_reader, up_writer));
        }
        if close_client {
            return Ok(Outcome::Done);
        }
    }
}

/// 请求行。
#[derive(Debug, Clone, PartialEq, Eq)]
struct RequestLine {
    method: String,
    target: String,
    version: Version,
}

impl RequestLine {
    fn parse(line: &str) -> io::Result<Self> {
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or_default();
        let target = parts.next().unwrap_or_default();
        let version = parts.next().unwrap_or("HTTP/1.1");
        if method.is_empty() || target.is_empty() || parts.next().is_some() {
            return Err(invalid(format!("非法请求行: {line}")));
        }
        Ok(Self {
            method: method.to_string(),
            target: target.to_string(),
            version: Version::parse(version)?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Version {
    Http10,
    Http11,
}

impl Version {
    fn parse(raw: &str) -> io::Result<Self> {
        match raw.trim() {
            "HTTP/1.1" => Ok(Version::Http11),
            "HTTP/1.0" | "HTTP/0.9" => Ok(Version::Http10),
            other => Err(invalid(format!("不支持的 HTTP 版本: {other}"))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StatusLine {
    version: Version,
    code: u16,
    reason: String,
}

impl StatusLine {
    fn parse(line: &str) -> io::Result<Self> {
        let mut parts = line.splitn(3, ' ');
        let version = Version::parse(parts.next().unwrap_or_default())?;
        let code = parts
            .next()
            .and_then(|c| c.trim().parse::<u16>().ok())
            .ok_or_else(|| invalid(format!("非法状态行: {line}")))?;
        let reason = parts.next().unwrap_or("").trim().to_string();
        let reason = if reason.is_empty() {
            default_reason(code).to_string()
        } else {
            reason
        };
        Ok(Self {
            version,
            code,
            reason,
        })
    }
}

fn default_reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

/// 明文请求的转发目标。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Route {
    host: String,
    port: u16,
    path: String,
    key: String,
}

impl Route {
    fn new(host: String, port: u16, path: String) -> Self {
        let key = format!("{host}:{port}");
        Self {
            host,
            port,
            path,
            key,
        }
    }

    /// 绝对 URI（正规代理请求）优先，其次退化为 origin-form + Host 头。
    fn resolve(request: &RequestLine, head: &Head) -> io::Result<Self> {
        if let Some(route) = parse_absolute_uri(&request.target) {
            return Ok(route);
        }
        if request.target.starts_with('/') {
            let host_header = head
                .single_value("host")?
                .ok_or_else(|| invalid("origin-form 请求缺少 Host 头"))?;
            let (host, port) = split_host_port(host_header, 80)
                .ok_or_else(|| invalid(format!("非法 Host 头: {host_header}")))?;
            return Ok(Route::new(host, port, request.target.clone()));
        }
        Err(invalid(format!("无法解析请求目标: {}", request.target)))
    }

    fn host_header(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == 80 {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }
}

fn parse_absolute_uri(uri: &str) -> Option<Route> {
    let lower = uri.to_ascii_lowercase();
    // scheme 大小写不敏感，但 host/path 要保留原样，因此只用小写副本做前缀匹配
    let (rest, default_port) = match lower.strip_prefix("http://") {
        Some(rest) => (&uri[uri.len() - rest.len()..], 80u16),
        None => {
            let rest = lower.strip_prefix("https://")?;
            (&uri[uri.len() - rest.len()..], 443u16)
        }
    };

    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let authority = match authority.rsplit_once('@') {
        Some((_, host)) => host, // 丢弃 URI 里的 userinfo
        None => authority,
    };
    let (host, port) = split_host_port(authority, default_port)?;
    let path = if path.is_empty() { "/" } else { path };
    Some(Route::new(host, port, path.to_string()))
}

/// 解析 `host:port` / `[v6]:port` / `host`。
fn split_host_port(authority: &str, default_port: u16) -> Option<(String, u16)> {
    let authority = authority.trim();
    if authority.is_empty() {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        if host.is_empty() {
            return None;
        }
        let tail = &rest[end + 1..];
        let port = if tail.is_empty() {
            default_port
        } else {
            tail.strip_prefix(':')?.parse().ok()?
        };
        return Some((host.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() && !port.is_empty() => {
            Some((host.to_string(), port.parse().ok()?))
        }
        Some(_) => None,
        None => Some((authority.to_string(), default_port)),
    }
}

/// 逐跳头部，不应转发给下一跳。
fn is_hop_by_hop(name: &str) -> bool {
    const HOP_BY_HOP: [&str; 8] = [
        "connection",
        "proxy-connection",
        "keep-alive",
        "proxy-authorization",
        "proxy-authenticate",
        "te",
        "trailer",
        "upgrade",
    ];
    HOP_BY_HOP
        .iter()
        .any(|candidate| name.eq_ignore_ascii_case(candidate))
}

/// 除固定逐跳头外，`Connection` / `Proxy-Connection` 中点名的字段也不能透传。
fn should_forward_header(head: &Head, name: &str) -> bool {
    !is_hop_by_hop(name) && !head.connection_nominates(name)
}

fn wants_close(head: &Head, version: Version) -> bool {
    if head.contains_token("connection", "close")
        || head.contains_token("proxy-connection", "close")
    {
        return true;
    }
    version == Version::Http10
        && !(head.contains_token("connection", "keep-alive")
            || head.contains_token("proxy-connection", "keep-alive"))
}

/// 消息头（请求行/状态行 + 头字段）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Head {
    first: String,
    headers: Vec<(String, String)>,
}

impl Head {
    fn get(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn contains_token(&self, name: &str, token: &str) -> bool {
        self.headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .any(|(_, value)| {
                value
                    .split(',')
                    .any(|item| item.trim().eq_ignore_ascii_case(token))
            })
    }

    fn values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.headers
            .iter()
            .filter(move |(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn single_value(&self, name: &str) -> io::Result<Option<&str>> {
        let mut values = self
            .headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str());
        let first = values.next();
        if values.next().is_some() {
            return Err(invalid(format!("不允许重复 {name} 头")));
        }
        Ok(first)
    }

    fn connection_nominates(&self, name: &str) -> bool {
        self.values("connection")
            .chain(self.values("proxy-connection"))
            .flat_map(|value| value.split(','))
            .any(|token| token.trim().eq_ignore_ascii_case(name))
    }
}

/// 消息体长度的确定方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Framing {
    Empty,
    Length(u64),
    Chunked,
    /// 读到连接关闭为止。
    Eof,
}

fn framing_for_request(head: &Head) -> io::Result<Framing> {
    let transfer_codings = parse_transfer_codings(head)?;
    let content_length = parse_content_length(head)?;
    if transfer_codings.is_some() && content_length.is_some() {
        return Err(invalid(
            "请求不能同时包含 Transfer-Encoding 与 Content-Length",
        ));
    }
    if let Some(codings) = transfer_codings {
        if codings.last().is_some_and(|coding| coding == "chunked") {
            return Ok(Framing::Chunked);
        }
        return Err(invalid(
            "请求 Transfer-Encoding 的最后一种编码必须为 chunked",
        ));
    }
    if let Some(len) = content_length {
        return Ok(Framing::Length(len));
    }
    Ok(Framing::Empty)
}

fn framing_for_response(method: &str, code: u16, head: &Head) -> io::Result<Framing> {
    let transfer_codings = parse_transfer_codings(head)?;
    let content_length = parse_content_length(head)?;
    if transfer_codings.is_some() && content_length.is_some() {
        return Err(invalid(
            "响应不能同时包含 Transfer-Encoding 与 Content-Length",
        ));
    }
    if method.eq_ignore_ascii_case("HEAD")
        || code == 204
        || code == 304
        || (100..200).contains(&code)
    {
        return Ok(Framing::Empty);
    }
    if let Some(codings) = transfer_codings {
        return if codings.last().is_some_and(|coding| coding == "chunked") {
            Ok(Framing::Chunked)
        } else {
            // 非 chunked 的传输编码只能由连接关闭确定边界。
            Ok(Framing::Eof)
        };
    }
    if let Some(len) = content_length {
        return Ok(Framing::Length(len));
    }
    Ok(Framing::Eof)
}

fn parse_content_length(head: &Head) -> io::Result<Option<u64>> {
    if head.connection_nominates("content-length") {
        return Err(invalid("Connection 不能把 Content-Length 声明为逐跳字段"));
    }
    let values: Vec<&str> = head
        .values("content-length")
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .collect();
    if values.is_empty() {
        return Ok(None);
    }
    if values.len() != 1 {
        return Err(invalid("不允许重复 Content-Length"));
    }
    let raw = values[0];
    let len = raw
        .parse::<u64>()
        .map_err(|_| invalid(format!("非法 Content-Length: {raw}")))?;
    Ok(Some(len))
}

fn parse_transfer_codings(head: &Head) -> io::Result<Option<Vec<String>>> {
    if head.connection_nominates("transfer-encoding") {
        return Err(invalid(
            "Connection 不能把 Transfer-Encoding 声明为逐跳字段",
        ));
    }
    let mut codings = Vec::new();
    for raw in head.values("transfer-encoding") {
        for item in raw.split(',') {
            let coding = item
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            if coding.is_empty() {
                return Err(invalid("Transfer-Encoding 包含空编码"));
            }
            codings.push(coding);
        }
    }
    if codings.is_empty() {
        Ok(None)
    } else {
        Ok(Some(codings))
    }
}

async fn read_head<R: AsyncBufRead + Unpin>(reader: &mut R) -> io::Result<Option<Head>> {
    let first = loop {
        match read_line(reader).await? {
            None => return Ok(None),
            // 容忍请求之间的空行（RFC 9112 建议实现忽略）
            Some(line) if line.trim().is_empty() => continue,
            Some(line) => break line,
        }
    };

    let mut headers = Vec::new();
    loop {
        let line = read_line(reader)
            .await?
            .ok_or_else(|| eof("HTTP 头部未结束"))?;
        if line.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADERS {
            return Err(invalid("HTTP 头字段数量超限"));
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| invalid(format!("非法 HTTP 头: {line}")))?;
        if name.trim().is_empty() {
            return Err(invalid("HTTP 头名称为空"));
        }
        headers.push((name.trim().to_string(), value.trim().to_string()));
    }
    Ok(Some(Head { first, headers }))
}

/// 读一行（以 LF 结束，去掉尾部 CR）。返回 `None` 表示对端已关闭且无残留数据。
async fn read_line<R: AsyncBufRead + Unpin>(reader: &mut R) -> io::Result<Option<String>> {
    let mut line: Vec<u8> = Vec::new();
    loop {
        let (found, consumed) = {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                if line.is_empty() {
                    return Ok(None);
                }
                return Err(eof("HTTP 行未以 CRLF 结束"));
            }
            match available.iter().position(|byte| *byte == b'\n') {
                Some(idx) => {
                    line.extend_from_slice(&available[..idx]);
                    (true, idx + 1)
                }
                None => {
                    let len = available.len();
                    line.extend_from_slice(available);
                    (false, len)
                }
            }
        };
        reader.consume(consumed);
        if found {
            break;
        }
        if line.len() > MAX_LINE {
            return Err(invalid("HTTP 行过长"));
        }
    }
    while line.last() == Some(&b'\r') {
        line.pop();
    }
    Ok(Some(String::from_utf8_lossy(&line).into_owned()))
}

async fn copy_body<R, W>(reader: &mut R, writer: &mut W, framing: Framing) -> io::Result<u64>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    match framing {
        Framing::Empty | Framing::Length(0) => Ok(0),
        Framing::Length(len) => {
            let mut limited = (&mut *reader).take(len);
            let copied = tokio::io::copy(&mut limited, writer).await?;
            if copied < len {
                return Err(eof("消息体提前结束"));
            }
            Ok(copied)
        }
        Framing::Chunked => copy_chunked(reader, writer).await,
        Framing::Eof => tokio::io::copy(reader, writer).await,
    }
}

/// 原样透传 chunked 编码（保留 chunk 扩展与 trailer）。
async fn copy_chunked<R, W>(reader: &mut R, writer: &mut W) -> io::Result<u64>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut total = 0u64;
    loop {
        let header = read_line(reader)
            .await?
            .ok_or_else(|| eof("chunk 头缺失"))?;
        let size_token = header.split(';').next().unwrap_or("").trim();
        let size = u64::from_str_radix(size_token, 16)
            .map_err(|_| invalid(format!("非法 chunk 长度: {header}")))?;
        writer.write_all(header.as_bytes()).await?;
        writer.write_all(b"\r\n").await?;

        if size == 0 {
            loop {
                let trailer = read_line(reader)
                    .await?
                    .ok_or_else(|| eof("chunked trailer 未结束"))?;
                writer.write_all(trailer.as_bytes()).await?;
                writer.write_all(b"\r\n").await?;
                if trailer.is_empty() {
                    break;
                }
            }
            writer.flush().await?;
            return Ok(total);
        }

        let mut limited = (&mut *reader).take(size);
        let copied = tokio::io::copy(&mut limited, writer).await?;
        if copied < size {
            return Err(eof("chunk 数据提前结束"));
        }
        total += copied;

        let crlf = read_line(reader)
            .await?
            .ok_or_else(|| eof("chunk 结尾缺失"))?;
        if !crlf.is_empty() {
            return Err(invalid("chunk 结尾缺少 CRLF"));
        }
        writer.write_all(b"\r\n").await?;
    }
}

async fn respond<W: AsyncWrite + Unpin>(
    writer: &mut W,
    code: u16,
    reason: &str,
    body: &str,
) -> io::Result<()> {
    respond_with(writer, code, reason, &[], body).await
}

async fn respond_with<W: AsyncWrite + Unpin>(
    writer: &mut W,
    code: u16,
    reason: &str,
    extra_headers: &[&str],
    body: &str,
) -> io::Result<()> {
    let mut response = format!("HTTP/1.1 {code} {reason}\r\n");
    for header in extra_headers {
        response.push_str(header);
        response.push_str("\r\n");
    }
    response.push_str(&format!(
        "Content-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    writer.write_all(response.as_bytes()).await?;
    writer.flush().await
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn eof(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_head(first: &str, headers: &[(&str, &str)]) -> Head {
        Head {
            first: first.to_string(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    #[test]
    fn parses_request_line() {
        let line = RequestLine::parse("GET http://example.com/a?b=1 HTTP/1.1").unwrap();
        assert_eq!(line.method, "GET");
        assert_eq!(line.target, "http://example.com/a?b=1");
        assert_eq!(line.version, Version::Http11);

        assert_eq!(
            RequestLine::parse("CONNECT example.com:443 HTTP/1.0")
                .unwrap()
                .version,
            Version::Http10
        );
        assert!(RequestLine::parse("GET").is_err());
        assert!(RequestLine::parse("GET / HTTP/2.0").is_err());
    }

    #[test]
    fn parses_status_line() {
        let status = StatusLine::parse("HTTP/1.1 204 No Content").unwrap();
        assert_eq!(status.code, 204);
        assert_eq!(status.reason, "No Content");
        assert_eq!(StatusLine::parse("HTTP/1.1 200").unwrap().reason, "OK");
        assert!(StatusLine::parse("HTTP/1.1 abc").is_err());
    }

    #[test]
    fn parses_absolute_uri() {
        let route = parse_absolute_uri("http://example.com/path?q=1").unwrap();
        assert_eq!(route.host, "example.com");
        assert_eq!(route.port, 80);
        assert_eq!(route.path, "/path?q=1");

        let route = parse_absolute_uri("https://example.com:8443").unwrap();
        assert_eq!(route.port, 8443);
        assert_eq!(route.path, "/");

        let route = parse_absolute_uri("http://user:pw@example.com:81/x").unwrap();
        assert_eq!(route.host, "example.com");
        assert_eq!(route.port, 81);
        assert_eq!(route.path, "/x");

        let route = parse_absolute_uri("HTTP://Example.COM/Path").unwrap();
        assert_eq!(route.host, "Example.COM", "host 大小写保持原样");
        assert_eq!(route.path, "/Path");

        let route = parse_absolute_uri("http://[2a01:db8::1]:8080/y").unwrap();
        assert_eq!(route.host, "2a01:db8::1");
        assert_eq!(route.port, 8080);

        assert!(parse_absolute_uri("/relative").is_none());
        assert!(parse_absolute_uri("ftp://example.com").is_none());
    }

    #[test]
    fn splits_authority() {
        assert_eq!(
            split_host_port("example.com:8080", 80),
            Some(("example.com".into(), 8080))
        );
        assert_eq!(
            split_host_port("example.com", 80),
            Some(("example.com".into(), 80))
        );
        assert_eq!(split_host_port("[::1]:443", 80), Some(("::1".into(), 443)));
        assert_eq!(split_host_port("[::1]", 80), Some(("::1".into(), 80)));
        assert_eq!(split_host_port("example.com:abc", 80), None);
        assert_eq!(split_host_port("", 80), None);
    }

    #[test]
    fn route_falls_back_to_host_header() {
        let request = RequestLine::parse("GET /index.html HTTP/1.1").unwrap();
        let head = make_head("GET /index.html HTTP/1.1", &[("Host", "example.com:8080")]);
        let route = Route::resolve(&request, &head).unwrap();
        assert_eq!(route.key, "example.com:8080");
        assert_eq!(route.path, "/index.html");

        let head = make_head("GET /index.html HTTP/1.1", &[]);
        assert!(Route::resolve(&request, &head).is_err());

        let head = make_head(
            "GET /index.html HTTP/1.1",
            &[("Host", "one.example"), ("Host", "two.example")],
        );
        assert!(Route::resolve(&request, &head).is_err());
    }

    #[test]
    fn route_host_header_omits_default_port() {
        assert_eq!(
            Route::new("example.com".into(), 80, "/".into()).host_header(),
            "example.com"
        );
        assert_eq!(
            Route::new("example.com".into(), 8080, "/".into()).host_header(),
            "example.com:8080"
        );
        assert_eq!(
            Route::new("2a01:db8::1".into(), 8080, "/".into()).host_header(),
            "[2a01:db8::1]:8080"
        );
    }

    #[test]
    fn detects_hop_by_hop_headers() {
        assert!(is_hop_by_hop("Connection"));
        assert!(is_hop_by_hop("proxy-connection"));
        assert!(is_hop_by_hop("Proxy-Authorization"));
        assert!(is_hop_by_hop("TE"));
        assert!(is_hop_by_hop("Trailer"));
        assert!(is_hop_by_hop("Upgrade"));
        assert!(!is_hop_by_hop("Content-Length"));
        assert!(!is_hop_by_hop("Transfer-Encoding"));

        let head = make_head(
            "",
            &[
                ("Connection", "keep-alive, X-Remove"),
                ("X-Remove", "secret"),
                ("X-Keep", "public"),
            ],
        );
        assert!(!should_forward_header(&head, "X-Remove"));
        assert!(should_forward_header(&head, "X-Keep"));
    }

    #[test]
    fn decides_connection_close() {
        assert!(wants_close(
            &make_head("", &[("Connection", "close")]),
            Version::Http11
        ));
        assert!(!wants_close(&make_head("", &[]), Version::Http11));
        assert!(wants_close(&make_head("", &[]), Version::Http10));
        assert!(!wants_close(
            &make_head("", &[("Connection", "keep-alive")]),
            Version::Http10
        ));
        assert!(wants_close(
            &make_head("", &[("Connection", "keep-alive, close")]),
            Version::Http11
        ));
    }

    #[test]
    fn computes_framing() {
        assert_eq!(
            framing_for_request(&make_head("", &[("Content-Length", "12")])).unwrap(),
            Framing::Length(12)
        );
        assert_eq!(
            framing_for_request(&make_head("", &[("Transfer-Encoding", "chunked")])).unwrap(),
            Framing::Chunked
        );
        assert_eq!(
            framing_for_request(&make_head("", &[])).unwrap(),
            Framing::Empty
        );
        assert!(framing_for_request(&make_head("", &[("Content-Length", "x")])).is_err());
        assert!(framing_for_request(&make_head("", &[("Transfer-Encoding", "gzip")])).is_err());
        assert!(framing_for_request(&make_head(
            "",
            &[("Content-Length", "5"), ("Content-Length", "5")]
        ))
        .is_err());
        assert!(framing_for_request(&make_head("", &[("Content-Length", "5, 5")])).is_err());
        assert!(framing_for_request(&make_head(
            "",
            &[("Transfer-Encoding", "chunked"), ("Content-Length", "5"),]
        ))
        .is_err());
        assert!(framing_for_request(&make_head(
            "",
            &[
                ("Connection", "transfer-encoding"),
                ("Transfer-Encoding", "chunked"),
            ]
        ))
        .is_err());
        assert_eq!(
            framing_for_request(&make_head("", &[("Transfer-Encoding", "gzip, chunked")])).unwrap(),
            Framing::Chunked
        );

        assert_eq!(
            framing_for_response("GET", 200, &make_head("", &[])).unwrap(),
            Framing::Eof
        );
        assert_eq!(
            framing_for_response("HEAD", 200, &make_head("", &[("Content-Length", "99")])).unwrap(),
            Framing::Empty
        );
        assert_eq!(
            framing_for_response("GET", 304, &make_head("", &[])).unwrap(),
            Framing::Empty
        );
        assert_eq!(
            framing_for_response("GET", 200, &make_head("", &[("Content-Length", "5")])).unwrap(),
            Framing::Length(5)
        );
        assert!(framing_for_response(
            "GET",
            200,
            &make_head(
                "",
                &[("Transfer-Encoding", "chunked"), ("Content-Length", "5"),],
            ),
        )
        .is_err());
    }

    #[tokio::test]
    async fn reads_head_and_tolerates_leading_blank_lines() {
        let raw = b"\r\nGET /x HTTP/1.1\r\nHost: example.com\r\nX-A: 1\r\n\r\nbody".to_vec();
        let mut reader = BufReader::new(std::io::Cursor::new(raw));
        let parsed = read_head(&mut reader).await.unwrap().unwrap();
        assert_eq!(parsed.first, "GET /x HTTP/1.1");
        assert_eq!(parsed.get("host"), Some("example.com"));
        assert_eq!(parsed.get("X-A"), Some("1"));

        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).await.unwrap();
        assert_eq!(rest, b"body", "头之后的数据必须完整保留");
    }

    #[tokio::test]
    async fn read_head_returns_none_on_clean_eof() {
        let mut reader = BufReader::new(std::io::Cursor::new(Vec::new()));
        assert!(read_head(&mut reader).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn read_head_rejects_malformed_header() {
        let raw = b"GET / HTTP/1.1\r\nbadheader\r\n\r\n".to_vec();
        let mut reader = BufReader::new(std::io::Cursor::new(raw));
        assert!(read_head(&mut reader).await.is_err());
    }

    #[tokio::test]
    async fn copies_sized_body() {
        let mut reader = BufReader::new(std::io::Cursor::new(b"hello world".to_vec()));
        let mut out = Vec::new();
        let copied = copy_body(&mut reader, &mut out, Framing::Length(5))
            .await
            .unwrap();
        assert_eq!(copied, 5);
        assert_eq!(out, b"hello");
    }

    #[tokio::test]
    async fn sized_body_detects_truncation() {
        let mut reader = BufReader::new(std::io::Cursor::new(b"hi".to_vec()));
        let mut out = Vec::new();
        let err = copy_body(&mut reader, &mut out, Framing::Length(10))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[tokio::test]
    async fn copies_chunked_body_verbatim() {
        let raw = b"5\r\nhello\r\n3;ext=1\r\nabc\r\n0\r\nX-Trailer: t\r\n\r\n".to_vec();
        let mut reader = BufReader::new(std::io::Cursor::new(raw.clone()));
        let mut out = Vec::new();
        let copied = copy_body(&mut reader, &mut out, Framing::Chunked)
            .await
            .unwrap();
        assert_eq!(copied, 8, "只统计有效载荷字节");
        assert_eq!(
            String::from_utf8(out).unwrap(),
            String::from_utf8(raw).unwrap()
        );
    }

    #[tokio::test]
    async fn chunked_body_rejects_bad_size() {
        let mut reader = BufReader::new(std::io::Cursor::new(b"zz\r\n".to_vec()));
        let mut out = Vec::new();
        assert!(copy_body(&mut reader, &mut out, Framing::Chunked)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn writes_error_responses() {
        let mut out = Vec::new();
        respond_with(
            &mut out,
            407,
            "Proxy Authentication Required",
            &["Proxy-Authenticate: Basic realm=\"v6port\""],
            "需要代理认证",
        )
        .await
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 407 Proxy Authentication Required\r\n"));
        assert!(text.contains("Proxy-Authenticate: Basic realm=\"v6port\"\r\n"));
        assert!(text.contains("Connection: close\r\n"));
    }
}
