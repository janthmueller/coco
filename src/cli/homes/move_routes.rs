//! Only the source process reads the operator's outbound Move aliases.

use std::path::Path;

use anyhow::{Context, Result, ensure};
use uuid::Uuid;

use super::{Destination, config, onboarding, repositories};
use crate::domain::workspace_transfer::TransferRepository;

pub(in crate::cli) struct TransferHome(Destination);

impl TransferHome {
    pub(in crate::cli) fn load(name: &str, named_only: bool) -> Result<Option<Self>> {
        let config = config::load()?;
        let destination = if named_only {
            Some(config.destination(name)?)
        } else {
            config.move_destination(name)?
        };
        Ok(destination.map(Self))
    }

    pub(in crate::cli) fn is_scoped(&self) -> bool {
        !self.0.address.move_routes.is_empty()
    }

    pub(in crate::cli) async fn verify_home(
        &self,
        source: Uuid,
        expected: Option<Uuid>,
    ) -> Result<Uuid> {
        let id = onboarding::move_authority_id(&self.0).await?;
        ensure!(id != source, "source and destination are the same home");
        ensure!(
            expected.is_none_or(|expected| expected == id),
            "the move belongs to another destination home"
        );
        Ok(id)
    }

    pub(in crate::cli) fn legacy_alias(&self, named_only: bool) -> Result<&str> {
        ensure!(
            !named_only || self.0.address.move_ssh.is_some(),
            "destination '{}' needs a transfer SSH alias; run `coco home move-setup --to {}` on the source home",
            self.0.name,
            self.0.name,
        );
        Ok(self
            .0
            .address
            .move_ssh
            .as_deref()
            .unwrap_or(&self.0.address.ssh))
    }

    pub(in crate::cli) fn scoped_alias(&self, source: &Path, target: &Path) -> Result<&str> {
        let name = &self.0.name;
        self.0
            .address
            .move_routes
            .iter()
            .find(|route| route.source == source && route.target == target)
            .map(|route| route.ssh.as_str())
            .with_context(|| {
                format!(
                    "no Move route from {} to {name} · {}; run `coco home move-setup --to {name}` on the source home",
                    source.display(),
                    target.display(),
                )
            })
    }

    pub(in crate::cli) async fn choices(&self, source: &Path) -> Result<Vec<TransferRepository>> {
        let name = &self.0.name;
        let mut paths: Vec<_> = self
            .0
            .address
            .move_routes
            .iter()
            .filter(|route| route.source == source)
            .map(|route| &route.target)
            .collect();
        ensure!(
            !paths.is_empty(),
            "no Move routes from {} to '{name}'; check the target with `coco --home {name} repo list`, then run `coco home move-setup --to {name}` on the source home",
            source.display(),
        );
        paths.sort();
        let repositories = repositories::remote_catalog(&self.0).await?;
        paths
            .into_iter()
            .map(|path| {
                let mut matching = repositories.iter().filter(|repo| &repo.root_path == path);
                let repository = matching.next().with_context(|| {
                    format!(
                        "Move target {} is not registered on '{name}'; {}",
                        path.display(),
                        repositories::registration_hint(name)
                    )
                })?;
                let pin = TransferRepository {
                    id: repository.id.clone(),
                    path: path.clone(),
                };
                ensure!(
                    matching.next().is_none() && pin.is_valid(),
                    "Move target {} has an ambiguous or invalid repository registration",
                    path.display()
                );
                Ok(pin)
            })
            .collect()
    }
}
