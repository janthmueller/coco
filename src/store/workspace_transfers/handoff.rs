use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

use super::{Store, StoreError, TargetStage, require_quiescent, source::authority};
use crate::domain::ProfileSnapshot;
use crate::domain::workspace_transfer::{HandoffProof, SignedHandoff, TargetMapping};
use crate::store::{json_to_sql_error, now_ms, path_text};

type Result<T> = std::result::Result<T, StoreError>;

#[cfg(test)]
mod tests;

pub(crate) struct MappedTarget {
    pub(crate) proof: HandoffProof,
    pub(crate) mapping: TargetMapping,
    pub(crate) prepared: bool,
    pub(crate) adoption_started: bool,
    pub(crate) release_grant: Option<SignedHandoff>,
    pub(crate) active: bool,
}

impl Store {
    pub(crate) fn mapped_transfer(&self, transfer: Uuid) -> Result<Option<MappedTarget>> {
        let connection = self.lock()?;
        mapped(&connection, transfer)
    }

    /// Reserve the exact workspace ID, name and any native ID before side effects.
    /// The existing target hold already prevents activation and deletion.
    pub(crate) fn claim_target_mapping(
        &self,
        proof: &HandoffProof,
        mapping: &TargetMapping,
        profile: &ProfileSnapshot,
    ) -> Result<()> {
        self.transfer_transaction(|tx| {
            let Some(TargetStage::Verified { id, .. }) =
                super::target::target_stage(tx, &proof.identity, proof.digest)?
            else {
                return Err(StoreError::WorkspaceTransferConflict);
            };
            if id != proof.verification_id || mapping.id != proof.mapping_id
                || authority(tx)? != proof.identity.target.coordinator
            {
                return Err(StoreError::WorkspaceTransferConflict);
            }
            let now = now_ms();
            tx.execute(
                "INSERT INTO workspaces (
                    id, repository_id, name, context_mode, context_json, profile_json,
                    lifecycle, worktree_mode, base_sha, worktree_path, codex_thread_id, created_at_ms, updated_at_ms
                 ) SELECT ?1, id, ?3, 'fresh', ?4, ?5, 'ready', 'detached', ?6, ?7, ?8, ?9, ?9
                 FROM repositories WHERE id = ?2 AND is_registered = 1",
                params![proof.identity.target.workspace, mapping.repository_id, mapping.name,
                    encode(&serde_json::json!({"transferId":proof.identity.id}))?, encode(profile)?,
                    mapping.anchor, path_text(&mapping.cwd)?, mapping.thread_id, now],
            ).and_then(|count| {
                if count == 1 { Ok(()) } else { Err(rusqlite::Error::QueryReturnedNoRows) }
            })?;
            if mapping.thread_id.is_none() {
                super::super::remote_worker::record_new_workspace(tx, &proof.identity.target.workspace)?;
            }
            tx.execute(
                "INSERT INTO workspace_transfer_mappings(transfer_id,proof,mapping) VALUES (?1,?2,?3)",
                params![proof.identity.id.to_string(), encode(proof)?, encode(mapping)?],
            )?;
            Ok(())
        })
    }

    pub(crate) fn ready_target_mapping(&self, proof: &HandoffProof) -> Result<()> {
        self.transfer_transaction(|tx| {
            one(tx.execute(
                "UPDATE workspace_transfer_mappings SET prepared = 1
                 WHERE transfer_id = ?1 AND proof = ?2 AND prepared = 0",
                params![proof.identity.id.to_string(), encode(proof)?],
            )?)
        })
    }

    pub(crate) fn source_was_released(&self, proof: &HandoffProof) -> Result<bool> {
        let connection = self.lock()?;
        source_release_read(&connection, proof)
    }

    /// A source grant is never returned before this full-sync commit.
    /// The source remains held after release and across new daemon starts.
    pub(crate) fn record_source_release(&self, proof: &HandoffProof, stop: Uuid) -> Result<()> {
        self.transfer_transaction(|tx| {
            if source_release_read(tx, proof)? {
                return Ok(());
            }
            require_quiescent(tx, &proof.identity.source.workspace)?;
            super::super::remote_worker::require_no_remote_writer(tx, &proof.identity.source.workspace)?;
            if authority(tx)? != proof.identity.source.coordinator {
                return Err(StoreError::WorkspaceTransferConflict);
            }
            one(tx.execute(
                "UPDATE workspace_transfers SET phase = 'source_released', verification_id = ?6, release_proof = ?7
                 WHERE transfer_id = ?1 AND workspace_id = ?2 AND identity = ?3 AND snapshot_digest = ?4
                   AND stop_id = ?5 AND phase = 'source_sealed' AND local_stop_confirmed_at_ms IS NOT NULL",
                params![proof.identity.id.to_string(), proof.identity.source.workspace,
                    encode(&proof.identity)?, proof.digest.as_slice(), stop.to_string(), proof.verification_id.to_string(), encode(proof)?],
            )?)?;
            crate::store::hooks::cancel_released_workspace_hooks(tx, Some(&proof.identity.source.workspace))
        })
    }

    /// The coordinator already checked the destination's activation signature.
    /// This only records completion of an exact, already released move.
    pub(crate) fn record_source_activation(&self, receipt: &SignedHandoff) -> Result<()> {
        let proof = &receipt.proof;
        self.transfer_transaction(|tx| {
            if authority(tx)? != proof.identity.source.coordinator
                || !source_release_read(tx, proof)?
            {
                return Err(StoreError::WorkspaceTransferConflict);
            }
            one(tx.execute(
                "UPDATE workspace_transfers SET activation_receipt = COALESCE(activation_receipt, ?2)
                 WHERE transfer_id = ?1 AND holds_workspace = 1",
                params![proof.identity.id.to_string(), encode(receipt)?],
            )?)
        })
    }

    /// The coordinator has authenticated this exact grant. Keep it across a
    /// restart before writing anything to the live native home.
    pub(crate) fn begin_target_adoption(&self, grant: &SignedHandoff) -> Result<()> {
        self.transfer_transaction(|tx| {
            let proof = &grant.proof;
            let saved =
                mapped(tx, proof.identity.id)?.ok_or(StoreError::WorkspaceTransferConflict)?;
            if &saved.proof != proof || !saved.prepared || saved.active {
                return Err(StoreError::WorkspaceTransferConflict);
            }
            if let Some(saved_grant) = saved.release_grant {
                return if &saved_grant == grant {
                    Ok(())
                } else {
                    Err(StoreError::WorkspaceTransferConflict)
                };
            }
            one(tx.execute(
                "UPDATE workspace_transfer_mappings SET adoption_started = 1, release_grant = ?3
                 WHERE transfer_id = ?1 AND proof = ?2 AND prepared = 1 AND release_grant IS NULL",
                params![
                    proof.identity.id.to_string(),
                    encode(proof)?,
                    encode(grant)?
                ],
            )?)
        })
    }

    pub(crate) fn activate_mapped_target(&self, proof: &HandoffProof) -> Result<()> {
        self.transfer_transaction(|tx| {
            let saved =
                mapped(tx, proof.identity.id)?.ok_or(StoreError::WorkspaceTransferConflict)?;
            if &saved.proof != proof
                || !saved.prepared
                || !saved.adoption_started
                || authority(tx)? != proof.identity.target.coordinator
            {
                return Err(StoreError::WorkspaceTransferConflict);
            }
            if saved.active {
                return Ok(());
            }
            if saved.release_grant.as_ref().map(|grant| &grant.proof) != Some(proof) {
                return Err(StoreError::WorkspaceTransferConflict);
            }
            require_quiescent(tx, &proof.identity.target.workspace)?;
            let current =
                super::super::rows::require_workspace(tx, &proof.identity.target.workspace)?;
            if current.repository_id != saved.mapping.repository_id
                || current.codex_thread_id != saved.mapping.thread_id
                || current.worktree_path.as_ref() != Some(&saved.mapping.cwd)
            {
                return Err(StoreError::WorkspaceTransferConflict);
            }
            one(tx.execute(
                "UPDATE workspace_transfers SET phase = 'target_active'
                 WHERE transfer_id = ?1 AND phase = 'target_verified' AND verification_id = ?2
                   AND identity = ?3 AND snapshot_digest = ?4",
                params![
                    proof.identity.id.to_string(),
                    proof.verification_id.to_string(),
                    encode(&proof.identity)?,
                    proof.digest.as_slice()
                ],
            )?)
        })
    }
}

