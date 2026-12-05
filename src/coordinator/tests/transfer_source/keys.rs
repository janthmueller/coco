use std::fs;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Result, ensure};
use tokio::process::Command;
use tokio::time::{Duration, timeout};
use uuid::Uuid;

pub(super) async fn pin_handoff_keys(
    source: &Path,
    source_id: Uuid,
    target: &Path,
    target_id: Uuid,
) -> Result<()> {
    let source = source.join("workspace-transfer-keys");
    let target = target.join("workspace-transfer-keys");
    for path in [&source, &target] {
        fs::DirBuilder::new().mode(0o700).create(path)?;
        key(path, "signing").await?;
    }
    fs::copy(
        source.join("signing.pub"),
        target.join(format!("{source_id}.pub")),
    )?;
    fs::copy(
        target.join("signing.pub"),
        source.join(format!("{target_id}.pub")),
    )?;
    Ok(())
}

pub(super) async fn key(directory: &Path, name: &str) -> Result<PathBuf> {
    let path = directory.join(name);
    let status = timeout(
        Duration::from_secs(5),
        Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&path)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .status(),
    )
    .await??;
    ensure!(status.success(), "could not create ephemeral key");
    Ok(path)
}
