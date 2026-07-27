# V6Port

V6Port 是一款使用 Rust 编写的高性能 IPv6 多出口 TCP 代理。它从 VPS
获得的 IPv6 前缀中确定性生成出口地址，并把一段监听端口与这些地址一一映射：

```text
客户端 -> VPS:20000 -> 源地址 2a01:db8:1234:5678::1 -> 目标站点
客户端 -> VPS:20001 -> 源地址 2a01:db8:1234:5678::2 -> 目标站点
客户端 -> VPS:20002 -> 源地址 2a01:db8:1234:5678::3 -> 目标站点
```

每个端口会自动识别 SOCKS5 或 HTTP 代理握手，因此同一个端口可以同时提供两种
代理协议。

## 功能

- 一个监听端口固定对应一个 IPv6 出口
- `sequential`、`port`、`hash` 三种地址派生策略
- 同端口 SOCKS5 与 HTTP 自动识别
- SOCKS5 用户名/密码认证与 HTTP Basic 代理认证
- HTTP `CONNECT`、HTTP/1.0/1.1 明文转发、keep-alive、chunked 与协议升级
- 优先连接 IPv6 目标，可选 IPv4 回退
- 自动把端口映射使用的 IPv6 作为 `/128` 地址加入出口网卡
- Linux `IPV6_FREEBIND` 支持，可兼容已静态路由到本机的前缀
- 全局连接上限、握手超时、空闲超时和运行时流量统计
- 配置检查、映射查看、系统配置提示和真实出口验证工具
- x86_64 与 AArch64 Linux 静态二进制发布包

## 协议范围

V6Port 是 TCP 代理：

- SOCKS5 支持 `CONNECT`，不支持 `BIND` 和 UDP `ASSOCIATE`
- HTTP 支持 HTTP/1.0、HTTP/1.1 和 `CONNECT`
- HTTPS 应通过 HTTP `CONNECT` 或 SOCKS5 连接，不要把 TLS ClientHello 直接发送到代理端口
- V6Port 不终止 TLS，也不查看隧道中的加密内容

## 运行条件

开始前需要确认：

1. VPS 拥有一段可用的 IPv6 前缀，例如 `/64`。
2. 服务商已经把该前缀静态路由到 VPS，或者 VPS 能通过 NDP 代理接收这些地址。
3. Linux 内核允许绑定前缀内的非本地地址。
4. 防火墙已放行需要公开的 TCP 端口段。

能够绑定 IPv6 不代表它一定能出网，最终必须用真实外部回显服务验证。

## 快速开始

### 一键安装

在 Linux VPS 上运行：

```bash
curl -fsSL https://raw.githubusercontent.com/ZHOUSJ6/V6Port/main/scripts/install.sh | bash
```

安装器会自动识别 x86_64 或 ARM64，选择最新 GitHub Release（包含
Pre-release），下载对应静态包并验证 SHA-256。首次安装时还会从 IPv6
默认路由/全局地址探测出口网卡和前缀，生成随机代理密码与 `seed`，并写入
配置。安装器会先把第一个映射地址作为 `/128` 加入真实出口网卡，再在
`127.0.0.1` 临时启动 V6Port，通过 SOCKS5 访问 `api6.ipify.org`，确认
回显地址与端口映射完全一致。测试通过后，它会把其余映射地址全部加入网卡。
systemd 每次启动服务前也会恢复这些地址，因此重启 VPS 后仍然有效。

如果网卡显示 `/64`、但服务商实际只允许一个 IPv6，真实出口测试会失败。
安装器会删除临时测试地址，自动改用主 IPv6 `/128` 和单个端口再次测试，
避免生成 100 个无法出网的地址。升级时会保留已有的
`/etc/v6port/config.toml`，不会重新探测。

若服务商把额外前缀路由到 VPS、但网卡只显示单个 `/128` 地址，安装器不会
猜测这个前缀。此时应明确传入服务商分配的网段，也可以同时自定义端口和凭据：

```bash
curl -fsSL https://raw.githubusercontent.com/ZHOUSJ6/V6Port/main/scripts/install.sh \
  | V6PORT_PREFIX=2a01:db8:1234:5678::/64 \
    V6PORT_PORTS=20000-20099 \
    V6PORT_USERNAME=v6port \
    V6PORT_PASSWORD='replace-with-a-strong-password' bash
```

安装器只添加配置实际使用的 IPv6，不会占用或修改整段 IPv6 的本机路由，
也不会直接启动正式服务。安装结束时会打印实际网卡、`v6port check` 和
启动命令。

出口测试会向 `api6.ipify.org` 发起一次 HTTPS 请求。如需使用自己的 IPv6
回显服务或跳过测试：

```bash
V6PORT_EGRESS_TEST_URL=https://your-ipv6-echo.example bash install.sh
bash install.sh --skip-egress-test
```

安装指定版本：

```bash
curl -fsSL https://raw.githubusercontent.com/ZHOUSJ6/V6Port/main/scripts/install.sh \
  | V6PORT_VERSION=v0.1.0-beta.1 bash
```

如需关闭自动探测并安装示例配置：

```bash
curl -fsSL https://raw.githubusercontent.com/ZHOUSJ6/V6Port/main/scripts/install.sh \
  | bash -s -- --manual-config
```

如需先检查脚本，可下载后阅读：

```bash
curl -fsSLO https://raw.githubusercontent.com/ZHOUSJ6/V6Port/main/scripts/install.sh
less install.sh
bash install.sh
```

