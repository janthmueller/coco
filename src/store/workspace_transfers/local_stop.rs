use std::collections::HashSet;

use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use super::{Store, StoreError, require_quiescent};
use crate::domain::remote_worker::Stage;
use crate::domain::transfer_stop::{
    ScopeIdentity, SourceStop, StopBoundary, TransferStopIntent, UnusedPlacement,
    UnusedStopBoundary,
};
use crate::store::{json_to_sql_error, now_ms};

type Result<T> = std::result::Result<T, StoreError>;

impl Store {
    pub(crate) fn unused_transfer_boundary(
        &self,
        workspace: &str,
    ) -> Result<Option<UnusedStopBoundary>> {
        unused_boundary(&*self.lock()?, workspace)
    }

    /// Read evidence for cleanup without reopening the stop-dispatch path.
    pub(crate) fn acknowledged_source_stop(
        &self,
        transfer: Uuid,
        workspace: &str,
    ) -> Result<TransferStopIntent> {
        let connection = self.lock()?;
        let (stop, scope) = connection
            .query_row(
                "SELECT stop_id, local_stop_scope FROM workspace_transfers
             WHERE transfer_id = ?1 AND workspace_id = ?2 AND phase = 'source_released'
               AND activation_receipt IS NOT NULL AND local_stop_confirmed_at_ms IS NOT NULL",
                params![transfer.to_string(), workspace],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
            .ok_or(StoreError::WorkspaceTransferConflict)?;
        decode(transfer, workspace.to_owned(), &stop, &scope)
    }

    pub(crate) fn protected_workspace_executors(&self) -> Result<HashSet<String>> {
        let connection = self.lock()?;
        let mut statement = connection
            .prepare("SELECT workspace_id FROM workspace_transfers WHERE holds_workspace = 1
               UNION SELECT workspace_id FROM workspace_home_execution WHERE stop_scope IS NOT NULL")?;
        Ok(statement
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn source_stop(&self, transfer: Uuid, workspace: &str) -> Result<SourceStop> {
        let connection = self.lock()?;
        let row = connection
            .query_row(
                "SELECT phase, stop_id, local_stop_scope, local_stop_confirmed_at_ms
             FROM workspace_transfers WHERE transfer_id = ?1 AND workspace_id = ?2",
                params![transfer.to_string(), workspace],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                    ))
                },
            )
            .optional()?
            .ok_or(StoreError::WorkspaceTransferConflict)?;
        match row {
            (phase, None, None, None) if phase == "source_held" => Ok(SourceStop::Held),
            (phase, Some(stop), Some(scope), confirmation)
                if phase == "source_draining"
                    || (phase == "source_sealed" && confirmation.is_some()) =>
            {
                let intent = decode(transfer, workspace.to_owned(), &stop, &scope)?;
                Ok(if confirmation.is_some() {
                    SourceStop::Confirmed(intent)
                } else {
                    SourceStop::Pending(intent)
                })
            }
            _ => Err(StoreError::WorkspaceTransferConflict),
        }
    }

    pub(crate) fn begin_local_transfer_stop(
        &self,
        transfer: Uuid,
        workspace: &str,
        scope: ScopeIdentity,
    ) -> Result<TransferStopIntent> {
        self.begin_transfer_stop(transfer, workspace, scope.into())
    }

    pub(crate) fn begin_transfer_stop(
        &self,
        transfer: Uuid,
        workspace: &str,
        boundary: StopBoundary,
    ) -> Result<TransferStopIntent> {
        self.transfer_transaction(|transaction| {
            require_quiescent(transaction, workspace)?;
            require_source_boundary(transaction, workspace, Some(&boundary))?;
            let intent = TransferStopIntent {
                workspace_id: workspace.to_owned(), transfer_id: transfer, stop_id: Uuid::new_v4(), boundary,
            };
            let changed = transaction.execute(
                "UPDATE workspace_transfers SET phase = 'source_draining', stop_id = ?3, local_stop_scope = ?4
                 WHERE transfer_id = ?1 AND workspace_id = ?2 AND phase = 'source_held'",
                params![transfer.to_string(), workspace, intent.stop_id.to_string(), encode(&intent.boundary)?],
            )?;
            require_one(changed)?;
            Ok(intent)
        })
    }

    pub(crate) fn pending_transfer_stops(&self) -> Result<Vec<TransferStopIntent>> {
        let connection = self.lock()?;
        let mut statement = connection.prepare(
            "SELECT transfer_id, workspace_id, stop_id, local_stop_scope FROM workspace_transfers
             WHERE phase = 'source_draining' AND local_stop_scope IS NOT NULL AND local_stop_confirmed_at_ms IS NULL
             ORDER BY transfer_id",
        )?;
        let mut rows = statement.query([])?;
        let mut intents = Vec::new();
        while let Some(row) = rows.next()? {
            let transfer = Uuid::parse_str(&row.get::<_, String>(0)?)
                .map_err(|_| StoreError::WorkspaceTransferConflict)?;
            intents.push(decode(
                transfer,
                row.get(1)?,
                &row.get::<_, String>(2)?,
                &row.get::<_, String>(3)?,
            )?);
        }
        Ok(intents)
    }

    /// Accepts only the exact durably dispatched intent. The coordinator is
    /// the trust boundary: it calls this only after a positive observation.
    pub(crate) fn confirm_transfer_stop(&self, intent: &TransferStopIntent) -> Result<()> {
        self.transfer_transaction(|transaction| {
            require_one(transaction.execute(
                "UPDATE workspace_transfers SET local_stop_confirmed_at_ms = COALESCE(local_stop_confirmed_at_ms, ?5)
                 WHERE transfer_id = ?1 AND workspace_id = ?2 AND stop_id = ?3
                   AND local_stop_scope = ?4 AND (phase = 'source_draining'
                     OR (phase = 'source_sealed' AND local_stop_confirmed_at_ms IS NOT NULL))",
                params![intent.transfer_id.to_string(), intent.workspace_id, intent.stop_id.to_string(), encode(&intent.boundary)?, now_ms()],
            )?)?;
            match &intent.boundary {
                StopBoundary::Worker(boundary) => super::super::remote_worker::confirm_worker_transfer_stop(transaction, &intent.workspace_id, boundary)?,
                StopBoundary::Unused(_) => require_source_boundary(transaction, &intent.workspace_id, Some(&intent.boundary))?,
                StopBoundary::Home(_) => (),
            }
            Ok(())
        })
    }
}

pub(super) fn require_source_boundary(
    connection: &rusqlite::Connection,
    workspace: &str,
    boundary: Option<&StopBoundary>,
) -> Result<()> {
    let matched = match boundary {
        Some(StopBoundary::Unused(expected)) => {
            unused_boundary(connection, workspace)?.as_ref() == Some(expected)
        }
        Some(StopBoundary::Worker(expected)) => {
            super::super::remote_worker::route(connection, workspace)?
                .is_some_and(|route| expected.matches(&route))
        }
        Some(StopBoundary::Home(_)) | None => {
            super::super::remote_worker::route(connection, workspace)?.is_none()
        }
    };
    if !matched {
        return Err(StoreError::WorkspaceTransferConflict);
    }
    Ok(())
}

fn unused_boundary(
    connection: &rusqlite::Connection,
    workspace: &str,
) -> Result<Option<UnusedStopBoundary>> {
    // A missing (pre-admission-ledger) row is not proof. An assignment
    // revision may reset home_admitted after earlier execution, so require
    // the original placement and its explicit creation-time evidence.
    let initial: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM workspace_worker_assignment_state
                       WHERE workspace_id = ?1 AND revision IS NULL
                         AND assigned_remote IS NULL AND home_admitted = 0)
         AND NOT EXISTS(SELECT 1 FROM workspace_home_execution WHERE workspace_id = ?1)
         AND NOT EXISTS(SELECT 1 FROM workspace_worker_parked_attempts WHERE workspace_id = ?1)",
        [workspace],
        |row| row.get(0),
    )?;
    if !initial {
        return Ok(None);
    }
    let never_admitted = match super::super::remote_worker::route(connection, workspace)? {
        None => UnusedPlacement::Home,
        Some(route)
            if route.attempt.is_none_or(|attempt| {
                attempt.stage == Stage::Planned && attempt.generation.get() == 1
            }) =>
        {
            UnusedPlacement::Worker {
                binding: route.placement,
                planned: route.attempt,
            }
        }
        Some(_) => return Ok(None),
    };
    Ok(Some(UnusedStopBoundary { never_admitted }))
}

fn encode(boundary: &StopBoundary) -> Result<String> {
    serde_json::to_string(boundary).map_err(json_to_sql_error)
}

fn decode(
    transfer_id: Uuid,
    workspace_id: String,
    stop: &str,
    scope: &str,
) -> Result<TransferStopIntent> {
    Ok(TransferStopIntent {
        transfer_id,
        workspace_id,
        stop_id: Uuid::parse_str(stop).map_err(|_| StoreError::WorkspaceTransferConflict)?,
        boundary: serde_json::from_str(scope).map_err(json_to_sql_error)?,
    })
}

fn require_one(changed: usize) -> Result<()> {
    if changed != 1 {
        return Err(StoreError::WorkspaceTransferConflict);
    }
    Ok(())
}
