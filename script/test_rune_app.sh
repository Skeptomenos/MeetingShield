#!/usr/bin/env bash
# Synthetic packaging regression tests for script/rune_app.sh.
#
# Every fixture is created in a throwaway directory. The test builds no real Rune binary, reads
# no user file, uses no credential, installs nothing and launches nothing. A compiled stand-in
# Mach-O executable and a synthetic marker string stand in for the app and for a secret. A
# synthetic desktop OAuth client export, under Google's typical download name, stands in for the
# downloaded credential JSON that must never be packaged.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
ASSEMBLER="$HERE/rune_app.sh"
[[ -x "$ASSEMBLER" ]] || { echo "error: missing $ASSEMBLER" >&2; exit 1; }

WORK="$(mktemp -d "${TMPDIR:-/tmp}/meeting-shield-rune-app.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT
FAILED=0

pass() { echo "ok - $1"; }
fail() { echo "not ok - $1"; FAILED=1; }

# A marker that is obviously synthetic. It must never reach a bundle.
MARKER="SYNTHETIC-NOT-A-CREDENTIAL-MARKER"
export MEETING_SHIELD_GOOGLE_CLIENT_ID="$MARKER"
export MEETING_SHIELD_GOOGLE_CLIENT_SECRET="$MARKER"

# The name Google gives a downloaded desktop OAuth client export, with a synthetic id and secret.
OAUTH_NAME="client_secret_000000000000-syntheticnotarealkey.apps.googleusercontent.com.json"
OAUTH_JSON="{\"installed\":{\"client_id\":\"000000000000-syntheticnotarealkey.apps.googleusercontent.com\",\"client_secret\":\"$MARKER\"}}"

# A cargo that fails if the assembler tries to build. Packaging tests must use --binary.
mkdir -p "$WORK/path"
cat >"$WORK/path/cargo" <<'STUB'
#!/usr/bin/env bash
echo "error: unexpected cargo invocation in a packaging test" >&2
exit 99
STUB
chmod +x "$WORK/path/cargo"
export PATH="$WORK/path:$PATH"

# Build a stand-in Mach-O executable. It is never run.
cat >"$WORK/stand-in.c" <<'C'
int main(void) { return 0; }
C
build_binary() {
  mkdir -p "$(dirname "$1")"
  cc -o "$1" "$WORK/stand-in.c"
}

make_fixture() {
  local fix="$1"
  mkdir -p "$fix/script" "$fix/src" "$fix/Resources" "$fix/build" "$fix/.local"
  cp "$ASSEMBLER" "$fix/script/rune_app.sh"
  chmod +x "$fix/script/rune_app.sh"
  cat >"$fix/Cargo.toml" <<'TOML'
[package]
name = "meeting-shield"
version = "9.9.9"
edition = "2024"
TOML
  cat >"$fix/src/native.rs" <<'RS'
// Synthetic fixture for the packaging tests.
pub struct Identity { pub bundle_id: &'static str, pub display_name: &'static str }
pub const IDENTITY: Identity = Identity {
    bundle_id: "com.skeptomenos.meetingshield.rune",
    display_name: "Meeting Shield",
};
RS
  # A synthetic .icns. Only the header is meaningful here; the file is never read as an image.
  printf 'icns\000\000\000\010synthetic icon bytes\n' >"$fix/Resources/AppIcon.icns"
  build_binary "$fix/build/meeting-shield"
  # Synthetic sources the assembler must ignore. Never real credentials.
  printf '%s\n' "$MARKER" >"$fix/.local/google-oauth-client-id"
  printf '%s\n' "$MARKER" >"$fix/.local/google-oauth-client-secret"
  printf '{"client_secret": "%s"}\n' "$MARKER" >"$fix/config.json"
  # The desktop OAuth client export a user downloads, under its typical name, in every place a
  # user or a tool might leave it. The assembler must never copy one into a bundle.
  local dir
  for dir in . .local Resources Resources/oauth src downloads; do
    mkdir -p "$fix/$dir"
    printf '%s\n' "$OAUTH_JSON" >"$fix/$dir/$OAUTH_NAME"
  done
}

