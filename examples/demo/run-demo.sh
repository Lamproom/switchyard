#!/usr/bin/env bash
# Runs Switchyard against the fake projects in this folder, fully isolated
# from any real config, state or daemon.
#
#   examples/demo/run-demo.sh            daemon + board
#   examples/demo/run-demo.sh daemon     daemon only (foreground)
#
# Two fake peers come with it: rime, a second daemon here with scheduled
# jobs and probes of its own (reached through bin/demo-ssh), and hoarfrost,
# which never answers, so its probes show dimmed and unreachable.
#
# Then, in another shell, point the CLI at it the same way:
#   source <(examples/demo/run-demo.sh env)
#   yard ls; yard run storefront; yard toggle
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="${YARD_DEMO_ROOT:-/tmp/switchyard-demo}"
export YARD_DEMO="$here"
export SWITCHYARD_CONFIG_DIR="$root/config"
export SWITCHYARD_STATE_DIR="$root/state"
export SWITCHYARD_RUNTIME_DIR="$root/run"
# The demo board neither closes the real apps' drawers nor takes their socket.
export BAR_ANCHOR_RUNTIME_DIR="$root/run/bar-anchor"
export PATH="$here/bin:$PATH"
mkdir -p "$SWITCHYARD_CONFIG_DIR" "$SWITCHYARD_STATE_DIR"
cp "$here/config.toml" "$SWITCHYARD_CONFIG_DIR/config.toml"
# A week of believable history, so the History tab has a story on day one.
if [ ! -f "$SWITCHYARD_STATE_DIR/history/runs.jsonl" ]; then
  python3 "$here/seed-history.py" "$SWITCHYARD_STATE_DIR" >/dev/null 2>&1 || true
fi
bin="${YARD_BIN:-$here/../../target/debug}"
mkdir -p "$SWITCHYARD_CONFIG_DIR/tasks.d"
cp "$here/tasks.d/"*.toml "$SWITCHYARD_CONFIG_DIR/tasks.d/"
cat >>"$SWITCHYARD_CONFIG_DIR/config.toml" <<PEERS

[[peer]]
name = "rime"
ssh = ["$here/bin/demo-ssh", "$root"]
host = "rime"
yard = "$bin/yard"
attended = ["$here/bin/demo-ssh", "$root"]

[[peer]]
name = "hoarfrost"
ssh = ["$here/bin/demo-ssh", "$root"]
host = "hoarfrost"
yard = "$bin/yard"
PEERS
# hoarfrost's last copy, from before it went away.
mkdir -p "$SWITCHYARD_STATE_DIR/peers/hoarfrost"
[ -f "$SWITCHYARD_STATE_DIR/peers/hoarfrost/copy.json" ] ||
  sed "s/\"since\":0/\"since\":$(($(date +%s) - 9000))/g" "$here/peers/hoarfrost-copy.json" >"$SWITCHYARD_STATE_DIR/peers/hoarfrost/copy.json"
# rime: a daemon of its own, with its plos backup pull failed once.
start_rime() {
  local p="$root/peer-rime"
  mkdir -p "$p/config/tasks.d" "$p/state" "$p/run"
  printf '[shelf]\nbinds = false\n[summary]\nname = "rime"\n' >"$p/config/config.toml"
  cp "$here/peers/rime/tasks.d/"*.toml "$p/config/tasks.d/"
  SWITCHYARD_CONFIG_DIR="$p/config" SWITCHYARD_STATE_DIR="$p/state" SWITCHYARD_RUNTIME_DIR="$p/run" "$bin/yard" daemon >"$p/daemon.log" 2>&1 &
  rime=$!
  (
    sleep 1
    export SWITCHYARD_CONFIG_DIR="$p/config" SWITCHYARD_STATE_DIR="$p/state" SWITCHYARD_RUNTIME_DIR="$p/run"
    "$bin/yard" run daily-report >/dev/null 2>&1 || true
    "$bin/yard" run plos-backup-pull >/dev/null 2>&1 || true
  ) &
}
case "${1:-}" in
  env)
    echo "export YARD_DEMO='$YARD_DEMO' SWITCHYARD_CONFIG_DIR='$SWITCHYARD_CONFIG_DIR' SWITCHYARD_STATE_DIR='$SWITCHYARD_STATE_DIR' SWITCHYARD_RUNTIME_DIR='$SWITCHYARD_RUNTIME_DIR' BAR_ANCHOR_RUNTIME_DIR='$BAR_ANCHOR_RUNTIME_DIR' PATH='$here/bin:$bin':\"\$PATH\""
    ;;
  daemon)
    start_rime
    trap 'kill $rime 2>/dev/null' EXIT
    "$bin/yard" daemon
    ;;
  *)
    start_rime
    "$bin/yard" daemon &
    daemon=$!
    trap 'kill $daemon $rime 2>/dev/null' EXIT
    sleep 0.5
    "$bin/yard-board"
    ;;
esac
