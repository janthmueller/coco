//! Resolve a chosen repository against source-owned aliases before opening it.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use uuid::Uuid;

use super::{MoveArgs, MoveTarget, local, peer};
use crate::cli::homes::TransferHome;
use crate::cli::prompt::{Choice, Interaction};
use crate::domain::workspace_transfer::{
    SignedCancellation, TransferRepository, valid_repository_path,
};
use crate::protocol::{RepositoryResolveParams, RepositoryScope};
use crate::rpc::RpcClient;

pub(in crate::cli) async fn check_grant(
    client: &RpcClient,
    alias: &str,
    source: Uuid,
    target: Uuid,
    repository: TransferRepository,
) -> Result<()> {
    peer::Peer::connect(client, alias, source, Some(target), Some(repository), true).await?;
    Ok(())
}

pub(super) struct Connect<'a> {
    pub(super) client: &'a RpcClient,
    pub(super) scope: &'a RepositoryScope,
    pub(super) source: Uuid,
    pub(super) expected_home: Option<Uuid>,
    pub(super) repository: Option<&'a TransferRepository>,
    pub(super) resuming: bool,
    pub(super) check_only: bool,
}

impl MoveTarget<'_> {
    pub(super) async fn plan<'a>(
        &self,
        args: &MoveArgs,
        plan: Connect<'a>,
        interaction: &mut Option<&mut dyn Interaction>,
    ) -> Result<PlannedTarget<'a>> {
        let named_only = matches!(self, Self::Named(_));
        if !matches!(self, Self::Direct(_))
            && let Some(home) = TransferHome::load(self.label(), named_only)?
        {
            let id = home.verify_home(plan.source, plan.expected_home).await?;
            let (alias, repository) =
                resolve_alias(&home, args, &plan, named_only, interaction).await?;
            return Ok(PlannedTarget {
                plan,
                alias,
                authority: Some(id),
                repository,
                home: Some(self.label().to_owned()),
            });
        }
        ensure!(
            !named_only && plan.repository.is_none() && args.to_repo.is_none(),
            "a repository-scoped move requires the original named destination with --to HOME"
        );
        Ok(PlannedTarget {
            authority: plan.expected_home,
            plan,
            alias: self.label().to_owned(),
            repository: None,
            home: None,
        })
    }

    pub(super) fn location(&self, repository: Option<&TransferRepository>) -> String {
        repository.map_or_else(
            || self.label().to_owned(),
            |repo| format!("{} · {}", self.label(), repo.path.display()),
        )
    }
}

pub(super) struct PlannedTarget<'a> {
    plan: Connect<'a>,
    alias: String,
    authority: Option<Uuid>,
    pub(super) repository: Option<TransferRepository>,
    home: Option<String>,
}

impl<'a> PlannedTarget<'a> {
    pub(super) async fn cancel(self, receipt: SignedCancellation) -> Result<()> {
        let identity = &receipt.proof.identity;
        ensure!(
            identity.source.coordinator == self.plan.source
                && Some(identity.target.coordinator) == self.authority
                && identity.target_repository == self.repository,
            "cancellation belongs to another source or destination"
        );
        peer::cancel(self.plan.client, &self.alias, receipt).await
    }

    pub(super) async fn open(self) -> Result<peer::Peer<'a>> {
        let result = peer::Peer::connect(
            self.plan.client,
            &self.alias,
            self.plan.source,
            self.authority,
            self.repository,
            self.plan.check_only,
        )
        .await;
        if let Some(home) = self.home {
            result.with_context(|| {
                format!(
                    "could not verify the move receiver for home '{home}' via SSH alias '{}'; check the grant with `coco home move-setup --to {home}` on the source home",
                    self.alias
                )
            })
        } else {
            result
        }
    }
}

async fn resolve_alias(
    home: &TransferHome,
    args: &MoveArgs,
    plan: &Connect<'_>,
    named_only: bool,
    interaction: &mut Option<&mut dyn Interaction>,
) -> Result<(String, Option<TransferRepository>)> {
    if let Some(pin) = plan.repository {
        let source = registered_source(plan.client, plan.scope).await?;
        ensure!(pin.is_valid(), "invalid selected target repository");
        return Ok((
            home.scoped_alias(&source, &pin.path)?.to_owned(),
            Some(pin.clone()),
        ));
    }
    if home.is_scoped() && !plan.resuming {
        ensure!(
            interaction.is_some(),
            "the source now needs an exact target repository; select it again"
        );
        let source = registered_source(plan.client, plan.scope).await?;
        let repository = choose_repository(
            home.choices(&source).await?,
            args.to_repo.as_deref(),
            interaction,
        )?;
        return Ok((
            home.scoped_alias(&source, &repository.path)?.to_owned(),
            Some(repository),
        ));
    }
    ensure!(
        args.to_repo.is_none(),
        "--to-repo requires a matching repo-specific Move route on the source home"
    );
    Ok((home.legacy_alias(named_only)?.to_owned(), None))
}

pub(super) async fn registered_source(
    client: &RpcClient,
    scope: &RepositoryScope,
) -> Result<PathBuf> {
    let RepositoryScope::Repository { path } = scope else {
        anyhow::bail!("move requires one source repository");
    };
    let repo = local(client, RepositoryResolveParams { path: path.clone() }).await?;
    ensure!(
        valid_repository_path(&repo.root_path),
        "invalid registered source repository path"
    );
    Ok(repo.root_path)
}

pub(in crate::cli) fn choose_repository(
    mut targets: Vec<TransferRepository>,
    requested: Option<&Path>,
    interaction: &mut Option<&mut dyn Interaction>,
) -> Result<TransferRepository> {
    ensure!(
        !targets.is_empty(),
        "no registered target repositories are available"
    );
    if let Some(path) = requested {
        return targets
            .into_iter()
            .find(|target| target.path == path)
            .with_context(|| {
                format!(
                    "no Move route to target repository {}; check registered paths and routes with `coco home move-setup` on the source home",
                    path.display()
                )
            });
    }
    if targets.len() == 1 {
        return Ok(targets.remove(0));
    }
    let interactive = interaction
        .as_mut()
        .filter(|ui| ui.is_interactive())
        .context("multiple target repositories; pass --to-repo PATH without interactive input")?;
    let choices: Vec<_> = targets
        .iter()
        .map(|target| Choice::new(target.path.display().to_string(), None))
        .collect();
    let index = interactive.select("Move to repository", &choices)?;
    targets
        .into_iter()
        .nth(index)
        .context("invalid target repository selection")
}
