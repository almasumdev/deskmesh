#!/bin/sh
# Runs the automatic tests on two virtual X11 screens, each with its own DeskMesh.
# Needs Xvfb, and xmessage (x11-utils) for windows to watch.
# Usage: test-x11.sh path/to/deskmesh
set -u
bin=$1
work=$(mktemp -d)
failed=0
check() {
  name=$1
  shift
  if "$@" > "$work/out.txt" 2>&1; then
    echo "PASS $name: $(grep RESULT "$work/out.txt" || tail -n 3 "$work/out.txt")"
  else
    echo "FAIL $name"
    cat "$work/out.txt"
    failed=1
  fi
}
# -noreset: otherwise a screen resets whenever its last program disconnects.
Xvfb :98 -noreset -screen 0 1920x1080x24 >/dev/null 2>&1 &
first=$!
Xvfb :99 -noreset -screen 0 1920x1080x24 >/dev/null 2>&1 &
second=$!
sleep 1
export DISPLAY=:99
DESKMESH_CONFIG_DIR=$work/self check "input self-test" timeout 60 "$bin" selftest input
DESKMESH_CONFIG_DIR=$work/self check "network self-test" timeout 90 "$bin" selftest net

# A window to watch, with another one partly in front of it. Started after the
# input self-test, whose clicks could close them.
xmessage -title "DeskMesh window test" -geometry 480x240+200+150 "Watch me" >/dev/null 2>&1 &
window=$!
sleep 1
xmessage -title "In front" -geometry 300x200+500+250 "In front" >/dev/null 2>&1 &
cover=$!
sleep 1
DESKMESH_CONFIG_DIR=$work/self check "watch this screen" timeout 60 "$bin" watch-test "$work/watch"
DESKMESH_CONFIG_DIR=$work/self check "list the windows" \
  sh -c "timeout 30 '$bin' watch-test windows | tee /dev/stderr | grep -q 'DeskMesh window test'"
DESKMESH_CONFIG_DIR=$work/self check "watch a window" \
  sh -c "timeout 60 '$bin' watch-test '$work/window' 'DeskMesh window test' && test -s '$work/window/watch-test.png'"
DESKMESH_CONFIG_DIR=$work/self check "watch over the network" timeout 90 "$bin" watch-test net
kill "$window" "$cover" 2>/dev/null

DISPLAY=:98 DESKMESH_CONFIG_DIR=$work/target DESKMESH_NAME=Target \
  timeout 200 "$bin" run --port 47101 --no-discovery --test-auto-accept > "$work/target.log" 2>&1 &
target=$!
sleep 2
export DESKMESH_CONFIG_DIR=$work/controller DESKMESH_NAME=Controller DESKMESH_PORT=47102
check "keyboard and mouse between screens" timeout 80 "$bin" kvmtest 127.0.0.1:47101 --no-discovery
check "clipboard between screens" timeout 80 "$bin" cliptest 127.0.0.1:47101 --no-discovery
kill "$target" "$first" "$second" 2>/dev/null
exit "$failed"
