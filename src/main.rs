//! V6Port 命令行入口。

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use tracing::info;
use tracing_subscriber::EnvFilter;

use v6port::addr::{Ipv6Prefix, Strategy};
use v6port::config::{Auth, Config, EXAMPLE_CONFIG};
use v6port::server::BindProbe;
use v6port::stats::{human_bytes, Stats};
use v6port::{server, stats};

#[derive(Debug, Parser)]
#[command(
    name = "v6port",
    version,
    about = "高性能 IPv6 多出口代理：一个端口对应一个 IPv6 出口，同端口支持 SOCKS5 与 HTTP",
    long_about = None
)]
struct Cli {
    /// 配置文件路径（TOML）
    #[arg(short, long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,

    #[command(flatten)]
    overrides: Overrides,

    #[command(subcommand)]
    command: Option<Command>,
}

/// 可覆盖配置文件的命令行参数。
#[derive(Debug, Clone, Default, Args)]
struct Overrides {
    /// 监听地址，例如 0.0.0.0 或 ::
    #[arg(long, global = true, value_name = "IP")]
    listen: Option<IpAddr>,

    /// IPv6 前缀，例如 2a01:db8:1234:5678::/64
    #[arg(long, global = true, value_name = "PREFIX")]
    prefix: Option<String>,

    /// 监听端口段，例如 20000-20099
    #[arg(long, global = true, value_name = "START-END")]
    ports: Option<String>,

    /// 代理认证，格式 user:pass
    #[arg(long, global = true, value_name = "USER:PASS")]
    auth: Option<String>,

    /// 端口 → IPv6 派生策略
    #[arg(long, global = true, value_enum)]
    strategy: Option<Strategy>,

    /// 日志级别：error/warn/info/debug/trace
    #[arg(long, global = true, value_name = "LEVEL")]
    log_level: Option<String>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// 启动代理服务（默认子命令）
    Run,
    /// 打印端口 → 出口 IPv6 映射表
    List {
        /// 以 CSV 输出，便于导入其他系统
        #[arg(long)]
        csv: bool,
    },
    /// 自检：校验配置，并逐个尝试绑定出口地址
    Check,
    /// 打印在 Linux 上让前缀可用所需的系统命令（只打印，不执行）
    Setup {
        /// 出网网卡名，例如 eth0
        #[arg(long, default_value = "eth0", value_name = "IFACE")]
        interface: String,
    },
    /// 生成示例配置文件
    Init {
        /// 输出路径
        #[arg(short, long, default_value = "config.toml", value_name = "FILE")]
        output: PathBuf,
        /// 目标文件已存在时覆盖
        #[arg(long)]
        force: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    // init 不需要配置文件，先单独处理
    if let Some(Command::Init { output, force }) = &cli.command {
        return write_example_config(output, *force);
    }

    let cfg = load_config(&cli)?;
    init_tracing(&cfg.log_level);

    match cli.command.unwrap_or(Command::Run) {
        Command::Run => run(cfg).await,
        Command::List { csv } => list(&cfg, csv),
        Command::Check => check(&cfg),
        Command::Setup { interface } => print_setup(&cfg, &interface),
        Command::Init { .. } => unreachable!("已在前面处理"),
    }
}

/// 读取配置文件（若指定）并叠加命令行覆盖项。
fn load_config(cli: &Cli) -> Result<Config> {
    let mut cfg = match &cli.config {
        Some(path) => Config::load(path)?,
        None => {
            // 未显式指定时，自动采用当前目录的 config.toml
            let default_path = Path::new("config.toml");
            if default_path.exists() {
                Config::load(default_path)?
            } else {
                Config::default()
            }
        }
    };

    let overrides = &cli.overrides;
    if let Some(listen) = overrides.listen {
        cfg.listen = listen;
    }
    if let Some(prefix) = &overrides.prefix {
        cfg.prefix = Some(Ipv6Prefix::parse(prefix)?);
    }
    if let Some(ports) = &overrides.ports {
        let (start, end) = parse_port_range(ports)?;
        cfg.port_start = start;
        cfg.port_end = end;
    }
    if let Some(auth) = &overrides.auth {
        let (username, password) = auth.split_once(':').context("--auth 格式应为 user:pass")?;
        cfg.auth = Some(Auth {
            username: username.to_string(),
            password: password.to_string(),
        });
    }
    if let Some(strategy) = overrides.strategy {
        cfg.strategy = strategy;
    }
    if let Some(level) = &overrides.log_level {
        cfg.log_level = level.clone();
    }
    Ok(cfg)
}

fn parse_port_range(raw: &str) -> Result<(u16, u16)> {
    let raw = raw.trim();
    let (start, end) = match raw.split_once('-') {
        Some((start, end)) => (start.trim(), end.trim()),
        None => (raw, raw),
    };
    let start: u16 = start
        .parse()
        .with_context(|| format!("非法起始端口: {start}"))?;
    let end: u16 = end
        .parse()
        .with_context(|| format!("非法结束端口: {end}"))?;
    if start == 0 {
        bail!("起始端口不能为 0");
    }
    if start > end {
        bail!("端口范围非法：{start} > {end}");
    }
    Ok((start, end))
}

fn init_tracing(level: &str) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
}

