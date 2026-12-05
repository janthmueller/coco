use std::path::{Path, PathBuf};

use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row};
use serde_json::Value;

#[cfg(test)]
use super::StoredDecision;
use super::{StoreError, path_text};
#[cfg(test)]
use crate::domain::{Audit, AuditOutcome, Decision, DecisionKind, DecisionPrompt, DecisionState};
use crate::domain::{
    CodexThreadStatus, ContextMode, EventKind, EventSource, NormalizedEvent, Repository,
    ThreadRuntimeSnapshot, Turn, TurnPhase, Workspace, WorkspaceAvailability, WorkspaceLifecycle,
    WorktreeMode, derive_workspace_runtime,
};
use crate::store::{Operation, OperationKind, OperationState};

pub(super) const WORKSPACE_SELECT: &str = "SELECT id, create_operation_id, repository_id, name,
    context_mode, context_json, profile_json, lifecycle, thread_status_json,
    thread_status_generation, thread_status_observed_at_ms, thread_status_is_fresh,
    worktree_mode, branch_name, base_sha, worktree_path, codex_thread_id, parent_thread_id,
    active_turn_id, last_error_code, last_error_message, created_at_ms, updated_at_ms,
    completed_at_ms, availability, thread_archived, closed_head_sha, closed_at_ms,
    temporary_cleanup_json FROM workspaces";

pub(super) const TURN_SELECT: &str = "SELECT id, workspace_id, operation_id, client_message_id,
    codex_turn_id, phase, requested_at_ms, started_at_ms, completed_at_ms, error_json FROM turns";

pub(super) const OPERATION_SELECT: &str = "SELECT id, operation_id, workspace_id, kind,
    request_fingerprint, native_result_id, state, created_at_ms, dispatch_started_at_ms,
    result_recorded_at_ms, native_thread_id, terminal_status, terminal_observed_at_ms,
    interrupt_requested_at_ms, interrupt_mode, interrupt_state FROM operations";

pub(super) const EVENT_SELECT: &str = "SELECT sequence, id, workspace_id, turn_id, kind, source,
    source_method, occurred_at_ms, recorded_at_ms, payload_json FROM events";

#[cfg(test)]
pub(super) const DECISION_SELECT: &str = "SELECT id, workspace_id, turn_id, codex_thread_id,
    codex_turn_id, runtime_generation, native_request_id_json, method, kind, state,
    prompt_json, native_options_json, received_at_ms, submitted_at_ms, resolved_at_ms
    FROM decisions";

#[cfg(test)]
pub(super) const AUDIT_SELECT: &str =
    "SELECT sequence, id, source, action, workspace_id, operation_id,
    outcome, details_json, occurred_at_ms FROM audit_events";

pub(super) fn map_repository(row: &Row<'_>) -> rusqlite::Result<Repository> {
    Ok(Repository {
        id: row.get(0)?,
        root_path: PathBuf::from(row.get::<_, String>(1)?),
        git_common_dir: PathBuf::from(row.get::<_, String>(2)?),
        display_name: row.get(3)?,
        is_linked_worktree: row.get(4)?,
        created_at_ms: row.get(5)?,
        updated_at_ms: row.get(6)?,
    })
}