run_assembler() {
  local fix="$1"
  shift
  (cd "$fix" && "$fix/script/rune_app.sh" "$@")
}

bundle_files() {
  local app="$1"
  (cd "$app" && find . -mindepth 1 \( -type f -o -type l \) | sed 's|^\./||' | LC_ALL=C sort)
}

plist_keys() {
  local plist="$1"
  plutil -p "$plist" | sed -n 's/^  "\([^"]*\)" =>.*/\1/p' | LC_ALL=C sort
}

contains_marker() {
  local path="$1"
  grep -a -R -F -q -- "$MARKER" "$path"
}

# Write the synthetic desktop OAuth export at a path inside a bundle, creating parents.
plant_oauth_json() {
  local app="$1" rel="$2"
  mkdir -p "$(dirname "$app/$rel")"
  printf '%s\n' "$OAUTH_JSON" >"$app/$rel"
}

# Require verify-only to reject a bundle. An empty expectation accepts any error; otherwise the
# error must name the planted path, which proves the layout check and not an incidental failure.
expect_verify_failure() {
  local label="$1" fix="$2" out="$3" expect="$4"
  shift 4
  if run_assembler "$fix" --verify-only --binary "$fix/build/meeting-shield" --out "$out" "$@" \
    >"$WORK/oauth.log" 2>&1; then
    fail "$label"
    return 0
  fi
  if [[ -n "$expect" ]] && ! grep -Fq -- "$expect" "$WORK/oauth.log"; then
    cat "$WORK/oauth.log" >&2
    fail "$label (refused for the wrong reason)"
    return 0
  fi
  pass "$label"
}

# ---------------------------------------------------------------------------------------------
# 1. Default assembly: credential-free, minimal, verifiable, repeatable.
# ---------------------------------------------------------------------------------------------
FIX="$WORK/fixture"
make_fixture "$FIX"
OUT="$FIX/.out/default"

if run_assembler "$FIX" --binary "$FIX/build/meeting-shield" --out "$OUT" --no-sign >"$WORK/assemble.log" 2>&1; then
  pass "assembles a credential-free bundle from an explicit binary"
else
  cat "$WORK/assemble.log" >&2
  fail "assembles a credential-free bundle from an explicit binary"
fi

APP="$OUT/Meeting Shield.app"
expected_files="$(
  printf '%s\n' \
    "Contents/Info.plist" \
    "Contents/MacOS/MeetingShield" \
    "Contents/Resources/AppIcon.icns" | LC_ALL=C sort
)"
if [[ -d "$APP" ]] && [[ "$(bundle_files "$APP")" == "$expected_files" ]]; then
  pass "bundle contains only the executable, Info.plist and icon"
else
  echo "actual files:" >&2
  [[ -d "$APP" ]] && bundle_files "$APP" >&2
  fail "bundle contains only the executable, Info.plist and icon"
fi

if [[ -d "$APP" ]] && ! contains_marker "$APP"; then
  pass "synthetic credential sources are absent from the bundle"
else
  fail "synthetic credential sources are absent from the bundle"
fi

expected_keys="$(
  printf '%s\n' \
    CFBundleDevelopmentRegion CFBundleDisplayName CFBundleExecutable CFBundleIconFile \
    CFBundleIdentifier CFBundleInfoDictionaryVersion CFBundleName \
    CFBundlePackageType CFBundleShortVersionString CFBundleVersion LSMinimumSystemVersion \
    LSUIElement NSHighResolutionCapable NSPrincipalClass | LC_ALL=C sort -u
)"
if [[ -f "$APP/Contents/Info.plist" ]] && [[ "$(plist_keys "$APP/Contents/Info.plist")" == "$expected_keys" ]]; then
  pass "Info.plist carries only the packaged nonsecret keys"
else
  echo "actual keys:" >&2
  [[ -f "$APP/Contents/Info.plist" ]] && plist_keys "$APP/Contents/Info.plist" >&2
  fail "Info.plist carries only the packaged nonsecret keys"
