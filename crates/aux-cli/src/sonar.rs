//! `aux sonar`: run the read-only AgentUX Sonar + PQC readiness audit on a target directory.

use std::env;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Args;

#[derive(Args)]
pub struct SonarArgs {
    /// Directory to audit (code, API configs, containers/IaC, and crypto/PQC)
    #[arg(default_value = ".")]
    pub target: PathBuf,
    /// Output directory for findings.v1.json, cbom.json, SARIF, and HTML reports
    #[arg(long, default_value = "./sonar-report")]
    pub out: PathBuf,
    /// Report mode: teaser, full, or both
    #[arg(long, default_value = "both")]
    pub mode: String,
    /// Organization name shown in executive reports
    #[arg(long, default_value = "Target Environment")]
    pub org: String,
    /// Explicit path to packages/sonar-audit/cli.mjs
    #[arg(long)]
    pub cli: Option<PathBuf>,
}

/// Resolve `packages/sonar-audit/cli.mjs` from explicit flag, env, workspace, or system install.
pub fn resolve_cli_path(explicit: Option<&Path>, cwd: &Path) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return path.exists().then(|| path.to_path_buf());
    }
    if let Ok(from_env) = env::var("AGENTUX_SONAR_AUDIT_CLI") {
        let path = PathBuf::from(from_env);
        if path.exists() {
            return Some(path);
        }
    }
    let candidates = [
        cwd.join("packages/sonar-audit/cli.mjs"),
        cwd.join("agentux-apps/packages/sonar-audit/cli.mjs"),
        cwd.join("../agentux-apps/packages/sonar-audit/cli.mjs"),
        PathBuf::from("/usr/share/agentux/sonar-audit/cli.mjs"),
    ];
    candidates.into_iter().find(|p| p.exists())
}

/// Build the argument vector passed to `node`.
pub fn build_node_args(cli_path: &Path, args: &SonarArgs) -> Vec<String> {
    vec![
        cli_path.to_string_lossy().into_owned(),
        args.target.to_string_lossy().into_owned(),
        "--out".into(),
        args.out.to_string_lossy().into_owned(),
        "--mode".into(),
        args.mode.clone(),
        "--org".into(),
        args.org.clone(),
    ]
}

pub fn run(args: &SonarArgs) -> Result<(), Box<dyn Error>> {
    let cwd = env::current_dir()?;
    let cli_path = resolve_cli_path(args.cli.as_deref(), &cwd).ok_or(
        "could not locate packages/sonar-audit/cli.mjs (pass --cli or set AGENTUX_SONAR_AUDIT_CLI)",
    )?;
    let node_args = build_node_args(&cli_path, args);
    let status = Command::new("node")
        .args(&node_args)
        .status()
        .map_err(|e| format!("failed to run node for sonar audit: {e}"))?;
    if !status.success() {
        return Err(format!("sonar audit exited with status {status}").into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_explicit_and_workspace_cli_paths() {
        let dir = env::temp_dir().join("aux-sonar-cli-resolve-test");
        let _ = std::fs::remove_dir_all(&dir);
        let cli = dir.join("packages/sonar-audit/cli.mjs");
        std::fs::create_dir_all(cli.parent().unwrap()).unwrap();
        std::fs::write(&cli, "// stub").unwrap();

        assert_eq!(resolve_cli_path(Some(&cli), &dir), Some(cli.clone()));
        assert_eq!(resolve_cli_path(None, &dir), Some(cli.clone()));
        assert_eq!(resolve_cli_path(Some(&dir.join("missing.mjs")), &dir), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn builds_expected_node_arguments() {
        let args = SonarArgs {
            target: PathBuf::from("./repo"),
            out: PathBuf::from("./out"),
            mode: "teaser".into(),
            org: "Acme Corp".into(),
            cli: None,
        };
        let built = build_node_args(Path::new("/opt/cli.mjs"), &args);
        assert_eq!(
            built,
            vec![
                "/opt/cli.mjs",
                "./repo",
                "--out",
                "./out",
                "--mode",
                "teaser",
                "--org",
                "Acme Corp"
            ]
        );
    }
}
