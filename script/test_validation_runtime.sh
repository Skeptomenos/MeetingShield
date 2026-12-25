#!/usr/bin/env bash
# Exercise the validation dispatch without launching either application.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d "${TMPDIR:-/tmp}/validation-runtime.XXXXXX")"
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/script" "$work/.build"
cp "$here/validate.sh" "$work/script/"
cat >"$work/script/rune_app.sh" <<'STUB'
#!/usr/bin/env bash
set -eu
[[ "$1" == --out && "$2" == */.build/* ]]
mkdir -p "$2/Meeting Shield.app"
STUB
cat >"$work/script/assert_runtime_fallback.sh" <<'STUB'
#!/usr/bin/env bash
set -eu
[[ "$1" == --rune && "$2" == --app-bundle && "$3" == */.build/*/"Meeting Shield.app" ]]
[[ -d "$3" && "$4" == --output-dir && "$6" == --scenario && "$7" == all ]]
echo rune >> "$LOG"
exit "${CHILD_STATUS:-0}"
STUB
chmod +x "$work/script/"{rune_app,assert_runtime_fallback}.sh
export LOG="$work/runs"
# Use a private tool path so that launcher regressions cannot target a running app.
mkdir "$work/bin"
for cmd in dirname mkdir mktemp bash; do
  ln -s "$(command -v "$cmd")" "$work/bin/$cmd"
done
run() { PATH="$work/bin" bash "$work/script/validate.sh" --runtime-only; }
run
[[ "$(cat "$LOG")" == rune ]]
if CHILD_STATUS=1 run >/dev/null 2>&1; then
  echo "gate ignored a failing runtime scenario" >&2
  exit 1
fi
[[ "$(wc -l < "$LOG")" -eq 2 ]]
echo "ok - Rune runtime selection and failure propagation"

cp "$here/build_and_run.sh" "$work/script/"
cat >>"$work/script/rune_app.sh" <<'STUB'
binary="$2/Meeting Shield.app/Contents/MacOS/MeetingShield"
mkdir -p "$(dirname "$binary")"
cat >"$binary" <<'CHILD'
#!/usr/bin/env bash
set -eu
[[ "$HOME" == */.build/rune-dev.*/home && "$CFFIXED_USER_HOME" == "$HOME" ]]
[[ "$TMPDIR" == "${HOME%/home}/tmp" ]]
echo "$*" >>"$LOG"
CHILD
chmod +x "$binary"
STUB
ln -s "$(command -v chmod)" "$work/bin/chmod"
ln -s "$(command -v cat)" "$work/bin/cat"
PATH="$work/bin" bash "$work/script/build_and_run.sh"
grep -Fxq -- "--demo --surface agenda --scene agenda-normal" "$LOG"
[[ ! -e "$work/dist" ]]
echo "ok - default developer launch is a private Rune demo"

# Drive the actual deadline, bundle identity and evidence checks with a signed, windowless
# executable. The five case names and their command line are part of the host contract.
root="$(cd "$here/.." && pwd -P)"
mkdir -p "$root/.build"
fixture="$(mktemp -d "$root/.build/runtime-contract.XXXXXX")"
trap 'rm -rf "$work" "$fixture"' EXIT
cat >"$fixture/child.c" <<'C'
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
int main(int argc, char **argv) {
    if (argc != 4 || strcmp(argv[1], "--demo") || strcmp(argv[2], "--runtime-check")) return 2;
    if (strcmp(getenv("HOME"), getenv("CFFIXED_USER_HOME")) ||
        strcmp(getenv("HOME"), getenv("MEETING_SHIELD_RUNTIME_HOME"))) return 3;
    printf("RUNE_CHECK_PASS %s\n", argv[3]);
    if (getenv("DUPLICATE_MARKER")) printf("RUNE_CHECK_PASS %s\n", argv[3]);
    return 0;
}
C
cc "$fixture/child.c" -o "$fixture/child"
"$here/rune_app.sh" --binary "$fixture/child" --out "$fixture" >/dev/null
runner=("$here/assert_runtime_fallback.sh" --rune --app-bundle "$fixture/Meeting Shield.app")
"${runner[@]}" --output-dir "$fixture/pass" --scenario all >/dev/null
for scenario in timeout close reopen dismiss overlap; do
  grep -Fxq "assertions=passed" "$fixture/pass/$scenario/result.txt"
done
if DUPLICATE_MARKER=1 "${runner[@]}" --output-dir "$fixture/duplicate" --scenario timeout >"$work/duplicate.log" 2>&1; then
  echo "gate accepted duplicate success markers" >&2
  exit 1
fi
grep -q 'exactly one matching Rune success marker' "$work/duplicate.log"
echo "ok - all five isolated Rune scenarios and duplicate marker rejection"
