use rusqlite::Connection;

use super::StoreError;

pub(super) fn migrate(connection: &Connection) -> Result<(), StoreError> {
    let result = connection.execute_batch(
        "BEGIN IMMEDIATE;
         CREATE TABLE IF NOT EXISTS workspace_worker_routes (
            workspace_id TEXT PRIMARY KEY REFERENCES workspaces(id) ON DELETE CASCADE,
            placement TEXT NOT NULL CHECK (json_valid(placement)),
            attempt TEXT CHECK (attempt IS NULL OR (
                json_valid(attempt) AND json_extract(attempt, '$.stage') IS NOT NULL
                AND json_extract(attempt, '$.stage') IN ('planned','requested','registered','stopped')
            ))
         );
         CREATE TRIGGER IF NOT EXISTS workspace_worker_route_requires_stop
         BEFORE DELETE ON workspace_worker_routes
         WHEN OLD.attempt IS NOT NULL AND json_extract(OLD.attempt, '$.stage') <> 'stopped'
         BEGIN SELECT RAISE(ABORT, 'remote executor stop has not been confirmed'); END;
         PRAGMA user_version = 22;
         COMMIT;",
    );
    if result.is_err() {
        let _ = connection.execute_batch("ROLLBACK;");
    }
    result.map_err(StoreError::from)
}

pub(super) fn migrate_authority(connection: &Connection) -> Result<(), StoreError> {
    let result = connection.execute_batch(
        "BEGIN IMMEDIATE;
         CREATE TABLE IF NOT EXISTS worker_route_authority (
            singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
            id TEXT NOT NULL
         );
         PRAGMA user_version = 23;
         COMMIT;",
    );
    if result.is_err() {
        let _ = connection.execute_batch("ROLLBACK;");
    }
    result.map_err(StoreError::from)
}

pub(super) fn migrate_stop_boundary(connection: &Connection) -> Result<(), StoreError> {
    let result = connection.execute_batch(
        "BEGIN IMMEDIATE;
         DROP TRIGGER IF EXISTS workspace_worker_route_requires_stop;
         CREATE TRIGGER workspace_worker_route_requires_stop
         BEFORE DELETE ON workspace_worker_routes
         WHEN OLD.attempt IS NOT NULL AND json_extract(OLD.attempt, '$.stage') IN ('requested', 'registered')
         BEGIN SELECT RAISE(ABORT, 'remote executor stop has not been confirmed'); END;
         PRAGMA user_version = 24;
         COMMIT;",
    );
    if result.is_err() {
        let _ = connection.execute_batch("ROLLBACK;");
    }
    result.map_err(StoreError::from)
}

pub(super) fn migrate_assignment(connection: &Connection) -> Result<(), StoreError> {
    let result = connection.execute_batch(
        "BEGIN IMMEDIATE;
         CREATE TABLE IF NOT EXISTS workspace_worker_assignment_state (
            workspace_id TEXT PRIMARY KEY REFERENCES workspaces(id) ON DELETE CASCADE,
            revision TEXT,
            assigned_remote INTEGER CHECK (assigned_remote IN (0, 1)),
            home_admitted INTEGER NOT NULL CHECK (home_admitted IN (0, 1))
         );
         CREATE TABLE IF NOT EXISTS workspace_worker_parked_attempts (
            workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
            installation TEXT NOT NULL,
            placement TEXT NOT NULL CHECK (json_valid(placement)),
            attempt TEXT NOT NULL CHECK (json_valid(attempt) AND json_extract(attempt, '$.stage') IS NOT NULL
                AND json_extract(attempt, '$.stage') IN ('planned', 'stopped')),
            PRIMARY KEY (workspace_id, installation)
         );
         PRAGMA user_version = 34;
         COMMIT;",
    );
    if result.is_err() {
        let _ = connection.execute_batch("ROLLBACK;");
    }
    result.map_err(StoreError::from)
}

pub(super) fn migrate_home_execution(connection: &Connection) -> Result<(), StoreError> {
    let result = connection.execute_batch(
        "BEGIN IMMEDIATE;
         CREATE TABLE IF NOT EXISTS workspace_home_execution (
            workspace_id TEXT PRIMARY KEY REFERENCES workspaces(id) ON DELETE CASCADE,
            binding TEXT NOT NULL,
            stop_scope TEXT CHECK (stop_scope IS NULL OR json_valid(stop_scope)),
            stop_confirmed INTEGER NOT NULL DEFAULT 0 CHECK (stop_confirmed IN (0, 1)),
            CHECK (stop_scope IS NOT NULL OR stop_confirmed = 0)
         );
         CREATE TRIGGER IF NOT EXISTS workspace_home_execution_requires_stop_resolution
         BEFORE DELETE ON workspaces WHEN EXISTS (
            SELECT 1 FROM workspace_home_execution
            WHERE workspace_id = OLD.id AND stop_scope IS NOT NULL
         )
         BEGIN SELECT RAISE(ABORT, 'home execution stop is pending'); END;
         PRAGMA user_version = 35;
         COMMIT;",
    );
    if result.is_err() {
        let _ = connection.execute_batch("ROLLBACK;");
    }
    result.map_err(StoreError::from)
}
