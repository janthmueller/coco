use std::path::Path;

use anyhow::{Context, Result, ensure};
use tokio::process::Command;
use uuid::Uuid;

use super::contract::{CheckoutExpectation, SharedPaths};
use super::witness::Witness;
use crate::diagnostics::{CheckoutInspection, PROBE_TIMEOUT, ProbeError, capture_command};

pub(super) async fn inspect(checkout: &CheckoutExpectation) -> CheckoutInspection {
    let paths = &checkout.paths;
    if !paths.worktree.is_absolute() || !paths.common_dir.is_absolute() {
        return CheckoutInspection::Unavailable;
    }
    let git = crate::git::Git::default();
    match tokio::time::timeout(PROBE_TIMEOUT, git.diagnostic_binding(&paths.worktree)).await {
        Ok(Ok(binding))
            if binding.root_path == paths.worktree
                && binding.common_dir == paths.common_dir
                && binding.branch_name == checkout.branch_name =>
        {
            CheckoutInspection::Matches
        }
        Ok(Ok(_)) => CheckoutInspection::Mismatch,
        Err(_) | Ok(Err(ProbeError::TimedOut)) => CheckoutInspection::TimedOut,
        Ok(Err(_)) => CheckoutInspection::Unavailable,
    }
}

pub(super) async fn validate(paths: &SharedPaths) -> Result<()> {
    for path in [&paths.worktree, &paths.common_dir] {
        ensure!(
            path.is_absolute() && path.canonicalize()? == *path && path.is_dir(),
            "noncanonical shared path"
        );
    }
    // Ignore caller-supplied Git directory/index and configuration overrides.
    let mut command = Command::new("git");
    command
        .env_clear()
        .envs(std::env::vars_os().filter(|(key, _)| !key.to_string_lossy().starts_with("GIT_")))
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(&paths.worktree)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    let actual = capture_command(command)
        .await
        .map_err(|_| anyhow::anyhow!("Git common dir could not be checked"))?;
    let actual = Path::new(actual.strip_suffix('\n').context("invalid Git output")?);
    ensure!(
        actual.canonicalize()? == paths.common_dir,
        "Git worktree has a different common dir"
    );
    Ok(())
}

pub(super) async fn acknowledge(paths: &SharedPaths, nonce: Uuid, worker: Uuid) -> Result<()> {
    validate(paths).await?;
    let entries =
        [&paths.worktree, &paths.common_dir].map(|path| Witness::new(path, nonce, worker));
    for witness in &entries {
        witness.check_challenge()?;
    }
    for witness in entries {
        witness.acknowledge()?;
    }
    Ok(())
}

pub(super) fn verify_receipts(paths: &SharedPaths, nonce: Uuid, worker: Uuid) -> Result<()> {
    for path in [&paths.worktree, &paths.common_dir] {
        Witness::new(path, nonce, worker).verify()?;
    }
    Ok(())
}
