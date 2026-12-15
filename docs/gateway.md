# Node gateway

`agentux-gateway` (in `aux`: `aux node ...`) connects one AgentUX node to [AgentUX Command](https://github.com/agentux-os/agentux-command), the remote control plane, over the [AgentUX Protocol](https://github.com/agentux-os/agentux-protocol) (AUXP v1). It reads everything from the local `agentuxd` API and never exposes the daemon's socket, its database, worktrees or credentials.

```sh
AGENTUX_NODE_TOKEN=... aux node enroll https://command.example.org --organization org-acme
aux node status
aux node trust <anchor> # confirm Command's keys (signed commands)
aux node gateway        # foreground; on AgentUX: systemctl --user enable --now agentux-gateway
aux node leave
```

`enroll` takes an **enrollment token** issued by the Command server (`auxe1_<instanceId>_...` or `auxe2_<instanceId>_<trust anchor>_...`, single use, expiring), read from `$AGENTUX_NODE_TOKEN` or stdin, never from the command line. Before sending it, the node asks the server for its instance id (`GET /v1/instance`) and stops when it is not the server the token names, so a token never goes to another Command server. It then trades the token at `/v1/enroll` for its own credential, its node id (unique on that server) and its organization, and writes `~/.config/agentux/node.json` (mode 0600) with them and the server's **instance id, pinned**:

- every answer that names the server, and the command connection (`X-AgentUX-Command-Instance`), must carry that instance id; otherwise the gateway stops (a DNS name moved to another Command server takes no node with it);
- every command must carry it (`commandInstanceId`) and the node's organization, or it is refused.

Two Command servers in one institution therefore never share or take nodes. A node joins a server only with a token from it; there is no discovery. A static token set on the server (`AGENTUX_COMMAND_NODE_TOKENS`) still works with `--organization`, without pinning.

## Signed commands

A Command that holds its keys ([agentux-protocol ADR 0022](https://github.com/agentux-os/agentux-protocol/blob/main/docs/adr/0022-signed-commands.md)) returns them at enrollment: its node CA certificates and command-signing keys. The node keeps them in `node.json`, under `trust`:

- **With an `auxe2_` token**, it checks them against the trust anchor the token carries and refuses the enrollment when they differ, so a proxy can not hand over other keys. They are *confirmed*.
- **With an `auxe1_` token**, it keeps them *unconfirmed* (trust on first use). Confirm them with the anchor printed on Command's host (`deploy/scripts/keys.sh anchor` there), never one the Office shows: `aux node trust <anchor>`, `aux node enroll --trust-anchor <anchor>`, or `command.trustAnchor` in a [provision file](provision.md).

Every node offers `command.signatures.v1`. A node that holds the keys verifies **every** command before acting on it or looking it up in its record of answers: the signature, the key, `organizationId`, `nodeId`, `commandInstanceId`, and `expiresAt` with 60 seconds of clock skew. It does so whatever the hello result says, so a proxy can not switch it off. A command that fails is refused with `command_signature_invalid`, logged, and reported to Command as `command.denied`. A signed resend gets the answer the node recorded, which is then kept 25 hours from that resend. Nodes must keep time (chronyd on AgentUX OS). `aux node status` shows the anchor in use and whether it is confirmed.

`node.keys` hands the keys over the connection and rotates them. A node without keys takes them from it on first use, *unconfirmed*, only if the command is signed by one of the keys it carries; confirm them as above. A node with keys takes only a `node.keys` signed by a key it already trusts, keeps its confirmation, and from then on trusts exactly the keys it carries: during a rotation Command sends the old and the new key, then the new one alone. The keys go to `node.json` before the node answers, so they survive a restart.

## TLS

Command is reached over `https` (plain `http` only on this machine). Every connection the node makes, to Command and for MCP probes, uses one TLS configuration (`agentux-tls`):

- **Post-quantum key exchange.** The hybrid X25519MLKEM768 is offered first, so traffic recorded today cannot be decrypted later with a quantum computer. A server without it gets X25519 or a NIST curve. For Command, put it behind a TLS terminator that supports X25519MLKEM768 (OpenSSL 3.5 or later, rustls with `aws-lc-rs`, Go 1.24 or later).
- **The system's trust store.** The node trusts the certificate authorities of the system, not a list built into the binary. A Command served with an organization's own CA is trusted once that CA is added to the system (on AgentUX OS: copy it to `/etc/pki/ca-trust/source/anchors/` and run `update-ca-trust`). `SSL_CERT_FILE` and `SSL_CERT_DIR` work as with other tools.

## Node certificate

A Command with a node CA ([agentux ADR 0031](https://github.com/agentux-os/agentux/blob/main/docs/adr/0031-node-identity-with-mtls.md), [agentux-protocol ADR 0023](https://github.com/agentux-os/agentux-protocol/blob/main/docs/adr/0023-node-certificates.md)) gives each node a TLS client certificate, and the node proves who it is in the handshake:

- **At enrollment** the node makes its own Ed25519 key, which never leaves it, and sends a certificate request with the token. Command answers with a certificate whose only name is `agentux://<instance>/<organization>/<node>`, valid for 30 days. The node checks that it names this node and is for its key, and keeps both in `node.json` (mode 0600), so the key and its certificate are always replaced together.
- **On every connection** to a Command that asks for one, the node presents it: to `/v1/protocol/messages` and to the command connection.
- **Renewal.** The node offers `node.certificates.v1` in its hello. When Command accepts it and a third of the certificate's life is left, or the node has none yet (enrolled before, or with a Command that had no CA then), the gateway makes a new key and request, writes them to `node.json` as `pendingCertificate` *before* sending them, and sends `node.certificate.renew`. A lost answer is asked for again with the same request, and Command returns the same certificate. With the answer, the new key and certificate replace the old ones together and the next requests present it.
- A Command without a node CA ignores the request, and the node keeps using its credential.

- **The credential goes.** Once the node has a certificate, the gateway checks, at most once an hour, whether Command takes it alone: it sends a heartbeat with neither credential nor certificate, which Command must refuse (401), then one with the certificate only, which Command must accept. Then it deletes the credential from `node.json` and stops sending it, so nothing that works without the node's key is left on disk. Behind a proxy that terminates TLS, the second request fails and the node keeps its credential. Nodes with a static token keep it.

`aux node status` shows the certificate, until when it is valid, and whether the credential is gone. A node without a credential whose certificate expired (offline for more than its lifetime) is enrolled again with a new token. An organization can make Command refuse credentials altogether with `organization.node_authentication: certificate` in its definition.

## What it sends (read-only phase)

| Message | When |
|---|---|
| `node.hello` | On start: capabilities, AgentUX version, the last event sequence it handed out |
| `node.heartbeat` | Every 30 s: `status`, `capacity.activeRuns`, `capacity.waitingForHuman` |
| `node.status_changed` | When the gateway connects to local `agentuxd` (`ready`) or shuts down gracefully (`draining`) |
| `harness.status` | When the agent CLIs change, checked every 5 minutes and after limit changes: installed, signed in, version, spend, plan windows, limits |
| `harness.limits_changed` | When the usage limits in force change |
| `approval.requested` | A run waits for the human: kind, title, detail (cut at 4000 characters), options |
| `run.updated` / `run.completed` / `run.failed` | A run changed: state, step, roles and models, activity, cost and budget, branch, pull request, error, and once a session opened, `agentIsolation` (`mode` `none` or `bubblewrap`, `network`, and `source`: `project`, `node-policy`, `command` or `default`) |
| `execution.activity` | When an ACP session reports a tool call starting or reaching a terminal status: stable tool-call ID, session/role/run correlation and a generic safe summary. Tool titles, inputs, outputs, plans and reasoning are not sent. |
| `node.alert` | Relays a Core-owned alert state or removal when a local alert producer exists |

Messages are POSTed to `<command>/v1/protocol/messages` with `Authorization: Bearer <node token>`. Events carry a `sequence` that keeps growing across restarts (`~/.local/state/agentux/gateway.json`) and an `eventId` of `<nodeId>-<sequence>`. The gateway saves the pending outbox and its local event-log cursor atomically. After a restart it retries the same queued messages and resumes the daemon event stream from that cursor, preserving event IDs for retries. When `node.event_replay.v1` is accepted, sequenced events remain in the outbox until Command acknowledges a contiguous durable cursor; `node.resume` replays retained events in order and reports when the requested cursor expired. Without that capability, the gateway keeps legacy send-and-drain behavior. The outbox holds up to 5000 messages and drops the oldest first when full; runs go on regardless.

Node status and harness inventory changes are first persisted by Core with a local event sequence, then relayed through the same ordered outbox as other local events. The gateway reports `ready` only after it connects and subscribes to local `agentuxd`; a graceful gateway stop records `draining`. Its capacity object is currently empty. Alert events use the same path, but there is no concrete alert producer yet. The local capture-to-gateway sequence binding is persisted in Core SQLite; the gateway JSON file continues to hold its event cursor and retry outbox.

`execution.activity.v1` is offered in `node.hello` and used only when Command returns it in `acceptedCapabilities`. The current Core emits `tool_started`, `tool_completed` and `tool_failed` when the ACP adapter reports the corresponding status. It does not infer task trees, delegation, progress percentages or artifacts from provider-specific data. `node.event_replay.v1` is negotiated the same way.

Core also emits `task_created`, `task_status_changed`, `task_completed` and
`task_failed` for its own agent work in Command-owned runs, under the
[task activity contract](task-activity.md). The gateway maps each
`task_changed` event to `execution.activity` with the identity, attempt and
activity id Core committed in SQLite, so a replay sends the same ids. It sends
a task only when its run origin's organization matches the enrollment, and only
once Command accepted `execution.activity.v1`. Runtime-reported tasks are not
accepted.

Generic artifacts follow [artifacts.md](artifacts.md) and Protocol ADR 0020
(`artifact.lifecycle.v1`). The gateway implements both sides of that
capability, but uses them only when Command accepted it together with
`execution.activity.v1`, `node.event_replay.v1` and
`node.snapshot_checkpoint.v1`:

- **Activities:** Core's `artifact_available` and `artifact_removed` events
  become activities, with the Command run id, the Core task agent and an
  `artifact://<nodeId>/<artifactId>/<sha256>` reference to the exact revision.
  Only artifacts of the enrolled organization are sent.
- **`artifact.get`:** Command reads a revision in chunks of at most 256 KiB
  (`commandId`, `artifactId`, `sha256`, `offset`, `maxBytes`). Core serves it
  only to the organization owning the artifact's run, only at a revision that
  artifact published, and only while the revision is current or retained.
  Removed content stays readable for its 30-day retention and then answers that
  it is gone. An unknown artifact, a wrong digest and another organization's
  artifact all answer the same error, with no bytes. A chunk is a read of
  immutable content, so it is neither recorded as a command lifecycle nor
  cached. Each chunk is checked against the protocol bounds before it is sent.

`node.hello` offers `artifact.lifecycle.v1` and `node.snapshot_checkpoint.v1`
together. Command accepts them only with their dependencies, so no artifact
activity or chunk leaves the node unless checkpoints were accepted too.

### Snapshot checkpoints

When Command's event cursor has expired, it repairs its projections with an
atomic node snapshot checkpoint (Protocol ADR 0016). The gateway serves
`node.snapshot` only when Command accepted both `node.event_replay.v1` and
`node.snapshot_checkpoint.v1`.

1. **Capture and barrier.** The first request for a `checkpointId` captures
   every Core projection source and the SQLite event head in one read
   transaction (`snapshots.source_capture`). The serial event loop then
   sequences every local event up to that head before it reads the
   high-water sequence. The capture and `highWaterSequence` therefore name
   the same boundary.
2. **Pages.** The capture becomes the eleven AUXP inventories, sorted by entry
   id, in pages of at most `pageSize` (≤ 100) entries and 1 MiB each.
   - Only runs of the enrolled organization that Command started are included,
     each with its `run.start` command, and with its sessions, gate and tasks.
   - A session's working directory and the harness's own session id stay on
     the node.
   - Removals are not listed: the chain is a complete inventory, so what it
     does not name is gone.
   - With `artifact.lifecycle.v1`, only retrievable revisions are artifacts. A
     pull-request link is left out.
   - The chain is validated with `auxp::snapshot` before anything is stored.
3. **Pinning.** The pages are pinned in Core's store for 20 minutes
   (`snapshots.materialize`) before the first one is sent. A retry, a
   `pageToken` request, or a request after a gateway restart serves those
   exact pages (`snapshots.get`). Opening the same `checkpointId` with
   another starting cursor or page size is `checkpoint_conflict`. A token for
   pages that are no longer pinned is `snapshot_expired`.
4. **Failures.** These are answered with the AUXP failure in `error.data`, and
   nothing is ACKed:
   - a source that is incomplete, such as a run that predates its command
     record or damaged artifact content: `snapshot_unavailable`, retryable;
   - a single entry over 1 MiB: `snapshot_entry_too_large`;
   - more than 10 000 entries or 64 MiB: `snapshot_too_large`.
5. **The checkpoint ACK.** `node.events.ack` with
   `acknowledgementType: "snapshot_checkpoint"` and the `checkpointId` is
   accepted only when all of these hold:
   - every page of that checkpoint was served;
   - its starting cursor is still the last accepted ACK;
   - `throughSequence` is exactly its high-water sequence.

   Otherwise it is refused with one of:
   - `checkpoint_incomplete`;
   - `stale_checkpoint`;
   - `checkpoint_sequence_mismatch`.

   An accepted ACK retires the outbox through the high-water sequence like an
   event ACK. A `checkpointId` without that type, or that type without a
   `checkpointId`, is invalid. Which pages went out is kept in the gateway
   state file, so it survives a restart.

The node-alert contract assigns enrolled alert relay and authenticated organization/node scoping to the gateway. The relay is implemented; selecting and connecting a concrete local alert producer remains tracked in Core #102. See the [node alert contract](node-alerts.md). The gateway does not derive alerts from heartbeat or harness polling; Command derives fleet presence separately.

## Commands from Command

The gateway also keeps a command connection open: a WebSocket to `<command>/v1/protocol/connect?nodeId=<id>` with the node token, reconnecting with backoff. Each command Command sends is checked, then run against the local agentuxd, held, or refused:

- It must be for this node (`nodeId`), carry a `commandId`, and carry no credentials.
- The node policy, `/etc/agentux/node-policy.yaml`, decides: `allow` runs it, `confirm` holds it, `deny` refuses it. Methods the policy does not know are refused. `aux node status` shows the policy in force.

```yaml
commands:
  run.start: confirm        # default
  preferences.set: confirm  # default
  limits.clear: deny
agents:
  isolation: required       # every agent session in the sandbox; default optional
```

| Method | Default | What it does on the node |
|---|---|---|
| `run.snapshot`, `harness.list`, `harness.test` | allow | `runs.get`, `harnesses.list`, `harnesses.test` |
| `run.cancel`, `request.resolve`, `bus.post`, `limits.clear` | allow | cancel a run, approve or deny a request (`resolution`, `answer`), post on a run's bus (`message.body`, `message.to`), lift a limit |
| `run.pause`, `run.resume` | allow | not implemented by agentuxd yet: `-32601` |
| `run.start`, `preferences.set` | confirm | start a run on the project whose origin is `repository` (cloned into `~/src` when the node has none), with optional `agents` and `models` per role; with `missionId` and `runId` (and `definitionVersion`), the run belongs to that mission run of Command, and its `run.*` events carry `missionId`, `correlationId` (Command's run id), `definitionVersion` and `origin` (ADR 0015); replace the agent preferences |

| `catalog.apply` | confirm | apply the organization's tool catalog and policies (below) |

A held command answers `-32010` and sends `command.denied` (`awaiting_local_confirmation`); a refused one answers `-32011` (`denied_by_policy`). Held commands wait in `~/.local/state/agentux/gateway-pending.json`:

```sh
aux node pending              # what Command asked for
aux node confirm <commandId>  # run it (within a few seconds)
aux node reject <commandId>
```

The gateway durably records safe lifecycle states (`received`, confirmation or denial, `executing`, and the outcome) in Core SQLite, scoped to the enrolled organization. Projection rows contain no command parameters, credentials, or arbitrary results. `run.start` records its stable Command run ID as an operation idempotency key; after an uncertain outcome, a retry with that same key can recover the existing Core run, while a changed key is rejected. Other advanced commands are not automatically executed again after restart and require local reconciliation. The local pending-confirmation file still contains the parameters needed to execute a command after an operator accepts it; completed results remain there until Core durably commits `command.completed` to its event outbox.

When a gateway process starts, before it opens the command connection, it calls `commands.interrupt_unfinished` for its organization. Every command a previous process left `executing` becomes `interrupted`, because nothing runs it any more and whether its effect happened is unknown. A `run.start` may still be recovered with its operation key; any other interrupted command needs local reconciliation and is never replayed. The other states are already accurate after a crash:

- `received`: not decided yet. Command's resend of the same `commandId` takes it through policy again.
- `awaiting_confirmation` and `confirmed`: held in the pending file and run once decided.
- Terminal states stay as they are.

So the gateway is the complete producer of its organization's Command lifecycle inventory, and snapshot capture sources the `command` family from it. Rows are kept and never removed.

### Organization catalogs

The gateway offers `organization.catalog.v1` (protocol ADR 0021). Command sends `catalog.apply` with the organization's bundle: MCP servers, skills and instructions, node policy decisions and tool permissions, as JSON text with its SHA-256 and a per-node `applyRevision`. By default someone at the node confirms it (`aux node confirm`), as with `preferences.set`.

- **Checks before anything changes:** the digest of the exact text; the bundle's organization and `catalogVersion`; the protocol's rules (skills from pinned Git only, no `catalog.apply` in its node policy); and this node's catalog rules. A revision lower than the applied one, or the same revision with another digest, is refused as `catalog_stale`; the same revision and digest answers `unchanged`. A refusal carries `error.data` `{code, applyRevision, retryable}` and leaves the previous bundle in force.
- **Where it is kept:** `~/.local/state/agentux/organization-catalog.json` (`$XDG_STATE_HOME`), readable by the user only, replaced whole by a rename. `node.hello` reports it as `appliedCatalog`.
- **Tools:** the organization's layer sits between the machine's and the user's catalogs. Its `locked` entries hold over the user's and the project's; a locked machine entry holds over it. Secrets stay `{secret: NAME}` references resolved on this machine.
- **Node policy:** for each method, the stricter of `/etc/agentux/node-policy.yaml` (with its defaults) and the bundle's decision holds. Where the node's own decision is the stricter, the apply result lists it in `conflicts`. Only this node's file decides `catalog.apply` itself. If the applied bundle cannot be read, every command waits for someone at the node.
- **Tool permissions:** the bundle's `permissions` are a floor under every project's. When both name a rule for a role and category, the stricter holds; when only one does, that one. The run's log names an organization rule as `organization permissions...`.
