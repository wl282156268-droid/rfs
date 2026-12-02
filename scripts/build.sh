#!/usr/bin/env bash
# ============================================================================
# build.sh —— 唯一的构建脚本。在哪个系统上运行，就编译该系统能产出的所有平台。
#
# 产物（每个平台一个目录，互不覆盖）：
#   dist/linux-x86_64-musl/   rfs-mounter、rfs-provider、rfs-run（Alpine / 服务器用，静态链接；rfs-run 是服务器上的命令代理）
#   dist/macos-<arch>/        rfs-provider、rfs-mounter、rfs-run（arch = arm64 或 x86_64；rfs-mounter 用 macFUSE 或 FUSE-T）
#   dist/windows-x86_64/      rfs-provider.exe、rfs-mounter.exe、rfs-run.exe（Windows 服务端，WinFsp；rfs-run.exe 是服务器上的命令代理）
#
# 各平台的编译条件：
#   linux-x86_64-musl  需要 Docker（任何宿主都走同一个容器，保证产物一致）
#   macos-<arch>       需要在 macOS 上运行。编译 rfs-mounter 需要 macFUSE（https://macfuse.github.io）或 FUSE-T
#                      （brew install --cask fuse-t）的开发文件，以及 pkg-config（brew install pkgconf）。
#                      每个平台都必须有 rfs-provider、rfs-mounter、rfs-run 三个程序，所以 rfs-mounter 编译失败默认直接报错；
#                      只想先要 rfs-provider 和 rfs-run 时，设置 RFS_ALLOW_MISSING_MOUNTER=1。完整编译输出写进 rfs-mounter-build.log。
#   windows-x86_64     需要在 Windows 上运行（Git Bash / MSYS2 下执行本脚本）。
#                      编译 rfs-mounter.exe 需要：MSVC 生成工具、LLVM（libclang，winfsp-sys 的 bindgen 要用）。
#                      不需要提前安装 WinFsp（winfsp-rs 默认使用自带的导入库）；
#                      但运行 rfs-mounter.exe 的机器要装 WinFsp，且 winfsp-x64.dll 要在 exe 旁边（本脚本会放进产物目录）。
#                      完整编译输出会写进 dist/windows-x86_64/rfs-mounter-build.log（失败时也在）。
#                      Windows 服务端编译失败时默认只警告并继续产出 rfs-provider.exe；
#                      设置 RFS_REQUIRE_WINDOWS_MOUNTER=1 则编译失败直接报错退出（流水线里默认这样）。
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
HOST="${RFS_HOST_OS:-$(uname -s)}"  # RFS_HOST_OS 仅用于脚本自测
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
      CARGO_TARGET_DIR=/tgt cargo build --release -p rfs-mounter -p rfs-provider -p rfs-run
      cp /tgt/release/rfs-mounter /tgt/release/rfs-provider /tgt/release/rfs-run /out/
    '
  docker rm -f rfs-musl >/dev/null 2>&1 || true

  (cd "$out" && sha rfs-mounter rfs-provider rfs-run)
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
  mkdir -p "$out"
  # rfs-provider 和 rfs-run 没有任何系统依赖：必须成功
  cargo build --release -p rfs-provider -p rfs-run
  cp "$ROOT/target/release/rfs-provider" "$ROOT/target/release/rfs-run" "$out/"
  local files="rfs-provider rfs-run"
  # rfs-mounter 链接 macFUSE / FUSE-T 的 libfuse：这是 macOS 上唯一可能因为缺少系统组件而失败的一步
  local mlog="$out/rfs-mounter-build.log"
  if cargo build --release -p rfs-mounter >"$mlog" 2>&1; then
    cp "$ROOT/target/release/rfs-mounter" "$out/"
    files="rfs-mounter $files"
    rm -f "$mlog"
  else
    tail -30 "$mlog" >&2 || true
    echo "" >&2
    echo "rfs-mounter 编译失败。macOS 上编译它需要 macFUSE（https://macfuse.github.io）或 FUSE-T（brew install --cask fuse-t）" >&2
    echo "的开发文件，以及 pkg-config（brew install pkgconf），并让 pkg-config 找得到它们的 fuse.pc（必要时设置 PKG_CONFIG_PATH）。" >&2
    echo "完整输出：$mlog" >&2
    if [ -n "${RFS_ALLOW_MISSING_MOUNTER:-}" ]; then
      echo "已设置 RFS_ALLOW_MISSING_MOUNTER：继续，但这个包里【没有】rfs-mounter，不满足“每个平台三个程序”。" >&2
    else
      exit 1
    fi
  fi
  (cd "$out" && sha $files)
  BUILT=$((BUILT + 1))
}

