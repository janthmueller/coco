//! Discover or explicitly scope a home. It owns its local daemon connection,
//! repository resolution, and native TUI.

use std::ffi::OsString;
use std::io::{self, IsTerminal as _};
use std::process::{ExitCode, Stdio};

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::process::Command as Process;
use uuid::Uuid;

use super::workers::WorkerCommand;
use super::{
    Cli,
    args::{Command, RepoCommand},
    commands,
};

mod config;
mod create;
mod decide;
mod discovery;
mod labels;
mod lifecycle;
mod move_routes;
mod move_setup;
mod move_source;
pub(super) use move_routes::TransferHome;
mod onboarding;
mod read;
mod repo_import;
mod repositories;
mod scope;
mod send;
mod session;
mod status;
#[cfg(test)]
mod tests;
mod worker_assignment;
mod worker_registration;
mod workspace_doctor;

pub(super) const RECEIVE_COMMAND: &str = "__home-command-v1";
pub(super) use decide::{DECISION_LOOKUP_COMMAND, receive_lookup as receive_decision_lookup};
pub(super) use discovery::{JUMP_COMMAND, receive as receive_jump};
pub(super) use onboarding::{
    HOME_PROBE_COMMAND, HomeCommand, receive as receive_home_probe, run as run_onboarding,
};
pub(super) use send::{SEND_COMMAND, receive as receive_send};
pub(super) use status::{DETAIL_COMMAND, receive_detail};
pub(super) use status::{FOLLOW_COMMAND, receive_follow};
pub(super) use status::{STATUS_COMMAND, receive as receive_status};
pub(super) use worker_assignment::{WORKER_ASSIGN_COMMAND, receive as receive_worker_assignment};
pub(super) use worker_registration::{
    WORKER_REGISTER_COMMAND, WORKER_REMOVE_COMMAND, receive as receive_worker_registration,
    receive_remove as receive_worker_removal,
};
const MAX_REQUEST_BYTES: usize = 32 * 1024;
const MAX_ARGUMENTS: usize = 128;

