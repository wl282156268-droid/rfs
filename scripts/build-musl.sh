#!/usr/bin/env bash
# ============================================================================
# build-musl.sh —— 编译 Alpine 服务器可用的 musl 静态版 rfs-mounter / rfs-provider
#
# 产物：<项目根>/dist/rfs-mounter、<项目根>/dist/rfs-provider
# 目标架构：x86_64（linux/amd64），与服务器 47.251.90.60 一致。
#   宿主机是 arm64，所以必须显式指定 --platform linux/amd64，否则会编出 aarch64 版本。
#
# 用法（项目根目录或任意目录均可）：
#   bash scripts/build-musl.sh
#
# 依赖：Docker。首次运行会拉取 rust:alpine 镜像，并在 amd64 模拟下编译，耗时较长（数分钟）。
# 容器固定命名为 rfs-musl；编译缓存存放在卷 rfs-musl-target，重复编译会快很多。
# ============================================================================
set -euo pipefail

cd "$(dirname "$0")/.."
ROOT="$PWD"
OUT="$ROOT/dist"
mkdir -p "$OUT"

docker rm -f rfs-musl >/dev/null 2>&1 || true

docker run --name rfs-musl --platform linux/amd64 \
  -v "$ROOT":/src:ro \
  -v rfs-musl-target:/tgt \
  -v "$OUT":/out \
  -w /src \
  docker.m.daocloud.io/library/rust:alpine sh -c '
    set -e
    apk add --no-cache musl-dev >/dev/null
    CARGO_TARGET_DIR=/tgt cargo build --release -p rfs-mounter -p rfs-provider
    cp /tgt/release/rfs-mounter /tgt/release/rfs-provider /out/
  '

docker rm -f rfs-musl >/dev/null 2>&1 || true

echo "--- 产物"
ls -la "$OUT/rfs-mounter" "$OUT/rfs-provider"
echo "--- 架构（应为 x86-64）"
docker run --rm --platform linux/amd64 -v "$OUT":/out docker.m.daocloud.io/library/alpine:3.20 sh -c 'apk add --no-cache file >/dev/null 2>&1; file /out/rfs-mounter /out/rfs-provider'
echo "--- sha256"
(cd "$OUT" && shasum -a 256 rfs-mounter rfs-provider)
