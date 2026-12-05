//! Prepare the original caller and register its exact installation on one home.

use std::ffi::OsString;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::time::timeout;

use crate::cli::prompt::{Choice, Interaction, TerminalInteraction};
use crate::cli::workers::{self, SetupArgs, prepare_setup};
use crate::paths::CocoPaths;
use crate::protocol::{WorkerRegisterParams, WorkerRemoveParams};
use crate::rpc::RpcClient;

use super::{Cli, Destination, Home, commands, config, decode_frame, encode_frame, run_remote};

pub(in crate::cli) const WORKER_REGISTER_COMMAND: &str = "__home-worker-register-v1";
pub(in crate::cli) const WORKER_REMOVE_COMMAND: &str = "__home-worker-remove-v1";

pub(super) async fn run(cli: &Cli, args: &SetupArgs) -> Result<Option<ExitCode>> {
    let mut interaction = TerminalInteraction::detect(cli.no_input);
    if cli.home.is_none()
        && (!cfg!(target_os = "linux") || !interaction.is_interactive() || !args.needs_input())
    {
        return Ok(None);
    }
    commands::validate_interaction_mode(cli)?;
    commands::reject_top_level_scope(
        cli.scope_path.is_some() || cli.requests_all_repositories() || cli.requests_global_search(),
        "worker setup",
    )?;
    let config = config::load()?;
    let home = match cli.home.as_deref() {
        Some(name) => Some(config.destination(name)?),
        None => pick_home(&config, &mut interaction)?,
    };
    let Some(home) = home else {
        return Ok(None);
    };
    let registration = prepare_setup(args, Some(&home.name), &mut interaction).await?;
    let exit = run_remote(
        &home,
        WORKER_REGISTER_COMMAND,
        &encode_frame(&registration)?,
        false,
    )
    .await?;
    if exit == ExitCode::SUCCESS {
        println!("Worker {} registered on {}", registration.name, home.name);
    }
    Ok(Some(exit))
}

fn pick_home(
    config: &config::Config,
    interaction: &mut dyn Interaction,
) -> Result<Option<Destination>> {
    let homes: Vec<_> = config
        .inventory_homes()
        .into_iter()
        .filter_map(|home| match home {
            Home::Local => None,
            Home::Remote(home) => Some(home),
        })
        .collect();
    if homes.is_empty() {
        return Ok(None);
    }
    let choices: Vec<_> =
        std::iter::once(Choice::new("Print TOML only", None).with_default_marker())
            .chain(homes.iter().map(|home| Choice::new(&home.name, None)))
            .collect();
    let selected = interaction.select("Worker destination", &choices)?;
    Ok(selected
        .checked_sub(1)
        .and_then(|index| homes.into_iter().nth(index)))
}

pub(in crate::cli) async fn receive(argv: &[OsString]) -> Result<()> {
    let [frame] = argv else {
        bail!("expected one workspace home worker registration request");
    };
    let params: WorkerRegisterParams = decode_frame(
        frame
            .to_str()
            .context("invalid workspace home worker registration request")?,
    )?;
    let paths = CocoPaths::from_env()?;
    let client = RpcClient::new(paths.socket_path);
    timeout(Duration::from_secs(10), client.request(params))
        .await
        .context("home did not confirm worker registration; retry the same setup to check it")??;
    Ok(())
}

pub(super) async fn remove(cli: &Cli, worker: &str) -> Result<ExitCode> {
    let name = cli
        .home
        .as_deref()
        .context("worker remove requires --home NAME (or --home local)")?;
    commands::reject_top_level_scope(
        cli.scope_path.is_some() || cli.requests_all_repositories() || cli.requests_global_search(),
        "worker remove",
    )?;
    let home = config::load()?.destination(name)?;
    let request = encode_frame(&WorkerRemoveParams {
        worker: worker.to_owned(),
    })?;
    run_remote(&home, WORKER_REMOVE_COMMAND, &request, false).await
}

pub(in crate::cli) async fn receive_remove(argv: &[OsString]) -> Result<()> {
    let [frame] = argv else {
        bail!("expected one workspace home worker removal request");
    };
    let params: WorkerRemoveParams = decode_frame(
        frame
            .to_str()
            .context("invalid workspace home worker removal request")?,
    )?;
    workers::remove(params.worker, &CocoPaths::from_env()?).await
}
