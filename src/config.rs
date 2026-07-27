//! 配置模型：TOML 文件 + 命令行覆盖。

use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::addr::{Derivation, Ipv6Prefix, Strategy};

/// 示例配置，`v6port init` 会把它写入磁盘。
pub const EXAMPLE_CONFIG: &str = include_str!("../config.example.toml");

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// 接受客户端连接的本地地址。`0.0.0.0` 同时可用 IPv4 访问，`::` 为双栈。
    pub listen: IpAddr,
    /// VPS 上可用的 IPv6 前缀，例如 `2a01:db8:1234:5678::/64`。
    pub prefix: Option<Ipv6Prefix>,
    /// 监听端口段（含两端）。
    pub port_start: u16,
    pub port_end: u16,
    /// 端口 → IPv6 的派生策略。
    pub strategy: Strategy,
    /// `sequential` / `port` 策略的主机位偏移；`hash` 策略不使用。
    /// 不配置时：`sequential` 为 1（跳过 `::` 任播地址），`port` 为 0（地址与端口号一致）。
    pub offset: Option<u64>,
    /// `hash` 策略的盐值，换掉它就能整体轮换出口地址。
    pub seed: String,
    /// 日志级别，等价于 `RUST_LOG`。
    pub log_level: String,
    /// 统计信息打印间隔（秒），0 表示关闭。
    pub stats_interval_secs: u64,
    pub auth: Option<Auth>,
    pub protocols: Protocols,
    pub outbound: Outbound,
    pub limits: Limits,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            prefix: None,
            port_start: 20000,
            port_end: 20099,
            strategy: Strategy::default(),
            offset: None,
            seed: "v6port".to_string(),
            log_level: "info".to_string(),
            stats_interval_secs: 0,
            auth: None,
            protocols: Protocols::default(),
            outbound: Outbound::default(),
            limits: Limits::default(),
        }
    }
}

/// 代理认证凭据；不配置则为开放代理。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Auth {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Protocols {
    /// 是否在端口上响应 SOCKS5 握手。
    pub socks5: bool,
    /// 是否在端口上响应 HTTP 代理请求。
    pub http: bool,
}

