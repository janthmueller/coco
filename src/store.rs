use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

use chrono::Utc;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

pub(crate) const SUPPORTED_SCHEMA_VERSION: i64 = 38;

use crate::domain::{
    AuditOutcome, ContextMode, EventKind, EventSource, ProfileSnapshot, Repository, WorktreeMode,
};
#[cfg(test)]
use crate::domain::{Decision, DecisionKind, DecisionPrompt, TurnPhase};

#[cfg(test)]
mod decisions;
mod diagnostics;
mod events;
mod hooks;
mod migrations;
mod operations;
mod remote_worker;
mod resources;
mod rows;
mod signals;
mod turn_control;
mod usage;
mod worker_registrations;
pub(crate) use worker_registrations::WorkerUnregistration;
mod workspace_creations;
mod workspace_deletions;
mod workspace_transfers;
pub(crate) use workspace_transfers::{
    SourceCleanup, SourceCleanupBinding, TargetStage, WorkspaceTransferHold,
};
mod workspaces;

pub(crate) use diagnostics::{DiagnosticSnapshot, DiagnosticWorkspaceBinding};
use migrations::migrate;
use rows::{
    get_registered_repository_by_common_dir, get_registered_repository_by_root,
    get_repository_by_common_dir, get_repository_by_id, get_repository_by_root, map_repository,
    repository_provision_conflicts,
};

