//! Choose a registered repository together with its home before creating.

use std::ffi::OsString;
use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::Parser;

use crate::cli::prompt::{Choice, Interaction, TerminalInteraction};

use super::{
    Cli, Home, commands, has_terminal,
    labels::Locations,
    repositories::{self, Located},
    scope,
};

pub(super) async fn run(cli: &Cli, argv: &[OsString], homes: &[Home]) -> Result<ExitCode> {
    scope::validate(cli)?;
    scope::terminal(&cli.command, has_terminal())?;
    let inventory = repositories::collect(homes).await;
    let selected = select(
        &inventory.repositories,
        &inventory.unavailable(),
        &mut TerminalInteraction::detect(cli.no_input),
    )?;
    invoke(selected, cli, argv).await
}

fn select<'a>(
    repositories: &'a [Located<'a>],
    unavailable: &[&str],
    interaction: &mut dyn Interaction,
) -> Result<&'a Located<'a>> {
    let missing = unavailable.join(", ");
    if repositories.is_empty() {
        if unavailable.is_empty() {
            bail!(
                "no repositories are registered on the configured homes; use `coco --home NAME PATH create` or `coco --home NAME repo add PATH`"
            );
        }
        bail!("no repositories found on reachable homes; could not check: {missing}");
    }
    if unavailable.is_empty()
        && let [only] = repositories
    {
        return Ok(only);
    }
    if !interaction.is_interactive() {
        if !unavailable.is_empty() {
            bail!(
                "could not check homes: {missing}; use `coco --home NAME REPOSITORY_PATH create`"
            );
        }
        bail!(
            "more than one repository is registered; use `coco --home NAME REPOSITORY_PATH create`"
        );
    }
    if !unavailable.is_empty() {
        interaction.notice(&format!(
            "Could not check homes: {missing}. Choose from reachable homes."
        ))?;
    }
    let locations = Locations::new(
        repositories
            .iter()
            .map(|entry| (entry.home.name(), entry.repository.root_path.as_path())),
    );
    let choices = repositories
        .iter()
        .map(|entry| {
            Choice::new(
                &entry.repository.display_name,
                Some(locations.repo_hint(entry.home.name(), &entry.repository.root_path)),
            )
        })
        .collect::<Vec<_>>();
    let chosen = interaction.select("Create in repository", &choices)?;
    Ok(&repositories[chosen])
}

async fn invoke(target: &Located<'_>, cli: &Cli, argv: &[OsString]) -> Result<ExitCode> {
    // Pin the absolute path on the chosen home. Pass its client-side alias
    // through to the review; the receiver does not route commands again.
    let scoped: Vec<_> = [
        OsString::from("--home"),
        OsString::from(target.home.name()),
        target.repository.root_path.as_os_str().to_owned(),
    ]
    .into_iter()
    .chain(argv.iter().cloned())
    .collect();
    match target.home {
        Home::Local => {
            let pinned = Cli::try_parse_from(std::iter::once(OsString::from("coco")).chain(scoped))
                .map_err(|_| {
                    anyhow::anyhow!("could not scope create to the selected repository")
                })?;
            commands::run_at_home(pinned, None).await?;
            Ok(ExitCode::SUCCESS)
        }
        Home::Remote(destination) => super::run(destination, cli, &scoped).await,
    }
}
