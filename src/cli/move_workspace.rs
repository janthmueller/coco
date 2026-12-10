//! Compose the local ownership steps with a narrowly scoped SSH peer.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Subcommand};
use sha2::{Digest as _, Sha256};
use tokio::time::{sleep, timeout};
use uuid::Uuid;

use super::output::format_bytes;
use super::prompt::Interaction;
use super::style::StyledText;
use crate::domain::workspace_transfer::{
    MAX_MOVE_ROLLOUT_BYTES, SourceTransferPhase as Phase, TransferDestination, TransferIdentity,
    TransferRepository, valid_repository_path,
};
use crate::paths::CocoPaths;
use crate::protocol::{
    DaemonRequest, LocalTransferHandoffParams as Handoff, LocalTransferHandoffResult as Handed,
    LocalTransferSourceAction as Step, LocalTransferSourceParams,
    LocalTransferSourceResult as SourceState, LocalTransferStopParams, LocalTransferStopResult,
    RepositoryScope, TransferPeerCheck, TransferPeerPreparation,
};
use crate::rpc::RpcClient;

mod peer;
pub(super) use peer::source::{
    check_grant as check_source_grant, invoke as invoke_remote_source,
    list_targets as remote_move_targets,
};
mod target;
use target::{Connect, registered_source};
pub(super) use target::{check_grant as check_target_grant, choose_repository};
#[cfg(test)]
mod tests;

const LOCAL_DEADLINE: Duration = Duration::from_secs(60);
const SETTLE_DEADLINE: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Args)]
pub(super) struct MoveArgs {
    /// Workspace name or ID. Omit it to choose interactively.
    pub(super) workspace: Option<String>,
    /// Destination home (SSH alias if no remote homes are configured).
    #[arg(long, value_name = "HOME", required_unless_present = "to_ssh",
          conflicts_with = "to_ssh", value_parser = ssh_alias)]
    to: Option<String>,
    /// Absolute target checkout for a repo-specific Move route.
    #[arg(long, value_name = "PATH", requires = "to", conflicts_with = "transfer_id", value_parser = target_path)]
    pub(super) to_repo: Option<PathBuf>,
    /// Use a restricted transfer SSH alias directly, without Home lookup.
    #[arg(long, value_name = "SSH_ALIAS", value_parser = ssh_alias)]
    to_ssh: Option<String>,
    /// Full commit ID present at the destination. Defaults to the workspace base.
    #[arg(long, value_parser = git_anchor, conflicts_with = "cancel")]
    anchor: Option<String>,
    /// Resume or cancel the move with this ID.
    #[arg(long, value_parser = transfer_id, requires = "workspace")]
    transfer_id: Option<Uuid>,
    /// Cancel a move before the source has released it.
    #[arg(long, requires = "transfer_id")]
    cancel: bool,
    /// Check a new move without reserving, stopping or transferring the workspace.
    #[arg(long, conflicts_with_all = ["transfer_id", "cancel"])]
    dry_run: bool,
}

impl MoveArgs {
    pub(super) fn reference(&self) -> Result<&str> {
        self.workspace
            .as_deref()
            .context("workspace is required without interactive input; pass a name or workspace ID")
    }

    pub(super) fn with_workspace(&self, id: Uuid) -> Self {
        Self {
            workspace: Some(id.to_string()),
            ..self.clone()
        }
    }

    pub(super) fn uses_direct_ssh(&self) -> bool {
        self.to_ssh.is_some()
    }

    pub(super) fn named_remote_destination(&self) -> Result<&str> {
        let name = self
            .to
            .as_deref()
            .context("a remote source requires --to HOME, not --to-ssh")?;
        super::homes::validate_move_home_name(name)?;
        Ok(name)
    }

    pub(super) fn starts_new_transfer(&self) -> bool {
        self.transfer_id.is_none()
    }

