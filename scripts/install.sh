#!/usr/bin/env bash
# V6Port 一键安装器。
#
# 默认安装 GitHub 上最新发布的版本（包含 Pre-release），也可以固定版本：
#   V6PORT_VERSION=v0.1.0-beta.2 bash install.sh
#   bash install.sh --version v0.1.0-beta.2
#
# 安装器负责下载、校验、探测 IPv6、添加出口地址并实测 SOCKS5 出口，
# 但不会直接启动正式服务。

set -euo pipefail

REPOSITORY=${V6PORT_REPOSITORY:-ZHOUSJ6/V6Port}
VERSION=${V6PORT_VERSION:-}
TARGET_OVERRIDE=${V6PORT_TARGET:-}
PREFIX_OVERRIDE=${V6PORT_PREFIX:-}
INTERFACE_OVERRIDE=${V6PORT_INTERFACE:-}
PORTS=${V6PORT_PORTS:-20000-20099}
PROXY_USERNAME=${V6PORT_USERNAME:-v6port}
PROXY_PASSWORD=${V6PORT_PASSWORD:-}
AUTO_CONFIG=${V6PORT_AUTO_CONFIG:-true}
EGRESS_TEST=${V6PORT_EGRESS_TEST:-true}
EGRESS_TEST_URL=${V6PORT_EGRESS_TEST_URL:-https://api6.ipify.org}
BIN_DIR=${V6PORT_BIN_DIR:-/usr/local/bin}
CONFIG_DIR=${V6PORT_CONFIG_DIR:-/etc/v6port}
DOC_DIR=${V6PORT_DOC_DIR:-/usr/share/doc/v6port}
SYSTEMD_DIR=${V6PORT_SYSTEMD_DIR:-/etc/systemd/system}
NO_SYSTEMD=false
DRY_RUN=false

usage() {
    cat <<'EOF'
V6Port 一键安装器

用法:
  install.sh [选项]

选项:
  --version VERSION  安装指定版本，例如 v0.1.0-beta.2
  --no-systemd       不安装 systemd service
  --manual-config    不自动探测 IPv6 前缀，安装示例配置
  --skip-egress-test 跳过安装期 SOCKS5 真实出口测试
  --dry-run          只下载、校验和解包，不写入系统
  --target TARGET    指定发布目标（主要用于 --dry-run 测试）
  -h, --help         显示帮助

环境变量:
  V6PORT_VERSION       等同于 --version
  V6PORT_PREFIX        指定 IPv6 前缀；未设置时自动探测
  V6PORT_INTERFACE     指定 IPv6 出口网卡；未设置时自动探测
  V6PORT_PORTS         监听端口段，默认 20000-20099
  V6PORT_USERNAME      代理用户名，默认 v6port
  V6PORT_PASSWORD      代理密码，默认安全随机值
  V6PORT_AUTO_CONFIG   true/false，是否自动生成配置
  V6PORT_EGRESS_TEST   true/false，是否实测 SOCKS5 出口
  V6PORT_EGRESS_TEST_URL
                       IPv6 回显地址，默认 https://api6.ipify.org
  V6PORT_BIN_DIR       二进制目录，默认 /usr/local/bin
  V6PORT_CONFIG_DIR    配置目录，默认 /etc/v6port
  V6PORT_DOC_DIR       文档目录，默认 /usr/share/doc/v6port
  V6PORT_SYSTEMD_DIR   systemd 目录，默认 /etc/systemd/system
  V6PORT_REPOSITORY    GitHub 仓库，默认 ZHOUSJ6/V6Port
EOF
}

die() {
    printf '错误：%s\n' "$*" >&2
    exit 1
}

info() {
    printf '==> %s\n' "$*"
}

detect_default_interface() {
    local interface

    command -v ip >/dev/null 2>&1 || return 1
    interface=$(ip -6 route show default 2>/dev/null | awk '
        $1 == "default" {
            for (i = 1; i <= NF; i++) {
                if ($i == "dev" && (i + 1) <= NF) {
                    print $(i + 1)
                    exit
                }
            }
        }
    ')
    if [[ -z "${interface}" ]]; then
        interface=$(ip -6 -o addr show scope global 2>/dev/null | awk '
            $3 == "inet6" && $4 ~ /^[23][0-9A-Fa-f:]*\// {
                print $2
                exit
            }
        ')
    fi
    [[ -n "${interface}" ]] || return 1
    printf '%s\n' "${interface}"
}

detect_ipv6_prefix() {
    local interface=$1
    local prefix

    # 优先采用内核路由表中的规范化网段，再回退到全局地址携带的 CIDR。
    prefix=$(ip -6 route show dev "${interface}" 2>/dev/null | awk '
        $1 ~ /^[23][0-9A-Fa-f:]*\/[0-9]+$/ {
            split($1, parts, "/")
            if ((parts[2] + 0) <= 121) {
                print $1
                exit
            }
        }
    ')
    if [[ -z "${prefix}" ]]; then
        prefix=$(ip -6 -o addr show dev "${interface}" scope global 2>/dev/null | awk '
            $3 == "inet6" && $4 ~ /^[23][0-9A-Fa-f:]*\/[0-9]+$/ &&
                $0 !~ / (temporary|tentative|deprecated)( |$)/ {
                split($4, parts, "/")
                if ((parts[2] + 0) <= 121) {
                    print $4
                    exit
                }
            }
        ')
    fi
    [[ -n "${prefix}" ]] || return 1
    printf '%s\n' "${prefix}"
}

detect_primary_ipv6() {
    local interface=$1
    local address

    address=$(ip -6 -o addr show dev "${interface}" scope global 2>/dev/null | awk '
        $3 == "inet6" && $4 ~ /^[23][0-9A-Fa-f:]*\/[0-9]+$/ &&
            $0 !~ / (temporary|tentative|deprecated)( |$)/ {
            split($4, parts, "/")
            print parts[1]
            exit
        }
    ')
    [[ -n "${address}" ]] || return 1
    printf '%s\n' "${address}"
}

random_hex() {
    local bytes=$1
    od -An -N "${bytes}" -tx1 /dev/urandom | tr -d ' \n'
}

stop_test_proxy() {
    if [[ -n "${TEST_PID:-}" ]] && kill -0 "${TEST_PID}" 2>/dev/null; then
        kill "${TEST_PID}" 2>/dev/null || true
        wait "${TEST_PID}" 2>/dev/null || true
    fi
    TEST_PID=
}

address_is_configured() {
    local address=$1
    local interface=$2
    "${SUDO[@]}" ip -6 -o addr show dev "${interface}" scope global 2>/dev/null | awk \
        -v address="${address}" '
        {
            split($4, parts, "/")
            if (parts[1] == address) {
                found = 1
                exit
            }
        }
        END { exit(found ? 0 : 1) }
    '
}

cleanup_test_address() {
    if [[ "${TEST_ADDRESS_ADDED:-false}" == true ]]; then
        "${SUDO[@]}" ip -6 addr del \
            "${TEST_ADDRESS}/128" dev "${TEST_ADDRESS_INTERFACE}" 2>/dev/null || true
    fi
    TEST_ADDRESS=
    TEST_ADDRESS_INTERFACE=
    TEST_ADDRESS_ADDED=false
}

prepare_test_address() {
    local address=$1
    local interface=$2

    [[ -n "${interface}" ]] || {
        info "无法识别出口网卡，不能添加测试地址 ${address}"
        return 1
    }
    if address_is_configured "${address}" "${interface}"; then
        info "测试地址已存在于网卡 ${interface}：${address}"
        return 0
    fi

    info "先把测试地址加入网卡 ${interface}：${address}/128"
    if ! "${SUDO[@]}" ip -6 addr add "${address}/128" dev "${interface}" nodad; then
        info "无法把测试地址加入网卡 ${interface}"
        return 1
    fi
    TEST_ADDRESS=${address}
    TEST_ADDRESS_INTERFACE=${interface}
    TEST_ADDRESS_ADDED=true
}

test_config_egress() {
    local config_path=$1
    local test_config="${WORK_DIR}/config-egress-test.toml"
    local test_log="${WORK_DIR}/egress-test.log"
    local curl_config="${WORK_DIR}/curl-egress-test.conf"
    local mapping
    local port
    local expected
    local actual

    mapping=$("${PAYLOAD}/v6port" --config "${config_path}" list --csv | awk -F, 'NR == 2 {print; exit}')
    port=${mapping%%,*}
    expected=${mapping#*,}
    [[ -n "${port}" && -n "${expected}" ]] || die "无法读取待测试的端口映射"

    prepare_test_address "${expected}" "${AUTO_INTERFACE}" || return 1

    sed \
        -e 's|^listen = ".*"|listen = "127.0.0.1"|' \
        -e "s|^port_end = .*|port_end = ${port}|" \
        -e 's|^log_level = ".*"|log_level = "debug"|' \
        "${config_path}" >"${test_config}"
    printf 'proxy-user = "%s:%s"\n' \
        "${PROXY_USERNAME}" "${PROXY_PASSWORD}" >"${curl_config}"

    info "通过 SOCKS5 实测端口 ${port} 的 IPv6 出口"
    "${PAYLOAD}/v6port" --config "${test_config}" run >"${test_log}" 2>&1 &
    TEST_PID=$!
    sleep 1

    if ! kill -0 "${TEST_PID}" 2>/dev/null; then
        wait "${TEST_PID}" 2>/dev/null || true
        TEST_PID=
        info "临时 V6Port 测试进程启动失败"
        tail -n 10 "${test_log}" >&2 || true
        cleanup_test_address
        return 1
    fi

    actual=$(curl \
        --fail \
        --silent \
        --show-error \
        --connect-timeout 5 \
        --max-time 20 \
        --socks5-hostname "127.0.0.1:${port}" \
        --config "${curl_config}" \
        "${EGRESS_TEST_URL}" 2>>"${test_log}" || true)
    actual=$(printf '%s' "${actual}" | tr -d '[:space:]')
    stop_test_proxy

    if [[ "${actual}" == "${expected}" ]]; then
        EGRESS_TEST_ADDRESS=${actual}
        info "真实出口测试通过：${actual}"
        return 0
    fi

    if [[ -n "${actual}" ]]; then
        info "真实出口与预期不符：预期 ${expected}，实际 ${actual}"
    else
        info "真实出口测试失败：${expected} 无法连接 ${EGRESS_TEST_URL}"
    fi
    grep -E '出站连接失败|连接结束（异常）|curl:' "${test_log}" \
        | tail -n 10 >&2 || true
    cleanup_test_address
    return 1
}

prepare_auto_config() {
    local interface=${INTERFACE_OVERRIDE}
    local prefix=${PREFIX_OVERRIDE}
    local port_start
    local port_end
    local port_count
    local prefix_length
    local prefix_capacity
    local seed

    if [[ -z "${interface}" ]]; then
        interface=$(detect_default_interface || true)
    fi
    if [[ -n "${interface}" ]]; then
        AUTO_INTERFACE=${interface}
    fi

    if [[ -z "${prefix}" ]]; then
        if [[ -z "${interface}" ]]; then
            info "未发现 IPv6 默认网卡，无法自动生成配置"
            return 1
        fi
        prefix=$(detect_ipv6_prefix "${interface}" || true)
        if [[ -z "${prefix}" ]]; then
            info "网卡 ${interface} 没有可安全使用的全局 IPv6 前缀"
            info "若服务商另行路由了前缀，请设置 V6PORT_PREFIX 后重试"
            return 1
        fi
    fi

    [[ "${prefix}" =~ ^[0-9A-Fa-f:]+/[0-9]{1,3}$ ]] \
        || die "非法 IPv6 前缀：${prefix}"
    prefix_length=$((10#${prefix##*/}))
    ((prefix_length <= 128)) || die "非法 IPv6 前缀长度：${prefix_length}"

    if [[ "${PORTS}" =~ ^([0-9]+)-([0-9]+)$ ]]; then
        port_start=$((10#${BASH_REMATCH[1]}))
        port_end=$((10#${BASH_REMATCH[2]}))
    else
        die "V6PORT_PORTS 格式应为 START-END，例如 20000-20099"
    fi
    ((port_start >= 1 && port_start <= 65535)) || die "非法起始端口：${port_start}"
    ((port_end >= port_start && port_end <= 65535)) || die "非法结束端口：${port_end}"
    port_count=$((port_end - port_start + 1))
    if ((prefix_length >= 112)); then
        prefix_capacity=$((1 << (128 - prefix_length)))
        ((port_count <= prefix_capacity)) \
            || die "IPv6 前缀 ${prefix} 容量不足以覆盖 ${port_count} 个端口"
    fi

    [[ "${PROXY_USERNAME}" =~ ^[A-Za-z0-9._~-]+$ ]] \
        || die "V6PORT_USERNAME 只能包含字母、数字及 . _ ~ -"
    if [[ -z "${PROXY_PASSWORD}" ]]; then
        PROXY_PASSWORD=$(random_hex 24)
    fi
    [[ "${PROXY_PASSWORD}" =~ ^[A-Za-z0-9._~-]+$ ]] \
        || die "V6PORT_PASSWORD 只能包含字母、数字及 . _ ~ -"
    seed=$(random_hex 32)

    AUTO_CONFIG_PATH="${WORK_DIR}/config.toml"
    sed \
        -e "s|^prefix = \".*\"|prefix = \"${prefix}\"|" \
        -e "s|^port_start = .*|port_start = ${port_start}|" \
        -e "s|^port_end = .*|port_end = ${port_end}|" \
        -e 's|^strategy = ".*"|strategy = "hash"|' \
        -e "s|^seed = \".*\"|seed = \"${seed}\"|" \
        -e "s|^username = \".*\"|username = \"${PROXY_USERNAME}\"|" \
        -e "s|^password = \".*\"|password = \"${PROXY_PASSWORD}\"|" \
        "${PAYLOAD}/config.example.toml" >"${AUTO_CONFIG_PATH}"

    if ! "${PAYLOAD}/v6port" --config "${AUTO_CONFIG_PATH}" list --csv >/dev/null; then
        die "自动生成的配置未通过 V6Port 校验"
    fi

    AUTO_PREFIX=${prefix}
    AUTO_INTERFACE=${interface:-eth0}
    return 0
}

while (($# > 0)); do
    case "$1" in
        --version)
            (($# >= 2)) || die "--version 缺少版本号"
            VERSION=$2
            shift 2
            ;;
        --target)
            (($# >= 2)) || die "--target 缺少目标名称"
            TARGET_OVERRIDE=$2
            shift 2
            ;;
        --no-systemd)
            NO_SYSTEMD=true
            shift
            ;;
        --manual-config)
            AUTO_CONFIG=false
            shift
            ;;
        --skip-egress-test)
            EGRESS_TEST=false
            shift
            ;;
        --dry-run)
            DRY_RUN=true
            shift
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            die "未知参数：$1（使用 --help 查看帮助）"
            ;;
    esac
done

for command in curl tar awk grep sed mktemp install; do
    command -v "${command}" >/dev/null 2>&1 || die "缺少命令：${command}"
done

case "${AUTO_CONFIG}" in
    1 | true | yes) AUTO_CONFIG=true ;;
    0 | false | no) AUTO_CONFIG=false ;;
    *) die "V6PORT_AUTO_CONFIG 只能是 true 或 false" ;;
esac

case "${EGRESS_TEST}" in
    1 | true | yes) EGRESS_TEST=true ;;
    0 | false | no) EGRESS_TEST=false ;;
    *) die "V6PORT_EGRESS_TEST 只能是 true 或 false" ;;
esac

if [[ "${AUTO_CONFIG}" == true ]]; then
    for command in od tr sleep tail; do
        command -v "${command}" >/dev/null 2>&1 || die "自动配置缺少命令：${command}"
    done
fi

OS=$(uname -s)
ARCH=$(uname -m)
if [[ "${OS}" != Linux && "${DRY_RUN}" != true ]]; then
    die "一键安装仅支持 Linux；可用 --dry-run --target <TARGET> 验证下载"
fi
if [[ -n "${TARGET_OVERRIDE}" ]]; then
    TARGET=${TARGET_OVERRIDE}
else
    case "${ARCH}" in
        x86_64 | amd64) TARGET=x86_64-unknown-linux-musl ;;
        aarch64 | arm64) TARGET=aarch64-unknown-linux-musl ;;
        *) die "不支持的 CPU 架构：${ARCH}（仅支持 x86_64 与 aarch64）" ;;
    esac
fi

case "${TARGET}" in
    x86_64-unknown-linux-musl | aarch64-unknown-linux-musl) ;;
    *) die "不支持的发布目标：${TARGET}" ;;
esac

if [[ "${NO_SYSTEMD}" == false ]] \
    && [[ "${BIN_DIR}" != /usr/local/bin || "${CONFIG_DIR}" != /etc/v6port ]]; then
    die "自定义二进制或配置目录时请同时使用 --no-systemd"
fi

[[ "${REPOSITORY}" =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] \
    || die "非法 GitHub 仓库名称：${REPOSITORY}"

WORK_DIR=$(mktemp -d)
TEST_PID=
cleanup() {
    stop_test_proxy
    cleanup_test_address
    rm -rf -- "${WORK_DIR}"
}
trap cleanup EXIT

CURL_OPTIONS=(
    --fail
    --location
    --silent
    --show-error
    --retry 5
    --retry-delay 1
    --connect-timeout 15
    --header "User-Agent: v6port-installer"
)
if curl --help all 2>/dev/null | grep -q -- '--retry-all-errors'; then
    CURL_OPTIONS+=(--retry-all-errors)
fi

download() {
    local url=$1
    local output=$2
    curl "${CURL_OPTIONS[@]}" --output "${output}" "${url}"
}

if [[ -z "${VERSION}" ]]; then
    info "查询 ${REPOSITORY} 的最新发布版本（包含 Pre-release）"
    RELEASES_JSON="${WORK_DIR}/releases.json"
    download \
        "https://api.github.com/repos/${REPOSITORY}/releases?per_page=1" \
        "${RELEASES_JSON}"
    VERSION=$(sed -n \
        's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
        "${RELEASES_JSON}")
    [[ -n "${VERSION}" ]] || die "没有找到可安装的 GitHub Release；可用 --version 显式指定"
fi

[[ "${VERSION}" == v* ]] || VERSION="v${VERSION}"
[[ "${VERSION}" =~ ^v[0-9A-Za-z][0-9A-Za-z._-]*$ ]] || die "非法版本号：${VERSION}"
RELEASE_VERSION=${VERSION#v}
ARCHIVE="v6port-${RELEASE_VERSION}-${TARGET}.tar.gz"
RELEASE_BASE="https://github.com/${REPOSITORY}/releases/download/${VERSION}"

info "准备安装 V6Port ${VERSION}（${TARGET}）"
download "${RELEASE_BASE}/SHA256SUMS" "${WORK_DIR}/SHA256SUMS"
download "${RELEASE_BASE}/${ARCHIVE}" "${WORK_DIR}/${ARCHIVE}"

EXPECTED=$(awk -v name="${ARCHIVE}" '$2 == name {print $1; exit}' "${WORK_DIR}/SHA256SUMS")
[[ -n "${EXPECTED}" ]] || die "SHA256SUMS 中没有 ${ARCHIVE}"
if command -v sha256sum >/dev/null 2>&1; then
    ACTUAL=$(sha256sum "${WORK_DIR}/${ARCHIVE}" | awk '{print $1}')
elif command -v shasum >/dev/null 2>&1; then
    ACTUAL=$(shasum -a 256 "${WORK_DIR}/${ARCHIVE}" | awk '{print $1}')
else
    die "缺少 sha256sum 或 shasum，无法验证下载完整性"
fi
[[ "${ACTUAL}" == "${EXPECTED}" ]] || die "SHA-256 校验失败"
info "SHA-256 校验通过"

EXTRACT_DIR="${WORK_DIR}/extract"
mkdir -p "${EXTRACT_DIR}"
tar -xzf "${WORK_DIR}/${ARCHIVE}" -C "${EXTRACT_DIR}"
PAYLOAD="${EXTRACT_DIR}/v6port-${RELEASE_VERSION}-${TARGET}"
for file in v6port README.md config.example.toml v6port.service verify-egress.sh LICENSE; do
    [[ -e "${PAYLOAD}/${file}" ]] || die "发布包缺少文件：${file}"
done
[[ -x "${PAYLOAD}/configure-addresses.sh" ]] \
    || die "发布包缺少文件：configure-addresses.sh"

if [[ "${DRY_RUN}" == true ]]; then
    info "Dry-run 成功：下载、校验与解包均正常"
    printf '    版本：%s\n' "${VERSION}"
    printf '    目标：%s\n' "${TARGET}"
    printf '    文件：%s\n' "${ARCHIVE}"
    exit 0
fi

if ((EUID == 0)); then
    SUDO=()
elif command -v sudo >/dev/null 2>&1; then
    SUDO=(sudo)
else
    die "安装到系统目录需要 root；请使用 root 运行或安装 sudo"
fi
command -v ip >/dev/null 2>&1 || die "缺少 ip 命令（请安装 iproute2）"

BIN_PATH="${BIN_DIR}/v6port"
CONFIG_PATH="${CONFIG_DIR}/config.toml"
VERIFY_PATH="${BIN_DIR}/v6port-verify-egress"
ADDRESS_HELPER_PATH="${BIN_DIR}/v6port-configure-addresses"
INTERFACE_PATH="${CONFIG_DIR}/interface"

CONFIG_EXISTS=false
if "${SUDO[@]}" test -e "${CONFIG_PATH}"; then
    CONFIG_EXISTS=true
fi

CONFIG_AUTOMATED=false
AUTO_CONFIG_PATH=
AUTO_PREFIX=
AUTO_INTERFACE=${INTERFACE_OVERRIDE:-eth0}
AUTO_FALLBACK=false
EGRESS_TEST_ADDRESS=
PREFIX_WAS_EXPLICIT=false
[[ -n "${PREFIX_OVERRIDE}" ]] && PREFIX_WAS_EXPLICIT=true

if [[ "${CONFIG_EXISTS}" == false && "${AUTO_CONFIG}" == true ]]; then
    CONFIG_PREPARED=false
    if prepare_auto_config; then
        CONFIG_PREPARED=true
    elif [[ "${PREFIX_WAS_EXPLICIT}" == false ]]; then
        PRIMARY_IPV6=$(detect_primary_ipv6 "${AUTO_INTERFACE}" || true)
        if [[ -n "${PRIMARY_IPV6}" ]]; then
            PREFIX_OVERRIDE="${PRIMARY_IPV6}/128"
            FIRST_PORT=${PORTS%%-*}
            PORTS="${FIRST_PORT}-${FIRST_PORT}"
            AUTO_FALLBACK=true
            info "未发现可用地址池，准备使用主 IPv6 ${PREFIX_OVERRIDE}"
            prepare_auto_config
            CONFIG_PREPARED=true
        fi
    fi

    if [[ "${CONFIG_PREPARED}" == true && "${EGRESS_TEST}" == true ]]; then
        if ! test_config_egress "${AUTO_CONFIG_PATH}"; then
            if [[ "${PREFIX_WAS_EXPLICIT}" == true || "${AUTO_FALLBACK}" == true ]]; then
                die "指定 IPv6 无法通过真实出口测试；确认服务商路由后重试，或设置 V6PORT_EGRESS_TEST=false 跳过"
            fi

            PRIMARY_IPV6=$(detect_primary_ipv6 "${AUTO_INTERFACE}" || true)
            [[ -n "${PRIMARY_IPV6}" ]] \
                || die "自动识别的前缀不可用，且无法读取本机主 IPv6"
            PREFIX_OVERRIDE="${PRIMARY_IPV6}/128"
            FIRST_PORT=${PORTS%%-*}
            PORTS="${FIRST_PORT}-${FIRST_PORT}"
            AUTO_FALLBACK=true
            info "自动识别的前缀并非整段可用，回退到主 IPv6 ${PREFIX_OVERRIDE}"
            prepare_auto_config
            test_config_egress "${AUTO_CONFIG_PATH}" \
                || die "主 IPv6 也无法通过真实出口测试"
        fi
    fi

    if [[ "${CONFIG_PREPARED}" == true ]]; then
        CONFIG_AUTOMATED=true
    fi
fi

if [[ "${CONFIG_AUTOMATED}" == true ]]; then
    info "已根据 ${AUTO_INTERFACE} 自动生成配置（前缀 ${AUTO_PREFIX}）"
fi

info "安装程序与文档"
"${SUDO[@]}" install -d "${BIN_DIR}" "${CONFIG_DIR}" "${DOC_DIR}"
"${SUDO[@]}" install -m755 "${PAYLOAD}/v6port" "${BIN_PATH}"
"${SUDO[@]}" install -m755 \
    "${PAYLOAD}/configure-addresses.sh" "${ADDRESS_HELPER_PATH}"
"${SUDO[@]}" install -m755 "${PAYLOAD}/verify-egress.sh" "${VERIFY_PATH}"
"${SUDO[@]}" install -m644 "${PAYLOAD}/README.md" "${DOC_DIR}/README.md"
"${SUDO[@]}" install -m644 "${PAYLOAD}/LICENSE" "${DOC_DIR}/LICENSE"
"${SUDO[@]}" install -m644 "${PAYLOAD}/config.example.toml" "${CONFIG_DIR}/config.example.toml"

CONFIG_CREATED=false
if [[ "${CONFIG_EXISTS}" == false ]]; then
    # systemd 的 DynamicUser 需要能读取配置；目录本身仅用于服务配置。
    if [[ "${CONFIG_AUTOMATED}" == true ]]; then
        "${SUDO[@]}" install -m644 "${AUTO_CONFIG_PATH}" "${CONFIG_PATH}"
    else
        "${SUDO[@]}" install -m644 "${PAYLOAD}/config.example.toml" "${CONFIG_PATH}"
    fi
    CONFIG_CREATED=true
    info "已创建配置：${CONFIG_PATH}"
else
    info "保留现有配置：${CONFIG_PATH}"
fi

if [[ "${CONFIG_AUTOMATED}" == true ]]; then
    printf '%s\n' "${AUTO_INTERFACE}" >"${WORK_DIR}/interface"
    "${SUDO[@]}" install -m644 "${WORK_DIR}/interface" "${INTERFACE_PATH}"
    info "把全部出口 IPv6 添加到网卡 ${AUTO_INTERFACE}"
    "${SUDO[@]}" "${ADDRESS_HELPER_PATH}" \
        --bin "${BIN_PATH}" \
        --config "${CONFIG_PATH}" \
        --interface "${AUTO_INTERFACE}"
    # 首个测试地址现在是正式地址，不再由退出清理逻辑删除。
    TEST_ADDRESS=
    TEST_ADDRESS_INTERFACE=
    TEST_ADDRESS_ADDED=false
fi

SYSTEMD_INSTALLED=false
if [[ "${NO_SYSTEMD}" == false ]] && command -v systemctl >/dev/null 2>&1; then
    "${SUDO[@]}" install -d "${SYSTEMD_DIR}"
    "${SUDO[@]}" install -m644 "${PAYLOAD}/v6port.service" "${SYSTEMD_DIR}/v6port.service"
    SYSTEMD_INSTALLED=true
    if [[ -d /run/systemd/system ]]; then
        "${SUDO[@]}" systemctl daemon-reload
    fi
    info "已安装 systemd service（尚未启动）"
fi

INSTALLED_VERSION=$("${BIN_PATH}" --version)
printf '\nV6Port 安装完成：%s\n' "${INSTALLED_VERSION}"
printf '二进制：%s\n' "${BIN_PATH}"
printf '配置：%s\n' "${CONFIG_PATH}"

if [[ "${CONFIG_CREATED}" == true && "${CONFIG_AUTOMATED}" == true ]]; then
    cat <<EOF

自动配置：
  IPv6 前缀：${AUTO_PREFIX}
  出口网卡：${AUTO_INTERFACE}
  监听端口：${PORTS}
  代理用户名：${PROXY_USERNAME}
  代理密码：${PROXY_PASSWORD}
EOF
    if [[ "${EGRESS_TEST}" == true ]]; then
        printf '  真实出口：%s（SOCKS5 测试通过）\n' "${EGRESS_TEST_ADDRESS}"
    else
        printf '  真实出口：未测试（V6PORT_EGRESS_TEST=false）\n'
    fi
    if [[ "${AUTO_FALLBACK}" == true ]]; then
        cat <<EOF
  地址池状态：自动识别的网段不可用，已回退到主 IPv6 单端口
EOF
    fi
    cat <<EOF

下一步：
  1. 检查配置：${BIN_PATH} check -c ${CONFIG_PATH}
  2. 查看已添加地址：ip -6 addr show dev ${AUTO_INTERFACE}
EOF
elif [[ "${CONFIG_CREATED}" == true ]]; then
    cat <<EOF

下一步：
  1. 编辑 ${CONFIG_PATH}，修改 prefix、端口段、用户名、密码与 seed
  2. 查看网络设置：${BIN_PATH} setup -c ${CONFIG_PATH} --interface eth0
  3. 自检：${BIN_PATH} check -c ${CONFIG_PATH}
EOF
else
    cat <<EOF

升级完成。建议先执行：
  ${BIN_PATH} check -c ${CONFIG_PATH}
EOF
fi

if [[ "${SYSTEMD_INSTALLED}" == true ]]; then
    cat <<'EOF'
  地址持久化：systemd 会在每次启动 V6Port 前自动恢复
  启动服务：sudo systemctl enable --now v6port
  查看日志：journalctl -u v6port -f
EOF
else
    cat <<EOF
  地址持久化：未安装 systemd，重启后请先运行：
    ${ADDRESS_HELPER_PATH} -c ${CONFIG_PATH} -i ${AUTO_INTERFACE}
  启动服务：${BIN_PATH} run -c ${CONFIG_PATH}
EOF
fi
