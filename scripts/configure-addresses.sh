#!/usr/bin/env bash
# 把 V6Port 配置中的全部出口 IPv6 作为 /128 地址加入出网网卡。
#
# 该操作是幂等的：网卡上已经存在的地址会被跳过。systemd 会在每次启动
# V6Port 前调用本脚本，以便在重启后恢复地址。

set -euo pipefail

BIN=${V6PORT_BIN:-/usr/local/bin/v6port}
IP_BIN=${V6PORT_IP_BIN:-ip}
CONFIG=${V6PORT_CONFIG:-/etc/v6port/config.toml}
INTERFACE=${V6PORT_INTERFACE:-}
INTERFACE_FILE=${V6PORT_INTERFACE_FILE:-/etc/v6port/interface}

usage() {
    cat <<'EOF'
用法: v6port-configure-addresses [选项]
  -b, --bin PATH             v6port 可执行文件
  -c, --config FILE          配置文件，默认 /etc/v6port/config.toml
  -i, --interface IFACE      IPv6 出口网卡；默认读取接口文件或自动探测
      --interface-file FILE  接口文件，默认 /etc/v6port/interface
  -h, --help                 显示帮助
EOF
}

die() {
    printf '错误：%s\n' "$*" >&2
    exit 1
}

detect_default_interface() {
    "${IP_BIN}" -6 route show default 2>/dev/null | awk '
        $1 == "default" {
            for (i = 1; i <= NF; i++) {
                if ($i == "dev" && (i + 1) <= NF) {
                    print $(i + 1)
                    exit
                }
            }
        }
    '
}

address_is_configured() {
    local address=$1
    "${IP_BIN}" -6 -o addr show dev "${INTERFACE}" scope global 2>/dev/null | awk \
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

while (($# > 0)); do
    case "$1" in
        -b | --bin)
            (($# >= 2)) || die "$1 缺少路径"
            BIN=$2
            shift 2
            ;;
        -c | --config)
            (($# >= 2)) || die "$1 缺少路径"
            CONFIG=$2
            shift 2
            ;;
        -i | --interface)
            (($# >= 2)) || die "$1 缺少网卡名"
            INTERFACE=$2
            shift 2
            ;;
        --interface-file)
            (($# >= 2)) || die "$1 缺少路径"
            INTERFACE_FILE=$2
            shift 2
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            die "未知参数：$1"
            ;;
    esac
done

command -v "${BIN}" >/dev/null 2>&1 || die "找不到 V6Port：${BIN}"
command -v "${IP_BIN}" >/dev/null 2>&1 || die "找不到 ip 命令：${IP_BIN}"
[[ -r "${CONFIG}" ]] || die "无法读取配置：${CONFIG}"

if [[ -z "${INTERFACE}" && -r "${INTERFACE_FILE}" ]]; then
    IFS= read -r INTERFACE <"${INTERFACE_FILE}" || true
    INTERFACE=${INTERFACE%%[[:space:]]*}
fi
if [[ -z "${INTERFACE}" ]]; then
    INTERFACE=$(detect_default_interface)
fi
[[ -n "${INTERFACE}" ]] || die "无法识别 IPv6 出口网卡"
[[ "${INTERFACE}" =~ ^[A-Za-z0-9_.:-]+$ ]] || die "非法网卡名：${INTERFACE}"
"${IP_BIN}" link show dev "${INTERFACE}" >/dev/null 2>&1 \
    || die "网卡不存在：${INTERFACE}"

MAPPING=$("${BIN}" --config "${CONFIG}" list --csv) \
    || die "无法读取 V6Port 端口映射"

TOTAL=0
ADDED=0
ADDED_ADDRESSES=()
rollback_added_addresses() {
    local address
    for address in "${ADDED_ADDRESSES[@]}"; do
        "${IP_BIN}" -6 addr del "${address}/128" dev "${INTERFACE}" 2>/dev/null || true
    done
}
trap rollback_added_addresses EXIT

while IFS=, read -r port address extra; do
    [[ "${port}" == "port" ]] && continue
    [[ -z "${port}" && -z "${address}" ]] && continue
    [[ "${port}" =~ ^[0-9]+$ && "${address}" =~ ^[0-9A-Fa-f:]+$ && -z "${extra}" ]] \
        || die "V6Port 返回了非法映射：${port},${address}${extra:+,${extra}}"

    TOTAL=$((TOTAL + 1))
    if address_is_configured "${address}"; then
        continue
    fi
    "${IP_BIN}" -6 addr add "${address}/128" dev "${INTERFACE}" nodad
    ADDED_ADDRESSES+=("${address}")
    ADDED=$((ADDED + 1))
done <<<"${MAPPING}"

((TOTAL > 0)) || die "配置中没有端口映射"
trap - EXIT
printf '已检查 %d 个出口地址，新增 %d 个到网卡 %s\n' \
    "${TOTAL}" "${ADDED}" "${INTERFACE}"