    fn target(&self, named_only: bool) -> Result<MoveTarget<'_>> {
        if named_only {
            return self.named_remote_destination().map(MoveTarget::Named);
        }
        match (self.to.as_deref(), self.to_ssh.as_deref()) {
            (Some(name), None) => Ok(MoveTarget::HomeOrLegacy(name)),
            (None, Some(alias)) => Ok(MoveTarget::Direct(alias)),
            _ => bail!("choose one move destination with --to or --to-ssh"),
        }
    }
}

#[derive(Debug, Subcommand)]
pub(super) enum PeerCommand {
    /// Show this coordinator's ID and public transfer signing key.
    Identity,
    /// Handle a restricted SSH transfer request. For use by sshd only.
    Receive {
        /// Coordinator UUID permitted to send to this repository.
        #[arg(long, value_parser = transfer_id)]
        source: Uuid,
        /// Absolute path of the registered destination repository.
        #[arg(long)]
        repository: PathBuf,
    },
    /// Start moves from one source repository. For use by sshd only.
    Source {
        /// Absolute path of the single source repository this key can move from.
        #[arg(long)]
        repository: PathBuf,
    },
}

pub(super) async fn run_peer(command: &PeerCommand, paths: &CocoPaths) -> Result<()> {
    let client = RpcClient::new(&paths.socket_path);
    match command {
        PeerCommand::Identity => {
            let Handed::PublicKey {
                coordinator_id,
                public_key,
            } = local(&client, Handoff::PublicKey).await?
            else {
                bail!("cocod did not return its transfer identity");
            };
            println!("{coordinator_id}\n{public_key}");
            Ok(())
        }
        PeerCommand::Receive { source, repository } => {
            peer::receive(paths, client, *source, repository).await
        }
        PeerCommand::Source { repository } => peer::source::receive(paths, repository).await,
    }
}

pub(super) fn confirm_start(
    args: &MoveArgs,
    interaction: &mut dyn Interaction,
    workspace_name: &str,
    home: &str,
    repository: Option<&Path>,
    target_repository: Option<&TransferRepository>,
) -> Result<bool> {
    if args.dry_run || !args.starts_new_transfer() || !interaction.is_interactive() {
        return Ok(true);
    }
    let repository = repository.map_or_else(
        || "granted repository".to_owned(),
        |p| p.display().to_string(),
    );
    let target = args.target(false)?;
    interaction.notice("The new worktree has no branch; commands run on the destination home.")?;
    let confirmed = interaction.confirm(&format!(
        "Move {workspace_name} from {home} · {repository} to {}?",
        target.location(target_repository)
    ))?;
    if !confirmed {
        println!("Move cancelled");
    }
    Ok(confirmed)
}

pub(super) async fn run(
    args: &MoveArgs,
    paths: &CocoPaths,
    scope: RepositoryScope,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    run_bound(args, paths, scope, None, Some(interaction)).await
}

struct RemoteOrigin {
    source_id: Uuid,
    start_target: Option<Uuid>,
    repository: Option<TransferRepository>,
}