fi

if run_assembler "$FIX" --verify-only --binary "$FIX/build/meeting-shield" --out "$OUT" --no-sign >"$WORK/verify.log" 2>&1; then
  pass "verify-only accepts the bundle it wrote"
else
  cat "$WORK/verify.log" >&2
  fail "verify-only accepts the bundle it wrote"
fi

OUT_B="$FIX/.out/second"
if run_assembler "$FIX" --binary "$FIX/build/meeting-shield" --out "$OUT_B" --no-sign >/dev/null 2>&1; then
  app_b="$OUT_B/Meeting Shield.app"
  if [[ "$(shasum -a 256 "$APP/Contents/Info.plist" | cut -d' ' -f1)" == \
        "$(shasum -a 256 "$app_b/Contents/Info.plist" | cut -d' ' -f1)" ]] &&
     [[ "$(bundle_files "$APP")" == "$(bundle_files "$app_b")" ]]; then
    pass "two assemblies produce the same layout and Info.plist"
  else
    fail "two assemblies produce the same layout and Info.plist"
  fi
else
  fail "second assembly succeeds"
fi

# ---------------------------------------------------------------------------------------------
# 2. Verification rejects any content the assembler did not write.
# ---------------------------------------------------------------------------------------------
for planted in \
  "Contents/Resources/client_secret.json" \
  "Contents/Resources/settings.json" \
  "Contents/Resources/google-oauth-client-id"; do
  PLANTED_OUT="$FIX/.out/planted-$(basename "$planted")"
  if ! run_assembler "$FIX" --binary "$FIX/build/meeting-shield" --out "$PLANTED_OUT" --no-sign >/dev/null 2>&1; then
    fail "fixture assembly for $planted"
    continue
  fi
  printf '%s\n' "$MARKER" >"$PLANTED_OUT/Meeting Shield.app/$planted"
  if run_assembler "$FIX" --verify-only --binary "$FIX/build/meeting-shield" --out "$PLANTED_OUT" --no-sign >"$WORK/planted.log" 2>&1; then
    cat "$WORK/planted.log" >&2
    fail "verify-only rejects planted file: $planted"
  else
    pass "verify-only rejects planted file: $planted"
  fi
done

PLIST_OUT="$FIX/.out/plist-key"
if run_assembler "$FIX" --binary "$FIX/build/meeting-shield" --out "$PLIST_OUT" --no-sign >/dev/null 2>&1; then
  /usr/libexec/PlistBuddy -c "Add :MSGoogleOAuthClientID string $MARKER" \
    "$PLIST_OUT/Meeting Shield.app/Contents/Info.plist"
  if run_assembler "$FIX" --verify-only --binary "$FIX/build/meeting-shield" --out "$PLIST_OUT" --no-sign >"$WORK/plist.log" 2>&1; then
    cat "$WORK/plist.log" >&2
    fail "verify-only rejects an added credential key in Info.plist"
  else
    pass "verify-only rejects an added credential key in Info.plist"
  fi
else
  fail "fixture assembly for the Info.plist case"
fi

# ---------------------------------------------------------------------------------------------
# 3. A downloaded desktop OAuth client JSON cannot be packaged, signed or unsigned.
#
# The typical download name identifies nothing the assembler reads: it copies three fixed files,
# so the source-tree half must pass today. The bundle half plants the same document at every
# location a bundle can hold one. Verification must reject it by path, and the rejection must not
# rest on a signature, because a re-signed bundle carries a valid one.
# ---------------------------------------------------------------------------------------------
oauth_sources=(
  "$OAUTH_NAME"
  ".local/$OAUTH_NAME"
  "Resources/$OAUTH_NAME"
  "Resources/oauth/$OAUTH_NAME"
  "src/$OAUTH_NAME"
  "downloads/$OAUTH_NAME"
)
missing_source=0
for rel in "${oauth_sources[@]}"; do
  [[ -f "$FIX/$rel" ]] || { echo "missing fixture source: $rel" >&2; missing_source=1; }
