use super::*;
use crate::domain::remote_worker::{ExecutionPlacement, HomeExecution, HomeStop};
use crate::domain::transfer_stop::ScopeIdentity;

impl Store {
    pub(crate) fn worker_assignment(&self, workspace: &str) -> Result<Assignment, StoreError> {
        let connection = self.lock()?;
        read_assignment(&connection, workspace)
    }

    /// Record the containment used by all execution in this placement before
    /// dispatch. Unknown or uncontained history cannot become managed later.
    pub(crate) fn admit_home_execution(
        &self,
        workspace: &str,
        binding: Option<&str>,
    ) -> Result<Option<Uuid>, StoreError> {
        let mut connection = self.lock()?;
        crate::store::workspace_transfers::require(&connection, workspace)?;
        let state = read_assignment(&connection, workspace)?;
        match &state.placement {
            ExecutionPlacement::Worker(_) => return Err(StoreError::RemoteWorkerConflict),
            ExecutionPlacement::Home(HomeExecution::Unused) => {
                durable(&mut connection, |connection| {
                    let transaction =
                        connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                    // The transfer must not prove an unused placement while
                    // an earlier admission is still waiting to commit.
                    crate::store::workspace_transfers::require(&transaction, workspace)?;
                    if read_assignment(&transaction, workspace)? != state {
                        return Err(StoreError::RemoteWorkerConflict);
                    }
                    if transaction.execute(
                        "UPDATE workspace_worker_assignment_state SET home_admitted = 1 WHERE workspace_id = ?1",
                        [workspace],
                    )? != 1 {
                        return Err(StoreError::RemoteWorkerConflict);
                    }
                    if let Some(binding) = binding {
                        transaction.execute(
                            "INSERT INTO workspace_home_execution(workspace_id, binding) VALUES (?1, ?2)",
                            params![workspace, binding],
                        )?;
                    }
                    transaction.commit()?;
                    Ok(())
                })?;
            }
            ExecutionPlacement::Home(HomeExecution::Managed {
                binding: previous,
                stop: None,
            }) if Some(previous.as_str()) != binding => {
                durable(&mut connection, |connection| {
                    connection.execute(
                        "DELETE FROM workspace_home_execution WHERE workspace_id = ?1",
                        [workspace],
                    )?;
                    Ok(())
                })?;
            }
            ExecutionPlacement::Home(_) => (),
        }
        Ok(state.revision)
    }

    pub(crate) fn begin_home_assignment_stop(
        &self,
        workspace: &str,
        expected: &Assignment,
        scope: &ScopeIdentity,
    ) -> Result<HomeStop, StoreError> {
        if !matches!(
            expected.placement,
            ExecutionPlacement::Home(HomeExecution::Managed { stop: None, .. })
        ) {
            return Err(StoreError::RemoteWorkerConflict);
        }
        let mut connection = self.lock()?;
        durable(&mut connection, |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            require_assignment_quiescent(&transaction, workspace)?;
            if &read_assignment(&transaction, workspace)? != expected {
                return Err(StoreError::RemoteWorkerConflict);
            }
            let changed = transaction.execute(
                "UPDATE workspace_home_execution SET stop_scope = ?2 WHERE workspace_id = ?1 AND stop_scope IS NULL",
                params![workspace, serde_json::to_string(scope).map_err(json_to_sql_error)?],
            )?;
            if changed != 1 {
                return Err(StoreError::RemoteWorkerConflict);
            }
            transaction.commit()?;
            Ok(HomeStop {
                scope: scope.clone(),
                confirmed: false,
            })
        })
    }

    pub(crate) fn confirm_home_assignment_stop(
        &self,
        workspace: &str,
        scope: &ScopeIdentity,
    ) -> Result<(), StoreError> {
        let mut connection = self.lock()?;
        durable(&mut connection, |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            require_assignment_quiescent(&transaction, workspace)?;
            let changed = transaction.execute(
                "UPDATE workspace_home_execution SET stop_confirmed = 1 WHERE workspace_id = ?1 AND stop_scope = ?2",
                params![workspace, serde_json::to_string(scope).map_err(json_to_sql_error)?],
            )?;
            if changed != 1 {
                return Err(StoreError::RemoteWorkerConflict);
            }
            transaction.commit()?;
            Ok(())
        })
    }

    pub(crate) fn require_worker_assignment_quiescent(
        &self,
        workspace: &str,
    ) -> Result<(), StoreError> {
        let connection = self.lock()?;
        require_assignment_quiescent(&connection, workspace)
    }

    pub(crate) fn replace_worker_assignment(
        &self,
        workspace: &crate::domain::Workspace,
        expected: &Assignment,
        target: Option<&Installation>,
    ) -> Result<(), StoreError> {
        let mut connection = self.lock()?;
        durable(&mut connection, |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            require_assignment_quiescent(&transaction, &workspace.id)?;
            let actual = read_assignment(&transaction, &workspace.id)?;
            if &actual != expected || !fenced(&actual.placement) {
                return Err(StoreError::RemoteWorkerConflict);
            }
            require_no_remote_writer(&transaction, &workspace.id)?;
            if let ExecutionPlacement::Worker(route) = &actual.placement
                && let Some(attempt) = route.attempt
            {
                park_attempt(&transaction, &workspace.id, &route.placement, attempt)?;
            }
            transaction.execute(
                "DELETE FROM workspace_worker_routes WHERE workspace_id = ?1",
                [&workspace.id],
            )?;
            if let Some(installation) = target {
                insert_placement(&transaction, workspace, installation)?;
                restore_attempt(&transaction, &workspace.id, installation)?;
            }
            transaction.execute(
                "DELETE FROM workspace_home_execution WHERE workspace_id = ?1",
                [&workspace.id],
            )?;
            // Preserve the immutable create request for idempotent replay;
            // the explicit current-placement marker overrides its old choice.
            transaction.execute(
                "INSERT INTO workspace_worker_assignment_state(workspace_id, revision, assigned_remote, home_admitted)
                 VALUES (?1, ?2, ?3, 0)
                 ON CONFLICT(workspace_id) DO UPDATE SET revision = excluded.revision,
                 assigned_remote = excluded.assigned_remote, home_admitted = 0",
                params![workspace.id, Uuid::new_v4().to_string(), target.is_some()],
            )?;
            transaction.commit()?;
            Ok(())
        })
    }
}

