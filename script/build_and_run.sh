#!/usr/bin/env bash
# Run only the packaged Rune demo. Each invocation owns its bundle, home and child.
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
mode=run
surface=agenda
scene=agenda-normal
usage() {
  echo "usage: $0 [run|--verify|--debug|--lldb|--crash-debug|--logs|--telemetry] [--demo agenda|agenda-stale|alert|overlap|fallback|compact|settings|settings-multiclient]" >&2
}
while (($#)); do
  case "$1" in
    run|--verify|verify|--debug|debug|--lldb|lldb|--crash-debug|crash-debug|--logs|logs|--telemetry|telemetry)
      mode="${1#--}" ;;
    --demo)
      scene="${2:-overlap}"
      if (($# > 1)); then shift; fi
      case "$scene" in
        agenda|agenda-normal) surface=agenda; scene=agenda-normal ;;
        agenda-stale) surface=agenda ;;
        alert|overlap) surface=alert; scene=alert ;;
        compact) surface=alert ;;
        fallback) surface=fallback ;;
        settings|settings-multiclient) surface=settings ;;
        *) usage; exit 2 ;;
      esac ;;
    -h|--help) usage; exit 0 ;;
    *) usage; exit 2 ;;
  esac
  shift
done

mkdir -p "$root/.build"
work="$(mktemp -d "$root/.build/rune-dev.XXXXXX")"
"$root/script/rune_app.sh" --out "$work"
binary="$work/Meeting Shield.app/Contents/MacOS/MeetingShield"
mkdir "$work/home" "$work/tmp"
export HOME="$work/home" CFFIXED_USER_HOME="$work/home" TMPDIR="$work/tmp"
args=(--demo --surface "$surface" --scene "$scene")
case "$mode" in
  verify)
    exec "$root/script/rune_native_window_check.sh" --binary "$binary" --proof "$work/proof" ;;
  debug|lldb)
    exec lldb -- "$binary" "${args[@]}" ;;
  crash-debug)
    export NSZombieEnabled=YES MallocScribble=1 MallocStackLogging=1 ;;
  logs|telemetry)
    "$binary" "${args[@]}" &
    child=$!
    trap 'kill "$child" 2>/dev/null || true' EXIT
    /usr/bin/log stream --info --style compact --process "$child"
    exit 0 ;;
esac
exec "$binary" "${args[@]}"
