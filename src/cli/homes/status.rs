//! Read typed status snapshots on each home and present them on the client.
//! Workspace IDs are only used within their own home's snapshot.

use std::ffi::OsString;
use std::io::{self, Write as _};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::cli::args::StatusArgs;
use crate::cli::output::{
    insert_quota_json, print_json, render_home_status_quota, render_home_status_rows,
    render_workspace_status_list_for_stdout, status_row_json, versioned,
};
use crate::cli::status::{
    CollectionQuery, CollectionSnapshot, StateSelector, StatusLayout, StatusProjection,
};
use crate::paths::CocoPaths;
use crate::protocol::RepositoryScope;
use crate::rpc::RpcClient;

use super::{Cli, Home, decode_frame, read, scope};

mod live;
pub(in crate::cli) use live::{FOLLOW_COMMAND, receive as receive_follow};
mod named;
pub(in crate::cli) use named::{DETAIL_COMMAND, receive as receive_detail};

pub(in crate::cli) const STATUS_COMMAND: &str = "__home-status-v1";
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const OVERVIEW_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_STATUS_BYTES: usize = super::session::MAX_FRAME_BYTES;
const REPLY_TIMEOUT: Duration = PROBE_TIMEOUT.saturating_add(Duration::from_secs(4));

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    projection: StatusProjection,
    include: Vec<StateSelector>,
    exclude: Vec<StateSelector>,
    json: bool,
}

pub(super) async fn run(cli: &Cli, args: &StatusArgs, homes: &[Home]) -> Result<ExitCode> {
    scope::validate(cli)?;
    if let Some(reference) = &args.workspace {
        super::commands::reject_all_repos_for_reference(cli.requests_all_repositories(), "status")?;
        return named::run(args, homes, reference).await;
    }
    ensure!(
        !cli.requests_global_search(),
        "coco status --global requires a workspace name or ID; use --all-repos for an overview"
    );
    let request = Request {
        projection: StatusProjection::from(args),
        include: args.state.clone(),
        exclude: args.exclude_state.clone(),
        json: args.json,
    };
    let query = CollectionQuery::new(
        &args.sort,
        &request.include,
        &request.exclude,
        request.projection,
    )?;
    if args.follow {
        live::run(homes, &request, &query, args).await?;
        return Ok(ExitCode::SUCCESS);
    }
    let replies = read::collect(homes, OVERVIEW_TIMEOUT, |home| snapshot(home, &request)).await;
    let reports = homes
        .iter()
        .map(Home::name)
        .zip(replies.into_iter().map(Report::from))
        .collect::<Vec<_>>();
    let unavailable = names_where(&reports, |report| matches!(report, Report::Unavailable));
    let complete = unavailable.is_empty();
    if args.json {
        print_json(overview_json(&reports, &query, complete)?)?;
    } else {
        print!("{}", render_overview(&reports, &query, args, complete));
        if !complete {
            eprintln!("Could not check homes: {}", unavailable.join(", "));
        }
    }
    Ok(if complete {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

enum Report {
    Checking,
    Available(CollectionSnapshot),
    Unavailable,
}

impl Report {
    fn snapshot(&self) -> Option<&CollectionSnapshot> {
        match self {
            Self::Available(snapshot) => Some(snapshot),
            Self::Checking | Self::Unavailable => None,
        }
    }
}

impl From<Option<CollectionSnapshot>> for Report {
    fn from(snapshot: Option<CollectionSnapshot>) -> Self {
        snapshot.map_or(Self::Unavailable, Self::Available)
    }
}

type Reports<'a> = [(&'a str, Report)];

fn names_where<'a>(reports: &Reports<'a>, matches: impl Fn(&Report) -> bool) -> Vec<&'a str> {
    reports
        .iter()
        .filter_map(|(name, report)| matches(report).then_some(*name))
        .collect()
}

