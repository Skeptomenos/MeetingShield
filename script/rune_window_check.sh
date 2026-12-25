#!/usr/bin/env bash
# Isolated native window check: every surface renders at its own window size, in `--demo` mode,
# under a throwaway home.
#
# This is the production-phase guard for the native window sizes. It never runs the production
# path: `--demo` is mandatory, the render is headless (`--snap`), and HOME, CFFIXED_USER_HOME and
# TMPDIR all point inside a temporary directory, so no real preference, cache, login item,
# notification or browser can be reached. A headless run creates no tray, no overlay and no
# window server surface.
#
# Verify the requested content and interactive controls within the rendered viewport.
#
# Usage:
#   script/rune_window_check.sh                 # all surfaces, including scrolled Settings
#   script/rune_window_check.sh --surface alert # one surface
#   script/rune_window_check.sh --keep          # keep the artifacts and print their path

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

SURFACE=""
KEEP=0
SURFACES=(agenda agenda-stale alert alert-stress alert-timeline compact fallback settings settings-multiclient)

usage() {
  sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d' | sed 's/^# \{0,1\}//'
}

while (($# > 0)); do
  case "$1" in
    --surface)
      shift
      [[ $# -gt 0 ]] || { echo "error: --surface needs a name" >&2; exit 2; }
      SURFACE="$1"
      SURFACES=("$SURFACE")
      ;;
    --keep) KEEP=1 ;;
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
[[ -f src/state.rs ]] || { echo "error: src/state.rs is missing" >&2; exit 1; }

if ! command -v cargo >/dev/null 2>&1; then
  if [[ -x "${CARGO_HOME:-$HOME/.cargo}/bin/cargo" ]]; then
    export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
  else
    echo "error: cargo not found (install Rust or add ~/.cargo/bin to PATH)" >&2
    exit 1
  fi
fi

echo "==> building meeting-shield (debug)"
cargo build --locked --offline --bin meeting-shield

BINARY="${CARGO_TARGET_DIR:-$ROOT/target}/debug/meeting-shield"
[[ -x "$BINARY" ]] || { echo "error: binary not found: $BINARY" >&2; exit 1; }

WORK="$(mktemp -d "${TMPDIR:-/tmp}/meeting-shield-window.XXXXXX")"
cleanup() {
  if [[ "$KEEP" -eq 0 ]]; then
    rm -rf "$WORK"
  fi
}
trap cleanup EXIT
mkdir -p "$WORK/home" "$WORK/tmp"

fail() {
  echo "error: $1" >&2
  echo "kept $WORK for inspection" >&2
  KEEP=1
  exit 1
}

# One source of truth for the window sizes: the surface sizes in state.rs.
expected_size() {
  local name="$1"
  sed -n "s/.*pub const ${name}: (f32, f32) = (\([0-9.]*\), \([0-9.]*\));/\1 \2/p" src/state.rs |
    head -1 |
    awk '{ printf "%.0fx%.0f\n", $1, $2 }'
}

const_for() {
  case "$1" in
    agenda) echo AGENDA ;;
    alert) echo ALERT ;;
    fallback) echo FALLBACK ;;
    settings) echo SETTINGS ;;
    *) echo "" ;;
  esac
}

render() {
  local base="$1" actual
  shift
  HOME="$WORK/home" CFFIXED_USER_HOME="$WORK/home" TMPDIR="$WORK/tmp" \
    "$BINARY" --demo "$@" --snap "$base.png" --tree "$base.tree.json" --scale 1 --settle ||
    fail "${base##*/} did not render headlessly"
  [[ -s "$base.png" && -s "$base.tree.json" ]] || fail "missing artifacts for ${base##*/}"
  head -c 8 "$base.png" | od -An -tx1 | tr -d ' \n' | grep -q '^89504e470d0a1a0a' ||
    fail "${base##*/} screenshot is not a PNG"
  actual="$(sips -g pixelWidth -g pixelHeight "$base.png" | awk '/pixelWidth/{w=$2}/pixelHeight/{h=$2}END{print w"x"h}')"
  [[ "$actual" == "$expected" ]] || fail "${base##*/} rendered ${actual} instead of ${expected}"
  echo "    ${base##*/}.png ${actual}, tree $(wc -c <"$base.tree.json" | tr -d ' ') bytes"
}