#[derive(Deserialize)]
#[serde(untagged)]
enum HomeCommandFrame {
    Arguments(Vec<String>),
    CreateHere(CreateHereFrame),
    Lifecycle(lifecycle::Frame),
    WorkspaceDoctor(crate::protocol::WorkspaceDoctorParams),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateHereFrame {
    arguments: Vec<String>,
    caller_worker: Uuid,
}

pub(super) struct Destination {
    name: String,
    address: config::SshHome,
}

enum Home {
    Local,
    Remote(Destination),
}

impl Home {
    fn name(&self) -> &str {
        match self {
            Self::Local => "local",
            Self::Remote(target) => &target.name,
        }
    }
}

pub(super) fn validate_move_home_name(name: &str) -> Result<()> {
    config::validate_remote_name(name)
}

pub(super) async fn route(cli: &Cli, argv: &[OsString]) -> Result<Option<ExitCode>> {
    if let Command::Doctor {
        workspace: Some(workspace),
        json,
        ..
    } = &cli.command
    {
        return workspace_doctor::run(cli, workspace, *json).await.map(Some);
    }
    if matches!(cli.command, Command::Home { .. }) {
        ensure!(
            cli.home.is_none(),
            "home commands configure this client; omit --home"
        );
        return Ok(None);
    }
    if let Command::Move(args) = &cli.command {
        return move_source::route(cli, args).await;
    }
    if let Command::Repo {
        command:
            command @ (RepoCommand::Import(_)
            | RepoCommand::Clone { .. }
            | RepoCommand::ReceiveImport { .. }),
    } = &cli.command
    {
        repo_import::route(cli, command).await?;
        return Ok(Some(ExitCode::SUCCESS));
    }
    if cli.home.as_deref() == Some("local") {
        return Ok(None);
    }
    if let Command::Worker {
        command: WorkerCommand::Setup(args),
    } = &cli.command
    {
        return worker_registration::run(cli, args).await;
    }
    if let Command::Worker {
        command: WorkerCommand::Remove { worker },
    } = &cli.command
    {
        return worker_registration::remove(cli, worker).await.map(Some);
    }
    // Local helpers and the Move receiver do not run on a remote home.
    if matches!(
        cli.command,
        Command::Shell { .. } | Command::Mcp { .. } | Command::MovePeer { .. }
    ) {
        ensure!(
            cli.home.is_none(),
            "this command requires a local CoCo instance"
        );
        return Ok(None);
    }

    let config = config::load()?;
    if let Some(name) = cli.home.as_deref() {
        let home = config.destination(name)?;
        if let Some(action) = lifecycle::Action::from_command(&cli.command) {
            return action.run(cli, argv, &[Home::Remote(home)]).await.map(Some);
        }
        if let Command::Worker {
            command: WorkerCommand::Assign(args),
        } = &cli.command
            && args.here
        {
            return worker_assignment::run_scoped(cli, args, &home)
                .await
                .map(Some);
        }
        return run(&home, cli, argv).await.map(Some);
    }
    let targets = config.inventory_homes();
    if targets.is_empty() {
        return Ok(None);
    }
    ensure!(
        !matches!(
            cli.command,
            Command::Send {
                operation_id: Some(_),
                ..
            }
        ),
        "with configured homes, use --home NAME (or --home local) when supplying --operation-id"
    );
    // An unqualified repository path remains local. Never guess that the
    // same path on a different machine is the user's checkout.
    if cli.scope_path.is_some() {
        return Ok(None);
    }
    route_inventory(cli, argv, &targets).await
}

async fn route_inventory(
    cli: &Cli,
    argv: &[OsString],
    targets: &[Home],
) -> Result<Option<ExitCode>> {
    if let Some(action) = lifecycle::Action::from_command(&cli.command) {
        return action.run(cli, argv, targets).await.map(Some);
    }
    match &cli.command {
        Command::Jump(args) => discovery::jump(cli, args, targets).await.map(Some),
        Command::Status(args) => status::run(cli, args, targets).await.map(Some),
        Command::Send { .. } => send::run(cli, targets).await.map(Some),
        Command::Create(_) => create::run(cli, argv, targets).await.map(Some),
        Command::Repo {
            command: RepoCommand::List { json },
        } => repositories::list(cli, *json, targets).await.map(Some),
        Command::Decide { .. } => decide::run(cli, argv, targets).await.map(Some),
        Command::Worker {
            command: super::workers::WorkerCommand::Assign(args),
        } => worker_assignment::run(cli, args, targets).await.map(Some),
        _ => Ok(None),
    }
}

async fn run(target: &Destination, cli: &Cli, argv: &[OsString]) -> Result<ExitCode> {
    scope::validate(cli)?;
    let terminal = scope::terminal(&cli.command, has_terminal())?;
    let request = if matches!(&cli.command, Command::Create(args) if args.here) {
        encode_frame(&CreateHereFrame {
            arguments: command_arguments(argv)?,
            caller_worker: super::workers::local_worker_installation().await?,
        })?
    } else if let Command::Status(args) = &cli.command
        && args.runtime
        && !onboarding::supports_runtime_status(target).await
    {
        if !args.json {
            eprintln!(
                "Runtime details unavailable on '{}'; requesting ordinary status.",
                target.name
            );
        }
        encode_frame(&status_without_runtime(argv)?)?
    } else {
        encode(argv)?
    };
    run_remote(target, RECEIVE_COMMAND, &request, terminal).await
}

fn status_without_runtime(argv: &[OsString]) -> Result<Vec<String>> {
    let mut args = command_arguments(argv)?;
    let option = args
        .iter()
        .take_while(|arg| arg.as_str() != "--")
        .position(|arg| arg == "--runtime")
        .context("could not locate the runtime status option")?;
    args.remove(option);
    Ok(args)
}

fn has_terminal() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal() && io::stderr().is_terminal()
}

fn remote_command(
    target: &Destination,
    mode: &str,
    request: &str,
    terminal: bool,
) -> Result<Process> {
    let binary = shlex::try_quote(target.address.coco.as_deref().unwrap_or("coco"))?;
    let command = format!("exec {binary} {mode} {request}");
    Ok(crate::ssh::with_terminal(
        &target.address.ssh,
        &command,
        terminal,
    ))
}

