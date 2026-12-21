#!/usr/bin/env bash
# Isolated real-window check for the Rune demo binary: client size and natural auto-exit.
#
# Launches the existing debug binary in `--demo` mode (synthetic state only) with a throwaway
# HOME, CFFIXED_USER_HOME and TMPDIR, waits for an on-screen CoreGraphics window owned by exactly
# that child PID, verifies the client size, then waits for the app to quit on its own when the
# last join strip closes (~10 s). It prints ONLY that PID's window metadata.
#
# Size model: Rune sets the window's inner (client) size from `Surface::size()`. The window frame
# may add a title bar, so the accepted frame heights are the client height itself (full-size
# content) or the client height plus `--titlebar` points. The width must be the client width.
#
# Exit model: `poll_entry` quits a standalone `--demo --surface fallback` launch when its final
# strip closes. The script must observe that natural exit within `--exit-timeout`, with status 0
# and roughly the strip's ten-second lifetime. The child is killed only as a cleanup fallback.
#
# Safety envelope:
#   - `--demo` only; the production runtime, storage and live adapters are never reached.
#   - No `open`, `osascript`, `screencapture`, `pgrep`, `pkill`, `killall` or `sudo`.
#   - No accessibility or screen-recording prompt; window metadata needs neither.
#   - No window of another process is printed or touched.
#   - No shell `sleep`, polling loop or delayed check. The sizing wait is one bounded helper run
#     loop; the exit wait is one `kqueue`/`EVFILT_PROC` wait with a deadline.
#   - The throwaway root is deleted on every exit; only the optional proof file stays.
#
# Usage:
#   script/rune_native_window_check.sh
#   script/rune_native_window_check.sh --binary target/debug/meeting-shield
#   script/rune_native_window_check.sh --proof /path/to/dir --seconds 20 --exit-timeout 30
#
# Exit codes: 0 window observed at the expected size, natural exit ~10 s, child reaped;
#             1 usage/precondition; 2 helper failure; 3 no window within the bound;
#             4 size mismatch; 5 child exited before showing a window; 6 no natural exit in time.

set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="$ROOT/target/debug/meeting-shield"
PROOF_DIR=""
WAIT_SECONDS=20
TITLEBAR=28
EXIT_TIMEOUT=30

usage() {
  sed -n '2,/^set -u/p' "${BASH_SOURCE[0]}" | sed '$d' | sed 's/^# \{0,1\}//'
}

while [ $# -gt 0 ]; do
  case "$1" in
    --binary)
      shift
      [ $# -gt 0 ] || { echo "error: --binary needs a path" >&2; exit 1; }
      BIN="$1"
      ;;
    --proof)
      shift
      [ $# -gt 0 ] || { echo "error: --proof needs a directory" >&2; exit 1; }
      PROOF_DIR="$1"
      ;;
    --seconds)
      shift
      [ $# -gt 0 ] || { echo "error: --seconds needs a number" >&2; exit 1; }
      WAIT_SECONDS="$1"
      ;;
    --titlebar)
      shift
      [ $# -gt 0 ] || { echo "error: --titlebar needs points" >&2; exit 1; }
      TITLEBAR="$1"
      ;;
    --exit-timeout)
      shift
      [ $# -gt 0 ] || { echo "error: --exit-timeout needs a number" >&2; exit 1; }
      EXIT_TIMEOUT="$1"
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
  shift
done

[ "$(uname -s)" = "Darwin" ] || { echo "error: macOS only" >&2; exit 1; }
[ -x "$BIN" ] || { echo "error: binary not executable: $BIN" >&2; exit 1; }
command -v swiftc >/dev/null 2>&1 || { echo "error: swiftc is required for the window list" >&2; exit 1; }
command -v clang >/dev/null 2>&1 || { echo "error: clang is required for the exit wait" >&2; exit 1; }
case "$WAIT_SECONDS" in
  '' | *[!0-9]*) echo "error: --seconds must be a whole number" >&2; exit 1 ;;
esac
case "$TITLEBAR" in
  '' | *[!0-9]*) echo "error: --titlebar must be a whole number" >&2; exit 1 ;;
esac
case "$EXIT_TIMEOUT" in
  '' | *[!0-9]*) echo "error: --exit-timeout must be a whole number" >&2; exit 1 ;;
esac

