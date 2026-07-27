//! IPv6 前缀解析，以及「监听端口 → 出口 IPv6」的确定性派生。
//!
//! V6Port 的核心约定：给定一个前缀（如 `2a01:db8:1234:5678::/64`）与一个监听端口，
//! 总能算出同一个 IPv6 地址；出站连接把它绑定为源地址，于是「一个端口 = 一个出口 IP」。

use std::collections::HashSet;
use std::fmt;
use std::net::Ipv6Addr;
use std::str::FromStr;

use anyhow::{bail, Context, Result};

/// 一个 IPv6 前缀（网络地址 + 前缀长度）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ipv6Prefix {
    base: Ipv6Addr,
    len: u8,
}

impl Ipv6Prefix {
    /// 解析 `addr/len` 形式的前缀，省略 `/len` 时默认为 `/64`。
    ///
    /// 主机位会被清零，因此 `2a01:db8::1234/64` 与 `2a01:db8::/64` 等价。
    pub fn parse(s: &str) -> Result<Self> {
        let s = s.trim();
        if s.is_empty() {
            bail!("IPv6 前缀不能为空");
        }
        let (addr_part, len_part) = match s.split_once('/') {
            Some((a, l)) => (a.trim(), Some(l.trim())),
            None => (s, None),
        };
        let addr = Ipv6Addr::from_str(addr_part)
            .with_context(|| format!("无效的 IPv6 地址: {addr_part}"))?;
        let len = match len_part {
            Some(l) => l
                .parse::<u8>()
                .with_context(|| format!("无效的前缀长度: {l}"))?,
            None => 64,
        };
        if len > 128 {
            bail!("前缀长度必须在 0..=128 之间，实际为 {len}");
        }
        Ok(Self {
            base: Ipv6Addr::from(u128::from(addr) & Self::netmask(len)),
            len,
        })
    }

    /// 前缀的网络地址（主机位已清零）。
    pub fn network(&self) -> Ipv6Addr {
        self.base
    }

    /// 前缀长度（掩码位数）。
    pub fn prefix_len(&self) -> u8 {
        self.len
    }

    /// 可用主机位数量。
    pub fn host_bits(&self) -> u32 {
        128 - u32::from(self.len)
    }

    /// 前缀内可表示的地址总数，超过 `u128` 上限时饱和。
    pub fn capacity(&self) -> u128 {
        match self.host_bits() {
            0 => 1,
            bits if bits >= 128 => u128::MAX,
            bits => 1u128 << bits,
        }
    }

    /// 用给定的主机位组装出完整地址。
    pub fn address(&self, host: u128) -> Result<Ipv6Addr> {
        let bits = self.host_bits();
        if bits < 128 && host >> bits != 0 {
            bail!(
                "主机位 {host} 超出 /{} 前缀容量（最大 {}）",
                self.len,
                self.capacity() - 1
            );
        }
        Ok(Ipv6Addr::from(u128::from(self.base) | host))
    }

    fn netmask(len: u8) -> u128 {
        if len == 0 {
            0
        } else {
            u128::MAX << (128 - u32::from(len))
        }
    }
}

impl fmt::Display for Ipv6Prefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.base, self.len)
    }
}

impl FromStr for Ipv6Prefix {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl<'de> serde::Deserialize<'de> for Ipv6Prefix {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Ipv6Prefix::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// 端口 → IPv6 的派生策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
#[value(rename_all = "snake_case")]
pub enum Strategy {
    /// 按端口在范围内的序号顺序分配：`前缀::(offset + port - port_start)`。
    #[default]
    Sequential,
    /// 直接使用端口号作为主机位：`前缀::(offset + port)`，地址里能直接看出端口。
    Port,
    /// 由 `seed` 与端口哈希得到主机位，地址不可被外部枚举推测。
    Hash,
}

impl fmt::Display for Strategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Strategy::Sequential => "sequential",
            Strategy::Port => "port",
            Strategy::Hash => "hash",
        };
        f.write_str(name)
    }
}

