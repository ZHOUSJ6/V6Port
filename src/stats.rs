//! 轻量级运行时统计：只用原子计数器，热路径上不加锁。

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tracing::info;

#[derive(Debug, Default)]
pub struct Stats {
    /// 累计接受的客户端连接数。
    pub accepted: AtomicU64,
    /// 当前活跃连接数。
    pub active: AtomicI64,
    /// 成功建立的出站连接数。
    pub established: AtomicU64,
    /// 失败的连接（握手失败、出站失败、认证失败等）。
    pub failed: AtomicU64,
    /// 认证失败次数。
    pub auth_failed: AtomicU64,
    /// 因并发上限被拒绝的连接数。
    pub rejected: AtomicU64,
    /// 客户端 → 目标 字节数。
    pub bytes_up: AtomicU64,
    /// 目标 → 客户端 字节数。
    pub bytes_down: AtomicU64,
}

impl Stats {
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            accepted: self.accepted.load(Ordering::Relaxed),
            active: self.active.load(Ordering::Relaxed),
            established: self.established.load(Ordering::Relaxed),
            failed: self.failed.load(Ordering::Relaxed),
            auth_failed: self.auth_failed.load(Ordering::Relaxed),
            rejected: self.rejected.load(Ordering::Relaxed),
            bytes_up: self.bytes_up.load(Ordering::Relaxed),
            bytes_down: self.bytes_down.load(Ordering::Relaxed),
        }
    }

    pub fn add_traffic(&self, up: u64, down: u64) {
        if up > 0 {
            self.bytes_up.fetch_add(up, Ordering::Relaxed);
        }
        if down > 0 {
            self.bytes_down.fetch_add(down, Ordering::Relaxed);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    pub accepted: u64,
    pub active: i64,
    pub established: u64,
    pub failed: u64,
    pub auth_failed: u64,
    pub rejected: u64,
    pub bytes_up: u64,
    pub bytes_down: u64,
}

/// 周期性打印统计，仅在有活动时输出，避免刷屏。
pub async fn report_loop(stats: Arc<Stats>, interval: Duration) {
    let mut ticker = tokio::time::interval(interval);
    ticker.tick().await;
    let mut last = stats.snapshot();
    loop {
        ticker.tick().await;
        let now = stats.snapshot();
        if now.accepted == last.accepted
            && now.bytes_up == last.bytes_up
            && now.bytes_down == last.bytes_down
        {
            continue;
        }
        info!(
            active = now.active,
            accepted = now.accepted,
            established = now.established,
            failed = now.failed,
            up = %human_bytes(now.bytes_up),
            down = %human_bytes(now.bytes_down),
            "运行统计"
        );
        last = now;
    }
}

pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traffic_accumulates() {
        let stats = Stats::default();
        stats.add_traffic(10, 20);
        stats.add_traffic(0, 5);
        let snap = stats.snapshot();
        assert_eq!(snap.bytes_up, 10);
        assert_eq!(snap.bytes_down, 25);
    }

    #[test]
    fn formats_bytes() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(2048), "2.00 KiB");
        assert_eq!(human_bytes(5 * 1024 * 1024), "5.00 MiB");
    }
}
