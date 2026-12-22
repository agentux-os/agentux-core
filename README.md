<p align="center">
  <a href="https://agentuxos.org">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/agentux-os/agentux/main/brand/svg/lockup-dark.svg">
      <img alt="AgentUX" src="https://raw.githubusercontent.com/agentux-os/agentux/main/brand/svg/lockup-light.svg" width="340">
    </picture>
  </a>
</p>

<p align="center">
  <a href="https://github.com/agentux-os/agentux-core/releases/latest"><img alt="RPM downloads" src="https://img.shields.io/github/downloads/agentux-os/agentux-core/total?label=RPM%20downloads&logo=linux&labelColor=0b0d10&color=c6f36b"></a>
  <a href="https://github.com/agentux-os/agentux-core/releases/latest"><img alt="Latest RPM release" src="https://img.shields.io/github/v/release/agentux-os/agentux-core?include_prereleases&label=latest%20RPM&labelColor=0b0d10&color=4f7d0b"></a>
</p>

<h3 align="center">agentux-core: the daemon, CLI and agent bus that make coding agents work as one team</h3>

<p align="center">
  <a href="https://github.com/agentux-os/agentux-core/actions/workflows/ci.yml"><img alt="CI" src="https://img.shields.io/github/actions/workflow/status/agentux-os/agentux-core/ci.yml?branch=main&label=ci&logo=github&labelColor=0b0d10"></a>
  <a href="https://github.com/agentux-os/agentux-core/actions/workflows/release.yml"><img alt="RPM release" src="https://img.shields.io/github/actions/workflow/status/agentux-os/agentux-core/release.yml?label=rpm%20build&logo=fedora&logoColor=white&labelColor=0b0d10"></a>
  <a href="https://github.com/agentux-os/agentux-core/releases"><img alt="Latest release" src="https://img.shields.io/github/v/release/agentux-os/agentux-core?include_prereleases&label=release&labelColor=0b0d10&color=4f7d0b"></a>
  <a href="rust-toolchain.toml"><img alt="Rust" src="https://img.shields.io/badge/built%20with-Rust-4f7d0b?logo=rust&logoColor=white&labelColor=0b0d10"></a>
  <a href="https://agentclientprotocol.com"><img alt="Agent Client Protocol" src="https://img.shields.io/badge/harnesses-ACP%20%C2%B7%20MCP-4f7d0b?labelColor=0b0d10"></a>
  <a href="LICENSE"><img alt="License" src="https://img.shields.io/github/license/agentux-os/agentux-core?labelColor=0b0d10&color=4f7d0b"></a>
  <a href="https://agentuxos.org"><img alt="Website" src="https://img.shields.io/badge/website-agentuxos.org-c6f36b?labelColor=0b0d10"></a>
</p>

<p align="center">
  <a href="https://agentuxos.org"><b>Website</b></a> ·
  <a href="https://download.agentuxos.org"><b>Download</b></a> ·
  <a href="docs/api.md"><b>Docs</b></a> ·
  <a href="https://github.com/agentux-os/agentux/blob/main/docs/getting-started.md"><b>Getting started</b></a> ·
  <a href="https://github.com/agentux-os/agentux-core/releases"><b>Releases</b></a>
</p>

