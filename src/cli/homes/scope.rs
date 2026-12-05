use anyhow::{Result, bail, ensure};

use crate::cli::args::{Cli, Command, LimitsCommand, ModelCommand, RepoCommand};
use crate::cli::commands;
use crate::cli::workers::WorkerCommand;

pub(super) fn validate(cli: &Cli) -> Result<()> {
    validate_common(cli)?;
    match &cli.command {
        Command::Repo {
            command: RepoCommand::Add { path },
        } => {
            ensure!(
                path.is_absolute(),
                "repo add on a workspace home needs an absolute path"
            );
        }
        Command::Repo {
            command: RepoCommand::Remove { path },
        } => {
            ensure!(
                path.is_absolute(),
                "repo remove on a workspace home needs an absolute path"
            );
        }
        Command::Create(_) => {
            ensure!(
                !cli.requests_all_repositories() && !cli.requests_global_search(),
                "coco create requires one repository; omit --all-repos and --global"
            );
        }
        Command::Decide { .. } => commands::reject_top_level_scope(
            cli.scope_path.is_some()
                || cli.requests_all_repositories()
                || cli.requests_global_search(),
            "decide",
        )?,
        Command::Worker {
            command: WorkerCommand::Setup(_),
        } => bail!("worker setup must run on the worker itself"),
        Command::Worker {
            command: WorkerCommand::Remove { .. },
        } => bail!("worker remove requires a dedicated home request"),
        Command::Send { .. }
        | Command::Jump(_)
        | Command::List { .. }
        | Command::Status(_)
        | Command::Limits { .. }
        | Command::Repo {
            command: RepoCommand::List { .. },
        }
        | Command::Worker { .. }
        | Command::Doctor { .. }
        | Command::Model { .. } => {}
        _ => bail!("this command is not available through a workspace home yet; use --home local"),
    }
    Ok(())
}

pub(super) fn validate_common(cli: &Cli) -> Result<()> {
    commands::validate_interaction_mode(cli)?;
    commands::validate_scope_selection(
        cli.scope_path.is_some(),
        cli.requests_all_repositories(),
        cli.requests_global_search(),
    )?;
    if let Some(path) = &cli.scope_path {
        ensure!(
            path.is_absolute(),
            "use an absolute repository path on the workspace home"
        );
    }
    Ok(())
}

pub(super) fn apply(cli: &mut Cli) {
    // The transport never infers a repository from the login shell's cwd.
    if cli.scope_path.is_some() || cli.requests_all_repositories() || cli.requests_global_search() {
        return;
    }
    match &cli.command {
        Command::Status(args) if args.workspace.is_none() => cli.all_repos = true,
        Command::List { .. } => cli.all_repos = true,
        Command::Status(_)
        | Command::Jump(_)
        | Command::Send { .. }
        | Command::Limits { .. }
        | Command::Worker {
            command: WorkerCommand::Assign(_),
        } => cli.global = true,
        _ => {}
    }
}

pub(super) fn terminal(command: &Command, available: bool) -> Result<bool> {
    let jumps = matches!(command, Command::Jump(_))
        || matches!(command, Command::Create(args) if args.jump);
    ensure!(
        !jumps || available,
        "jump through a workspace home requires a terminal"
    );
    let json = match command {
        Command::List { json, .. }
        | Command::Doctor { json, .. }
        | Command::Repo {
            command: RepoCommand::List { json },
        }
        | Command::Model {
            command: ModelCommand::List { json },
        }
        | Command::Worker {
            command: WorkerCommand::List { json },
        } => *json,
        Command::Status(args) => args.json,
        Command::Limits { command } => match command {
            LimitsCommand::Show(args) | LimitsCommand::Reset(args) => args.json,
            LimitsCommand::Set(args) => args.json,
        },
        _ => false,
    };
    Ok(available && !json)
}
