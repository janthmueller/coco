//! Read counters only for the exact admitted Worker service.

use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

use futures_util::{StreamExt, stream};
use rustix::time::{ClockId, clock_gettime};
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use super::contract::{Attempt, MAX_RESOURCE_ATTEMPTS, Rejection, ResourceReading, Response};
use super::ledger::Ledger;
use super::{state, systemd};
use crate::daemon::execution::{read_cgroup_metrics, verify_configured_policy};
use crate::domain::runtime::{
    WorkspaceResourceCapabilities, WorkspaceResourceControllerBackend,
    WorkspaceResourceControllerStatus, WorkspaceRuntimeState,
};

const BATCH_BUDGET: Duration = Duration::from_secs(1);
const PARALLEL_CHECKS: usize = 4;

pub(super) async fn observe_policy(
    ledger: &Path,
    worker: Uuid,
    attempt: Option<Attempt>,
) -> Result<Response, Rejection> {
    if attempt.is_some_and(|attempt| attempt.worker != worker) {
        return Err(Rejection::BindingRejected);
    }
    state::require_private_ledger(ledger).map_err(|_| Rejection::WorkerUnavailable)?;
    let ledger =
        Ledger::open_read_only(ledger, worker).map_err(|_| Rejection::WorkerUnavailable)?;
    let controllers = systemd::resource_controllers()
        .await
        .map_err(|_| Rejection::OperationUnconfirmed)?;
    let mut status = WorkspaceResourceControllerStatus {
        capabilities: policy_capabilities(&controllers),
        runtime_state: WorkspaceRuntimeState::Inactive,
        applied_policy: None,
    };
    if let Some(attempt) = attempt {
        status.runtime_state = WorkspaceRuntimeState::Unconfirmed;
        if let Some(cgroup) = ledger.resource_cgroup(attempt).ok().flatten()
            && systemd::live(&attempt.unit(), &cgroup)
                .await
                .unwrap_or(false)
            && let Some(identity) = directory_identity(&cgroup)
            && let Ok(spec) = ledger.spec(attempt)
        {
            let applied = spec
                .resource_policy
                .filter(|snapshot| verify_configured_policy(&cgroup, &snapshot.policy).is_ok());
            if ledger.resource_cgroup(attempt).ok().flatten().as_ref() == Some(&cgroup)
                && directory_identity(&cgroup) == Some(identity)
                && systemd::populated(&cgroup).unwrap_or(false)
            {
                status.runtime_state = WorkspaceRuntimeState::Running;
                status.applied_policy = applied;
            }
        }
    }
    Ok(Response::ResourcePolicyObserved { status })
}

fn policy_capabilities(controllers: &str) -> WorkspaceResourceCapabilities {
    let has = |controller| {
        controllers
            .split_whitespace()
            .any(|name| name == controller)
    };
    WorkspaceResourceCapabilities {
        backend: WorkspaceResourceControllerBackend::SystemdCgroupV2,
        dynamic_updates: false,
        memory_high: has("memory"),
        memory_max: has("memory"),
        cpu_max: has("cpu"),
        cpu_weight: has("cpu"),
        tasks_max: has("pids"),
    }
}

pub(super) async fn observe(
    ledger: &Path,
    worker: Uuid,
    attempts: Vec<Attempt>,
) -> Result<Response, Rejection> {
    if attempts.is_empty()
        || attempts.len() > MAX_RESOURCE_ATTEMPTS
        || attempts.iter().any(|attempt| attempt.worker != worker)
        || attempts
            .iter()
            .map(|a| a.workspace)
            .collect::<HashSet<_>>()
            .len()
            != attempts.len()
    {
        return Err(Rejection::BindingRejected);
    }
    let deadline = Instant::now() + BATCH_BUDGET;
    state::require_private_ledger(ledger).map_err(|_| Rejection::WorkerUnavailable)?;
    let ledger =
        Ledger::open_read_only(ledger, worker).map_err(|_| Rejection::WorkerUnavailable)?;
    let mut pending = stream::iter(attempts)
        .map(|attempt| read_attempt(&ledger, attempt))
        .buffer_unordered(PARALLEL_CHECKS);
    let mut readings = Vec::new();
    while let Ok(Some(reading)) = timeout_at(deadline, pending.next()).await {
        readings.extend(reading);
    }
    Ok(Response::ResourcesObserved { readings })
}

async fn read_attempt(ledger: &Ledger, attempt: Attempt) -> Option<ResourceReading> {
    let cgroup = ledger.resource_cgroup(attempt).ok()??;
    if !systemd::live(&attempt.unit(), &cgroup).await.ok()? {
        return None;
    }
    read_confirmed_cgroup(ledger, attempt, &cgroup)
}

pub(super) fn read_confirmed_cgroup(
    ledger: &Ledger,
    attempt: Attempt,
    cgroup: &Path,
) -> Option<ResourceReading> {
    let identity = directory_identity(cgroup)?;
    let metrics = read_cgroup_metrics(cgroup);
    let monotonic_usec = monotonic_usec()?;
    if metrics.memory_bytes.is_none()
        && metrics.processes.is_none()
        && metrics.tasks.is_none()
        && metrics.cpu_usec.is_none()
    {
        return None;
    }
    if ledger.resource_cgroup(attempt).ok()?? != cgroup
        || directory_identity(cgroup)? != identity
        || !systemd::populated(cgroup).ok()?
    {
        return None;
    }
    Some(ResourceReading {
        attempt,
        identity,
        monotonic_usec,
        memory_bytes: metrics.memory_bytes,
        processes: metrics.processes,
        tasks: metrics.tasks,
        cpu_usec: metrics.cpu_usec,
    })
}

fn directory_identity(path: &Path) -> Option<[u64; 2]> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    metadata.is_dir().then(|| [metadata.dev(), metadata.ino()])
}

fn monotonic_usec() -> Option<u64> {
    let now = clock_gettime(ClockId::Monotonic);
    u64::try_from(now.tv_sec)
        .ok()?
        .checked_mul(1_000_000)?
        .checked_add(u64::try_from(now.tv_nsec).ok()? / 1_000)
}
