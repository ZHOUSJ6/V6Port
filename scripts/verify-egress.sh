#!/usr/bin/env bash
# 验证「一个端口 = 一个 IPv6 出口」是否真的生效。
#
# 做法：从 `v6port list --csv` 取出端口 → 出口地址映射，
# 再逐个端口经 SOCKS5 与 HTTP 访问一个回显自身 IP 的服务，
# 把回显结果与期望出口地址比对。
#
# 用法：
#   scripts/verify-egress.sh -c /etc/v6port/config.toml
#   scripts/verify-egress.sh -c config.toml -a user:pass -j 16
#   scripts/verify-egress.sh -c config.toml -p 20000,20001,20050
#
# 退出码：0 = 全部通过；1 = 有端口失败；2 = 用法或环境问题。

set -u

BIN=${V6PORT_BIN:-v6port}
CONFIG=""
HOST=127.0.0.1
URL="https://api6.ipify.org"
AUTH=""
JOBS=8
TIMEOUT=15
PORTS=""

usage() {
    cat <<'EOF'
用法: verify-egress.sh [选项]
  -b PATH       v6port 可执行文件（默认 $V6PORT_BIN 或 PATH 中的 v6port）
  -c FILE       配置文件路径
  -H HOST       代理监听地址（默认 127.0.0.1；IPv6 写成 [::1]）
  -u URL        回显自身 IP 的服务（默认 https://api6.ipify.org）
  -a USER:PASS  代理认证凭据
  -p LIST       只测指定端口，逗号分隔（默认全部）
  -j N          并发数（默认 8）
  -t SEC        单次请求超时秒数（默认 15）
EOF
}

while getopts "b:c:H:u:a:p:j:t:h" opt; do
    case "${opt}" in
        b) BIN=${OPTARG} ;;
        c) CONFIG=${OPTARG} ;;
        H) HOST=${OPTARG} ;;
        u) URL=${OPTARG} ;;
        a) AUTH=${OPTARG} ;;
        p) PORTS=${OPTARG} ;;
        j) JOBS=${OPTARG} ;;
        t) TIMEOUT=${OPTARG} ;;
        h) usage; exit 0 ;;
        *) usage; exit 2 ;;
    esac
done

command -v curl >/dev/null 2>&1 || { echo "缺少 curl" >&2; exit 2; }

# IPv6 有多种书写形式，能用 python3 就规范化后再比较
normalize() {
    if command -v python3 >/dev/null 2>&1; then
        python3 -c 'import ipaddress,sys
raw = sys.argv[1].strip()
try:
    print(ipaddress.ip_address(raw).compressed)
except ValueError:
    print(raw)' "$1" 2>/dev/null
    else
        printf '%s' "$1"
    fi
}

# 经指定代理取回自身 IP，并与期望值比较
probe() {
    local expected=$1
    shift
    local got
    if [ -n "${AUTH}" ]; then
        got=$(curl -sS --max-time "${TIMEOUT}" --proxy-user "${AUTH}" "$@" "${URL}" 2>/dev/null | tr -d '\r\n')
    else
        got=$(curl -sS --max-time "${TIMEOUT}" "$@" "${URL}" 2>/dev/null | tr -d '\r\n')
    fi
    if [ -z "${got}" ]; then
        printf 'FAIL(无响应)'
    elif [ "$(normalize "${got}")" = "$(normalize "${expected}")" ]; then
        printf 'OK'
    else
        printf 'FAIL(%s)' "${got}"
    fi
}

check_port() {
    local port=$1
    local expected=$2
    local socks http
    socks=$(probe "${expected}" --socks5-hostname "${HOST}:${port}")
    http=$(probe "${expected}" -x "http://${HOST}:${port}")
    printf '%s\t%s\t%s\t%s\n' "${port}" "${expected}" "${socks}" "${http}"
}

# 取端口 → 出口映射
fatal_mapping() {
    echo "无法读取端口映射，请检查 -b / -c 参数" >&2
    exit 2
}
if [ -n "${CONFIG}" ]; then
    mapping=$("${BIN}" list --csv -c "${CONFIG}") || fatal_mapping
else
    mapping=$("${BIN}" list --csv) || fatal_mapping
fi

mapping=$(printf '%s\n' "${mapping}" | tail -n +2)
if [ -n "${PORTS}" ]; then
    filter=$(printf '%s' "${PORTS}" | tr ',' '|')
    mapping=$(printf '%s\n' "${mapping}" | grep -E "^(${filter}),")
fi

total=$(printf '%s\n' "${mapping}" | grep -c ',')
if [ "${total}" -eq 0 ]; then
    echo "没有要检查的端口" >&2
    exit 2
fi

printf '代理 %s -> 回显服务 %s，共 %s 个端口，并发 %s\n' "${HOST}" "${URL}" "${total}" "${JOBS}"
printf '%-8s%-42s%-24s%s\n' "PORT" "EGRESS(expected)" "SOCKS5" "HTTP"

workdir=$(mktemp -d)
trap 'rm -rf "${workdir}"' EXIT

running=0
while IFS=, read -r port expected; do
    [ -n "${port}" ] || continue
    check_port "${port}" "${expected}" > "${workdir}/${port}" &
    running=$((running + 1))
    if [ "${running}" -ge "${JOBS}" ]; then
        wait
        running=0
    fi
done <<EOF
${mapping}
EOF
wait

cat "${workdir}"/* 2>/dev/null | sort -n > "${workdir}/all"
awk -F'\t' '{ printf "%-8s%-42s%-24s%s\n", $1, $2, $3, $4 }' "${workdir}/all"

failed=$(grep -c 'FAIL' "${workdir}/all")
passed=$((total - failed))
printf '\n通过 %s / %s\n' "${passed}" "${total}"

if [ "${failed}" -gt 0 ]; then
    cat <<'EOF'
有端口未通过，按以下顺序排查：
  1) v6port check          确认出口地址能被绑定（前缀是否已路由到本机）
  2) v6port setup          查看需要的系统配置命令
  3) curl --interface <出口地址> https://api6.ipify.org
                           绕过代理直接测该地址能否出网
  4) 换回显服务：-u https://v6.ident.me 或 -u https://ifconfig.co
EOF
    exit 1
fi
