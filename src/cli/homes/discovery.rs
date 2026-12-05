//! Discovery never sends an attachment. Only the selected home receives the
//! exact workspace and generation, after the lookup or picker has finished.

use std::process::ExitCode;

use anyhow::{Result, bail, ensure};
use uuid::Uuid;

use crate::cli::args::{Cli, JumpArgs, WorkspaceSort};
use crate::cli::prompt::{Choice, Interaction, TerminalInteraction};
use crate::cli::style::{StyledText, Tone};
use crate::cli::workspace_picker::{self, SortKey};
use crate::domain::WorktreeMode;
use crate::protocol::{
    HomeCatalogView, HomeJumpCandidate, HomeJumpCatalogParams, HomeJumpQuery,
    HomeWorkspaceSelection,
};

use super::{Home, labels::Locations};

#[cfg(test)]
mod tests;
mod transport;
pub(in crate::cli) use transport::{JUMP_COMMAND, receive};

pub(super) struct Located<'a> {
    pub(super) home: &'a Home,
    generation: String,
    pub(super) candidate: HomeJumpCandidate,
}

#[derive(Default)]
pub(super) struct Inventory<'a> {
    pub(super) located: Vec<Located<'a>>,
    pub(super) unavailable: Vec<&'a Home>,
}

pub(super) async fn jump(cli: &Cli, args: &JumpArgs, homes: &[Home]) -> Result<ExitCode> {
    super::scope::validate(cli)?;
    super::scope::terminal(&cli.command, super::has_terminal())?;
    super::commands::reject_all_repos_for_reference(cli.requests_all_repositories(), "jump")?;
    let mut interaction = TerminalInteraction::detect(cli.no_input);
    let reference = args.workspace.as_deref();
    ensure!(
        reference.is_some() || interaction.is_interactive(),
        "workspace is required without interactive input; pass a name or workspace ID"
    );
    let mut inventory = lookup_open(homes, reference, args.sort).await?;
    let selected = inventory.select(reference, args.sort, &mut interaction)?;
    transport::open(selected.home, selected.selection()).await
}

pub(super) async fn lookup_open<'a>(
    homes: &'a [Home],
    reference: Option<&str>,
    sort: WorkspaceSort,
) -> Result<Inventory<'a>> {
    let params = HomeJumpCatalogParams {
        query: query(reference)?,
        include_recency: reference.is_none() && sort == WorkspaceSort::Recent,
        view: HomeCatalogView::Jump,
        repository_path: None,
    };
    Ok(transport::collect(homes, &params).await)
}

pub(super) async fn lookup_named<'a>(homes: &'a [Home], reference: &str) -> Result<Inventory<'a>> {
    let params = HomeJumpCatalogParams {
        query: query(Some(reference))?,
        include_recency: false,
        view: HomeCatalogView::Status,
        repository_path: None,
    };
    let mut result = transport::collect(homes, &params).await;
    result.located.sort_by(|left, right| {
        left.home
            .name()
            .cmp(right.home.name())
            .then_with(|| {
                left.candidate
                    .repository_path
                    .cmp(&right.candidate.repository_path)
            })
            .then_with(|| {
                left.candidate
                    .workspace_id
                    .cmp(&right.candidate.workspace_id)
            })
    });
    Ok(result)
}

pub(super) async fn lookup_lifecycle<'a>(
    homes: &'a [Home],
    reference: Option<&str>,
    view: HomeCatalogView,
    sort: WorkspaceSort,
    repository_path: Option<std::path::PathBuf>,
) -> Result<Inventory<'a>> {
    let params = HomeJumpCatalogParams {
        query: query(reference)?,
        include_recency: reference.is_none() && sort == WorkspaceSort::Recent,
        // Named lookup must not silently choose the copy in the right state.
        view: if reference.is_some() {
            HomeCatalogView::Status
        } else {
            view
        },
        repository_path,
    };
    Ok(transport::collect(homes, &params).await)
}

fn query(reference: Option<&str>) -> Result<HomeJumpQuery> {
    let Some(reference) = reference else {
        return Ok(HomeJumpQuery::All);
    };
    if let Ok(workspace_id) = Uuid::try_parse(reference) {
        return Ok(HomeJumpQuery::Id { workspace_id });
    }
    ensure!(
        !reference.trim().is_empty()
            && reference.len() <= 63
            && !reference.chars().any(char::is_control),
        "expected a workspace name or ID"
    );
    Ok(HomeJumpQuery::Name {
        name: reference.to_owned(),
    })
}

