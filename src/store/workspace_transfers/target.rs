use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

use super::{Store, StoreError, require, source::authority};
use crate::domain::workspace_transfer::{SnapshotDigest, TransferIdentity};
use crate::store::json_to_sql_error;

type Result<T> = std::result::Result<T, StoreError>;

#[cfg(test)]
mod tests;

pub(crate) enum TargetStage {
    Held,
    Verified {
        id: Uuid,
        copy_digest: SnapshotDigest,
    },
}

impl Store {
    pub(crate) fn existing_transfer_authority(&self) -> Result<Option<Uuid>> {
        let connection = self.lock()?;
        super::source::read_authority(&connection)
    }

    pub(crate) fn transfer_authority(&self) -> Result<Uuid> {
        self.transfer_transaction(|transaction| authority(transaction))
    }

    pub(crate) fn transfer_target_stage(
        &self,
        identity: &TransferIdentity,
        digest: SnapshotDigest,
    ) -> Result<Option<TargetStage>> {
        let connection = self.lock()?;
        target_stage(&connection, identity, digest)
    }

    /// A new hold has no active workspace row and is committed before any
    /// target writes. An installed workspace ID cannot be used for staging.
    pub(crate) fn claim_transfer_target(
        &self,
        identity: &TransferIdentity,
        digest: SnapshotDigest,
    ) -> Result<()> {
        self.transfer_transaction(|transaction| {
            if authority(transaction)? != identity.target.coordinator
                || identity.source.coordinator == identity.target.coordinator
                || target_stage(transaction, identity, digest)?.is_some()
                || super::super::rows::get_workspace_by_id(transaction, &identity.target.workspace)?.is_some()
            {
                return Err(StoreError::WorkspaceTransferConflict);
            }
            require(transaction, &identity.target.workspace)?;
            transaction.execute(
                "INSERT INTO workspace_transfers (transfer_id, workspace_id, identity, phase, snapshot_digest)
                 VALUES (?1, ?2, ?3, 'target_held', ?4)",
                params![identity.id.to_string(), identity.target.workspace, encode(identity)?, digest.as_slice()],
            )?;
            Ok(())
        })
    }

    /// A receipt attests staging only. It leaves the hold intact.
    pub(crate) fn verify_transfer_target(
        &self,
        identity: &TransferIdentity,
        digest: SnapshotDigest,
        copy_digest: SnapshotDigest,
    ) -> Result<Uuid> {
        self.transfer_transaction(|transaction| {
            let verification = Uuid::new_v4();
            let changed = transaction.execute(
                "UPDATE workspace_transfers SET phase = 'target_verified', verification_id = ?5,
                   target_copy_digest = ?6
                 WHERE transfer_id = ?1 AND workspace_id = ?2 AND identity = ?3
                   AND snapshot_digest = ?4 AND phase = 'target_held'",
                params![
                    identity.id.to_string(),
                    identity.target.workspace,
                    encode(identity)?,
                    digest.as_slice(),
                    verification.to_string(),
                    copy_digest.as_slice()
                ],
            )?;
            if changed != 1 {
                return Err(StoreError::WorkspaceTransferConflict);
            }
            Ok(verification)
        })
    }
}

fn encode(identity: &TransferIdentity) -> Result<String> {
    serde_json::to_string(identity).map_err(json_to_sql_error)
}

pub(super) fn target_stage(
    connection: &Connection,
    identity: &TransferIdentity,
    digest: SnapshotDigest,
) -> Result<Option<TargetStage>> {
    super::cancellation::require_not_cancelled(connection, identity.id)?;
    let row = connection
        .query_row(
            "SELECT workspace_id, identity, phase, snapshot_digest, verification_id, target_copy_digest
         FROM workspace_transfers WHERE transfer_id = ?1",
            [identity.id.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<Vec<u8>>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<Vec<u8>>>(5)?,
                ))
            },
        )
        .optional()?;
    let Some((workspace, saved, phase, seal, verification, copy_digest)) = row else {
        return Ok(None);
    };
    if workspace != identity.target.workspace
        || saved != encode(identity)?
        || seal.as_deref() != Some(digest.as_slice())
    {
        return Err(StoreError::WorkspaceTransferConflict);
    }
    match (phase.as_str(), verification, copy_digest) {
        ("target_held", None, None) => Ok(Some(TargetStage::Held)),
        ("target_verified", Some(id), Some(copy_digest)) => Ok(Some(TargetStage::Verified {
            id: Uuid::parse_str(&id).map_err(|_| StoreError::WorkspaceTransferConflict)?,
            copy_digest: copy_digest
                .try_into()
                .map_err(|_| StoreError::WorkspaceTransferConflict)?,
        })),
        _ => Err(StoreError::WorkspaceTransferConflict),
    }
}
