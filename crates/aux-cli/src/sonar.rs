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
    /// Optional TLS endpoint (host:port) to probe for TLS 1.3 + X25519MLKEM768
    #[arg(long = "tls-target")]
    pub tls_targets: Vec<String>,
    /// Optional Trivy JSON report(s) to ingest into the audit findings
    #[arg(long = "trivy")]
    pub trivy: Vec<PathBuf>,
    /// Explicit path to packages/sonar-audit/cli.mjs
    #[arg(long)]
    pub cli: Option<PathBuf>,
    /// Organization ID used for unlock tokens and billing links
    #[arg(long)]
    pub org_id: Option<String>,
    /// Run ID used for unlock tokens and billing links
    #[arg(long)]
    pub run_id: Option<String>,
    /// Billing bridge base URL embedded into teaser payment forms
    #[arg(long)]
    pub billing_url: Option<String>,
    /// Ed25519 unlock token (JWT) to unlock full report and CBOM locally
    #[arg(long)]
    pub unlock_token: Option<String>,
    /// Require a valid unlock token before writing report-full.html and cbom.json
    #[arg(long)]
    pub require_unlock: bool,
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
    let mut node_args = vec![
        cli_path.to_string_lossy().into_owned(),
        args.target.to_string_lossy().into_owned(),
        "--out".into(),
        args.out.to_string_lossy().into_owned(),
        "--mode".into(),
        args.mode.clone(),
        "--org".into(),
        args.org.clone(),
    ];
    for target in &args.tls_targets {
        node_args.push("--tls-target".into());
        node_args.push(target.clone());
    }
    for path in &args.trivy {
        node_args.push("--trivy".into());
        node_args.push(path.to_string_lossy().into_owned());
    }
    if let Some(org_id) = &args.org_id {
        node_args.push("--org-id".into());
        node_args.push(org_id.clone());
    }
    if let Some(run_id) = &args.run_id {
        node_args.push("--run-id".into());
        node_args.push(run_id.clone());
    }
    if let Some(billing_url) = &args.billing_url {
        node_args.push("--billing-url".into());
        node_args.push(billing_url.clone());
    }
    if let Some(unlock_token) = &args.unlock_token {
        node_args.push("--unlock-token".into());
        node_args.push(unlock_token.clone());
    }
    if args.require_unlock {
        node_args.push("--require-unlock".into());
    }
    node_args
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
            tls_targets: vec!["example.org:443".into()],
            trivy: vec![PathBuf::from("./trivy.json")],
            cli: None,
            org_id: Some("acme".into()),
            run_id: Some("run-1".into()),
            billing_url: Some("https://billing.example.invalid".into()),
            unlock_token: Some("jwt-token".into()),
            require_unlock: true,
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
                "Acme Corp",
                "--tls-target",
                "example.org:443",
                "--trivy",
                "./trivy.json",
                "--org-id",
                "acme",
                "--run-id",
                "run-1",
                "--billing-url",
                "https://billing.example.invalid",
                "--unlock-token",
                "jwt-token",
                "--require-unlock",
            ]
        );
    }
}
