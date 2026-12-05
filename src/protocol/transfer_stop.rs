use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{DaemonMethod, DaemonRequest, RepositoryScope};

/// Private local orchestration step. Neither establishes a source hold nor
/// accepts stop evidence supplied by the caller.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct LocalTransferStopParams {
    pub(crate) scope: RepositoryScope,
    pub(crate) workspace: String,
    pub(crate) transfer_id: Uuid,
}

impl DaemonRequest for LocalTransferStopParams {
    type Response = LocalTransferStopResult;
    const METHOD: DaemonMethod = DaemonMethod::WorkspaceTransferSourceStop;
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum LocalTransferStopResult {
    Pending,
    Confirmed,
}