async fn run_bound(
    args: &MoveArgs,
    paths: &CocoPaths,
    scope: RepositoryScope,
    origin: Option<RemoteOrigin>,
    mut interaction: Option<&mut dyn Interaction>,
) -> Result<()> {
    let client = RpcClient::new(&paths.socket_path);
    let reference = args.reference()?;
    let verified_source = if let Some(remote) = &origin {
        let id = local_identity(&client).await?;
        ensure!(
            id == remote.source_id,
            "move request is for a different source home"
        );
        Some(id)
    } else {
        None
    };
    if args.dry_run {
        return check(
            args,
            &client,
            scope,
            origin.as_ref(),
            verified_source,
            &mut interaction,
        )
        .await;
    }
    let id = args.transfer_id.unwrap_or_else(Uuid::new_v4);
    let resuming = args.transfer_id.is_some()
        && origin
            .as_ref()
            .is_none_or(|remote| remote.start_target.is_none());
    // Consult the durable receipt before resolving a workspace name: a
    // successful cleanup may have removed it or the name may be reused.
    if !args.cancel
        && resuming
        && cleanup(&client, &scope, reference, id)
            .await
            .with_context(|| format!("could not finish source cleanup for transfer {id}"))?
    {
        println!("Move complete; source removed");
        return Ok(());
    }
    let target = args.target(origin.is_some())?;
    let (workspace_id, name, base_sha) = describe_source(&client, &scope, reference, id).await?;
    let coordinator_id = match verified_source {
        Some(id) => id,
        None => local_identity(&client).await?,
    };
    let transfer = Transfer {
        client: &client,
        scope,
        workspace_id,
        id,
        local_id: coordinator_id,
    };
    if args.cancel {
        transfer.cancel(args, &target).await.with_context(|| {
            format!("could not finish cancelling transfer {id}; retry with the same ID")
        })?;
        println!("Cancelled move of {name}");
    } else {
        transfer
            .deliver(
                args,
                &target,
                Delivery {
                    name: &name,
                    data: &paths.data_dir,
                    anchor: args.anchor.clone().or(base_sha),
                    origin: origin.as_ref(),
                    resuming,
                },
                interaction,
            )
            .await?;
    }
    Ok(())
}

async fn describe_source(
    client: &RpcClient,
    scope: &RepositoryScope,
    reference: &str,
    id: Uuid,
) -> Result<(String, String, Option<String>)> {
    let SourceState::Described {
        workspace_id,
        name,
        base_sha,
    } = local(
        client,
        LocalTransferSourceParams {
            scope: scope.clone(),
            workspace: reference.to_owned(),
            transfer_id: id,
            action: Step::Describe,
        },
    )
    .await?
    else {
        bail!("cocod did not identify the source workspace");
    };
    ensure!(
        Uuid::try_parse(reference)
            .ok()
            .is_none_or(|id| id.to_string() == workspace_id),
        "the selected workspace no longer exists in the source repository"
    );
    Ok((workspace_id, name, base_sha))
}

async fn check(
    args: &MoveArgs,
    client: &RpcClient,
    scope: RepositoryScope,
    origin: Option<&RemoteOrigin>,
    verified_source: Option<Uuid>,
    interaction: &mut Option<&mut dyn Interaction>,
) -> Result<()> {
    let target = args.target(origin.is_some())?;
    let SourceState::Checked {
        name,
        anchor,
        conversation_bytes,
    } = local(
        client,
        LocalTransferSourceParams {
            scope: scope.clone(),
            workspace: args.reference()?.to_owned(),
            transfer_id: Uuid::nil(),
            action: Step::Check {
                anchor: args.anchor.clone(),
            },
        },
    )
    .await
    .context("move source check failed")?
    else {
        bail!("cocod did not confirm the source check");
    };
    let source_id = match verified_source {
        Some(id) => id,
        None => local_identity(client).await?,
    };
    let peer = target
        .plan(
            args,
            Connect {
                client,
                scope: &scope,
                source: source_id,
                expected_home: origin.and_then(|remote| remote.start_target),
                repository: origin.and_then(|remote| remote.repository.as_ref()),
                resuming: false,
                check_only: true,
            },
            interaction,
        )
        .await?
        .open()
        .await?;
    peer.check(TransferPeerCheck {
        workspace: name.clone(),
        anchor,
    })
    .await?;
    let path = source_path(client, &scope, peer.repository.as_ref()).await?;
    let route = StyledText::from(format!(
        "{name} · {} → {}",
        path.display(),
        target.location(peer.repository.as_ref())
    ));
    println!("Move checks passed: {route}");
    if let Some(bytes) = conversation_bytes {
        println!(
            "Recorded conversation: {} (limit {})",
            format_bytes(bytes),
            format_bytes(MAX_MOVE_ROLLOUT_BYTES),
        );
    }
    println!("No changes made. Run without --dry-run to move.");
    Ok(())
}