# One source of truth for the client size: the fallback surface constant.
SIZE_LINE="$(sed -n 's/.*pub const FALLBACK: (f32, f32) = (\([0-9.]*\), \([0-9.]*\));/\1 \2/p' "$ROOT/src/state.rs" | head -1)"
[ -n "$SIZE_LINE" ] || { echo "error: could not read size::FALLBACK from src/state.rs" >&2; exit 1; }
CLIENT_W="$(printf '%s\n' "$SIZE_LINE" | awk '{ printf "%.0f", $1 }')"
CLIENT_H="$(printf '%s\n' "$SIZE_LINE" | awk '{ printf "%.0f", $2 }')"
[ -n "$CLIENT_W" ] && [ -n "$CLIENT_H" ] || { echo "error: size::FALLBACK did not parse" >&2; exit 1; }

WORK="$(mktemp -d "${TMPDIR:-/tmp}/rune-native-window.XXXXXX")" || {
  echo "error: cannot create a throwaway root" >&2
  exit 1
}
mkdir -p "$WORK/home" "$WORK/tmp" "$WORK/build" || {
  echo "error: cannot populate the throwaway root" >&2
  rm -rf "$WORK"
  exit 1
}

# Everything the child, the helper and the compiler can write goes inside $WORK.
export HOME="$WORK/home"
export CFFIXED_USER_HOME="$WORK/home"
export TMPDIR="$WORK/tmp"
export RUST_BACKTRACE=0

PID=""
CHILD_PID=""
PROOF_FILE=""
if [ -n "$PROOF_DIR" ]; then
  mkdir -p "$PROOF_DIR" || {
    echo "error: cannot create proof directory: $PROOF_DIR" >&2
    rm -rf "$WORK"
    exit 1
  }
  PROOF_FILE="$PROOF_DIR/proof.txt"
fi

log() { printf '%s\n' "$*"; }

# Terminates only the child PID this script started. Never a name, never another PID.
# No sleeps: TERM is followed by an immediate liveness check and, if needed, KILL.
terminate_child() {
  local why="$1"
  [ -n "$PID" ] || return 0
  if kill -0 "$PID" 2>/dev/null; then
    kill -TERM "$PID" 2>/dev/null || true
    if kill -0 "$PID" 2>/dev/null; then
      kill -KILL "$PID" 2>/dev/null || true
      why="$why,SIGKILL"
    fi
    wait "$PID" 2>/dev/null || true
  fi
  if kill -0 "$PID" 2>/dev/null; then
    log "termination=$why"
    log "pid_gone=no"
    return 1
  fi
  log "termination=$why"
  log "pid_gone=yes"
  return 0
}

on_signal() {
  trap - EXIT INT TERM HUP
  if ! terminate_child "signal" >/dev/null 2>&1; then
    echo "error: child $PID survived termination" >&2
  fi
  rm -rf "$WORK"
  exit 130
}

cleanup() {
  local rc=$?
  trap - EXIT INT TERM HUP
  if ! terminate_child "trap" >/dev/null 2>&1; then
    echo "error: child $PID survived termination" >&2
    rc=1
  fi
  rm -rf "$WORK"
  exit "$rc"
}
trap cleanup EXIT
trap on_signal INT TERM HUP

# ONE bounded run-loop wait. It prints metadata only for the child PID, and exits as soon as the
# window matches the expected client size (with or without the title bar) or the mismatch holds.
cat >"$WORK/build/windowcheck.swift" <<'SWIFT'
import CoreGraphics
import Darwin
import Foundation

let usage = "usage: windowcheck PID CLIENT_W CLIENT_H TITLEBAR TIMEOUT_MS\n"
let args = CommandLine.arguments
guard args.count == 6,
      let pid = Int32(args[1]),
      let clientW = Double(args[2]),
      let clientH = Double(args[3]),
      let titlebar = Double(args[4]),
      let timeoutMs = Int(args[5]) else {
    FileHandle.standardError.write(usage.data(using: .utf8)!)
    exit(2)
}

final class Box: @unchecked Sendable {
    var observed = ""
    var mismatchSince: Date?
    var status: Int32 = 3
    var finished = false
}

let box = Box()
let allowedHeights = [clientH, clientH + titlebar]

