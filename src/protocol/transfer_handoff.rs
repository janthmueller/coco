use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{DaemonMethod, DaemonRequest, RepositoryScope};
use crate::domain::workspace_transfer::{SignedCancellation, SignedHandoff, SignedPeerHello};

#[derive(Debug, Deserialize, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum LocalTransferHandoffParams {
    Identity,
    PublicKey,
    InspectPublicKey,
    VerifyPeer {
        hello: SignedPeerHello,
    },
    Map {
        request: MapTransferTarget,
    },
    Release {
        scope: RepositoryScope,
        ready: SignedHandoff,
    },
    Activate {
        grant: SignedHandoff,
    },
    ConfirmActivation {
        scope: RepositoryScope,
        receipt: SignedHandoff,
    },
    RecoverRelease {
        scope: RepositoryScope,
        workspace: String,
        transfer_id: Uuid,
    },
    RecoverActivation {
        scope: RepositoryScope,
        workspace: String,
        transfer_id: Uuid,
    },
    RecoverCancellation {
        scope: RepositoryScope,
        workspace: String,
        transfer_id: Uuid,
    },
    CancelTarget {
        receipt: SignedCancellation,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct MapTransferTarget {
    pub(crate) transfer_id: Uuid,
    pub(crate) sha256: String,
    pub(crate) repository: PathBuf,
    pub(crate) workspace: String,
    pub(crate) anchor: String,
    pub(crate) profile: String,
    pub(crate) worker: String,
}

impl DaemonRequest for LocalTransferHandoffParams {
    type Response = LocalTransferHandoffResult;
    const METHOD: DaemonMethod = DaemonMethod::WorkspaceTransferHandoff;
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum LocalTransferHandoffResult {
    Identity {
        coordinator_id: Uuid,
    },
    PublicKey {
        coordinator_id: Uuid,
        public_key: String,
    },
    PeerVerified,
    Ready {
        receipt: SignedHandoff,
    },
    Released {
        grant: SignedHandoff,
    },
    Active {
        workspace_id: String,
    },
    ActivationConfirmed,
    Incomplete {
        workspace_id: String,
    },
    Cancelled {
        receipt: SignedCancellation,
    },
    TargetCancelled {
        workspace_id: String,
        retained_worktree_path: Option<PathBuf>,
    },
}
