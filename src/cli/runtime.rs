//! Explicit recovery of the reviewed worker attempt or source Home runtime.

use anyhow::{Context, Result, bail};
use clap::Subcommand;

use super::lifecycle::Client;
use super::prompt::Interaction;
use crate::domain::remote_worker::Stage;
use crate::paths::CocoPaths;
use crate::protocol::{RepositoryScope, RuntimeStopParams, RuntimeStopState, RuntimeStopTarget};

#[derive(Debug, Subcommand)]
pub(super) enum RuntimeCommand {
    /// Stop a lost worker runtime or recover the source stop of a move.
    Stop {
        workspace: String,
        /// Resolve this single workspace across registered repositories.
        #[arg(long, short = 'g')]
        global: bool,
        /// Review the target without requesting a stop.
        #[arg(long)]
        dry_run: bool,
        /// Confirm the stop without an interactive question.
        #[arg(long, conflicts_with = "dry_run")]
        yes: bool,
    },
}

impl RuntimeCommand {
    pub(super) fn global(&self) -> bool {
        let Self::Stop { global, .. } = self;
        *global
    }
}

pub(super) async fn run(
    command: RuntimeCommand,
    paths: &CocoPaths,
    scope: RepositoryScope,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    let RuntimeCommand::Stop {
        workspace,
        dry_run,
        yes,
        ..
    } = command;
    stop_target(
        Client::new(paths, None),
        scope,
        workspace,
        dry_run,
        yes,
        interaction,
    )
    .await
}

pub(super) async fn stop_target(
    client: Client,
    scope: RepositoryScope,
    workspace: String,
    dry_run: bool,
    yes: bool,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    if !dry_run && !yes && !interaction.is_interactive() {
        bail!(
            "runtime stop requires --yes without interactive input; use --dry-run to review the target"
        );
    }
    let preview = client
        .request(RuntimeStopParams {
            scope: scope.clone(),
            workspace,
            expected: None,
        })
        .await?;
    let (workspace_id, target, not_dispatched, confirm, transfer) = match &preview.target {
        RuntimeStopTarget::Worker {
            workspace_id,
            generation,
            stage,
            ..
        } => {
            let worker = preview
                .worker
                .as_deref()
                .context("cocod did not identify the worker")?;
            (
                workspace_id,
                format!(
                    "{} on {worker} (generation {generation})",
                    preview.workspace_name
                ),
                *stage == Stage::Planned,
                stage.requires_stop(),
                None,
            )
        }
        RuntimeStopTarget::HomeMove {
            workspace_id,
            transfer_id,
            ..
        } => (
            workspace_id,
            format!(
                "{} on its home (move {transfer_id})",
                preview.workspace_name
            ),
            false,
            true,
            Some(*transfer_id),
        ),
    };
    if dry_run {
        if not_dispatched {
            println!("No start dispatched for {target}");
        } else {
            println!(
                "Stop runtime for {target}\nKeeps the worktree and conversation; background commands may end"
            );
        }
        return Ok(());
    }
    if confirm
        && !yes
        && !interaction.confirm(&format!(
            "Stop runtime for {target}? Background commands may end"
        ))?
    {
        return Ok(());
    }
    let result = client
        .request(RuntimeStopParams {
            scope,
            workspace: workspace_id.clone(),
            expected: Some(preview.target),
        })
        .await?;
    match result.state {
        RuntimeStopState::NotDispatched => println!("No start dispatched for {target}"),
        RuntimeStopState::Stopped => {
            println!("Stopped runtime for {target}");
            if let Some(id) = transfer {
                println!("Retry the original move with --transfer-id {id}.");
            }
        }
        RuntimeStopState::StoppedCleanupPending => bail!(
            "Runtime stopped for {target}, but Codex terminal cleanup is unconfirmed; retry runtime stop"
        ),
        RuntimeStopState::Preview => bail!("cocod did not confirm the runtime stop"),
    }
    Ok(())
}