func inspect() -> (line: String, matches: Bool, error: String?) {
    let options: CGWindowListOption = [.optionOnScreenOnly, .excludeDesktopElements]
    guard let windows = CGWindowListCopyWindowInfo(options, kCGNullWindowID) as? [[String: Any]] else {
        return ("", false, "window list unavailable")
    }
    for window in windows {
        guard let owner = (window[kCGWindowOwnerPID as String] as? NSNumber)?.doubleValue,
              Int32(owner.rounded()) == pid else { continue }

        let ownerName = window[kCGWindowOwnerName as String] as? String ?? ""
        let layer = Int(((window[kCGWindowLayer as String] as? NSNumber)?.doubleValue ?? -1).rounded())
        let alpha = (window[kCGWindowAlpha as String] as? NSNumber)?.doubleValue ?? -1
        let name = window[kCGWindowName as String] as? String ?? ""
        let bounds = window[kCGWindowBounds as String] as? [String: Any] ?? [:]
        let x = (bounds["X"] as? NSNumber)?.doubleValue ?? -1
        let y = (bounds["Y"] as? NSNumber)?.doubleValue ?? -1
        let width = (bounds["Width"] as? NSNumber)?.doubleValue ?? -1
        let height = (bounds["Height"] as? NSNumber)?.doubleValue ?? -1

        // A real surface has a positive size. Skip helper windows with no area.
        guard width > 0, height > 0 else { continue }

        let line = "window pid=\(pid) owner=\(ownerName) layer=\(layer) alpha=\(alpha) x=\(x) y=\(y) w=\(width) h=\(height) name=\(name)"
        let widthOK = abs(width - clientW) <= 1
        let heightOK = allowedHeights.contains { abs(height - $0) <= 2 }
        return (line, widthOK && heightOK, nil)
    }
    return ("", false, nil)
}

let queue = DispatchQueue(label: "rune.windowcheck")
let semaphore = DispatchSemaphore(value: 0)
let timer = DispatchSource.makeTimerSource(queue: queue)
timer.schedule(deadline: .now(), repeating: .milliseconds(30))
timer.setEventHandler {
    if kill(pid, 0) != 0 && errno == ESRCH {
        print("result=child-gone")
        box.finished = true
        box.status = 5
        semaphore.signal()
        timer.cancel()
        return
    }

    let (line, matches, error) = inspect()
    if let error {
        print("result=error")
        print("reason=\(error)")
        box.finished = true
        box.status = 2
        semaphore.signal()
        timer.cancel()
        return
    }
    if line.isEmpty { return }

    box.observed = line
    if matches {
        print(line)
        print("result=match")
        box.finished = true
        box.status = 0
        semaphore.signal()
        timer.cancel()
        return
    }

    if box.mismatchSince == nil { box.mismatchSince = Date() }
    if let since = box.mismatchSince, Date().timeIntervalSince(since) >= 0.75 {
        print(line)
        print("result=mismatch")
        box.finished = true
        box.status = 4
        semaphore.signal()
        timer.cancel()
    }
}
timer.resume()
_ = semaphore.wait(timeout: .now() + .milliseconds(timeoutMs))
timer.cancel()
queue.sync {}

if !box.finished {
    if box.observed.isEmpty {
        print("result=no-window")
    } else {
        print(box.observed)
        print("result=mismatch")
        box.status = 4
    }
}
exit(box.status)
SWIFT

if ! swiftc -O -o "$WORK/build/windowcheck" "$WORK/build/windowcheck.swift" \
  >"$WORK/build/swiftc.log" 2>&1; then
  log "result=FAIL"
  log "reason=swiftc could not build the window-check helper"
  sed -n '1,20p' "$WORK/build/swiftc.log" >&2
  exit 2
fi
HELPER="$WORK/build/windowcheck"

# Bounded process-completion wait: one `kqueue`/`EVFILT_PROC` event with a deadline. No polling.
cat >"$WORK/build/waitpid.c" <<'C'
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/event.h>
#include <sys/time.h>

int main(int argc, char **argv) {
    if (argc != 3) {
        fprintf(stderr, "usage: waitpid PID SECONDS\n");
        return 2;
    }
    int pid = atoi(argv[1]);
    int seconds = atoi(argv[2]);
    int kq = kqueue();
    if (kq < 0) {
        perror("kqueue");
        return 2;
    }

    struct kevent change;
    EV_SET(&change, (uintptr_t)pid, EVFILT_PROC, EV_ADD | EV_ENABLE, NOTE_EXIT, 0, NULL);
    if (kevent(kq, &change, 1, NULL, 0, NULL) < 0) {
        if (errno == ESRCH) {
            printf("result=already-exited\n");
            return 0;
        }
        perror("kevent add");
        return 2;
    }

    struct kevent event;
    struct timespec timeout = { .tv_sec = seconds, .tv_nsec = 0 };
    int n = kevent(kq, NULL, 0, &event, 1, &timeout);
    if (n < 0) {
        perror("kevent wait");
        return 2;
    }
    if (n == 0) {
        printf("result=timeout\n");
        return 3;
    }
    if (event.filter == EVFILT_PROC && (event.fflags & NOTE_EXIT)) {
        printf("result=exited\n");
        return 0;
    }
    printf("result=unexpected\n");
    return 2;
}
C

