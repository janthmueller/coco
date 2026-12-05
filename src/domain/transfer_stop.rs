//! Durable identity needed to observe a stopped transfer source.
//! These are internal values, not caller-supplied stop receipts.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::remote_worker::{Attempt, Placement, Route, Stage};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScopeIdentity {
    pub(crate) kernel: KernelIdentity,
    pub(crate) unit: String,
    pub(crate) path: PathBuf,
    pub(crate) group: FileIdentity,
    pub(crate) invocation: Uuid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileIdentity {
    pub(crate) device: u64,
    pub(crate) inode: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct KernelIdentity {
    pub(crate) boot: Uuid,
    pub(crate) namespace: FileIdentity,
    pub(crate) cgroup_mount: FileIdentity,
    pub(crate) uid: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(target_os = "linux"),
    allow(
        dead_code,
        reason = "only Linux produces exact scope observations today"
    )
)]
pub(crate) enum ScopeObservation {
    Running,
    Stopped,
    Replaced,
    Unconfirmed,
}

// Keep the existing Home and Worker JSON for replaying older receipts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum StopBoundary {
    Home(ScopeIdentity),
    Worker(WorkerStopBoundary),
    Unused(UnusedStopBoundary),
}

impl From<ScopeIdentity> for StopBoundary {
    fn from(value: ScopeIdentity) -> Self {
        Self::Home(value)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkerStopBoundary {
    pub(crate) placement: Placement,
    pub(crate) attempt: Attempt,
}

impl WorkerStopBoundary {
    pub(crate) fn dispatched(route: Route) -> Option<Self> {
        let attempt = route
            .attempt
            .filter(|attempt| attempt.stage != Stage::Planned)?;
        Some(Self {
            placement: route.placement,
            attempt,
        })
    }

    pub(crate) fn matches(&self, route: &Route) -> bool {
        self.placement == route.placement
            && self.attempt.stage != Stage::Planned
            && route.attempt.is_some_and(|attempt| {
                attempt == self.attempt
                    || attempt
                        == (Attempt {
                            stage: Stage::Stopped,
                            ..self.attempt
                        })
            })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UnusedStopBoundary {
    pub(crate) never_admitted: UnusedPlacement,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "placement", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum UnusedPlacement {
    Home,
    Worker {
        binding: Placement,
        planned: Option<Attempt>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TransferStopIntent {
    pub(crate) transfer_id: Uuid,
    pub(crate) workspace_id: String,
    pub(crate) stop_id: Uuid,
    pub(crate) boundary: StopBoundary,
}

#[derive(Debug)]
pub(crate) enum SourceStop {
    Held,
    Pending(TransferStopIntent),
    Confirmed(TransferStopIntent),
}
