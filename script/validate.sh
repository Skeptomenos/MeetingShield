#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
case "${1:-}" in
  ""|--runtime-only|--legacy-swift-runtime) MODE="${1:-default}" ;;
  *) echo "usage: $0 [--runtime-only|--legacy-swift-runtime]" >&2; exit 2 ;;
esac
[[ $# -le 1 ]] || exit 2

stage() {
  echo ""
  echo "==> gate stage: $1"
}

fail() {
  echo "GATE FAILED: $1" >&2
  exit 1
}

if ! command -v cargo >/dev/null 2>&1; then
  export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
fi
mkdir -p "$ROOT_DIR/.build"

rune_runtime() {
  stage "Rune native demo fallback"
  local run
  run="$(mktemp -d "$ROOT_DIR/.build/rune-runtime.XXXXXX")"
  "$ROOT_DIR/script/rune_app.sh" --out "$run"
  "$ROOT_DIR/script/assert_runtime_fallback.sh" --rune --app-bundle "$run/Meeting Shield.app" \
    --output-dir "$run/evidence" --scenario all
}

if [[ "$MODE" == --runtime-only ]]; then
  rune_runtime
  exit 0
fi

stage "Rust format and lint regression tests"
bash "$ROOT_DIR/script/test_validation_runtime.sh" || fail "runtime selection regression"
bash "$ROOT_DIR/script/test_rune_app.sh" || fail "Rune packaging regression"
cargo fmt --manifest-path "$ROOT_DIR/engine/Cargo.toml" --check || fail "engine formatting"
cargo fmt --manifest-path "$ROOT_DIR/Cargo.toml" --check || fail "app formatting"
bash "$ROOT_DIR/script/test_rust_quality.sh" || fail "Rust lint regression tests"

stage "Swift production restrictions"
SWIFT_HOST="$(dirname "$(xcrun -f swiftc)")/../lib/swift/host"
(cd "$ROOT_DIR" && swift -I "$SWIFT_HOST" -L "$SWIFT_HOST" script/swift_quality.swift) || fail "Swift forced operations"

stage "Rust engine"
# The standalone library ignores Cargo.lock. Resolve it once before locked linting.
cargo test --manifest-path "$ROOT_DIR/engine/Cargo.toml" || fail "engine tests"
bash "$ROOT_DIR/script/rust_quality.sh" "$ROOT_DIR/engine/Cargo.toml" || fail "engine lint"

stage "Rune app"
bash "$ROOT_DIR/script/rust_quality.sh" "$ROOT_DIR/Cargo.toml" || fail "app lint"
cargo test --locked --manifest-path "$ROOT_DIR/Cargo.toml" || fail "app tests"

stage "Rune headless demo surfaces"
python3 -B "$ROOT_DIR/script/test_check_rune_surface.py" || fail "Rune surface regression tests"
bash "$ROOT_DIR/script/rune_window_check.sh" || fail "Rune demo surface checks"
rune_runtime

stage "build"
swift build --package-path "$ROOT_DIR" || fail "swift build failed"

stage "test"
TEST_USER_HOME="$(mktemp -d "$ROOT_DIR/.build/test-home.XXXXXX")"
CFFIXED_USER_HOME="$TEST_USER_HOME" swift test --package-path "$ROOT_DIR" || fail "swift test failed"

stage "Swift isolated smoke"
SWIFT_DIR="$(mktemp -d "$ROOT_DIR/.build/swift-validation.XXXXXX")"
APP_BUNDLE="$SWIFT_DIR/MeetingShield.app"
APP_BINARY="$APP_BUNDLE/Contents/MacOS/MeetingShield"
INFO_PLIST="$APP_BUNDLE/Contents/Info.plist"
"$ROOT_DIR/script/assemble_app.sh" --skip-local-credentials --validation-dir "$SWIFT_DIR" >/dev/null || fail "app bundle assembly failed"
[[ -x "$APP_BINARY" ]] || fail "assembled bundle is missing executable at $APP_BINARY"

SMOKE_USER_HOME="$(mktemp -d "$ROOT_DIR/.build/smoke-home.XXXXXX")"
SMOKE_OUTPUT="$(HOME="$SMOKE_USER_HOME" CFFIXED_USER_HOME="$SMOKE_USER_HOME" TMPDIR="$SMOKE_USER_HOME" "$APP_BINARY" --smoke-test 2>/dev/null)" || fail "smoke binary exited non-zero"
if [[ "$SMOKE_OUTPUT" != *"Meeting Shield smoke launch OK"* ]]; then
  fail "smoke output missing marker. got: $SMOKE_OUTPUT"
fi

if [[ "$MODE" == --legacy-swift-runtime ]]; then
  stage "Opt-in legacy Swift runtime fallback"
  "$ROOT_DIR/script/assert_runtime_fallback.sh" --legacy-swift --app-bundle "$APP_BUNDLE" --output-dir "$SWIFT_DIR/evidence" --scenario all
fi

stage "drift"
for doc_cmd in "script/validate.sh" "script/build_and_run.sh" "script/assemble_app.sh" "script/assert_runtime_fallback.sh"; do
  [[ -x "$ROOT_DIR/$doc_cmd" ]] || fail "documented command missing or not executable: $doc_cmd"
done
grep -q "validate.sh" "$ROOT_DIR/AGENTS.md" || fail "AGENTS.md does not reference script/validate.sh"
if /usr/libexec/PlistBuddy -c "Print :MSGoogleOAuthClientID" "$INFO_PLIST" >/dev/null 2>&1; then
  fail "credential-free smoke bundle contains MSGoogleOAuthClientID"
fi
if /usr/libexec/PlistBuddy -c "Print :MSGoogleOAuthClientSecret" "$INFO_PLIST" >/dev/null 2>&1; then
  fail "credential-free smoke bundle contains MSGoogleOAuthClientSecret"
fi
HOME_PATH_PATTERN='/Users/'
if grep -rn "$HOME_PATH_PATTERN" "$ROOT_DIR/Sources" "$ROOT_DIR/script" --include="*.swift" --include="*.sh" --exclude="validate.sh" 2>/dev/null; then
  fail "machine-specific absolute path found in Sources/ or script/"
fi

echo ""
echo "GATE PASSED: Rust format, lint, tests, Rune demo surfaces and native fallback; Swift build, tests, isolated smoke and drift."
