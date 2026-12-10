use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

use super::{Store, StoreError, require, require_quiescent};
use crate::domain::Workspace;
use crate::domain::transfer_stop::{StopBoundary, TransferStopIntent};
use crate::domain::workspace_transfer::{
    Participant, SnapshotDigest, TransferDestination, TransferIdentity,
};
use crate::store::{json_to_sql_error, rows::require_workspace};

type Result<T> = std::result::Result<T, StoreError>;

impl Store {
    pub(crate) fn check_transfer_source_quiescence(&self, workspace: &str) -> Result<()> {
        let connection = self.lock()?;
        require(&connection, workspace)?;
        require_quiescent(&connection, workspace)
    }

    /// Replay never creates a previously cancelled hold or bypasses a conflict.
    pub(crate) fn has_source_reservation(
        &self,
        transfer: Uuid,
        workspace: &str,
        to: &TransferDestination,
    ) -> Result<Option<bool>> {
        let connection = self.lock()?;
        matching_reservation(&connection, transfer, workspace, to)
    }

    pub(crate) fn reserve_transfer_source(
        &self,
        transfer: Uuid,
        workspace: &Workspace,
        to: TransferDestination,
        boundary: Option<&StopBoundary>,
    ) -> Result<bool> {
        self.transfer_transaction(|transaction| {
            super::cancellation::require_not_cancelled(transaction, transfer)?;
            if let Some(reserved) = matching_reservation(transaction, transfer, &workspace.id, &to)?
            {
                return Ok(reserved);
            }
            require(transaction, &workspace.id)?;
            require_quiescent(transaction, &workspace.id)?;
            let saved = require_workspace(transaction, &workspace.id)?;
            if saved.repository_id != workspace.repository_id
                || saved.worktree_path != workspace.worktree_path
                || saved.codex_thread_id != workspace.codex_thread_id
            {
                return Err(StoreError::WorkspaceTransferConflict);
            }
            let coordinator = authority(transaction)?;
            super::local_stop::require_source_boundary(transaction, &workspace.id, boundary)?;
            if let Some(StopBoundary::Worker(expected)) = boundary
                && expected.placement.coordinator != coordinator
            {
                return Err(StoreError::WorkspaceTransferConflict);
            }
            if coordinator == to.coordinator_id
                || to.coordinator_id.is_nil()
                || to.workspace_id.is_nil()
                || transfer.is_nil()
                || to.repository.as_ref().is_some_and(|repo| !repo.is_valid())
            {
                return Err(StoreError::WorkspaceTransferConflict);
            }
            let intent = TransferIdentity {
                id: transfer,
                source: Participant {
                    coordinator,
                    workspace: workspace.id.clone(),
                },
                target: Participant {
                    coordinator: to.coordinator_id,
                    workspace: to.workspace_id.to_string(),
                },
                target_repository: to.repository,
                codex_version: to.codex_version,
            };
            transaction.execute(
                "INSERT INTO workspace_transfers(transfer_id, workspace_id, identity, phase)
                 VALUES (?1, ?2, ?3, 'source_held')",
                params![
                    transfer.to_string(),
                    workspace.id,
                    serde_json::to_string(&intent).map_err(json_to_sql_error)?
                ],
            )?;
            Ok(true)
        })
    }

    pub(crate) fn cancel_transfer_source(&self, transfer: Uuid, workspace: &str) -> Result<()> {
        self.transfer_transaction(|transaction| {
            let changed = transaction.execute(
                "UPDATE workspace_transfers SET phase = 'source_cancelled'
                 WHERE transfer_id = ?1 AND workspace_id = ?2
                   AND phase IN ('source_held', 'source_cancelled')",
                params![transfer.to_string(), workspace],
            )?;
            one(changed)
        })
    }

    /// The coordinator re-observed the exact stop under the repository lock.
    /// Serialize with release; neither transition can win after the other.
    pub(crate) fn cancel_stopped_transfer_source(&self, intent: &TransferStopIntent) -> Result<()> {
        self.transfer_transaction(|transaction| {
            require_quiescent(transaction, &intent.workspace_id)?;
            one(transaction.execute(
                "UPDATE workspace_transfers SET phase = 'source_cancelled', stop_id = NULL,
                    local_stop_scope = NULL, local_stop_confirmed_at_ms = NULL
                 WHERE transfer_id = ?1 AND workspace_id = ?2 AND stop_id = ?3 AND local_stop_scope = ?4
                    AND local_stop_confirmed_at_ms IS NOT NULL AND phase IN ('source_draining', 'source_sealed')",
                params![intent.transfer_id.to_string(), intent.workspace_id, intent.stop_id.to_string(),
                        serde_json::to_string(&intent.boundary).map_err(json_to_sql_error)?],
            )?)
        })
    }