done
if [[ "$missing_source" -eq 1 ]]; then
  fail "the fixture carries the synthetic OAuth JSON under its typical name"
else
  pass "the fixture carries the synthetic OAuth JSON under its typical name"
fi

packaged=0
if [[ -d "$APP" ]]; then
  for rel in "${oauth_sources[@]}"; do
    if find "$APP" -name "$(basename "$rel")" -print -quit | grep -q .; then
      packaged=1
    fi
  done
  if contains_marker "$APP"; then
    packaged=1
  fi
fi
if [[ "$packaged" -eq 1 ]]; then
  fail "the synthetic OAuth JSON in the source tree is not packaged"
else
  pass "the synthetic OAuth JSON in the source tree is not packaged"
fi

for rel in \
  "$OAUTH_NAME" \
  "Contents/$OAUTH_NAME" \
  "Contents/Resources/$OAUTH_NAME" \
  "Contents/MacOS/$OAUTH_NAME" \
  "Contents/_CodeSignature/$OAUTH_NAME"; do
  case_out="$FIX/.out/oauth-plain-${rel//\//_}"
  if ! run_assembler "$FIX" --binary "$FIX/build/meeting-shield" --out "$case_out" --no-sign >/dev/null 2>&1; then
    fail "fixture assembly for the OAuth JSON at $rel"
    continue
  fi
  plant_oauth_json "$case_out/Meeting Shield.app" "$rel"
  expect_verify_failure "verify-only rejects the OAuth JSON at $rel (unsigned)" \
    "$FIX" "$case_out" "$rel" --no-sign
done

NESTED_OUT="$FIX/.out/oauth-nested"
if run_assembler "$FIX" --binary "$FIX/build/meeting-shield" --out "$NESTED_OUT" --no-sign >/dev/null 2>&1; then
  plant_oauth_json "$NESTED_OUT/Meeting Shield.app" "Contents/Resources/oauth/$OAUTH_NAME"
  expect_verify_failure "verify-only rejects the OAuth JSON in a new subdirectory" \
    "$FIX" "$NESTED_OUT" "Contents/Resources/oauth" --no-sign
else
  fail "fixture assembly for the nested OAuth JSON case"
fi

SIGNED_OAUTH_OUT="$FIX/.out/oauth-signed"
if run_assembler "$FIX" --binary "$FIX/build/meeting-shield" --out "$SIGNED_OAUTH_OUT" >"$WORK/oauth-signed.log" 2>&1; then
  SIGNED_OAUTH_APP="$SIGNED_OAUTH_OUT/Meeting Shield.app"
  plant_oauth_json "$SIGNED_OAUTH_APP" "Contents/Resources/$OAUTH_NAME"
  expect_verify_failure "verify-only rejects the OAuth JSON in a signed bundle" \
    "$FIX" "$SIGNED_OAUTH_OUT" "Contents/Resources/$OAUTH_NAME"

  if codesign --force --sign - --identifier com.skeptomenos.meetingshield.rune "$SIGNED_OAUTH_APP" >/dev/null 2>&1 &&
    codesign --verify --strict "$SIGNED_OAUTH_APP" >/dev/null 2>&1; then
    pass "re-signing the planted bundle leaves a valid signature, so only the layout can refuse it"
  else
    fail "re-signing the planted bundle leaves a valid signature, so only the layout can refuse it"
  fi
  expect_verify_failure "verify-only rejects the OAuth JSON after the bundle is re-signed" \
    "$FIX" "$SIGNED_OAUTH_OUT" "Contents/Resources/$OAUTH_NAME"
  expect_verify_failure "verify-only rejects the OAuth JSON when signing is skipped" \
    "$FIX" "$SIGNED_OAUTH_OUT" "Contents/Resources/$OAUTH_NAME" --no-sign
else
  cat "$WORK/oauth-signed.log" >&2
  fail "fixture assembly for the signed OAuth JSON cases"
fi

