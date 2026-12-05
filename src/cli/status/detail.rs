use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use crate::protocol::{
    AccountQuotaResult, RepositoryScope, WorkspaceGetParams, WorkspaceStatusResult,
    WorkspaceUsageItem,
};
use crate::rpc::RpcClient;

use super::{StatusProjection, account_quota, workspace_usage};

pub(in crate::cli) struct DetailQuery<'a> {
    pub(in crate::cli) scope: RepositoryScope,
    pub(in crate::cli) reference: &'a str,
    pub(in crate::cli) projection: StatusProjection,
    pub(in crate::cli) json: bool,
    pub(in crate::cli) exact_id: bool,
}

#[derive(Serialize, Deserialize)]
pub(in crate::cli) struct StatusDetail {
    pub(in crate::cli) status: WorkspaceStatusResult,
    pub(in crate::cli) usage: Option<WorkspaceUsageItem>,
    pub(in crate::cli) quota: Option<AccountQuotaResult>,
}

impl DetailQuery<'_> {
    pub(in crate::cli) async fn read(&self, client: &RpcClient) -> Result<StatusDetail> {
        let status: WorkspaceStatusResult = client
            .request_with_workspace_projection(
                WorkspaceGetParams {
                    scope: self.scope.clone(),
                    workspace: self.reference.to_owned(),
                    include_resources: self.projection.resources || self.json,
                    include_clients: self.projection.clients || self.json,
                },
                self.projection.execution,
                self.projection.executor,
            )
            .await?;
        if self.exact_id {
            check_id(&status.workspace.id, self.reference)?;
        }
        let usage = workspace_usage(client, &status, self.projection.usage).await?;
        if self.exact_id
            && let Some(usage) = &usage
        {
            check_id(&usage.workspace.id, self.reference)?;
        }
        let quota = account_quota(client, self.projection.quota).await?;
        Ok(StatusDetail {
            status,
            usage,
            quota,
        })
    }
}

impl StatusDetail {
    pub(in crate::cli) fn check_id(&self, expected: &str) -> Result<()> {
        check_id(&self.status.workspace.id, expected)?;
        if let Some(usage) = &self.usage {
            check_id(&usage.workspace.id, expected)?;
        }
        Ok(())
    }
}

fn check_id(actual: &str, expected: &str) -> Result<()> {
    ensure!(
        actual == expected,
        "the exact workspace is no longer available"
    );
    Ok(())
}
