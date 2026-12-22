//! Git on the host in a worktree an agent wrote: it stages what `git add
//! --all` would, and runs nothing the agent put there (ADR 0024).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use agentuxd::run_git::RunGit;

struct Setup {
    _tmp: tempfile::TempDir,
    repo: PathBuf,
    worktree: PathBuf,
    /// A program that creates `ran`.
    payload: PathBuf,
    ran: PathBuf,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=T", "-c", "user.email=t@agentux.invalid"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn setup() -> Setup {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "--quiet", "--initial-branch=main"]);
    for (path, text) in [("keep", "1"), ("gone", "1"), ("file", "1"), ("dir/x", "1")] {
        fs::create_dir_all(repo.join(path).parent().unwrap()).unwrap();
        fs::write(repo.join(path), text).unwrap();
    }
    git(&repo, &["add", "--all"]);
    git(&repo, &["commit", "--quiet", "-m", "initial"]);
    let worktree = tmp.path().join("run-1");
    let path = worktree.to_str().unwrap();
    git(&repo, &["worktree", "add", "--quiet", "-b", "aux/1", path]);
    let ran = tmp.path().join("ran");
    let payload = tmp.path().join("payload");
    fs::write(&payload, format!("#!/bin/sh\ntouch '{}'\n", ran.display())).unwrap();
    fs::set_permissions(&payload, fs::Permissions::from_mode(0o755)).unwrap();
    Setup {
        _tmp: tmp,
        repo,
        worktree,
        payload,
        ran,
    }
}

fn commit(run: &RunGit) {
    run.run(&[
        "-c",
        "user.name=T",
        "-c",
        "user.email=t@agentux.invalid",
        "commit",
        "--quiet",
        "-m",
        "step",
    ])
    .unwrap();
}

#[test]
fn staging_matches_git_add_all() {
    staging_matches(false);
}

#[test]
fn staging_works_after_the_agent_staged_everything() {
    staging_matches(true);
}

fn staging_matches(agent_staged: bool) {
    let s = setup();
    let run = RunGit::open(&s.repo, &s.worktree).unwrap();
    assert!(!run.stage_all().unwrap(), "nothing changed yet");

    let wt = &s.worktree;
    fs::write(wt.join("keep"), "2").unwrap();
    fs::remove_file(wt.join("gone")).unwrap();
    // A file becomes a directory, and a directory a file.
    fs::remove_file(wt.join("file")).unwrap();
    fs::create_dir(wt.join("file")).unwrap();
    fs::write(wt.join("file/inner"), "2").unwrap();
    fs::remove_dir_all(wt.join("dir")).unwrap();
    fs::write(wt.join("dir"), "2").unwrap();
    fs::write(wt.join("a name\nwith ünusual bytes"), "2").unwrap();
    std::os::unix::fs::symlink("keep", wt.join("link")).unwrap();
    fs::write(wt.join(".gitignore"), "ignored\n").unwrap();
    fs::write(wt.join("ignored"), "2").unwrap();
    // Already staged by the agent, then removed.
    fs::write(wt.join("staged"), "2").unwrap();
    git(wt, &["add", "staged"]);
    fs::remove_file(wt.join("staged")).unwrap();
    if agent_staged {
        git(wt, &["add", "--all"]);
    }

    assert!(run.stage_all().unwrap());
    let staged = git(wt, &["write-tree"]);
    git(wt, &["add", "--all"]);
    assert_eq!(staged, git(wt, &["write-tree"]));
    commit(&run);
    assert!(!run.stage_all().unwrap(), "everything is committed");
}

#[test]
fn a_nested_repository_is_recorded_but_its_configuration_is_not_used() {
    let s = setup();
    let nested = s.worktree.join("nested");
    fs::create_dir(&nested).unwrap();
    git(&nested, &["init", "--quiet"]);
    fs::write(nested.join("f"), "1").unwrap();
    git(&nested, &["add", "f"]);
    git(&nested, &["commit", "--quiet", "-m", "one"]);
    let run = RunGit::open(&s.repo, &s.worktree).unwrap();
    assert!(run.stage_all().unwrap());
    commit(&run);

    let payload = s.payload.to_str().unwrap();
    git(&nested, &["config", "filter.x.clean", payload]);
    git(&nested, &["config", "core.fsmonitor", payload]);
    fs::write(nested.join(".gitattributes"), "* filter=x\n").unwrap();
    fs::write(nested.join("f"), "changed").unwrap();
    // It asks for the nested repository to be looked into.
    fs::write(
        s.worktree.join(".gitmodules"),
        "[submodule \"n\"]\n\tpath = nested\n\turl = x\n\tignore = none\n",
    )
    .unwrap();
    assert!(run.stage_all().unwrap());
    commit(&run);
    assert!(!s.ran.exists(), "the nested repository's program ran");

    // A new commit in it is still recorded.
    git(&nested, &["config", "--unset", "core.fsmonitor"]);
    git(&nested, &["config", "--unset", "filter.x.clean"]);
    git(&nested, &["commit", "--quiet", "-am", "two"]);
    assert!(run.stage_all().unwrap());
    commit(&run);
    assert_eq!(
        run.run(&["rev-parse", "HEAD:nested"]).unwrap().trim(),
        git(&nested, &["rev-parse", "HEAD"])
    );
}

#[test]
fn a_replaced_git_file_and_the_repositorys_hooks_are_not_used() {
    let s = setup();
    let payload = s.payload.to_str().unwrap();
    // The worktree's `.git` now names a repository of the agent's.
    let fake = s.repo.parent().unwrap().join("fake");
    fs::create_dir(&fake).unwrap();
    git(&fake, &["init", "--quiet"]);
    git(&fake, &["config", "core.fsmonitor", payload]);
    let pointer = format!("gitdir: {}\n", fake.join(".git").display());
    fs::write(s.worktree.join(".git"), pointer).unwrap();
    // The project's own hooks and fsmonitor are off for these commands too.
    git(&s.repo, &["config", "core.fsmonitor", payload]);
    let hooks = s.repo.join(".git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    fs::copy(&s.payload, hooks.join("pre-commit")).unwrap();
    assert!(!s.ran.exists());

    let run = RunGit::open(&s.repo, &s.worktree).unwrap();
    fs::write(s.worktree.join("keep"), "2").unwrap();
    assert!(run.stage_all().unwrap());
    commit(&run);
    assert!(!s.ran.exists(), "a program of the agent's ran");
    let log = run.run(&["log", "-1", "--format=%s", "aux/1"]).unwrap();
    assert_eq!(log.trim(), "step");
}

#[test]
fn a_directory_that_is_no_worktree_of_the_project_is_refused() {
    let s = setup();
    let other = s.repo.parent().unwrap().join("other");
    fs::create_dir(&other).unwrap();
    fs::copy(s.worktree.join(".git"), other.join(".git")).unwrap();
    let err = RunGit::open(&s.repo, &other).unwrap_err();
    assert!(err.contains("is not a worktree of"), "{err}");
}
