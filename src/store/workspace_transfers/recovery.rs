//! Read the exact transfer without observing or dispatching a runtime step.

use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use super::{Store, StoreError};
use crate::domain::workspace_transfer::{
    HandoffProof, SnapshotDigest, SourceTransferPhase, TargetTransferPhase, TransferIdentity,
};
use crate::store::json_to_sql_error;

type Result<T> = std::result::Result<T, StoreError>;

pub(crate) struct TargetTransferInspection {
    pub(crate) phase: TargetTransferPhase,
    pub(crate) workspace: String,
    pub(crate) digest: SnapshotDigest,
    pub(crate) has_saved_grant: bool,
}

impl Store {
    pub(crate) fn inspect_transfer_source(
        &self,
        transfer: Uuid,
        workspace: &str,
    ) -> Result<(
        SourceTransferPhase,
        Option<SnapshotDigest>,
        TransferIdentity,
    )> {
        use SourceTransferPhase as Phase;
        let connection = self.lock()?;
        let (phase, confirmed, digest, identity) = connection
            .query_row(
                "SELECT phase, local_stop_confirmed_at_ms IS NOT NULL, snapshot_digest, identity
             FROM workspace_transfers WHERE transfer_id = ?1 AND workspace_id = ?2",
                params![transfer.to_string(), workspace],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, bool>(1)?,
                        row.get::<_, Option<Vec<u8>>>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?
            .ok_or(StoreError::WorkspaceTransferConflict)?;
        let phase = match (phase.as_str(), confirmed) {
            ("source_held", _) => Phase::Reserved,
            ("source_draining", false) => Phase::StopPending,
            ("source_draining", true) => Phase::StopConfirmed,
            ("source_sealed", _) => Phase::Sealed,
            ("source_released", _) => Phase::Released,
            ("source_cancelled", _) => Phase::Cancelled,
            _ => return Err(StoreError::WorkspaceTransferConflict),
        };
        let identity: TransferIdentity =
            serde_json::from_str(&identity).map_err(json_to_sql_error)?;
        if identity.id != transfer || identity.source.workspace != workspace {
            return Err(StoreError::WorkspaceTransferConflict);
        }
        Ok((phase, digest.map(decode_digest).transpose()?, identity))
    }

    pub(crate) fn inspect_transfer_target(
        &self,
        transfer: Uuid,
    ) -> Result<TargetTransferInspection> {
        use TargetTransferPhase as Phase;
        let connection = self.lock()?;
        if let Some((proof, _)) = super::cancellation::target_cancellation(&connection, transfer)? {
            return Ok(TargetTransferInspection {
                phase: Phase::Cancelled,
                workspace: proof.identity.target.workspace,
                digest: proof.digest,
                has_saved_grant: false,
            });
        }
        connection.query_row(
            "SELECT t.phase, t.workspace_id, t.snapshot_digest, m.prepared, m.adoption_started,
             m.release_grant IS NOT NULL
             FROM workspace_transfers t LEFT JOIN workspace_transfer_mappings m USING (transfer_id)
             WHERE t.transfer_id = ?1 AND t.phase IN ('target_held', 'target_verified', 'target_active')",
            [transfer.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, Vec<u8>>(2)?,
                row.get::<_, Option<bool>>(3)?, row.get::<_, Option<bool>>(4)?, row.get::<_, bool>(5)?)),
        ).optional()?.ok_or(StoreError::WorkspaceTransferConflict).and_then(
            |(phase, workspace, digest, prepared, started, has_saved_grant)| {
                let phase = match (phase.as_str(), prepared, started) {
                    ("target_held", None, None) => Phase::StagingIncomplete,
                    ("target_verified", None, None) => Phase::Verified,
                    ("target_verified", Some(false), Some(false)) => Phase::MappingIncomplete,
                    ("target_verified", Some(true), Some(false)) => Phase::Ready,
                    ("target_verified", Some(true), Some(true)) => Phase::Adopting,
                    ("target_active", Some(true), Some(true)) => Phase::Active,
                    _ => return Err(StoreError::WorkspaceTransferConflict),
                };
                Ok(TargetTransferInspection { phase, workspace, digest: decode_digest(digest)?, has_saved_grant })
            },
        )
    }

    /// The exact durable release, not a new transition or a caller's proof.
    pub(crate) fn committed_release_proof(
        &self,
        transfer: Uuid,
        workspace: &str,
    ) -> Result<HandoffProof> {
        let connection = self.lock()?;
        let payload = connection
            .query_row(
                "SELECT release_proof FROM workspace_transfers
             WHERE transfer_id = ?1 AND workspace_id = ?2 AND phase = 'source_released'
                 AND release_proof IS NOT NULL",
                params![transfer.to_string(), workspace],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .ok_or(StoreError::WorkspaceTransferConflict)?;
        let proof: HandoffProof = serde_json::from_str(&payload).map_err(json_to_sql_error)?;
        if proof.identity.id != transfer
            || proof.identity.source.workspace != workspace
            || !super::handoff::source_release_read(&connection, &proof)?
        {
            return Err(StoreError::WorkspaceTransferConflict);
        }
        Ok(proof)
    }
}

fn decode_digest(bytes: Vec<u8>) -> Result<SnapshotDigest> {
    bytes
        .try_into()
        .map_err(|_| StoreError::WorkspaceTransferConflict)
}
