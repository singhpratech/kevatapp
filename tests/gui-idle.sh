#!/usr/bin/env bash
# The window must rest when nothing is happening, and keep up when the pointer moves.
#
#   ./tests/gui-idle.sh [KEVAT_BINARY]      needs Xvfb and xdotool; skips without them
#
# The window once repainted without end — a full processor core while idle — and nothing
# noticed, because each frame on its own was correct. Only the real window under a real
# display server shows it, so that is what this runs, on a private one.
set -uo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
KEVAT=${1:-$ROOT/target/release/kevat}
for tool in Xvfb xdotool; do
  command -v $tool >/dev/null || { echo "skipped: $tool is not installed"; exit 0; }
done
WORK=$(mktemp -d -t kevat-gui-XXXXXX)
mkdir -p "$WORK/home/many" "$WORK/cfg"
(cd "$WORK/home/many" && for i in $(seq 1 3000); do : >"f$i"; done)
D=$((90 + RANDOM % 400))
Xvfb ":$D" -screen 0 900x800x24 >/dev/null 2>&1 & X=$!
trap 'kill $K $X 2>/dev/null; wait 2>/dev/null; rm -rf "$WORK"' EXIT
K=$X; sleep 1
env -u WAYLAND_DISPLAY DISPLAY=":$D" HOME="$WORK/home" XDG_CONFIG_HOME="$WORK/cfg" "$KEVAT" >"$WORK/log" 2>&1 & K=$!
export DISPLAY=":$D"
W=""; for _ in $(seq 50); do W=$(xdotool search --pid $K 2>/dev/null | tail -1); [ -n "$W" ] && break; sleep 0.1; done
[ -n "$W" ] || { echo "✗ no window appeared: $(cat "$WORK/log")"; exit 1; }
sleep 1.5
cpu() { awk '{print ($14+$15)*10}' /proc/$K/stat; }
fail=0
check() { # NAME LIMIT USED
  if [ "$3" -le "$2" ]; then echo "✓ $1: $3 ms of CPU"; else echo "✗ $1: $3 ms of CPU, limit $2"; fail=1; fi
}
a=$(cpu); sleep 3; check "resting for 3 s" 150 $(($(cpu) - a))
xdotool mousemove --window "$W" 200 220 click 1; sleep 0.7                  # the What box
xdotool mousemove --window "$W" 300 241 click --repeat 2 --delay 60 1; sleep 0.7   # into "many"
a=$(cpu); for y in $(seq 240 5 540); do xdotool mousemove --window "$W" 450 "$y"; sleep 0.04; done
check "60 pointer movements over 3,000 files" 600 $(($(cpu) - a))
[ -n "${KEVAT_SHOT:-}" ] && xwd -id "$W" -out "$KEVAT_SHOT"
a=$(cpu); sleep 3; check "resting in the picker for 3 s" 150 $(($(cpu) - a))
exit $fail
