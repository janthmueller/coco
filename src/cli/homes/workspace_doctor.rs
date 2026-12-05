//! Select a single workspace before requesting an exact, bounded diagnosis.

use std::io::{self, Write as _};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::time::timeout;

use crate::cli::args::WorkspaceSort;
use crate::cli::output::{print_json, safe_line, versioned};
use crate::cli::prompt::TerminalInteraction;
use crate::paths::CocoPaths;
use crate::protocol::{
    DiagnosticCheck, DiagnosticStatus, WorkspaceDoctorParams, WorkspaceDoctorResult,
};
use crate::rpc::{RpcClient, RpcClientError};

use super::{Cli, Home, RECEIVE_COMMAND, commands, config, discovery, read};

const LOCAL_TIMEOUT: Duration = Duration::from_secs(8);
const HOME_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REPLY_BYTES: usize = 16 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum Reply {
    Checked { report: WorkspaceDoctorResult },
    CoordinatorUnavailable,
    Unsupported,
    SelectionChanged,
}

pub(super) async fn run(cli: &Cli, reference: &str, json: bool) -> Result<ExitCode> {
    commands::reject_top_level_scope(
        cli.scope_path.is_some() || cli.requests_all_repositories() || cli.requests_global_search(),
        "doctor",
    )?;
    let homes = diagnostic_homes(cli.home.as_deref())?;
    let mut inventory = discovery::lookup_named(&homes, reference).await?;
    if let [home] = homes.as_slice()
        && !inventory.unavailable.is_empty()
    {
        return show_report(home.name(), reference, None, json);
    }
    let mut interaction = TerminalInteraction::detect(cli.no_input || json);
    let selected = inventory.select_lifecycle(
        Some(reference),
        WorkspaceSort::Name,
        &mut interaction,
        "Diagnose workspace",
    )?;
    let params = WorkspaceDoctorParams {
        selection: selected.selection(),
    };
    let id = params.selection.workspace_id;
    let reply = match selected.home {
        Home::Local => Some(request_local(params).await),
        Home::Remote(destination) => read::remote(
            destination,
            RECEIVE_COMMAND,
            &params,
            HOME_TIMEOUT,
            MAX_REPLY_BYTES,
        )
        .await
        .ok(),
    };
    let reply = match reply {
        Some(Reply::Checked { ref report }) if report.workspace_id != id => {
            Some(Reply::SelectionChanged)
        }
        reply => reply,
    };
    show_report(selected.home.name(), &selected.candidate.name, reply, json)
}

fn diagnostic_homes(home: Option<&str>) -> Result<Vec<Home>> {
    if home == Some("local") {
        return Ok(vec![Home::Local]);
    }
    let config = config::load()?;
    if let Some(home) = home {
        return Ok(vec![Home::Remote(config.destination(home)?)]);
    }
    let homes = config.inventory_homes();
    Ok(if homes.is_empty() {
        vec![Home::Local]
    } else {
        homes
    })
}

pub(super) async fn receive(params: WorkspaceDoctorParams) -> Result<()> {
    let response = serde_json::to_vec(&request_local(params).await)?;
    anyhow::ensure!(
        response.len() <= MAX_REPLY_BYTES,
        "workspace diagnosis exceeds its bound"
    );
    io::stdout().lock().write_all(&response)?;
    Ok(())
}

async fn request_local(params: WorkspaceDoctorParams) -> Reply {
    let Ok(paths) = CocoPaths::from_env() else {
        return Reply::CoordinatorUnavailable;
    };
    let client = RpcClient::new(paths.socket_path);
    match timeout(LOCAL_TIMEOUT, client.request(params)).await {
        Ok(Ok(report)) => Reply::Checked { report },
        Ok(Err(RpcClientError::Remote(error))) if error.code == "METHOD_NOT_FOUND" => {
            Reply::Unsupported
        }
        Ok(Err(RpcClientError::Remote(error)))
            if matches!(
                error.code.as_str(),
                "WORKSPACE_NOT_FOUND" | "INVALID_PARAMS"
            ) =>
        {
            Reply::SelectionChanged
        }
        _ => Reply::CoordinatorUnavailable,
    }
}

fn show_report(home: &str, reference: &str, reply: Option<Reply>, json: bool) -> Result<ExitCode> {
    let mut name = reference.to_owned();
    let mut worker = None;
    let mut workspace_id = None;
    let (checks, complete) = match reply {
        Some(Reply::Checked { report }) => {
            name = report.workspace_name;
            worker = report.worker;
            workspace_id = Some(report.workspace_id);
            let mut checks = vec![home_check(DiagnosticStatus::Ok, "Responding")];
            checks.extend(report.checks);
            (checks, report.complete)
        }
        other => (unavailable_checks(other), false),
    };
    let failed = checks
        .iter()
        .any(|check| check.status == DiagnosticStatus::Error);
    if json {
        print_json(versioned(serde_json::json!({
            "home":home, "workspaceName":name, "workspaceId":workspace_id,
            "worker":worker, "checks":checks, "complete":complete,
        })))?;
    } else {
        println!("{} · {}", safe_line(&name), safe_line(home));
        if let Some(worker) = worker {
            println!("Worker: {}", safe_line(&worker));
        }
        print!("{}", crate::cli::doctor::render_checks(&checks));
    }
    Ok(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn home_check(status: DiagnosticStatus, message: &'static str) -> DiagnosticCheck {
    DiagnosticCheck::new("workspaceDoctor.home", "Home", status, message)
}

fn unavailable_checks(reply: Option<Reply>) -> Vec<DiagnosticCheck> {
    let check = match reply {
        None => home_check(
            DiagnosticStatus::Error,
            "Home did not return a workspace check",
        )
        .hint("Check the Home connection and use matching CoCo builds."),
        Some(Reply::CoordinatorUnavailable) => home_check(
            DiagnosticStatus::Error,
            "The coordinator did not complete the workspace check",
        )
        .hint("Check that cocod is running on this Home."),
        Some(Reply::Unsupported) => home_check(
            DiagnosticStatus::Error,
            "This coordinator does not support workspace diagnostics",
        )
        .hint("Update CoCo on this Home."),
        Some(Reply::SelectionChanged) => home_check(
            DiagnosticStatus::Error,
            "The selected workspace changed or its Home restarted",
        )
        .hint("Run coco doctor again to select the current workspace."),
        Some(Reply::Checked { .. }) => unreachable!("checked workspace report has its own output"),
    };
    vec![
        check,
        DiagnosticCheck::new(
            "workspaceDoctor.checks",
            "Checkout and Worker",
            DiagnosticStatus::Skipped,
            "Require a responding Home and an exact workspace",
        ),
    ]
}
