#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

cargo fmt --all --check
cargo clippy --workspace --locked --all-targets --all-features -- -D warnings

# Use RAM-backed tmpfs for temporary test databases when available on Linux so
# production PRAGMA synchronous=FULL stays intact without virtualized-disk fsync stalls.
if [[ -z "${TMPDIR:-}" && -d /dev/shm && -w /dev/shm ]]; then
  if ! grep -Eq ' /dev/shm [^ ]+ [^ ]*noexec' /proc/mounts 2>/dev/null; then
    export TMPDIR=/dev/shm
  fi
fi

cargo test --workspace --locked --all-features
