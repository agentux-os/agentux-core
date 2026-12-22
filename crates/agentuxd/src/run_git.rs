//! Git on the host for a run whose agent can write its worktree (ADR 0024).
//!
//! What the agent can write must not choose what the host executes. Git reads
//! the commands it runs (`core.fsmonitor`, hooks, filters) from the
//! repository, and finds the repository through files: the worktree's `.git`,
//! and `commondir` in the git directory. So the repository comes from the
//! project here, never from the worktree, and is given to every command
//! explicitly. The sandbox keeps those files read-only as well
//! ([`crate::sandbox`]).

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Configuration for every host git command on a run's repository. It goes in
/// the environment, so git commands started by `gh` get it too.
const CONFIG: &[(&str, &str)] = &[
    ("core.fsmonitor", "false"),
    ("core.hooksPath", "/dev/null"),
    ("diff.ignoreSubmodules", "dirty"),
    ("push.recurseSubmodules", "no"),
];

/// A run's worktree and the repository it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunGit {
    /// The repository's git directory (`<project>/.git`).
    pub common_dir: PathBuf,
    /// The worktree's entry in it (`<project>/.git/worktrees/<name>`).
    pub git_dir: PathBuf,
    pub worktree: PathBuf,
}

impl RunGit {
    /// Finds `worktree` among the worktrees of the repository at `project`.
    /// Nothing in the worktree itself is read.
    pub fn open(project: &Path, worktree: &Path) -> Result<Self, String> {
        let out = Command::new("git")
            .envs(config_env(&[]))
            .arg("-C")
            .arg(project)
            .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot run git: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "cannot find the repository of {}: {}",
                project.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let common_dir = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        let missing = || {
            format!(
                "{} is not a worktree of {}",
                worktree.display(),
                project.display()
            )
        };
        let wanted = fs::canonicalize(worktree).map_err(|_| missing())?;
        let entries = fs::read_dir(common_dir.join("worktrees")).map_err(|_| missing())?;
        let git_dir = entries
            .flatten()
            .map(|entry| entry.path())
            .find(|entry| {
                // `<worktree>/.git`, relative to the entry with
                // `worktree.useRelativePaths`.
                fs::read_to_string(entry.join("gitdir")).is_ok_and(|pointer| {
                    entry
                        .join(pointer.trim_end_matches(['\n', '\r']))
                        .parent()
                        .and_then(|dir| fs::canonicalize(dir).ok())
                        .is_some_and(|dir| dir == wanted)
                })
            })
            .ok_or_else(missing)?;
        Ok(Self {
            common_dir,
            git_dir,
            worktree: worktree.to_path_buf(),
        })
    }

    /// `git` in the worktree.
    pub fn command(&self) -> Command {
        let mut command = Command::new("git");
        command
            .envs(config_env(&[]))
            .env("GIT_DIR", &self.git_dir)
            .env("GIT_COMMON_DIR", &self.common_dir)
            .env("GIT_WORK_TREE", &self.worktree)
            .current_dir(&self.worktree)
            .stdin(Stdio::null());
        command
    }

    /// The environment for `gh`, to be started in [`Self::common_dir`]: it
    /// needs the repository's remotes, not the worktree, and the git commands
    /// it starts must not look at the worktree's files.
    pub fn gh_env(&self) -> Vec<(OsString, OsString)> {
        let mut env = config_env(&[("core.bare", "true")]);
        env.push(("GIT_DIR".into(), self.common_dir.clone().into()));
        env
    }

    /// Runs git in the worktree and returns its stdout.
    pub fn run(&self, args: &[&str]) -> Result<String, String> {
        self.run_with(args, None)
            .map(|out| String::from_utf8_lossy(&out).into_owned())
    }

    /// Stages everything that changed in the worktree, like `git add --all`.
    /// Returns whether anything did.
    ///
    /// `git add` runs `git status` inside every repository nested in the
    /// worktree, with that repository's own configuration, which the agent
    /// writes. `git update-index` only reads the commit it has checked out.
    pub fn stage_all(&self) -> Result<bool, String> {
        let status = self.run_with(
            &[
                "status",
                "--porcelain",
                "-z",
                "--no-renames",
                "--untracked-files=all",
                // On the command line it wins over a `.gitmodules`.
                "--ignore-submodules=dirty",
            ],
            None,
        )?;
        if status.is_empty() {
            return Ok(false);
        }
        let mut paths = Vec::new();
        for entry in status.split(|b| *b == 0) {
            // `XY <path>`; a nested repository ends with `/`.
            let Some(path) = entry.get(3..) else { continue };
            // The agent staged all of it. `update-index` would refuse a
            // staged deletion whose path is a directory now.
            if entry[1] == b' ' {
                continue;
            }
            paths.extend_from_slice(path.strip_suffix(b"/").unwrap_or(path));
            paths.push(0);
        }
        if paths.is_empty() {
            return Ok(true);
        }
        self.run_with(
            &[
                "update-index",
                "--add",
                "--remove",
                "--replace",
                "-z",
                "--stdin",
            ],
            Some(paths),
        )?;
        Ok(true)
    }

    fn run_with(&self, args: &[&str], stdin: Option<Vec<u8>>) -> Result<Vec<u8>, String> {
        let mut command = self.command();
        command
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if stdin.is_some() {
            command.stdin(Stdio::piped());
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("cannot run git: {e}"))?;
        // From a thread, so a full output pipe can't block both sides.
        let writer = stdin.zip(child.stdin.take()).map(|(input, mut pipe)| {
            std::thread::spawn(move || {
                // If git stops reading, its exit status says why.
                let _ = pipe.write_all(&input);
            })
        });
        let out = child
            .wait_with_output()
            .map_err(|e| format!("cannot run git: {e}"))?;
        if let Some(writer) = writer {
            let _ = writer.join();
        }
        if out.status.success() {
            Ok(out.stdout)
        } else {
            Err(format!(
                "git {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }
}

/// [`CONFIG`] and `extra` as `GIT_CONFIG_*` variables.
fn config_env(extra: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
    let mut env = Vec::new();
    for (i, (key, value)) in CONFIG.iter().chain(extra).enumerate() {
        env.push((format!("GIT_CONFIG_KEY_{i}").into(), key.into()));
        env.push((format!("GIT_CONFIG_VALUE_{i}").into(), value.into()));
    }
    let count = CONFIG.len() + extra.len();
    env.push(("GIT_CONFIG_COUNT".into(), count.to_string().into()));
    env
}