    pub(crate) fn source_seal_inputs(
        &self,
        intent: &TransferStopIntent,
    ) -> Result<(TransferIdentity, Option<SnapshotDigest>)> {
        let connection = self.lock()?;
        let (identity, digest) = connection.query_row(
            "SELECT identity, snapshot_digest FROM workspace_transfers WHERE transfer_id = ?1
             AND workspace_id = ?2 AND stop_id = ?3 AND local_stop_scope = ?4
             AND local_stop_confirmed_at_ms IS NOT NULL AND phase IN ('source_draining', 'source_sealed')",
            params![intent.transfer_id.to_string(), intent.workspace_id, intent.stop_id.to_string(), serde_json::to_string(&intent.boundary).map_err(json_to_sql_error)?],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<Vec<u8>>>(1)?)),
        ).optional()?.ok_or(StoreError::WorkspaceTransferConflict)?;
        let identity: TransferIdentity =
            serde_json::from_str(&identity).map_err(json_to_sql_error)?;
        if identity.id != intent.transfer_id || identity.source.workspace != intent.workspace_id {
            return Err(StoreError::WorkspaceTransferConflict);
        }
        let digest = digest
            .map(|bytes| {
                bytes
                    .try_into()
                    .map_err(|_| StoreError::WorkspaceTransferConflict)
            })
            .transpose()?;
        Ok((identity, digest))
    }

    pub(crate) fn seal_local_transfer_source(
        &self,
        intent: &TransferStopIntent,
        digest: SnapshotDigest,
    ) -> Result<()> {
        self.transfer_transaction(|transaction| {
            require_quiescent(transaction, &intent.workspace_id)?;
            if matches!(&intent.boundary, StopBoundary::Unused(_)) {
                super::local_stop::require_source_boundary(transaction, &intent.workspace_id, Some(&intent.boundary))?;
            }
            super::super::remote_worker::require_no_remote_writer(transaction, &intent.workspace_id)?;
            one(transaction.execute(
                "UPDATE workspace_transfers SET phase = 'source_sealed', snapshot_digest = ?5
                 WHERE transfer_id = ?1 AND workspace_id = ?2 AND stop_id = ?3 AND local_stop_scope = ?4
                   AND local_stop_confirmed_at_ms IS NOT NULL AND phase = 'source_draining'
                   AND snapshot_digest IS NULL",
                params![intent.transfer_id.to_string(), intent.workspace_id, intent.stop_id.to_string(),
                        serde_json::to_string(&intent.boundary).map_err(json_to_sql_error)?, digest.as_slice()],
            )?)
        })
    }
}

fn matching_reservation(
    connection: &Connection,
    transfer: Uuid,
    workspace: &str,
    to: &TransferDestination,
) -> Result<Option<bool>> {
    let Some((encoded, phase)) = connection
        .query_row(
            "SELECT identity, phase FROM workspace_transfers WHERE transfer_id = ?1",
            [transfer.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let saved: TransferIdentity = serde_json::from_str(&encoded).map_err(json_to_sql_error)?;
    if !phase.starts_with("source_")
        || saved.id != transfer
        || saved.source.workspace != workspace
        || saved.target.coordinator != to.coordinator_id
        || saved.target.workspace != to.workspace_id.to_string()
        || saved.target_repository != to.repository
        || saved.codex_version != to.codex_version
    {
        return Err(StoreError::WorkspaceTransferConflict);
    }
    Ok(Some(phase != "source_cancelled"))
}

pub(super) fn authority(connection: &Connection) -> Result<Uuid> {
    connection.execute(
        "INSERT OR IGNORE INTO worker_route_authority (singleton, id) VALUES (1, ?1)",
        [Uuid::new_v4().to_string()],
    )?;
    read_authority(connection)?.ok_or(StoreError::WorkspaceTransferConflict)
}

pub(super) fn read_authority(connection: &Connection) -> Result<Option<Uuid>> {
    let id: Option<String> = connection
        .query_row(
            "SELECT id FROM worker_route_authority WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    id.map(|id| Uuid::parse_str(&id).map_err(|_| StoreError::WorkspaceTransferConflict))
        .transpose()
}

fn one(changed: usize) -> Result<()> {
    if changed == 1 {
        Ok(())
    } else {
        Err(StoreError::WorkspaceTransferConflict)
    }
}
