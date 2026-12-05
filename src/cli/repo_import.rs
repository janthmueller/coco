//! Client-to-Home provisioning over one explicitly granted SSH connection.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncWriteExt as _, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::time::timeout;
use uuid::Uuid;

use crate::domain::Repository;
use crate::repo_import::{self, Carry, CloneOrigin, ImportSnapshot};

use super::transfer_wire as wire;

mod clone;
pub(super) use clone::{review_clone, send_clone};
#[cfg(target_os = "linux")]
mod receiver;
#[cfg(test)]
mod tests;
mod walkthrough;
pub(super) use walkthrough::{choose_carry, choose_checkout, review};

const SSH_COMMAND: &str = "coco-repo-import-v1";
const OPEN_TIMEOUT: Duration = Duration::from_secs(12);
const SEND_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Args)]
pub(super) struct ImportArgs {
    /// Checkout on this client. Omit it for the picker, or use the current directory in scripts.
    #[arg(value_name = "PATH")]
    pub(super) source: Option<PathBuf>,
    /// Review the source, destination and local changes interactively.
    #[arg(long, short = 'i')]
    pub(super) interactive: bool,
    /// Copy the index and unstaged tracked changes as separate states.
    #[arg(long)]
    carry_changes: bool,
    /// Also include non-ignored untracked files. Requires --carry-changes or --dirty.
    #[arg(long)]
    carry_untracked: bool,
    /// Shorthand for --carry-changes --carry-untracked.
    #[arg(long, short = 'd')]
    dirty: bool,
}

impl ImportArgs {
    pub(super) fn source_or_current(&self) -> PathBuf {
        self.source.clone().unwrap_or_else(|| PathBuf::from("."))
    }

    pub(super) fn carry(&self) -> Result<Carry> {
        ensure!(
            !self.carry_untracked || self.carry_changes || self.dirty,
            "--carry-untracked requires --carry-changes or --dirty"
        );
        Ok(if self.dirty || self.carry_untracked {
            Carry::Dirty
        } else if self.carry_changes {
            Carry::Tracked
        } else {
            Carry::Committed
        })
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    instance: Uuid,
    name: String,
    bytes: usize,
    sha256: [u8; 32],
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum Reply {
    Ready { path: PathBuf },
    Registered { repository: Repository },
}

pub(super) async fn prepare(source: PathBuf, carry: Carry) -> Result<ImportSnapshot> {
    tokio::task::spawn_blocking(move || repo_import::capture(&source, carry))
        .await?
        .context("could not prepare the local checkout for import")
}

pub(super) async fn send(
    snapshot: ImportSnapshot,
    alias: &str,
    home: &str,
    instance: Uuid,
) -> Result<()> {
    let ImportSnapshot {
        name,
        bytes,
        omitted,
        ..
    } = snapshot;
    if !omitted.is_empty() {
        eprintln!("Left on this client: {}.", omitted.join(", "));
    }
    let request = Request {
        instance,
        name,
        bytes: bytes.len(),
        sha256: Sha256::digest(&bytes).into(),
    };
    let mut connection = Connection::open(alias, SSH_COMMAND)?;
    let path = connection
        .ready(&request, &request.name, true)
        .await
        .with_context(|| {
            format!("home '{home}' did not accept a repository import; no Git data was sent")
        })?;

    let transfer = async {
        connection.writer()?.write_all(&bytes).await?;
        connection.confirm(&path).await
    };
    let repository = timeout(SEND_TIMEOUT, transfer)
        .await
        .context("repository import timed out")
        .flatten()
        .with_context(|| format!(
            "import was not confirmed on '{home}'; check `coco --home {home} repo list` and {} before retrying",
            path.display()
        ))?;
    super::output::print_repository_registered(&repository);
    Ok(())
}

struct Connection {
    child: Child,
    output: Option<ChildStdin>,
    input: BufReader<ChildStdout>,
}

impl Connection {
    fn open(alias: &str, command: &str) -> Result<Self> {
        let mut child = crate::ssh::command(alias, command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("could not start the repository provisioning SSH connection")?;
        let output = child.stdin.take().context("missing SSH input")?;
        let input = BufReader::new(child.stdout.take().context("missing SSH output")?);
        Ok(Self {
            child,
            output: Some(output),
            input,
        })
    }

    fn writer(&mut self) -> Result<&mut ChildStdin> {
        self.output
            .as_mut()
            .context("repository SSH input is closed")
    }

    async fn close_input(&mut self) -> Result<()> {
        if let Some(mut output) = self.output.take() {
            output.shutdown().await?;
        }
        Ok(())
    }

    async fn ready(
        &mut self,
        request: &impl Serialize,
        name: &str,
        has_body: bool,
    ) -> Result<PathBuf> {
        let reply = timeout(OPEN_TIMEOUT, async {
            wire::write(self.writer()?, request).await?;
            if !has_body {
                self.close_input().await?;
            }
            wire::read(&mut self.input).await
        })
        .await
        .context("the repository receiver did not respond")??;
        let Reply::Ready { path } = reply else {
            bail!("unexpected reply before repository provisioning");
        };
        ensure!(
            path.is_absolute() && path.file_name().is_some_and(|part| part == name),
            "the repository receiver returned an unexpected destination"
        );
        Ok(path)
    }

    async fn confirm(mut self, path: &Path) -> Result<Repository> {
        self.close_input().await?;
        let Reply::Registered { repository } = wire::read(&mut self.input).await? else {
            bail!("unexpected reply after repository provisioning");
        };
        ensure!(
            repository.root_path == path,
            "the registered checkout differs from the accepted destination"
        );
        wire::eof(&mut self.input).await?;
        ensure!(
            self.child.wait().await?.success(),
            "the repository provisioning SSH command failed"
        );
        Ok(repository)
    }
}

pub(super) async fn receive(root: &Path, clone_origins: &[CloneOrigin]) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        receiver::run(root, clone_origins).await
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (root, clone_origins);
        bail!("repository provisioning requires a Linux home");
    }
}
