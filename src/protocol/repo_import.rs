//! Private local-socket binding for the fixed-root repository receiver.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{DaemonMethod, DaemonRequest, Repository};

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(crate) enum RepositoryProvisionParams {
    Identity,
    Check { instance: Uuid, path: PathBuf },
    Register { instance: Uuid, path: PathBuf },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(crate) enum RepositoryProvisionResult {
    Identity { instance: Uuid },
    Available,
    Registered { repository: Repository },
}

impl DaemonRequest for RepositoryProvisionParams {
    type Response = RepositoryProvisionResult;
    const METHOD: DaemonMethod = DaemonMethod::RepositoryProvision;
}
