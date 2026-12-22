//! `aux`, the terminal twin of the AgentUX cockpit.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use agentux_config::{Config, ConfigError, FILE_NAME, IsolationMode, format_timeout};
use agentux_worktree::Worktrees;
use clap::{Args, Parser, Subcommand};

mod attach;
mod bus_stdio;
mod exec;
mod provision;
mod remote;
mod sonar;

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

#[derive(Parser)]
#[command(name = "aux", version, about = "AgentUX command-line interface")]
struct Cli {
    /// agentuxd socket [default: $AGENTUX_SOCKET, else
    /// $XDG_RUNTIME_DIR/agentux/agentuxd.sock]
    #[arg(long, global = true)]
    socket: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check an agentux.yaml without starting a run
    Validate {
        /// File to check, or a project directory containing agentux.yaml
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// Create, list and remove run worktrees by hand (development aid)
    #[command(subcommand)]
    Worktree(WorktreeCommand),
    /// Send one prompt to a harness over ACP and stream what it does
    /// (development aid; asks y/n for each permission request)
    Exec {
        /// Harness to run: claude-code, codex, opencode or antigravity
        #[arg(long)]
        harness: String,
        /// Working directory of the harness
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
        prompt: String,
    },
    /// Serve the agentux bus as a stdio MCP server for one harness session
    /// (agentuxd passes this command to every harness it starts)
    BusStdio(bus_stdio::BusStdioArgs),
    /// Run the daemon in the foreground
    Daemon {
        /// SQLite database [default: $XDG_STATE_HOME/agentux/agentuxd.db, else
        /// ~/.local/state/agentux/agentuxd.db]
        #[arg(long)]
        database: Option<PathBuf>,
        /// Answer agent steps with a scripted fake instead of real harnesses
        #[arg(long)]
        fake_agents: bool,
        /// DANGEROUS: allow every tool call agents ask permission for
        /// (commands, file edits, fetches) without asking you. Only for
        /// unattended runs in a sandbox you trust
        #[arg(long)]
        auto_approve_permissions: bool,
    },
    /// Start a run in a project
    Run {
        /// Project directory (inside a git repository)
        #[arg(default_value = ".")]
        project_dir: PathBuf,
        /// What to do
        #[arg(long, short)]
        prompt: Option<String>,
        /// Issue number on the project's forge
        #[arg(long, short)]
        issue: Option<u64>,
        /// Run title [default: first line of the prompt, or "Issue #N"]
        #[arg(long)]
        title: Option<String>,
        /// Follow the run after starting it, like `aux watch`
        #[arg(long, short)]
        watch: bool,
        /// The agent of a role for this run, as ROLE=HARNESS
        /// (`--agent implementer=opencode`); repeatable
        #[arg(long = "agent", value_name = "ROLE=HARNESS")]
        agents: Vec<String>,
        /// The model of a role for this run, as ROLE=MODEL
        /// (`--model planner=opus`); repeatable
        #[arg(long = "model", value_name = "ROLE=MODEL")]
        models: Vec<String>,
    },
    /// List the agent CLIs: installed, signed in, version, spending, usage
    /// limits
    Agents {
        /// Print the daemon's `harnesses.list` as JSON
        #[arg(long)]
        json: bool,
    },
    /// List the agents' usage limits in force, or lift one
    Limits {
        #[command(subcommand)]
        command: Option<LimitsCommand>,
    },
    /// Send an agent a short test prompt, to see that it is set up and
    /// answers
    Test {
        /// claude-code, codex, opencode or antigravity
        harness: String,
        #[arg(long)]
        model: Option<String>,
    },
    /// List active runs and pending approvals
    Ps {
        /// Include finished runs
        #[arg(long, short)]
        all: bool,
        /// Print one JSON object instead of a table (schema in docs/api.md);
        /// exits with 3 and `{"daemon":"down"}` when the daemon is unreachable
        #[arg(long)]
        json: bool,
    },
    /// Approve a pending request (a plan, a step, a budget overrun, or an
    /// agent's permission to run a tool)
    Approve {
        request_id: String,
        /// Note recorded with the decision
        #[arg(long, short)]
        message: Option<String>,
    },
    /// Deny a pending request: an agent asking permission is told no and
    /// carries on; any other denial fails the run
    Deny {
        request_id: String,
        /// Reason recorded with the decision
        #[arg(long, short)]
        message: Option<String>,
    },
    /// Answer an agent's question (asked with the bus's ask_human)
    Answer {
        request_id: String,
        /// The answer: one of the question's options, or free text
        #[arg(required = true, num_args = 1..)]
        answer: Vec<String>,
    },
    /// Follow a run's events, bus traffic included, until it finishes
    Watch { run_id: String },
    /// Print a run's agent bus log, or post on it as the human with --post
    Bus {
        run_id: String,
        /// Post a message as the human to `role:<name>`, `session:<id>` or
        /// `run` (wakes the recipients, except for `run`)
        #[arg(long, value_name = "TO", requires = "text")]
        post: Option<String>,
        /// Answer this bus message id (with --post)
        #[arg(long, value_name = "MESSAGE_ID", requires = "post")]
        reply_to: Option<u64>,
        /// The message (with --post)
        #[arg(num_args = 0.., requires = "post")]
        text: Vec<String>,
    },
    /// Send a message to a live agent session as the human; it is handled
    /// after the session's current turn
    Say {
        session_id: String,
        /// Stop the current turn: the agent continues from your message, in
        /// the same session and step
        #[arg(long, short)]
        interrupt: bool,
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
    },
    /// Open a live session in its harness's own TUI, in this terminal
    /// (Claude Code, Codex and OpenCode resume the same session; other
    /// harnesses get a shell in the run's worktree). Turns the daemon would
    /// send the session wait meanwhile. Detach with Ctrl-]
    Attach {
        session_id: String,
        /// A shell in the run's worktree instead of the TUI
        #[arg(long)]
        shell: bool,
    },
    /// Cancel a run (its worktree and branch are kept)
    Cancel { run_id: String },
    /// Connect this node to AgentUX Command (the remote control plane)
    #[command(subcommand)]
    Node(NodeCommand),
    /// Set this machine up from a provision file (profile, Command
    /// enrollment, node policy, agent preferences), as root: for fleets of
    /// virtual machines. See docs/provision.md
    #[command(subcommand)]
    Provision(ProvisionCommand),
    /// Show the agent preferences (~/.config/agentux/agents.yaml), or
    /// replace them with a YAML or JSON file (`-` for stdin)
    Preferences {
        /// Print JSON instead of YAML
        #[arg(long)]
        json: bool,
        /// Replace the preferences with this file
        #[arg(long, value_name = "FILE")]
        set: Option<PathBuf>,
    },
    /// Show the tool catalog: the MCP servers every harness's sessions get
    /// (/etc/agentux/tools.yaml, ~/.config/agentux/tools.yaml and the
    /// project's agentux.yaml `tools`), and whether their secrets are set
    Tools {
        #[command(subcommand)]
        command: Option<ToolsCommand>,
        /// Project whose agentux.yaml adds to the catalog
        #[arg(long, default_value = ".")]
        project: PathBuf,
        /// Only what this harness's sessions get
        #[arg(long)]
        harness: Option<String>,
    },
    /// Run a read-only AgentUX Sonar & PQC readiness audit
    Sonar(sonar::SonarArgs),
}

#[derive(Subcommand)]
enum ToolsCommand {
    /// Check a skill directory and print its digest, for a catalog entry's
    /// `digest` (ADR 0026): only regular files and directories, within the
    /// limits, with a SKILL.md that has a description
    Digest {
        /// The skill's directory (the one with SKILL.md)
        dir: PathBuf,
    },
    /// Add an MCP server to a catalog file (the user's by default), or
    /// replace the one of the same name
    Add {
        /// The server's name, as agents see its tools
        name: String,
        /// The command that starts it (MCP over stdio)
        #[arg(long, required_unless_present = "url", conflicts_with = "url")]
        command: Option<String>,
        /// An HTTP server's URL instead of a command (https://, or http://
        /// on this machine)
        #[arg(long)]
        url: Option<String>,
        /// An HTTP request header with its value
        #[arg(long = "header", value_name = "NAME=VALUE")]
        headers: Vec<String>,
        /// An HTTP request header taken from a secret
        #[arg(long = "secret-header", value_name = "NAME=SECRET")]
        secret_headers: Vec<String>,
        /// An argument to the command (repeat for more)
        #[arg(long = "arg", value_name = "ARG", allow_hyphen_values = true)]
        args: Vec<String>,
        /// An environment variable with its value
        #[arg(long = "env", value_name = "VAR=VALUE")]
        env: Vec<String>,
        /// An environment variable taken from a secret (a systemd
        /// credential, or the secret service's `agentux-key SECRET`)
        #[arg(long = "secret", value_name = "VAR=SECRET")]
        secrets: Vec<String>,
        /// Only for this harness's sessions (repeat for more)
        #[arg(long = "harness", value_name = "HARNESS")]
        harnesses: Vec<String>,
        /// The catalog file to change [default: ~/.config/agentux/tools.yaml]
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Remove an MCP server from a catalog file (the user's by default)
    Remove {
        name: String,
        /// The catalog file to change [default: ~/.config/agentux/tools.yaml]
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Start an MCP server from the catalog (or reach an HTTP one) and list
    /// the tools it offers
    Test {
        name: String,
        /// Project whose agentux.yaml adds to the catalog
        #[arg(long, default_value = ".")]
        project: PathBuf,
        /// Seconds to wait for its answers
        #[arg(long, default_value_t = 30)]
        timeout: u64,
    },
}

#[derive(Subcommand)]
enum ProvisionCommand {
    /// Apply one provision file (YAML or JSON)
    Apply {
        file: PathBuf,
        /// Only check the file
        #[arg(long)]
        dry_run: bool,
    },
    /// Find a provision file (kernel command line, QEMU fw_cfg, a disk
    /// labelled AGENTUX, /boot, /etc/agentux) and apply it, once
    Auto,
}

#[derive(Subcommand)]
enum NodeCommand {
    /// Join a Command server with an enrollment token it issued
    /// (auxe1_... or auxe2_...). The token is read from $AGENTUX_NODE_TOKEN, or from the
    /// first line of stdin, so it stays out of the shell history. The node
    /// pins the server's instance id and takes commands from it only
    Enroll {
        /// Command's URL (https://...; http only to this machine)
        url: String,
        /// The organization, only for a static token (an enrollment token
        /// carries it)
        #[arg(long)]
        organization: Option<String>,
        /// The node's name at Command [default: from the token, else
        /// node-<hostname>]
        #[arg(long)]
        node_id: Option<String>,
        /// The trust anchor of Command's keys, as `keys.sh anchor` prints it
        /// on Command's host: the keys the enrollment returns must match it
        #[arg(long)]
        trust_anchor: Option<String>,
    },
    /// Confirm the keys this node received from Command with their trust
    /// anchor, as `keys.sh anchor` prints it on Command's host (never one
    /// the Office shows)
    Trust { anchor: String },
    /// Show where this node reports to (never the token)
    Status,
    /// Forget the Command server: the gateway stops reporting
    Leave,
    /// List the commands from Command waiting for someone here to accept
    /// them (the node policy's `confirm`)
    Pending,
    /// Accept a waiting command: the gateway runs it
    Confirm { command_id: String },
    /// Reject a waiting command
    Reject { command_id: String },
    /// Run the gateway in the foreground: report this node to Command
    /// (agentux-os runs it as the agentux-gateway user service)
    Gateway {
        /// Optional node kind advertised in node.hello (`workstation` or `autonomous_container`)
        #[arg(long)]
        node_kind: Option<String>,
        /// Optional maximum concurrent active runs advertised in capacity.maxActiveRuns
        #[arg(long)]
        max_active_runs: Option<usize>,
    },
    /// Supervise both `agentuxd` and the node gateway in a single headless
    /// process (ADR 0032). Handles ordered SIGTERM draining and daemon exits.
    Serve {
        /// SQLite database [default: $XDG_STATE_HOME/agentux/agentuxd.db]
        #[arg(long)]
        database: Option<PathBuf>,
        /// Answer agent steps with a scripted fake instead of real harnesses
        #[arg(long)]
        fake_agents: bool,
        /// DANGEROUS: allow every tool call agents ask permission for
        #[arg(long)]
        auto_approve_permissions: bool,
        /// Optional node kind advertised in node.hello (`workstation` or `autonomous_container`)
        #[arg(long)]
        node_kind: Option<String>,
        /// Optional maximum concurrent active runs advertised in capacity.maxActiveRuns
        #[arg(long)]
        max_active_runs: Option<usize>,
        /// Seconds to wait for agentuxd's Unix socket on startup
        #[arg(long, default_value_t = 30)]
        socket_timeout: u64,
        /// Seconds to wait for the gateway to drain on shutdown
        #[arg(long, default_value_t = 90)]
        drain_timeout: u64,
        /// Wait for active runs to finish after entering draining state before exiting
        #[arg(long)]
        drain_until_idle: bool,
    },
}

#[derive(Subcommand)]
enum LimitsCommand {
    /// Say a limit no longer holds (credits added, the limit reset on the
    /// vendor's site): the agent is used again, and waiting runs go on
    Clear {
        harness: String,
        /// Only this model's limit
        #[arg(long)]
        model: Option<String>,
    },
}

#[derive(Subcommand)]
enum WorktreeCommand {
    /// Create branch aux/<RUN_ID> and check it out in a new worktree
    Create {
        run_id: String,
        /// Commit or branch to start from
        #[arg(long, default_value = "HEAD")]
        from: String,
        /// Directory for run worktrees [default: <repo>/../<repo-name>.worktrees]
        #[arg(long)]
        base_dir: Option<PathBuf>,
        #[command(flatten)]
        repo: RepoArg,
    },
    /// List run worktrees
    List {
        #[command(flatten)]
        repo: RepoArg,
    },
    /// Remove a run's worktree; the branch is kept unless --delete-branch is given
    Remove {
        run_id: String,
        /// Remove despite uncommitted changes, and delete the branch even if unmerged
        #[arg(long)]
        force: bool,
        /// Also delete the aux/<RUN_ID> branch
        #[arg(long)]
        delete_branch: bool,
        #[command(flatten)]
        repo: RepoArg,
    },
}

#[derive(Args)]
struct RepoArg {
    /// Repository to operate on
    #[arg(long, default_value = ".")]
    repo: PathBuf,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // Rust ignores SIGPIPE, so printing to a reader that has gone (`aux ps |
    // head`, `| grep -q`, `| awk '{ ...; exit }'`) panics with "failed
    // printing to stdout". The client commands take the default action
    // instead and end quietly, like other CLIs. Not the daemon: a write to a
    // harness's closed pipe must stay an error it handles, not end it.
    if !matches!(cli.command, Command::Daemon { .. }) {
        sigpipe::reset();
    }
    let result = match cli.command {
        Command::Validate { path } => validate(&path),
        Command::Sonar(args) => sonar::run(&args),
        Command::Worktree(command) => worktree(command),
        Command::Exec {
            harness,
            cwd,
            prompt,
        } => exec::exec(&harness, &cwd, &prompt),
        Command::BusStdio(args) => bus_stdio::bus_stdio(cli.socket, args),
        Command::Daemon {
            database,
            fake_agents,
            auto_approve_permissions,
        } => daemon(agentuxd::Options {
            socket: cli.socket,
            database,
            fake_agents,
            auto_approve_permissions,
        }),
        Command::Ps { all, json: true } => return remote::ps_json(cli.socket, all),
        Command::Node(command) => node(cli.socket, command),
        Command::Preferences { json, set } => preferences(json, set),
        Command::Tools {
            command: None,
            project,
            harness,
        } => tools(&project, harness.as_deref()),
        Command::Tools {
            command: Some(command),
            ..
        } => tools_command(command),
        Command::Provision(ProvisionCommand::Apply { file, dry_run }) => {
            provision::run_apply(&file, dry_run)
        }
        Command::Provision(ProvisionCommand::Auto) => provision::run_auto(),
        command => remote(cli.socket, command),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn node(socket: Option<PathBuf>, command: NodeCommand) -> Result {
    let config_path =
        agentux_gateway::config_path().ok_or("neither XDG_CONFIG_HOME nor HOME is set")?;
    match command {
        NodeCommand::Enroll {
            url,
            organization,
            node_id,
            trust_anchor,
        } => {
            let token = match std::env::var("AGENTUX_NODE_TOKEN") {
                Ok(token) if !token.trim().is_empty() => token,
                _ => {
                    eprint!("node token: ");
                    let mut line = String::new();
                    std::io::stdin().read_line(&mut line)?;
                    line
                }
            };
            let token = token.trim().to_string();
            let (mut config, waiting) = if agentux_gateway::token_instance(&token).is_some() {
                let hostname = agentux_gateway::default_node_id();
                let hostname = hostname.trim_start_matches("node-").to_string();
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?
                    .block_on(agentux_gateway::enroll(
                        &url,
                        &token,
                        node_id.as_deref(),
                        &hostname,
                    ))?
            } else {
                // A static token, set on the server (AGENTUX_COMMAND_NODE_TOKENS).
                let organization = organization.ok_or(
                    "this is not an enrollment token (auxe1_...); a static token needs --organization",
                )?;
                let config = agentux_gateway::NodeConfig {
                    command_url: url.trim().trim_end_matches('/').to_string(),
                    organization_id: organization.trim().to_string(),
                    node_id: node_id.unwrap_or_else(agentux_gateway::default_node_id),
                    token,
                    command_instance_id: None,
                    trust: None,
                    ..Default::default()
                };
                (config, false)
            };
            if let Some(anchor) = &trust_anchor {
                config
                    .trust
                    .as_mut()
                    .ok_or("Command returned no keys to check against the trust anchor")?
                    .confirm(anchor)?;
            }
            agentux_gateway::save_config(&config_path, &config)?;
            println!(
                "enrolled {} in {} at {}{}",
                config.node_id,
                config.organization_id,
                config.command_url,
                config
                    .command_instance_id
                    .as_deref()
                    .map(|i| format!(" (Command {i})"))
                    .unwrap_or_default()
            );
            if waiting {
                println!("an operator has to approve this node at Command before it reports");
            }
            println!(
                "start the gateway with `aux node gateway` (on AgentUX: systemctl --user enable --now agentux-gateway)"
            );
            Ok(())
        }
        NodeCommand::Trust { anchor } => {
            agentux_gateway::load_config(&config_path)?
                .ok_or("not enrolled with a Command server: run `aux node enroll` first")?;
            // Only the keys change: the gateway may renew the certificate
            // meanwhile.
            let mut confirmed = Err("this node holds no keys from Command yet".to_string());
            agentux_gateway::update_config(&config_path, |config| {
                if let Some(trust) = config.trust.as_mut() {
                    confirmed = trust.confirm(&anchor);
                }
            })?;
            confirmed?;
            println!("confirmed Command's keys; restart the gateway to use them");
            Ok(())
        }
        NodeCommand::Status => {
            match agentux_gateway::load_config(&config_path)? {
                Some(config) => {
                    println!(
                        "node {} of {} reports to {}{}",
                        config.node_id,
                        config.organization_id,
                        config.command_url,
                        config
                            .command_instance_id
                            .as_deref()
                            .map(|i| format!(" (Command {i}, pinned)"))
                            .unwrap_or_else(|| " (static token, not pinned)".into())
                    );
                    match &config.trust {
                        Some(trust) => println!(
                            "commands are verified with Command's keys, trust anchor {}{}",
                            trust.material.anchor()?,
                            if trust.confirmed {
                                ""
                            } else {
                                " (unconfirmed: check it with `aux node trust`)"
                            }
                        ),
                        None => println!(
                            "commands are not signed: this node holds no keys from Command"
                        ),
                    }
                    match (&config.certificate, &config.pending_certificate) {
                        (Some(held), pending) => println!(
                            "identifies itself with a certificate valid until {}{}{}",
                            held.not_after,
                            if pending.is_some() { " (renewing)" } else { "" },
                            if config.token.is_empty() {
                                "; no credential left: past that date, enroll it again"
                            } else {
                                ""
                            }
                        ),
                        (None, Some(_)) => {
                            println!(
                                "identifies itself with its credential (certificate requested)"
                            )
                        }
                        (None, None) => println!(
                            "identifies itself with its credential: no certificate (Command has no node CA, or the gateway has not connected yet)"
                        ),
                    }
                }
                None => println!("not enrolled with a Command server (aux node enroll)"),
            }
            let path = agentux_gateway::commands::policy_path();
            let policy = agentux_gateway::policy::Policy::load(path)?;
            println!("commands from Command ({}):", path.display());
            for (method, decision) in policy.entries() {
                println!("  {method:<16} {decision:?}");
            }
            let agents = agentux_config::NodeAgents::load(path)?;
            let isolation = match agents.isolation {
                agentux_config::NodeIsolation::Required => "required: every session is sandboxed",
                agentux_config::NodeIsolation::Optional => {
                    "optional: projects decide, runs from Command are sandboxed"
                }
            };
            println!("agent sandbox: {isolation}");
            Ok(())
        }
        NodeCommand::Pending => {
            let pending = agentux_gateway::commands::Pending::new(
                agentux_gateway::commands::pending_path().ok_or("HOME is not set")?,
            );
            let held = pending.list();
            if held.is_empty() {
                println!("no command from Command is waiting");
            }
            for h in held {
                println!(
                    "{}  {}  {}{}\n  {}",
                    h.command_id,
                    h.method,
                    h.received_at,
                    h.decision
                        .map(|d| format!("  ({d}ed, running soon)"))
                        .unwrap_or_default(),
                    h.params
                );
            }
            Ok(())
        }
        NodeCommand::Confirm { command_id } => decide_command(&command_id, true),
        NodeCommand::Reject { command_id } => decide_command(&command_id, false),
        NodeCommand::Leave => {
            match std::fs::remove_file(&config_path) {
                Ok(()) => println!("left Command; the gateway stops at its next start"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => println!("not enrolled"),
                Err(e) => return Err(e.into()),
            }
            Ok(())
        }
        NodeCommand::Gateway {
            node_kind,
            max_active_runs,
        } => {
            let config = agentux_gateway::load_config(&config_path)?
                .ok_or("not enrolled with a Command server: run `aux node enroll` first")?;
            let socket = match socket {
                Some(socket) => socket,
                None => agentux_api::default_socket_path()
                    .ok_or("XDG_RUNTIME_DIR is not set; pass --socket")?,
            };
            let mut metadata = agentux_gateway::NodeMetadata::from_env()?;
            if let Some(kind) = node_kind {
                metadata.node_kind = Some(kind);
            }
            if let Some(max) = max_active_runs {
                metadata.max_active_runs = Some(max);
            }
            metadata.validate()?;
            let sink = agentux_gateway::Http::new(&config)?;
            let commands = agentux_gateway::channel::CommandOptions {
                policy: agentux_gateway::policy::Policy::load(
                    agentux_gateway::commands::policy_path(),
                )?,
                pending: agentux_gateway::commands::pending_path().ok_or("HOME is not set")?,
                accepted: Default::default(),
                config_path: Some(config_path.clone()),
                draining: Default::default(),
            };
            eprintln!(
                "agentux-gateway: reporting {} to {}",
                config.node_id, config.command_url
            );
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(agentux_gateway::run_with_metadata(
                config,
                socket,
                sink,
                agentux_gateway::state_path(),
                env!("CARGO_PKG_VERSION"),
                Some(commands),
                metadata,
                |line| eprintln!("agentux-gateway: {line}"),
                shutdown_signal(),
            ))?;
            Ok(())
        }
        NodeCommand::Serve {
            database,
            fake_agents,
            auto_approve_permissions,
            node_kind,
            max_active_runs,
            socket_timeout,
            drain_timeout,
            drain_until_idle,
        } => serve_node(
            &config_path,
            socket,
            database,
            fake_agents,
            auto_approve_permissions,
            node_kind,
            max_active_runs,
            socket_timeout,
            drain_timeout,
            drain_until_idle,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn serve_node(
    config_path: &Path,
    socket: Option<PathBuf>,
    database: Option<PathBuf>,
    fake_agents: bool,
    auto_approve_permissions: bool,
    node_kind: Option<String>,
    max_active_runs: Option<usize>,
    socket_timeout: u64,
    drain_timeout: u64,
    drain_until_idle: bool,
) -> Result {
    use std::time::{Duration, Instant};

    let config = agentux_gateway::load_config(config_path)?
        .ok_or("not enrolled with a Command server: run `aux node enroll` first")?;
    let socket = match socket {
        Some(socket) => socket,
        None => {
            agentux_api::default_socket_path().ok_or("XDG_RUNTIME_DIR is not set; pass --socket")?
        }
    };
    let mut metadata = agentux_gateway::NodeMetadata::from_env()?;
    if let Some(kind) = node_kind {
        metadata.node_kind = Some(kind);
    }
    if let Some(max) = max_active_runs {
        metadata.max_active_runs = Some(max);
    }
    metadata.auto_approve_permissions = Some(auto_approve_permissions);
    metadata.validate()?;

    let runtime_dir = socket
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&runtime_dir)?;
    let _ = std::fs::remove_file(&socket);
    let daemon_pid_file = runtime_dir.join("daemon.pid");
    let gateway_pid_file = runtime_dir.join("gateway.pid");

    let exe = std::env::current_exe()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--socket").arg(&socket).arg("daemon");
    if let Some(db) = &database {
        cmd.arg("--database").arg(db);
    }
    if fake_agents {
        cmd.arg("--fake-agents");
    }
    if auto_approve_permissions {
        cmd.arg("--auto-approve-permissions");
    }
    let mut child = cmd.spawn()?;
    let daemon_pid = child.id();
    std::fs::write(&daemon_pid_file, format!("{daemon_pid}\n"))?;
    std::fs::write(&gateway_pid_file, format!("{}\n", std::process::id()))?;

    let deadline = Instant::now() + Duration::from_secs(socket_timeout);
    while !socket.exists() {
        if let Some(status) = child.try_wait()? {
            let _ = std::fs::remove_file(&daemon_pid_file);
            let _ = std::fs::remove_file(&gateway_pid_file);
            return Err(format!(
                "aux daemon exited ({status}) before creating {}",
                socket.display()
            )
            .into());
        }
        if Instant::now() >= deadline {
            stop_child(&mut child, Duration::from_secs(30));
            let _ = std::fs::remove_file(&daemon_pid_file);
            let _ = std::fs::remove_file(&gateway_pid_file);
            return Err(format!(
                "timed out waiting for {} after {socket_timeout}s",
                socket.display()
            )
            .into());
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    let sink = agentux_gateway::Http::new(&config)?;
    let commands = agentux_gateway::channel::CommandOptions {
        policy: agentux_gateway::policy::Policy::load(agentux_gateway::commands::policy_path())?,
        pending: agentux_gateway::commands::pending_path().ok_or("HOME is not set")?,
        accepted: Default::default(),
        config_path: Some(config_path.to_path_buf()),
        draining: Default::default(),
    };
    eprintln!(
        "agentux-node: serving {} (daemon pid {daemon_pid}, gateway pid {})",
        config.node_id,
        std::process::id()
    );

    let (daemon_done_tx, daemon_done_rx) = tokio::sync::oneshot::channel::<()>();
    let child_arc = std::sync::Arc::new(std::sync::Mutex::new(child));
    let monitor_child = child_arc.clone();
    let monitor = std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_millis(250));
            let Ok(mut guard) = monitor_child.lock() else {
                break;
            };
            match guard.try_wait() {
                Ok(Some(_)) | Err(_) => {
                    let _ = daemon_done_tx.send(());
                    break;
                }
                Ok(None) => {}
            }
        }
    });

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let gw_result = runtime.block_on(async {
        let stop_started = std::sync::Arc::new(tokio::sync::Notify::new());
        let stop_signal_notify = stop_started.clone();
        let stop = async move {
            tokio::select! {
                () = shutdown_signal() => {}
                _ = daemon_done_rx => {
                    eprintln!("agentux-node: aux daemon exited unexpectedly");
                }
            }
            stop_signal_notify.notify_waiters();
        };
        let drain_opts = agentux_gateway::DrainOptions {
            drain_until_idle,
            drain_timeout: Duration::from_secs(drain_timeout),
        };
        let hard_stop = async move {
            stop_started.notified().await;
            tokio::time::sleep(Duration::from_secs(drain_timeout.saturating_add(15))).await;
        };
        let run = agentux_gateway::run_with_options(
            config,
            socket.clone(),
            sink,
            agentux_gateway::state_path(),
            env!("CARGO_PKG_VERSION"),
            Some(commands),
            metadata,
            drain_opts,
            |line| eprintln!("agentux-gateway: {line}"),
            stop,
        );
        tokio::select! {
            result = run => Ok(result),
            () = hard_stop => Err(()),
        }
    });

    let daemon_exited_early = {
        let Ok(mut guard) = child_arc.lock() else {
            return Err("internal error locking daemon child".into());
        };
        let exited = guard.try_wait()?.is_some();
        if !exited {
            stop_child(&mut guard, Duration::from_secs(30));
        }
        exited
    };
    let _ = monitor.join();
    let _ = std::fs::remove_file(&daemon_pid_file);
    let _ = std::fs::remove_file(&gateway_pid_file);

    match gw_result {
        Ok(Ok(())) if !daemon_exited_early => Ok(()),
        Ok(Ok(())) => Err("aux daemon exited unexpectedly".into()),
        Ok(Err(e)) => Err(e.into()),
        Err(_) => Err(format!("gateway drain timed out after {drain_timeout}s").into()),
    }
}

fn stop_child(child: &mut std::process::Child, timeout: std::time::Duration) {
    let deadline = std::time::Instant::now() + timeout;
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status();
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
    }
    while std::time::Instant::now() < deadline {
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let _ = child.kill();
    let _ = child.wait();
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut term), Ok(mut int)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) else {
            let _ = tokio::signal::ctrl_c().await;
            return;
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// The agent preferences straight from their file, so it works without the
/// daemon (agentuxd reads the same file each time it needs it).
/// The catalog file `aux tools add/remove` change.
fn tools_file(file: Option<PathBuf>) -> std::result::Result<PathBuf, String> {
    file.or_else(agentux_config::tools_user_file)
        .ok_or_else(|| "neither XDG_CONFIG_HOME nor HOME is set; pass --file".to_string())
}

/// `VAR=VALUE` into its two halves.
fn assignment(text: &str, what: &str) -> std::result::Result<(String, String), String> {
    text.split_once('=')
        .map(|(var, value)| (var.to_string(), value.to_string()))
        .ok_or_else(|| format!("{what} `{text}` is not VAR=VALUE"))
}

fn tools_command(command: ToolsCommand) -> Result {
    use agentux_config::{EnvValue, McpTool, ToolCatalog, ToolSource};
    match command {
        ToolsCommand::Add {
            name,
            command,
            url,
            headers,
            secret_headers,
            args,
            env,
            secrets,
            harnesses,
            file,
        } => {
            let path = tools_file(file)?;
            let mut catalog = ToolCatalog::from_file(&path, ToolSource::User)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            let mut values = std::collections::BTreeMap::new();
            for text in &env {
                let (var, value) = assignment(text, "--env")?;
                values.insert(var, EnvValue::Plain(value));
            }
            for text in &secrets {
                let (var, secret) = assignment(text, "--secret")?;
                values.insert(var, EnvValue::Secret { secret });
            }
            let mut header_values = std::collections::BTreeMap::new();
            for text in &headers {
                let (header, value) = assignment(text, "--header")?;
                header_values.insert(header, EnvValue::Plain(value));
            }
            for text in &secret_headers {
                let (header, secret) = assignment(text, "--secret-header")?;
                header_values.insert(header, EnvValue::Secret { secret });
            }
            // A name the machine locked would be left out of every session.
            if let Ok(machine) = ToolCatalog::from_file(
                std::path::Path::new(agentux_config::TOOLS_MACHINE_FILE),
                ToolSource::Machine,
            ) && machine.mcp.get(&name).is_some_and(|t| t.locked)
            {
                return Err(format!(
                    "`{name}` is locked by the machine catalog ({}); a user entry of that name would be left out",
                    agentux_config::TOOLS_MACHINE_FILE
                )
                .into());
            }
            let replaced = catalog.mcp.contains_key(&name);
            catalog.mcp.insert(
                name.clone(),
                McpTool {
                    name: name.clone(),
                    command: command.unwrap_or_default(),
                    url,
                    headers: header_values,
                    args,
                    env: values,
                    harnesses: (!harnesses.is_empty()).then_some(harnesses),
                    locked: false,
                    source: ToolSource::User,
                },
            );
            write_catalog(&path, &catalog)?;
            eprintln!(
                "{} `{name}` in {}",
                if replaced { "replaced" } else { "added" },
                path.display()
            );
            Ok(())
        }
        ToolsCommand::Digest { dir } => {
            let tree = agentuxd::skills::check(&dir, None)
                .map_err(|e| format!("{}: {e}", dir.display()))?;
            println!("{}", tree.digest);
            eprintln!("{} files, {} bytes", tree.files, tree.bytes);
            Ok(())
        }
        ToolsCommand::Remove { name, file } => {
            let path = tools_file(file)?;
            let mut catalog = ToolCatalog::from_file(&path, ToolSource::User)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            if catalog.mcp.remove(&name).is_none() {
                return Err(format!("`{name}` is not in {}", path.display()).into());
            }
            write_catalog(&path, &catalog)?;
            eprintln!("removed `{name}` from {}", path.display());
            Ok(())
        }
        ToolsCommand::Test {
            name,
            project,
            timeout,
        } => {
            let config =
                Config::load(&project).map_err(|e| format!("{}: {e}", project.display()))?;
            let (catalog, notes) = agentuxd::tools::catalog(config.tools);
            for note in &notes {
                eprintln!("{note}");
            }
            let tool = catalog
                .mcp
                .get(&name)
                .ok_or_else(|| format!("`{name}` is not in the tool catalog (see `aux tools`)"))?;
            let server = agentuxd::tools::resolve(tool, agentuxd::tools::secret)
                .map_err(|secret| format!("the secret {secret} is not set"))?;
            let runtime = tokio::runtime::Runtime::new()?;
            let probe = runtime.block_on(agentuxd::tools::probe(
                &server,
                std::time::Duration::from_secs(timeout),
            ))?;
            println!("{name}: {} ({} catalog)", probe.server, tool.source);
            if probe.tools.is_empty() {
                println!("  no tools");
            }
            for tool in &probe.tools {
                println!("  {tool}");
            }
            Ok(())
        }
    }
}

/// Checks `catalog` by reading back what would be written, then replaces
/// `path` with it.
fn write_catalog(path: &std::path::Path, catalog: &agentux_config::ToolCatalog) -> Result {
    let text = catalog.to_yaml();
    agentux_config::ToolCatalog::from_yaml(&text, agentux_config::ToolSource::User)
        .map_err(|e| format!("not written: {e}"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("yaml.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(())
}

fn tools(project: &std::path::Path, harness: Option<&str>) -> Result {
    let config = Config::load(project).map_err(|e| format!("{}: {e}", project.display()))?;
    let (catalog, notes) = agentuxd::tools::catalog(config.tools);
    for note in &notes {
        eprintln!("{note}");
    }
    if catalog.is_empty() {
        println!("no MCP servers in the tool catalog");
        return Ok(());
    }
    for entry in catalog.instructions.values() {
        if harness.is_some_and(|h| !entry.applies_to(h)) {
            continue;
        }
        println!(
            "{} (instructions, {} catalog{})",
            entry.name,
            entry.source,
            if entry.locked { ", locked" } else { "" }
        );
        match &entry.harnesses {
            Some(list) => println!("  harnesses: {}", list.join(", ")),
            None => println!("  harnesses: all"),
        }
        println!(
            "  {} characters, added to every session's prompt",
            entry.text.chars().count()
        );
    }
    for skill in catalog.skills.values() {
        if harness.is_some_and(|h| !skill.applies_to(h)) {
            continue;
        }
        println!(
            "{} (skill, {} catalog{})",
            skill.name,
            skill.source,
            if skill.locked { ", locked" } else { "" }
        );
        match (&skill.path, &skill.git) {
            (Some(path), _) => println!("  path: {path}"),
            (None, Some(git)) => {
                let at = skill
                    .subdir
                    .as_deref()
                    .map(|d| format!(" {d}"))
                    .unwrap_or_default();
                println!(
                    "  git: {git} at {}{at}",
                    skill.rev.as_deref().unwrap_or("?")
                );
            }
            (None, None) => {}
        }
        if let Some(digest) = &skill.digest {
            println!("  digest: {digest}");
        }
        match &skill.harnesses {
            Some(list) => println!("  harnesses: {}", list.join(", ")),
            None => println!("  harnesses: all"),
        }
    }
    for tool in catalog.mcp.values() {
        if harness.is_some_and(|h| !tool.applies_to(h)) {
            continue;
        }
        let command = std::iter::once(tool.command.as_str())
            .chain(tool.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        println!(
            "{} ({} catalog{})",
            tool.name,
            tool.source,
            if tool.locked { ", locked" } else { "" }
        );
        match &tool.url {
            Some(url) => println!("  url: {url}"),
            None => println!("  command: {command}"),
        }
        match &tool.harnesses {
            Some(list) => println!("  harnesses: {}", list.join(", ")),
            None => println!("  harnesses: all"),
        }
        for (var, value) in &tool.env {
            match value {
                agentux_config::EnvValue::Plain(value) => println!("  {var}={value}"),
                agentux_config::EnvValue::Secret { secret } => {
                    let state = if agentuxd::tools::secret(secret).is_some() {
                        "set"
                    } else {
                        "NOT SET: the server is left out"
                    };
                    println!("  {var}: secret {secret} ({state})");
                }
            }
        }
        for (header, value) in &tool.headers {
            match value {
                agentux_config::EnvValue::Plain(_) => println!("  header {header}"),
                agentux_config::EnvValue::Secret { secret } => {
                    let state = if agentuxd::tools::secret(secret).is_some() {
                        "set"
                    } else {
                        "NOT SET: the server is left out"
                    };
                    println!("  header {header}: secret {secret} ({state})");
                }
            }
        }
    }
    Ok(())
}

fn preferences(json: bool, set: Option<PathBuf>) -> Result {
    let path = agentuxd::prefs::default_path().ok_or("neither XDG_CONFIG_HOME nor HOME is set")?;
    if let Some(file) = set {
        let text = if file.as_os_str() == "-" {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)?;
            text
        } else {
            std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?
        };
        let prefs: agentux_api::rpc::AgentPrefs = match serde_json::from_str(&text) {
            Ok(prefs) => prefs,
            Err(_) => {
                serde_saphyr::from_str(&text).map_err(|e| format!("not valid preferences: {e}"))?
            }
        };
        agentuxd::prefs::save(&path, &prefs)?;
        eprintln!("saved {}", path.display());
    }
    let prefs = agentuxd::prefs::load(&path)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&prefs)?);
    } else {
        print!("{}", agentuxd::prefs::to_yaml(&prefs));
        eprintln!("({})", path.display());
    }
    Ok(())
}

fn decide_command(command_id: &str, accept: bool) -> Result {
    let pending = agentux_gateway::commands::Pending::new(
        agentux_gateway::commands::pending_path().ok_or("HOME is not set")?,
    );
    let held = pending.decide(command_id, accept)?;
    println!(
        "{} {} ({}); the gateway {} it within a few seconds",
        if accept { "accepted" } else { "rejected" },
        held.command_id,
        held.method,
        if accept { "runs" } else { "reports" }
    );
    Ok(())
}

fn daemon(options: agentuxd::Options) -> Result {
    tokio::runtime::Runtime::new()?.block_on(agentuxd::run(options))
}

fn remote(socket: Option<PathBuf>, command: Command) -> Result {
    let remote = remote::Remote::new(socket)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        match command {
            Command::Run {
                project_dir,
                prompt,
                issue,
                title,
                watch,
                agents,
                models,
            } => {
                let start = remote::RunChoices {
                    roles: pairs(&agents, "--agent")?,
                    models: pairs(&models, "--model")?,
                };
                remote
                    .run(&project_dir, prompt, issue, title, watch, start)
                    .await
            }
            Command::Agents { json } => remote.agents(json).await,
            Command::Limits { command: None } => remote.limits().await,
            Command::Limits {
                command: Some(LimitsCommand::Clear { harness, model }),
            } => remote.clear_limit(&harness, model).await,
            Command::Test { harness, model } => remote.test(&harness, model).await,
            Command::Ps { all, .. } => remote.ps(all).await,
            Command::Approve {
                request_id,
                message,
            } => remote.resolve(&request_id, true, message).await,
            Command::Deny {
                request_id,
                message,
            } => remote.resolve(&request_id, false, message).await,
            Command::Answer { request_id, answer } => {
                remote
                    .resolve(&request_id, true, Some(answer.join(" ")))
                    .await
            }
            Command::Watch { run_id } => remote.watch(&run_id).await,
            Command::Bus {
                run_id,
                post: Some(to),
                reply_to,
                text,
            } => remote.post(&run_id, &to, reply_to, &text.join(" ")).await,
            Command::Bus { run_id, .. } => remote.bus(&run_id).await,
            Command::Say {
                session_id,
                interrupt,
                text,
            } => remote.say(&session_id, &text.join(" "), interrupt).await,
            Command::Cancel { run_id } => remote.cancel(&run_id).await,
            Command::Attach { session_id, shell } => {
                attach::attach(remote.socket(), &session_id, shell).await
            }
            Command::Validate { .. }
            | Command::Node(_)
            | Command::Preferences { .. }
            | Command::Tools { .. }
            | Command::Provision(_)
            | Command::Sonar(_)
            | Command::Worktree(_)
            | Command::Exec { .. }
            | Command::BusStdio(_)
            | Command::Daemon { .. } => {
                unreachable!("handled locally")
            }
        }
    })
}

/// `KEY=VALUE` arguments as a map.
fn pairs(items: &[String], flag: &str) -> Result<std::collections::BTreeMap<String, String>> {
    items
        .iter()
        .map(|item| match item.split_once('=') {
            Some((key, value)) if !key.trim().is_empty() && !value.trim().is_empty() => {
                Ok((key.trim().to_string(), value.trim().to_string()))
            }
            _ => Err(format!("{flag} takes ROLE=VALUE, not {item:?}").into()),
        })
        .collect()
}

fn validate(path: &Path) -> Result {
    let file = if path.is_dir() {
        let file = path.join(FILE_NAME);
        if !file.exists() {
            let config = Config::default_for(path);
            println!(
                "{}: no {FILE_NAME}; the built-in default pipeline applies ({})",
                path.display(),
                summary(&config)
            );
            if config.checks.is_empty() {
                println!("no lint or test commands detected; the gate step is left out");
            } else {
                println!("detected checks:");
                print_checks(&config);
            }
            return Ok(());
        }
        file
    } else {
        path.to_path_buf()
    };

    let config = Config::from_file(&file).map_err(|e| match e {
        ConfigError::Read { .. } => e.to_string(),
        _ => format!("{} is invalid: {e}", file.display()),
    })?;
    println!("{}: valid ({})", file.display(), summary(&config));
    if !config.checks.is_empty() {
        println!("checks:");
        print_checks(&config);
    }
    let root = file.parent().unwrap_or(Path::new("."));
    print_isolation(&config, root)?;
    Ok(())
}

/// Where the checks run (ADR 0009). The image is resolved against the
/// working tree here; runs resolve it against the commit they start from.
fn print_isolation(config: &Config, root: &Path) -> Result {
    let isolation = &config.isolation;
    match isolation.mode {
        IsolationMode::None => println!("isolation: none (checks run on the host)"),
        IsolationMode::Podman => {
            let image = isolation.image_in(root).map_err(|e| {
                format!("isolation: cannot tell which image the checks would use: {e}")
            })?;
            let network = if isolation.network { "on" } else { "off" };
            println!("isolation: podman, network {network}");
            println!("  image: {image}");
        }
    }
    Ok(())
}

fn summary(config: &Config) -> String {
    let steps: Vec<&str> = config.pipeline.iter().map(|s| s.kind().as_str()).collect();
    steps.join(" -> ")
}

fn print_checks(config: &Config) {
    for check in &config.checks {
        println!(
            "  {}: {} (timeout {})",
            check.name,
            check.run,
            format_timeout(check.timeout)
        );
    }
}

fn worktree(command: WorktreeCommand) -> Result {
    match command {
        WorktreeCommand::Create {
            run_id,
            from,
            base_dir,
            repo,
        } => {
            let mut worktrees = Worktrees::open(&repo.repo)?;
            if let Some(dir) = base_dir {
                worktrees = worktrees.with_base_dir(dir)?;
            }
            let worktree = worktrees.create(&run_id, &from)?;
            println!("{}\t{}", worktree.branch, worktree.path.display());
        }
        WorktreeCommand::List { repo } => {
            for worktree in Worktrees::open(&repo.repo)?.list()? {
                println!(
                    "{}\t{}\t{}",
                    worktree.run_id,
                    worktree.branch,
                    worktree.path.display()
                );
            }
        }
        WorktreeCommand::Remove {
            run_id,
            force,
            delete_branch,
            repo,
        } => {
            Worktrees::open(&repo.repo)?.remove(&run_id, force, delete_branch)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_serve_parses_drain_until_idle() {
        let cli = Cli::try_parse_from([
            "aux",
            "node",
            "serve",
            "--drain-until-idle",
            "--drain-timeout",
            "120",
        ])
        .expect("aux node serve --drain-until-idle should parse");
        match cli.command {
            Command::Node(NodeCommand::Serve {
                drain_until_idle,
                drain_timeout,
                ..
            }) => {
                assert!(drain_until_idle);
                assert_eq!(drain_timeout, 120);
            }
            _ => panic!("expected NodeCommand::Serve"),
        }
    }
}