if ! clang -O2 -o "$WORK/build/waitpid" "$WORK/build/waitpid.c" \
  >"$WORK/build/clang.log" 2>&1; then
  log "result=FAIL"
  log "reason=clang could not build the exit-wait helper"
  sed -n '1,20p' "$WORK/build/clang.log" >&2
  exit 2
fi
WAIT_HELPER="$WORK/build/waitpid"

log "binary=$BIN"
log "binary_mtime=$(stat -f '%Sm' "$BIN")"
log "surface=fallback"
log "mode=demo"
log "home=throwaway"
log "client_expected=${CLIENT_W}x${CLIENT_H}"
log "titlebar_allowance=$TITLEBAR"
log "frame_expected=${CLIENT_W}x${CLIENT_H} (full-size content) or ${CLIENT_W}x$((CLIENT_H + TITLEBAR)) (titled)"

started_epoch="$(date +%s)"
(
  cd "$ROOT" || exit 1
  exec "$BIN" --demo --surface fallback
) </dev/null >"$WORK/app.log" 2>&1 &
PID=$!
CHILD_PID="$PID"
log "pid=$PID"

# The helper performs the only wait. The shell waits for the helper, never sleeps or polls.
helper_output="$("$HELPER" "$PID" "$CLIENT_W" "$CLIENT_H" "$TITLEBAR" "$((WAIT_SECONDS * 1000))")"
helper_status=$?
log "$helper_output"

case "$helper_status" in
  0) : ;;
  3)
    log "result=FAIL"
    log "reason=no on-screen window owned by pid $PID within ${WAIT_SECONDS}s"
    sed -n '1,25p' "$WORK/app.log" | sed "s|$WORK|<throwaway>|g" >&2
    exit 3
    ;;
  4)
    log "result=FAIL"
    log "reason=the window size does not match the expected client size"
    exit 4
    ;;
  5)
    log "result=FAIL"
    log "reason=the demo process exited before showing a window"
    sed -n '1,25p' "$WORK/app.log" | sed "s|$WORK|<throwaway>|g" >&2
    wait "$PID" 2>/dev/null || true
    PID=""
    exit 5
    ;;
  *)
    log "result=FAIL"
    log "reason=the window check failed (status $helper_status)"
    exit 2
    ;;
esac

if ! printf '%s\n' "$helper_output" | grep -q "^window pid=$PID "; then
  log "result=FAIL"
  log "reason=the window list returned a window for another pid"
  exit 2
fi
if printf '%s\n' "$helper_output" | grep -q 'name=$'; then
  log "window_name_readable=no"
else
  log "window_name_readable=yes"
fi
log "child_alive_after_size_check=yes"

# One bounded event wait for the app's own quit, then reap it. No signal is sent on this path.
exit_wait_output="$("$WAIT_HELPER" "$PID" "$EXIT_TIMEOUT")"
exit_wait_status=$?
log "exit_wait=$exit_wait_output"
if [ "$exit_wait_status" -eq 3 ]; then
  log "result=FAIL"
  log "reason=no natural exit within ${EXIT_TIMEOUT}s (expected around the 10s strip lifetime)"
  exit 6
fi
if [ "$exit_wait_status" -ne 0 ]; then
  log "result=FAIL"
  log "reason=the exit wait failed (status $exit_wait_status)"
  exit 2
fi

wait "$PID" 2>/dev/null
exit_status=$?
PID=""
exited_epoch="$(date +%s)"
elapsed=$((exited_epoch - started_epoch))
log "natural_exit=yes"
log "exit_status=$exit_status"
log "elapsed_seconds=$elapsed"

if [ "$exit_status" -ne 0 ]; then
  log "result=FAIL"
  log "reason=the demo exited with status $exit_status"
  exit 1
fi
if [ "$elapsed" -lt 8 ] || [ "$elapsed" -gt 20 ]; then
  log "result=FAIL"
  log "reason=the natural exit came after ${elapsed}s, expected around the 10s strip lifetime"
  exit 1
fi

log "result=PASS"
if [ -n "$PROOF_FILE" ]; then
  {
    log "binary=$BIN"
    log "binary_mtime=$(stat -f '%Sm' "$BIN")"
    log "surface=fallback"
    log "mode=demo"
    log "home=throwaway"
    log "process_pid=$CHILD_PID"
    log "client_expected=${CLIENT_W}x${CLIENT_H}"
    log "titlebar_allowance=$TITLEBAR"
    log "$helper_output"
    log "$exit_wait_output"
    log "natural_exit=yes"
    log "exit_status=$exit_status"
    log "elapsed_seconds=$elapsed"
    log "result=PASS"
  } >"$PROOF_FILE"
  log "proof=$PROOF_FILE"
fi