pub(super) fn map_workspace(row: &Row<'_>) -> rusqlite::Result<Workspace> {
    let context_mode: String = row.get(4)?;
    let lifecycle: String = row.get(7)?;
    let worktree_mode: String = row.get(12)?;
    let availability: String = row.get(24)?;
    let lifecycle = WorkspaceLifecycle::parse(&lifecycle)
        .ok_or_else(|| invalid_value(7, "workspace lifecycle", &lifecycle))?;
    let availability = WorkspaceAvailability::parse(&availability)
        .ok_or_else(|| invalid_value(24, "workspace availability", &availability))?;
    let thread_runtime = map_thread_status(row)?;
    let codex_thread_id: Option<String> = row.get(16)?;
    let active_turn_id: Option<String> = row.get(18)?;
    let (phase, wait_reasons) = derive_workspace_runtime(
        lifecycle,
        availability,
        thread_runtime.as_ref(),
        active_turn_id.is_some(),
        codex_thread_id.is_some(),
    );
    Ok(Workspace {
        id: row.get(0)?,
        create_operation_id: row.get(1)?,
        temporary: optional_json_from_column(row, 28)?,
        repository_id: row.get(2)?,
        name: row.get(3)?,
        context_mode: ContextMode::parse(&context_mode)
            .ok_or_else(|| invalid_value(4, "context_mode", &context_mode))?,
        context: json_from_column(row, 5)?,
        profile: json_from_column(row, 6)?,
        lifecycle,
        availability,
        thread_runtime,
        phase,
        wait_reasons,
        worktree_mode: WorktreeMode::parse(&worktree_mode)
            .ok_or_else(|| invalid_value(12, "worktree_mode", &worktree_mode))?,
        branch_name: row.get(13)?,
        base_sha: row.get(14)?,
        worktree_path: row.get::<_, Option<String>>(15)?.map(PathBuf::from),
        codex_thread_id,
        parent_thread_id: row.get(17)?,
        active_turn_id,
        last_error_code: row.get(19)?,
        last_error_message: row.get(20)?,
        created_at_ms: row.get(21)?,
        updated_at_ms: row.get(22)?,
        completed_at_ms: row.get(23)?,
        thread_archived: row.get(25)?,
        closed_head_sha: row.get(26)?,
        closed_at_ms: row.get(27)?,
    })
}

fn map_thread_status(row: &Row<'_>) -> rusqlite::Result<Option<ThreadRuntimeSnapshot>> {
    let encoded: Option<String> = row.get(8)?;
    let Some(encoded) = encoded else {
        return Ok(None);
    };
    let status = serde_json::from_str::<CodexThreadStatus>(&encoded)
        .map(CodexThreadStatus::canonicalized)
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(8, Type::Text, Box::new(error))
        })?;
    Ok(Some(ThreadRuntimeSnapshot {
        status,
        recency_at_ms: None,
        model: None,
        reasoning_effort: None,
        runtime_generation: row.get(9)?,
        observed_at_ms: row.get(10)?,
        is_fresh: row.get(11)?,
    }))
}

pub(super) fn map_turn(row: &Row<'_>) -> rusqlite::Result<Turn> {
    let phase: String = row.get(5)?;
    Ok(Turn {
        id: row.get(0)?,
        workspace_id: row.get(1)?,
        operation_id: row.get(2)?,
        client_message_id: row.get(3)?,
        codex_turn_id: row.get(4)?,
        phase: TurnPhase::parse(&phase).ok_or_else(|| invalid_value(5, "turn phase", &phase))?,
        requested_at_ms: row.get(6)?,
        started_at_ms: row.get(7)?,
        completed_at_ms: row.get(8)?,
        error: json_option_from_column(row, 9)?,
    })
}

pub(super) fn map_operation(row: &Row<'_>) -> rusqlite::Result<Operation> {
    let kind: String = row.get(3)?;
    let state: String = row.get(6)?;
    let terminal: Option<String> = row.get(11)?;
    Ok(Operation {
        id: row.get(0)?,
        operation_id: row.get(1)?,
        workspace_id: row.get(2)?,
        kind: OperationKind::parse(&kind)
            .ok_or_else(|| invalid_value(3, "operation kind", &kind))?,
        request_fingerprint: row.get(4)?,
        native_result_id: row.get(5)?,
        state: OperationState::parse(&state)
            .ok_or_else(|| invalid_value(6, "operation state", &state))?,
        created_at_ms: row.get(7)?,
        dispatch_started_at_ms: row.get(8)?,
        result_recorded_at_ms: row.get(9)?,
        native_thread_id: row.get(10)?,
        terminal_status: terminal
            .map(|value| {
                crate::domain::turns::TurnTerminalStatus::parse(&value)
                    .ok_or_else(|| invalid_value(11, "terminal turn status", &value))
            })
            .transpose()?,
        terminal_observed_at_ms: row.get(12)?,
        interrupt_requested_at_ms: row.get(13)?,
        interrupt_attempt: map_interrupt_attempt(row)?,
    })
}