impl Default for Protocols {
    fn default() -> Self {
        Self {
            socks5: true,
            http: true,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Outbound {
    /// 目标只有 A 记录时，是否允许走默认 IPv4 出口。
    pub ipv4_fallback: bool,
    /// IPv4 回退时绑定的源地址，留空则用系统默认路由。
    pub ipv4_bind: Option<Ipv4Addr>,
    /// 单次 TCP 连接超时（毫秒）。
    pub connect_timeout_ms: u64,
    /// 出站 socket 是否关闭 Nagle 算法。
    pub tcp_nodelay: bool,
    /// TCP keepalive 间隔（秒），0 表示不开启。
    pub tcp_keepalive_secs: u64,
    /// Linux: 绑定尚未配置到网卡的地址（IPV6_FREEBIND），配合 ndp 代理使用。
    pub freebind: bool,
}

impl Default for Outbound {
    fn default() -> Self {
        Self {
            ipv4_fallback: true,
            ipv4_bind: None,
            connect_timeout_ms: 10_000,
            tcp_nodelay: true,
            tcp_keepalive_secs: 60,
            freebind: true,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// 全局并发连接上限，0 表示不限制。
    pub max_connections: usize,
    /// 双向空闲多久后断开（秒），0 表示不限制。
    pub idle_timeout_secs: u64,
    /// 客户端握手（SOCKS5 协商 / HTTP 请求头）超时（秒）。
    pub handshake_timeout_secs: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_connections: 0,
            idle_timeout_secs: 600,
            handshake_timeout_secs: 15,
        }
    }
}

impl Config {
    /// 读取并解析 TOML 配置文件。
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("无法读取配置文件 {}", path.display()))?;
        let cfg: Config = toml::from_str(&raw)
            .with_context(|| format!("配置文件 {} 解析失败", path.display()))?;
        Ok(cfg)
    }

    /// 校验配置自洽性，返回派生参数。
    pub fn validate(&self) -> Result<Derivation> {
        let prefix = self
            .prefix
            .context("未配置 IPv6 前缀，请在配置文件写 prefix 或使用 --prefix")?;
        if self.port_start == 0 {
            bail!("port_start 不能为 0");
        }
        if self.port_start > self.port_end {
            bail!(
                "端口范围非法：port_start({}) > port_end({})",
                self.port_start,
                self.port_end
            );
        }
        if !self.protocols.socks5 && !self.protocols.http {
            bail!("protocols.socks5 与 protocols.http 至少要开启一个");
        }
        if let Some(auth) = &self.auth {
            if auth.username.is_empty() || auth.password.is_empty() {
                bail!("auth.username / auth.password 不能为空");
            }
        }
        if self.outbound.connect_timeout_ms == 0 {
            bail!("outbound.connect_timeout_ms 必须大于 0");
        }
        Ok(Derivation {
            prefix,
            strategy: self.strategy,
            port_start: self.port_start,
            port_end: self.port_end,
            offset: self.effective_offset(),
        })
    }

    /// 未显式配置 offset 时按策略选默认值。
    pub fn effective_offset(&self) -> u128 {
        match self.offset {
            Some(offset) => u128::from(offset),
            // port 策略的意义在于「地址里能直接读出端口」，因此默认不加偏移
            None if self.strategy == Strategy::Sequential => 1,
            None => 0,
        }
    }

    /// 端口数量。
    pub fn port_count(&self) -> u32 {
        if self.port_start > self.port_end {
            0
        } else {
            u32::from(self.port_end - self.port_start) + 1
        }
    }

    pub fn connect_timeout(&self) -> Duration {
        Duration::from_millis(self.outbound.connect_timeout_ms)
    }

    pub fn idle_timeout(&self) -> Option<Duration> {
        match self.limits.idle_timeout_secs {
            0 => None,
            secs => Some(Duration::from_secs(secs)),
        }
    }

    pub fn handshake_timeout(&self) -> Duration {
        match self.limits.handshake_timeout_secs {
            0 => Duration::from_secs(3600),
            secs => Duration::from_secs(secs),
        }
    }

    pub fn tcp_keepalive(&self) -> Option<Duration> {
        match self.outbound.tcp_keepalive_secs {
            0 => None,
            secs => Some(Duration::from_secs(secs)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offset_default_depends_on_strategy() {
        let mut cfg = Config::default();
        assert_eq!(cfg.effective_offset(), 1, "sequential 默认跳过 :: 任播地址");
        cfg.strategy = Strategy::Port;
        assert_eq!(cfg.effective_offset(), 0, "port 策略默认零偏移");
        cfg.strategy = Strategy::Hash;
        assert_eq!(cfg.effective_offset(), 0, "hash 策略不使用 offset");
        cfg.offset = Some(5);
        assert_eq!(cfg.effective_offset(), 5, "显式配置优先");
    }

    #[test]
    fn defaults_are_sane() {
        let cfg = Config::default();
        assert_eq!(cfg.port_count(), 100);
        assert!(cfg.protocols.socks5 && cfg.protocols.http);
        assert_eq!(cfg.connect_timeout(), Duration::from_secs(10));
        assert_eq!(cfg.idle_timeout(), Some(Duration::from_secs(600)));
        assert!(cfg.validate().is_err(), "缺少 prefix 必须报错");
    }

    #[test]
    fn parses_full_config() {
        let cfg: Config = toml::from_str(
            r#"
            listen = "::"
            prefix = "2a01:db8:1234:5678::/64"
            port_start = 30000
            port_end = 30009
            strategy = "hash"
            offset = 2
            seed = "abc"
            log_level = "debug"
            stats_interval_secs = 60

            [auth]
            username = "u"
            password = "p"

            [protocols]
            socks5 = true
            http = false

            [outbound]
            ipv4_fallback = false
            ipv4_bind = "10.0.0.5"
            connect_timeout_ms = 3000
            tcp_keepalive_secs = 0
            freebind = false

            [limits]
            max_connections = 1024
            idle_timeout_secs = 0
            "#,
        )
        .unwrap();

        assert_eq!(cfg.listen.to_string(), "::");
        assert_eq!(cfg.prefix.unwrap().to_string(), "2a01:db8:1234:5678::/64");
        assert_eq!(cfg.strategy, Strategy::Hash);
        assert_eq!(cfg.effective_offset(), 2);
        assert_eq!(cfg.port_count(), 10);
        assert!(!cfg.protocols.http);
        assert_eq!(cfg.outbound.ipv4_bind.unwrap().to_string(), "10.0.0.5");
        assert_eq!(cfg.tcp_keepalive(), None);
        assert_eq!(cfg.idle_timeout(), None);
        assert_eq!(cfg.limits.handshake_timeout_secs, 15, "未写的字段用默认值");
        cfg.validate().unwrap();
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let err = toml::from_str::<Config>("prefixx = \"2a01:db8::/64\"").unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
    }

    #[test]
    fn validation_catches_conflicts() {
        let base = r#"prefix = "2a01:db8::/64""#;

        let cfg: Config =
            toml::from_str(&format!("{base}\nport_start = 40000\nport_end = 30000")).unwrap();
        assert!(cfg.validate().is_err());

        let cfg: Config = toml::from_str(&format!(
            "{base}\n[protocols]\nsocks5 = false\nhttp = false"
        ))
        .unwrap();
        assert!(cfg.validate().is_err());

        let cfg: Config = toml::from_str(&format!(
            "{base}\n[auth]\nusername = \"u\"\npassword = \"\""
        ))
        .unwrap();
        assert!(cfg.validate().is_err());

        let cfg: Config =
            toml::from_str(&format!("{base}\n[outbound]\nconnect_timeout_ms = 0")).unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn example_config_is_valid() {
        let cfg: Config = toml::from_str(EXAMPLE_CONFIG).expect("示例配置必须能解析");
        cfg.validate().expect("示例配置必须通过校验");
    }
}
