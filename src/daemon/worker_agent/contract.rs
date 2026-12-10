//! Private, one-request worker control contract. These are not CoCo RPC or MCP DTOs.

use std::num::NonZeroU32;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::diagnostics::CheckoutInspection;
use crate::domain::runtime::{WorkspaceResourceControllerStatus, WorkspaceResourcePolicySnapshot};

pub(in crate::daemon) const VERSION: u16 = 1;
pub(in crate::daemon) const MAX_FRAME: usize = 16 * 1024;
pub(in crate::daemon) const MAX_RESOURCE_ATTEMPTS: usize = 32;

/// Native executor releases proven against the same release on the Home.
/// Omission is the old 0.171.0 contract, never a request to auto-detect.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::daemon) enum CodexVersion {
    #[default]
    #[serde(rename = "0.171.0")]
    V171,
    #[serde(rename = "0.175.0")]
    V175,
}

impl CodexVersion {
    pub(in crate::daemon) const SUPPORTED: &str = "0.171.0 or 0.175.0";

    pub(in crate::daemon) fn from_release(version: Option<&str>) -> Option<Self> {
        [Self::V171, Self::V175]
            .into_iter()
            .find(|candidate| Some(candidate.release()) == version)
    }

    pub(in crate::daemon) const fn release(self) -> &'static str {
        match self {
            Self::V171 => "0.171.0",
            Self::V175 => "0.175.0",
        }
    }

    pub(super) const fn is_legacy(&self) -> bool {
        matches!(self, Self::V171)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::daemon) struct Attempt {
    pub(in crate::daemon) worker: Uuid,
    pub(in crate::daemon) coordinator: Uuid,
    pub(in crate::daemon) workspace: Uuid,
    pub(in crate::daemon) generation: NonZeroU32,
    pub(in crate::daemon) ticket: Uuid,
}

impl Attempt {
    #[cfg(target_os = "linux")]
    pub(super) fn unit(self) -> String {
        format!(
            "coco-worker-{}-{}-{}-{}.service",
            self.worker.simple(),
            self.workspace.simple(),
            self.generation,
            self.ticket.simple()
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[repr(i64)]
pub(in crate::daemon) enum Phase {
    Reserved = 0,
    Admitted = 1,
    Revoked = 2,
    Stopped = 3,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::daemon) struct SharedPaths {
    pub(in crate::daemon) worktree: PathBuf,
    pub(in crate::daemon) common_dir: PathBuf,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::daemon) struct CheckoutExpectation {
    pub(in crate::daemon) paths: SharedPaths,
    // None represents detached HEAD, not a path-only check.
    pub(in crate::daemon) branch_name: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::daemon) struct ResourceReading {
    pub(in crate::daemon) attempt: Attempt,
    pub(in crate::daemon) identity: [u64; 2],
    pub(in crate::daemon) monotonic_usec: u64,
    pub(in crate::daemon) memory_bytes: Option<u64>,
    pub(in crate::daemon) processes: Option<u32>,
    pub(in crate::daemon) tasks: Option<u64>,
    pub(in crate::daemon) cpu_usec: Option<u64>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::daemon) struct LaunchSpec {
    pub(in crate::daemon) paths: SharedPaths,
    pub(in crate::daemon) witness: Uuid,
    pub(in crate::daemon) auth_sha256: String,
    // Not accepted in Reserve; the Worker adds this to the durable spec at
    // its one-shot Start boundary. None preserves existing ledger rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::daemon) resource_policy: Option<WorkspaceResourcePolicySnapshot>,
    // Frozen with the one-shot Start, not with the repeatable reservation.
    #[serde(default, skip_serializing_if = "CodexVersion::is_legacy")]
    pub(in crate::daemon) codex_version: CodexVersion,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::daemon) struct Request {
    pub(in crate::daemon) version: u16,
    pub(in crate::daemon) id: Uuid,
    pub(in crate::daemon) worker: Uuid,
    // Reserve, Start and Inspect use this exact native version. Preserve
    // the original frame for 0.171.0; older helpers reject an unknown field.
    #[serde(default, skip_serializing_if = "CodexVersion::is_legacy")]
    pub(in crate::daemon) codex_version: CodexVersion,
    pub(in crate::daemon) action: Action,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::daemon) enum Action {
    Hello,
    DiagnosePaths {
        checkout: Option<CheckoutExpectation>,
    },
    ObserveResources {
        attempts: Vec<Attempt>,
    },
    ObserveResourcePolicy {
        attempt: Option<Attempt>,
    },
    CheckShare {
        paths: SharedPaths,
        nonce: Uuid,
    },
    Reserve {
        attempt: Attempt,
        spec: LaunchSpec,
    },
    Inspect {
        attempt: Attempt,
    },
    InspectStop {
        attempt: Attempt,
    },
    Start {
        attempt: Attempt,
        #[serde(
            rename = "resourcePolicy",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        resource_policy: Option<WorkspaceResourcePolicySnapshot>,
    },
    Stop {
        attempt: Attempt,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::daemon) struct Reply {
    pub(in crate::daemon) version: u16,
    pub(in crate::daemon) id: Uuid,
    pub(in crate::daemon) worker: Uuid,
    pub(in crate::daemon) outcome: Result<Response, Rejection>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::daemon) struct BridgeRequest {
    pub(in crate::daemon) version: u16,
    pub(in crate::daemon) id: Uuid,
    pub(in crate::daemon) attempt: Attempt,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::daemon) enum Response {
    ProvenWorker,
    CheckoutInspected {
        inspection: CheckoutInspection,
    },
    ResourcesObserved {
        readings: Vec<ResourceReading>,
    },
    ResourcePolicyObserved {
        status: WorkspaceResourceControllerStatus,
    },
    SharedPathsSeen,
    BridgeReady,
    Runtime {
        phase: Phase,
        port: Option<u16>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::daemon) enum Rejection {
    WrongVersion,
    WorkerUnavailable,
    BindingRejected,
    CodexVersionMismatch,
    OperationUnconfirmed,
}