fn overview_json(reports: &Reports<'_>, query: &CollectionQuery, complete: bool) -> Result<Value> {
    let homes = reports
        .iter()
        .map(|(name, report)| {
            let snapshot = report.snapshot();
            let mut home = json!({ "name": name, "available": snapshot.is_some() });
            insert_quota_json(&mut home, snapshot.and_then(|report| report.quota.as_ref()))?;
            Ok(home)
        })
        .collect::<Result<Vec<_>>>()?;
    let rows = reports
        .iter()
        .flat_map(|(name, report)| {
            report
                .snapshot()
                .into_iter()
                .flat_map(|report| report.home_rows(name))
        })
        .collect();
    let workspaces = query
        .sort_home_rows(rows)
        .into_iter()
        .map(|row| {
            let mut value = status_row_json(row.item, row.usage)?;
            value["home"] = json!(row.home);
            Ok(value)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(versioned(
        json!({ "workspaces": workspaces, "homes": homes, "complete": complete }),
    ))
}

fn render_overview(
    reports: &Reports<'_>,
    query: &CollectionQuery,
    args: &StatusArgs,
    complete: bool,
) -> String {
    let mut output = String::new();
    let layout = StatusLayout::from(args);
    let reachable = reports
        .iter()
        .filter_map(|(name, report)| report.snapshot().map(|snapshot| (*name, snapshot)));
    let populated = reachable
        .clone()
        .any(|(_, snapshot)| !snapshot.workspaces.is_empty());
    if populated {
        if args.tree {
            for (name, report) in reachable
                .clone()
                .filter(|(_, report)| !report.workspaces.is_empty())
            {
                if !output.is_empty() {
                    output.push('\n');
                }
                output.push_str(&format!("Home: {name}\n"));
                output.push_str(&render_workspace_status_list_for_stdout(
                    &report.workspaces,
                    true,
                    layout,
                    report.usage.as_deref(),
                    None,
                    query.filtered(),
                ));
            }
        } else {
            let rows = reachable
                .clone()
                .flat_map(|(name, report)| report.home_rows(name))
                .collect();
            output.push_str(&render_home_status_rows(
                &query.sort_home_rows(rows),
                layout,
                args.usage,
            ));
        }
    } else if reachable.clone().next().is_some() {
        let matching = if query.filtered() { "matching " } else { "" };
        let suffix = if complete { "" } else { " on reachable homes" };
        output.push_str(&format!("No {matching}workspaces{suffix}.\n"));
    }
    for (name, report) in reachable {
        if let Some(quota) = &report.quota {
            output.push('\n');
            output.push_str(&render_home_status_quota(name, quota));
        }
    }
    output
}

pub(in crate::cli) async fn receive(argv: &[OsString]) -> Result<()> {
    let request = decode_request(argv)?;
    let response = encode_snapshot(&local_snapshot(&request).await?)?;
    io::stdout().lock().write_all(&response)?;
    Ok(())
}

fn decode_request(argv: &[OsString]) -> Result<Request> {
    let [frame] = argv else {
        bail!("expected one CoCo home status request");
    };
    decode_frame(frame.to_str().context("invalid CoCo home status request")?)
}

fn encode_snapshot(snapshot: &impl Serialize) -> Result<Vec<u8>> {
    let response = serde_json::to_vec(snapshot)?;
    ensure!(
        response.len() <= MAX_STATUS_BYTES,
        "workspace home status exceeds its bound"
    );
    Ok(response)
}

async fn snapshot(home: &Home, request: &Request) -> Result<CollectionSnapshot> {
    match home {
        Home::Local => timeout(PROBE_TIMEOUT, local_snapshot(request)).await?,
        Home::Remote(target) => {
            read::remote(
                target,
                STATUS_COMMAND,
                request,
                PROBE_TIMEOUT,
                MAX_STATUS_BYTES,
            )
            .await
        }
    }
}

async fn local_snapshot(request: &Request) -> Result<CollectionSnapshot> {
    LocalStatus::new(request)?.read().await
}

struct LocalStatus<'a> {
    request: &'a Request,
    client: RpcClient,
    query: CollectionQuery,
}

impl<'a> LocalStatus<'a> {
    fn new(request: &'a Request) -> Result<Self> {
        Ok(Self {
            request,
            client: RpcClient::new(CocoPaths::from_env()?.socket_path),
            query: CollectionQuery::new(
                &[],
                &request.include,
                &request.exclude,
                request.projection,
            )?,
        })
    }

    async fn read(&self) -> Result<CollectionSnapshot> {
        self.query
            .read(
                &self.client,
                RepositoryScope::AllRepositories,
                self.request.projection,
                self.request.json,
            )
            .await
    }
}
