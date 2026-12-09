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

# 1. All workspace library tests (shunt, shunt-mcp, shunt-policy) and policy integration tests.
cargo test --lib --workspace --locked --all-features
cargo test -p shunt-policy --tests --locked --all-features

# 2. Full CLI 1-request/0-request contract suite and checkout hygiene.
cargo test --test tracer_config --test tracer_checkout --locked --all-features

# 3. In-process HTTP router, CLI help, auth, client, cursor, and reference unit tests.
cargo test --bin shunt --locked --all-features -- \
  server::router_tests \
  cli_help \
  auth:: \
  client:: \
  issue_reference:: \
  opaque_cursor:: \
  workspace::

# 4. High-signal real-binary end-to-end tracer smoke tests (full CLI+runner+executor
#    flow, health probes, cross-instance isolation, and held-restore fencing).
cargo test --test tracer --locked --all-features -- --exact \
  real_cli_runner_executor_survive_lost_delivery_and_acknowledgements \
  health::probes_report_api_availability_with_no_runner_or_resolvable_source \
  integration_issue_metadata::integration_grants_do_not_cross_instance_boundaries \
  restore::held_restore_rejects_an_admitted_runs_first_completion_but_allows_settlement
