//! A separate SSH grant can start exactly one typed source operation in the
//! repository specified by the operator's forced command. No argv, transfer
//! data, or outbound SSH connection settings cross from the caller.

use std::env;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncBufRead, BufReader};
use tokio::time::timeout;
use uuid::Uuid;

use super::super::{
    MoveArgs, RemoteOrigin, describe_source, git_anchor, local, local_identity, registered_source,
    run_bound,
};
use super::wire;
use crate::cli::homes::TransferHome;
use crate::domain::workspace_transfer::{TransferRepository, valid_repository_path};
use crate::paths::CocoPaths;
use crate::protocol::{RepositoryResolveParams, RepositoryScope, RepositorySummary};
use crate::rpc::RpcClient;

const SSH_COMMAND: &str = "coco-move-source-v1";
const GRANT_COMMAND: &str = "coco-move-source-probe-v1";
const REQUEST_DEADLINE: Duration = Duration::from_secs(15);
const COMPLETION_DEADLINE: Duration = Duration::from_secs(600);
const CHECK_DEADLINE: Duration = Duration::from_secs(95);
const CATALOG_DEADLINE: Duration = Duration::from_secs(30);

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    source_id: Uuid,
    workspace: String,
    destination: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transfer_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repository: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_repository: Option<TransferRepository>,
    action: Action,
}