impl Inventory<'_> {
    pub(super) fn select_lifecycle(
        &mut self,
        reference: Option<&str>,
        sort: WorkspaceSort,
        interaction: &mut dyn Interaction,
        title: &str,
    ) -> Result<&Located<'_>> {
        self.select_for(reference, sort, interaction, title, "workspace")
    }
    pub(super) fn select_move(
        &mut self,
        reference: Option<&str>,
        interaction: &mut dyn Interaction,
    ) -> Result<&Located<'_>> {
        self.select_for(
            reference,
            WorkspaceSort::Recent,
            interaction,
            "Move workspace",
            "open workspace",
        )
    }

    pub(super) fn select_assignment(
        &mut self,
        reference: &str,
        interaction: &mut dyn Interaction,
    ) -> Result<&Located<'_>> {
        self.select_for(
            Some(reference),
            WorkspaceSort::Name,
            interaction,
            "Assign worker for workspace",
            "workspace",
        )
    }

    pub(super) fn select_send(
        &mut self,
        reference: Option<&str>,
        sort: WorkspaceSort,
        interaction: &mut dyn Interaction,
    ) -> Result<&Located<'_>> {
        self.select_for(
            reference,
            sort,
            interaction,
            "Send to workspace",
            "workspace",
        )
    }

    fn select(
        &mut self,
        reference: Option<&str>,
        sort: WorkspaceSort,
        interaction: &mut dyn Interaction,
    ) -> Result<&Located<'_>> {
        self.select_for(
            reference,
            sort,
            interaction,
            "Open workspace",
            "open workspace",
        )
    }

    fn select_for(
        &mut self,
        reference: Option<&str>,
        sort: WorkspaceSort,
        interaction: &mut dyn Interaction,
        title: &str,
        entity: &str,
    ) -> Result<&Located<'_>> {
        let unavailable = self
            .unavailable
            .iter()
            .map(|home| home.name())
            .collect::<Vec<_>>()
            .join(", ");
        if self.located.is_empty() {
            let not_found = reference.map_or_else(
                || format!("no {entity}s found"),
                |reference| format!("no {entity} matches '{reference}'"),
            );
            if unavailable.is_empty() {
                bail!("{not_found} on configured homes");
            }
            bail!("{not_found} on reachable homes; could not check: {unavailable}");
        }
        if reference.is_some() && self.located.len() == 1 && unavailable.is_empty() {
            return Ok(&self.located[0]);
        }
        if !interaction.is_interactive() {
            if !unavailable.is_empty() {
                bail!(
                    "could not check workspace homes: {unavailable}; select a reachable home with --home NAME"
                );
            }
            let locations = self
                .located
                .iter()
                .take(8)
                .map(Located::location)
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "workspace name or ID is ambiguous: {locations}; use --home NAME and a repository path or exact ID"
            );
        }
        if !unavailable.is_empty() {
            interaction.notice(&format!(
                "Could not check homes: {unavailable}. Choose from reachable homes."
            ))?;
        }
        self.located.sort_by(|left, right| {
            workspace_picker::compare(left.key(), right.key(), sort)
                .then_with(|| left.home.name().cmp(right.home.name()))
                .then_with(|| {
                    left.candidate
                        .workspace_id
                        .cmp(&right.candidate.workspace_id)
                })
        });
        let now = chrono::Utc::now().timestamp_millis();
        let locations = Locations::new(
            self.located
                .iter()
                .map(|item| (item.home.name(), item.candidate.repository_path.as_path())),
        );
        let choices = self
            .located
            .iter()
            .map(|item| item.choice(now, &locations))
            .collect::<Vec<_>>();
        let index = interaction.select(title, &choices)?;
        Ok(&self.located[index])
    }
}

impl Located<'_> {
    pub(super) fn selection(&self) -> HomeWorkspaceSelection {
        HomeWorkspaceSelection {
            generation: self.generation.clone(),
            workspace_id: self.candidate.workspace_id,
        }
    }

    fn key(&self) -> SortKey<'_> {
        SortKey {
            name: &self.candidate.name,
            repository_path: &self.candidate.repository_path,
            id: "", // Break exact ties by home and UUID after the shared sort.
            recency_at_ms: self.candidate.recency_at_ms,
        }
    }

    pub(super) fn location(&self) -> String {
        StyledText::new(
            format!(
                "{} · {}",
                self.home.name(),
                self.candidate.repository_path.display()
            ),
            Tone::Dim,
        )
        .as_str()
        .to_owned()
    }

    fn choice(&self, now: i64, locations: &Locations<'_>) -> Choice {
        let hint = locations.workspace_hint(self.home.name(), &self.candidate.repository_path);
        let picker = self.candidate.picker.as_ref();
        workspace_picker::Row {
            name: &self.candidate.name,
            location: Some(&hint),
            phase: picker.and_then(|picker| picker.phase),
            branch: picker.and_then(|picker| picker.branch_name.as_deref()),
            detached: picker.is_some_and(|picker| picker.worktree_mode == WorktreeMode::Detached),
            tracking: None,
            recency_at_ms: self.candidate.recency_at_ms,
        }
        .choice(now)
    }
}
