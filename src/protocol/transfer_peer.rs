//! The local RPC used by the SSH receiver. Its repository and peer identity
//! are set by the operator's forced command, not by the remote request.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{DaemonMethod, DaemonRequest};
use crate::domain::workspace_transfer::{
    SignedCancellation, SignedHandoff, SignedPeerHello, TransferRepository,
};

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct LocalTransferPeerParams {
    pub(crate) source_id: Uuid,
    pub(crate) repository: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) expected_repository: Option<TransferRepository>,
    pub(crate) action: LocalTransferPeerAction,
}

impl DaemonRequest for LocalTransferPeerParams {
    type Response = TransferPeerResult;
    const METHOD: DaemonMethod = DaemonMethod::WorkspaceTransferPeer;
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum LocalTransferPeerAction {
    Hello {
        nonce: Uuid,
        expected_target: Option<Uuid>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        check_only: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cancellation_only: bool,
    },
    Check {
        check: TransferPeerCheck,
    },
    Prepare {
        request: TransferPeerPreparation,
        upload_id: Uuid,
    },
    Activate {
        grant: SignedHandoff,
    },
    Cancel {
        receipt: SignedCancellation,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TransferPeerCheck {
    pub(crate) workspace: String,
    pub(crate) anchor: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TransferPeerPreparation {
    pub(crate) transfer_id: Uuid,
    pub(crate) sha256: String,
    pub(crate) workspace: String,
    pub(crate) anchor: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum TransferPeerResult {
    Hello { hello: SignedPeerHello },
    Checked,
    Ready { receipt: SignedHandoff },
    Active { receipt: SignedHandoff },
    Cancelled,
}
