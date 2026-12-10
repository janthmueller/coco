//! Transition proof using real Store transactions. The writers stay test-only
//! until a trusted runtime stop, verified import, and authenticated peer can
//! supply their preconditions. Local RPC must not accept an asserted receipt.

use rusqlite::{OptionalExtension, Transaction, params};
use uuid::Uuid;

use super::{Store, StoreError};
use crate::domain::workspace_transfer::{
    Participant, SnapshotDigest as Digest, TransferIdentity as Intent,
};
use crate::domain::{WorkspaceAvailability, WorkspaceLifecycle};
use crate::store::{json_to_sql_error, rows::require_workspace};

mod cases;

type Result<T> = std::result::Result<T, StoreError>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Verified {
    intent: Intent,
    digest: Digest,
    verification: Uuid,
}

/// Can be issued only after the source-release transaction has committed.
/// In a future transport this must be fetched from the authenticated source.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Release(Verified);

#[derive(Clone, Copy)]
enum Side {
    Source,
    Target,
}

impl Side {
    fn participant(self, intent: &Intent) -> &Participant {
        match self {
            Self::Source => &intent.source,
            Self::Target => &intent.target,
        }
    }

    fn held_phase(self) -> &'static str {
        match self {
            Self::Source => "source_held",
            Self::Target => "target_held",
        }
    }
}

struct Recorded {
    phase: String,
    digest: Option<Vec<u8>>,
    verification: Option<String>,
    stop: Option<String>,
}

impl Recorded {
    fn matches_digest(&self, digest: &Digest) -> bool {
        self.digest.as_deref() == Some(digest.as_slice())
    }

    fn matches_verification(&self, verified: &Verified) -> bool {
        self.matches_digest(&verified.digest)
            && self.verification.as_deref() == Some(verified.verification.to_string().as_str())
    }
}

impl Store {
    #[cfg(target_os = "linux")]
    pub(crate) fn new_local_transfer_stop_fixture(
        &self,
        repo_root: &std::path::Path,
        cwd: &std::path::Path,
    ) -> Result<(String, Uuid)> {
        use crate::store::tests::{new_workspace, ready_workspace_from, repository};
        let repo = self.register_repository(&repository(repo_root))?;
        let mut input = new_workspace(&repo.id, "native-stop-fixture");
        input.worktree_path = Some(cwd.to_owned());
        let workspace = ready_workspace_from(self, input);
        let transfer = self.hold_workspace_transfer_fixture(&workspace.id)?;
        Ok((workspace.id, transfer))
    }

    pub(crate) fn hold_workspace_transfer_fixture(&self, workspace: &str) -> Result<Uuid> {
        let id = Uuid::new_v4();
        self.claim_transfer(
            &Intent {
                id,
                source: Participant {
                    coordinator: self.transfer_fixture_identity()?,
                    workspace: workspace.to_owned(),
                },
                target: Participant {
                    coordinator: Uuid::new_v4(),
                    workspace: Uuid::new_v4().to_string(),
                },
                target_repository: None,
                codex_version: Default::default(),
            },
            Side::Source,
        )?;
        Ok(id)
    }

    fn transfer_fixture_identity(&self) -> Result<Uuid> {
        self.transfer_transaction(|transaction| authority(transaction))
    }

