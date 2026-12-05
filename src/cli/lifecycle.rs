//! Keep the Home selection on every request in the ordinary lifecycle flow.

use crate::paths::CocoPaths;
use crate::protocol::{DaemonRequest, HomeLifecycleParams, HomeWorkspaceSelection};
use crate::rpc::{RpcClient, RpcClientError};

pub(super) struct Client {
    client: RpcClient,
    selection: Option<HomeWorkspaceSelection>,
}

impl Client {
    pub(super) fn new(paths: &CocoPaths, selection: Option<HomeWorkspaceSelection>) -> Self {
        Self {
            client: RpcClient::new(&paths.socket_path),
            selection,
        }
    }

    pub(super) async fn request<T: DaemonRequest>(
        &self,
        params: T,
    ) -> Result<T::Response, RpcClientError> {
        if let Some(selection) = &self.selection {
            self.client
                .request(HomeLifecycleParams {
                    selection: selection.clone(),
                    params,
                })
                .await
        } else {
            self.client.request(params).await
        }
    }
}
