#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 1 ]]; then
  echo "usage: $0 path/to/Cargo.toml" >&2
  exit 2
fi

if ! command -v cargo >/dev/null 2>&1; then
  export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
fi

echo "==> Rust warnings (all targets): $1"
cargo clippy --locked --manifest-path "$1" --all-targets -- -D warnings

# Test assertions can unwrap. Forbid these constructs in shipped code, even under #[allow].
FORBID=(
  -F clippy::unwrap_used
  -F clippy::expect_used
  -F clippy::panic
  -F clippy::unreachable
  -F clippy::todo
  -F clippy::unimplemented
  -F clippy::dbg_macro
)

echo "==> Rust production restrictions: $1"
cargo clippy --locked --manifest-path "$1" -- -D warnings "${FORBID[@]}"
python3 -B "$(dirname "${BASH_SOURCE[0]}")/check_rust_exceptions.py" "$1"