### 从发布包安装

解压与机器架构匹配的发布包，然后执行：

```bash
sudo install -m755 v6port /usr/local/bin/v6port
sudo install -m755 configure-addresses.sh /usr/local/bin/v6port-configure-addresses
sudo install -Dm644 README.md /usr/share/doc/v6port/README.md
sudo install -Dm644 config.example.toml /etc/v6port/config.toml
sudo install -Dm644 v6port.service /etc/systemd/system/v6port.service
```

编辑配置：

```bash
sudo editor /etc/v6port/config.toml
echo eth0 | sudo tee /etc/v6port/interface
```

至少需要修改：

- `prefix`
- `port_start` 与 `port_end`
- `auth.username` 与 `auth.password`
- `seed`（使用 `hash` 策略时）

打印适用于当前配置的 Linux 网络设置提示：

```bash
v6port setup -c /etc/v6port/config.toml --interface eth0
```

把所有映射地址加入出口网卡：

```bash
sudo v6port-configure-addresses \
  --config /etc/v6port/config.toml \
  --interface eth0
```

执行配置及出口地址绑定检查：

```bash
v6port check -c /etc/v6port/config.toml
```

确认无误后启动 systemd 服务：

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now v6port
sudo systemctl status v6port
```

查看日志：

```bash
journalctl -u v6port -f
```

### 直接运行

```bash
cp config.example.toml config.toml
$EDITOR config.toml
cargo run --release -- run -c config.toml
```

也可以仅使用命令行参数：

```bash
v6port \
  --prefix 2a01:db8:1234:5678::/64 \
  --ports 20000-20099 \
  --auth 'user:strong-password' \
  run
```

## 地址派生策略

假设前缀为 `2a01:db8:1234:5678::/64`，端口段为 `20000-20002`。

### sequential

从 `offset` 开始按端口序号连续分配，默认 `offset = 1`：

```text
20000 -> 2a01:db8:1234:5678::1
20001 -> 2a01:db8:1234:5678::2
20002 -> 2a01:db8:1234:5678::3
```

### port

把端口号放入主机位，默认 `offset = 0`，便于从 IPv6 反查端口。

### hash

根据 `seed` 和端口稳定生成不易枚举的主机位。更换 `seed` 会整体轮换地址。
`hash` 策略不使用 `offset`。

查看实际映射：

```bash
v6port list -c /etc/v6port/config.toml
v6port list -c /etc/v6port/config.toml --csv
```

## 客户端示例

```bash
curl --proxy-user 'user:password' \
  --socks5-hostname VPS_IP:20000 \
  https://api6.ipify.org
```

```bash
curl --proxy-user 'user:password' \
  --proxy http://VPS_IP:20000 \
  https://api6.ipify.org
```

## 验证全部出口

发布包内的 `verify-egress.sh` 会读取映射，并分别通过 SOCKS5 和 HTTP 检查真实
出口地址：

```bash
./verify-egress.sh \
  -b /usr/local/bin/v6port \
  -c /etc/v6port/config.toml \
  -a 'user:password' \
  -j 16
```

验证失败时依次检查：

1. `v6port check -c /etc/v6port/config.toml`
2. `ip -6 route` 与默认 IPv6 路由
3. 服务商是否把整个前缀路由到 VPS
4. NDP 代理或静态路由设置
5. `curl -6 --interface <出口IPv6> https://api6.ipify.org`

## 配置

完整示例见 [`config.example.toml`](config.example.toml)。重要选项：

| 配置项 | 说明 |
| --- | --- |
| `listen` | 客户端监听地址；`0.0.0.0` 为 IPv4，`::` 为双栈 |
| `prefix` | 用于派生出口地址的 IPv6 前缀 |
| `port_start`, `port_end` | 监听端口段，包含两端 |
| `strategy` | `sequential`、`port` 或 `hash` |
| `offset` | `sequential`/`port` 的主机位偏移；`hash` 忽略 |
| `seed` | `hash` 策略使用的盐值 |
| `auth` | 代理用户名与密码；缺少此段即为开放代理 |
| `ipv4_fallback` | 目标没有 IPv6 时是否允许使用默认 IPv4 出口 |
| `freebind` | Linux 上允许绑定尚未添加到网卡的 IPv6；不能替代真实路由/NDP |
| `max_connections` | 全局并发连接数；`0` 表示不限制 |
| `idle_timeout_secs` | 双向空闲超时；`0` 表示不限制 |
| `handshake_timeout_secs` | 客户端代理握手超时 |

命令行选项会覆盖配置文件。运行 `v6port --help` 和
`v6port <COMMAND> --help` 查看完整说明。

## 安全建议

- 公网监听时务必启用认证并使用高强度密码。
- 只在防火墙中开放实际使用的端口段。
- 设置合理的 `max_connections`、`idle_timeout_secs` 和文件描述符上限。
- 定期更换凭据；使用 `hash` 策略时同时更换 `seed` 可轮换出口地址。
- 不要把包含真实密码的 `config.toml` 提交到仓库；该文件已被 `.gitignore` 忽略。
- V6Port 只提供代理认证，不替代传输层加密。客户端到代理之间若经过不可信网络，
  应在外层使用 VPN、SSH 隧道或其他加密通道。

## 构建与测试

要求 Rust 1.75 或更高版本。

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked
```

本地生成发布包：

```bash
scripts/package.sh
```

## 许可证

[MIT](LICENSE)
