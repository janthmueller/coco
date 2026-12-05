//! Bounded, non-interactive clone into a new staging directory.

use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use rustix::process::{Pid, Signal, kill_process_group};
use tokio::process::{Child, Command};
use tokio::time::timeout;

use super::Git;

const CLONE_TIMEOUT: Duration = Duration::from_secs(120);
const CLONE_SSH: &str = "ssh -o BatchMode=yes -o StrictHostKeyChecking=yes \
    -o UpdateHostKeys=no -o ClearAllForwardings=yes -o ForwardAgent=no \
    -o PermitLocalCommand=no -o ControlMaster=no -o ControlPath=none \
    -o ForkAfterAuthentication=no -o ConnectTimeout=8";

impl Git {
    /// The caller has checked this literal URL against the receiver's exact origins.
    pub(crate) async fn fetch_repository_clone(&self, checkout: &Path, url: &str) -> Result<()> {
        let parent = checkout
            .parent()
            .context("clone requires a staging directory")?;
        let ceiling = parent.parent().context("clone requires an approved root")?;
        ensure!(
            !ceiling.as_os_str().as_encoded_bytes().contains(&b':'),
            "the clone root cannot contain a colon"
        );
        let mut command = Command::new(&self.executable);
        command
            .env_clear()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CEILING_DIRECTORIES", ceiling)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_SSH_COMMAND", CLONE_SSH)
            .env("GIT_SSH_VARIANT", "ssh")
            .env("LC_ALL", "C")
            .current_dir(parent)
            .args([
                "-c",
                "protocol.allow=never",
                "-c",
                "protocol.https.allow=always",
                "-c",
                "protocol.ssh.allow=always",
                "-c",
                "http.followRedirects=false",
                "-c",
                "transfer.bundleURI=false",
                "-c",
                "promisor.acceptFromServer=none",
                "-c",
                "fetch.fsckObjects=true",
                "-c",
                "fetch.unpackLimit=1",
                "-c",
                "pack.threads=1",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsync=all",
                "clone",
                "--quiet",
                "--no-local",
                "--template=",
                "--no-checkout",
                "--no-recurse-submodules",
                "--reject-shallow",
                "--",
                url,
            ])
            .arg(checkout)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()) // A remote can supply arbitrary diagnostics.
            .process_group(0)
            .kill_on_drop(true);
        for key in [
            "PATH",
            "HOME",
            "GIT_SSL_CAINFO",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
        ] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        let child = command.spawn().context("could not start Git on the home")?;
        let status = wait_for_clone(child, CLONE_TIMEOUT).await?;
        ensure!(
            status.success(),
            "Git could not clone from this home ({status}); check the URL and the home's access"
        );
        Ok(())
    }

    pub(crate) fn finish_repository_clone(&self, checkout: &Path) -> Result<()> {
        let git = Self {
            isolated_config: true,
            ..self.clone()
        };
        let result = || -> Result<()> {
            let (head, _) = git.import_head(checkout)?;
            git.check_checkout_tree(checkout, &head, true)?;
            git.materialize_committed_checkout(checkout, &head)
        };
        // Do not propagate diagnostics controlled by the fetched repository.
        result().map_err(|_| {
            anyhow::anyhow!("the clone has no usable default checkout or exceeded checkout limits")
        })
    }
}

async fn wait_for_clone(mut child: Child, deadline: Duration) -> Result<ExitStatus> {
    let group = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(Pid::from_raw);
    match timeout(deadline, child.wait()).await {
        Ok(status) => Ok(status?),
        Err(_) => {
            // No successful wait reaped the child, so its process group ID
            // cannot have been reused. Stop Git's SSH/HTTPS subprocess too.
            if let Some(group) = group {
                let _ = kill_process_group(group, Signal::KILL);
            }
            let _ = child.start_kill();
            let _ = timeout(Duration::from_secs(2), child.wait()).await;
            bail!("Git clone timed out on the home")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn clone_deadline_stops_git_and_its_transport() {
        let root = tempfile::tempdir().unwrap();
        let child = Command::new("/bin/sh")
            .args(["-c", "(sleep 1; touch late-output) & wait"])
            .current_dir(root.path())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let error = wait_for_clone(child, Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("timed out"));
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert!(!root.path().join("late-output").exists());
    }
}
