#!/usr/bin/env bash
set -euo pipefail

QUALITY="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/rust_quality.sh"
if ! command -v cargo >/dev/null 2>&1; then
  export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
fi

WORK="$(mktemp -d "${TMPDIR:-/tmp}/meeting-shield-lint.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT
export CARGO_NET_OFFLINE=true CARGO_TARGET_DIR="$WORK/target" CARGO_TERM_COLOR=never
cd "$WORK"
mkdir src
cat > Cargo.toml <<'EOF'
[package]
name = "lint-fixture"
version = "0.0.0"
edition = "2024"

[workspace]
EOF
touch src/lib.rs
cargo generate-lockfile

# Require the intended diagnostic. An unrelated compilation failure cannot pass.
reject() {
  echo "$2" > src/lib.rs
  if bash "$QUALITY" Cargo.toml > gate.log 2>&1 || ! grep -Fq "$1" gate.log; then
    cat gate.log >&2
    echo "expected rejection: $1" >&2
    exit 1
  fi
  echo "Rejected: $1"
}

# Swap one violation for another, then try local suppression.
bad='pub fn value(x: Option<u32>) -> u32 { x.unwrap() }'
reject 'used `unwrap()`' "$bad"
reject 'used `expect()`' 'pub fn value(x: Option<u32>) -> u32 { x.expect("present") }'
reject 'E0453' "#[allow(clippy::unwrap_used)] $bad"
reject 'E0453' "#[expect(clippy::unwrap_used)] $bad"
reject 'unused variable' '#[test] fn check() { let unused_value = 41; }'

# Cleanup must pass, including assertions that unwrap in test code.
cat > src/lib.rs <<'EOF'
pub fn value(x: Option<u32>) -> u32 { x.unwrap_or_default() }
#[test]
fn check() { assert_eq!(value("4".parse().ok()), "4".parse::<u32>().unwrap()); }
EOF
bash "$QUALITY" Cargo.toml