async fn source_path(
    client: &RpcClient,
    scope: &RepositoryScope,
    target: Option<&TransferRepository>,
) -> Result<PathBuf> {
    let RepositoryScope::Repository { path } = scope else {
        bail!("move requires one source repository");
    };
    if target.is_some() {
        registered_source(client, scope).await
    } else {
        Ok(path.clone())
    }
}

async fn local_identity(client: &RpcClient) -> Result<Uuid> {
    let Handed::Identity { coordinator_id } = local(client, Handoff::Identity).await? else {
        bail!("cocod did not identify the source coordinator");
    };
    Ok(coordinator_id)
}

enum MoveTarget<'a> {
    HomeOrLegacy(&'a str),
    Named(&'a str),
    Direct(&'a str),
}

impl MoveTarget<'_> {
    fn label(&self) -> &str {
        match self {
            Self::HomeOrLegacy(name) | Self::Named(name) | Self::Direct(name) => name,
        }
    }
}

struct Transfer<'a> {
    client: &'a RpcClient,
    scope: RepositoryScope,
    workspace_id: String,
    id: Uuid,
    local_id: Uuid,
}

struct Delivery<'a> {
    name: &'a str,
    data: &'a Path,
    anchor: Option<String>,
    origin: Option<&'a RemoteOrigin>,
    resuming: bool,
}

