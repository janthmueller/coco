use rusqlite::Connection;

use super::StoreError;

pub(super) fn migrate(connection: &Connection) -> Result<(), StoreError> {
    let result = connection.execute_batch(
        "BEGIN IMMEDIATE;
         CREATE TABLE IF NOT EXISTS workspace_transfers (
            transfer_id TEXT PRIMARY KEY NOT NULL,
            workspace_id TEXT NOT NULL,
            identity TEXT NOT NULL CHECK (json_valid(identity)),
            phase TEXT NOT NULL CHECK (phase IN (
                'source_held', 'source_draining', 'source_sealed', 'source_released', 'source_cancelled',
                'target_held', 'target_verified', 'target_active'
            )),
            snapshot_digest BLOB CHECK (snapshot_digest IS NULL OR length(snapshot_digest) = 32),
            stop_id TEXT,
            verification_id TEXT,
            holds_workspace INTEGER GENERATED ALWAYS AS
                (phase NOT IN ('source_cancelled','target_active')) STORED,
            CHECK ((stop_id IS NOT NULL) =
                (phase IN ('source_draining','source_sealed','source_released'))),
            CHECK (phase NOT IN ('source_sealed','source_released','target_verified','target_active')
                OR snapshot_digest IS NOT NULL),
            CHECK ((verification_id IS NOT NULL) =
                (phase IN ('source_released','target_verified','target_active')))
         );
         CREATE UNIQUE INDEX IF NOT EXISTS workspace_transfer_active_hold
            ON workspace_transfers(workspace_id) WHERE holds_workspace = 1;
         CREATE TRIGGER IF NOT EXISTS workspace_transfer_prevents_removal
         BEFORE DELETE ON workspaces
         WHEN EXISTS(SELECT 1 FROM workspace_transfers
             WHERE workspace_id = OLD.id AND holds_workspace = 1)
         BEGIN SELECT RAISE(ABORT, 'workspace retained by a transfer'); END;
         PRAGMA user_version = 25;
         COMMIT;",
    );
    if result.is_err() {
        let _ = connection.execute_batch("ROLLBACK;");
    }
    result.map_err(StoreError::from)
}

pub(super) fn migrate_local_stop(connection: &Connection) -> Result<(), StoreError> {
    let result = (|| -> Result<(), StoreError> {
        connection.execute_batch("BEGIN IMMEDIATE;")?;
        if !super::table_has_columns(connection, "workspace_transfers", &["local_stop_scope"])? {
            connection.execute_batch(
                "ALTER TABLE workspace_transfers ADD COLUMN local_stop_scope TEXT
                 CHECK (local_stop_scope IS NULL OR (json_valid(local_stop_scope) AND stop_id IS NOT NULL));",
            )?;
        }
        if !super::table_has_columns(
            connection,
            "workspace_transfers",
            &["local_stop_confirmed_at_ms"],
        )? {
            connection.execute_batch(
                "ALTER TABLE workspace_transfers ADD COLUMN local_stop_confirmed_at_ms INTEGER
                 CHECK (local_stop_confirmed_at_ms IS NULL OR local_stop_scope IS NOT NULL);",
            )?;
        }
        connection.execute_batch("PRAGMA user_version = 26; COMMIT;")?;
        Ok(())
    })();
    if result.is_err() {
        let _ = connection.execute_batch("ROLLBACK;");
    }
    result
}

pub(super) fn migrate_target_copy(connection: &Connection) -> Result<(), StoreError> {
    let result = (|| -> Result<(), StoreError> {
        connection.execute_batch("BEGIN IMMEDIATE;")?;
        if !super::table_has_columns(connection, "workspace_transfers", &["target_copy_digest"])? {
            connection.execute_batch(
                "ALTER TABLE workspace_transfers ADD COLUMN target_copy_digest BLOB
                 CHECK (target_copy_digest IS NULL OR (
                   length(target_copy_digest) = 32 AND phase IN ('target_verified','target_active')
                 ));",
            )?;
        }
        connection.execute_batch("PRAGMA user_version = 27; COMMIT;")?;
        Ok(())
    })();
    if result.is_err() {
        let _ = connection.execute_batch("ROLLBACK;");
    }
    result
}

pub(super) fn migrate_handoff(connection: &Connection) -> Result<(), StoreError> {
    let result = (|| -> Result<(), StoreError> {
        connection.execute_batch("BEGIN IMMEDIATE;")?;
        if !super::table_has_columns(connection, "workspace_transfers", &["release_proof"])? {
            connection.execute_batch(
                "ALTER TABLE workspace_transfers ADD COLUMN release_proof TEXT
                 CHECK (release_proof IS NULL OR (phase = 'source_released' AND json_valid(release_proof)));",
            )?;
        }
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS workspace_transfer_mappings (
                transfer_id TEXT PRIMARY KEY NOT NULL REFERENCES workspace_transfers(transfer_id),
                proof TEXT NOT NULL CHECK (json_valid(proof)),
                mapping TEXT NOT NULL CHECK (json_valid(mapping)),
                prepared INTEGER NOT NULL DEFAULT 0 CHECK (prepared IN (0,1)),
                adoption_started INTEGER NOT NULL DEFAULT 0 CHECK (adoption_started IN (0,1)),
                CHECK (adoption_started = 0 OR prepared = 1)
             );
             PRAGMA user_version = 28; COMMIT;",
        )?;
        Ok(())
    })();
    if result.is_err() {
        let _ = connection.execute_batch("ROLLBACK;");
    }
    result
}

