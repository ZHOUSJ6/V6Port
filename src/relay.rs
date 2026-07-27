//! 双向中继：两个方向各一个拷贝任务，外加一个空闲看门狗。
//!
//! 用自己的拷贝循环而不是 `copy_bidirectional`，是为了拿到实时字节数，
//! 从而实现「双向都没有数据才算空闲」的超时语义。

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::stats::Stats;

/// 单次读写缓冲区大小；32 KiB 在吞吐与内存占用之间比较平衡。
const BUFFER_SIZE: usize = 32 * 1024;

/// 中继统计结果：`up` 为客户端→目标，`down` 为目标→客户端。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Transfer {
    pub up: u64,
    pub down: u64,
}

/// 传输方向，决定字节计入哪个全局计数器。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    Up,
    Down,
}

/// 在客户端与目标之间双向转发，直到任意一端关闭或触发空闲超时。
///
/// `stats` 非空时实时累加全局流量，长连接的数据也能及时反映到统计里。
/// 无论正常结束还是超时中断，都会返回已经传输的字节数。
pub async fn relay<CR, CW, UR, UW>(
    client_read: CR,
    client_write: CW,
    upstream_read: UR,
    upstream_write: UW,
    idle_timeout: Option<Duration>,
    stats: Option<Arc<Stats>>,
) -> (Transfer, io::Result<()>)
where
    CR: AsyncRead + Unpin + Send + 'static,
    CW: AsyncWrite + Unpin + Send + 'static,
    UR: AsyncRead + Unpin + Send + 'static,
    UW: AsyncWrite + Unpin + Send + 'static,
{
    let up = Arc::new(AtomicU64::new(0));
    let down = Arc::new(AtomicU64::new(0));

    let mut up_task = tokio::spawn(pump(
        client_read,
        upstream_write,
        Arc::clone(&up),
        stats.clone(),
        Direction::Up,
    ));
    let mut down_task = tokio::spawn(pump(
        upstream_read,
        client_write,
        Arc::clone(&down),
        stats,
        Direction::Down,
    ));
    let up_abort = up_task.abort_handle();
    let down_abort = down_task.abort_handle();

    let both = async {
        let a = (&mut up_task).await;
        let b = (&mut down_task).await;
        (a, b)
    };

    let result = tokio::select! {
        (a, b) = both => join_result(a, b),
        () = watchdog(idle_timeout, Arc::clone(&up), Arc::clone(&down)) => {
            up_abort.abort();
            down_abort.abort();
            Err(io::Error::new(io::ErrorKind::TimedOut, "连接空闲超时"))
        }
    };

    let transfer = Transfer {
        up: up.load(Ordering::Relaxed),
        down: down.load(Ordering::Relaxed),
    };
    (transfer, result)
}

/// `TcpStream` 之间的便捷封装。
pub async fn relay_streams(
    client: tokio::net::TcpStream,
    upstream: tokio::net::TcpStream,
    idle_timeout: Option<Duration>,
    stats: Option<Arc<Stats>>,
) -> (Transfer, io::Result<()>) {
    let (cr, cw) = client.into_split();
    let (ur, uw) = upstream.into_split();
    relay(cr, cw, ur, uw, idle_timeout, stats).await
}

async fn pump<R, W>(
    mut reader: R,
    mut writer: W,
    counter: Arc<AtomicU64>,
    stats: Option<Arc<Stats>>,
    direction: Direction,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; BUFFER_SIZE];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            // 单向半关闭：让对端也看到 EOF，另一个方向继续传输。
            let _ = writer.shutdown().await;
            return Ok(());
        }
        writer.write_all(&buf[..n]).await?;
        // 上层可能套了 BufWriter，必须显式 flush 才能真正发出去。
        writer.flush().await?;
        counter.fetch_add(n as u64, Ordering::Relaxed);
        if let Some(stats) = &stats {
            match direction {
                Direction::Up => stats.add_traffic(n as u64, 0),
                Direction::Down => stats.add_traffic(0, n as u64),
            }
        }
    }
}

/// 只要任一方向有字节流动就重置计时；两个方向都静默到期才返回。
async fn watchdog(idle: Option<Duration>, up: Arc<AtomicU64>, down: Arc<AtomicU64>) {
    let Some(idle) = idle else {
        std::future::pending::<()>().await;
        return;
    };
    let step = idle
        .min(Duration::from_secs(5))
        .max(Duration::from_millis(100));
    let mut waited = Duration::ZERO;
    let mut previous = (up.load(Ordering::Relaxed), down.load(Ordering::Relaxed));
    loop {
        tokio::time::sleep(step).await;
        let current = (up.load(Ordering::Relaxed), down.load(Ordering::Relaxed));
        if current != previous {
            previous = current;
            waited = Duration::ZERO;
            continue;
        }
        waited += step;
        if waited >= idle {
            return;
        }
    }
}

type TaskResult = Result<io::Result<()>, tokio::task::JoinError>;

fn join_result(a: TaskResult, b: TaskResult) -> io::Result<()> {
    flatten(a)?;
    flatten(b)
}

fn flatten(result: TaskResult) -> io::Result<()> {
    match result {
        Ok(inner) => inner,
        Err(err) if err.is_cancelled() => Ok(()),
        Err(err) => Err(io::Error::other(err.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[tokio::test]
    async fn relays_both_directions() {
        let (client, mut client_peer) = duplex(1024);
        let (upstream, mut upstream_peer) = duplex(1024);

        let (cr, cw) = tokio::io::split(client);
        let (ur, uw) = tokio::io::split(upstream);
        let handle = tokio::spawn(relay(cr, cw, ur, uw, None, None));

        client_peer.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        upstream_peer.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");

        upstream_peer.write_all(b"pong!").await.unwrap();
        let mut buf = [0u8; 5];
        client_peer.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pong!");

        drop(client_peer);
        drop(upstream_peer);
        let (transfer, result) = handle.await.unwrap();
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(transfer, Transfer { up: 4, down: 5 });
    }

    #[tokio::test(start_paused = true)]
    async fn idle_timeout_closes_connection() {
        let (client, _client_peer) = duplex(1024);
        let (upstream, _upstream_peer) = duplex(1024);
        let (cr, cw) = tokio::io::split(client);
        let (ur, uw) = tokio::io::split(upstream);

        let (transfer, result) = relay(cr, cw, ur, uw, Some(Duration::from_secs(30)), None).await;
        let err = result.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(transfer, Transfer::default());
    }

    #[tokio::test(start_paused = true)]
    async fn activity_postpones_idle_timeout() {
        let (client, mut client_peer) = duplex(1024);
        let (upstream, mut upstream_peer) = duplex(1024);
        let (cr, cw) = tokio::io::split(client);
        let (ur, uw) = tokio::io::split(upstream);
        let handle = tokio::spawn(relay(cr, cw, ur, uw, Some(Duration::from_secs(10)), None));

        // 每 5 秒发一点数据，累计 20 秒 > 10 秒空闲阈值，但不应被判定为空闲。
        for _ in 0..4 {
            tokio::time::sleep(Duration::from_secs(5)).await;
            client_peer.write_all(b"x").await.unwrap();
            let mut buf = [0u8; 1];
            upstream_peer.read_exact(&mut buf).await.unwrap();
        }
        assert!(!handle.is_finished(), "有流量时不应触发空闲超时");

        tokio::time::sleep(Duration::from_secs(20)).await;
        let (transfer, result) = handle.await.unwrap();
        assert_eq!(transfer.up, 4);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }
}
