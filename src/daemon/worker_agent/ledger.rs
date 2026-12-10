//! Worker-local durable admission and revocation, independent of transport.

use std::fs::OpenOptions;
use std::future::Future;
use std::num::NonZeroU32;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use thiserror::Error;
use uuid::Uuid;

use super::contract::{Attempt, CodexVersion, LaunchSpec, Phase};
use crate::domain::runtime::WorkspaceResourcePolicySnapshot;

#[derive(Debug, Error)]
pub(super) enum FenceError {
    #[error("worker ledger I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("worker ledger SQL failed: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("different worker installation")]
    WrongWorker,
    #[error("different workspace owner")]
    WrongOwner,
    #[error("unknown or superseded generation")]
    WrongGeneration,
    #[error("different ticket for the same generation")]
    WrongTicket,
    #[error("admission did not come from the exact execution scope")]
    WrongScope,
    #[error("launch specification changed")]
    WrongSpec,
    #[error("launch specification is invalid")]
    Spec(#[from] serde_json::Error),
    #[error("operation is not allowed while the generation is {0:?}")]
    Phase(Phase),
    #[error("stopping is unconfirmed: {0:#}")]
    StopUnconfirmed(#[source] anyhow::Error),
}

pub(super) struct Ledger {
    worker: Uuid,
    db: Connection,
}

impl Ledger {
    /// Explicit provisioning: never recreate an expected installation's ledger.
    pub(super) fn provision(path: &Path) -> Result<Self, FenceError> {
        let parent = path.parent().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "worker ledger needs a parent directory",
            )
        })?;
        let directory = std::fs::File::open(parent)?;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        let worker = Uuid::new_v4();
        let mut db = connect(path)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE installation (singleton INTEGER PRIMARY KEY CHECK (singleton = 1), id TEXT NOT NULL);
             CREATE TABLE writer (
               workspace TEXT PRIMARY KEY NOT NULL,
               coordinator TEXT NOT NULL,
               generation INTEGER NOT NULL CHECK (generation > 0),
               ticket TEXT NOT NULL,
               phase INTEGER NOT NULL CHECK (phase BETWEEN 0 AND 3),
               spec TEXT NOT NULL,
               dispatched INTEGER NOT NULL DEFAULT 0 CHECK (dispatched IN (0, 1)),
               cgroup TEXT,
               port INTEGER CHECK (port BETWEEN 1 AND 65535)
             ) STRICT;",
        )?;
        tx.execute(
            "INSERT INTO installation VALUES (1, ?1)",
            [worker.to_string()],
        )?;
        tx.commit()?;
        // Sync the directory entry too, before exposing the installation identity.
        directory.sync_all()?;
        Ok(Self { worker, db })
    }

    /// Only read an existing installation. Never initialize or repair state
    /// when a CLI caller asks for its local worker identity.
    pub(super) fn read_identity(path: &Path) -> Result<Uuid, FenceError> {
        stored_identity(&read_only(path)?)
    }

    pub(super) fn open_read_only(path: &Path, expected: Uuid) -> Result<Self, FenceError> {
        let db = read_only(path)?;
        // Resource observations must not wait behind a writer. This also
        // covers the identity query before the async batch deadline can run.
        db.busy_timeout(Duration::ZERO)?;
        if stored_identity(&db)? != expected {
            return Err(FenceError::WrongWorker);
        }
        Ok(Self {
            worker: expected,
            db,
        })
    }

    pub(super) fn open(path: &Path, expected: Uuid) -> Result<Self, FenceError> {
        let db = connect(path)?;
        if stored_identity(&db)? != expected {
            return Err(FenceError::WrongWorker);
        }
        Ok(Self {
            worker: expected,
            db,
        })
    }

    pub(super) fn worker(&self) -> Uuid {
        self.worker
    }

    pub(super) fn reserve_with_spec(
        &mut self,
        attempt: Attempt,
        spec: &LaunchSpec,
    ) -> Result<Phase, FenceError> {
        self.verify_worker(attempt)?;
        if spec.resource_policy.is_some() || !spec.codex_version.is_legacy() {
            return Err(FenceError::WrongSpec);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        match read(&tx, attempt)? {
            Some(row) if row.generation == attempt.generation.get() => {
                let phase = row.exact(attempt)?;
                let mut reserved: LaunchSpec = serde_json::from_str(&row.spec)?;
                reserved.resource_policy = None;
                reserved.codex_version = CodexVersion::default();
                if reserved != *spec {
                    return Err(FenceError::WrongSpec);
                }
                return Ok(phase);
            }
            Some(row) => {
                row.verify_owner(attempt)?;
                if row.generation.checked_add(1) != Some(attempt.generation.get()) {
                    return Err(FenceError::WrongGeneration);
                }
                if row.phase != Phase::Stopped {
                    return Err(FenceError::Phase(row.phase));
                }
                if serde_json::from_str::<LaunchSpec>(&row.spec)?.paths != spec.paths {
                    return Err(FenceError::WrongSpec);
                }
            }
            None if attempt.generation != NonZeroU32::MIN => {
                return Err(FenceError::WrongGeneration);
            }
            None => {}
        }
        tx.execute(
            "INSERT INTO writer (workspace, coordinator, generation, ticket, phase, spec) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(workspace) DO UPDATE SET generation = excluded.generation, ticket = excluded.ticket, phase = excluded.phase, spec = excluded.spec, port = NULL, cgroup = NULL, dispatched = 0",
            params![
                attempt.workspace.to_string(), attempt.coordinator.to_string(), attempt.generation.get(),
                attempt.ticket.to_string(), Phase::Reserved as i64, serde_json::to_string(spec)?,
            ],
        )?;
        tx.commit()?;
        Ok(Phase::Reserved)
    }

    // Mark a single attempt before submitting the systemd job. Lost replies
    // leave this set even if no launcher ever got to run.
    pub(super) fn begin_start(
        &mut self,
        attempt: Attempt,
        codex_version: CodexVersion,
        policy: Option<&WorkspaceResourcePolicySnapshot>,
    ) -> Result<bool, FenceError> {
        self.verify_worker(attempt)?;
        if policy.is_some_and(|snapshot| {
            snapshot.revision == 0
                || snapshot.policy.is_empty()
                || snapshot.policy.validate().is_err()
        }) {
            return Err(FenceError::WrongSpec);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = read(&tx, attempt)?.ok_or(FenceError::WrongGeneration)?;
        let phase = current.exact(attempt)?;
        let mut spec: LaunchSpec = serde_json::from_str(&current.spec)?;
        if current.dispatched
            && (spec.resource_policy.as_ref() != policy || spec.codex_version != codex_version)
        {
            return Err(FenceError::WrongSpec);
        }
        if phase != Phase::Reserved || current.dispatched {
            return Ok(false);
        }
        spec.resource_policy = policy.cloned();
        spec.codex_version = codex_version;
        tx.execute(
            "UPDATE writer SET dispatched = 1, spec = ?2 WHERE workspace = ?1",
            params![attempt.workspace.to_string(), serde_json::to_string(&spec)?],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// The launcher calls this from inside its verified dedicated scope, before
    /// spawning any executor. Admitted is not evidence that a process started.
    pub(super) fn admit_in_scope(
        &mut self,
        attempt: Attempt,
        cgroup: &Path,
    ) -> Result<(), FenceError> {
        if cgroup.file_name().and_then(|name| name.to_str()) != Some(&attempt.unit()) {
            return Err(FenceError::WrongScope);
        }
        self.verify_worker(attempt)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = read(&tx, attempt)?.ok_or(FenceError::WrongGeneration)?;
        let phase = current.exact(attempt)?;
        if phase != Phase::Reserved || !current.dispatched {
            return Err(FenceError::Phase(phase));
        }
        tx.execute(
            "UPDATE writer SET phase = ?1, cgroup = ?2 WHERE workspace = ?3",
            params![
                Phase::Admitted as i64,
                cgroup.to_str().ok_or(FenceError::WrongScope)?,
                attempt.workspace.to_string()
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(super) fn state(&self, attempt: Attempt) -> Result<Phase, FenceError> {
        self.verify_worker(attempt)?;
        exact(&self.db, attempt)
    }

    pub(super) fn spec(&self, attempt: Attempt) -> Result<LaunchSpec, FenceError> {
        self.verify_worker(attempt)?;
        let row = read(&self.db, attempt)?.ok_or(FenceError::WrongGeneration)?;
        row.exact(attempt)?;
        Ok(serde_json::from_str(&row.spec)?)
    }

    pub(super) fn endpoint(&self, attempt: Attempt) -> Result<Option<u16>, FenceError> {
        self.verify_worker(attempt)?;
        let row = read(&self.db, attempt)?.ok_or(FenceError::WrongGeneration)?;
        Ok(if row.exact(attempt)? == Phase::Admitted {
            row.port
        } else {
            None
        })
    }

    pub(super) fn cgroup(&self, attempt: Attempt) -> Result<Option<PathBuf>, FenceError> {
        self.verify_worker(attempt)?;
        let row = read(&self.db, attempt)?.ok_or(FenceError::WrongGeneration)?;
        row.exact(attempt)?;
        Ok(row.cgroup.map(PathBuf::from))
    }

    pub(super) fn resource_cgroup(&self, attempt: Attempt) -> Result<Option<PathBuf>, FenceError> {
        self.verify_worker(attempt)?;
        let row = read(&self.db, attempt)?.ok_or(FenceError::WrongGeneration)?;
        Ok(
            if row.exact(attempt)? == Phase::Admitted && row.port.is_some() {
                row.cgroup.map(PathBuf::from)
            } else {
                None
            },
        )
    }

    pub(super) fn publish(&mut self, attempt: Attempt, port: u16) -> Result<(), FenceError> {
        self.verify_worker(attempt)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row = read(&tx, attempt)?.ok_or(FenceError::WrongGeneration)?;
        let phase = row.exact(attempt)?;
        if phase != Phase::Admitted {
            return Err(FenceError::Phase(phase));
        }
        if row.port.is_some() {
            return Err(FenceError::WrongSpec);
        }
        tx.execute(
            "UPDATE writer SET port = ?1 WHERE workspace = ?2",
            params![port, attempt.workspace.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Durably revoke before supervisor I/O. A crash or unknown response leaves
    /// the same scope fenced and blocks replacement until stop can be proved.
    pub(super) async fn stop<F: Future<Output = anyhow::Result<()>>>(
        &mut self,
        attempt: Attempt,
        stop_scope: impl FnOnce(String, Option<PathBuf>) -> F,
    ) -> Result<(), FenceError> {
        let phase = self.transition(attempt, |phase| match phase {
            Phase::Stopped => Ok(Phase::Stopped),
            _ => Ok(Phase::Revoked),
        })?;
        if phase == Phase::Stopped {
            return Ok(());
        }
        // An admission that raced with stop had to publish its scope before
        // launch. Read that evidence after preventing further admissions.
        stop_scope(attempt.unit(), self.cgroup(attempt)?)
            .await
            .map_err(FenceError::StopUnconfirmed)?;
        self.transition(attempt, |phase| match phase {
            Phase::Revoked | Phase::Stopped => Ok(Phase::Stopped),
            other => Err(FenceError::Phase(other)),
        })?;
        Ok(())
    }

    fn verify_worker(&self, attempt: Attempt) -> Result<(), FenceError> {
        if self.worker != attempt.worker {
            return Err(FenceError::WrongWorker);
        }
        Ok(())
    }

    fn transition(
        &mut self,
        attempt: Attempt,
        next: impl FnOnce(Phase) -> Result<Phase, FenceError>,
    ) -> Result<Phase, FenceError> {
        self.verify_worker(attempt)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let from = exact(&tx, attempt)?;
        let to = next(from)?;
        if from != to {
            tx.execute(
                "UPDATE writer SET phase = ?1 WHERE workspace = ?2",
                params![to as i64, attempt.workspace.to_string()],
            )?;
        }
        tx.commit()?;
        Ok(to)
    }
}

fn stored_identity(db: &Connection) -> Result<Uuid, FenceError> {
    let stored: String = db.query_row(
        "SELECT id FROM installation WHERE singleton = 1",
        [],
        |row| row.get(0),
    )?;
    let id = Uuid::parse_str(&stored).map_err(|_| FenceError::WrongWorker)?;
    if id.is_nil() || stored != id.to_string() {
        return Err(FenceError::WrongWorker);
    }
    Ok(id)
}

fn connect(path: &Path) -> Result<Connection, FenceError> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(Duration::from_secs(2))?;
    db.pragma_update(None, "synchronous", "FULL")?;
    Ok(db)
}

fn read_only(path: &Path) -> Result<Connection, FenceError> {
    Ok(Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?)
}

struct Writer {
    coordinator: String,
    generation: u32,
    ticket: String,
    phase: Phase,
    spec: String,
    cgroup: Option<String>,
    port: Option<u16>,
    dispatched: bool,
}

impl Writer {
    fn verify_owner(&self, attempt: Attempt) -> Result<(), FenceError> {
        if self.coordinator != attempt.coordinator.to_string() {
            return Err(FenceError::WrongOwner);
        }
        Ok(())
    }

    fn exact(&self, attempt: Attempt) -> Result<Phase, FenceError> {
        self.verify_owner(attempt)?;
        if self.generation != attempt.generation.get() {
            return Err(FenceError::WrongGeneration);
        }
        if self.ticket != attempt.ticket.to_string() {
            return Err(FenceError::WrongTicket);
        }
        Ok(self.phase)
    }
}

fn exact(db: &Connection, attempt: Attempt) -> Result<Phase, FenceError> {
    read(db, attempt)?
        .ok_or(FenceError::WrongGeneration)?
        .exact(attempt)
}

fn read(db: &Connection, attempt: Attempt) -> Result<Option<Writer>, FenceError> {
    Ok(db
        .query_row(
        "SELECT coordinator, generation, ticket, phase, spec, cgroup, port, dispatched FROM writer WHERE workspace = ?1",
            [attempt.workspace.to_string()],
            |row| {
                let phase = match row.get::<_, i64>(3)? {
                    0 => Phase::Reserved,
                    1 => Phase::Admitted,
                    2 => Phase::Revoked,
                    3 => Phase::Stopped,
                    _ => return Err(rusqlite::Error::InvalidQuery),
                };
                Ok(Writer {
                    coordinator: row.get(0)?,
                    generation: row.get(1)?,
                    ticket: row.get(2)?,
                    phase,
                    spec: row.get(4)?,
                    cgroup: row.get(5)?,
                    port: row.get(6)?,
                    dispatched: row.get(7)?,
                })
            },
        )
        .optional()?)
}
