//! V6Port —— 高性能 IPv6 多出口代理。
//!
//! 核心思路：把一段监听端口与一个 IPv6 前缀做确定性映射，
//! 每个端口在出站时绑定属于自己的源地址，于是「一个端口 = 一个 IPv6 出口」；
//! 同一个端口通过首字节嗅探同时提供 SOCKS5 与 HTTP 代理。

pub mod addr;
pub mod auth;
pub mod config;
pub mod http;
pub mod outbound;
pub mod relay;
pub mod server;
pub mod socks5;
pub mod stats;

pub use config::Config;
pub use stats::Stats;
