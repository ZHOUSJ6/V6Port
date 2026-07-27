#!/usr/bin/env bash
# 打包发布产物：为每个目标平台生成一个自包含的 tar.gz。
#
# Linux 目标用 docker 内的 rust:alpine 编译，产出**静态链接**二进制，
# 不依赖 glibc 版本，可直接丢到任意发行版的 VPS 上运行。
#
# 用法：
#   scripts/package.sh                          # 默认打 linux x86_64 + aarch64
#   scripts/package.sh x86_64-unknown-linux-musl
#   scripts/package.sh native                   # 只打当前机器平台（本地自测用）
#
# 产物位于 dist/：
#   v6port-<版本>-<目标>.tar.gz
#   SHA256SUMS

set -euo pipefail

cd "$(dirname "$0")/.."
ROOT=$PWD
DIST="${ROOT}/dist"
IMAGE=${V6PORT_BUILD_IMAGE:-rust:alpine}

VERSION=$(awk -F'"' '/^version *=/ {print $2; exit}' Cargo.toml)
[ -n "${VERSION}" ] || { echo "无法从 Cargo.toml 读取版本号" >&2; exit 1; }

TARGETS=("$@")
if [ ${#TARGETS[@]} -eq 0 ]; then
    TARGETS=(x86_64-unknown-linux-musl aarch64-unknown-linux-musl)
fi

mkdir -p "${DIST}"

# 把二进制与配套文件收进一个 tar.gz
make_archive() {
    local target=$1
    local binary=$2
    local stage
    stage=$(mktemp -d)
    local name="v6port-${VERSION}-${target}"

    mkdir -p "${stage}/${name}"
    install -m755 "${binary}" "${stage}/${name}/v6port"
    install -m644 README.md "${stage}/${name}/README.md"
    install -m644 config.example.toml "${stage}/${name}/config.example.toml"
    install -m644 deploy/v6port.service "${stage}/${name}/v6port.service"
    install -m755 scripts/install.sh "${stage}/${name}/install.sh"
    install -m755 scripts/configure-addresses.sh "${stage}/${name}/configure-addresses.sh"
    install -m755 scripts/verify-egress.sh "${stage}/${name}/verify-egress.sh"
    [ -f LICENSE ] && install -m644 LICENSE "${stage}/${name}/LICENSE"

    tar -czf "${DIST}/${name}.tar.gz" -C "${stage}" "${name}"
    rm -rf "${stage}"
    echo "  -> dist/${name}.tar.gz"
}

build_native() {
    local target
    target=$(rustc -vV | awk '/^host:/ {print $2}')
    echo "[native] cargo build --release (${target})"
    cargo build --release
    make_archive "${target}" "target/release/v6port"
}

build_in_docker() {
    local target=$1
    local platform
    case "${target}" in
        x86_64-unknown-linux-musl) platform=linux/amd64 ;;
        aarch64-unknown-linux-musl) platform=linux/arm64 ;;
        *) echo "不支持的目标: ${target}（可用 native 或两个 linux-musl 目标）" >&2; return 1 ;;
    esac

    echo "[docker ${platform}] 构建 ${target}"
    mkdir -p "${ROOT}/.cache/cargo-registry" "${ROOT}/.cache/target-${target}"
    docker run --rm --platform "${platform}" \
        -v "${ROOT}:/src:ro" \
        -v "${ROOT}/.cache/cargo-registry:/usr/local/cargo/registry" \
        -v "${ROOT}/.cache/target-${target}:/build/target" \
        -w /build \
        -e CARGO_TERM_COLOR=never \
        "${IMAGE}" sh -euc '
            cp -r /src/Cargo.toml /src/Cargo.lock /src/src /src/tests /src/config.example.toml /build/
            cargo build --release --locked
            file target/release/v6port 2>/dev/null || true
        '
    local binary="${ROOT}/.cache/target-${target}/release/v6port"
    [ -f "${binary}" ] || { echo "构建产物缺失: ${binary}" >&2; return 1; }
    make_archive "${target}" "${binary}"
}

echo "V6Port ${VERSION} 打包，目标: ${TARGETS[*]}"
for target in "${TARGETS[@]}"; do
    if [ "${target}" = "native" ]; then
        build_native
    else
        build_in_docker "${target}"
    fi
done

# 汇总校验和
cd "${DIST}"
if command -v sha256sum >/dev/null 2>&1; then
    sha256sum v6port-"${VERSION}"-*.tar.gz > SHA256SUMS
else
    shasum -a 256 v6port-"${VERSION}"-*.tar.gz > SHA256SUMS
fi

echo
echo "完成，产物如下："
ls -lh v6port-"${VERSION}"-*.tar.gz | awk '{print "  " $9 "  " $5}'
echo
cat SHA256SUMS
