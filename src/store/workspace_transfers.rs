//! Workspace authority is independent of runtime, availability and Git state.
//! A workspace can still have an open worktree while its authority is held.

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior};
use uuid::Uuid;

use super::remote_worker::durable;
use super::{Store, StoreError};

mod cancellation;
mod cleanup;
mod handoff;
mod local_stop;
mod recovery;
mod source;
mod target;

pub(crate) use cleanup::{SourceCleanup, SourceCleanupBinding};
pub(crate) use target::TargetStage;

#[cfg(test)]
mod proof;

const HELD_TRANSFERS: &str =
    "SELECT workspace_id, transfer_id, phase, activation_receipt IS NOT NULL
     FROM workspace_transfers WHERE holds_workspace = 1 AND NOT EXISTS
       (SELECT 1 FROM workspace_transfer_source_cleanup c
        WHERE c.transfer_id = workspace_transfers.transfer_id AND c.removed = 1)";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkspaceTransferHold {
    Unconfirmed(Uuid),
    Cleanup(Uuid),
    Incoming,
}

impl Store {
    pub(crate) fn require_workspace_authority(&self, id: &str) -> Result<(), StoreError> {
        let connection = self.lock()?;
        require(&connection, id)
    }

    pub(crate) fn has_workspace_transfer_holds(&self) -> Result<bool, StoreError> {
        let connection = self.lock()?;
        Ok(
            connection.query_row(&format!("SELECT EXISTS({HELD_TRANSFERS})"), [], |row| {
                row.get(0)
            })?,
        )
    }

    pub(crate) fn workspace_transfer_holds(
        &self,
    ) -> Result<HashMap<String, WorkspaceTransferHold>, StoreError> {
        let connection = self.lock()?;
        let mut statement = connection.prepare(HELD_TRANSFERS)?;
        Ok(statement
            .query_map([], |row| Ok((row.get(0)?, map_hold(row)?)))?
            .collect::<Result<_, _>>()?)
    }

    pub(crate) fn workspace_transfer_hold(
        &self,
        workspace: &str,
    ) -> Result<Option<WorkspaceTransferHold>, StoreError> {
        let connection = self.lock()?;
        Ok(connection
            .query_row(
                &format!("{HELD_TRANSFERS} AND workspace_id = ?1"),
                [workspace],
                map_hold,
            )
            .optional()?)
    }

    fn transfer_transaction<T>(
        &self,
        update: impl FnOnce(&Transaction<'_>) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let mut connection = self.lock()?;
        durable(&mut connection, |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let result = update(&transaction)?;
            transaction.commit()?;
            Ok(result)
        })
    }
}

fn map_hold(row: &Row<'_>) -> rusqlite::Result<WorkspaceTransferHold> {
    if row.get::<_, String>(2)?.starts_with("target_") {
        return Ok(WorkspaceTransferHold::Incoming);
    }
    let id = row.get::<_, String>(1)?.parse::<Uuid>().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(if row.get(3)? {
        WorkspaceTransferHold::Cleanup(id)
    } else {
        WorkspaceTransferHold::Unconfirmed(id)
    })
}

pub(super) fn require_quiescent(
    connection: &Connection,
    workspace: &str,
) -> Result<(), StoreError> {
    let quiet: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM workspaces WHERE id = ?1 AND lifecycle = 'ready'
                        AND availability = 'open' AND active_turn_id IS NULL)
         AND NOT EXISTS (SELECT 1 FROM operations WHERE workspace_id = ?1
           AND (state IN ('dispatching','uncertain') OR (state = 'accepted' AND terminal_status IS NULL)))",
        [workspace],
        |row| row.get(0),
    )?;
    if !quiet {
        return Err(StoreError::WorkspaceTransferConflict);
    }
    super::hooks::require_no_unconfirmed_hook_execution(connection, workspace)
}

pub(super) fn require(connection: &Connection, id: &str) -> Result<(), StoreError> {
    super::remote_worker::require_no_home_stop(connection, id)?;
    require_transfer_authority(connection, id)
}

pub(super) fn require_transfer_authority(
    connection: &Connection,
    id: &str,
) -> Result<(), StoreError> {
    let held: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM workspace_transfers
                       WHERE workspace_id = ?1 AND holds_workspace = 1)
             OR EXISTS(SELECT 1 FROM workspace_transfer_target_cancellations WHERE workspace_id = ?1)",
        [id],
        |row| row.get(0),
    )?;
    if held {
        return Err(StoreError::WorkspaceTransferHeld);
    }
    Ok(())
}