# The icon is the only file copied verbatim. OAuth JSON in its place must not ship, and a swap
# after assembly must not survive verification even when the bundle is re-signed around it.
ICON_OUT="$FIX/.out/oauth-icon"
if run_assembler "$FIX" --binary "$FIX/build/meeting-shield" --out "$ICON_OUT" --no-sign >/dev/null 2>&1; then
  plant_oauth_json "$ICON_OUT/Meeting Shield.app" "Contents/Resources/AppIcon.icns"
  expect_verify_failure "verify-only rejects the OAuth JSON in place of the icon (unsigned)" \
    "$FIX" "$ICON_OUT" "Contents/Resources/AppIcon.icns" --no-sign
else
  fail "fixture assembly for the icon OAuth JSON case"
fi

ICON_SIGNED_OUT="$FIX/.out/oauth-icon-signed"
if run_assembler "$FIX" --binary "$FIX/build/meeting-shield" --out "$ICON_SIGNED_OUT" >/dev/null 2>&1; then
  ICON_SIGNED_APP="$ICON_SIGNED_OUT/Meeting Shield.app"
  plant_oauth_json "$ICON_SIGNED_APP" "Contents/Resources/AppIcon.icns"
  if codesign --force --sign - --identifier com.skeptomenos.meetingshield.rune "$ICON_SIGNED_APP" >/dev/null 2>&1 &&
    codesign --verify --strict "$ICON_SIGNED_APP" >/dev/null 2>&1; then
    pass "a re-signed bundle seals the swapped icon, so only a content check can refuse it"
  else
    fail "a re-signed bundle seals the swapped icon, so only a content check can refuse it"
  fi
  expect_verify_failure "verify-only rejects the OAuth JSON icon after the bundle is re-signed" \
    "$FIX" "$ICON_SIGNED_OUT" "Contents/Resources/AppIcon.icns"
else
  fail "fixture assembly for the signed icon OAuth JSON case"
fi

ICON_SOURCE_FIX="$WORK/oauth-icon-source"
make_fixture "$ICON_SOURCE_FIX"
printf '%s\n' "$OAUTH_JSON" >"$ICON_SOURCE_FIX/Resources/AppIcon.icns"
ICON_SOURCE_OUT="$ICON_SOURCE_FIX/.out"
if run_assembler "$ICON_SOURCE_FIX" --binary "$ICON_SOURCE_FIX/build/meeting-shield" --out "$ICON_SOURCE_OUT" --no-sign >"$WORK/oauth-icon-source.log" 2>&1; then
  fail "an OAuth JSON in place of the source icon is refused"
else
  pass "an OAuth JSON in place of the source icon is refused"
fi
if [[ -d "$ICON_SOURCE_OUT/Meeting Shield.app" ]] && contains_marker "$ICON_SOURCE_OUT/Meeting Shield.app"; then
  fail "a refused OAuth icon leaves no bundle content"
else
  pass "a refused OAuth icon leaves no bundle content"
fi

# An unsigned bundle must not carry a signature record: --no-sign skips signing, it does not
# bless a record nobody produced.
FORGED_OUT="$FIX/.out/oauth-forged-signature"
if run_assembler "$FIX" --binary "$FIX/build/meeting-shield" --out "$FORGED_OUT" --no-sign >/dev/null 2>&1; then
  plant_oauth_json "$FORGED_OUT/Meeting Shield.app" "Contents/_CodeSignature/CodeResources"
  expect_verify_failure "verify-only rejects an unsigned bundle with a forged signature record" \
    "$FIX" "$FORGED_OUT" "" --no-sign
else
  fail "fixture assembly for the forged signature record case"
fi

# ---------------------------------------------------------------------------------------------
# 4. Packaging safety: sources stay inside the repository and cannot smuggle data.
# ---------------------------------------------------------------------------------------------
OUTSIDE_BIN="$WORK/outside/meeting-shield"
build_binary "$OUTSIDE_BIN"
OUTSIDE_OUT="$FIX/.out/outside-bin"
if run_assembler "$FIX" --binary "$OUTSIDE_BIN" --out "$OUTSIDE_OUT" --no-sign >"$WORK/outside-bin.log" 2>&1; then
  fail "--binary outside the repository is refused"
