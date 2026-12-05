use anyhow::{Context, Result, ensure};

use super::{Destination, Home, config, onboarding};
use crate::cli::prompt::{Choice, Interaction, TerminalInteraction};
use crate::cli::{Cli, args::RepoCommand, commands, repo_import};
use crate::repo_import::CloneSource;

pub(super) async fn route(cli: &Cli, command: &RepoCommand) -> Result<()> {
    commands::reject_top_level_scope(
        cli.scope_path.is_some() || cli.requests_all_repositories() || cli.requests_global_search(),
        if matches!(command, RepoCommand::Clone { .. }) {
            "repo clone"
        } else {
            "repo import"
        },
    )?;
    match command {
        RepoCommand::Import(args) => run_import(cli, args).await,
        RepoCommand::Clone { url } => run_clone(cli, url).await,
        RepoCommand::ReceiveImport {
            root,
            clone_origins,
        } => {
            ensure!(
                cli.home.is_none(),
                "the repository provisioning receiver is local to the home"
            );
            repo_import::receive(root, clone_origins).await
        }
        _ => unreachable!("ordinary repository commands do not use the import route"),
    }
}

async fn run_import(cli: &Cli, args: &repo_import::ImportArgs) -> Result<()> {
    let mut interaction = TerminalInteraction::detect(cli.no_input);
    ensure!(
        !(args.interactive && cli.no_input),
        "--interactive cannot be used with --no-input"
    );
    ensure!(
        !args.interactive || interaction.is_interactive(),
        "interactive repository import requires a terminal"
    );
    let preferred = args.carry()?;
    let config = config::load()?;
    let target = destinations(
        &config,
        cli.home.as_deref(),
        interaction.is_interactive(),
        "import",
    )?;
    let source = args.source_or_current();
    let guided = interaction.is_interactive() && (args.interactive || args.source.is_none());
    let checkout = if guided {
        Some(repo_import::choose_checkout(source.clone(), &mut interaction).await?)
    } else {
        None
    };
    let home = target.choose("Import to home", &mut interaction)?;
    let alias = home
        .address
        .repo_import_ssh
        .as_deref()
        .context("this home has no repository import SSH alias; configure repo_import_ssh")?;
    let reviewed = if let Some(checkout) = checkout {
        let carry = repo_import::choose_carry(&checkout.path, preferred, &mut interaction).await?;
        let snapshot = repo_import::prepare(checkout.path.clone(), carry).await?;
        repo_import::review(&checkout, &snapshot, &home.name, carry, &mut interaction)?;
        Some(snapshot)
    } else {
        None
    };
    let instance = onboarding::repo_provision_instance(&home, "import").await?;
    let snapshot = match reviewed {
        Some(snapshot) => snapshot,
        None => repo_import::prepare(source, preferred).await?,
    };
    repo_import::send(snapshot, alias, &home.name, instance).await
}

async fn run_clone(cli: &Cli, url: &str) -> Result<()> {
    let source = CloneSource::parse(url)?;
    let mut interaction = TerminalInteraction::detect(cli.no_input);
    let config = config::load()?;
    let target = destinations(
        &config,
        cli.home.as_deref(),
        interaction.is_interactive(),
        "clone",
    )?;
    let home = target.choose("Clone on home", &mut interaction)?;
    if cli.home.is_none() {
        repo_import::review_clone(&source, &home.name, &mut interaction)?;
    }
    let alias = home
        .address
        .repo_import_ssh
        .as_deref()
        .context("this home has no repository provisioning alias; configure repo_import_ssh")?;
    let instance = onboarding::repo_provision_instance(&home, "clone").await?;
    repo_import::send_clone(&source, alias, &home.name, instance).await
}

enum Targets {
    Explicit(Destination),
    Picker(Vec<Destination>),
}

impl Targets {
    fn choose(self, prompt: &str, interaction: &mut dyn Interaction) -> Result<Destination> {
        let homes = match self {
            Self::Explicit(home) => return Ok(home),
            Self::Picker(homes) => homes,
        };
        let choices: Vec<_> = homes
            .iter()
            .map(|home| Choice::new(&home.name, None))
            .collect();
        let selected = interaction.select(prompt, &choices)?;
        homes
            .into_iter()
            .nth(selected)
            .context("invalid Home selection")
    }
}

fn destinations(
    config: &config::Config,
    named: Option<&str>,
    interactive: bool,
    operation: &str,
) -> Result<Targets> {
    if let Some(name) = named {
        ensure!(
            name != "local",
            "repo {operation} needs a remote home; omit --home to choose one or pass --home NAME"
        );
        let home = config.destination(name)?;
        ensure!(
            home.address.repo_import_ssh.is_some(),
            "this home has no repository {operation} SSH alias; configure repo_import_ssh"
        );
        return Ok(Targets::Explicit(home));
    }
    ensure!(
        interactive,
        "repo {operation} requires --home NAME without interactive input"
    );
    let homes: Vec<_> = config
        .inventory_homes()
        .into_iter()
        .filter_map(|home| match home {
            Home::Remote(home) if home.address.repo_import_ssh.is_some() => Some(home),
            _ => None,
        })
        .collect();
    ensure!(
        !homes.is_empty(),
        "no homes are configured for repository {operation}; set a separate SSH alias with --repo-import-ssh"
    );
    Ok(Targets::Picker(homes))
}
