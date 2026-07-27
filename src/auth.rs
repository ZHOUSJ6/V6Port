//! 代理认证：SOCKS5 用户名/口令子协商与 HTTP `Proxy-Authorization: Basic`。

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;

use crate::config::Auth;

/// 一组代理凭据。
#[derive(Debug, Clone)]
pub struct Credentials {
    username: Vec<u8>,
    password: Vec<u8>,
}

impl Credentials {
    pub fn new(username: impl Into<Vec<u8>>, password: impl Into<Vec<u8>>) -> Self {
        Self {
            username: username.into(),
            password: password.into(),
        }
    }

    /// 校验用户名与口令，使用固定时间比较避免逐字节计时侧信道。
    pub fn verify(&self, username: &[u8], password: &[u8]) -> bool {
        constant_time_eq(&self.username, username) & constant_time_eq(&self.password, password)
    }

    /// 校验 HTTP `Proxy-Authorization` 头的值。
    pub fn verify_basic(&self, header_value: &str) -> bool {
        match parse_basic(header_value) {
            Some((user, pass)) => self.verify(&user, &pass),
            None => false,
        }
    }
}

impl From<&Auth> for Credentials {
    fn from(auth: &Auth) -> Self {
        Credentials::new(auth.username.as_bytes(), auth.password.as_bytes())
    }
}

/// 解析 `Basic base64(user:pass)`，返回原始字节（口令可能含非 UTF-8）。
pub fn parse_basic(header_value: &str) -> Option<(Vec<u8>, Vec<u8>)> {
    let rest = header_value.trim();
    let (scheme, payload) = rest.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = BASE64.decode(payload.trim()).ok()?;
    let sep = decoded.iter().position(|b| *b == b':')?;
    Some((decoded[..sep].to_vec(), decoded[sep + 1..].to_vec()))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_exact_credentials() {
        let cred = Credentials::new("alice", "s3cret");
        assert!(cred.verify(b"alice", b"s3cret"));
        assert!(!cred.verify(b"alice", b"s3cre"));
        assert!(!cred.verify(b"alic", b"s3cret"));
        assert!(!cred.verify(b"", b""));
    }

    #[test]
    fn parses_basic_header() {
        // base64("alice:s3cret")
        let (u, p) = parse_basic("Basic YWxpY2U6czNjcmV0").unwrap();
        assert_eq!(u, b"alice");
        assert_eq!(p, b"s3cret");
        assert!(
            parse_basic("basic YWxpY2U6czNjcmV0").is_some(),
            "scheme 大小写不敏感"
        );
    }

    #[test]
    fn rejects_malformed_basic_header() {
        assert!(parse_basic("Bearer abc").is_none());
        assert!(parse_basic("Basic !!!!").is_none());
        assert!(parse_basic("Basic").is_none());
        // base64("nocolon")
        assert!(parse_basic("Basic bm9jb2xvbg==").is_none());
    }

    #[test]
    fn password_may_contain_colon() {
        let encoded = BASE64.encode("alice:a:b:c");
        let cred = Credentials::new("alice", "a:b:c");
        assert!(cred.verify_basic(&format!("Basic {encoded}")));
    }
}
