//! The local, read-only questions before an interactive repository upload.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};

use crate::cli::prompt::{Choice, Interaction, Navigation, ReviewField};
use crate::repo_import::{self, Carry, ImportCheckout, ImportSnapshot};

pub(in crate::cli) async fn choose_checkout(
    seed: PathBuf,
    interaction: &mut dyn Interaction,
) -> Result<ImportCheckout> {
    let checkouts = tokio::task::spawn_blocking(move || repo_import::checkouts(&seed))
        .await?
        .context("could not list local checkouts")?;
    if checkouts.is_empty() {
        return enter_checkout(interaction, false)
            .await?
            .context("repository import cancelled");
    }
    let mut choices: Vec<_> = checkouts
        .iter()
        .map(|checkout| {
            Choice::new(
                checkout_revision(checkout),
                Some(checkout.path.display().to_string()),
            )
        })
        .collect();
    choices[0] = choices[0].clone().with_default_marker();
    choices.push(Choice::new("Enter a path", None));
    loop {
        let selected = interaction.select("Source checkout", &choices)?;
        if let Some(checkout) = checkouts.get(selected) {
            return Ok(checkout.clone());
        }
        ensure!(
            selected == checkouts.len(),
            "invalid source checkout selection"
        );
        if let Some(checkout) = enter_checkout(interaction, true).await? {
            return Ok(checkout);
        }
    }
}

async fn enter_checkout(
    interaction: &mut dyn Interaction,
    allow_back: bool,
) -> Result<Option<ImportCheckout>> {
    let path = match interaction.text_navigable("Checkout path", "", allow_back)? {
        Navigation::Value(path) => parse_checkout_path(&path)?,
        Navigation::Back => return Ok(None),
        Navigation::Cancel => bail!("repository import cancelled"),
    };
    let checkout = tokio::task::spawn_blocking(move || repo_import::checkout(&path))
        .await?
        .context("could not inspect the selected checkout")?;
    Ok(Some(checkout))
}

fn parse_checkout_path(input: &str) -> Result<PathBuf> {
    let input = input.trim();
    ensure!(!input.is_empty(), "enter a local checkout path");
    if input == "~" || input.starts_with("~/") {
        let home =
            std::env::var_os("HOME").context("HOME is not set; enter an absolute checkout path")?;
        return Ok(PathBuf::from(home).join(input.strip_prefix("~/").unwrap_or("")));
    }
    Ok(PathBuf::from(input))
}

pub(in crate::cli) async fn choose_carry(
    path: &Path,
    preferred: Carry,
    interaction: &mut dyn Interaction,
) -> Result<Carry> {
    let path = path.to_owned();
    let changes = tokio::task::spawn_blocking(move || repo_import::changes(&path))
        .await?
        .context("could not check local changes")?;
    if !changes.tracked && !changes.untracked {
        return Ok(preferred);
    }
    let mut modes = vec![Carry::Committed];
    if changes.tracked || preferred == Carry::Tracked {
        modes.push(Carry::Tracked);
    }
    if changes.untracked || preferred == Carry::Dirty {
        modes.push(Carry::Dirty);
    }
    let choices: Vec<_> = modes
        .iter()
        .map(|&mode| {
            let choice = Choice::new(carry_label(mode), None);
            if mode == preferred {
                choice.with_default_marker()
            } else {
                choice
            }
        })
        .collect();
    let selected = interaction.select("Local changes", &choices)?;
    modes
        .get(selected)
        .copied()
        .context("invalid change selection")
}

pub(in crate::cli) fn review(
    expected: &ImportCheckout,
    snapshot: &ImportSnapshot,
    home: &str,
    carry: Carry,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    ensure!(
        snapshot.checkout == *expected,
        "the selected checkout changed while preparing import; choose it again before uploading"
    );
    let mut fields = vec![
        ReviewField::new("Checkout", snapshot.checkout.path.display().to_string()),
        ReviewField::new("Revision", checkout_revision(&snapshot.checkout)),
        ReviewField::new("Home", home),
        ReviewField::new("Repository", &snapshot.name),
        ReviewField::new("Changes", carry_label(carry)),
    ];
    if !snapshot.omitted.is_empty() {
        fields.push(ReviewField::new(
            "Left on client",
            snapshot.omitted.join(", "),
        ));
    }
    let choices = [
        Choice::new("Import repository", None),
        Choice::new("Cancel", None).with_default_marker(),
    ];
    let action = interaction.select_with_review("Review repository import", &fields, &choices)?;
    ensure!(action == 0, "repository import cancelled");
    Ok(())
}

fn carry_label(mode: Carry) -> &'static str {
    match mode {
        Carry::Committed => "Committed history only",
        Carry::Tracked => "Include tracked changes",
        Carry::Dirty => "Include tracked and non-ignored untracked files",
    }
}

fn checkout_revision(checkout: &ImportCheckout) -> String {
    let branch = checkout
        .branch
        .as_deref()
        .and_then(|name| name.strip_prefix("refs/heads/"))
        .unwrap_or("Detached HEAD");
    let short = checkout.head.get(..8).unwrap_or(&checkout.head);
    format!("{branch} · {short}")
}
