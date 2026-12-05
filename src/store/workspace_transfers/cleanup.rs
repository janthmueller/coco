//! Source cleanup permission is separate from release and acknowledgement.
//! A removed binding keeps a scoped replay record, never a usable row.

use std::path::PathBuf;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    Store, StoreError, handoff::source_release_read, require_quiescent, source::authority,
};
use crate::domain::Workspace;
use crate::domain::transfer_stop::FileIdentity;
use crate::domain::workspace_transfer::{HandoffProof, SignedHandoff};
use crate::store::{json_to_sql_error, rows, workspaces::remove_workspace_record};

type Result<T> = std::result::Result<T, StoreError>;

pub(crate) struct SourceCleanup {
    pub(crate) proof: HandoffProof,
    pub(crate) binding: Option<SourceCleanupBinding>,
    pub(crate) removed: bool,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceCleanupBinding {
    pub(crate) codex_home: Option<PathBuf>,
    pub(crate) worktree: FileIdentity,
    pub(crate) rollout: Option<FileIdentity>,
}

impl Store {
    pub(crate) fn source_cleanup(
        &self,
        transfer: Uuid,
        repository: &str,
        reference: &str,
    ) -> Result<Option<SourceCleanup>> {
        let connection = self.lock()?;
        lookup(&connection, transfer, repository, reference)
    }

    pub(crate) fn begin_source_cleanup(
        &self,
        proof: &HandoffProof,
        workspace: &Workspace,
        binding: &SourceCleanupBinding,
    ) -> Result<()> {
        self.transfer_transaction(|tx| {
            let saved = require_cleanup(tx, proof, workspace)?;
            if let Some(saved) = saved.binding {
                if &saved != binding {
                    return Err(StoreError::WorkspaceTransferConflict);
                }
            } else {
                tx.execute(
                    "INSERT INTO workspace_transfer_source_cleanup
                        (transfer_id, workspace_id, repository_id, workspace_name, binding)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        proof.identity.id.to_string(),
                        workspace.id,
                        workspace.repository_id,
                        workspace.name,
                        serde_json::to_string(binding).map_err(json_to_sql_error)?
                    ],
                )?;
            }
            Ok(())
        })
    }

    pub(crate) fn finish_source_cleanup(
        &self,
        proof: &HandoffProof,
        workspace: &Workspace,
    ) -> Result<()> {
        self.transfer_transaction(|tx| {
            let saved = require_cleanup(tx, proof, workspace)?;
            if saved.binding.is_none()
                || tx.execute(
                    "UPDATE workspace_transfer_source_cleanup SET removed = 1
                 WHERE transfer_id = ?1 AND workspace_id = ?2 AND removed = 0",
                    params![proof.identity.id.to_string(), workspace.id],
                )? != 1
            {
                return Err(StoreError::WorkspaceTransferConflict);
            }
            remove_workspace_record(tx, workspace, None)
        })
    }
}

fn require_cleanup(
    connection: &Connection,
    proof: &HandoffProof,
    workspace: &Workspace,
) -> Result<SourceCleanup> {
    let Some(saved) = lookup(
        connection,
        proof.identity.id,
        &workspace.repository_id,
        &workspace.id,
    )?
    else {
        return Err(StoreError::WorkspaceTransferConflict);
    };
    let current = rows::require_workspace(connection, &workspace.id)?;
    if saved.removed
        || saved.proof != *proof
        || current.repository_id != workspace.repository_id
        || current.name != workspace.name
        || current.worktree_path != workspace.worktree_path
        || current.worktree_mode != workspace.worktree_mode
        || current.branch_name != workspace.branch_name
        || current.codex_thread_id != workspace.codex_thread_id
    {
        return Err(StoreError::WorkspaceTransferConflict);
    }
    require_quiescent(connection, &workspace.id)?;
    super::super::remote_worker::require_no_remote_writer(connection, &workspace.id)?;
    Ok(saved)
}

fn lookup(
    connection: &Connection,
    transfer: Uuid,
    repository: &str,
    reference: &str,
) -> Result<Option<SourceCleanup>> {
    let Some((receipt, workspace, scope, name, binding, removed)) = connection
        .query_row(
            "SELECT t.activation_receipt, t.workspace_id,
                    COALESCE(c.repository_id, w.repository_id), COALESCE(c.workspace_name, w.name),
                    c.binding, COALESCE(c.removed, 0)
             FROM workspace_transfers t
             LEFT JOIN workspace_transfer_source_cleanup c USING(transfer_id)
             LEFT JOIN workspaces w ON w.id = t.workspace_id
             WHERE t.transfer_id = ?1 AND t.phase = 'source_released'
               AND t.activation_receipt IS NOT NULL",
            [transfer.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, bool>(5)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    if scope.as_deref() != Some(repository)
        || (reference != workspace && name.as_deref() != Some(reference))
    {
        return Err(StoreError::WorkspaceTransferConflict);
    }
    let SignedHandoff { proof, .. } = serde_json::from_str(&receipt).map_err(json_to_sql_error)?;
    if proof.identity.id != transfer
        || proof.identity.source.workspace != workspace
        || proof.identity.source.coordinator != authority(connection)?
        || !source_release_read(connection, &proof)?
    {
        return Err(StoreError::WorkspaceTransferConflict);
    }
    let binding = binding
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(json_to_sql_error)?;
    Ok(Some(SourceCleanup {
        proof,
        binding,
        removed,
    }))
}
