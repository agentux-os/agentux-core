# `agentux-node` Container Image

Lightweight headless OCI worker image for running AgentUX execution nodes alongside [AgentUX Command](https://github.com/agentux-os/agentux-command) (see [ADR 0032](https://github.com/agentux-os/agentux/blob/main/docs/adr/0032-workstation-iso-and-containerized-autonomous-nodes.md)).

> **Phase 1 evaluation scope (ADR 0024):** Until host-enforced egress allowlist filtering blocks `10.89.42.0/24`, RFC1918/ULA, link-local/cloud metadata (`169.254.0.0/16`, `fe80::/10`, `fd00:ec2::254`), and inter-node traffic, autonomous container nodes are for **trusted repositories / non-production evaluation**.

## Build

```sh
# Base image without pre-installed vendor CLIs/adapters:
podman build -f Containerfile.node -t agentux-node:latest .

# With pinned ACP adapters pre-installed read-only under /opt/agentux/acp:
podman build -f Containerfile.node --build-arg HARNESSES=claude-code,codex -t agentux-node:claude-codex .
```

Pin `BASE_IMAGE` (and deployed `agentux-node` references) by `@sha256:` digest in release pipelines.

- Supported `HARNESSES` values: `none` (default), `all`, or a comma-separated subset of `claude-code,codex,opencode`. `opencode` is accepted but not installed: add it in an image of your own.
- `antigravity` is excluded because it is not supported under `agents.isolation: required` (ADR 0024).
- Pre-installed ACP adapters live in `/opt/agentux/acp` (`root:root`, `0755`, read-only), outside `/var/lib/agentux-node`, so persistent volumes never shadow them and runs cannot poison a shared writable cache. `agentux-harness` automatically resolves executable binaries from `${AGENTUX_ACP_DIR:-/opt/agentux/acp}/node_modules/.bin` and falls back to `npx -y` when absent.

## Published images and verification

`.github/workflows/node-image.yml` publishes multi-arch (`linux/amd64` and `linux/arm64`) images to `ghcr.io/agentux-os/agentux-node`:

- Pushes to `main` publish `:main` and `:sha-<12>`.
- Pushes of a `vX.Y.Z` tag matching `Cargo.toml` publish `:X.Y.Z`, `:latest`, and `:sha-<12>`.
- The same tags ending in `-codex` (`:latest-codex`, `:X.Y.Z-codex`, …) are the image with Codex.
- Providing `OPENAI_API_KEY` through `CREDENTIALS_DIRECTORY` (or the daemon's environment) authenticates Codex automatically over ACP using an ephemeral tmpfs `CODEX_HOME` so `auth.json` is never written to disk; you can also sign in interactively once with `podman exec -i <node> codex login --with-api-key < key-file`.
- The tags without a suffix have **no agent**: such a node connects to Command but can't run an agent step. Use them as a base image.
- There is no published image with Claude Code, which has its own [terms](https://code.claude.com/docs/en/legal-and-compliance): build it with `HARNESSES=claude-code` as above.
- Always pin deployments by manifest-list digest: `ghcr.io/agentux-os/agentux-node@sha256:<digest>`.

Verify the keyless Fulcio/Rekor signature with `cosign`:

```sh
cosign verify \
  --certificate-identity-regexp '^https://github\.com/agentux-os/agentux-core/\.github/workflows/node-image\.yml@refs/(heads/main|tags/v.*)$' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  ghcr.io/agentux-os/agentux-node@sha256:<digest>
```

Verify the SPDX SBOM attestation attached to each per-architecture image digest (`amd64` or `arm64`):

```sh
gh attestation verify \
  oci://ghcr.io/agentux-os/agentux-node@sha256:<arch-digest> \
  --owner agentux-os \
  --predicate-type https://spdx.dev/Document
```

## Runtime configuration

Runs non-root as `uid/gid 10002` (distinct from `agentux-command`'s `10001`).

### Environment variables

| Variable | Default | Purpose |
|---|---|---|
| `AGENTUX_COMMAND_URL` | *(required on first boot)* | HTTPS Command URL (plain `http://` works only on loopback). |
| `AGENTUX_NODE_TOKEN_FILE` | `/run/secrets/agentux-node-enrollment-token` | Single-use `auxe2_` enrollment token file, piped to `aux node enroll` via stdin. `AGENTUX_NODE_TOKEN` env var is refused. |
| `AGENTUX_NODE_ALLOW_UNANCHORED_TOKEN` | `0` | Set `1` only for local dev with `auxe1_` tokens. |
| `AGENTUX_NODE_ID` | *(optional)* | Passed as `--node-id` during enrollment. |
| `AGENTUX_NODE_ORGANIZATION` | *(optional)* | Passed as `--organization` (static tokens only). |
| `AGENTUX_COMMAND_TRUST_ANCHOR` | *(optional)* | Passed as `--trust-anchor` during enrollment. |
| `AGENTUX_NODE_STATE_DIR` | `/var/lib/agentux-node` | Persistent volume root (`node.json`, `gateway.json`, `gateway-answers/`, `gateway-pending.json`, `organization-catalog.json`, `agentuxd.db`, `artifacts/`, `src/`). |
| `CREDENTIALS_DIRECTORY` | `/run/agentux-credentials` | Mount provider API keys and MCP secrets as `0400` files owned by `10002` here — never as `type=env`. |
| `SSL_CERT_FILE` | *(system default)* | Mount a **combined** CA bundle (public roots + org CA) here for non-root containers; `/etc/pki/ca-trust/source/anchors/` is ignored without root `update-ca-trust`. |
| `AGENTUX_NODE_SOCKET_TIMEOUT` | `30` | Seconds to wait for `agentuxd.sock`. |
| `AGENTUX_NODE_DRAIN_TIMEOUT` | `90` | Seconds to wait for `aux node gateway` to emit `draining`, optionally wait for active runs, and flush on `SIGTERM`. |
| `AGENTUX_NODE_DRAIN_UNTIL_IDLE` | `0` | Set `1` to pass `--drain-until-idle` to `aux node serve`: after emitting `draining` and refusing new `run.start` commands, wait for active runs to finish (up to `AGENTUX_NODE_DRAIN_TIMEOUT`) before exiting. |
| `AGENTUX_NODE_FAKE_AGENTS` | `0` | Set `1` to pass `--fake-agents` to `aux daemon`. |
| `AGENTUX_NODE_AUTO_APPROVE_PERMISSIONS` | `0` | Entrypoint flag mapped to `aux daemon --auto-approve-permissions`. Fails closed unless `AGENTUX_NODE_AUTO_APPROVE_ACK=I_UNDERSTAND`, `agents.isolation: required` is in `/etc/agentux/node-policy.yaml`, and `.trust.confirmed == true` in `node.json`. Prefer Office `request.resolve`. |

## Nested Bubblewrap + `pasta` inside containers

`deploy/node/node-policy.yaml` sets `agents.isolation: required` and `catalog.apply: confirm`. Running `isolation.agents.mode: none` inside a persistent multi-run container is prohibited (ADR 0024 / ADR 0031).

- Use a minimal seccomp profile permitting user namespaces and `/dev/net/tun` — never `--privileged`, `--security-opt seccomp=unconfined`, or `--security-opt label=disable`.
- In rootless Podman, pass `--security-opt unmask=/proc/*` (Quadlet `Unmask=/proc/*`) so nested `bwrap --unshare-user --unshare-pid --proc /proc` can mount a private `/proc` inside the container without `--privileged`.
- `no-new-privileges` is supported: `agentuxd` notices it and starts `pasta` through `unshare` and `setpriv` (util-linux), since `bwrap` can't start from `pasta`'s own user namespace there. `pasta` needs `/dev/net/tun` (Quadlet `AddDevice=/dev/net/tun`).
- Do **not** remove `pasta --no-map-gw`; verify container DNS resolution works under `--no-map-gw`.
- If a runtime cannot support nested `bwrap` + `pasta`, use VM-isolated nodes (`aux provision`) until Phase 2's single-run ephemeral `container` mode ships.
- Delete the single-use enrollment secret after first boot succeeds (`node.json` is persisted).
