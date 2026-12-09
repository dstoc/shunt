#!/usr/bin/env bash
# Run on x86-64 Ubuntu 24.04, the same glibc baseline as the runtime.
set -euo pipefail
cd "$(dirname "$0")/.."
image=${1:?usage: build-container.sh IMAGE [EXPECTED_VERSION]}
target=x86_64-unknown-linux-gnu
cargo build --release --locked --target "$target" --bin shunt
context=$(mktemp -d)
trap 'rm -rf -- "$context"' EXIT
install -m 0755 "${CARGO_TARGET_DIR:-target}/$target/release/shunt" "$context/shunt"
version=$("$context/shunt" --version)
version=${version#shunt }
[[ -n "$version" && "$version" == "${2:-$version}" ]]
# Only the built executable crosses the container build boundary.
docker build --platform linux/amd64 --file Containerfile \
  --label org.opencontainers.image.source=https://github.com/dstoc/shunt \
  --label "org.opencontainers.image.revision=$(git rev-parse HEAD)" \
  --label "org.opencontainers.image.version=$version" --tag "$image" "$context"
