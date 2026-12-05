//! Read-only discovery followed by the ordinary assignment review on one home.

use std::ffi::OsString;
use std::process::ExitCode;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::cli::prompt::{Interaction, TerminalInteraction};
use crate::cli::workers::{self, AssignArgs, AssignmentOptions};
use crate::paths::CocoPaths;
use crate::protocol::{HomeWorkspaceSelection, RepositoryScope, WorkerAssignTarget};

use super::{
    Cli, Destination, Home, commands, decode_frame, discovery, encode_frame, run_remote, scope,
};

pub(in crate::cli) const WORKER_ASSIGN_COMMAND: &str = "__home-worker-assign-v1";

#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Request {
    Discovered {
        selection: HomeWorkspaceSelection,
        options: AssignmentOptions,
        location: String,
        no_input: bool,
    },
    Scoped {
        scope: RepositoryScope,
        workspace: String,
        options: AssignmentOptions,
        location: String,
        no_input: bool,
    },
}

pub(super) async fn run(cli: &Cli, args: &AssignArgs, homes: &[Home]) -> Result<ExitCode> {
    scope::validate(cli)?;
    commands::reject_all_repos_for_reference(cli.requests_all_repositories(), "worker assign")?;
    let mut interaction = TerminalInteraction::detect(cli.no_input);
    let mut inventory = discovery::lookup_named(homes, &args.workspace).await?;
    let selected = inventory.select_assignment(&args.workspace, &mut interaction)?;
    let request = Request::Discovered {
        selection: selected.selection(),
        options: args.options(matches!(selected.home, Home::Local)).await?,
        location: selected.location(),
        no_input: cli.no_input,
    };
    match selected.home {
        Home::Local => {
            review(request, &mut interaction).await?;
            Ok(ExitCode::SUCCESS)
        }
        Home::Remote(home) => {
            run_remote(
                home,
                WORKER_ASSIGN_COMMAND,
                &encode_frame(&request)?,
                interaction.is_interactive(),
            )
            .await
        }
    }
}

/// An explicit remote home still needs the caller's identity, not the
/// identity of the SSH command receiver. Preserve absolute path scope.
pub(super) async fn run_scoped(
    cli: &Cli,
    args: &AssignArgs,
    home: &Destination,
) -> Result<ExitCode> {
    scope::validate(cli)?;
    commands::reject_all_repos_for_reference(cli.requests_all_repositories(), "worker assign")?;
    let interaction = TerminalInteraction::detect(cli.no_input);
    let request = Request::Scoped {
        scope: cli.scope_path.clone().map_or(
            RepositoryScope::AllRepositories,
            RepositoryScope::repository,
        ),
        workspace: args.workspace.clone(),
        options: args.options(false).await?,
        location: cli.scope_path.as_ref().map_or_else(
            || home.name.clone(),
            |path| format!("{} · {}", home.name, path.display()),
        ),
        no_input: cli.no_input,
    };
    run_remote(
        home,
        WORKER_ASSIGN_COMMAND,
        &encode_frame(&request)?,
        interaction.is_interactive(),
    )
    .await
}

pub(in crate::cli) async fn receive(argv: &[OsString]) -> Result<()> {
    let [frame] = argv else {
        bail!("expected one workspace home worker assignment request");
    };
    let request: Request = decode_frame(
        frame
            .to_str()
            .context("invalid workspace home worker assignment request")?,
    )?;
    let no_input = match &request {
        Request::Discovered { no_input, .. } | Request::Scoped { no_input, .. } => *no_input,
    };
    let mut interaction = TerminalInteraction::detect(no_input);
    review(request, &mut interaction).await
}

async fn review(request: Request, interaction: &mut dyn Interaction) -> Result<()> {
    let (target, options, location) = match request {
        Request::Discovered {
            selection,
            options,
            location,
            ..
        } => (
            WorkerAssignTarget::Selected { selection },
            options,
            location,
        ),
        Request::Scoped {
            scope,
            workspace,
            options,
            location,
            ..
        } => {
            ensure!(
                !matches!(&scope, RepositoryScope::Repository { path } if !path.is_absolute()),
                "use an absolute repository path on the workspace home"
            );
            (
                WorkerAssignTarget::Scoped { scope, workspace },
                options,
                location,
            )
        }
    };
    workers::review_assignment(
        target,
        options,
        Some(&location),
        &CocoPaths::from_env()?,
        interaction,
    )
    .await
}
