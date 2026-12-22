#!/usr/bin/bash
# Headless supervisor entrypoint for agentux-node containers (ADR 0032).
#
# Performs one-time enrollment from a secret file piped over stdin (never argv
# or env), hard-gates `--auto-approve-permissions`, and execs the native
# `aux node serve` supervisor (which manages `aux daemon` and the gateway,
# writes daemon.pid/gateway.pid, and handles ordered SIGTERM draining).
set -euo pipefail
umask 077

log() {
    printf 'agentux-node: %s\n' "$*" >&2
}

die() {
    log "error: $*"
    exit 1
}

state_dir="${AGENTUX_NODE_STATE_DIR:-/var/lib/agentux-node}"
socket_timeout="${AGENTUX_NODE_SOCKET_TIMEOUT:-30}"
drain_timeout="${AGENTUX_NODE_DRAIN_TIMEOUT:-90}"
node_kind="${AGENTUX_NODE_KIND:-autonomous_container}"
max_active_runs="${AGENTUX_NODE_MAX_ACTIVE_RUNS:-}"
policy_file="${AGENTUX_NODE_POLICY_FILE:-/etc/agentux/node-policy.yaml}"
token_file="${AGENTUX_NODE_TOKEN_FILE:-/run/secrets/agentux-node-enrollment-token}"

# Reject env-var token delivery: PID 1 environment persists in /proc and
# container inspect output. Always use a mounted secret file piped on stdin.
if [[ -n "${AGENTUX_NODE_TOKEN:-}" ]]; then
    die "AGENTUX_NODE_TOKEN env var is forbidden; mount a single-use token file at AGENTUX_NODE_TOKEN_FILE instead"
fi

# Explicit XDG and credential paths under the persistent state volume.
export HOME="$state_dir"
export XDG_CONFIG_HOME="$state_dir/.config"
export XDG_STATE_HOME="$state_dir/.local/state"
export XDG_DATA_HOME="$state_dir/.local/share"
export XDG_CACHE_HOME="$state_dir/.cache"
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp/agentux-runtime}"
export CREDENTIALS_DIRECTORY="${CREDENTIALS_DIRECTORY:-/run/agentux-credentials}"

install -d -m 0700 "$XDG_CONFIG_HOME/agentux" \
    "$XDG_STATE_HOME/agentux" \
    "$XDG_DATA_HOME/agentux" \
    "$XDG_CACHE_HOME" \
    "$XDG_RUNTIME_DIR/agentux" \
    "$HOME/src"

node_json="$XDG_CONFIG_HOME/agentux/node.json"
socket_path="$XDG_RUNTIME_DIR/agentux/agentuxd.sock"

policy_requires_isolation() {
    local file="$1"
    [[ -r "$file" ]] || return 1
    awk '
        /^[[:space:]]*#/ || /^[[:space:]]*$/ { next }
        /^agents:[[:space:]]*$/ { in_agents = 1; next }
        /^[^[:space:]]/ { in_agents = 0; next }
        in_agents && /^[[:space:]]+isolation:[[:space:]]*required[[:space:]]*(#.*)?$/ { found = 1 }
        END { exit(found ? 0 : 1) }
    ' "$file"
}

# One-time enrollment when node.json does not exist yet.
if [[ ! -f "$node_json" ]]; then
    [[ -n "${AGENTUX_COMMAND_URL:-}" ]] \
        || die "node.json is missing and AGENTUX_COMMAND_URL is not set"
    [[ -r "$token_file" ]] \
        || die "node.json is missing and enrollment token file is not readable: $token_file"

    IFS= read -r first_line < "$token_file" || true
    [[ -n "$first_line" ]] || die "enrollment token file is empty: $token_file"

    if [[ "${AGENTUX_NODE_ALLOW_UNANCHORED_TOKEN:-0}" != "1" && "$first_line" != auxe2_* ]]; then
        die "refusing non-auxe2_ enrollment token; issue a tokenVersion 2 token with trust anchor (or set AGENTUX_NODE_ALLOW_UNANCHORED_TOKEN=1 for local dev)"
    fi
    unset first_line

    enroll_args=("node" "enroll" "$AGENTUX_COMMAND_URL")
    if [[ -n "${AGENTUX_NODE_ID:-}" ]]; then
        enroll_args+=("--node-id" "$AGENTUX_NODE_ID")
    fi
    if [[ -n "${AGENTUX_NODE_ORGANIZATION:-}" ]]; then
        enroll_args+=("--organization" "$AGENTUX_NODE_ORGANIZATION")
    fi
    if [[ -n "${AGENTUX_COMMAND_TRUST_ANCHOR:-}" ]]; then
        enroll_args+=("--trust-anchor" "$AGENTUX_COMMAND_TRUST_ANCHOR")
    fi

    log "enrolling node with $AGENTUX_COMMAND_URL"
    aux "${enroll_args[@]}" < "$token_file"
    [[ -f "$node_json" ]] || die "enrollment completed without writing $node_json"
    chmod 0600 "$node_json"
else
    chmod 0600 "$node_json"
    log "reusing existing enrollment at $node_json"
fi

serve_args=(
    "--socket" "$socket_path"
    "node" "serve"
    "--node-kind" "$node_kind"
    "--socket-timeout" "$socket_timeout"
    "--drain-timeout" "$drain_timeout"
)
if [[ -n "$max_active_runs" ]]; then
    serve_args+=("--max-active-runs" "$max_active_runs")
fi
if [[ "${AGENTUX_NODE_DRAIN_UNTIL_IDLE:-0}" == "1" ]]; then
    serve_args+=("--drain-until-idle")
fi
if [[ "${AGENTUX_NODE_FAKE_AGENTS:-0}" == "1" ]]; then
    serve_args+=("--fake-agents")
fi

# Hard-gate --auto-approve-permissions behind three explicit preconditions.
if [[ "${AGENTUX_NODE_AUTO_APPROVE_PERMISSIONS:-0}" == "1" ]]; then
    [[ "${AGENTUX_NODE_AUTO_APPROVE_ACK:-}" == "I_UNDERSTAND" ]] \
        || die "AGENTUX_NODE_AUTO_APPROVE_PERMISSIONS=1 requires AGENTUX_NODE_AUTO_APPROVE_ACK=I_UNDERSTAND"
    policy_requires_isolation "$policy_file" \
        || die "AGENTUX_NODE_AUTO_APPROVE_PERMISSIONS=1 requires agents.isolation: required in $policy_file"
    jq -e '.trust.confirmed == true' "$node_json" >/dev/null 2>&1 \
        || die "AGENTUX_NODE_AUTO_APPROVE_PERMISSIONS=1 requires confirmed Command keys (.trust.confirmed == true in node.json)"
    log "WARNING: enabling --auto-approve-permissions (all three preconditions satisfied)"
    serve_args+=("--auto-approve-permissions")
fi

log "starting native supervisor (aux node serve)"
exec aux "${serve_args[@]}"