async fn run(cfg: Config) -> Result<()> {
    let map = server::plan(&cfg)?;
    let stats_handle = Arc::new(Stats::default());
    let running = server::start(&cfg, &map, Arc::clone(&stats_handle)).await?;
    server::log_summary(&cfg, &map, running.addrs().len());

    if cfg.stats_interval_secs > 0 {
        tokio::spawn(stats::report_loop(
            Arc::clone(&stats_handle),
            std::time::Duration::from_secs(cfg.stats_interval_secs),
        ));
    }

    shutdown_signal().await;
    info!("收到退出信号，停止接受新连接");
    running.shutdown().await;

    let snapshot = stats_handle.snapshot();
    info!(
        accepted = snapshot.accepted,
        established = snapshot.established,
        failed = snapshot.failed,
        up = %human_bytes(snapshot.bytes_up),
        down = %human_bytes(snapshot.bytes_down),
        "已退出"
    );
    Ok(())
}

fn list(cfg: &Config, csv: bool) -> Result<()> {
    let map = server::plan(cfg)?;
    // 监听在通配地址时，示例里用占位符提示填 VPS 的公网地址
    let listen = match cfg.listen {
        IpAddr::V4(ip) if ip.is_unspecified() => "<VPS-IP>".to_string(),
        IpAddr::V6(ip) if ip.is_unspecified() => "<VPS-IP>".to_string(),
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
    };

    if csv {
        println!("port,egress_ipv6");
        for (port, addr) in &map {
            println!("{port},{addr}");
        }
        return Ok(());
    }

    println!(
        "前缀 {}    策略 {}    共 {} 个出口",
        cfg.prefix.map(|p| p.to_string()).unwrap_or_default(),
        cfg.strategy,
        map.len()
    );
    println!("{:<8}出口 IPv6", "端口");
    for (port, addr) in &map {
        println!("{port:<8}{addr}");
    }
    let credentials = match &cfg.auth {
        Some(auth) => format!("{}:{}@", auth.username, auth.password),
        None => String::new(),
    };
    if let Some((port, addr)) = map.first() {
        println!();
        println!("示例：socks5://{credentials}{listen}:{port} 与 http://{credentials}{listen}:{port} 都会从 {addr} 出网");
    }
    Ok(())
}

fn check(cfg: &Config) -> Result<()> {
    let map = server::plan(cfg)?;
    println!(
        "配置校验通过：{} 个端口 → {} 个出口地址",
        map.len(),
        map.len()
    );

    let probes = server::probe_egress(&map, cfg.outbound.freebind);
    let mut local = 0usize;
    let mut freebind = 0usize;
    let mut failures = Vec::new();
    for (port, addr, outcome) in &probes {
        match outcome {
            BindProbe::Local => local += 1,
            BindProbe::Freebind => freebind += 1,
            BindProbe::Failed(err) => failures.push((port, addr, err)),
        }
    }

    println!("  本机已配置的地址：{local}");
    println!("  依赖 freebind 绑定：{freebind}");
    println!("  无法绑定：{}", failures.len());

    if !failures.is_empty() {
        println!();
        println!("绑定失败的地址（最多 5 条）：");
        for (port, addr, err) in failures.iter().take(5) {
            println!("  端口 {port} → {addr}: {err}");
        }
        println!();
        println!("多数情况下是前缀尚未路由到本机，执行 `v6port setup` 查看需要的系统配置。");
        bail!("出口地址自检失败");
    }

    println!();
    if freebind > 0 {
        println!("注意：freebind 让内核接受了尚未配置到网卡的地址，能绑定不等于能出网。");
        println!("请先把映射地址加入出网网卡，再确认服务商路由并实测：");
        println!("  sudo v6port-configure-addresses -c <配置文件> -i <出网网卡>");
        println!(
            "  curl -6 --interface {} https://api6.ipify.org",
            probes[0].1
        );
        println!("  scripts/verify-egress.sh -c <配置文件>");
    } else {
        println!("出口地址自检通过。");
    }
    Ok(())
}

