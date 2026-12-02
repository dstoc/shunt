#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

cargo fmt --all --check
cargo fmt --manifest-path policy/guest/Cargo.toml --check
cargo clippy --manifest-path policy/guest/Cargo.toml --locked --target wasm32-unknown-unknown --target-dir "${CARGO_TARGET_DIR:-target}/policy-guest" -- -D warnings
cargo clippy --workspace --locked --all-targets --all-features -- -D warnings
cargo test --workspace --locked --all-features