/// 派生参数集合。
#[derive(Debug, Clone, Copy)]
pub struct Derivation {
    pub prefix: Ipv6Prefix,
    pub strategy: Strategy,
    pub port_start: u16,
    pub port_end: u16,
    /// `sequential` / `port` 策略的主机位偏移量，默认 1（跳过 `::` 子网路由器任播地址）。
    pub offset: u128,
}

/// 生成 `端口 → IPv6` 映射表，端口升序且地址保证互不重复。
pub fn build_map(params: &Derivation, seed: &str) -> Result<Vec<(u16, Ipv6Addr)>> {
    let Derivation {
        prefix,
        strategy,
        port_start,
        port_end,
        offset,
    } = *params;

    if port_start == 0 {
        bail!("起始端口不能为 0");
    }
    if port_start > port_end {
        bail!("端口范围非法：{port_start} > {port_end}");
    }
    let count = u128::from(port_end - port_start) + 1;
    if count > prefix.capacity() {
        bail!(
            "前缀 {prefix} 仅可提供 {} 个地址，无法覆盖 {count} 个端口",
            prefix.capacity()
        );
    }

    let mut used: HashSet<u128> = HashSet::with_capacity(count as usize);
    let mut out = Vec::with_capacity(count as usize);
    for port in port_start..=port_end {
        let mut host = if prefix.host_bits() == 0 {
            // 前缀只包含一个地址，它就是唯一答案，offset 无意义。
            0
        } else {
            match strategy {
                Strategy::Sequential => offset
                    .checked_add(u128::from(port - port_start))
                    .context("sequential 偏移量溢出")?,
                Strategy::Port => offset
                    .checked_add(u128::from(port))
                    .context("port 偏移量溢出")?,
                Strategy::Hash => hash_host(seed, port, prefix.host_bits()),
            }
        };
        // 哈希可能碰撞，按前缀容量线性探测，结果依旧确定。
        let modulus = prefix.capacity();
        let mut probes = 0u128;
        while !used.insert(host) {
            host = host.wrapping_add(1) % modulus;
            probes += 1;
            if probes > modulus {
                bail!("前缀 {prefix} 中已无可用地址");
            }
        }
        out.push((port, prefix.address(host)?));
    }
    Ok(out)
}

/// FNV-1a，选它是因为足够快且跨版本稳定（`DefaultHasher` 不保证稳定）。
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// splitmix64 终结器：FNV 的高位扩散较弱，再混一轮让地址看起来足够随机。
fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    x
}