fn print_setup(cfg: &Config, interface: &str) -> Result<()> {
    let prefix = cfg
        .prefix
        .context("请先在配置文件或 --prefix 指定 IPv6 前缀")?;
    println!("# 以下命令需 root 执行（仅打印，不会自动运行）");
    println!("# 目标：让 {prefix} 内的任意地址都能被本机绑定并正常出网");
    println!();
    println!("# 1) 把配置实际使用的出口地址作为 /128 加入真实网卡");
    println!("v6port-configure-addresses --config config.toml --interface {interface}");
    println!();
    println!("# 2) 可选：允许绑定尚未配置到网卡的地址（不能替代路由或 NDP）");
    println!("sysctl -w net.ipv6.ip_nonlocal_bind=1");
    println!();
    println!("# 3) 若要使用未逐个添加的整个共享二层前缀，才需要额外配置 NDP 代答");
    println!("sysctl -w net.ipv6.conf.all.proxy_ndp=1");
    println!("#    并安装 ndppd，配置示例：");
    println!("#    proxy {interface} {{ rule {prefix} {{ static }} }}");
    println!();
    println!("# 4) 确认默认路由存在");
    println!("ip -6 route show default dev {interface}");
    println!();
    println!("# 5) 放行监听端口段并抬高文件描述符上限");
    println!(
        "iptables -I INPUT -p tcp --dport {}:{} -j ACCEPT",
        cfg.port_start, cfg.port_end
    );
    println!("ulimit -n 1048576");
    println!();
    println!("# 6) 验证：");
    println!("v6port check -c config.toml");
    println!(
        "curl --socks5-hostname 127.0.0.1:{} https://api6.ipify.org",
        cfg.port_start
    );
    Ok(())
}

fn write_example_config(output: &Path, force: bool) -> Result<()> {
    if output.exists() && !force {
        bail!("{} 已存在，加 --force 覆盖", output.display());
    }
    std::fs::write(output, EXAMPLE_CONFIG)
        .with_context(|| format!("写入 {} 失败", output.display()))?;
    println!("已生成示例配置 {}", output.display());
    println!(
        "改好 prefix / port 段与 auth 后运行：v6port run -c {}",
        output.display()
    );
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut terminate = match signal(SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_port_ranges() {
        assert_eq!(parse_port_range("20000-20099").unwrap(), (20000, 20099));
        assert_eq!(parse_port_range(" 20000 - 20001 ").unwrap(), (20000, 20001));
        assert_eq!(parse_port_range("20000").unwrap(), (20000, 20000));
        assert!(parse_port_range("20099-20000").is_err());
        assert!(parse_port_range("0-10").is_err());
        assert!(parse_port_range("abc").is_err());
        assert!(parse_port_range("70000").is_err());
    }

    #[test]
    fn overrides_win_over_config_file() {
        let cli = Cli::try_parse_from([
            "v6port",
            "--prefix",
            "2a01:db8:1234:5678::/64",
            "--ports",
            "30000-30009",
            "--auth",
            "user:pass",
            "--strategy",
            "hash",
            "--listen",
            "::",
            "list",
        ])
        .unwrap();
        let cfg = load_config(&cli).unwrap();
        assert_eq!(cfg.prefix.unwrap().to_string(), "2a01:db8:1234:5678::/64");
        assert_eq!((cfg.port_start, cfg.port_end), (30000, 30009));
        assert_eq!(cfg.strategy, Strategy::Hash);
        assert_eq!(cfg.listen.to_string(), "::");
        let auth = cfg.auth.unwrap();
        assert_eq!(auth.username, "user");
        assert_eq!(auth.password, "pass");
    }

    #[test]
    fn rejects_malformed_auth_override() {
        let cli = Cli::try_parse_from(["v6port", "--auth", "nocolon"]).unwrap();
        assert!(load_config(&cli).is_err());
    }
}
