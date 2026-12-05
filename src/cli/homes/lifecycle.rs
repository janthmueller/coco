//! Select a Home once and run its ordinary checked lifecycle workflow.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::cli::args::WorkspaceSort;
use crate::cli::prompt::{Interaction, TerminalInteraction};
use crate::cli::runtime::RuntimeCommand;
use crate::protocol::{HomeCatalogView, HomeWorkspaceSelection};

use super::{
    Cli, Command, Home, RECEIVE_COMMAND, command_arguments, commands, discovery, encode_frame,
    parse_command, run_remote, scope,
};

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Frame {
    pub(super) arguments: Vec<String>,
    pub(super) selection: HomeWorkspaceSelection,
    pub(super) repository_path: PathBuf,
}

pub(super) struct Action<'a> {
    reference: Option<&'a str>,
    sort: WorkspaceSort,
    command: &'static str,
    title: &'static str,
    view: HomeCatalogView,
}

impl<'a> Action<'a> {
    pub(super) fn from_command(command: &'a Command) -> Option<Self> {
        let (reference, sort, command, title, view) = match command {
            Command::Close(args) => (
                args.workspace.as_deref(),
                args.sort,
                "close",
                "Close workspace",
                HomeCatalogView::Close,
            ),
            Command::Reopen(args) => (
                args.workspace.as_deref(),
                args.sort,
                "reopen",
                "Reopen workspace",
                HomeCatalogView::Reopen,
            ),
            Command::Delete(args) => (
                args.workspace.as_deref(),
                args.sort,
                "delete",
                "Delete workspace",
                HomeCatalogView::Delete,
            ),
            Command::Runtime {
                command: RuntimeCommand::Stop { workspace, .. },
            } => (
                Some(workspace.as_str()),
                WorkspaceSort::Name,
                "runtime stop",
                "Stop workspace runtime",
                HomeCatalogView::Status,
            ),
            _ => return None,
        };
        Some(Self {
            reference,
            sort,
            command,
            title,
            view,
        })
    }

    fn validate(&self, cli: &Cli) -> Result<()> {
        scope::validate_common(cli)?;
        commands::reject_all_repos_for_reference(cli.requests_all_repositories(), self.command)
    }

    pub(super) async fn run(
        self,
        cli: &Cli,
        argv: &[OsString],
        homes: &[Home],
    ) -> Result<ExitCode> {
        self.validate(cli)?;
        let mut interaction = TerminalInteraction::detect(cli.no_input);
        ensure!(
            self.reference.is_some() || interaction.is_interactive(),
            "workspace is required without interactive input; pass a name or workspace ID"
        );
        let mut inventory = discovery::lookup_lifecycle(
            homes,
            self.reference,
            self.view,
            self.sort,
            cli.scope_path.clone(),
        )
        .await?;
        let selected =
            inventory.select_lifecycle(self.reference, self.sort, &mut interaction, self.title)?;
        let frame = Frame {
            arguments: command_arguments(argv)?,
            selection: selected.selection(),
            repository_path: cli
                .scope_path
                .clone()
                .unwrap_or_else(|| selected.candidate.repository_path.clone()),
        };
        eprintln!("{}", selected.location());
        match selected.home {
            Home::Local => receive(frame).await.map(|()| ExitCode::SUCCESS),
            Home::Remote(home) => {
                let id = frame.selection.workspace_id;
                run_remote(
                    home,
                    RECEIVE_COMMAND,
                    &encode_frame(&frame)?,
                    interaction.is_interactive(),
                )
                .await
                .with_context(|| {
                    format!(
                        "Check `coco --home {} status {id} --json` for the selected workspace ID before trying again",
                        home.name
                    )
                })
            }
        }
    }
}

pub(super) async fn receive(frame: Frame) -> Result<()> {
    let cli = parse_command(&frame.arguments)?;
    let action = Action::from_command(&cli.command).context("expected a Home lifecycle command")?;
    action.validate(&cli)?;
    ensure!(
        frame.repository_path.is_absolute()
            && cli
                .scope_path
                .as_ref()
                .is_none_or(|path| path == &frame.repository_path)
            && !frame.selection.generation.is_empty()
            && frame.selection.generation.len() <= 64
            && !frame.selection.workspace_id.is_nil(),
        "invalid Home lifecycle selection"
    );
    if let Some(id) = action
        .reference
        .and_then(|reference| Uuid::try_parse(reference).ok())
    {
        ensure!(
            id == frame.selection.workspace_id,
            "the Home lifecycle workspace ID changed"
        );
    }
    commands::run_selected_lifecycle(cli, frame.repository_path, frame.selection).await
}
