use std::time::Duration;

use anyhow::{Context, Result, ensure};
use clap::{ArgGroup, Args, Subcommand};
use serde::{Deserialize, Serialize};
use tokio::time::timeout;

use crate::paths::CocoPaths;
use crate::protocol::{
    DiagnosticStatus, RepositoryScope, WorkerAssignParams, WorkerAssignTarget, WorkerDestination,
    WorkerDoctorParams, WorkerKind, WorkerListParams, WorkerRemoveParams, WorkerResolveParams,
};
use crate::rpc::RpcClient;

use super::output::{print_json, safe_line, versioned, versioned_array};
use super::prompt::Interaction;

mod setup;
pub(super) use setup::{SetupArgs, prepare as prepare_setup, run as run_setup};

#[derive(Debug, Subcommand)]
pub(super) enum WorkerCommand {
    /// Show the workers configured on the running CoCo instance.
    #[command(visible_alias = "ls")]
    List {
        /// Emit stable, machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Change where one workspace runs (experimental).
    Assign(AssignArgs),
    /// Prepare this Linux worker and optionally register it on a home.
    Setup(SetupArgs),
    /// Unregister an unused worker from one explicit home.
    #[command(visible_alias = "rm")]
    Remove {
        /// Worker name on the chosen home.
        worker: String,
    },
}

#[derive(Debug, Args)]
#[command(
    override_usage = "coco worker assign [OPTIONS] <WORKSPACE> <WORKER|--on-home|--here>",
    group(ArgGroup::new("destination").required(true).args(["worker", "on_home", "here"]))
)]
pub(super) struct AssignArgs {
    /// Workspace name or exact ID.
    pub(super) workspace: String,
    /// Worker configured on the workspace's home.
    worker: Option<String>,
    /// Run on the workspace's home (the default for unassigned workspaces).
    #[arg(long)]
    on_home: bool,
    /// Run on this machine, using its existing worker setup.
    #[arg(long)]
    pub(super) here: bool,
    /// Resolve one workspace across this home's repositories.
    #[arg(long, short = 'g')]
    pub(super) global: bool,
    /// Review the assignment without changing it.
    #[arg(long, conflicts_with = "yes")]
    dry_run: bool,
    /// Confirm the change without prompting.
    #[arg(long, short = 'y')]
    yes: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AssignmentOptions {
    destination: WorkerDestination,
    dry_run: bool,
    yes: bool,
}

impl AssignArgs {
    pub(super) async fn options(&self, client_is_home: bool) -> Result<AssignmentOptions> {
        let destination = if self.on_home || (self.here && client_is_home) {
            WorkerDestination::Home
        } else if self.here {
            WorkerDestination::Installation {
                id: local_worker_installation().await?,
            }
        } else {
            WorkerDestination::Worker {
                name: self
                    .worker
                    .clone()
                    .context("choose a worker, --on-home, or --here")?,
            }
        };
        Ok(AssignmentOptions {
            destination,
            dry_run: self.dry_run,
            yes: self.yes,
        })
    }
}

#[cfg(target_os = "linux")]
pub(super) async fn local_worker_installation() -> Result<uuid::Uuid> {
    worker_identity(
        "identity",
        "could not read this machine's worker; run coco worker setup, or use a matching cocod and the existing private COCO_WORKER_STATE_DIR for this account",
    ).await
}

async fn worker_identity(mode: &str, failure: &str) -> Result<uuid::Uuid> {
    let mut command = tokio::process::Command::new("cocod");
    command.args(["--worker-mode", mode]);
    let output =
        crate::diagnostics::capture_command_with_limit(command, Duration::from_secs(4), 128)
            .await
            .map_err(|_| anyhow::anyhow!("{failure}"))?;
    uuid::Uuid::parse_str(output.trim())
        .ok()
        .filter(|id| !id.is_nil())
        .context("cocod returned an invalid local worker identity")
}

#[cfg(not(target_os = "linux"))]
pub(super) async fn local_worker_installation() -> Result<uuid::Uuid> {
    anyhow::bail!("--here for a remote home requires a configured Linux worker on this machine")
}

pub(super) async fn resolve_caller_worker(
    paths: &CocoPaths,
    installation_id: uuid::Uuid,
) -> Result<crate::domain::remote_worker::Installation> {
    let client = RpcClient::new(paths.socket_path.clone());
    let worker = timeout(
        Duration::from_secs(3),
        client.request(WorkerResolveParams { installation_id }),
    )
    .await
    .context("timed out checking this machine's worker on the workspace home")??;
    ensure!(
        worker.id == installation_id && !worker.name.is_empty(),
        "the workspace home returned a different worker installation"
    );
    Ok(worker)
}

pub(super) async fn list(json: bool, paths: &CocoPaths) -> Result<()> {
    let client = RpcClient::new(paths.socket_path.clone());
    let workers = timeout(Duration::from_secs(3), client.request(WorkerListParams {}))
        .await
        .context("timed out reading the worker inventory")?
        .context("could not read the worker inventory from the running cocod")?;
    if json {
        return print_json(versioned_array("workers", serde_json::to_value(&workers)?));
    }
    let width = workers
        .iter()
        .map(|worker| worker.name.len())
        .max()
        .unwrap_or(0)
        .max(6);
    println!("{:width$}  TYPE", "WORKER");
    for worker in workers {
        let kind = match worker.kind {
            WorkerKind::Local => "Home (default)",
            WorkerKind::Ssh => "SSH",
        };
        println!("{:width$}  {kind}", worker.name);
    }
    Ok(())
}

pub(super) async fn remove(worker: String, paths: &CocoPaths) -> Result<()> {
    let client = RpcClient::new(paths.socket_path.clone());
    let result = timeout(
        Duration::from_secs(10),
        client.request(WorkerRemoveParams {
            worker: worker.clone(),
        }),
    )
    .await
    .context("home did not confirm removal; check worker list on the same home")??;
    if result.still_configured {
        println!("Removed registration for {worker}; the workers.toml entry is still configured");
    } else {
        println!("Removed worker {worker}");
    }
    Ok(())
}

pub(super) async fn assign(
    args: AssignArgs,
    paths: &CocoPaths,
    scope: RepositoryScope,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    let options = args.options(true).await?;
    review_assignment(
        WorkerAssignTarget::Scoped {
            scope,
            workspace: args.workspace,
        },
        options,
        None,
        paths,
        interaction,
    )
    .await
}

pub(super) async fn review_assignment(
    mut selection: WorkerAssignTarget,
    options: AssignmentOptions,
    location: Option<&str>,
    paths: &CocoPaths,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    let AssignmentOptions {
        destination,
        dry_run,
        yes,
    } = options;
    ensure!(
        dry_run || yes || interaction.is_interactive(),
        "worker assign requires --yes without interactive input; use --dry-run to review the change"
    );
    let client = RpcClient::new(paths.socket_path.clone());
    let preview = client
        .request(WorkerAssignParams {
            target: selection.clone(),
            destination: destination.clone(),
            reviewed: None,
        })
        .await?;
    let name = safe_line(&preview.workspace_name);
    let label = location.map_or_else(
        || name.clone(),
        |location| format!("{name} · {}", safe_line(location)),
    );
    let previous = preview
        .previous_worker
        .as_deref()
        .unwrap_or("workspace home");
    let target = preview.worker.as_deref().unwrap_or("workspace home");
    if !preview.changes {
        println!("{label} already assigned to {target}");
        return Ok(());
    }
    if preview.previous_worker.is_none() && preview.worker.is_none() {
        println!("{label}: resolve the pending stop and keep execution on the workspace home");
    } else {
        println!("{label}: {previous} → {target}");
    }
    println!("The worktree and conversation stay on the workspace's home.");
    if preview.stops_runtime {
        println!("The previous runtime must stop before the change is saved.");
    }
    if dry_run || (!yes && !interaction.confirm("Change execution worker?")?) {
        return Ok(());
    }
    if preview.has_conversation {
        println!("Waiting for Codex to release the conversation can take about a minute.");
    }
    if let WorkerAssignTarget::Scoped { workspace, .. } = &mut selection {
        workspace.clone_from(&preview.review.workspace_id);
    }
    client
        .request(WorkerAssignParams {
            target: selection,
            destination,
            reviewed: Some(preview.review),
        })
        .await?;
    println!("{name} will run on {target}");
    Ok(())
}

pub(super) async fn doctor(paths: &CocoPaths, name: &str, json: bool) -> Result<()> {
    let client = RpcClient::new(paths.socket_path.clone());
    let report = timeout(
        Duration::from_secs(9),
        client.request(WorkerDoctorParams {
            worker: name.to_owned(),
        }),
    )
    .await
    .context("timed out waiting for the worker check")??;
    if json {
        print_json(versioned(serde_json::to_value(&report)?))?;
    } else {
        println!("Worker {}", report.worker.name);
        print!("{}", super::doctor::render_checks(&report.checks));
    }
    if report
        .checks
        .iter()
        .any(|check| check.status == DiagnosticStatus::Error)
    {
        return Err(super::doctor::ReportFailed.into());
    }
    Ok(())
}