async fn run_remote(
    target: &Destination,
    mode: &str,
    request: &str,
    terminal: bool,
) -> Result<ExitCode> {
    let status = remote_command(target, mode, request, terminal)?
        .stdin(if terminal {
            Stdio::inherit()
        } else {
            Stdio::null()
        })
        .kill_on_drop(true)
        .status()
        .await
        .with_context(|| {
            format!(
                "could not start OpenSSH for workspace home '{}'",
                target.name
            )
        })?;
    match status.code() {
        Some(255) => bail!(
            "SSH connection to workspace home '{}' failed or was lost; CoCo did not retry the command",
            target.name
        ),
        Some(code) => Ok(ExitCode::from(u8::try_from(code).unwrap_or(1))),
        None => Ok(ExitCode::FAILURE),
    }
}

pub(super) async fn receive(argv: &[OsString]) -> Result<()> {
    let [request] = argv else {
        bail!("expected one CoCo home command");
    };
    let (arguments, caller_worker) =
        match decode(request.to_str().context("invalid CoCo home command")?)? {
            HomeCommandFrame::Arguments(arguments) => (arguments, None),
            HomeCommandFrame::CreateHere(frame) => (frame.arguments, Some(frame.caller_worker)),
            HomeCommandFrame::Lifecycle(frame) => return lifecycle::receive(frame).await,
            HomeCommandFrame::WorkspaceDoctor(params) => {
                return workspace_doctor::receive(params).await;
            }
        };
    let mut cli = parse_command(&arguments)?;
    ensure!(
        !matches!(&cli.command, Command::Worker { command: WorkerCommand::Assign(args) } if args.here)
            && matches!(&cli.command, Command::Create(args) if args.here)
                == caller_worker.is_some(),
        "--here must be resolved on the original client; use matching CoCo builds"
    );
    scope::validate(&cli)?;
    scope::apply(&mut cli);
    commands::run_at_home(cli, caller_worker).await
}

fn parse_command(arguments: &[String]) -> Result<Cli> {
    // Do not print the nested argv or its parse error; it can contain a prompt.
    Cli::try_parse_from(std::iter::once("coco").chain(arguments.iter().map(String::as_str)))
        .map_err(|_| anyhow::anyhow!("invalid CoCo home command; use matching CoCo builds"))
}

fn encode(argv: &[OsString]) -> Result<String> {
    encode_frame(&command_arguments(argv)?)
}

fn command_arguments(argv: &[OsString]) -> Result<Vec<String>> {
    ensure!(
        argv.len() <= MAX_ARGUMENTS,
        "too many CoCo home command arguments"
    );
    let mut size = 0;
    let mut words = Vec::with_capacity(argv.len());
    for argument in argv {
        let argument = argument
            .to_str()
            .context("home commands require UTF-8 arguments")?;
        size += argument.len();
        ensure!(
            size <= MAX_REQUEST_BYTES,
            "CoCo home command exceeds 32 KiB"
        );
        words.push(argument.to_owned());
    }
    Ok(words)
}

fn encode_frame(value: &impl Serialize) -> Result<String> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(
        bytes.len() <= MAX_REQUEST_BYTES,
        "CoCo home command exceeds 32 KiB"
    );
    // SSH interprets a command string. Restrict the request to an alphabet
    // with no shell syntax; neither paths nor prompts are shell input.
    Ok(hex::encode(bytes))
}

fn decode(request: &str) -> Result<HomeCommandFrame> {
    let frame = decode_frame(request)?;
    let arguments = match &frame {
        HomeCommandFrame::Arguments(arguments) => arguments,
        HomeCommandFrame::CreateHere(frame) => {
            ensure!(
                !frame.caller_worker.is_nil(),
                "invalid caller worker installation"
            );
            &frame.arguments
        }
        HomeCommandFrame::Lifecycle(frame) => &frame.arguments,
        HomeCommandFrame::WorkspaceDoctor(_) => return Ok(frame),
    };
    ensure!(
        !arguments.is_empty()
            && arguments.len() <= MAX_ARGUMENTS
            && arguments.iter().all(|arg| !arg.contains('\0')),
        "invalid CoCo home command arguments"
    );
    Ok(frame)
}

fn decode_frame<T: DeserializeOwned>(request: &str) -> Result<T> {
    ensure!(
        request.len() <= 2 * MAX_REQUEST_BYTES,
        "CoCo home command exceeds 32 KiB"
    );
    let bytes = hex::decode(request).map_err(|_| anyhow::anyhow!("invalid CoCo home command"))?;
    serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid CoCo home command"))
}
