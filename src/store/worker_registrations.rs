use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params, types::Type};
use uuid::Uuid;

use crate::domain::remote_worker::WorkerRegistration;

use super::{Store, StoreError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerUnregistration {
    NotRegistered,
    HasWorkspaces(i64),
    Removed,
}

pub(super) fn migrate(connection: &Connection) -> Result<(), StoreError> {
    let result = connection.execute_batch(
        "BEGIN IMMEDIATE;
         CREATE TABLE IF NOT EXISTS registered_workers (
            name TEXT PRIMARY KEY NOT NULL,
            ssh TEXT NOT NULL UNIQUE,
            installation_id TEXT NOT NULL UNIQUE
         ) STRICT;
         PRAGMA user_version = 36;
         COMMIT;",
    );
    if result.is_err() {
        let _ = connection.execute_batch("ROLLBACK;");
    }
    result.map_err(StoreError::from)
}

impl Store {
    pub(crate) fn registered_workers(&self) -> Result<Vec<WorkerRegistration>, StoreError> {
        let connection = self.lock()?;
        let mut statement = connection
            .prepare("SELECT name, ssh, installation_id FROM registered_workers ORDER BY name")?;
        Ok(statement.query_map([], map)?.collect::<Result<_, _>>()?)
    }

    pub(crate) fn register_worker(
        &self,
        registration: &WorkerRegistration,
    ) -> Result<(), StoreError> {
        self.lock()?.execute(
            "INSERT INTO registered_workers (name, ssh, installation_id) VALUES (?1, ?2, ?3)",
            params![
                registration.name,
                registration.ssh,
                registration.installation_id.to_string()
            ],
        )?;
        Ok(())
    }

    pub(crate) fn unregister_worker(&self, name: &str) -> Result<WorkerUnregistration, StoreError> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let worker: Option<String> = transaction
            .query_row(
                "SELECT installation_id FROM registered_workers WHERE name = ?1",
                [name],
                |row| row.get(0),
            )
            .optional()?;
        let Some(worker) = worker else {
            return Ok(WorkerUnregistration::NotRegistered);
        };
        let workspaces: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM workspace_worker_routes WHERE json_extract(placement, '$.worker') = ?1",
            [&worker], |row| row.get(0),
        )?;
        if workspaces != 0 {
            return Ok(WorkerUnregistration::HasWorkspaces(workspaces));
        }
        transaction.execute(
            "DELETE FROM registered_workers WHERE name = ?1 AND installation_id = ?2",
            params![name, worker],
        )?;
        transaction.commit()?;
        Ok(WorkerUnregistration::Removed)
    }
}

fn map(row: &Row<'_>) -> rusqlite::Result<WorkerRegistration> {
    let id: String = row.get(2)?;
    Ok(WorkerRegistration {
        name: row.get(0)?,
        ssh: row.get(1)?,
        installation_id: Uuid::parse_str(&id).map_err(|source| {
            rusqlite::Error::FromSqlConversionFailure(2, Type::Text, Box::new(source))
        })?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_35_upgrades_and_registers_unique_pins_across_reopen() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("store.db");
        Store::open(&path)
            .unwrap()
            .lock()
            .unwrap()
            .execute_batch("DROP TABLE registered_workers; PRAGMA user_version = 35;")
            .unwrap();
        let store = Store::open(&path).unwrap();
        assert!(store.registered_workers().unwrap().is_empty());
        let registration = WorkerRegistration {
            name: "desk".into(),
            ssh: "desk-home".into(),
            installation_id: Uuid::new_v4(),
        };
        store.register_worker(&registration).unwrap();
        assert!(store.register_worker(&registration).is_err());
        drop(store);
        assert_eq!(
            Store::open(&path).unwrap().registered_workers().unwrap(),
            [registration]
        );
    }
}