for surface in "${SURFACES[@]}"; do
  if [[ "$surface" == agenda || "$surface" == agenda-stale ]]; then
    expected="$(expected_size AGENDA)"
    scene="$surface"
    if [[ "$surface" == agenda ]]; then scene=agenda-normal; fi
    args=(--surface agenda --scene "$scene")
  elif [[ "$surface" == settings-multiclient ]]; then
    expected="$(expected_size SETTINGS)"
    args=(--surface settings --scene settings-multiclient)
  elif [[ "$surface" == compact || "$surface" == alert-stress || "$surface" == alert-timeline ]]; then
    expected=900x720
    if [[ "$surface" == alert-timeline ]]; then expected=1440x900; fi
    if [[ "$surface" == compact ]]; then expected=470x304; fi
    args=(--surface alert --scene "$surface" --size "$expected")
  else
    const="$(const_for "$surface")"
    [[ -n "$const" ]] || fail "unknown surface: $surface"
    expected="$(expected_size "$const")"
    [[ -n "$expected" ]] || fail "could not read size::$const from src/state.rs"
    args=(--surface "$surface")
  fi

  tree="$WORK/$surface.tree.json"

  echo "==> $surface (expected ${expected//x/ × } pt at scale 1, isolated home)"
  render "$WORK/$surface" "${args[@]}"
  checks=("$surface" "$tree" "$expected")
  if [[ "$surface" == settings-multiclient ]]; then
    tap='{"t":0.05,"type":"tap","key":"add-toggle"}'
    for step in adding scrolled; do
      base="$WORK/$surface-$step"
      events="[$tap]"
      if [[ "$step" == scrolled ]]; then
        events="[$tap,{\"t\":0.5,\"type\":\"wheel\",\"x\":450,\"y\":300,\"dy\":-600}]"
      fi
      echo "$events" > "$base.json"
      render "$base" "${args[@]}" --script "$base.json"
      checks+=("$base.tree.json")
    done
  fi
  python3 script/check_rune_surface.py "${checks[@]}" ||
    fail "$surface failed the visible content and action checks"
  if [[ "$surface" == agenda-stale ]]; then
    base="$WORK/agenda-stale-expanded"
    echo '[{"t":0.05,"type":"tap","key":"status-warning"}]' > "$base.json"
    render "$base" "${args[@]}" --script "$base.json"
    python3 script/check_rune_surface.py agenda-stale-expanded "$base.tree.json" "$expected" ||
      fail "expanded agenda warning hides the next meeting or its actions"
    # The stale scene covers refresh and settings. Combine account and notification
    # failures in the synthetic runtime to exercise the two issue-specific shortcuts.
    cargo test --locked --offline --test surfaces expanded_agenda_warning_keeps_both_remedies_and_join_in_view -- --exact
  fi
  if [[ "$surface" == settings ]]; then
    base="$WORK/settings-manual"
    echo '[{"t":0.05,"type":"tap","key":"add-toggle"}]' > "$base.json"
    render "$base" "${args[@]}" --script "$base.json"
    python3 script/check_rune_surface.py settings-manual "$base.tree.json" "$expected" ||
      fail "Settings manual entry is not reachable"
  fi

done

echo "==> isolation envelope"
writes="$(find "$WORK" -type f | wc -l | tr -d ' ')"
echo "    files under the throwaway home: $writes (all inside $WORK)"
echo "    --demo only, headless, no tray, login item, notification, browser or user data"

if [[ "$KEEP" -eq 1 ]]; then
  echo "kept: $WORK"
fi