#[derive(Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum Action {
    Targets {
        target_id: Uuid,
    },
    Check {
        target_id: Uuid,
        anchor: Option<String>,
    },
    Start {
        target_id: Uuid,
        anchor: Option<String>,
    },
    Resume {
        anchor: Option<String>,
    },
    Cancel,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct TargetCatalog {
    scoped: Option<ScopedTargets>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(in crate::cli) struct ScopedTargets {
    pub(in crate::cli) source_repository: PathBuf,
    pub(in crate::cli) workspace: Uuid,
    pub(in crate::cli) name: String,
    pub(in crate::cli) repositories: Vec<TransferRepository>,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct GrantProbe {
    source_id: Uuid,
    repository: TransferRepository,
}

pub(in crate::cli) async fn check_grant(
    alias: &str,
    source_id: Uuid,
    repository: TransferRepository,
) -> Result<()> {
    let request = GrantProbe {
        source_id,
        repository,
    };
    let reply: GrantProbe = timeout(
        REQUEST_DEADLINE,
        read_only_exchange(alias, GRANT_COMMAND, &request),
    )
    .await
    .context("timed out checking the Move source SSH grant")??;
    ensure!(
        reply == request,
        "Move source granted a different repository or home"
    );
    Ok(())
}

pub(in crate::cli) async fn list_targets(
    alias: &str,
    args: &MoveArgs,
    repository: Option<&Path>,
    source_id: Uuid,
    target_id: Uuid,
) -> Result<Option<ScopedTargets>> {
    let request = Request {
        source_id,
        workspace: args.reference()?.to_owned(),
        destination: args.named_remote_destination()?.to_owned(),
        transfer_id: None,
        repository: repository.map(Path::to_owned),
        target_repository: None,
        action: Action::Targets { target_id },
    };
    let catalog: TargetCatalog = timeout(
        CATALOG_DEADLINE,
        read_only_exchange(alias, SSH_COMMAND, &request),
    )
    .await
    .context("timed out reading Move routes on the source home")??;
    if let Some(scoped) = &catalog.scoped {
        ensure!(
            valid_repository_path(&scoped.source_repository)
                && !scoped.workspace.is_nil()
                && !scoped.name.trim().is_empty()
                && !scoped.name.chars().any(char::is_control)
                && Uuid::try_parse(&request.workspace)
                    .ok()
                    .is_none_or(|id| id == scoped.workspace)
                && !scoped.repositories.is_empty()
                && scoped.repositories.iter().all(TransferRepository::is_valid)
                && scoped
                    .repositories
                    .windows(2)
                    .all(|pair| pair[0].path < pair[1].path),
            "invalid scoped Move target catalog"
        );
    }
    Ok(catalog.scoped)
}

async fn read_only_exchange<T: DeserializeOwned>(
    alias: &str,
    marker: &str,
    request: &impl Serialize,
) -> Result<T> {
    let mut child = crate::ssh::command(alias, marker)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut input = child.stdin.take().context("missing Move request channel")?;
    wire::write(&mut input, request).await?;
    drop(input);
    let mut output = BufReader::new(child.stdout.take().context("missing Move reply channel")?);
    let reply = wire::read(&mut output).await?;
    wire::eof(&mut output).await?;
    ensure!(
        child.wait().await?.success(),
        "source did not confirm the Move request"
    );
    Ok(reply)
}

pub(in crate::cli) async fn invoke(
    alias: &str,
    args: &MoveArgs,
    repository: Option<&Path>,
    source_id: Uuid,
    new_target: Option<Uuid>,
    target_repository: Option<TransferRepository>,
) -> Result<ExitCode> {
    let id = (!args.dry_run).then(|| args.transfer_id.unwrap_or_else(Uuid::new_v4));
    let request = Request {
        source_id,
        workspace: args.reference()?.to_owned(),
        destination: args.named_remote_destination()?.to_owned(),
        transfer_id: id,
        repository: repository.map(Path::to_owned),
        target_repository,
        action: if args.dry_run {
            Action::Check {
                target_id: new_target.context("a move check requires a known destination home")?,
                anchor: args.anchor.clone(),
            }
        } else if let Some(target_id) = new_target {
            Action::Start {
                target_id,
                anchor: args.anchor.clone(),
            }
        } else if args.cancel {
            Action::Cancel
        } else {
            Action::Resume {
                anchor: args.anchor.clone(),
            }
        },
    };
    let status = if let Some(id) = id {
        eprintln!("Transfer ID: {id}");
        exchange(alias, &request, COMPLETION_DEADLINE).await.with_context(|| {
            format!("move outcome is unconfirmed; check the source and retry with --transfer-id {id}")
        })?
    } else {
        exchange(alias, &request, CHECK_DEADLINE)
            .await
            .context("could not complete the move check")?
    };
    Ok(ExitCode::from(
        status
            .code()
            .and_then(|code| u8::try_from(code).ok())
            .unwrap_or(1),
    ))
}

async fn exchange(
    alias: &str,
    request: &Request,
    deadline: Duration,
) -> Result<std::process::ExitStatus> {
    let mut child = crate::ssh::command(alias, SSH_COMMAND)
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .context("could not open the restricted move source SSH connection")?;
    let mut input = child.stdin.take().context("missing move source input")?;
    timeout(REQUEST_DEADLINE, wire::write(&mut input, request))
        .await
        .context("timed out sending the move request")??;
    drop(input);
    let status = timeout(deadline, child.wait())
        .await
        .context("timed out waiting for the move source")??;
    ensure!(
        status.code() != Some(255),
        "the move source SSH connection failed or was lost"
    );
    Ok(status)
}

pub(in crate::cli::move_workspace) async fn receive(
    paths: &CocoPaths,
    repository: &Path,
) -> Result<()> {
    let original = env::var("SSH_ORIGINAL_COMMAND").ok();
    ensure!(
        matches!(original.as_deref(), Some(SSH_COMMAND | GRANT_COMMAND)),
        "move-peer source only accepts the configured CoCo move source command"
    );
    ensure!(
        repository.is_absolute(),
        "the forced command needs an absolute source repository path"
    );
    if original.as_deref() == Some(GRANT_COMMAND) {
        return timeout(REQUEST_DEADLINE, respond_grant_probe(paths, repository))
            .await
            .context("Move source grant check timed out")?;
    }
    let mut input = wire::stdin()?;
    let request = timeout(REQUEST_DEADLINE, read_request(&mut input))
        .await
        .context("missing SSH move source request")??;
    if let Action::Targets { target_id } = request.action {
        return respond_targets(paths, repository, request, target_id).await;
    }
    let (args, origin) = request.into_move(repository)?;
    run_bound(
        &args,
        paths,
        RepositoryScope::repository(repository),
        Some(origin),
        None,
    )
    .await
}

async fn respond_grant_probe(paths: &CocoPaths, forced_repository: &Path) -> Result<()> {
    let (mut input, mut output) = wire::stdio()?;
    let request: GrantProbe = wire::read(&mut input).await?;
    wire::eof(&mut input).await?;
    request.require_scope(forced_repository)?;
    let client = RpcClient::new(&paths.socket_path);
    ensure!(
        local_identity(&client).await? == request.source_id,
        "Move source grant belongs to a different home"
    );
    let registered: RepositorySummary = local(
        &client,
        RepositoryResolveParams {
            path: forced_repository.to_owned(),
        },
    )
    .await?;
    ensure!(
        registered.id == request.repository.id && registered.root_path == request.repository.path,
        "Move source grant needs the exact registered repository"
    );
    wire::write(&mut output, &request).await
}

impl GrantProbe {
    fn require_scope(&self, repository: &Path) -> Result<()> {
        ensure!(
            !self.source_id.is_nil()
                && self.repository.is_valid()
                && self.repository.path == repository,
            "Move source probe needs the repository granted by this SSH key"
        );
        Ok(())
    }
}

async fn respond_targets(
    paths: &CocoPaths,
    repository: &Path,
    request: Request,
    target: Uuid,
) -> Result<()> {
    request.check_scope(repository)?;
    ensure!(
        request.transfer_id.is_none()
            && request.target_repository.is_none()
            && !target.is_nil()
            && target != request.source_id,
        "invalid Move target discovery request"
    );
    let client = RpcClient::new(&paths.socket_path);
    let source = local_identity(&client).await?;
    ensure!(
        source == request.source_id,
        "move request is for a different source home"
    );
    let home = TransferHome::load(&request.destination, true)?
        .context("move destination is not configured on the source")?;
    let scoped = if home.is_scoped() {
        home.verify_home(source, Some(target)).await?;
        let scope = RepositoryScope::repository(repository);
        let source_repository = registered_source(&client, &scope).await?;
        let (id, name, _) =
            describe_source(&client, &scope, &request.workspace, Uuid::nil()).await?;
        let repositories = home.choices(&source_repository).await?;
        Some(ScopedTargets {
            source_repository,
            workspace: Uuid::parse_str(&id)?,
            name,
            repositories,
        })
    } else {
        None
    };
    let mut output = tokio::io::stdout();
    timeout(
        REQUEST_DEADLINE,
        wire::write(&mut output, &TargetCatalog { scoped }),
    )
    .await??;
    Ok(())
}

async fn read_request(input: &mut (impl AsyncBufRead + Unpin)) -> Result<Request> {
    let request = wire::read(input).await?;
    wire::eof(input).await?;
    Ok(request)
}

impl Request {
    fn check_scope(&self, repository: &Path) -> Result<()> {
        ensure!(
            self.repository
                .as_deref()
                .is_none_or(|requested| requested == repository),
            "requested source repository differs from the one granted by this SSH key"
        );
        ensure!(!self.source_id.is_nil(), "invalid source home identity");
        ensure!(
            !self.workspace.trim().is_empty() && !self.workspace.chars().any(char::is_control),
            "invalid source workspace"
        );
        crate::cli::homes::validate_move_home_name(&self.destination)?;
        Ok(())
    }

    fn into_move(self, repository: &Path) -> Result<(MoveArgs, RemoteOrigin)> {
        self.check_scope(repository)?;
        let dry_run = matches!(self.action, Action::Check { .. });
        let (cancel, start_target, anchor) = match self.action {
            Action::Check { target_id, anchor } | Action::Start { target_id, anchor } => {
                (false, Some(target_id), anchor)
            }
            Action::Resume { anchor } => (false, None, anchor),
            Action::Cancel => (true, None, None),
            Action::Targets { .. } => bail!("target discovery has no transfer action"),
        };
        if start_target.is_some_and(|id| id.is_nil() || id == self.source_id) {
            bail!("invalid or identical move destination identity");
        }
        ensure!(
            self.target_repository
                .as_ref()
                .is_none_or(|repo| start_target.is_some() && repo.is_valid()),
            "invalid or unexpected target repository in delegated Move"
        );
        ensure!(
            if dry_run {
                self.transfer_id.is_none()
            } else {
                self.transfer_id.is_some_and(|id| !id.is_nil())
            },
            "invalid transfer identity for this move action"
        );
        let anchor = anchor
            .as_deref()
            .map(git_anchor)
            .transpose()
            .map_err(anyhow::Error::msg)?;
        Ok((
            MoveArgs {
                workspace: Some(self.workspace),
                to: Some(self.destination),
                to_repo: None,
                to_ssh: None,
                anchor,
                transfer_id: self.transfer_id,
                cancel,
                dry_run,
            },
            RemoteOrigin {
                source_id: self.source_id,
                start_target,
                repository: self.target_repository,
            },
        ))
    }
}

#[cfg(test)]
mod tests;
