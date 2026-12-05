use std::num::NonZeroU32;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use uuid::Uuid;

use super::{Store, StoreError, json_to_sql_error};
use crate::domain::remote_worker::{
    Assignment, Attempt, Installation, Placement, Route, Stage, WorkspaceRoute,
};
use crate::domain::transfer_stop::WorkerStopBoundary;

mod assignment;
pub(super) use assignment::{record_new_workspace, require_no_home_stop};

impl Store {
    pub(crate) fn remote_route(&self, workspace: &str) -> Result<Option<Route>, StoreError> {
        let connection = self.lock()?;
        route(&connection, workspace)
    }

    pub(crate) fn workspace_route(
        &self,
        workspace: &str,
    ) -> Result<Option<WorkspaceRoute>, StoreError> {
        let connection = self.lock()?;
        read_workspace_route(&connection, workspace)
    }

    pub(crate) fn require_no_remote_writer(&self, workspace: &str) -> Result<(), StoreError> {
        let connection = self.lock()?;
        require_no_remote_writer(&connection, workspace)
    }

    pub(crate) fn has_remote_workspaces(&self) -> Result<bool, StoreError> {
        Ok(self.lock()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM workspace_worker_routes)
                OR EXISTS(SELECT 1 FROM workspaces w LEFT JOIN workspace_worker_assignment_state a ON a.workspace_id = w.id
                    WHERE COALESCE(a.assigned_remote, json_type(w.context_json, '$.request.worker') IS NOT NULL))",
            [],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn plan_remote_attempt(&self, workspace: &str) -> Result<Attempt, StoreError> {
        let mut connection = self.lock()?;
        durable(&mut connection, |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            super::workspace_transfers::require(&transaction, workspace)?;
            let current =
                route(&transaction, workspace)?.ok_or(StoreError::RemoteWorkerConflict)?;
            let generation = match current.attempt {
                None => NonZeroU32::MIN,
                Some(attempt) if attempt.stage == Stage::Stopped => attempt
                    .generation
                    .checked_add(1)
                    .ok_or(StoreError::RemoteWorkerConflict)?,
                Some(attempt) => return Ok(attempt),
            };
            let attempt = Attempt {
                generation,
                ticket: Uuid::new_v4(),
                witness: Uuid::new_v4(),
                stage: Stage::Planned,
            };
            store_attempt(&transaction, workspace, attempt)?;
            transaction.commit()?;
            Ok(attempt)
        })
    }

    pub(crate) fn advance_remote_attempt(
        &self,
        workspace: &str,
        expected: Attempt,
        stage: Stage,
    ) -> Result<Attempt, StoreError> {
        self.advance_remote_attempt_guarded(workspace, expected, stage, None)
    }

    pub(crate) fn request_remote_start(
        &self,
        workspace: &str,
        expected: Attempt,
        policy_revision: u64,
    ) -> Result<Attempt, StoreError> {
        self.advance_remote_attempt_guarded(
            workspace,
            expected,
            Stage::Requested,
            Some(policy_revision),
        )
    }

    fn advance_remote_attempt_guarded(
        &self,
        workspace: &str,
        expected: Attempt,
        stage: Stage,
        policy_revision: Option<u64>,
    ) -> Result<Attempt, StoreError> {
        if !matches!(
            (expected.stage, stage),
            (Stage::Planned, Stage::Requested)
                | (Stage::Requested, Stage::Registered)
                | (Stage::Requested | Stage::Registered, Stage::Stopped)
        ) {
            return Err(StoreError::RemoteWorkerConflict);
        }
        let mut connection = self.lock()?;
        durable(&mut connection, |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if stage != Stage::Stopped {
                super::workspace_transfers::require(&transaction, workspace)?;
            }
            let actual = route(&transaction, workspace)?.and_then(|route| route.attempt);
            if actual != Some(expected) {
                return Err(StoreError::RemoteWorkerConflict);
            }
            if let Some(expected) = policy_revision {
                let actual = super::resources::read_policy(&transaction, workspace)?.revision;
                if actual != expected {
                    return Err(StoreError::ResourcePolicyRevisionMismatch { expected, actual });
                }
            }
            let next = Attempt { stage, ..expected };
            store_attempt(&transaction, workspace, next)?;
            transaction.commit()?;
            Ok(next)
        })
    }

    // Until create and attach routing are reviewed together, exercise the
    // persistence seam with a real test workspace without exposing placement.
    #[cfg(test)]
    pub(crate) fn bind_remote_fixture(
        &self,
        workspace: &str,
        placement: &crate::domain::remote_worker::Placement,
    ) -> Result<(), StoreError> {
        let encoded = serde_json::to_string(placement).map_err(json_to_sql_error)?;
        let connection = self.lock()?;
        connection.execute("INSERT INTO workspace_worker_routes(workspace_id, placement) VALUES (?1, ?2) ON CONFLICT DO NOTHING", params![workspace, encoded])?;
        let saved = route(&connection, workspace)?.ok_or(StoreError::RemoteWorkerConflict)?;
        if saved.placement != *placement {
            return Err(StoreError::RemoteWorkerConflict);
        }
        Ok(())
    }
}