pub(super) fn mapped(connection: &Connection, transfer: Uuid) -> Result<Option<MappedTarget>> {
    let saved = connection
        .query_row(
            "SELECT m.proof, m.mapping, m.prepared, m.adoption_started, t.phase, m.release_grant
         FROM workspace_transfer_mappings m JOIN workspace_transfers t USING (transfer_id)
         WHERE m.transfer_id = ?1",
            [transfer.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, bool>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            },
        )
        .optional()?;
    saved
        .map(
            |(proof, mapping, prepared, adoption_started, phase, grant)| {
                if !matches!(phase.as_str(), "target_verified" | "target_active") {
                    return Err(StoreError::WorkspaceTransferConflict);
                }
                Ok(MappedTarget {
                    proof: serde_json::from_str(&proof).map_err(json_to_sql_error)?,
                    mapping: serde_json::from_str(&mapping).map_err(json_to_sql_error)?,
                    prepared,
                    adoption_started,
                    release_grant: grant
                        .map(|grant| serde_json::from_str(&grant).map_err(json_to_sql_error))
                        .transpose()?,
                    active: phase == "target_active",
                })
            },
        )
        .transpose()
}

pub(super) fn source_release_read(connection: &Connection, proof: &HandoffProof) -> Result<bool> {
    let row = connection
        .query_row(
            "SELECT phase, release_proof FROM workspace_transfers
         WHERE transfer_id = ?1 AND workspace_id = ?2 AND identity = ?3 AND snapshot_digest = ?4",
            params![
                proof.identity.id.to_string(),
                proof.identity.source.workspace,
                encode(&proof.identity)?,
                proof.digest.as_slice()
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()?;
    match row {
        Some((phase, None)) if phase == "source_sealed" => Ok(false),
        Some((phase, Some(saved))) if phase == "source_released" && saved == encode(proof)? => {
            Ok(true)
        }
        _ => Err(StoreError::WorkspaceTransferConflict),
    }
}

fn encode(value: &impl serde::Serialize) -> Result<String> {
    serde_json::to_string(value).map_err(json_to_sql_error)
}

fn one(changed: usize) -> Result<()> {
    if changed == 1 {
        Ok(())
    } else {
        Err(StoreError::WorkspaceTransferConflict)
    }
}
