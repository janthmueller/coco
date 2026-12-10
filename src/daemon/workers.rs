//! The coordinator host owns a passive inventory. A separate explicit probe
//! may use a known SSH alias; the catalog does not own workspace execution.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::path::Path;
use std::sync::RwLock;

use serde::Deserialize;
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::coordinator::{ExpectedWorkerCheckout, WorkerCheckoutProbe};
use crate::daemon::worker_agent::contract::{Action, CheckoutExpectation, Response, SharedPaths};
use crate::domain::remote_worker::{Installation, Placement, valid_worker_name};
use crate::protocol::{
    DiagnosticCheck, DiagnosticStatus, WorkerDoctorResult, WorkerKind, WorkerSummary,
};

mod bridge;
pub(super) mod experiment;
mod files;
mod link;
mod probe;
mod registration;
pub(super) use registration::RegistrationError;
pub(super) mod runtime;

const MAX_CONFIG_BYTES: u64 = 64 * 1024;
const MAX_WORKERS: usize = 64;

pub(super) struct WorkerCatalog {
    entries: RwLock<BTreeMap<String, SshWorker>>,
    static_names: BTreeSet<String>,
    diagnostic_slot: Semaphore,
    enrollment: Option<registration::Enrollment>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    workers: BTreeMap<String, SshWorker>,
}

