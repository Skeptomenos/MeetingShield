#!/usr/bin/env bash
# Assemble an isolated, ad-hoc-signed Meeting Shield.app from the Rust binary.
#
# The bundle is written inside this repository only. Nothing is installed outside it,
# launched, notarized or published, and no user preference or login item is touched. Use
# it to check the packaged app: LSUIElement (menu bar only), the distinct `.rune` bundle
# identity, and the icon.
#
# Credentials and configuration are never bundled. The assembler reads no environment
# source, no local secret file and no user directory, and it rejects any bundle content it
# did not write. Supply any nonsecret configuration at runtime through an explicit,
# documented channel; this script has no way to embed it.
#
# Usage:
#   script/rune_app.sh                  # debug build, bundle in dist/
#   script/rune_app.sh --release        # release build
#   script/rune_app.sh --out .build     # another directory inside the repository
#   script/rune_app.sh --binary target/debug/meeting-shield
#   script/rune_app.sh --verify-only    # check an existing bundle, build nothing
#   script/rune_app.sh --no-sign        # skip signing; a signature that exists is still checked

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
cd "$ROOT"

PROFILE="debug"
OUT="dist"
VERIFY_ONLY=0
SIGN=1
BINARY_OVERRIDE=""

usage() {
  sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d' | sed 's/^# \{0,1\}//'
}

