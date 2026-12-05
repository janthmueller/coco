use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{DaemonMethod, DaemonRequest};
use crate::domain::workspace_transfer::TargetTransferPhase;

#[derive(Debug, Deserialize, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum LocalTransferTargetParams {
    Identity,
    Inspect {
        transfer_id: Uuid,
    },
    Receive {
        transfer_id: Uuid,
        upload_id: Uuid,
        sha256: String,
    },
    Stage {
        transfer_id: Uuid,
        sha256: String,
    },
}

impl DaemonRequest for LocalTransferTargetParams {
    type Response = LocalTransferTargetResult;
    const METHOD: DaemonMethod = DaemonMethod::WorkspaceTransferTarget;
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum LocalTransferTargetResult {
    Identity {
        coordinator_id: Uuid,
    },
    Inspected {
        phase: TargetTransferPhase,
        workspace_id: String,
        sha256: String,
        has_saved_grant: bool,
    },
    Received {
        workspace_id: String,
        sha256: String,
    },
    Incomplete {
        workspace_id: String,
    },
    Verified {
        workspace_id: String,
        verification_id: Uuid,
        sha256: String,
    },
}