impl Transfer<'_> {
    async fn deliver(
        &self,
        args: &MoveArgs,
        target: &MoveTarget<'_>,
        delivery: Delivery<'_>,
        mut interaction: Option<&mut dyn Interaction>,
    ) -> Result<()> {
        let Delivery {
            name,
            data,
            anchor,
            origin,
            resuming,
        } = delivery;
        let saved = if resuming {
            Some(self.resume_identity().await?)
        } else {
            None
        };
        let expected_home = saved
            .as_ref()
            .map(|identity| identity.target.coordinator)
            .or_else(|| origin.and_then(|remote| remote.start_target));
        let repository = saved
            .as_ref()
            .and_then(|identity| identity.target_repository.as_ref())
            .or_else(|| origin.and_then(|remote| remote.repository.as_ref()));
        let plan = target
            .plan(
                args,
                Connect {
                    client: self.client,
                    scope: &self.scope,
                    source: self.local_id,
                    expected_home,
                    repository,
                    resuming,
                    check_only: false,
                },
                &mut interaction,
            )
            .await?;
        if let Some(ux) = interaction
            && ux.is_interactive()
            && !resuming
        {
            let path = source_path(self.client, &self.scope, plan.repository.as_ref()).await?;
            if !confirm_start(
                args,
                ux,
                name,
                "local",
                Some(&path),
                plan.repository.as_ref(),
            )? {
                return Ok(());
            }
        }
        let remote = plan.open().await;
        let remote = if let Some(saved) = &saved {
            let release = saved.codex_version.release();
            let remote = remote.with_context(|| {
                format!("could not open the saved move (requires Codex {release} on both homes)")
            })?;
            ensure!(
                remote.codex_version == saved.codex_version,
                "this move was started with Codex {release}; use that release on both homes and retry with the same transfer ID"
            );
            remote
        } else {
            remote?
        };
        let id = self.id;
        if origin.is_none() {
            eprintln!("Transfer ID: {id}");
        }
        self.complete(&remote, data, name, anchor)
            .await
            .with_context(|| {
                format!(
                    "move of {name} not complete; check source status and retry with --transfer-id {id} if a move is pending"
                )
            })?;
        println!(
            "Moved {name} to {}",
            target.location(remote.repository.as_ref())
        );
        Ok(())
    }

    async fn resume_identity(&self) -> Result<TransferIdentity> {
        let (_, _, identity) = self.inspect().await.context(
            "the transfer ID must identify an existing move on this source; specify the original --home if it is remote",
        )?;
        Ok(identity)
    }

    async fn source(&self, action: Step) -> Result<SourceState> {
        local(
            self.client,
            LocalTransferSourceParams {
                scope: self.scope.clone(),
                workspace: self.workspace_id.clone(),
                transfer_id: self.id,
                action,
            },
        )
        .await
    }

    async fn inspect(&self) -> Result<(Phase, Option<String>, TransferIdentity)> {
        let SourceState::Inspected {
            phase,
            sha256,
            identity,
        } = self.source(Step::Inspect).await?
        else {
            bail!("cocod did not report saved transfer progress");
        };
        ensure!(
            identity.id == self.id
                && identity.source.workspace == self.workspace_id
                && identity.source.coordinator == self.local_id,
            "the saved transfer belongs to another workspace or coordinator"
        );
        Ok((phase, sha256, identity))
    }

    async fn complete(
        &self,
        remote: &peer::Peer<'_>,
        data: &Path,
        name: &str,
        anchor: Option<String>,
    ) -> Result<()> {
        let workspace_id = target_workspace_id(self.id);
        let destination = TransferDestination {
            coordinator_id: remote.id,
            workspace_id,
            repository: remote.repository.clone(),
            codex_version: remote.codex_version,
        };
        match self.source(Step::Reserve { destination }).await? {
            SourceState::Reserved => (),
            SourceState::Cancelled => {
                bail!("this move was cancelled; start a new move without --transfer-id")
            }
            _ => bail!("cocod did not confirm the source reservation"),
        }
        let (phase, sha256, identity) = self.inspect().await?;
        ensure!(
            identity.target.coordinator == remote.id
                && identity.target.workspace == workspace_id.to_string()
                && identity.codex_version == remote.codex_version
                && identity.target_repository == remote.repository,
            "the saved transfer belongs to another destination"
        );
        let grant = if phase == Phase::Released {
            local(
                self.client,
                Handoff::RecoverRelease {
                    scope: self.scope.clone(),
                    workspace: self.workspace_id.clone(),
                    transfer_id: self.id,
                },
            )
            .await?
        } else {
            ensure!(
                phase != Phase::Cancelled,
                "this move was cancelled; start a new move without --transfer-id"
            );
            let anchor = anchor.context("choose a shared Git commit with --anchor")?;
            let sha256 = match sha256 {
                Some(digest) if phase == Phase::Sealed => digest,
                _ => self.seal().await?,
            };
            let ready = remote
                .prepare(
                    data,
                    TransferPeerPreparation {
                        transfer_id: self.id,
                        sha256,
                        workspace: name.to_owned(),
                        anchor,
                    },
                )
                .await?;
            local(
                self.client,
                Handoff::Release {
                    scope: self.scope.clone(),
                    ready,
                },
            )
            .await?
        };
        let Handed::Released { grant } = grant else {
            bail!("source release was not confirmed");
        };
        ensure!(
            grant.proof.identity.id == self.id
                && grant.proof.identity.source.workspace == self.workspace_id
                && grant.proof.identity.target.workspace == workspace_id.to_string()
                && grant.proof.identity.target_repository == remote.repository,
            "cocod returned a grant for another move"
        );
        let receipt = remote.activate(grant).await?;
        ensure!(
            matches!(
                local(
                    self.client,
                    Handoff::ConfirmActivation {
                        scope: self.scope.clone(),
                        receipt,
                    },
                )
                .await?,
                Handed::ActivationConfirmed
            ),
            "source did not record destination activation"
        );
        ensure!(
            cleanup(self.client, &self.scope, &self.workspace_id, self.id)
                .await
                .context("destination confirmed; source cleanup is pending")?,
            "source cleanup requires the saved destination confirmation"
        );
        Ok(())
    }

    async fn seal(&self) -> Result<String> {
        let stop = LocalTransferStopParams {
            scope: self.scope.clone(),
            workspace: self.workspace_id.clone(),
            transfer_id: self.id,
        };
        timeout(SETTLE_DEADLINE, async {
            loop {
                if self.client.request(stop.clone()).await? == LocalTransferStopResult::Confirmed {
                    return Ok::<_, anyhow::Error>(());
                }
                sleep(Duration::from_millis(250)).await;
            }
        })
        .await
        .context("the exact source runtime stop is not confirmed")??;
        timeout(SETTLE_DEADLINE, async {
            loop {
                match self.source(Step::Seal).await? {
                    SourceState::Sealed { sha256 } => return Ok(sha256),
                    SourceState::WaitingForNativeUnload => sleep(Duration::from_millis(250)).await,
                    _ => bail!("cocod did not confirm the sealed source copy"),
                }
            }
        })
        .await
        .context("waiting for the source conversation to unload or finish capture")?
    }

    async fn cancel(&self, args: &MoveArgs, target: &MoveTarget<'_>) -> Result<()> {
        let (phase, _, identity) = self.inspect().await?;
        ensure!(
            phase != Phase::Released,
            "the source already released the workspace; resume the move instead"
        );
        ensure!(
            matches!(self.source(Step::Cancel).await?, SourceState::Cancelled),
            "source cancellation was not confirmed"
        );
        if self.inspect().await?.1.is_some() {
            let Handed::Cancelled { receipt } = local(
                self.client,
                Handoff::RecoverCancellation {
                    scope: self.scope.clone(),
                    workspace: self.workspace_id.clone(),
                    transfer_id: self.id,
                },
            )
            .await?
            else {
                bail!("cocod did not certify the saved cancellation");
            };
            async {
                target
                    .plan(
                        args,
                        Connect {
                            client: self.client,
                            scope: &self.scope,
                            source: self.local_id,
                            expected_home: Some(identity.target.coordinator),
                            repository: identity.target_repository.as_ref(),
                            resuming: true,
                            check_only: false,
                        },
                        &mut None,
                    )
                    .await?
                    .cancel(receipt)
                    .await
            }
            .await
            .context("source cancellation is saved; target acknowledgement is still missing")?;
        }
        Ok(())
    }
}