#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct SshWorker {
    ssh: String,
    installation_id: Option<Uuid>,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum CatalogError {
    #[error("could not read worker configuration: {0}")]
    Io(#[from] io::Error),
    #[error("worker configuration must be a regular file of at most 64 KiB")]
    InvalidFile,
    #[error("invalid worker configuration; expected [workers.NAME] with an ssh alias")]
    InvalidConfig,
    #[error("at most {MAX_WORKERS} SSH workers may be configured")]
    TooMany,
    #[error("worker names must use lowercase letters, digits or hyphens; local is reserved")]
    InvalidName,
    #[error("invalid SSH alias for worker {0}; use a destination from your SSH config")]
    InvalidAlias(String),
}

#[derive(Debug, thiserror::Error)]
pub(super) enum LookupError {
    #[error("worker is not configured; run coco worker list")]
    Unknown,
    #[error("use coco doctor to check local execution")]
    Local,
    #[error("a worker check is already running; retry when it finishes")]
    Busy,
}

impl WorkerCatalog {
    fn entries(&self) -> std::sync::RwLockReadGuard<'_, BTreeMap<String, SshWorker>> {
        self.entries.read().expect("worker catalog lock poisoned")
    }

    fn installation(&self, name: &str) -> Option<Installation> {
        Some(Installation {
            name: name.to_owned(),
            id: self.entries().get(name)?.installation_id?,
        })
    }

    fn installations_with_id(&self, id: Uuid) -> Vec<Installation> {
        self.entries()
            .iter()
            .filter(|(_, entry)| entry.installation_id == Some(id))
            .map(|(name, _)| Installation {
                name: name.clone(),
                id,
            })
            .collect()
    }

    fn target(&self, name: &str, installation: Uuid) -> Option<String> {
        self.entries()
            .get(name)
            .filter(|entry| entry.installation_id == Some(installation))
            .map(|entry| entry.ssh.clone())
    }

    pub(super) fn load(path: &Path) -> Result<Self, CatalogError> {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Inspect the already opened file; a FIFO cannot block startup.
            options.custom_flags(libc::O_NONBLOCK);
        }
        let file = match options.open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // An absent optional config is normal; a broken symlink is not.
                return match std::fs::symlink_metadata(path) {
                    Err(missing) if missing.kind() == io::ErrorKind::NotFound => Self::parse(""),
                    _ => Err(error.into()),
                };
            }
            Err(error) => return Err(error.into()),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() > MAX_CONFIG_BYTES {
            return Err(CatalogError::InvalidFile);
        }
        let mut bytes = Vec::new();
        file.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_CONFIG_BYTES {
            return Err(CatalogError::InvalidFile);
        }
        Self::parse(std::str::from_utf8(&bytes).map_err(|_| CatalogError::InvalidConfig)?)
    }

    fn parse(input: &str) -> Result<Self, CatalogError> {
        let config: Config = toml::from_str(input).map_err(|_| CatalogError::InvalidConfig)?;
        if config.workers.len() > MAX_WORKERS {
            return Err(CatalogError::TooMany);
        }
        for (name, worker) in &config.workers {
            if !valid_worker_name(name) {
                return Err(CatalogError::InvalidName);
            }
            if !crate::ssh::valid_alias(&worker.ssh) {
                return Err(CatalogError::InvalidAlias(name.clone()));
            }
        }
        Ok(Self {
            static_names: config.workers.keys().cloned().collect(),
            entries: RwLock::new(config.workers),
            diagnostic_slot: Semaphore::new(1),
            enrollment: None,
        })
    }

    pub(super) fn list(&self) -> Vec<WorkerSummary> {
        std::iter::once(WorkerSummary {
            name: "local".to_owned(),
            kind: WorkerKind::Local,
        })
        .chain(self.entries().keys().map(|name| ssh_summary(name)))
        .collect()
    }

    pub(super) async fn diagnose(
        &self,
        name: &str,
        home_version: Option<&str>,
    ) -> Result<WorkerDoctorResult, LookupError> {
        if name == "local" {
            return Err(LookupError::Local);
        }
        let worker = self
            .entries()
            .get(name)
            .cloned()
            .ok_or(LookupError::Unknown)?;
        let _guard = self
            .diagnostic_slot
            .try_acquire()
            .map_err(|_| LookupError::Busy)?;
        let mut checks = probe::check(&worker.ssh, home_version).await;
        if let Some(installation) = worker.installation_id {
            let pinned = matches!(
                link::request(&worker.ssh, installation, Action::Hello).await,
                Ok(Response::ProvenWorker)
            );
            let (status, message) = if pinned {
                (
                    DiagnosticStatus::Ok,
                    "Verified configured worker installation",
                )
            } else {
                (
                    DiagnosticStatus::Error,
                    "Could not verify configured worker installation",
                )
            };
            checks.push(DiagnosticCheck::new(
                "worker.installation",
                "Installation",
                status,
                message,
            ));
        }
        Ok(WorkerDoctorResult {
            worker: ssh_summary(name),
            checks,
        })
    }

    async fn diagnose_checkout(
        &self,
        placement: &Placement,
        checkout: Option<ExpectedWorkerCheckout<'_>>,
    ) -> WorkerCheckoutProbe {
        let Some(alias) = self.target(&placement.name, placement.worker) else {
            return WorkerCheckoutProbe::NotConfigured;
        };
        let Ok(_guard) = self.diagnostic_slot.try_acquire() else {
            return WorkerCheckoutProbe::Busy;
        };
        let expectation = checkout.map(|checkout| CheckoutExpectation {
            paths: SharedPaths {
                worktree: placement.worktree.clone(),
                common_dir: placement.common_dir.clone(),
            },
            branch_name: match checkout {
                ExpectedWorkerCheckout::Branch(name) => Some(name.to_owned()),
                ExpectedWorkerCheckout::Detached => None,
            },
        });
        match link::request(
            &alias,
            placement.worker,
            Action::DiagnosePaths {
                checkout: expectation,
            },
        )
        .await
        {
            Ok(Response::CheckoutInspected { inspection }) if checkout.is_some() => {
                WorkerCheckoutProbe::Verified {
                    inspection: Some(inspection),
                }
            }
            Ok(Response::ProvenWorker) if checkout.is_none() => {
                WorkerCheckoutProbe::Verified { inspection: None }
            }
            _ => WorkerCheckoutProbe::Unconfirmed,
        }
    }
}

fn ssh_summary(name: &str) -> WorkerSummary {
    WorkerSummary {
        name: name.to_owned(),
        kind: WorkerKind::Ssh,
    }
}

#[cfg(test)]
mod tests;
