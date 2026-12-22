#!/usr/bin/bash
# Container healthcheck for agentux-node (ADR 0032).
#
# Checks file permissions, supervisor PIDs, and local `aux ps --json`.
# Never prints config files, tokens, or secrets.
#
# Known limitation: verifies local agentuxd and gateway process liveness, not
# remote Command WebSocket connectivity or certificate validity (tracked for
# Phase 2 `aux node serve`).
set -euo pipefail

state_dir="${AGENTUX_NODE_STATE_DIR:-/var/lib/agentux-node}"
config_home="${XDG_CONFIG_HOME:-$state_dir/.config}"
runtime_dir="${XDG_RUNTIME_DIR:-/tmp/agentux-runtime}"
node_json="$config_home/agentux/node.json"
runtime_agentux="$runtime_dir/agentux"
socket_path="$runtime_agentux/agentuxd.sock"
daemon_pid_file="$runtime_agentux/daemon.pid"
gateway_pid_file="$runtime_agentux/gateway.pid"

check_mode() {
    local path="$1"
    local expected="$2"
    local actual
    actual="$(stat -c '%a' "$path" 2>/dev/null || true)"
    [[ "$actual" == "$expected" ]]
}

check_pid_file() {
    local file="$1"
    local pid
    [[ -r "$file" ]] || return 1
    pid="$(<"$file")"
    [[ "$pid" =~ ^[0-9]+$ ]] || return 1
    kill -0 "$pid" 2>/dev/null
}

[[ -f "$node_json" ]] || exit 1
check_mode "$node_json" "600" || exit 1
[[ -d "$runtime_agentux" ]] || exit 1
check_mode "$runtime_agentux" "700" || exit 1
check_pid_file "$daemon_pid_file" || exit 1
check_pid_file "$gateway_pid_file" || exit 1
[[ -S "$socket_path" ]] || exit 1

aux --socket "$socket_path" ps --json >/dev/null 2>&1 || exit 1
