//! Read-only named lookup. The catalog may have several candidates. Status
//! details and follow always bind to one captured UUID on one home.

use std::ffi::OsString;
use std::io::{self, Write as _};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::time::timeout;
use uuid::Uuid;

use crate::cli::args::StatusArgs;
use crate::cli::homes::{Home, decode_frame, discovery, read};
use crate::cli::output::{print_json, print_status, safe_line, status_json, versioned};
use crate::cli::status::{DetailQuery, StatusDetail, StatusProjection, follow_status};
use crate::paths::CocoPaths;
use crate::protocol::RepositoryScope;
use crate::rpc::RpcClient;

use super::{MAX_STATUS_BYTES, PROBE_TIMEOUT, REPLY_TIMEOUT, encode_snapshot};
use crate::cli::homes::session::{Server, Session};

pub(in crate::cli) const DETAIL_COMMAND: &str = "__home-status-detail-v1";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    workspace_id: Uuid,
    projection: StatusProjection,
    json: bool,
    follow: bool,
}

pub(super) async fn run(args: &StatusArgs, homes: &[Home], reference: &str) -> Result<ExitCode> {
    let discovery::Inventory {
        located,
        unavailable,
    } = discovery::lookup_named(homes, reference).await?;
    let mut unavailable = unavailable.into_iter().map(Home::name).collect::<Vec<_>>();
    let mut detail = None;
    if let [target] = located.as_slice() {
        let request = Request {
            workspace_id: target.candidate.workspace_id,
            projection: StatusProjection::from(args),
            json: args.json,
            follow: args.follow,
        };
        if request.follow {
            warn_unavailable(&unavailable);
            follow(target, &request).await?;
            return Ok(ExitCode::SUCCESS);
        }
        match snapshot(target.home, &request).await {
            Ok(snapshot) => detail = Some((target, snapshot)),
            Err(_) => {
                unavailable.push(target.home.name());
                unavailable.sort_unstable();
            }
        }
    }
    let complete = unavailable.is_empty();
    let exact = detail.is_some();
    if args.json {
        print_result_json(&located, detail.as_ref(), &unavailable)?;
    } else {
        print_result(
            reference,
            &located,
            detail.as_ref(),
            &unavailable,
            args.resources,
        );
    }
    Ok(if exact && complete {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

type Detail<'a> = (&'a discovery::Located<'a>, StatusDetail);

fn print_result_json(
    located: &[discovery::Located<'_>],
    detail: Option<&Detail<'_>>,
    unavailable: &[&str],
) -> Result<()> {
    let mut output = if let Some((target, snapshot)) = detail {
        let mut value = status_json(
            &snapshot.status,
            snapshot.usage.as_ref(),
            snapshot.quota.as_ref(),
        )?;
        value["home"] = json!(target.home.name());
        value
    } else {
        versioned(json!({}))
    };
    output["matches"] = json!(
        located
            .iter()
            .map(|target| json!({
                "home": target.home.name(),
                "repositoryPath": target.candidate.repository_path,
                "workspaceName": target.candidate.name,
                "workspaceId": target.candidate.workspace_id,
            }))
            .collect::<Vec<_>>()
    );
    output["complete"] = json!(unavailable.is_empty());
    output["unavailableHomes"] = json!(unavailable);
    print_json(output)
}

fn print_result(
    reference: &str,
    located: &[discovery::Located<'_>],
    detail: Option<&Detail<'_>>,
    unavailable: &[&str],
    resources: bool,
) {
    let reference = safe_line(reference);
    if let Some((target, snapshot)) = detail {
        println!("{}", heading(target));
        print_status(
            &snapshot.status,
            resources,
            snapshot.usage.as_ref(),
            snapshot.quota.as_ref(),
        );
    } else if located.is_empty() {
        let scope = if unavailable.is_empty() {
            "configured homes"
        } else {
            "reachable homes"
        };
        eprintln!("No workspace matches '{reference}' on {scope}.");
    } else if located.len() == 1 {
        eprintln!(
            "Could not read status for '{reference}' on {}.",
            located[0].home.name()
        );
    } else {
        println!("Multiple workspaces match '{reference}':");
        for target in located {
            println!(
                "  {}  {}  {}",
                target.home.name(),
                repository_path(target),
                target.candidate.workspace_id
            );
        }
        println!(
            "Use an exact workspace ID, or narrow the search with --home NAME and a repository path."
        );
    }
    warn_unavailable(unavailable);
}

fn warn_unavailable(unavailable: &[&str]) {
    if !unavailable.is_empty() {
        eprintln!("Could not check homes: {}", unavailable.join(", "));
    }
}

fn heading(target: &discovery::Located<'_>) -> String {
    format!("Home: {} · {}", target.home.name(), repository_path(target))
}

fn repository_path(target: &discovery::Located<'_>) -> String {
    safe_line(&target.candidate.repository_path.display().to_string())
}

async fn snapshot(home: &Home, request: &Request) -> Result<StatusDetail> {
    let expected = request.workspace_id.to_string();
    let snapshot = match home {
        Home::Local => {
            timeout(
                PROBE_TIMEOUT,
                request.query(&expected).read(&local_client()?),
            )
            .await??
        }
        Home::Remote(target) => {
            read::remote(
                target,
                DETAIL_COMMAND,
                request,
                PROBE_TIMEOUT,
                MAX_STATUS_BYTES,
            )
            .await?
        }
    };
    snapshot.check_id(&expected)?;
    Ok(snapshot)
}

async fn follow(target: &discovery::Located<'_>, request: &Request) -> Result<()> {
    let expected = request.workspace_id.to_string();
    let heading = heading(target);
    let result = match target.home {
        Home::Local => {
            let client = local_client()?;
            let query = request.query(&expected);
            follow_status(request.projection, Some(&heading), async || {
                timeout(PROBE_TIMEOUT, query.read(&client)).await?
            })
            .await
        }
        Home::Remote(home) => {
            let mut session = Session::open(home, DETAIL_COMMAND, request)?;
            follow_status(request.projection, Some(&heading), async || {
                let snapshot: StatusDetail = timeout(REPLY_TIMEOUT, session.poll()).await??;
                snapshot.check_id(&expected)?;
                Ok(snapshot)
            })
            .await
        }
    };
    result.with_context(|| format!("could not follow workspace on '{}'", target.home.name()))
}

pub(in crate::cli) async fn receive(argv: &[OsString]) -> Result<()> {
    let [frame] = argv else {
        bail!("expected one CoCo home status detail request");
    };
    let request: Request = decode_frame(
        frame
            .to_str()
            .context("invalid CoCo home status detail request")?,
    )?;
    let expected = request.workspace_id.to_string();
    let client = local_client()?;
    let query = request.query(&expected);
    if request.follow {
        Server::new()
            .serve(PROBE_TIMEOUT, async || query.read(&client).await)
            .await
    } else {
        let response = encode_snapshot(&query.read(&client).await?)?;
        io::stdout().lock().write_all(&response)?;
        Ok(())
    }
}

impl Request {
    fn query<'a>(&self, reference: &'a str) -> DetailQuery<'a> {
        DetailQuery {
            scope: RepositoryScope::AllRepositories,
            reference,
            projection: self.projection,
            json: self.json,
            exact_id: true,
        }
    }
}

fn local_client() -> Result<RpcClient> {
    Ok(RpcClient::new(CocoPaths::from_env()?.socket_path))
}
