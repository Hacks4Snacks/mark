#!/usr/bin/env bash
# mark launcher: builds the Rust release binary and starts the local server.
set -euo pipefail
cd "$(dirname "$0")"

if ! command -v cargo >/dev/null 2>&1; then
  echo "mark: Rust toolchain (cargo) not found. Install from https://rustup.rs" >&2
  exit 1
fi

CARGO_ARGS=(--release --bin mark)
if [ "${MARK_SKIP_SEMANTIC:-0}" = "1" ]; then
  CARGO_ARGS+=(--no-default-features)
fi
if [[ "${MARK_ENABLE_COPILOT:-0}" = "1" ]]; then
  CARGO_ARGS+=(--features copilot)
fi

cargo build "${CARGO_ARGS[@]}"
exec ./target/release/mark "$@"
