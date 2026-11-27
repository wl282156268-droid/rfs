#!/usr/bin/env bash
# ============================================================================
# build.sh —— 唯一的构建脚本。在哪个系统上运行，就编译该系统能产出的所有平台。
#
# 产物（每个平台一个目录，互不覆盖）：
#   dist/linux-x86_64-musl/   rfs-mounter、rfs-provider（Alpine / 服务器用，静态链接）
#   dist/macos-<arch>/        rfs-provider（arch = arm64 或 x86_64）
#   dist/windows-x86_64/      rfs-provider.exe、rfs-mounter.exe（Windows 服务端，WinFsp）
#
# 各平台的编译条件：
#   linux-x86_64-musl  需要 Docker（任何宿主都走同一个容器，保证产物一致）
#   macos-<arch>       需要在 macOS 上运行（rfs-mounter 依赖 FUSE，只编译 rfs-provider）
#   windows-x86_64     需要在 Windows 上运行（Git Bash / MSYS2 下执行本脚本）。
#                      编译 rfs-mounter.exe 还需要：已安装 WinFsp、LLVM（libclang）、MSVC 生成工具。
#                      Windows 服务端编译失败时默认只警告并继续产出 rfs-provider.exe；
#                      设置 RFS_REQUIRE_WINDOWS_MOUNTER=1 则编译失败直接报错退出。
#
# 因此：Mac 上出 linux + macos，Windows 上出 windows，Linux 上出 linux（需要 Docker）。
# 流水线里给每个系统各开一个 agent，都执行 `bash scripts/build.sh` 即可。
#
# 用法：bash scripts/build.sh
# ============================================================================
set -euo pipefail

# 编译 linux-musl 用的镜像。默认走国内镜像站；在 Azure Pipelines / GitHub Actions 等境外环境里设置 RUST_IMAGE=rust:alpine 即可。
RUST_IMAGE="${RUST_IMAGE:-docker.m.daocloud.io/library/rust:alpine}"

cd "$(dirname "$0")/.."
ROOT="$PWD"
DIST="$ROOT/dist"
HOST="$(uname -s)"
ARCH="$(uname -m)"
BUILT=0

log() { echo "==> $*"; }
skip() { echo "!! 跳过 $*"; }

# 统一的校验和输出：macOS 用 shasum，Linux / Git Bash 用 sha256sum
sha() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$@"; else shasum -a 256 "$@"; fi
}

# ---------------------------------------------------------------------------
build_linux_musl() {
  if ! command -v docker >/dev/null 2>&1 || ! docker info >/dev/null 2>&1; then
    skip "linux-x86_64-musl：没有可用的 Docker"
    return 0
  fi
  local out="$DIST/linux-x86_64-musl"
  log "编译 linux-x86_64-musl（Docker，amd64 模拟）"
  mkdir -p "$out"

  # 源码以只读方式挂到 /src，容器内先复制到可写的 /work 再编译：
  #   - 仓库里没有提交 Cargo.lock 时，cargo 需要在源码目录里生成它，
  #     直接在只读的 /src 里编译会报 "failed to write /src/Cargo.lock"
  #   - 编译过程不会改动宿主上的源码目录
  # 复制时排除 target / dist / .git，避免把宿主上的编译缓存和历史带进去。
  docker rm -f rfs-musl >/dev/null 2>&1 || true
  docker run --name rfs-musl --platform linux/amd64 \
    -v "$ROOT":/src:ro \
    -v rfs-musl-target:/tgt \
    -v "$out":/out \
    "$RUST_IMAGE" sh -c '
      set -e
      apk add --no-cache musl-dev >/dev/null

      mkdir -p /work
      cd /src
      for f in $(ls -A | grep -v -x -e target -e dist -e .git); do
        cp -a "/src/$f" /work/
      done

      cd /work
      CARGO_TARGET_DIR=/tgt cargo build --release -p rfs-mounter -p rfs-provider
      cp /tgt/release/rfs-mounter /tgt/release/rfs-provider /out/
    '
  docker rm -f rfs-musl >/dev/null 2>&1 || true

  (cd "$out" && sha rfs-mounter rfs-provider)
  BUILT=$((BUILT + 1))
}

# ---------------------------------------------------------------------------
build_macos() {
  local arch_dir
  case "$ARCH" in
    arm64)  arch_dir="macos-arm64" ;;
    x86_64) arch_dir="macos-x86_64" ;;
    *) echo "未知 macOS 架构：$ARCH" >&2; exit 1 ;;
  esac
  local out="$DIST/$arch_dir"
  log "编译 ${arch_dir}（本机原生）"
  cargo build --release -p rfs-provider
  mkdir -p "$out"
  cp "$ROOT/target/release/rfs-provider" "$out/"
  (cd "$out" && sha rfs-provider)
  BUILT=$((BUILT + 1))
}

# ---------------------------------------------------------------------------
build_windows() {
  local out="$DIST/windows-x86_64"
  mkdir -p "$out"

  # 本地端：必须成功
  log "编译 windows-x86_64 rfs-provider（本机原生）"
  cargo build --release -p rfs-provider
  cp "$ROOT/target/release/rfs-provider.exe" "$out/"

  # 服务端：依赖 WinFsp + libclang。winfs.rs 还没有在真实 Windows 上完整验证过，
  # 所以默认失败时只警告，不拖累 rfs-provider.exe 的产出；要强制成功就设 RFS_REQUIRE_WINDOWS_MOUNTER=1。
  log "编译 windows-x86_64 rfs-mounter（WinFsp 服务端）"
  if cargo build --release -p rfs-mounter; then
    cp "$ROOT/target/release/rfs-mounter.exe" "$out/"
  elif [[ "${RFS_REQUIRE_WINDOWS_MOUNTER:-0}" == "1" ]]; then
    echo "rfs-mounter.exe 编译失败，且 RFS_REQUIRE_WINDOWS_MOUNTER=1，终止" >&2
    exit 1
  else
    echo "##vso[task.logissue type=warning]rfs-mounter.exe 编译失败（Windows 服务端），本次只产出 rfs-provider.exe，请查看上面的编译错误"
    skip "windows-x86_64 rfs-mounter：编译失败（见上方 cargo 报错）"
  fi

  # 随包附带 Windows 使用说明
  [[ -f "$ROOT/BUILD-WINDOWS.md" ]] && cp "$ROOT/BUILD-WINDOWS.md" "$out/README-WINDOWS.md"

  (cd "$out" && sha rfs-provider.exe $( [[ -f rfs-mounter.exe ]] && echo rfs-mounter.exe ))
  BUILT=$((BUILT + 1))
}

# ---------------------------------------------------------------------------
case "$HOST" in
  Darwin)
    build_macos
    build_linux_musl
    ;;
  Linux)
    build_linux_musl
    ;;
  MINGW*|MSYS*|CYGWIN*)
    build_windows
    ;;
  *)
    echo "不支持的宿主系统：$HOST" >&2
    exit 1
    ;;
esac

if [[ "$BUILT" -eq 0 ]]; then
  echo "没有任何平台被编译（见上面的跳过原因）" >&2
  exit 1
fi

echo "==> 完成，共 $BUILT 个平台："
find "$DIST" -mindepth 2 -maxdepth 2 -type f | sort