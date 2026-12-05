use std::path::PathBuf;

use uuid::Uuid;

use crate::domain::{WorkspacePhase, WorktreeMode};

use super::*;

pub(crate) const MAX_HOME_JUMP_ROWS: usize = 512;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum HomeJumpQuery {
    All,
    Name { name: String },
    Id { workspace_id: Uuid },
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum HomeCatalogView {
    #[default]
    Jump,
    Status,
    Close,
    Reopen,
    Delete,
}

impl HomeCatalogView {
    fn is_jump(&self) -> bool {
        *self == Self::Jump
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct HomeJumpCatalogParams {
    pub query: HomeJumpQuery,
    pub include_recency: bool,
    #[serde(default, skip_serializing_if = "HomeCatalogView::is_jump")]
    pub view: HomeCatalogView,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_path: Option<PathBuf>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct HomeJumpCatalog {
    pub generation: String,
    pub workspaces: Vec<HomeJumpCandidate>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct HomeJumpCandidate {
    pub workspace_id: Uuid,
    pub name: String,
    pub repository_path: PathBuf,
    pub recency_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picker: Option<HomePickerDetails>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct HomePickerDetails {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<WorkspacePhase>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch_name: Option<String>,
    pub worktree_mode: WorktreeMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct HomeWorkspaceSelection {
    pub generation: String,
    pub workspace_id: Uuid,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct HomeJumpAttachParams {
    pub selection: HomeWorkspaceSelection,
    pub client: ClientMetadata,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct HomeTurnStartParams {
    pub selection: HomeWorkspaceSelection,
    pub message: String,
    pub operation_id: String,
}

impl DaemonRequest for HomeJumpCatalogParams {
    type Response = HomeJumpCatalog;
    const METHOD: DaemonMethod = DaemonMethod::WorkspaceHomeJumpCatalog;
}

impl DaemonRequest for HomeJumpAttachParams {
    type Response = WorkspaceAttachResult;
    const METHOD: DaemonMethod = DaemonMethod::WorkspaceHomeJumpAttach;
}

impl DaemonRequest for HomeTurnStartParams {
    type Response = WorkspaceResult;
    const METHOD: DaemonMethod = DaemonMethod::WorkspaceHomeTurnStart;
}
