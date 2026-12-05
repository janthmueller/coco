//! Retiring a target is a journal operation, not a filesystem deletion.

use std::path::PathBuf;

use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

use super::{
    Store, StoreError, TargetStage, handoff::MappedTarget, require_quiescent, source::authority,
};
use crate::domain::WorktreeMode;
use crate::domain::workspace_transfer::{CancellationProof, TransferIdentity};
use crate::store::{json_to_sql_error, path_text, rows};

type Result<T> = std::result::Result<T, StoreError>;

impl Store {
    pub(crate) fn committed_cancellation_proof(
        &self,
        transfer: Uuid,
        workspace: &str,
    ) -> Result<CancellationProof> {
        let connection = self.lock()?;
        let (identity, digest) = connection
            .query_row(
                "SELECT identity, snapshot_digest FROM workspace_transfers
             WHERE transfer_id = ?1 AND workspace_id = ?2 AND phase = 'source_cancelled'
                   AND snapshot_digest IS NOT NULL",
                params![transfer.to_string(), workspace],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?)),
            )
            .optional()?
            .ok_or(StoreError::WorkspaceTransferConflict)?;
        let identity: TransferIdentity =
            serde_json::from_str(&identity).map_err(json_to_sql_error)?;
        if identity.id != transfer || identity.source.workspace != workspace || !valid(&identity) {
            return Err(StoreError::WorkspaceTransferConflict);
        }
        Ok(CancellationProof {
            identity,
            digest: digest
                .try_into()
                .map_err(|_| StoreError::WorkspaceTransferConflict)?,
        })
    }

    pub(crate) fn require_transfer_not_cancelled(&self, transfer: Uuid) -> Result<()> {
        let connection = self.lock()?;
        require_not_cancelled(&connection, transfer)
    }

    /// The coordinator has verified the pinned source signature. Persist the
    /// refusal to restage this ID and release the provisional binding together.
    pub(crate) fn cancel_transfer_target(
        &self,
        proof: &CancellationProof,
    ) -> Result<Option<PathBuf>> {
        self.transfer_transaction(|tx| {
            let id = &proof.identity;
            if !valid(id) || authority(tx)? != id.target.coordinator {
                return Err(StoreError::WorkspaceTransferConflict);
            }
            if let Some((saved, path)) = target_cancellation(tx, id.id)? {
                return if &saved == proof { Ok(path) } else { Err(StoreError::WorkspaceTransferConflict) };
            }
            let stage = super::target::target_stage(tx, id, proof.digest)?;
            let mapped = super::handoff::mapped(tx, id.id)?;
            let workspace = &id.target.workspace;
            let path = if let Some(mapped) = mapped.as_ref() {
                check_provisional_mapping(tx, proof, stage.as_ref(), mapped)?;
                Some(mapped.mapping.cwd.clone())
            } else {
                // No matching mapping is never permission to remove a row.
                if rows::get_workspace_by_id(tx, workspace)?.is_some() {
                    return Err(StoreError::WorkspaceTransferConflict);
                }
                if stage.is_none() {
                    super::require(tx, workspace)?;
                }
                None
            };
            tx.execute(
                "INSERT INTO workspace_transfer_target_cancellations
                    (transfer_id, workspace_id, proof, retained_worktree_path) VALUES (?1, ?2, ?3, ?4)",
                params![id.id.to_string(), workspace, serde_json::to_string(proof).map_err(json_to_sql_error)?,
                        path.as_deref().map(path_text).transpose()?],
            )?;
            if mapped.is_some() {
                tx.execute("DELETE FROM workspace_transfer_mappings WHERE transfer_id = ?1", [id.id.to_string()])?;
            }
            if stage.is_some() {
                tx.execute("DELETE FROM workspace_transfers WHERE transfer_id = ?1", [id.id.to_string()])?;
            }
            if mapped.is_some() && tx.execute(
                "DELETE FROM workspaces WHERE id = ?1 AND json_extract(context_json, '$.transferId') = ?2",
                params![workspace, id.id.to_string()],
            )? != 1 {
                return Err(StoreError::WorkspaceTransferConflict);
            }
            Ok(path)
        })
    }
}

fn check_provisional_mapping(
    connection: &Connection,
    cancellation: &CancellationProof,
    stage: Option<&TargetStage>,
    mapped: &MappedTarget,
) -> Result<()> {
    let workspace = &cancellation.identity.target.workspace;
    let mapping = &mapped.mapping;
    if mapped.active
        || mapped.adoption_started
        || mapped.release_grant.is_some()
        || mapped.proof.identity != cancellation.identity
        || mapped.proof.digest != cancellation.digest
        || mapped.proof.mapping_id != mapping.id
        || !matches!(stage, Some(TargetStage::Verified { id, .. }) if *id == mapped.proof.verification_id)
    {
        return Err(StoreError::WorkspaceTransferConflict);
    }
    require_quiescent(connection, workspace)?;
    let row = rows::require_workspace(connection, workspace)?;
    if row.repository_id != mapping.repository_id
        || row.name != mapping.name
        || row.worktree_path.as_ref() != Some(&mapping.cwd)
        || row.codex_thread_id != mapping.thread_id
        || row.worktree_mode != WorktreeMode::Detached
    {
        return Err(StoreError::WorkspaceTransferConflict);
    }
    Ok(())
}

pub(super) fn target_cancellation(
    connection: &Connection,
    transfer: Uuid,
) -> Result<Option<(CancellationProof, Option<PathBuf>)>> {
    let row = connection.query_row(
        "SELECT proof, retained_worktree_path FROM workspace_transfer_target_cancellations WHERE transfer_id = ?1",
        [transfer.to_string()], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
    ).optional()?;
    row.map(|(proof, path)| {
        let proof: CancellationProof = serde_json::from_str(&proof).map_err(json_to_sql_error)?;
        if proof.identity.id != transfer || !valid(&proof.identity) {
            return Err(StoreError::WorkspaceTransferConflict);
        }
        Ok((proof, path.map(PathBuf::from)))
    })
    .transpose()
}

pub(super) fn require_not_cancelled(connection: &Connection, transfer: Uuid) -> Result<()> {
    let cancelled: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM workspace_transfer_target_cancellations WHERE transfer_id = ?1)",
        [transfer.to_string()], |row| row.get(0),
    )?;
    if cancelled {
        return Err(StoreError::WorkspaceTransferConflict);
    }
    Ok(())
}

fn valid(identity: &TransferIdentity) -> bool {
    let uuid =
        |text: &str| Uuid::parse_str(text).is_ok_and(|id| !id.is_nil() && id.to_string() == text);
    !identity.id.is_nil()
        && !identity.source.coordinator.is_nil()
        && !identity.target.coordinator.is_nil()
        && identity.source.coordinator != identity.target.coordinator
        && uuid(&identity.source.workspace)
        && uuid(&identity.target.workspace)
}