# ---------------------------------------------------------------------------
# 把 winfsp-x64.dll 放到产物目录里（rfs-mounter.exe 运行时需要它，且 WinFsp 驱动要装在本机）。
# winfsp-rs 默认模式下由构建脚本复制（WINFSP_DLL_OUTPUT_PATH）；没复制出来就到常见位置找。
ensure_winfsp_dll() {
  local out="$1" f=""
  [[ -f "$out/winfsp-x64.dll" ]] && return 0
  for f in "$ROOT/target/release/winfsp-x64.dll" \
           "/c/Program Files (x86)/WinFsp/bin/winfsp-x64.dll" \
           "/c/Program Files/WinFsp/bin/winfsp-x64.dll"; do
    if [[ -f "$f" ]]; then
      cp "$f" "$out/" && echo "winfsp-x64.dll 取自 $f"
      return 0
    fi
  done
  f="$(find "$ROOT/target/release" "${CARGO_HOME:-$HOME/.cargo}/registry/src" -name 'winfsp-x64.dll' -print -quit 2>/dev/null || true)"
  if [[ -n "$f" ]]; then
    cp "$f" "$out/" && echo "winfsp-x64.dll 取自 $f"
    return 0
  fi
  # 最后的兜底：有 choco 就装一份 WinFsp 再取（本机没有管理员权限时会失败，不影响构建）
  if command -v choco >/dev/null 2>&1; then
    echo "尝试用 choco 安装 WinFsp 以取得 winfsp-x64.dll ..."
    choco install winfsp -y --no-progress || true
    for f in "/c/Program Files (x86)/WinFsp/bin/winfsp-x64.dll" "/c/Program Files/WinFsp/bin/winfsp-x64.dll"; do
      if [[ -f "$f" ]]; then
        cp "$f" "$out/" && echo "winfsp-x64.dll 取自 $f"
        return 0
      fi
    done
  fi
  echo "##vso[task.logissue type=warning]没有找到 winfsp-x64.dll；运行 rfs-mounter.exe 前请把 WinFsp 安装目录 bin\\winfsp-x64.dll 复制到 exe 旁边"
  echo "!! 没有找到 winfsp-x64.dll（见上一行）"
}

# 从完整编译输出里挑出 error 段落，方便在流水线日志里直接看到原因
show_compile_errors() {
  local f="$1"
  echo "---------------- rfs-mounter 编译错误摘要（完整输出：$f）----------------" >&2
  grep -E -A8 '^error(\[E[0-9]+\])?:' "$f" 2>/dev/null | head -n 120 >&2 || true
  echo "---------------------------------------------------------------------------" >&2
}

build_windows() {
  local out="$DIST/windows-x86_64"
  local mlog="$out/rfs-mounter-build.log"
  mkdir -p "$out"

  log "工具链：$(rustc -V) / $(cargo -V)"

  # winfsp-sys 的构建脚本用 bindgen 生成绑定，需要 libclang（LLVM）。
  # 编译 rfs-mounter 不需要提前安装 WinFsp（winfsp-rs 默认使用自带的导入库）。
  if [[ -z "${LIBCLANG_PATH:-}" ]]; then
    local d
    for d in "C:/Program Files/LLVM/bin" "C:/Program Files (x86)/LLVM/bin"; do
      if [[ -f "$d/libclang.dll" ]]; then export LIBCLANG_PATH="$d"; break; fi
    done
  fi
  echo "LIBCLANG_PATH=${LIBCLANG_PATH:-（未设置：若稍后报 libclang 找不到，请安装 LLVM）}"

  # 本地端：必须成功
  log "编译 windows-x86_64 rfs-provider（本机原生）"
  cargo build --release -p rfs-provider
  cp "$ROOT/target/release/rfs-provider.exe" "$out/"

  # 命令代理（装在 Windows 服务器上，和 rfs-mounter.exe 配合）：必须成功
  log "编译 windows-x86_64 rfs-run（命令代理）"
  cargo build --release -p rfs-run
  cp "$ROOT/target/release/rfs-run.exe" "$out/"

  # 服务端：完整编译输出同时写进 rfs-mounter-build.log（会随产物一起上传，失败了也在）
  log "编译 windows-x86_64 rfs-mounter（WinFsp 服务端）"
  local dll_dir="$out"
  command -v cygpath >/dev/null 2>&1 && dll_dir="$(cygpath -m "$out")"
  if WINFSP_DLL_OUTPUT_PATH="$dll_dir" cargo build --release -p rfs-mounter 2>&1 | tee "$mlog"; then
    cp "$ROOT/target/release/rfs-mounter.exe" "$out/"
    ensure_winfsp_dll "$out"
  else
    show_compile_errors "$mlog"
    if [[ "${RFS_REQUIRE_WINDOWS_MOUNTER:-0}" == "1" ]]; then
      echo "##vso[task.logissue type=error]rfs-mounter.exe 编译失败，完整编译输出见产物里的 rfs-mounter-build.log"
      echo "rfs-mounter.exe 编译失败，且 RFS_REQUIRE_WINDOWS_MOUNTER=1，终止" >&2
      exit 1
    fi
    echo "##vso[task.logissue type=warning]rfs-mounter.exe 编译失败（Windows 服务端），本次只产出 rfs-provider.exe；完整输出见 rfs-mounter-build.log"
    skip "windows-x86_64 rfs-mounter：编译失败（见上方错误摘要）"
  fi

  # 随包附带 Windows 使用说明
  [[ -f "$ROOT/BUILD-WINDOWS.md" ]] && cp "$ROOT/BUILD-WINDOWS.md" "$out/README-WINDOWS.md"

  local files="rfs-provider.exe rfs-run.exe"
  [[ -f "$out/rfs-mounter.exe" ]] && files="$files rfs-mounter.exe"
  [[ -f "$out/winfsp-x64.dll" ]] && files="$files winfsp-x64.dll"
  (cd "$out" && sha $files)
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