#[derive(Debug, Error)]
pub enum StoreError {
    #[error(transparent)]
    Signal(#[from] crate::domain::signals::SignalError),
    #[error(transparent)]
    Usage(#[from] crate::domain::usage::WorkspaceUsageError),
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("database filesystem error for {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("refusing database symlink or non-regular file: {0}")]
    UnsafeDatabasePath(PathBuf),
    #[error("path is not valid UTF-8 and cannot be represented in the wire/storage model: {0:?}")]
    NonUtf8Path(PathBuf),
    #[error("database schema version {0} is newer than this CoCo build supports")]
    UnsupportedSchema(i64),
    #[error("database mutex is poisoned")]
    Poisoned,
    #[error("the creation operation ID is retired or already belongs to a different workspace")]
    CreationKeyRetired,
    #[error("the deletion operation cannot be associated with this workspace or dispatched again")]
    DeletionClaimMismatch,
    #[error("worker MCP binding evidence is missing; loading is blocked")]
    WorkerMcpBindingMissing,
    #[error("remote worker binding or execution attempt did not match")]
    RemoteWorkerConflict,
    #[error(
        "wait for this workspace's active or uncertain work to settle before changing execution"
    )]
    WorkerAssignmentBusy,
    #[error(
        "home execution stop is pending; retry worker assign or use worker assign --on-home to keep it here"
    )]
    HomeExecutionStopPending,
    #[error(
        "remote worker stop is unconfirmed; use coco runtime stop before recovering this workspace"
    )]
    RemoteExecutorStopRequired,
    #[error("this workspace is held by a pending or completed transfer")]
    WorkspaceTransferHeld,
    #[error("workspace transfer does not match the saved identity, phase or evidence")]
    WorkspaceTransferConflict,
    #[error("a CoCo hook for this workspace is running or its previous execution is unconfirmed")]
    WorkspaceTransferHookBusy,
    #[error("{entity} not found: {id}")]
    NotFound { entity: &'static str, id: String },
    #[error("invalid {field} value in database: {value}")]
    InvalidStoredValue { field: &'static str, value: String },
    #[error(
        "invalid transition for workspace {workspace_id}: expected {expected}, observed {actual}"
    )]
    InvalidWorkspaceTransition {
        workspace_id: String,
        expected: String,
        actual: String,
    },
    #[cfg(test)]
    #[error("turn {turn_id} cannot complete with phase {phase}")]
    InvalidTurnCompletion { turn_id: String, phase: String },
    #[error("operation {operation_id} must be {expected}, but is {actual}")]
    InvalidOperationState {
        operation_id: String,
        expected: &'static str,
        actual: String,
    },
    #[error("operation {operation_id} already resolved to another native result")]
    OperationResultConflict { operation_id: String },
    #[error(
        "operation {operation_id} already has an interrupt attempt in another mode; inspect that attempt instead"
    )]
    InterruptModeConflict { operation_id: String },
    #[error(
        "operation {operation_id} belongs to workspace {actual_workspace_id}, not {expected_workspace_id}"
    )]
    OperationWorkspaceMismatch {
        operation_id: String,
        expected_workspace_id: String,
        actual_workspace_id: String,
    },
    #[error(
        "event turn {turn_id} belongs to workspace {turn_workspace_id}, not {event_workspace_id}"
    )]
    EventCorrelation {
        turn_id: String,
        turn_workspace_id: String,
        event_workspace_id: String,
    },
    #[error("decision {decision_id} must be pending, but is {actual}")]
    InvalidDecisionState { decision_id: String, actual: String },
    #[error("decision {decision_id} belongs to another App Server generation")]
    DecisionGenerationMismatch { decision_id: String },
    #[error(
        "workspace resource policy changed concurrently: expected revision {expected}, observed {actual}"
    )]
    ResourcePolicyRevisionMismatch { expected: u64, actual: u64 },
    #[error(
        "stop the workspace's Worker executor with coco runtime stop before changing its limits"
    )]
    WorkerResourcePolicyBusy,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewWorkspace {
    pub create_operation_id: Option<String>,
    /// Expected public claim, checked atomically at insertion. `None` means
    /// private creation and cannot consume any existing public intent.
    pub creation_request_sha256: Option<String>,
    pub temporary: Option<crate::domain::TemporaryWorkspacePolicy>,
    pub repository_id: String,
    pub name: String,
    pub context_mode: ContextMode,
    pub context: Value,
    pub profile: ProfileSnapshot,
    pub worktree_mode: WorktreeMode,
    pub branch_name: Option<String>,
    pub base_sha: Option<String>,
    pub worktree_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RepositoryUnregistration {
    Removed,
    HasWorkspaces(usize),
    NotRegistered,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WorkspaceDeletionIntent {
    pub(crate) delete_thread: bool,
    pub(crate) delete_branch: bool,
    pub(crate) discard_unretained_commits: bool,
    pub(crate) from_open: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EventDraft {
    pub workspace_id: Option<String>,
    pub turn_id: Option<String>,
    pub kind: EventKind,
    pub source: EventSource,
    pub source_method: Option<String>,
    pub occurred_at_ms: Option<i64>,
    pub payload: Value,
}

impl EventDraft {
    pub fn workspace(kind: EventKind, source: EventSource, payload: Value) -> Self {
        Self {
            workspace_id: None,
            turn_id: None,
            kind,
            source,
            source_method: None,
            occurred_at_ms: None,
            payload,
        }
    }
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTurn {
    pub operation_id: Option<String>,
    pub client_message_id: String,
    pub codex_turn_id: Option<String>,
    pub started_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationKind {
    TurnStart,
}

impl OperationKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TurnStart => "turn_start",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "turn_start" => Some(Self::TurnStart),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationState {
    Prepared,
    Dispatching,
    Accepted,
    Uncertain,
}

impl OperationState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::Dispatching => "dispatching",
            Self::Accepted => "accepted",
            Self::Uncertain => "uncertain",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "prepared" => Some(Self::Prepared),
            "dispatching" => Some(Self::Dispatching),
            "accepted" => Some(Self::Accepted),
            "uncertain" => Some(Self::Uncertain),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operation {
    pub id: String,
    pub operation_id: String,
    pub workspace_id: String,
    pub kind: OperationKind,
    pub request_fingerprint: String,
    pub native_result_id: Option<String>,
    pub state: OperationState,
    pub created_at_ms: i64,
    pub dispatch_started_at_ms: Option<i64>,
    pub result_recorded_at_ms: Option<i64>,
    pub native_thread_id: Option<String>,
    pub terminal_status: Option<crate::domain::turns::TurnTerminalStatus>,
    pub terminal_observed_at_ms: Option<i64>,
    pub interrupt_requested_at_ms: Option<i64>,
    pub interrupt_attempt: Option<crate::domain::turns::TurnInterruptAttempt>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewOperation {
    pub operation_id: String,
    pub workspace_id: String,
    pub kind: OperationKind,
    pub request_fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewThreadBinding {
    pub thread_id: String,
    pub parent_thread_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ThreadOperationAcceptance {
    pub workspace_id: String,
    pub profile: ProfileSnapshot,
    pub binding: NewThreadBinding,
    pub event: EventDraft,
    pub operation_id: String,
    pub native_result_id: String,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq)]
pub struct TurnCompletion {
    pub phase: TurnPhase,
    pub error: Option<Value>,
    pub completed_at_ms: Option<i64>,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq)]
pub struct NewDecision {
    pub workspace_id: String,
    pub turn_id: Option<String>,
    pub codex_thread_id: String,
    pub codex_turn_id: Option<String>,
    pub runtime_generation: String,
    pub native_request_id: Value,
    pub method: String,
    pub kind: DecisionKind,
    pub prompt: DecisionPrompt,
    pub native_options: Vec<Value>,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq)]
pub struct StoredDecision {
    pub decision: Decision,
    pub codex_thread_id: String,
    pub codex_turn_id: Option<String>,
    pub runtime_generation: String,
    pub native_request_id: Value,
    pub method: String,
    pub native_options: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AuditDraft {
    pub source: String,
    pub action: String,
    pub workspace_id: Option<String>,
    pub operation_id: Option<String>,
    pub outcome: AuditOutcome,
    pub details: Value,
    pub occurred_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReconciliationSummary {
    pub failed_workspace_preparations: usize,
    pub uncertain_operations: usize,
    pub stale_thread_snapshots: usize,
}

impl ReconciliationSummary {
    pub const fn total(self) -> usize {
        self.failed_workspace_preparations + self.uncertain_operations + self.stale_thread_snapshots
    }
}

pub struct Store {
    connection: Mutex<Connection>,
    diagnostic_path: Option<PathBuf>,
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        secure_database_path(path)?;
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        secure_file(path, 0o600)?;
        Self::from_connection(connection)
    }

    #[cfg(test)]
    pub fn in_memory() -> Result<Self, StoreError> {
        Self::from_connection(Connection::open_in_memory()?)
    }

    fn from_connection(connection: Connection) -> Result<Self, StoreError> {
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;",
        )?;
        migrate(&connection)?;
        let diagnostic_path = connection
            .path()
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        Ok(Self {
            connection: Mutex::new(connection),
            diagnostic_path,
        })
    }

    pub fn register_repository(&self, repository: &Repository) -> Result<Repository, StoreError> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let root_path = path_text(&repository.root_path)?;
        let git_common_dir = path_text(&repository.git_common_dir)?;
        if let Some(existing) =
            get_repository_by_common_dir(&transaction, &repository.git_common_dir)?
        {
            transaction.execute(
                "UPDATE repositories SET
                    root_path = CASE WHEN is_registered = 0 THEN ?1 ELSE root_path END,
                    display_name = CASE WHEN is_registered = 0 THEN ?2 ELSE display_name END,
                    is_linked_worktree = CASE
                        WHEN is_registered = 0 THEN ?3 ELSE is_linked_worktree
                    END,
                    updated_at_ms = CASE
                        WHEN is_registered = 0 THEN ?4 ELSE updated_at_ms
                    END,
                    is_registered = 1
                 WHERE id = ?5",
                params![
                    root_path,
                    repository.display_name,
                    repository.is_linked_worktree,
                    repository.updated_at_ms,
                    existing.id,
                ],
            )?;
            let existing = get_repository_by_id(&transaction, &existing.id)?.ok_or_else(|| {
                StoreError::NotFound {
                    entity: "repository",
                    id: existing.id,
                }
            })?;
            transaction.commit()?;
            return Ok(existing);
        }
        transaction.execute(
            "INSERT INTO repositories (
                id, root_path, git_common_dir, display_name, is_linked_worktree,
                created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(root_path) DO UPDATE SET
                git_common_dir = excluded.git_common_dir,
                display_name = excluded.display_name,
                is_linked_worktree = excluded.is_linked_worktree,
                is_registered = 1,
                updated_at_ms = excluded.updated_at_ms",
            params![
                repository.id,
                root_path,
                git_common_dir,
                repository.display_name,
                repository.is_linked_worktree,
                repository.created_at_ms,
                repository.updated_at_ms,
            ],
        )?;
        let stored =
            get_repository_by_root(&transaction, &repository.root_path)?.ok_or_else(|| {
                StoreError::NotFound {
                    entity: "repository",
                    id: repository.id.clone(),
                }
            })?;
        transaction.commit()?;
        Ok(stored)
    }

    pub(crate) fn repository_provision_path_occupied(
        &self,
        root: &Path,
        common_dir: &Path,
    ) -> Result<bool, StoreError> {
        let connection = self.lock()?;
        repository_provision_conflicts(&connection, root, common_dir, None)
    }

    /// Provisioning can create or reactivate an identity, but cannot rebind
    /// a checkout path to a different Git directory, even during registration.
    pub(crate) fn register_provisioned_repository(
        &self,
        repository: &Repository,
    ) -> Result<Option<Repository>, StoreError> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if repository_provision_conflicts(
            &transaction,
            &repository.root_path,
            &repository.git_common_dir,
            Some(&repository.id),
        )? {
            return Ok(None);
        }
        let changed = transaction.execute(
            "INSERT INTO repositories (
                id, root_path, git_common_dir, display_name, is_linked_worktree,
                created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(git_common_dir) DO UPDATE SET
                root_path = excluded.root_path,
                display_name = excluded.display_name,
                is_linked_worktree = excluded.is_linked_worktree,
                is_registered = 1,
                updated_at_ms = excluded.updated_at_ms
             WHERE repositories.is_registered = 0 AND repositories.id = excluded.id",
            params![
                repository.id,
                path_text(&repository.root_path)?,
                path_text(&repository.git_common_dir)?,
                repository.display_name,
                repository.is_linked_worktree,
                repository.created_at_ms,
                repository.updated_at_ms,
            ],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        let stored = get_repository_by_id(&transaction, &repository.id)?.ok_or_else(|| {
            StoreError::NotFound {
                entity: "repository",
                id: repository.id.clone(),
            }
        })?;
        transaction.commit()?;
        Ok(Some(stored))
    }

    pub fn repository_by_common_dir(&self, path: &Path) -> Result<Option<Repository>, StoreError> {
        let connection = self.lock()?;
        get_registered_repository_by_common_dir(&connection, path)
    }

    pub fn repository_by_id(&self, id: &str) -> Result<Option<Repository>, StoreError> {
        let connection = self.lock()?;
        get_repository_by_id(&connection, id)
    }

    pub fn registered_repository_by_root(
        &self,
        path: &Path,
    ) -> Result<Option<Repository>, StoreError> {
        let connection = self.lock()?;
        get_registered_repository_by_root(&connection, path)
    }

    pub fn list_repositories(&self) -> Result<Vec<Repository>, StoreError> {
        let connection = self.lock()?;
        let mut statement = connection.prepare(
            "SELECT id, root_path, git_common_dir, display_name, is_linked_worktree,
                created_at_ms, updated_at_ms FROM repositories
             WHERE is_registered = 1
             ORDER BY display_name, root_path, id",
        )?;
        statement
            .query_map([], map_repository)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    pub(crate) fn unregister_repository(
        &self,
        repository_id: &str,
    ) -> Result<RepositoryUnregistration, StoreError> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let is_registered = transaction
            .query_row(
                "SELECT is_registered FROM repositories WHERE id = ?1",
                [repository_id],
                |row| row.get::<_, bool>(0),
            )
            .optional()?;
        if is_registered != Some(true) {
            transaction.commit()?;
            return Ok(RepositoryUnregistration::NotRegistered);
        }
        let workspace_count = transaction.query_row(
            "SELECT count(*) FROM workspaces WHERE repository_id = ?1",
            [repository_id],
            |row| row.get::<_, i64>(0),
        )?;
        let workspace_count =
            usize::try_from(workspace_count).map_err(|_| StoreError::InvalidStoredValue {
                field: "repository workspace count",
                value: workspace_count.to_string(),
            })?;
        if workspace_count > 0 {
            transaction.commit()?;
            return Ok(RepositoryUnregistration::HasWorkspaces(workspace_count));
        }
        transaction.execute(
            "UPDATE repositories SET is_registered = 0, updated_at_ms = ?1 WHERE id = ?2",
            params![Utc::now().timestamp_millis(), repository_id],
        )?;
        transaction.commit()?;
        Ok(RepositoryUnregistration::Removed)
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>, StoreError> {
        self.connection.lock().map_err(|_| StoreError::Poisoned)
    }
}

fn json_to_sql_error(error: serde_json::Error) -> StoreError {
    StoreError::Database(rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

#[cfg(test)]
fn sanitized_error_columns(error: Option<&Value>) -> (Option<&str>, Option<&str>) {
    let Some(Value::Object(error)) = error else {
        return (None, None);
    };
    (
        error.get("code").and_then(Value::as_str),
        error.get("message").and_then(Value::as_str),
    )
}

fn secure_database_path(path: &Path) -> Result<(), StoreError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| StoreError::Io {
        path: parent.to_owned(),
        source,
    })?;
    if parent != Path::new(".") {
        let metadata = fs::symlink_metadata(parent).map_err(|source| StoreError::Io {
            path: parent.to_owned(),
            source,
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(StoreError::UnsafeDatabasePath(parent.to_owned()));
        }
    }
    if parent != Path::new(".") {
        secure_file(parent, 0o700)?;
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.file_type().is_file() => {
            return Err(StoreError::UnsafeDatabasePath(path.to_owned()));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut options = OpenOptions::new();
            options.create_new(true).write(true).read(true);
            #[cfg(unix)]
            options.mode(0o600);
            options.open(path).map_err(|source| StoreError::Io {
                path: path.to_owned(),
                source,
            })?;
        }
        Err(source) => {
            return Err(StoreError::Io {
                path: path.to_owned(),
                source,
            });
        }
    }
    Ok(())
}

fn secure_file(path: &Path, mode: u32) -> Result<(), StoreError> {
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|source| {
        StoreError::Io {
            path: path.to_owned(),
            source,
        }
    })?;
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

fn path_text(path: &Path) -> Result<&str, StoreError> {
    path.to_str()
        .ok_or_else(|| StoreError::NonUtf8Path(path.to_owned()))
}

fn new_id() -> String {
    Uuid::new_v4().to_string()
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests;