fn map_interrupt_attempt(
    row: &Row<'_>,
) -> rusqlite::Result<Option<crate::domain::turns::TurnInterruptAttempt>> {
    use crate::domain::turns::{
        TurnInterruptAttempt, TurnInterruptAttemptState, TurnInterruptMode,
    };
    let timestamp: Option<i64> = row.get(13)?;
    let mode: Option<String> = row.get(14)?;
    let state: Option<String> = row.get(15)?;
    match (timestamp, mode, state) {
        (None, None, None) => Ok(None),
        (Some(_), Some(mode), Some(state)) => Ok(Some(TurnInterruptAttempt {
            mode: TurnInterruptMode::parse(&mode)
                .ok_or_else(|| invalid_value(14, "interrupt mode", &mode))?,
            state: TurnInterruptAttemptState::parse(&state)
                .ok_or_else(|| invalid_value(15, "interrupt state", &state))?,
        })),
        _ => Err(invalid_value(
            14,
            "interrupt attempt",
            "incomplete attempt metadata",
        )),
    }
}

pub(super) fn map_event(row: &Row<'_>) -> rusqlite::Result<NormalizedEvent> {
    let kind: String = row.get(4)?;
    let source: String = row.get(5)?;
    Ok(NormalizedEvent {
        sequence: row.get(0)?,
        id: row.get(1)?,
        workspace_id: row.get(2)?,
        turn_id: row.get(3)?,
        kind: EventKind::parse(&kind).ok_or_else(|| invalid_value(4, "event kind", &kind))?,
        source: EventSource::parse(&source)
            .ok_or_else(|| invalid_value(5, "event source", &source))?,
        source_method: row.get(6)?,
        occurred_at_ms: row.get(7)?,
        recorded_at_ms: row.get(8)?,
        payload: json_from_column(row, 9)?,
    })
}

#[cfg(test)]
pub(super) fn map_stored_decision(row: &Row<'_>) -> rusqlite::Result<StoredDecision> {
    let kind: String = row.get(8)?;
    let state: String = row.get(9)?;
    Ok(StoredDecision {
        decision: Decision {
            id: row.get(0)?,
            workspace_id: row.get(1)?,
            turn_id: row.get(2)?,
            kind: DecisionKind::parse(&kind)
                .ok_or_else(|| invalid_value(8, "decision kind", &kind))?,
            state: DecisionState::parse(&state)
                .ok_or_else(|| invalid_value(9, "decision state", &state))?,
            prompt: json_from_column::<DecisionPrompt>(row, 10)?,
            received_at_ms: row.get(12)?,
            submitted_at_ms: row.get(13)?,
            resolved_at_ms: row.get(14)?,
        },
        codex_thread_id: row.get(3)?,
        codex_turn_id: row.get(4)?,
        runtime_generation: row.get(5)?,
        native_request_id: json_from_column::<Value>(row, 6)?,
        method: row.get(7)?,
        native_options: json_from_column::<Vec<Value>>(row, 11)?,
    })
}

#[cfg(test)]
pub(super) fn map_audit(row: &Row<'_>) -> rusqlite::Result<Audit> {
    let outcome: String = row.get(6)?;
    Ok(Audit {
        sequence: row.get(0)?,
        id: row.get(1)?,
        source: row.get(2)?,
        action: row.get(3)?,
        workspace_id: row.get(4)?,
        operation_id: row.get(5)?,
        outcome: AuditOutcome::parse(&outcome)
            .ok_or_else(|| invalid_value(6, "audit outcome", &outcome))?,
        details: json_from_column(row, 7)?,
        occurred_at_ms: row.get(8)?,
    })
}

fn optional_json_from_column<T: serde::de::DeserializeOwned>(
    row: &Row<'_>,
    column: usize,
) -> rusqlite::Result<Option<T>> {
    row.get::<_, Option<String>>(column)?
        .map(|value| {
            serde_json::from_str(&value).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(column, Type::Text, Box::new(error))
            })
        })
        .transpose()
}

fn json_from_column<T: serde::de::DeserializeOwned>(
    row: &Row<'_>,
    index: usize,
) -> rusqlite::Result<T> {
    let encoded: String = row.get(index)?;
    serde_json::from_str(&encoded).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(index, Type::Text, Box::new(error))
    })
}

fn json_option_from_column(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<Value>> {
    row.get::<_, Option<String>>(index)?
        .map(|encoded| {
            serde_json::from_str(&encoded).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(index, Type::Text, Box::new(error))
            })
        })
        .transpose()
}