fn hash_host(seed: &str, port: u16, host_bits: u32) -> u128 {
    let mut material = Vec::with_capacity(seed.len() + 8);
    material.extend_from_slice(seed.as_bytes());
    material.extend_from_slice(b"|v6port|");
    material.extend_from_slice(&port.to_be_bytes());

    let low = mix64(fnv1a64(&material));
    material.push(0x01);
    let high = mix64(fnv1a64(&material));
    let raw = (u128::from(high) << 64) | u128::from(low);

    let host = match host_bits {
        0 => 0,
        bits if bits >= 128 => raw,
        bits => raw & ((1u128 << bits) - 1),
    };
    // 主机位全 0 是子网路由器任播地址，尽量避开。
    if host == 0 && host_bits > 0 {
        1
    } else {
        host
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefix(s: &str) -> Ipv6Prefix {
        Ipv6Prefix::parse(s).unwrap()
    }

    #[test]
    fn parse_clears_host_bits() {
        let p = prefix("2a01:db8:1234:5678::abcd/64");
        assert_eq!(
            p.network(),
            "2a01:db8:1234:5678::".parse::<Ipv6Addr>().unwrap()
        );
        assert_eq!(p.prefix_len(), 64);
        assert_eq!(p.to_string(), "2a01:db8:1234:5678::/64");
    }

    #[test]
    fn parse_defaults_to_64() {
        assert_eq!(prefix("2a01:db8::").prefix_len(), 64);
    }

    #[test]
    fn parse_rejects_bad_input() {
        assert!(Ipv6Prefix::parse("").is_err());
        assert!(Ipv6Prefix::parse("192.168.0.1/24").is_err());
        assert!(Ipv6Prefix::parse("2a01:db8::/129").is_err());
        assert!(Ipv6Prefix::parse("2a01:db8::/abc").is_err());
    }

    #[test]
    fn capacity_and_masks() {
        assert_eq!(prefix("2a01:db8::/128").capacity(), 1);
        assert_eq!(prefix("2a01:db8::/127").capacity(), 2);
        assert_eq!(prefix("2a01:db8::/112").capacity(), 1 << 16);
        assert_eq!(prefix("::/0").capacity(), u128::MAX);
        assert_eq!(prefix("2a01:db8::/64").host_bits(), 64);
    }

    #[test]
    fn address_rejects_overflow() {
        let p = prefix("2a01:db8::/112");
        assert!(p.address(0xffff).is_ok());
        assert!(p.address(0x1_0000).is_err());
    }

    #[test]
    fn sequential_is_stable_and_dense() {
        let params = Derivation {
            prefix: prefix("2a01:db8:1234:5678::/64"),
            strategy: Strategy::Sequential,
            port_start: 20000,
            port_end: 20003,
            offset: 1,
        };
        let map = build_map(&params, "seed").unwrap();
        let addrs: Vec<String> = map.iter().map(|(_, a)| a.to_string()).collect();
        assert_eq!(
            addrs,
            vec![
                "2a01:db8:1234:5678::1",
                "2a01:db8:1234:5678::2",
                "2a01:db8:1234:5678::3",
                "2a01:db8:1234:5678::4",
            ]
        );
        assert_eq!(map[0].0, 20000);
        assert_eq!(build_map(&params, "seed").unwrap(), map);
    }

    #[test]
    fn port_strategy_encodes_port() {
        let params = Derivation {
            prefix: prefix("2a01:db8:1234:5678::/64"),
            strategy: Strategy::Port,
            port_start: 20000,
            port_end: 20001,
            offset: 0,
        };
        let map = build_map(&params, "seed").unwrap();
        assert_eq!(map[0].1.to_string(), "2a01:db8:1234:5678::4e20"); // 20000 = 0x4e20
        assert_eq!(map[1].1.to_string(), "2a01:db8:1234:5678::4e21");
    }

    #[test]
    fn hash_strategy_is_deterministic_and_unique() {
        let params = Derivation {
            prefix: prefix("2a01:db8:1234:5678::/64"),
            strategy: Strategy::Hash,
            port_start: 30000,
            port_end: 30200,
            offset: 1,
        };
        let a = build_map(&params, "salt-a").unwrap();
        let b = build_map(&params, "salt-a").unwrap();
        let c = build_map(&params, "salt-b").unwrap();
        assert_eq!(a, b, "同 seed 必须稳定");
        assert_ne!(a, c, "不同 seed 必须得到不同地址");

        let unique: HashSet<_> = a.iter().map(|(_, addr)| *addr).collect();
        assert_eq!(unique.len(), a.len(), "地址必须互不重复");
        for (_, addr) in &a {
            assert!(
                addr.to_string().starts_with("2a01:db8:1234:5678:"),
                "{addr} 必须落在前缀内"
            );
        }
    }

    #[test]
    fn capacity_is_enforced() {
        let params = Derivation {
            prefix: prefix("2a01:db8::/127"),
            strategy: Strategy::Sequential,
            port_start: 20000,
            port_end: 20002,
            offset: 0,
        };
        let err = build_map(&params, "seed").unwrap_err().to_string();
        assert!(err.contains("无法覆盖"), "{err}");
    }

    #[test]
    fn invalid_ranges_are_rejected() {
        let mut params = Derivation {
            prefix: prefix("2a01:db8::/64"),
            strategy: Strategy::Sequential,
            port_start: 30000,
            port_end: 20000,
            offset: 1,
        };
        assert!(build_map(&params, "s").is_err());
        params.port_start = 0;
        params.port_end = 100;
        assert!(build_map(&params, "s").is_err());
    }

    #[test]
    fn sequential_offset_overflow_is_reported() {
        let params = Derivation {
            prefix: prefix("2a01:db8::/64"),
            strategy: Strategy::Sequential,
            port_start: 20000,
            port_end: 20001,
            offset: u128::MAX,
        };
        assert!(build_map(&params, "s").is_err());
    }
}
