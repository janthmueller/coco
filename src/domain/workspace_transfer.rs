use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(crate) const MAX_MOVE_ROLLOUT_BYTES: u64 = 64 * 1024 * 1024;

/// Move's verified native history contracts, narrower than general Codex
/// compatibility. An omitted version in a legacy proof means 0.171.0.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) enum MoveCodexVersion {
    #[default]
    #[serde(rename = "0.171.0")]
    V171,
    #[serde(rename = "0.175.0")]
    V175,
}

impl MoveCodexVersion {
    pub(crate) const fn release(self) -> &'static str {
        match self {
            Self::V171 => "0.171.0",
            Self::V175 => "0.175.0",
        }
    }

    pub(crate) fn from_server(version: Option<&str>) -> Option<Self> {
        let version = version?;
        [Self::V171, Self::V175]
            .into_iter()
            .find(|candidate| candidate.release() == version)
    }

    fn is_legacy(&self) -> bool {
        *self == Self::V171
    }
}

/// A planned identity, not proof that a remote coordinator owns it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TransferDestination {
    pub(crate) coordinator_id: Uuid,
    pub(crate) workspace_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) repository: Option<TransferRepository>,
    #[serde(default, skip_serializing_if = "MoveCodexVersion::is_legacy")]
    pub(crate) codex_version: MoveCodexVersion,
}

/// A repository ID alone does not pin the registered checkout for linked worktrees.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TransferRepository {
    pub(crate) id: String,
    pub(crate) path: PathBuf,
}

impl TransferRepository {
    pub(crate) fn is_valid(&self) -> bool {
        !self.id.is_empty()
            && self.id.len() <= 128
            && !self.id.chars().any(char::is_control)
            && valid_repository_path(&self.path)
    }

    pub(crate) fn matches(&self, id: &str, path: &Path) -> bool {
        self.id == id && self.path == path
    }
}

pub(crate) fn valid_repository_path(path: &Path) -> bool {
    path.is_absolute()
        && path
            .to_str()
            .is_some_and(|text| text.len() <= 4096 && !text.chars().any(char::is_control))
        && path
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
        && path.as_os_str() == path.components().collect::<PathBuf>().as_os_str()
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Participant {
    pub(crate) coordinator: Uuid,
    pub(crate) workspace: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TransferIdentity {
    pub(crate) id: Uuid,
    pub(crate) source: Participant,
    pub(crate) target: Participant,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) target_repository: Option<TransferRepository>,
    #[serde(default, skip_serializing_if = "MoveCodexVersion::is_legacy")]
    pub(crate) codex_version: MoveCodexVersion,
}

pub(crate) type SnapshotDigest = [u8; 32];

/// Saved progress only. A stop receipt is not a new runtime observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SourceTransferPhase {
    Reserved,
    StopPending,
    StopConfirmed,
    Sealed,
    Released,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TargetTransferPhase {
    StagingIncomplete,
    Verified,
    MappingIncomplete,
    Ready,
    Adopting,
    Active,
    Cancelled,
}

#[derive(PartialEq, Eq)]
pub(crate) struct TransferHistory {
    pub(crate) name: Option<String>,
    pub(crate) sessions_relative_path: PathBuf,
    pub(crate) bytes: Vec<u8>,
    pub(crate) turns: NativeHistorySeal,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NativeHistorySeal {
    pub(crate) count: usize,
    pub(crate) digest: SnapshotDigest,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ArchivedConversation {
    pub(crate) id: String,
    pub(crate) name: Option<String>,
    pub(crate) source_cwd: PathBuf,
    pub(crate) relative_path: PathBuf,
    pub(crate) turns: NativeHistorySeal,
}

/// Readiness and activation are signed by the destination; the release
/// grant is signed by the source. Each has its own signature namespace.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct HandoffProof {
    pub(crate) identity: TransferIdentity,
    pub(crate) digest: SnapshotDigest,
    pub(crate) verification_id: Uuid,
    pub(crate) mapping_id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SignedHandoff {
    pub(crate) proof: HandoffProof,
    pub(crate) signature: String,
}

/// Only a durably cancelled source with a saved seal can certify disposal.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CancellationProof {
    pub(crate) identity: TransferIdentity,
    pub(crate) digest: SnapshotDigest,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SignedCancellation {
    pub(crate) proof: CancellationProof,
    pub(crate) signature: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PeerHello {
    pub(crate) nonce: Uuid,
    pub(crate) source: Uuid,
    pub(crate) target: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) repository: Option<TransferRepository>,
    #[serde(default, skip_serializing_if = "MoveCodexVersion::is_legacy")]
    pub(crate) codex_version: MoveCodexVersion,
    /// A signed purpose: this session cannot check, prepare or activate a
    /// move, and makes no claim about the target's native release.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) cancellation_only: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SignedPeerHello {
    pub(crate) proof: PeerHello,
    pub(crate) signature: String,
}

/// Immutable, local-only part of a mapping. Only the mapping ID is sent
/// back to the source; repository paths and the profile stay on the target.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TargetMapping {
    pub(crate) id: Uuid,
    pub(crate) repository_id: String,
    pub(crate) name: String,
    pub(crate) anchor: String,
    pub(crate) head: String,
    pub(crate) cwd: PathBuf,
    pub(crate) thread_id: Option<String>,
}