async fn cleanup(
    client: &RpcClient,
    scope: &RepositoryScope,
    workspace: &str,
    id: Uuid,
) -> Result<bool> {
    match local(
        client,
        LocalTransferSourceParams {
            scope: scope.clone(),
            workspace: workspace.to_owned(),
            transfer_id: id,
            action: Step::Cleanup,
        },
    )
    .await?
    {
        SourceState::Cleaned => Ok(true),
        SourceState::AwaitingActivation => Ok(false),
        _ => bail!("cocod did not report source cleanup progress"),
    }
}

async fn local<R: DaemonRequest>(client: &RpcClient, request: R) -> Result<R::Response> {
    Ok(timeout(LOCAL_DEADLINE, client.request(request))
        .await
        .context("the local CoCo reply was not confirmed")??)
}

fn target_workspace_id(transfer: Uuid) -> Uuid {
    // Reconstruct the same separate workspace ID after losing even the first
    // source response. The authoritative reservation still checks both IDs.
    let mut hash = Sha256::new();
    hash.update(b"coco-move-target-workspace-v1\0");
    hash.update(transfer.as_bytes());
    let bytes: [u8; 16] = hash.finalize()[..16]
        .try_into()
        .expect("fixed SHA-256 prefix");
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}

fn transfer_id(value: &str) -> Result<Uuid, String> {
    Uuid::parse_str(value)
        .ok()
        .filter(|id| !id.is_nil())
        .ok_or_else(|| "expected a nonempty UUID".into())
}

fn git_anchor(value: &str) -> Result<String, String> {
    if !matches!(value.len(), 40 | 64) || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("expected a full Git commit ID".into());
    }
    Ok(value.to_ascii_lowercase())
}

fn target_path(value: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(value);
    if valid_repository_path(&path) {
        Ok(path)
    } else {
        Err("expected an absolute, normalized target checkout path".into())
    }
}

fn ssh_alias(value: &str) -> Result<String, String> {
    if value.len() > 253
        || !value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        return Err("expected an SSH host alias; configure user and port in SSH config".into());
    }
    Ok(value.to_owned())
}
