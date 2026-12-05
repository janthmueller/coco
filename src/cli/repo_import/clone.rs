use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::time::timeout;
use uuid::Uuid;

use crate::cli::prompt::{Choice, Interaction, ReviewField};
use crate::repo_import::CloneSource;

use super::{Connection, SEND_TIMEOUT};

pub(super) const SSH_CLONE_COMMAND: &str = "coco-repo-clone-v1";

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct CloneRequest {
    pub(super) instance: Uuid,
    pub(super) url: String,
}

pub(in crate::cli) fn review_clone(
    source: &CloneSource,
    home: &str,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    let fields = [
        ReviewField::new("Git URL", source.url()),
        ReviewField::new("Home", home),
        ReviewField::new("Checkout", source.name()),
    ];
    let choices = [
        Choice::new("Clone repository", None),
        Choice::new("Cancel", None).with_default_marker(),
    ];
    let action = interaction.select_with_review("Review repository clone", &fields, &choices)?;
    ensure!(action == 0, "repository clone cancelled");
    Ok(())
}

pub(in crate::cli) async fn send_clone(
    source: &CloneSource,
    alias: &str,
    home: &str,
    instance: Uuid,
) -> Result<()> {
    let mut connection = Connection::open(alias, SSH_CLONE_COMMAND)?;
    let request = CloneRequest {
        instance,
        url: source.url().to_owned(),
    };
    let path = connection.ready(&request, source.name(), false).await
        .with_context(|| format!("home '{home}' did not accept the clone; check that the Git origin is approved there"))?;
    let repository = timeout(SEND_TIMEOUT, connection.confirm(&path))
        .await
        .context("repository clone timed out")
        .flatten()
        .with_context(|| format!(
            "clone was not confirmed on '{home}'; check `coco --home {home} repo list` and {} before retrying",
            path.display()
        ))?;
    crate::cli::output::print_repository_registered(&repository);
    Ok(())
}