    fn claim_transfer(&self, intent: &Intent, side: Side) -> Result<()> {
        self.transfer_transaction(|transaction| {
            let participant = require_participant(transaction, intent, side)?;
            if recorded(transaction, intent, participant)?.is_some() {
                return Ok(()); // A reply retry must not re-acquire a cancelled hold.
            }
            super::require(transaction, &participant.workspace)?;
            let workspace = require_workspace(transaction, &participant.workspace)?;
            if workspace.lifecycle != WorkspaceLifecycle::Ready
                || workspace.availability != WorkspaceAvailability::Open
                || workspace.active_turn_id.is_some()
            {
                return Err(StoreError::WorkspaceTransferConflict);
            }
            transaction.execute(
                "INSERT INTO workspace_transfers(transfer_id, workspace_id, identity, phase)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    intent.id.to_string(),
                    participant.workspace,
                    encode(intent)?,
                    side.held_phase()
                ],
            )?;
            Ok(())
        })
    }

    fn begin_stop(&self, intent: &Intent) -> Result<Uuid> {
        self.transfer_step(intent, Side::Source, |transaction, saved| {
            match saved.phase.as_str() {
                "source_held" => {
                    let id = Uuid::new_v4();
                    transaction.execute(
                        "UPDATE workspace_transfers SET phase = 'source_draining', stop_id = ?2
                         WHERE transfer_id = ?1",
                        params![intent.id.to_string(), id.to_string()],
                    )?;
                    Ok(id)
                }
                "source_draining" => saved
                    .stop
                    .and_then(|id| Uuid::parse_str(&id).ok())
                    .ok_or(StoreError::WorkspaceTransferConflict),
                _ => Err(StoreError::WorkspaceTransferConflict),
            }
        })
    }

    /// Model the exact stopped source and frozen snapshot from a trusted adapter.
    fn seal_source(&self, intent: &Intent, stop: Uuid, digest: Digest) -> Result<()> {
        self.transfer_step(intent, Side::Source, |transaction, saved| {
            if saved.stop.as_deref() != Some(stop.to_string().as_str()) {
                return Err(StoreError::WorkspaceTransferConflict);
            }
            match saved.phase.as_str() {
                "source_draining" => {
                    let unconfirmed: bool = transaction.query_row(
                        "SELECT local_stop_scope IS NOT NULL AND local_stop_confirmed_at_ms IS NULL
                         FROM workspace_transfers WHERE transfer_id = ?1",
                        [intent.id.to_string()],
                        |row| row.get(0),
                    )?;
                    if unconfirmed {
                        return Err(StoreError::WorkspaceTransferConflict);
                    }
                    set(transaction, intent, "source_sealed", Some(&digest), None)
                }
                "source_sealed" | "source_released" if saved.matches_digest(&digest) => Ok(()),
                _ => Err(StoreError::WorkspaceTransferConflict),
            }
        })
    }

    /// Model checking the exact Git/native payload of a staged, inactive target.
    fn verify_target(&self, intent: &Intent, digest: Digest) -> Result<Verified> {
        self.transfer_step(intent, Side::Target, |transaction, saved| {
            let verification = match saved.phase.as_str() {
                "target_held" => {
                    let id = Uuid::new_v4();
                    set(
                        transaction,
                        intent,
                        "target_verified",
                        Some(&digest),
                        Some(id),
                    )?;
                    id
                }
                "target_verified" | "target_active" if saved.matches_digest(&digest) => saved
                    .verification
                    .and_then(|value| Uuid::parse_str(&value).ok())
                    .ok_or(StoreError::WorkspaceTransferConflict)?,
                _ => return Err(StoreError::WorkspaceTransferConflict),
            };
            Ok(Verified {
                intent: intent.clone(),
                digest,
                verification,
            })
        })
    }

    fn release_source(&self, verified: &Verified) -> Result<Release> {
        self.transfer_step(&verified.intent, Side::Source, |transaction, saved| {
            match saved.phase.as_str() {
                "source_sealed" if saved.matches_digest(&verified.digest) => set(
                    transaction,
                    &verified.intent,
                    "source_released",
                    Some(&verified.digest),
                    Some(verified.verification),
                )?,
                "source_released" if saved.matches_verification(verified) => (),
                _ => return Err(StoreError::WorkspaceTransferConflict),
            }
            Ok(Release(verified.clone()))
        })
    }

    fn activate_target(&self, release: &Release) -> Result<()> {
        let verified = &release.0;
        self.transfer_step(&verified.intent, Side::Target, |transaction, saved| {
            if !saved.matches_verification(verified) {
                return Err(StoreError::WorkspaceTransferConflict);
            }
            match saved.phase.as_str() {
                "target_verified" => set(
                    transaction,
                    &verified.intent,
                    "target_active",
                    Some(&verified.digest),
                    Some(verified.verification),
                ),
                "target_active" => Ok(()),
                _ => Err(StoreError::WorkspaceTransferConflict),
            }
        })
    }

    fn cancel_source(&self, intent: &Intent) -> Result<()> {
        self.transfer_step(intent, Side::Source, |transaction, saved| {
            match saved.phase.as_str() {
                "source_held" | "source_sealed" => {
                    set(transaction, intent, "source_cancelled", None, None)
                }
                "source_cancelled" => Ok(()),
                _ => Err(StoreError::WorkspaceTransferConflict),
            }
        })
    }

    fn transfer_step<T>(
        &self,
        intent: &Intent,
        side: Side,
        update: impl FnOnce(&Transaction<'_>, Recorded) -> Result<T>,
    ) -> Result<T> {
        self.transfer_transaction(|transaction| {
            let participant = require_participant(transaction, intent, side)?;
            let saved = recorded(transaction, intent, participant)?
                .ok_or(StoreError::WorkspaceTransferConflict)?;
            update(transaction, saved)
        })
    }
}

use super::source::authority;

fn require_participant<'a>(
    transaction: &Transaction<'_>,
    intent: &'a Intent,
    side: Side,
) -> Result<&'a Participant> {
    let participant = side.participant(intent);
    if intent.source.coordinator == intent.target.coordinator
        || participant.coordinator != authority(transaction)?
    {
        return Err(StoreError::WorkspaceTransferConflict);
    }
    Ok(participant)
}

fn encode(intent: &Intent) -> Result<String> {
    serde_json::to_string(intent).map_err(json_to_sql_error)
}

fn recorded(
    transaction: &Transaction<'_>,
    intent: &Intent,
    participant: &Participant,
) -> Result<Option<Recorded>> {
    let saved = transaction
        .query_row(
            "SELECT workspace_id, identity, phase, snapshot_digest, verification_id, stop_id
         FROM workspace_transfers WHERE transfer_id = ?1",
            [intent.id.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    Recorded {
                        phase: row.get(2)?,
                        digest: row.get(3)?,
                        verification: row.get(4)?,
                        stop: row.get(5)?,
                    },
                ))
            },
        )
        .optional()?;
    match saved {
        Some((workspace, identity, state))
            if workspace == participant.workspace && identity == encode(intent)? =>
        {
            Ok(Some(state))
        }
        Some(_) => Err(StoreError::WorkspaceTransferConflict),
        None => Ok(None),
    }
}

fn set(
    transaction: &Transaction<'_>,
    intent: &Intent,
    phase: &str,
    digest: Option<&Digest>,
    verification: Option<Uuid>,
) -> Result<()> {
    transaction.execute(
        "UPDATE workspace_transfers SET phase = ?2, snapshot_digest = ?3, verification_id = ?4,
             stop_id = CASE WHEN ?2 = 'source_cancelled' THEN NULL ELSE stop_id END,
             local_stop_scope = CASE WHEN ?2 = 'source_cancelled' THEN NULL ELSE local_stop_scope END,
             local_stop_confirmed_at_ms = CASE WHEN ?2 = 'source_cancelled' THEN NULL ELSE local_stop_confirmed_at_ms END
         WHERE transfer_id = ?1",
        params![
            intent.id.to_string(),
            phase,
            digest.map(|digest| digest.as_slice()),
            verification.map(|id| id.to_string())
        ],
    )?;
    Ok(())
}