pub(super) fn migrate_recovery(connection: &Connection) -> Result<(), StoreError> {
    let result = (|| -> Result<(), StoreError> {
        connection.execute_batch("BEGIN IMMEDIATE;")?;
        if !super::table_has_columns(
            connection,
            "workspace_transfer_mappings",
            &["release_grant"],
        )? {
            connection.execute_batch(
                "ALTER TABLE workspace_transfer_mappings ADD COLUMN release_grant TEXT
                 CHECK (release_grant IS NULL OR (adoption_started = 1 AND json_valid(release_grant)));",
            )?;
        }
        connection.execute_batch("PRAGMA user_version = 30; COMMIT;")?;
        Ok(())
    })();
    if result.is_err() {
        let _ = connection.execute_batch("ROLLBACK;");
    }
    result
}

pub(super) fn migrate_target_cancellations(connection: &Connection) -> Result<(), StoreError> {
    let result = connection.execute_batch(
        "BEGIN IMMEDIATE;
         CREATE TABLE IF NOT EXISTS workspace_transfer_target_cancellations (
            transfer_id TEXT PRIMARY KEY NOT NULL,
            workspace_id TEXT NOT NULL,
            proof TEXT NOT NULL CHECK (json_valid(proof)),
            retained_worktree_path TEXT
         );
         CREATE INDEX IF NOT EXISTS workspace_transfer_cancelled_target_id
            ON workspace_transfer_target_cancellations(workspace_id);
         PRAGMA user_version = 31;
         COMMIT;",
    );
    if result.is_err() {
        let _ = connection.execute_batch("ROLLBACK;");
    }
    result.map_err(StoreError::from)
}

pub(super) fn migrate_source_completion(connection: &Connection) -> Result<(), StoreError> {
    let result = (|| -> Result<(), StoreError> {
        connection.execute_batch("BEGIN IMMEDIATE;")?;
        if !super::table_has_columns(connection, "workspace_transfers", &["activation_receipt"])? {
            connection.execute_batch(
                "ALTER TABLE workspace_transfers ADD COLUMN activation_receipt TEXT
                 CHECK (activation_receipt IS NULL OR (phase = 'source_released'
                     AND release_proof IS NOT NULL AND json_valid(activation_receipt)));",
            )?;
        }
        connection.execute_batch("PRAGMA user_version = 32; COMMIT;")?;
        Ok(())
    })();
    if result.is_err() {
        let _ = connection.execute_batch("ROLLBACK;");
    }
    result
}

pub(super) fn migrate_source_cleanup(connection: &Connection) -> Result<(), StoreError> {
    let result = connection.execute_batch(
        "BEGIN IMMEDIATE;
         CREATE TABLE IF NOT EXISTS workspace_transfer_source_cleanup (
            transfer_id TEXT PRIMARY KEY NOT NULL REFERENCES workspace_transfers(transfer_id),
            workspace_id TEXT NOT NULL UNIQUE,
            repository_id TEXT NOT NULL,
            workspace_name TEXT NOT NULL,
            binding TEXT NOT NULL CHECK (json_valid(binding)),
            removed INTEGER NOT NULL DEFAULT 0 CHECK (removed IN (0,1))
         );
         DROP TRIGGER IF EXISTS workspace_transfer_prevents_removal;
         CREATE TRIGGER workspace_transfer_prevents_removal
         BEFORE DELETE ON workspaces
         WHEN EXISTS(SELECT 1 FROM workspace_transfers
             WHERE workspace_id = OLD.id AND holds_workspace = 1)
           AND NOT EXISTS (
             SELECT 1 FROM workspace_transfer_source_cleanup c
             JOIN workspace_transfers t USING(transfer_id)
             WHERE c.workspace_id = OLD.id AND c.repository_id = OLD.repository_id
               AND c.workspace_name = OLD.name AND c.removed = 1 AND t.workspace_id = OLD.id
               AND t.phase = 'source_released' AND t.activation_receipt IS NOT NULL
           )
         BEGIN SELECT RAISE(ABORT, 'workspace retained by a transfer'); END;
         PRAGMA user_version = 33;
         COMMIT;",
    );
    if result.is_err() {
        let _ = connection.execute_batch("ROLLBACK;");
    }
    result.map_err(StoreError::from)
}
