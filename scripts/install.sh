#!/usr/bin/env bash
# V6Port 一键安装器。
#
# 默认安装 GitHub 上最新发布的版本（包含 Pre-release），也可以固定版本：
#   V6PORT_VERSION=v0.1.0-beta.1 bash install.sh
#   bash install.sh --version v0.1.0-beta.1
#
# 安装器只负责下载、校验与安装。首次安装后必须修改配置，脚本不会直接启动服务。

set -euo pipefail

REPOSITORY=${V6PORT_REPOSITORY:-ZHOUSJ6/V6Port}
VERSION=${V6PORT_VERSION:-}
TARGET_OVERRIDE=${V6PORT_TARGET:-}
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
  --version VERSION  安装指定版本，例如 v0.1.0-beta.1
  --no-systemd       不安装 systemd service
  --dry-run          只下载、校验和解包，不写入系统
  --target TARGET    指定发布目标（主要用于 --dry-run 测试）
  -h, --help         显示帮助

环境变量:
  V6PORT_VERSION       等同于 --version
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
cleanup() {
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

BIN_PATH="${BIN_DIR}/v6port"
CONFIG_PATH="${CONFIG_DIR}/config.toml"
VERIFY_PATH="${BIN_DIR}/v6port-verify-egress"

info "安装程序与文档"
"${SUDO[@]}" install -d "${BIN_DIR}" "${CONFIG_DIR}" "${DOC_DIR}"
"${SUDO[@]}" install -m755 "${PAYLOAD}/v6port" "${BIN_PATH}"
"${SUDO[@]}" install -m755 "${PAYLOAD}/verify-egress.sh" "${VERIFY_PATH}"
"${SUDO[@]}" install -m644 "${PAYLOAD}/README.md" "${DOC_DIR}/README.md"
"${SUDO[@]}" install -m644 "${PAYLOAD}/LICENSE" "${DOC_DIR}/LICENSE"
"${SUDO[@]}" install -m644 "${PAYLOAD}/config.example.toml" "${CONFIG_DIR}/config.example.toml"

CONFIG_CREATED=false
if ! "${SUDO[@]}" test -e "${CONFIG_PATH}"; then
    # systemd 的 DynamicUser 需要能读取配置；目录本身仅用于服务配置。
    "${SUDO[@]}" install -m644 "${PAYLOAD}/config.example.toml" "${CONFIG_PATH}"
    CONFIG_CREATED=true
    info "已创建配置：${CONFIG_PATH}"
else
    info "保留现有配置：${CONFIG_PATH}"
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

if [[ "${CONFIG_CREATED}" == true ]]; then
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
  4. 启动服务：sudo systemctl enable --now v6port
  5. 查看日志：journalctl -u v6port -f
EOF
else
    printf '  4. 启动服务：%s run -c %s\n' "${BIN_PATH}" "${CONFIG_PATH}"
fi