The orchestration engine of [AgentUX](https://github.com/agentux-os/agentux): the daemon, CLI and integrations that let coding agents from different vendors work as one team.

> **Status:** early. `agentuxd` runs pipelines from `agentux.yaml` as persisted state machines in run worktrees, with gates, bounded loops, approvals and crash recovery, and `aux` drives it over a local socket. Agent steps run in real harness sessions over ACP (Claude Code, Codex, OpenCode and Antigravity, through their ACP adapters), with agent permission requests in the approvals inbox, session events in the event log, budgets enforced from reported cost, and pull requests opened with `gh`. Agents talk to each other and to you through the agent bus, an MCP server the daemon gives every session. `--fake-agents` swaps in a scripted fake. Design decisions live in [agentux/docs/adr](https://github.com/agentux-os/agentux/tree/main/docs/adr).

## Releases and packages

Every versioned release is built and smoke-tested by [`.github/workflows/release.yml`](.github/workflows/release.yml), then published automatically with RPMs for `x86_64` and `aarch64`. The links always resolve to the newest GitHub release; no README edit is needed when a new `v*` tag is published.

- [Latest release and RPMs](https://github.com/agentux-os/agentux-core/releases/latest)
- [Release workflow](https://github.com/agentux-os/agentux-core/actions/workflows/release.yml)

## At a glance

Two binaries, one RPM:

- **`agentuxd`** is the daemon. It owns every run: the git worktree, the harness sessions (Claude Code, Codex, OpenCode, Antigravity CLI), the pipeline state in SQLite and the agent bus. It serves the cockpit and `aux` over a local socket. On the [AgentUX image](https://github.com/agentux-os/agentux-os) it already runs as a systemd user service.
- **`aux`** is its terminal twin: everything the cockpit does, from a shell or over SSH.

A first run, from inside any git repository:

```sh
aux run . --prompt "Add a /health endpoint" --watch   # plan → implement → test → review → PR, in its own worktree
aux ps                                                # runs, and what is waiting for you
aux approve <request-id>                              # approve the plan (or a permission request)
aux attach <session-id>                               # open a session in its vendor's own TUI; Ctrl-] detaches
```

No daemon running, or no vendor logins yet? `aux daemon --fake-agents` starts one in the foreground with a scripted fake agent, so you can watch a run go all the way to a pull request. Installing outside the image: [Install](#install). Every command: [Running](#running).

## Contents

[Components](#components) · [Install](#install) · [Running](#running) · [Crates](#crates) · [Build and test](#build-and-test) · [Next steps](#next-steps) · [Relevant ADRs](#relevant-adrs) · [License](#license)

## Components

| Component | Responsibility |
|---|---|
| `agentuxd` | Daemon. Owns runs, git worktrees, harness sessions and workflow state (SQLite). Serves the API used by the cockpit and `aux`. |
| `aux` | CLI twin of the cockpit: `aux run`, `aux ps`, `aux attach` (a session in its harness's own TUI), `aux approve`. Works over SSH. |
| Harness adapters | Drive Claude Code, Codex, OpenCode and Antigravity CLI through the Agent Client Protocol, with each CLI's headless mode as fallback. |
| Workflow engine | Executes pipelines declared in each project's `agentux.yaml`: plan → implement → test → review → PR, with approval gates and bounded retries. |
| Agent bus | MCP server exposed to every harness so agents can message each other, request cross-vendor reviews, hand off work and escalate to the human. |

## Install

The AgentUX image ships `aux` and `agentuxd` preinstalled from the `agentux` RPM. On another Fedora 44 system, download the `.rpm` for your architecture (`x86_64` or `aarch64`) from the [releases](https://github.com/agentux-os/agentux-core/releases) and install it:

```sh
sudo dnf install ./agentux-<version>-1.fc44.$(uname -m).rpm
systemctl --user enable --now agentuxd.service   # optional: run the daemon as a user service
```

It installs `/usr/bin/aux`, `/usr/bin/agentuxd` and the user unit `/usr/lib/systemd/user/agentuxd.service`, requires `git` and recommends `gh`. On an rpm-ostree system, use `rpm-ostree install` instead of `dnf`.

The RPM is built by [`.github/workflows/release.yml`](.github/workflows/release.yml) in a Fedora 44 container from [`packaging/agentux.spec`](packaging/agentux.spec): pushing a `v<version>` tag that matches the workspace version in `Cargo.toml` builds it for x86_64 and aarch64 (each natively, on GitHub's x86_64 and arm64 runners), installs and smoke-tests each in a clean container of its architecture, and attaches both to the GitHub release; running the workflow manually leaves them as workflow artifacts (`agentux-rpm-x86_64`, `agentux-rpm-aarch64`). CI runs the tests on both architectures too.

## Running

```sh
aux daemon [--fake-agents] [--auto-approve-permissions]
                                    # agentuxd in the foreground (or: agentuxd, or the systemd unit below)
aux run [project-dir] --prompt "Add a health endpoint" [--issue 42] [--watch]
aux ps [--all]                      # runs, and approvals and agent permission requests waiting for you
aux ps --json [--all]               # the same as one JSON object, for status bars and scripts (exit 3: daemon down)
aux approve <request-id> [-m note]
aux deny <request-id> [-m reason]
aux answer <request-id> <answer>    # answer an agent's question (ask_human)
aux watch <run-id>                  # history, then live events (bus traffic included) until the run ends
aux bus <run-id>                    # the run's agent bus log
aux bus <run-id> --post <to> <text> # post on it as the human (to: role:<name>, session:<id> or run)
aux say <session-id> <text>         # message a live agent session (after its current turn)
aux attach <session-id> [--shell]   # open the session in its harness's own TUI here; Ctrl-] detaches
aux cancel <run-id>
```

The socket is `$XDG_RUNTIME_DIR/agentux/agentuxd.sock` (override with `--socket` or `$AGENTUX_SOCKET`); state lives in `$XDG_STATE_HOME/agentux/agentuxd.db`. [`contrib/agentuxd.service`](contrib/agentuxd.service) is a systemd user unit for the image.

A run gets its own worktree, then walks the pipeline: agent steps call the executor, gates run the configured checks with `sh -c` in the worktree (on the host, or with `isolation.mode: podman` in a rootless container that sees only the worktree, see below), failures and requested changes loop back within `max_attempts`/`max_rounds`, and `approve: true` pauses the run until `aux approve`. Each transition is committed before its side effect, so a restarted daemon resumes every unfinished run, re-running a step that was interrupted. The API, event stream and lifecycle are documented in [docs/api.md](docs/api.md), as is the JSON of [`aux ps --json`](docs/api.md#aux-ps---json).

<details>
<summary>More detail: sessions, the agent bus, terminal mode, checks, commits, review verdicts, permissions, budget and pull requests</summary>

How agent steps work:

- **Sessions.** Each role gets one harness session (the role's `harness` from `agentux.yaml`, launched as in the [`agentux-harness` table](crates/agentux-harness/README.md#harnesses)) in the run's worktree, started when the run first reaches the role (or when a bus message wakes the role) and reused by its later steps. Each harness uses the login you set up for it. Sessions end with the run; after a daemon restart, new ones start. A role's `model` is selected through ACP when the harness offers a model choice (a session config option of category `model`); otherwise the session uses the harness's default and its log says so.
- **Agent bus.** Every session gets the `agentux` MCP server (`aux bus-stdio` with a per-session token) and, before its first prompt, a short prompt saying who it is and how to use the bus. Agents message each other, request reviews, hand off and ask you questions (`question` requests: `aux answer <id> <text>`). A message wakes its recipient with a prompt (after its current turn), or starts the session of a role that has none; exchanges stop at `bus.max_turns_per_exchange`. Everything is logged: `aux bus <run-id>`, `aux watch`. You can post too (`aux bus <run-id> --post role:reviewer <text>`, API `bus.post`), with the same wakes. After a daemon restart, each run's bus is rebuilt from its log: exchange turn counts, reply routing, and mail nobody was woken for yet. Details in [docs/api.md](docs/api.md#agent-bus).
- **Talking to a session.** `aux say <session-id> <text>` (API `sessions.prompt`) sends your message to a live session as an extra turn, after the turn in progress; it is logged as a `human` message of the session.
- **Terminal mode.** `aux attach <session-id>` (API `terminals.open`, which the cockpit's xterm.js uses too) opens the session in its harness's own TUI on a pseudo-terminal the daemon manages, resuming the same vendor session: `claude --resume <id>`, `codex resume <id>`, `opencode --session <id>` (for all three the ACP session id is the vendor's id; it is the session's `vendorSessionId`). After the turn in progress, the daemon stops the session's ACP adapter and marks the session `attached`: its turns (steps, bus wakes, `aux say`) wait. When the TUI exits or you detach (Ctrl-]), the daemon reopens the session over ACP with `session/load`, so the agent keeps what was said in the TUI, and the waiting turns run. A harness that cannot resume a session in its TUI (Antigravity), or a TUI that does not start, gets a shell in the run's worktree with a banner saying why; `--shell` asks for the shell. The remote terminal follows the local window size. Details in [docs/api.md](docs/api.md#terminal-mode).
- **Prompts** ([`prompts.rs`](crates/agentuxd/src/prompts.rs)) are self-contained: the run's prompt or issue, the step, the role, the plan, and the gate output or review comments that sent the run back. The planner's reply is the plan.
- **Checks.** Each check runs in its own process group with its `timeout`; a check that times out fails with the output so far, and on timeout or cancel the whole group is killed, so nothing it started keeps running. With `isolation.mode: podman` ([ADR 0009](https://github.com/agentux-os/agentux/blob/main/docs/adr/0009-container-isolation-for-checks.md)) each check is `podman run --rm --replace --pull=missing --userns=keep-id --security-opt=no-new-privileges --network=none -v <worktree>:<worktree>:Z -v <git-dir>:<git-dir>:ro,z -w <worktree> <image> sh -c <command>`: the worktree at its own path, the repository's git directory read-only so `git` works, no home directory, host environment or credentials, and no network unless `network: true` (then Podman's default rootless network). The image is resolved from the commit the run started from, so an agent editing `devcontainer.json` cannot change it. A timed-out or cancelled check's container is removed (`podman rm --force`). If the checks cannot run at all — Podman missing, an image that cannot be pulled (Podman exit 125), an unreadable `devcontainer.json` — the run fails with that reason instead of looping back to the agent. Agents themselves still run on the host.
- **Commits.** Agents are told to edit files and not commit; after each `implement` and `custom` step the daemon commits whatever changed in the worktree (`git add --all`, so keep build artifacts such as `__pycache__/` in `.gitignore`: files left by a planner or reviewer running the tests end up in the next commit), with a subject derived from the run (`<title>`, `Fix failing checks: <title>`, `Address review comments: <title>`). Without a git identity it commits as `AgentUX <agentux@localhost>`.
- **Review verdicts.** The reviewer is asked to end with a fenced JSON block, `{"verdict": "APPROVE" | "CHANGES_REQUESTED", "comments": ...}`. The last such object wins; without one, the last upper-case `APPROVE` / `CHANGES_REQUESTED` keyword does; without either, the reviewer is asked once more, then the step fails.
- **Permissions.** When an agent asks before a tool call, the run waits (`waiting`) with a `permission` request in `aux ps`; the agent waits for `aux approve` or `aux deny`. A denial tells the agent no and the run goes on. `--auto-approve-permissions` allows everything without asking: **dangerous**, since agents can then run any command with your user's rights; use it only for unattended runs in a sandbox you trust. (Some harnesses, OpenCode among them, run tools without asking through ACP; then there is nothing to approve.)
- **Budget.** Harnesses that report cost update the run's `costUsd`. Before each agent step, a run over `budget.max_usd_per_run` pauses with a `budget` request; approving gives it another `max_usd_per_run`, denying fails it. A single step can overshoot.
- **Pull requests.** With a GitHub `origin` and `gh` logged in, the `pull_request` step pushes `aux/<run-id>` and opens a pull request (title: the run's title; body: the request, the plan and the review), or reuses the one already open for the branch. Otherwise the branch stays and the step records `PR skipped: <reason>`.

</details>

Other commands:

```sh
aux validate [path]                 # check agentux.yaml (file or project dir) without starting a run;
                                    # shows checks with their timeouts and where they run (isolation, image);
                                    # without a file, shows the default pipeline and detected checks
aux exec --harness <id> [--cwd <dir>] "<prompt>"
aux worktree create <run-id> [--from <ref>] [--base-dir <dir>] [--repo <dir>]
aux worktree list [--repo <dir>]
aux worktree remove <run-id> [--force] [--delete-branch] [--repo <dir>]
aux bus-stdio                       # the agentux MCP server for one session (agentuxd passes this to harnesses,
                                    # with the token in $AGENTUX_BUS_SESSION_TOKEN; --session-token <t> also works)
aux bus-stdio --standalone [--project <dir>] [--role <r>]   # the same on an in-memory bus, for trying the tools by hand
```

`aux worktree` and `aux exec` are development aids: `agentuxd` manages run worktrees itself, and `aux exec` runs one prompt against a harness (`claude-code`, `codex`, `opencode`, `antigravity`), streams what it does and asks y/n for each permission request; Ctrl-C cancels the turn.

`aux bus-stdio` is the stdio MCP server harnesses launch to reach the bus: `agentuxd` passes it in ACP `session/new` with the session's token in its environment (not on the command line, where other local users could read it), and it forwards each tool call to the daemon (see the [`agentux-bus` README](crates/agentux-bus/README.md#transport-and-the-daemon-bridge)).

## Agent sandbox

Agent sessions can run in a Bubblewrap sandbox ([ADR 0023](https://github.com/agentux-os/agentux/blob/main/docs/adr/0023-agent-session-sandbox.md), as amended by [ADR 0024](https://github.com/agentux-os/agentux/blob/main/docs/adr/0024-agent-sandbox-security-boundaries.md)). A project opts in:

```yaml
isolation:
  agents:
    mode: bubblewrap   # none | bubblewrap
    network: outbound  # outbound (default) | none
```

**Who decides.** In this order:
1. A machine can require the sandbox for every session in `/etc/agentux/node-policy.yaml` (`agents: { isolation: required }`). This wins over a project's `mode: none`.
2. Otherwise the project's `mode` decides.
3. A project that doesn't set `mode` runs on the host, except for runs started from AgentUX Command, which get the sandbox.

`aux node status` shows the machine's setting. A run records the weakest isolation any of its sessions had: `aux ps` shows `host` or `sandbox` under AGENTS, its JSON and `runs.get` carry `agentIsolation` (`mode`, `network`, `source`), and so do its AUXP `run.*` events.

A sandboxed session sees:

- **The system** read-only, and a private `/tmp` and `/run`.
- **An empty home**, holding only:
  - the run's worktree;
  - the repository's git directory, read-only except for objects, refs, logs and the run's own worktree entry (deleting a branch or adding a submodule therefore fails in the sandbox); the worktree's `.git` file is read-only too;
  - its harness's own sandbox state in `~/.local/share/agentux/sandbox/state/<harness>/`, with the CLI pointed there (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, XDG directories), so the host's CLI settings, hooks and MCP configuration are neither seen nor changed;
  - the one credential file it shares with the host (Claude Code's `.credentials.json`, Codex's `auth.json`, OpenCode's `auth.json`);
  - its install;
  - a sandbox-only npm cache;
  - a bus socket of its own that serves only its session's bus calls.

It never sees the daemon's control socket, `/run/user` (D-Bus, keyring, SSH agent), the user's other files, or other harnesses' keys.

**Network.** `outbound` is a network namespace of its own through pasta, with no route to the host's loopback. Where the daemon runs with `no-new-privileges`, as in a node container, it also needs `unshare` and `setpriv` (util-linux).

**Git.** It uses no user configuration, and makes unsigned commits with the host's identity.

**What still gets through.** It can reach the LAN and the internet, and send out what it can read: the worktree and its own harness's login. That's why this phase is for workstations; production nodes wait for the allow-list proxy.

**Extra paths.** A project can't give a sandbox more of the host. The machine (`/etc/agentux/sandbox.yaml`) or the user (`~/.config/agentux/sandbox.yaml`, which no sandbox can write) can, read-only: `read_only: [~/.cargo/registry]`. A path is refused, with a note in the run's log, if it:
- doesn't exist or goes through a symlink;
- is the home or `/`;
- is, contains or is inside a credential or harness-state location (`~/.ssh`, `~/.gnupg`, keyrings, `~/.config/gh`, `~/.aws`, `~/.kube`, `~/.docker`, browser profiles, `~/.claude`, `~/.codex`, …).

**Hooks in the worktree.** The run's log warns when the repository's `core.hooksPath` points into the worktree, where the agent can edit the hooks. The daemon's own commits and pushes run no hooks, in sandboxed runs or not: checks belong in a `gate` step. With Git LFS, whose `pre-push` hook uploads the files, run `git lfs push` yourself.

**Failures.** A missing `bwrap` or `pasta` fails the session instead of running it unconfined. The TUI handoff opens in the same sandbox. Antigravity isn't supported in the sandbox until its paths are verified.

**Checking it with your real agents.** `scripts/sandbox-real-harnesses.sh` runs each agent CLI you're signed in to in the sandbox, on a throwaway project and an `agentuxd` of its own (its own socket and database; your daemon and runs aren't touched). Each agent is asked to create a file in its worktree and to try writing one in `$HOME` and one in the project's main checkout. The script checks that the run recorded `agentIsolation` `bubblewrap/outbound`, that the session ran that harness and finished, that the file is in the worktree, and that nothing landed outside. Then it runs one harness again with `network: none`, which must fail with a message rather than hang. It needs `aux` (and `agentuxd`, or `aux daemon` stands in), `bwrap`, `pasta`, `git` and `jq`:

```sh
cargo build --release --locked --bin aux --bin agentuxd
scripts/sandbox-real-harnesses.sh --bin target/release                # claude-code, codex, opencode
scripts/sandbox-real-harnesses.sh --harness codex --harness antigravity --keep
```

Harnesses that aren't installed or signed in are skipped. It prints a PASS/FAIL/SKIP table per harness and check and exits non-zero on a FAIL. It runs the agents unattended (`--auto-approve-permissions`, inside the sandbox) and spends a little of your plan or API credit. It prints nothing from your environment or the CLIs' files. The logs go to a directory it names at the end; they hold the agents' replies and stderr, so review them before sharing. Your `~/.config/agentux` (preferences, tool catalog, `sandbox.yaml`) is left out unless you pass `--user-config`. CI runs the same script with `--fake`: scripted ACP agents and a throwaway home, through the real Bubblewrap and pasta.

## Tool catalog (MCP servers, instructions and skills)

Declare an MCP server once and every harness's sessions get it: Claude Code, Codex, OpenCode and Antigravity alike. agentuxd hands the servers to each session in ACP's `session/new`, next to the `agentux` bus, so there's no per-CLI configuration file to keep in sync. A run that falls back to another harness keeps its tools.

The catalog has four layers, merged by name. A later layer replaces an entry of the same name:

1. `/etc/agentux/tools.yaml`: the machine's (provisioning).
2. The organization's, applied by AgentUX Command with `catalog.apply` (see [docs/gateway.md](docs/gateway.md#organization-catalogs)). Its skills come only from pinned Git sources.
3. `~/.config/agentux/tools.yaml`: the user's.
4. The `tools` section of the project's `agentux.yaml`.

```yaml
mcp:                      # in agentux.yaml, under `tools:`
  - name: github
    command: github-mcp-server
    args: [stdio]
    env:
      GITHUB_PERSONAL_ACCESS_TOKEN: { secret: GITHUB_PERSONAL_ACCESS_TOKEN }
      GITHUB_TOOLSETS: repos,issues
    harnesses: [claude-code, codex]   # optional: every harness when left out
```

An HTTP server (MCP's streamable HTTP transport) gives a `url` instead of a `command`: `https://`, or `http://` on this machine. Its `headers` can be values or secrets (`Authorization: { secret: LINEAR_TOKEN }`). ACP passes HTTP servers only to agents that declare `mcpCapabilities.http`, and a session whose harness doesn't support them says which ones it goes without. `aux tools add NAME --url URL [--header NAME=VALUE] [--secret-header NAME=SECRET]` adds one.

Secrets are references. agentuxd looks each one up when a session starts, from its own environment, a systemd credential, or the desktop's secret service (`secret-tool store --label=NAME agentux-key NAME`). It passes the value to that server only. An entry whose secret isn't set is left out, and so is an entry that isn't for the session's harness. The run's log says which and why, never with a value. `aux tools [--project DIR] [--harness NAME]` shows the merged catalog and whether each secret is set. `aux tools add NAME --command CMD [--arg A]… [--env VAR=VALUE]… [--secret VAR=SECRET]… [--harness H]…` adds or replaces an entry in the user's catalog (`--file` for another one), `aux tools remove NAME` takes it out, and `aux tools test NAME` starts the server (or, for a `url` entry, reaches it over HTTP with its headers), initializes MCP and lists its tools.

**Instructions.** The catalog's `instructions` are text that every harness's sessions get, like a `CLAUDE.md` or `AGENTS.md` shared by all of them:

```yaml
instructions:             # in agentux.yaml, under `tools:`
  - name: house-style
    text: |
      Write commit messages in the imperative, in English.
    harnesses: [codex]    # optional: every harness when left out
```

agentuxd adds them to the session prompt that comes before a session's first turn, under "Instructions from the AgentUX tool catalog", each under its name. Nothing is written into the vendors' own files, so a project's `CLAUDE.md` and `AGENTS.md` stay as the project wrote them, and a run that falls back to another harness gets the same instructions. A text is at most 16 KiB. `aux tools` and the cockpit's Tools section list the instructions with their size.

**Skills** ([ADR 0026](https://github.com/agentux-os/agentux/blob/main/docs/adr/0026-tool-catalog-skills.md)) are Agent Skills directories (`SKILL.md` and its files), from a local `path` or a `git` repository pinned to a full commit (`rev`, optionally `subdir` and a `digest`):

```yaml
skills:
  - name: pdf
    git: https://github.com/anthropics/skills
    rev: 0123456789abcdef0123456789abcdef01234567
    subdir: skills/pdf
    harnesses: [claude-code, codex]   # optional
```

The catalog validates them as the ADR says:
- an Agent Skills name;
- exactly one source;
- no branch or tag names;
- no password or token in a Git URL;
- in a project's `agentux.yaml`, only relative paths inside the repository.

Delivering skills to sessions comes next; for now `aux tools` lists them.

**Locked entries.** In the machine catalog (`/etc/agentux/tools.yaml`) and the organization's, any entry (MCP server, instruction or skill) can carry `locked: true`. An entry of the same name in a later layer is then left out, and the run's log says so. A locked machine entry also holds over the organization's. `locked` anywhere else is a validation error, and `aux tools add` refuses a locked name.

## Crates

A Cargo workspace. What exists today:

| Crate | What it does |
|---|---|
| [`agentux-config`](crates/agentux-config) | Types, parsing and strict validation of `agentux.yaml` ([ADR 0005](https://github.com/agentux-os/agentux/blob/main/docs/adr/0005-agentux-yaml.md)). Unknown keys fail with line and column; rule violations are reported together, each with its field path (`pipeline[2].on_fail`). Without a file, the built-in default pipeline (the ADR's example) applies, with its `lint` and `test` checks detected from the project (justfile recipes, Cargo, npm scripts, pytest/ruff via uv, Go); with nothing detected, the gate step is left out. Also `isolation` ([ADR 0009](https://github.com/agentux-os/agentux/blob/main/docs/adr/0009-container-isolation-for-checks.md)): whether checks run on the host or in rootless Podman, and in which image (`image`, else the `image` of `.devcontainer/devcontainer.json`, else `registry.fedoraproject.org/fedora-toolbox:44`), and each check's `timeout` (default 30 minutes). |
| [`agentux-harness`](crates/agentux-harness) | Drives a harness through the Agent Client Protocol ([ADR 0002](https://github.com/agentux-os/agentux/blob/main/docs/adr/0002-harness-integration-via-acp.md)): spawns it in a worktree, opens a session, sends prompts, streams vendor-neutral events, routes permission requests to the caller, cancels. Knows how to launch Claude Code, Codex, OpenCode and (experimental) Antigravity. |
| [`agentux-worktree`](crates/agentux-worktree) | Creates, lists and removes the git worktree of a run: branch `aux/<run-id>`, checked out under a configurable base directory. Shells out to `git`. |
| [`agentux-store`](crates/agentux-store) | SQLite persistence (bundled SQLite): projects, runs, step attempts, approval requests and the event log, with schema migrations. Every change is one transaction; events are broadcast only after commit. |
| [`agentux-api`](crates/agentux-api) | API types, the JSON-RPC envelope and an async client, shared by the daemon, `aux` and the cockpit backend. |
| [`agentux-bus`](crates/agentux-bus) | The agent bus ([ADR 0004](https://github.com/agentux-os/agentux/blob/main/docs/adr/0004-unified-interface-and-agent-bus.md)): sessions with a scoped identity (run, project, role, vendor), mailboxes, routing to a session, a role, the run or the human, `request_review`, `handoff`, `get_run_state` and `ask_human`, with the `bus` limits from `agentux.yaml` (allowed tools, turns per exchange). Every exchange is an audit event; delivery is a wake event the daemon turns into an ACP prompt. Served to each session as the `agentux` MCP server (rmcp), with the session system prompt, in-process or through `agentuxd` (`DaemonEndpoint`, behind `aux bus-stdio`). |
| [`agentuxd`](crates/agentuxd) | The daemon: run state machine ([ADR 0003](https://github.com/agentux-os/agentux/blob/main/docs/adr/0003-workflow-engine.md)), the ACP step executor (`AcpExecutor`, with the step prompts in `prompts.rs` and the `gh` pull request step in `forge.rs`), the agent bus of each run (`bus.rs`) and the API on a Unix socket ([docs/api.md](docs/api.md)). Also a library, so `aux daemon` runs the same code. |
| [`agentux-fake-agent`](crates/agentux-fake-agent) | Test support, not shipped: a scriptable ACP agent that runs in-process over a byte pipe, used by the harness and daemon tests. |
| [`aux-cli`](crates/aux-cli) | The `aux` binary. |

## Build and test

Needs `git` and a Rust toolchain; [`rust-toolchain.toml`](rust-toolchain.toml) pins the version, and `rustup` picks it up.

```sh
cargo build                          # binary at target/debug/aux
cargo test                           # worktree tests create throwaway repos in a temp dir
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
```

CI runs the last three on every pull request.

Linux is the target. The crate holding `aux` is named `aux-cli` because `aux` is a reserved file name on Windows.

## Next steps

- Per-project permission policies in `agentux.yaml`; harness-specific model selection where ACP offers none.
- Headless fallbacks for the harnesses, behind the same `Harness` trait ([ADR 0002](https://github.com/agentux-os/agentux/blob/main/docs/adr/0002-harness-integration-via-acp.md)).
- Agent bus: the token budget per run from ADR 0004; logging reads so restored mailboxes are exact.
- Terminal mode: the `agentux` bus inside the harness TUI; taking a session over mid-turn.

## Relevant ADRs

- [0002 — Harness integration via ACP](https://github.com/agentux-os/agentux/blob/main/docs/adr/0002-harness-integration-via-acp.md)
- [0003 — Workflow engine](https://github.com/agentux-os/agentux/blob/main/docs/adr/0003-workflow-engine.md)
- [0004 — Unified interface and agent bus](https://github.com/agentux-os/agentux/blob/main/docs/adr/0004-unified-interface-and-agent-bus.md)
- [0005 — Pipelines in `agentux.yaml`](https://github.com/agentux-os/agentux/blob/main/docs/adr/0005-agentux-yaml.md)
- [0009 — Optional container isolation for check commands](https://github.com/agentux-os/agentux/blob/main/docs/adr/0009-container-isolation-for-checks.md)

## License

[Apache 2.0](LICENSE)

## Runs with real agents

`.github/workflows/real-harnesses.yml` runs the whole pipeline (plan,
implement, gate, review, pull request) with Claude Code, Codex and
Antigravity on a small sandbox project (`tests/e2e/`), on demand: it costs
money on the vendors' APIs. A harness without credentials is skipped; the
workflow's header lists the secrets each needs, and the optional sandbox
repository where the run opens (and then closes) a draft pull request. The
same script runs in CI with scripted agents, so its plumbing cannot rot:

```sh
AGENTUX_E2E_FAKE=1 sh tests/e2e/run-real.sh claude-code target/debug   # scripted
sh tests/e2e/run-real.sh codex target/release                           # real, OPENAI_API_KEY set
```
