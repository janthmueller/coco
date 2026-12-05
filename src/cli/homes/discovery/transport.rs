use std::collections::HashSet;
use std::ffi::OsString;
use std::io::{self, Write as _};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tokio::time::timeout;

use crate::cli::{clients, jump};
use crate::paths::CocoPaths;
use crate::protocol::{HomeJumpAttachParams, HomeJumpCatalog, MAX_HOME_JUMP_ROWS};
use crate::rpc::RpcClient;

use super::{
    ExitCode, Home, HomeJumpCatalogParams, HomeJumpQuery, HomeWorkspaceSelection, Inventory,
    Located,
};
use crate::cli::homes::{decode_frame, encode_frame, read, run_remote};

pub(in crate::cli) const JUMP_COMMAND: &str = "__home-jump-v1";
const MAX_CATALOG_BYTES: usize = 256 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum Request {
    Catalog { params: HomeJumpCatalogParams },
    Open { selection: HomeWorkspaceSelection },
}

pub(in crate::cli) async fn receive(argv: &[OsString]) -> Result<()> {
    let [frame] = argv else {
        bail!("expected one CoCo home jump request");
    };
    let request = decode_frame(frame.to_str().context("invalid CoCo home jump request")?)?;
    match request {
        Request::Catalog { params } => {
            let catalog = local_catalog(params).await?;
            let response = serde_json::to_vec(&catalog)?;
            ensure!(
                response.len() <= MAX_CATALOG_BYTES,
                "workspace home catalog exceeds its bound"
            );
            io::stdout().lock().write_all(&response)?;
            Ok(())
        }
        Request::Open { selection } => open_local(selection).await,
    }
}

pub(super) async fn collect<'a>(
    homes: &'a [Home],
    params: &HomeJumpCatalogParams,
) -> Inventory<'a> {
    let replies = read::collect(homes, DISCOVERY_TIMEOUT, |home| catalog(home, params)).await;
    let mut located = Vec::new();
    let mut unavailable = Vec::new();
    for (home, reply) in homes.iter().zip(replies) {
        match reply {
            Some(catalog) => {
                located.extend(catalog.workspaces.into_iter().map(|candidate| Located {
                    home,
                    generation: catalog.generation.clone(),
                    candidate,
                }));
            }
            None => unavailable.push(home),
        }
    }
    Inventory {
        located,
        unavailable,
    }
}

async fn catalog(home: &Home, params: &HomeJumpCatalogParams) -> Result<HomeJumpCatalog> {
    let catalog = match home {
        Home::Local => timeout(PROBE_TIMEOUT, local_catalog(params.clone())).await??,
        Home::Remote(target) => {
            read::remote(
                target,
                JUMP_COMMAND,
                &Request::Catalog {
                    params: params.clone(),
                },
                PROBE_TIMEOUT,
                MAX_CATALOG_BYTES,
            )
            .await?
        }
    };
    validate_reply(&catalog, params)?;
    Ok(catalog)
}

fn validate_reply(catalog: &HomeJumpCatalog, params: &HomeJumpCatalogParams) -> Result<()> {
    ensure!(
        !catalog.generation.is_empty()
            && catalog.generation.len() <= 64
            && catalog.workspaces.len() <= MAX_HOME_JUMP_ROWS,
        "invalid workspace home catalog"
    );
    let mut ids = HashSet::new();
    for entry in &catalog.workspaces {
        let matches = match &params.query {
            HomeJumpQuery::All => true,
            HomeJumpQuery::Name { name } => entry.name == *name,
            HomeJumpQuery::Id { workspace_id } => entry.workspace_id == *workspace_id,
        };
        ensure!(
            matches
                && !entry.workspace_id.is_nil()
                && ids.insert(entry.workspace_id)
                && !entry.name.is_empty()
                && entry.name.len() <= 63
                && !entry.name.chars().any(char::is_control)
                && entry.repository_path.is_absolute(),
            "invalid workspace home catalog entry"
        );
    }
    Ok(())
}

async fn local_catalog(params: HomeJumpCatalogParams) -> Result<HomeJumpCatalog> {
    let client = RpcClient::new(CocoPaths::from_env()?.socket_path);
    Ok(client.request(params).await?)
}

pub(super) async fn open(home: &Home, selection: HomeWorkspaceSelection) -> Result<ExitCode> {
    match home {
        Home::Local => open_local(selection).await.map(|_| ExitCode::SUCCESS),
        Home::Remote(target) => {
            let request = encode_frame(&Request::Open { selection })?;
            run_remote(target, JUMP_COMMAND, &request, true).await
        }
    }
}

async fn open_local(selection: HomeWorkspaceSelection) -> Result<()> {
    let paths = CocoPaths::from_env()?;
    let client = RpcClient::new(&paths.socket_path);
    let result = client
        .request(HomeJumpAttachParams {
            selection,
            client: clients::native_tui_metadata().await,
        })
        .await?;
    jump::jump(&paths, &client, result).await
}
