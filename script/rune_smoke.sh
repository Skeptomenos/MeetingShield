#!/usr/bin/env bash
# Headless render check for the Rust executable, with an isolated home.
#
# Runs the debug binary's Rune tooling (`--snap`, `--tree`) in explicit `--demo` mode against a
# throwaway HOME, so no preference, cache, reminder or login-item state of the real user is read
# or written, and the production engine is never started. Writes only under a temporary
# directory, unless --keep is passed.
#
# Usage:
#   script/rune_smoke.sh                 # snap + tree, then delete the output
#   script/rune_smoke.sh --keep          # keep the artifacts and print their path
#   script/rune_smoke.sh --size 480x360  # window size for the render
#   script/rune_smoke.sh --scene agenda  # a named scene, when the app registers one

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

SIZE="420x520"
SCENE=""
KEEP=0

usage() {
  sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d' | sed 's/^# \{0,1\}//'
}

while (($# > 0)); do
  case "$1" in
    --keep) KEEP=1 ;;
    --size)
      shift
      [[ $# -gt 0 ]] || { echo "error: --size needs WIDTHxHEIGHT" >&2; exit 2; }
      SIZE="$1"
      ;;
    --scene)
      shift
      [[ $# -gt 0 ]] || { echo "error: --scene needs a name" >&2; exit 2; }
      SCENE="$1"
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
  shift
done

[[ -f Cargo.toml ]] || { echo "error: run from the meeting-shield package (no Cargo.toml)" >&2; exit 1; }

if ! command -v cargo >/dev/null 2>&1; then
  if [[ -x "${CARGO_HOME:-$HOME/.cargo}/bin/cargo" ]]; then
    export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
  else
    echo "error: cargo not found (install Rust or add ~/.cargo/bin to PATH)" >&2
    exit 1
  fi
fi

echo "==> building meeting-shield (debug)"
cargo build --bin meeting-shield

BINARY="${CARGO_TARGET_DIR:-$ROOT/target}/debug/meeting-shield"
[[ -x "$BINARY" ]] || { echo "error: binary not found: $BINARY" >&2; exit 1; }

WORK="$(mktemp -d "${TMPDIR:-/tmp}/meeting-shield-smoke.XXXXXX")"
cleanup() {
  if [[ "$KEEP" -eq 0 ]]; then
    rm -rf "$WORK"
  fi
}
trap cleanup EXIT

mkdir -p "$WORK/home" "$WORK/tmp"
SNAP="$WORK/screen.png"
TREE="$WORK/tree.json"

# `--demo` is mandatory: the default executable is production and must never run in a check.
ARGS=(--demo --snap "$SNAP" --tree "$TREE" --size "$SIZE" --settle)
if [[ -n "$SCENE" ]]; then
  ARGS+=(--scene "$SCENE")
fi

echo "==> rendering headlessly (HOME=$WORK/home, $SIZE${SCENE:+, scene $SCENE})"
# CFFIXED_USER_HOME is the macOS Foundation switch; HOME covers the Rust std path.
if ! HOME="$WORK/home" CFFIXED_USER_HOME="$WORK/home" TMPDIR="$WORK/tmp" "$BINARY" "${ARGS[@]}"; then
  echo "error: headless run failed" >&2
  if [[ "$KEEP" -eq 0 ]]; then
    KEEP=1
    echo "kept $WORK for inspection" >&2
  fi
  exit 1
fi

fail() {
  echo "error: $1" >&2
  echo "kept $WORK for inspection" >&2
  KEEP=1
  exit 1
}

[[ -s "$SNAP" ]] || fail "no screenshot was rendered at $SNAP"
[[ -s "$TREE" ]] || fail "no element tree was written at $TREE"
head -c 8 "$SNAP" | od -An -tx1 | tr -d ' \n' | grep -q '^89504e470d0a1a0a' || fail "the screenshot is not a PNG"

echo "screenshot: $SNAP ($(wc -c <"$SNAP" | tr -d ' ') bytes)"
echo "element tree: $TREE ($(wc -c <"$TREE" | tr -d ' ') bytes)"
echo "isolated home: $WORK/home (untouched by the real app state)"

if [[ "$KEEP" -eq 1 ]]; then
  echo "kept: $WORK"
fi