while (($# > 0)); do
  case "$1" in
    --debug) PROFILE="debug" ;;
    --release) PROFILE="release" ;;
    --out)
      shift
      [[ $# -gt 0 ]] || { echo "error: --out needs a directory" >&2; exit 2; }
      OUT="$1"
      ;;
    --binary)
      shift
      [[ $# -gt 0 ]] || { echo "error: --binary needs a path" >&2; exit 2; }
      BINARY_OVERRIDE="$1"
      ;;
    --verify-only) VERIFY_ONLY=1 ;;
    --no-sign) SIGN=0 ;;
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
[[ -f src/native.rs ]] || { echo "error: src/native.rs is missing" >&2; exit 1; }

if ! command -v cargo >/dev/null 2>&1; then
  if [[ -x "${CARGO_HOME:-$HOME/.cargo}/bin/cargo" ]]; then
    export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
  else
    echo "error: cargo not found (install Rust or add ~/.cargo/bin to PATH)" >&2
    exit 1
  fi
fi

APP_NAME="Meeting Shield"
BUNDLE_ID="com.skeptomenos.meetingshield.rune"
EXECUTABLE="MeetingShield"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
MIN_MACOS="14.0"
ICON="Resources/AppIcon.icns"

# The bundle may only contain what this script writes. A credential or configuration file
# can therefore never ride along, whatever is present in the repository or the environment.
PLIST_KEYS_ALLOWED="CFBundleDevelopmentRegion CFBundleDisplayName CFBundleExecutable \
CFBundleIconFile CFBundleIdentifier CFBundleInfoDictionaryVersion CFBundleName \
CFBundlePackageType CFBundleShortVersionString CFBundleVersion LSMinimumSystemVersion \
LSUIElement NSHighResolutionCapable NSPrincipalClass"

# One source of truth: the Rust identity. Fail loudly if the script and src/native.rs drift.
rust_bundle_id="$(sed -n 's/.*bundle_id: "\([^"]*\)".*/\1/p' src/native.rs | head -1)"
rust_display_name="$(sed -n 's/.*display_name: "\([^"]*\)".*/\1/p' src/native.rs | head -1)"
if [[ "$rust_bundle_id" != "$BUNDLE_ID" ]]; then
  echo "error: src/native.rs bundle_id '$rust_bundle_id' != '$BUNDLE_ID'" >&2
  exit 1
fi
if [[ "$rust_display_name" != "$APP_NAME" ]]; then
  echo "error: src/native.rs display_name '$rust_display_name' != '$APP_NAME'" >&2
  exit 1
fi

# Everything the script writes stays under the repository.
OUT_ABS="$(cd "$ROOT" && mkdir -p "$OUT" && cd "$OUT" && pwd -P)"
case "$OUT_ABS/" in
  "$ROOT"/*) ;;
  *)
    echo "error: --out must be inside $ROOT (got $OUT_ABS)" >&2
    exit 1
    ;;
esac

# The icon is copied verbatim into the bundle, so a symlink could import any local file, and a
# downloaded credential document saved over it would ship under a harmless name. Require both a
# regular file and the `.icns` header.
if [[ -e "$ICON" || -L "$ICON" ]]; then
  if [[ ! -f "$ICON" || -L "$ICON" ]]; then
    echo "error: $ICON must be a regular file inside the repository, not a symlink" >&2
    exit 1
  fi
  if [[ "$(head -c 4 "$ICON")" != "icns" ]]; then
    echo "error: $ICON is not an .icns icon; refusing to package its content" >&2
    exit 1
  fi
fi

# Verify the bundle contains exactly the files this script writes. Anything else, and in
# particular any configuration or credential file, is a packaging defect.
verify_bundle_layout() {
  local app="$1" rel
  while IFS= read -r rel; do
    case "$rel" in
      Contents | Contents/MacOS | Contents/Resources | Contents/_CodeSignature) ;;
      *)
        echo "error: bundle contains an unexpected directory: $rel" >&2
        return 1
        ;;
    esac
  done < <(cd "$app" && find . -mindepth 1 -type d | sed 's|^\./||' | LC_ALL=C sort)

  while IFS= read -r rel; do
    if [[ -L "$app/$rel" ]]; then
      echo "error: bundle contains a symlink: $rel" >&2
      return 1
    fi
    case "$rel" in
      Contents/Info.plist | "Contents/MacOS/$EXECUTABLE" | "Contents/Resources/AppIcon.icns" | Contents/_CodeSignature/CodeResources) ;;
      *)
        echo "error: bundle contains an unexpected file: $rel" >&2
        echo "       only the executable, Info.plist, the icon and the code signature are permitted" >&2
        return 1
        ;;
    esac
  done < <(cd "$app" && find . -mindepth 1 \( -type f -o -type l \) | sed 's|^\./||' | LC_ALL=C sort)
}

# Reject an Info.plist key outside the packaged set. A credential key cannot be added.
verify_plist_keys() {
  local plist="$1" key seen=0
  plutil -lint "$plist" >/dev/null
  while IFS= read -r key; do
    seen=1
    case " $PLIST_KEYS_ALLOWED " in
      *" $key "*) ;;
      *)
        echo "error: Info.plist contains a key packaging does not permit: $key" >&2
        return 1
        ;;
    esac
  done < <(plutil -p "$plist" | sed -n 's/^  "\([^"]*\)" =>.*/\1/p')
  if [[ "$seen" -eq 0 ]]; then
    echo "error: could not read any key from $plist" >&2
    return 1
  fi
}

# The icon is the only bundled file copied verbatim, so it is also the only one whose content the
# layout check cannot vouch for. Require the `.icns` header: a downloaded credential document
# swapped in under that name must be refused, whether or not the bundle was re-signed around it.
verify_bundle_icon() {
  local icon="$1"
  [[ -e "$icon" ]] || return 0
  if [[ "$(head -c 4 "$icon")" != "icns" ]]; then
    echo "error: bundle icon is not an .icns icon: ${icon#"$APP"/}" >&2
    return 1
  fi
}

if [[ "$VERIFY_ONLY" -eq 0 && -z "$BINARY_OVERRIDE" ]]; then
  echo "==> building meeting-shield ($PROFILE)"
  cargo build --profile "$PROFILE" --bin meeting-shield
fi

TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
BINARY="${BINARY_OVERRIDE:-$TARGET_DIR/$PROFILE/meeting-shield}"
[[ -x "$BINARY" ]] || { echo "error: binary not found: $BINARY" >&2; exit 1; }
BINARY="$(cd "$(dirname "$BINARY")" && pwd -P)/$(basename "$BINARY")"
case "$BINARY" in
  "$ROOT"/*) ;;
  *)
    echo "error: --binary must resolve inside $ROOT (got $BINARY)" >&2
    exit 1
    ;;
esac

APP="$OUT_ABS/$APP_NAME.app"
CONTENTS="$APP/Contents"
PLIST="$CONTENTS/Info.plist"

if [[ "$VERIFY_ONLY" -eq 0 ]]; then
  echo "==> assembling $APP"
  rm -rf "$APP"
  mkdir -p "$CONTENTS/MacOS" "$CONTENTS/Resources"

  install -m 755 "$BINARY" "$CONTENTS/MacOS/$EXECUTABLE"
  if [[ -f "$ICON" ]]; then
    install -m 644 "$ICON" "$CONTENTS/Resources/AppIcon.icns"
  fi

  cat >"$PLIST" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleDisplayName</key>
  <string>$APP_NAME</string>
  <key>CFBundleExecutable</key>
  <string>$EXECUTABLE</string>
  <key>CFBundleIconFile</key>
  <string>AppIcon</string>
  <key>CFBundleIdentifier</key>
  <string>$BUNDLE_ID</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>$APP_NAME</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>$VERSION</string>
  <key>CFBundleVersion</key>
  <string>$VERSION</string>
  <key>LSMinimumSystemVersion</key>
  <string>$MIN_MACOS</string>
  <key>LSUIElement</key>
  <true/>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSPrincipalClass</key>
  <string>NSApplication</string>
</dict>
</plist>
PLIST

  if [[ "$SIGN" -eq 1 ]]; then
    echo "==> signing (ad hoc)"
    codesign --force --sign - --identifier "$BUNDLE_ID" "$APP"
  else
    echo "==> signing skipped"
  fi
fi

echo "==> verifying"
verify_plist_keys "$PLIST"
verify_bundle_layout "$APP"
verify_bundle_icon "$APP/Contents/Resources/AppIcon.icns"
[[ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$PLIST")" == "$BUNDLE_ID" ]]
[[ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$PLIST")" == "$EXECUTABLE" ]]
[[ "$(/usr/libexec/PlistBuddy -c 'Print :LSUIElement' "$PLIST")" == "true" ]]
[[ -x "$APP/Contents/MacOS/$EXECUTABLE" ]]
file "$APP/Contents/MacOS/$EXECUTABLE" | grep -q 'Mach-O'
# A signature record that exists must verify, even when signing is skipped: --no-sign stops new
# signing, it does not bless a record that was never produced or has been disturbed.
if [[ "$SIGN" -eq 1 || -e "$CONTENTS/_CodeSignature" ]]; then
  codesign --verify --strict "$APP"
fi

echo "bundle: $APP"
echo "bundle id: $BUNDLE_ID (LSUIElement, min macOS $MIN_MACOS, version $VERSION)"
echo "executable: $APP/Contents/MacOS/$EXECUTABLE ($(du -h "$APP/Contents/MacOS/$EXECUTABLE" | cut -f1))"
echo "not installed, not launched, not notarized"
