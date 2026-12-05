//! Select a source before invoking either the local move or the restricted
//! remote source. Discovery conveys no transfer permissions.

use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context, Result, ensure};

use crate::cli::args::WorkspaceSort;
use crate::cli::move_workspace::{self, MoveArgs};
use crate::cli::prompt::{Interaction, TerminalInteraction};
use crate::paths::CocoPaths;
use crate::protocol::{RepositoryResolveParams, RepositoryScope};
use crate::rpc::RpcClient;

use super::{Cli, Destination, Home, config, discovery, onboarding};

pub(super) async fn route(cli: &Cli, args: &MoveArgs) -> Result<Option<ExitCode>> {
    ensure!(
        !cli.requests_all_repositories() && !cli.requests_global_search(),
        "coco move requires one source repository; omit -a and -g"
    );
    let mut interaction = TerminalInteraction::detect(cli.no_input);
    let reference = args.workspace.as_deref();
    if !interaction.is_interactive() {
        args.reference()?;
    }

    if let Some(name) = cli.home.as_deref().filter(|name| *name != "local") {
        let target = args.named_remote_destination()?;
        ensure!(name != target, "source and destination are the same home");
        let repository = cli.scope_path.as_deref();
        if let Some(repository) = repository {
            ensure!(
                repository.is_absolute(),
                "use an absolute repository path on the source home"
            );
        }
        let config = config::load()?;
        let source = config.destination(name)?;
        if let Some(reference) = reference {
            return remote(
                &config,
                &source,
                args,
                repository,
                reference,
                &mut interaction,
            )
            .await
            .map(Some);
        }
        return discover(
            &config,
            args,
            &[Home::Remote(source)],
            repository,
            &mut interaction,
        )
        .await
        .map(Some);
    }

    let local_only = cli.home.is_some() || cli.scope_path.is_some() || args.uses_direct_ssh();
    if !args.starts_new_transfer() || (local_only && reference.is_some()) {
        // Do not read the Home catalog before a local recovery or cancellation.
        // A direct SSH alias always means a transfer from this machine.
        return Ok(None);
    }
    let config = if local_only {
        config::Config::default()
    } else {
        config::load()?
    };
    let mut homes = config.inventory_homes();
    if homes.is_empty() {
        if reference.is_some() {
            return Ok(None);
        }
        homes.push(Home::Local);
    }
    let repository = if let Some(path) = &cli.scope_path {
        let client = RpcClient::new(CocoPaths::from_env()?.socket_path);
        let repository = client
            .request(RepositoryResolveParams {
                path: std::path::absolute(path)?,
            })
            .await?;
        Some(repository.root_path)
    } else {
        None
    };
    discover(
        &config,
        args,
        &homes,
        repository.as_deref(),
        &mut interaction,
    )
    .await
    .map(Some)
}

async fn discover(
    config: &config::Config,
    args: &MoveArgs,
    homes: &[Home],
    repository: Option<&Path>,
    interaction: &mut dyn Interaction,
) -> Result<ExitCode> {
    let reference = args.workspace.as_deref();
    let mut inventory = discovery::lookup_open(homes, reference, WorkspaceSort::Recent).await?;
    if let Some(repository) = repository {
        inventory
            .located
            .retain(|item| item.candidate.repository_path == repository);
    }
    let selected = inventory.select_move(reference, interaction)?;
    let repository = &selected.candidate.repository_path;
    let args = args.with_workspace(selected.candidate.workspace_id);
    match selected.home {
        Home::Local => {
            move_workspace::run(
                &args,
                &CocoPaths::from_env()?,
                RepositoryScope::repository(repository),
                interaction,
            )
            .await?;
            Ok(ExitCode::SUCCESS)
        }
        Home::Remote(source) => {
            remote(
                config,
                source,
                &args,
                Some(repository),
                &selected.candidate.name,
                interaction,
            )
            .await
        }
    }
}

async fn remote(
    config: &config::Config,
    source: &Destination,
    args: &MoveArgs,
    repository: Option<&Path>,
    display_name: &str,
    interaction: &mut dyn Interaction,
) -> Result<ExitCode> {
    let name = &source.name;
    let destination = args.named_remote_destination()?;
    ensure!(
        name != destination,
        "source and destination are the same home"
    );
    let alias = source.address.move_source_ssh.as_deref().with_context(|| {
        format!("home '{name}' has no move source SSH alias; run `coco home move-setup --from {name}` on this client")
    })?;
    let source_id = onboarding::move_authority_id(source).await?;
    if !args.starts_new_transfer() {
        // Recovery is scoped to this source and never probes the target here.
        return move_workspace::invoke_remote_source(
            alias, args, repository, source_id, None, None,
        )
        .await;
    }
    let target = config.destination(destination)?;
    let target_id = onboarding::move_authority_id(&target).await?;
    ensure!(
        target_id != source_id,
        "source and destination are the same home"
    );
    let selected =
        move_workspace::remote_move_targets(alias, args, repository, source_id, target_id).await?;
    let (args, display, source_path, pin) = if let Some(selected) = selected {
        let pin = move_workspace::choose_repository(
            selected.repositories,
            args.to_repo.as_deref(),
            &mut Some(interaction),
        )?;
        (
            args.with_workspace(selected.workspace),
            selected.name,
            Some(selected.source_repository),
            Some(pin),
        )
    } else {
        ensure!(
            args.to_repo.is_none(),
            "--to-repo requires a repo-specific Move route on the source home"
        );
        (
            args.clone(),
            display_name.to_owned(),
            repository.map(Path::to_owned),
            None,
        )
    };
    if !move_workspace::confirm_start(
        &args,
        interaction,
        &display,
        name,
        source_path.as_deref(),
        pin.as_ref(),
    )? {
        return Ok(ExitCode::SUCCESS);
    }
    eprintln!("Source home: {name}");
    move_workspace::invoke_remote_source(alias, &args, repository, source_id, Some(target_id), pin)
        .await
}