fn invalid_value(index: usize, field: &'static str, value: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        index,
        Type::Text,
        Box::new(StoreError::InvalidStoredValue {
            field,
            value: value.to_owned(),
        }),
    )
}

pub(super) fn get_repository_by_root(
    connection: &Connection,
    path: &Path,
) -> Result<Option<Repository>, StoreError> {
    connection
        .query_row(
            "SELECT id, root_path, git_common_dir, display_name, is_linked_worktree,
                created_at_ms, updated_at_ms FROM repositories WHERE root_path = ?1",
            [path_text(path)?],
            map_repository,
        )
        .optional()
        .map_err(StoreError::from)
}

pub(super) fn get_registered_repository_by_root(
    connection: &Connection,
    path: &Path,
) -> Result<Option<Repository>, StoreError> {
    connection
        .query_row(
            "SELECT id, root_path, git_common_dir, display_name, is_linked_worktree,
                created_at_ms, updated_at_ms FROM repositories
             WHERE root_path = ?1 AND is_registered = 1",
            [path_text(path)?],
            map_repository,
        )
        .optional()
        .map_err(StoreError::from)
}

pub(super) fn get_repository_by_id(
    connection: &Connection,
    id: &str,
) -> Result<Option<Repository>, StoreError> {
    connection
        .query_row(
            "SELECT id, root_path, git_common_dir, display_name, is_linked_worktree,
                created_at_ms, updated_at_ms FROM repositories WHERE id = ?1",
            [id],
            map_repository,
        )
        .optional()
        .map_err(StoreError::from)
}

pub(super) fn get_repository_by_common_dir(
    connection: &Connection,
    path: &Path,
) -> Result<Option<Repository>, StoreError> {
    connection
        .query_row(
            "SELECT id, root_path, git_common_dir, display_name, is_linked_worktree,
                created_at_ms, updated_at_ms FROM repositories WHERE git_common_dir = ?1",
            [path_text(path)?],
            map_repository,
        )
        .optional()
        .map_err(StoreError::from)
}

pub(super) fn get_registered_repository_by_common_dir(
    connection: &Connection,
    path: &Path,
) -> Result<Option<Repository>, StoreError> {
    connection
        .query_row(
            "SELECT id, root_path, git_common_dir, display_name, is_linked_worktree,
                created_at_ms, updated_at_ms FROM repositories
             WHERE git_common_dir = ?1 AND is_registered = 1",
            [path_text(path)?],
            map_repository,
        )
        .optional()
        .map_err(StoreError::from)
}

pub(super) fn repository_provision_conflicts(
    connection: &Connection,
    root: &Path,
    common_dir: &Path,
    id: Option<&str>,
) -> Result<bool, StoreError> {
    let root = path_text(root)?;
    let common_dir = path_text(common_dir)?;
    Ok(connection.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM repositories
            WHERE (root_path = ?1 OR git_common_dir = ?2 OR id = ?3)
              AND (is_registered = 1 OR git_common_dir <> ?2
                   OR (?3 IS NOT NULL AND id <> ?3))
        )",
        rusqlite::params![root, common_dir, id],
        |row| row.get(0),
    )?)
}

pub(super) fn get_workspace_by_id(
    connection: &Connection,
    id: &str,
) -> Result<Option<Workspace>, StoreError> {
    connection
        .query_row(
            &format!("{} WHERE id = ?1", WORKSPACE_SELECT),
            [id],
            map_workspace,
        )
        .optional()
        .map_err(StoreError::from)
}

pub(super) fn require_workspace(
    connection: &Connection,
    id: &str,
) -> Result<Workspace, StoreError> {
    get_workspace_by_id(connection, id)?.ok_or_else(|| StoreError::NotFound {
        entity: "workspace",
        id: id.to_owned(),
    })
}

pub(super) fn get_turn_by_id(
    connection: &Connection,
    id: &str,
) -> Result<Option<Turn>, StoreError> {
    connection
        .query_row(&format!("{} WHERE id = ?1", TURN_SELECT), [id], map_turn)
        .optional()
        .map_err(StoreError::from)
}

pub(super) fn require_turn(connection: &Connection, id: &str) -> Result<Turn, StoreError> {
    get_turn_by_id(connection, id)?.ok_or_else(|| StoreError::NotFound {
        entity: "turn",
        id: id.to_owned(),
    })
}
