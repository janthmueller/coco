//! Manage verified registrations without rewriting the operator's static catalog.

use std::collections::BTreeMap;
use std::sync::Arc;

use tokio::sync::Semaphore;

use crate::daemon::worker_agent::contract::{Action, Response};
use crate::domain::remote_worker::{WorkerRegistration, valid_worker_name};
use crate::protocol::{WorkerRemoveResult, WorkerSummary};
use crate::store::{Store, StoreError, WorkerUnregistration};

use super::{MAX_WORKERS, SshWorker, WorkerCatalog, link, ssh_summary};

pub(super) struct Enrollment {
    store: Arc<Store>,
    slot: Semaphore,
    can_register: bool,
}

#[derive(Debug, thiserror::Error)]
pub(in crate::daemon) enum RegistrationError {
    #[error("this home must enable the remote worker preview and COCO_ALLOW_WORKER_REGISTRATION=1")]
    NotAllowed,
    #[error("this home must enable COCO_ALLOW_WORKER_REGISTRATION=1 to remove registrations")]
    RemovalNotAllowed,
    #[error("another worker catalog change is running; try again")]
    Busy,
    #[error("a workspace placement is in progress; retry removal once it finishes")]
    PlacementBusy,
    #[error("worker is not registered on this home; run coco worker list")]
    NotRegistered,
    #[error("this worker is configured in workers.toml; manage that entry there")]
    Static,
    #[error("worker is assigned to {0} workspace(s); reassign or delete them before removal")]
    InUse(i64),
    #[error("invalid worker name, SSH alias or installation ID")]
    Invalid,
    #[error("this worker name, SSH alias or installation is already configured differently")]
    Conflict,
    #[error("at most {MAX_WORKERS} SSH workers may be configured")]
    Full,
    #[error(
        "the home could not verify this installation over SSH; check its SSH alias and that the same worker account has a matching CoCo build"
    )]
    Unverified,
    #[error("could not save worker catalog change: {0}")]
    Store(#[from] StoreError),
}

impl WorkerCatalog {
    pub(in crate::daemon) fn with_registrations(
        mut self,
        store: Arc<Store>,
        allowed: bool,
        remote_enabled: bool,
    ) -> anyhow::Result<Self> {
        use anyhow::Context as _;

        let entries = self.entries.get_mut().expect("new worker catalog lock");
        for registration in store.registered_workers()? {
            if let Some(entry) = new_entry(entries, &registration).with_context(|| {
                format!(
                    "registered worker '{}' conflicts with the home catalog",
                    registration.name
                )
            })? {
                entries.insert(registration.name, entry);
            }
        }
        self.enrollment = allowed.then(|| Enrollment {
            store,
            slot: Semaphore::new(1),
            can_register: remote_enabled,
        });
        Ok(self)
    }

    pub(in crate::daemon) async fn register(
        &self,
        registration: WorkerRegistration,
    ) -> Result<WorkerSummary, RegistrationError> {
        let enrollment = self
            .enrollment
            .as_ref()
            .filter(|enrollment| enrollment.can_register)
            .ok_or(RegistrationError::NotAllowed)?;
        let _guard = enrollment
            .slot
            .try_acquire()
            .map_err(|_| RegistrationError::Busy)?;
        let entry = new_entry(&self.entries(), &registration)?;
        if let Some(entry) = entry {
            if !matches!(
                link::request(
                    &registration.ssh,
                    registration.installation_id,
                    Action::Hello
                )
                .await,
                Ok(Response::ProvenWorker)
            ) {
                return Err(RegistrationError::Unverified);
            }
            // Only this slot adds entries. Do not publish before the insert,
            // and do not hold the catalog lock over an SSH request or DB I/O.
            enrollment.store.register_worker(&registration)?;
            self.entries
                .write()
                .expect("worker catalog lock poisoned")
                .insert(registration.name.clone(), entry);
        }
        Ok(ssh_summary(&registration.name))
    }

    pub(in crate::daemon) fn removal_allowed(&self) -> bool {
        self.enrollment.is_some()
    }

    pub(in crate::daemon) fn remove(
        &self,
        name: &str,
    ) -> Result<WorkerRemoveResult, RegistrationError> {
        let enrollment = self
            .enrollment
            .as_ref()
            .ok_or(RegistrationError::RemovalNotAllowed)?;
        if !valid_worker_name(name) {
            return Err(RegistrationError::Invalid);
        }
        let _guard = enrollment
            .slot
            .try_acquire()
            .map_err(|_| RegistrationError::Busy)?;
        let still_configured = self.static_names.contains(name);
        match enrollment.store.unregister_worker(name)? {
            WorkerUnregistration::Removed => {
                if !still_configured {
                    self.entries
                        .write()
                        .expect("worker catalog lock poisoned")
                        .remove(name);
                }
                Ok(WorkerRemoveResult { still_configured })
            }
            WorkerUnregistration::HasWorkspaces(count) => Err(RegistrationError::InUse(count)),
            WorkerUnregistration::NotRegistered if still_configured => {
                Err(RegistrationError::Static)
            }
            WorkerUnregistration::NotRegistered => Err(RegistrationError::NotRegistered),
        }
    }
}

fn new_entry(
    entries: &BTreeMap<String, SshWorker>,
    registration: &WorkerRegistration,
) -> Result<Option<SshWorker>, RegistrationError> {
    if !valid_worker_name(&registration.name)
        || !crate::ssh::valid_alias(&registration.ssh)
        || registration.installation_id.is_nil()
    {
        return Err(RegistrationError::Invalid);
    }
    let entry = SshWorker {
        ssh: registration.ssh.clone(),
        installation_id: Some(registration.installation_id),
    };
    if entries.iter().any(|(name, worker)| {
        name != &registration.name
            && (worker.ssh == entry.ssh || worker.installation_id == entry.installation_id)
    }) {
        return Err(RegistrationError::Conflict);
    }
    match entries.get(&registration.name) {
        Some(existing) if existing == &entry => Ok(None),
        Some(_) => Err(RegistrationError::Conflict),
        None if entries.len() >= MAX_WORKERS => Err(RegistrationError::Full),
        None => Ok(Some(entry)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[tokio::test]
    async fn removal_without_execution_keeps_matching_static_configuration() {
        let store = Arc::new(Store::in_memory().unwrap());
        let registration = WorkerRegistration {
            name: "desk".into(),
            ssh: "desk-host".into(),
            installation_id: Uuid::new_v4(),
        };
        let config = format!(
            "[workers.desk]\nssh = 'desk-host'\ninstallation_id = '{}'",
            registration.installation_id
        );
        store.register_worker(&registration).unwrap();
        let catalog = WorkerCatalog::parse(&config)
            .unwrap()
            .with_registrations(Arc::clone(&store), true, false)
            .unwrap();
        assert!(matches!(
            catalog.register(registration.clone()).await,
            Err(RegistrationError::NotAllowed)
        ));
        assert!(catalog.remove("desk").unwrap().still_configured);
        assert!(store.registered_workers().unwrap().is_empty());
        assert_eq!(
            catalog.installation("desk").unwrap().id,
            registration.installation_id
        );
        assert!(matches!(
            catalog.remove("desk"),
            Err(RegistrationError::Static)
        ));
    }
}