pub(super) fn require_no_remote_writer(
    connection: &Connection,
    workspace: &str,
) -> Result<(), StoreError> {
    if route(connection, workspace)?
        .and_then(|route| route.attempt)
        .is_some_and(|attempt| attempt.stage.requires_stop())
    {
        return Err(StoreError::RemoteExecutorStopRequired);
    }
    Ok(())
}

pub(super) fn confirm_worker_transfer_stop(
    connection: &Connection,
    workspace: &str,
    expected: &WorkerStopBoundary,
) -> Result<(), StoreError> {
    let attempt = route(connection, workspace)?
        .filter(|route| expected.matches(route))
        .and_then(|route| route.attempt)
        .ok_or(StoreError::WorkspaceTransferConflict)?;
    if attempt.stage != Stage::Stopped {
        store_attempt(
            connection,
            workspace,
            Attempt {
                stage: Stage::Stopped,
                ..attempt
            },
        )?;
    }
    Ok(())
}

// The worker may outlive coordinator power loss. Commit its dispatch intent
// with WAL sync before publishing any remote mutation. Restore ordinary local
// write settings while still holding the sole Store connection lock.
pub(super) fn durable<T>(
    connection: &mut Connection,
    operation: impl FnOnce(&mut Connection) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    let prior: i64 = connection.pragma_query_value(None, "synchronous", |row| row.get(0))?;
    connection.pragma_update(None, "synchronous", "FULL")?;
    let result = operation(connection);
    let restored = connection.pragma_update(None, "synchronous", prior);
    let value = result?;
    restored?;
    Ok(value)
}

pub(super) fn insert_placement(
    transaction: &rusqlite::Transaction<'_>,
    workspace: &crate::domain::Workspace,
    installation: &Installation,
) -> Result<(), StoreError> {
    let worktree = workspace
        .worktree_path
        .clone()
        .ok_or(StoreError::RemoteWorkerConflict)?;
    let common_dir: String = transaction.query_row(
        "SELECT git_common_dir FROM repositories WHERE id = ?1",
        [&workspace.repository_id],
        |row| row.get(0),
    )?;
    transaction.execute(
        "INSERT OR IGNORE INTO worker_route_authority (singleton, id) VALUES (1, ?1)",
        [Uuid::new_v4().to_string()],
    )?;
    let id: String = transaction.query_row(
        "SELECT id FROM worker_route_authority WHERE singleton = 1",
        [],
        |row| row.get(0),
    )?;
    let placement = Placement {
        name: installation.name.clone(),
        worker: installation.id,
        coordinator: Uuid::parse_str(&id).map_err(|_| StoreError::RemoteWorkerConflict)?,
        worktree,
        common_dir: common_dir.into(),
    };
    if !placement.worktree.is_absolute() || !placement.common_dir.is_absolute() {
        return Err(StoreError::RemoteWorkerConflict);
    }
    transaction.execute(
        "INSERT INTO workspace_worker_routes(workspace_id, placement) VALUES (?1, ?2)",
        params![
            workspace.id,
            serde_json::to_string(&placement).map_err(json_to_sql_error)?
        ],
    )?;
    Ok(())
}

pub(super) fn route(connection: &Connection, workspace: &str) -> Result<Option<Route>, StoreError> {
    match read_workspace_route(connection, workspace)? {
        Some(WorkspaceRoute::Worker(route)) => Ok(Some(route)),
        Some(WorkspaceRoute::Home) | None => Ok(None),
    }
}

fn read_workspace_route(
    connection: &Connection,
    workspace: &str,
) -> Result<Option<WorkspaceRoute>, StoreError> {
    // Anchor the read on the workspace so a concurrent delete does not turn
    // "no workspace" into "execution on home" in an older status snapshot.
    let row = connection
        .query_row(
            "SELECT r.placement, r.attempt,
                    CASE WHEN r.placement IS NULL THEN
                        COALESCE(a.assigned_remote, json_type(w.context_json, '$.request.worker') IS NOT NULL)
                    ELSE 0 END
             FROM workspaces w
             LEFT JOIN workspace_worker_routes r ON r.workspace_id = w.id
             LEFT JOIN workspace_worker_assignment_state a ON a.workspace_id = w.id
             WHERE w.id = ?1",
            [workspace],
            |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?, row.get::<_, bool>(2)?)),
        )
        .optional()?;
    let Some((placement, attempt, assigned_remote)) = row else {
        return Ok(None);
    };
    let Some(placement) = placement else {
        // Such a workspace could only have been created with a durable route.
        // Losing the row is not permission to start a local executor.
        if assigned_remote {
            return Err(StoreError::RemoteWorkerConflict);
        }
        return Ok(Some(WorkspaceRoute::Home));
    };
    Ok(Some(WorkspaceRoute::Worker(Route {
        placement: serde_json::from_str(&placement).map_err(json_to_sql_error)?,
        attempt: attempt
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(json_to_sql_error)?,
    })))
}

fn store_attempt(
    connection: &Connection,
    workspace: &str,
    attempt: Attempt,
) -> Result<(), StoreError> {
    let encoded = serde_json::to_string(&attempt).map_err(json_to_sql_error)?;
    let affected = connection.execute(
        "UPDATE workspace_worker_routes SET attempt = ?1 WHERE workspace_id = ?2",
        params![encoded, workspace],
    )?;
    if affected != 1 {
        return Err(StoreError::RemoteWorkerConflict);
    }
    Ok(())
}
