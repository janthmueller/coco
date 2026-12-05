//! Durable coordinator-side remote ownership; never contains bearer tokens.

use std::num::NonZeroU32;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::transfer_stop::ScopeIdentity;

pub(crate) fn valid_worker_name(name: &str) -> bool {
    let alphanumeric = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let bytes = name.as_bytes();
    name != "local"
        && bytes.len() <= 63
        && bytes.first().is_some_and(alphanumeric)
        && bytes.last().is_some_and(alphanumeric)
        && bytes.iter().all(|b| alphanumeric(b) || *b == b'-')
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Installation {
    pub(crate) name: String,
    pub(crate) id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkerRegistration {
    pub(crate) name: String,
    pub(crate) ssh: String,
    pub(crate) installation_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Placement {
    pub(crate) name: String,
    pub(crate) worker: Uuid,
    pub(crate) coordinator: Uuid,
    pub(crate) worktree: PathBuf,
    pub(crate) common_dir: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Stage {
    Planned,
    Requested,
    Registered,
    Stopped,
}

impl Stage {
    /// Start can only be sent after the durable Requested transition.
    pub(crate) const fn requires_stop(self) -> bool {
        matches!(self, Self::Requested | Self::Registered)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Attempt {
    pub(crate) generation: NonZeroU32,
    pub(crate) ticket: Uuid,
    pub(crate) witness: Uuid,
    pub(crate) stage: Stage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Route {
    pub(crate) placement: Placement,
    pub(crate) attempt: Option<Attempt>,
}

/// Placement of an existing workspace. An absent row is not a Home route.
pub(crate) enum WorkspaceRoute {
    Home,
    Worker(Route),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Assignment {
    pub(crate) placement: ExecutionPlacement,
    pub(crate) revision: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) enum ExecutionPlacement {
    Home(HomeExecution),
    Worker(Route),
}

/// Saved assignment only. An absent projection does not mean home execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum WorkspaceExecutionTarget {
    Home,
    Worker { name: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) enum HomeExecution {
    Unused,
    // Includes older state with no recorded containment support.
    Unverified,
    Managed {
        binding: String,
        stop: Option<Box<HomeStop>>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct HomeStop {
    pub(crate) scope: ScopeIdentity,
    pub(crate) confirmed: bool,
}