else
  pass "--binary outside the repository is refused"
fi
if [[ -e "$OUTSIDE_OUT/Meeting Shield.app" ]]; then
  fail "refused external binary creates no bundle"
else
  pass "refused external binary creates no bundle"
fi

if run_assembler "$FIX" --binary "$FIX/build/meeting-shield" --out "$WORK/outside" --no-sign >"$WORK/outside-out.log" 2>&1; then
  fail "--out outside the repository is refused"
else
  pass "--out outside the repository is refused"
fi

LINK_FIX="$WORK/symlink-fixture"
make_fixture "$LINK_FIX"
printf '%s\n' "$MARKER" >"$WORK/outside-icon.icns"
rm "$LINK_FIX/Resources/AppIcon.icns"
ln -s "$WORK/outside-icon.icns" "$LINK_FIX/Resources/AppIcon.icns"
LINK_OUT="$LINK_FIX/.out/symlink"
if run_assembler "$LINK_FIX" --binary "$LINK_FIX/build/meeting-shield" --out "$LINK_OUT" --no-sign >"$WORK/symlink.log" 2>&1; then
  cat "$WORK/symlink.log" >&2
  fail "a symlinked icon is refused"
else
  pass "a symlinked icon is refused"
fi
if [[ -d "$LINK_OUT/Meeting Shield.app" ]] && contains_marker "$LINK_OUT/Meeting Shield.app"; then
  fail "a refused symlinked icon leaves no marker in a bundle"
else
  pass "a refused symlinked icon leaves no marker in a bundle"
fi

# ---------------------------------------------------------------------------------------------
# 5. The assembler names no implicit configuration or credential source.
# ---------------------------------------------------------------------------------------------
static_ok=1
for pattern in \
  'MEETING_SHIELD_GOOGLE' \
  'google-oauth' \
  '.local/' \
  'client_secret' \
  'client-id' \
  'security find-' \
  'Application Support' \
  'Keychain' \
  'osascript' \
  '/Applications' \
  'launchctl'; do
  if grep -Fq -- "$pattern" "$ASSEMBLER"; then
    echo "assembler names a forbidden source: $pattern" >&2
    static_ok=0
  fi
done
if [[ "$static_ok" -eq 1 ]]; then
  pass "assembler reads no implicit configuration or credential source"
else
  fail "assembler reads no implicit configuration or credential source"
fi

# ---------------------------------------------------------------------------------------------
# 6. Signing adds only the signature record and still verifies.
# ---------------------------------------------------------------------------------------------
SIGNED_OUT="$FIX/.out/signed"
if run_assembler "$FIX" --binary "$FIX/build/meeting-shield" --out "$SIGNED_OUT" >"$WORK/signed.log" 2>&1; then
  if [[ "$(bundle_files "$SIGNED_OUT/Meeting Shield.app")" == \
        "$(printf '%s\n' \
          "Contents/Info.plist" \
          "Contents/MacOS/MeetingShield" \
          "Contents/Resources/AppIcon.icns" \
          "Contents/_CodeSignature/CodeResources" | LC_ALL=C sort)" ]]; then
    pass "signed bundle contains only the app and its signature record"
  else
    bundle_files "$SIGNED_OUT/Meeting Shield.app" >&2
    fail "signed bundle contains only the app and its signature record"
  fi
  if run_assembler "$FIX" --verify-only --binary "$FIX/build/meeting-shield" --out "$SIGNED_OUT" >/dev/null 2>&1; then
    pass "verify-only accepts a signed bundle"
  else
    fail "verify-only accepts a signed bundle"
  fi
else
  cat "$WORK/signed.log" >&2
  fail "assembles and signs a bundle"
fi

echo
if [[ "$FAILED" -eq 0 ]]; then
  echo "all packaging regression tests passed"
else
  echo "packaging regression tests FAILED" >&2
  exit 1
fi