fn read_assignment(connection: &Connection, workspace: &str) -> Result<Assignment, StoreError> {
    let (revision, home_admitted): (Option<String>, Option<bool>) = connection.query_row(
        "SELECT a.revision, a.home_admitted FROM workspaces w
         LEFT JOIN workspace_worker_assignment_state a ON a.workspace_id = w.id WHERE w.id = ?1",
        [workspace],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let revision = revision
        .as_deref()
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|_| StoreError::RemoteWorkerConflict)?;
    let placement = match route(connection, workspace)? {
        Some(worker) => ExecutionPlacement::Worker(worker),
        None if home_admitted == Some(false) => ExecutionPlacement::Home(HomeExecution::Unused),
        None => ExecutionPlacement::Home(read_home_execution(connection, workspace)?),
    };
    Ok(Assignment {
        placement,
        revision,
    })
}

fn read_home_execution(
    connection: &Connection,
    workspace: &str,
) -> Result<HomeExecution, StoreError> {
    let saved = connection.query_row(
        "SELECT binding, stop_scope, stop_confirmed FROM workspace_home_execution WHERE workspace_id = ?1",
        [workspace],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?, row.get::<_, bool>(2)?)),
    ).optional()?;
    let Some((binding, scope, confirmed)) = saved else {
        return Ok(HomeExecution::Unverified);
    };
    let stop = scope
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(json_to_sql_error)?
        .map(|scope| Box::new(HomeStop { scope, confirmed }));
    Ok(HomeExecution::Managed { binding, stop })
}

fn fenced(placement: &ExecutionPlacement) -> bool {
    match placement {
        ExecutionPlacement::Worker(_) | ExecutionPlacement::Home(HomeExecution::Unused) => true,
        ExecutionPlacement::Home(HomeExecution::Managed {
            stop: Some(stop), ..
        }) => stop.confirmed,
        ExecutionPlacement::Home(_) => false,
    }
}

pub(in crate::store) fn require_no_home_stop(
    connection: &Connection,
    workspace: &str,
) -> Result<(), StoreError> {
    let held: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM workspace_home_execution WHERE workspace_id = ?1 AND stop_scope IS NOT NULL)",
        [workspace], |row| row.get(0),
    )?;
    if held {
        return Err(StoreError::HomeExecutionStopPending);
    }
    Ok(())
}

pub(in crate::store) fn record_new_workspace(
    connection: &Connection,
    workspace: &str,
) -> Result<(), StoreError> {
    connection.execute(
        "INSERT INTO workspace_worker_assignment_state(workspace_id, home_admitted) VALUES (?1, 0)",
        [workspace],
    )?;
    Ok(())
}

fn require_assignment_quiescent(
    connection: &Connection,
    workspace: &str,
) -> Result<(), StoreError> {
    use crate::store::workspace_transfers::{require_quiescent, require_transfer_authority};
    require_transfer_authority(connection, workspace)?;
    require_quiescent(connection, workspace).map_err(|error| match error {
        StoreError::WorkspaceTransferConflict => StoreError::WorkerAssignmentBusy,
        error => error,
    })
}

// Each installation expects consecutive generations. A Planned reservation
// might already exist remotely; return with the same ticket and witness.
fn park_attempt(
    connection: &Connection,
    workspace: &str,
    placement: &Placement,
    attempt: Attempt,
) -> Result<(), StoreError> {
    connection.execute(
        "INSERT INTO workspace_worker_parked_attempts(workspace_id, installation, placement, attempt)
         VALUES (?1, ?2, ?3, ?4)",
        params![workspace, placement.worker.to_string(), serde_json::to_string(placement).map_err(json_to_sql_error)?,
            serde_json::to_string(&attempt).map_err(json_to_sql_error)?],
    )?;
    Ok(())
}

fn restore_attempt(
    connection: &Connection,
    workspace: &str,
    installation: &Installation,
) -> Result<(), StoreError> {
    let parked = connection.query_row(
        "SELECT placement, attempt FROM workspace_worker_parked_attempts WHERE workspace_id = ?1 AND installation = ?2",
        params![workspace, installation.id.to_string()],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    ).optional()?;
    if let Some((placement, attempt)) = parked {
        let current = route(connection, workspace)?
            .ok_or(StoreError::RemoteWorkerConflict)?
            .placement;
        let previous: Placement = serde_json::from_str(&placement).map_err(json_to_sql_error)?;
        if previous.worker != current.worker
            || previous.coordinator != current.coordinator
            || previous.worktree != current.worktree
            || previous.common_dir != current.common_dir
        {
            return Err(StoreError::RemoteWorkerConflict);
        }
        store_attempt(
            connection,
            workspace,
            serde_json::from_str(&attempt).map_err(json_to_sql_error)?,
        )?;
        connection.execute("DELETE FROM workspace_worker_parked_attempts WHERE workspace_id = ?1 AND installation = ?2",
            params![workspace, installation.id.to_string()])?;
    }
    Ok(())
}
