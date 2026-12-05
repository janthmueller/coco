use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{DaemonMethod, DaemonRequest};
use crate::domain::DecisionState;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct HomeDecisionLookupParams {
    pub decision_id: Uuid,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum HomeDecisionLookup {
    Missing {
        decision_id: Uuid,
    },
    Found {
        decision_id: Uuid,
        state: DecisionState,
    },
}

impl DaemonRequest for HomeDecisionLookupParams {
    type Response = HomeDecisionLookup;
    const METHOD: DaemonMethod = DaemonMethod::DecisionHomeLookup;
}
