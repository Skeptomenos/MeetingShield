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
python3 -B "$(dirname "$QUALITY")/test_check_rust_exceptions.py"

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
reject 'clippy::unreachable' 'pub fn value() -> u32 { unreachable!() }'
reject 'clippy::panic' 'pub fn value() -> u32 { panic!("missing") }'
reject 'clippy::todo' 'pub fn value() -> u32 { todo!() }'
reject 'clippy::unimplemented' 'pub fn value() -> u32 { unimplemented!() }'
reject 'clippy::dbg-macro' 'pub fn value() -> u32 { dbg!(42) }'
reject 'E0453' "#[allow(clippy::unwrap_used)] $bad"
reject 'E0453' "#[expect(clippy::unwrap_used)] $bad"
reject 'unused variable' '#[test] fn check() { let unused_value = 41; }'
reject 'unexpected lint suppression' '#[allow(dead_code)] fn hidden() {}'
reject 'unexpected lint suppression' '#[allow // reason
(dead_code)] fn hidden() {}'
reject 'unexpected lint suppression' '#![cfg_attr(not(test), allow(unused))] pub fn visible() {}'

# Cleanup must pass, including assertions that unwrap in test code.
cat > src/lib.rs <<'EOF'
pub fn value(x: Option<u32>) -> u32 { x.unwrap_or_default() }
#[test]
fn check() { assert_eq!(value("4".parse().ok()), "4".parse::<u32>().unwrap()); }
EOF
bash "$QUALITY" Cargo.toml

# Test the one legacy identity separately from Clippy, including inactive source.
PYTHONPATH="$(dirname "$QUALITY")" python3 -B - <<'PY'
from pathlib import Path
from check_rust_exceptions import check, PICKER

root = Path("picker")
path = root / "src/native/desktop_json.rs"
path.parent.mkdir(parents=True)
path.write_text("\n" + PICKER)
check(root, True)
for changed, reason in [
    ("", "stale"),
    (PICKER.replace("pick()", "other()"), "unexpected"),
    (PICKER.replace("result_unit_err", "dead_code"), "unexpected"),
    (PICKER + "\n" + PICKER, "unexpected"),
    (PICKER + "\n#[allow /* comment */ (unused)]", "unexpected"),
]:
    path.write_text("\n" + changed)
    try:
        check(root, True)
    except SystemExit as error:
        if reason not in str(error):
            raise
    else:
        raise SystemExit("picker exception accepted changed identity")
path.write_text("")
check(root, False)
PY
