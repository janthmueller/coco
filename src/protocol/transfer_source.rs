use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{DaemonMethod, DaemonRequest, RepositoryScope};
use crate::domain::workspace_transfer::{
    SourceTransferPhase, TransferDestination, TransferIdentity,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct LocalTransferSourceParams {
    pub(crate) scope: RepositoryScope,
    pub(crate) workspace: String,
    pub(crate) transfer_id: Uuid,
    pub(crate) action: LocalTransferSourceAction,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(crate) enum LocalTransferSourceAction {
    Describe,
    Check { anchor: Option<String> },
    Inspect,
    Reserve { destination: TransferDestination },
    Cancel,
    Seal,
    Cleanup,
}

impl DaemonRequest for LocalTransferSourceParams {
    type Response = LocalTransferSourceResult;
    const METHOD: DaemonMethod = DaemonMethod::WorkspaceTransferSource;
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "camelCase")]
pub(crate) enum LocalTransferSourceResult {
    Described {
        #[serde(rename = "workspaceId")]
        workspace_id: String,
        name: String,
        #[serde(rename = "baseSha")]
        base_sha: Option<String>,
    },
    Checked {
        name: String,
        anchor: String,
        #[serde(
            rename = "conversationBytes",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        conversation_bytes: Option<u64>,
    },
    Inspected {
        phase: SourceTransferPhase,
        sha256: Option<String>,
        identity: TransferIdentity,
    },
    Reserved,
    Cancelled,
    WaitingForNativeUnload,
    Sealed {
        sha256: String,
    },
    AwaitingActivation,
    Cleaned,
}
