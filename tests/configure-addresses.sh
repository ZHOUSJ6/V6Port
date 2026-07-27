#!/usr/bin/env bash

set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
WORK_DIR=$(mktemp -d)
trap 'rm -rf "${WORK_DIR}"' EXIT

touch "${WORK_DIR}/config.toml"

cat >"${WORK_DIR}/v6port" <<'EOF'
#!/usr/bin/env bash
cat <<'CSV'
port,egress_ipv6
20000,2001:db8::1
20001,2001:db8::2
20002,2001:db8::3
CSV
EOF

cat >"${WORK_DIR}/ip" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"${FAKE_IP_LOG}"
case "$*" in
    "link show dev ens3")
        exit 0
        ;;
    "-6 -o addr show dev ens3 scope global")
        if [[ "${FAKE_IP_MODE:-normal}" == normal ]]; then
            echo "2: ens3 inet6 2001:db8::1/64 scope global"
        fi
        exit 0
        ;;
    "-6 addr add 2001:db8::3/128 dev ens3 nodad")
        if [[ "${FAKE_IP_MODE:-normal}" == rollback ]]; then
            exit 2
        fi
        ;;
esac
EOF
chmod +x "${WORK_DIR}/v6port" "${WORK_DIR}/ip"

FAKE_IP_LOG="${WORK_DIR}/normal.log" \
    V6PORT_IP_BIN="${WORK_DIR}/ip" \
    bash "${ROOT}/scripts/configure-addresses.sh" \
        --bin "${WORK_DIR}/v6port" \
        --config "${WORK_DIR}/config.toml" \
        --interface ens3 >"${WORK_DIR}/normal.out"

grep -q '已检查 3 个出口地址，新增 2 个到网卡 ens3' "${WORK_DIR}/normal.out"
if grep -q 'addr add 2001:db8::1/128' "${WORK_DIR}/normal.log"; then
    echo "已存在的地址不应被重复添加" >&2
    exit 1
fi
grep -q -- '-6 addr add 2001:db8::2/128 dev ens3 nodad' "${WORK_DIR}/normal.log"
grep -q -- '-6 addr add 2001:db8::3/128 dev ens3 nodad' "${WORK_DIR}/normal.log"

set +e
FAKE_IP_MODE=rollback \
    FAKE_IP_LOG="${WORK_DIR}/rollback.log" \
    V6PORT_IP_BIN="${WORK_DIR}/ip" \
    bash "${ROOT}/scripts/configure-addresses.sh" \
        --bin "${WORK_DIR}/v6port" \
        --config "${WORK_DIR}/config.toml" \
        --interface ens3 >"${WORK_DIR}/rollback.out" 2>&1
STATUS=$?
set -e

[[ "${STATUS}" -ne 0 ]]
grep -q -- '-6 addr del 2001:db8::1/128 dev ens3' "${WORK_DIR}/rollback.log"
grep -q -- '-6 addr del 2001:db8::2/128 dev ens3' "${WORK_DIR}/rollback.log"

echo "configure-addresses tests passed"
