//! Read-only repository inventory shared by listing and guided creation.

use std::collections::HashSet;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::cli::output::{print_home_repository_list, print_json, versioned};
use crate::cli::status::natural_cmp;
use crate::paths::CocoPaths;
use crate::protocol::{RepositoryListParams, RepositorySummary};
use crate::rpc::RpcClient;

use super::{Cli, Destination, Home, RECEIVE_COMMAND, commands, read};

const PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_REPOSITORY_BYTES: usize = 256 * 1024;

#[derive(Deserialize)]
struct Repositories {
    repositories: Vec<RepositorySummary>,
}

/// The same ID or path can occur on independent homes.
pub(super) struct Located<'a> {
    pub(super) home: &'a Home,
    pub(super) repository: RepositorySummary,
}

#[derive(Serialize)]
struct HomeReport<'a> {
    name: &'a str,
    available: bool,
}

pub(super) struct Inventory<'a> {
    pub(super) repositories: Vec<Located<'a>>,
    homes: Vec<HomeReport<'a>>,
}

impl<'a> Inventory<'a> {
    pub(super) fn unavailable(&self) -> Vec<&'a str> {
        self.homes
            .iter()
            .filter(|home| !home.available)
            .map(|home| home.name)
            .collect()
    }

    fn json(&self, complete: bool) -> Result<Value> {
        let repositories = self
            .repositories
            .iter()
            .map(|entry| {
                let mut row = serde_json::to_value(&entry.repository)?;
                row["home"] = json!(entry.home.name());
                Ok(row)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(versioned(
            json!({"repositories": repositories, "homes": self.homes, "complete": complete}),
        ))
    }
}

pub(super) async fn collect(homes: &[Home]) -> Inventory<'_> {
    let replies = read::collect(homes, DISCOVERY_TIMEOUT, catalog).await;
    let mut repositories = Vec::new();
    let mut reports = Vec::with_capacity(homes.len());
    for (home, reply) in homes.iter().zip(replies) {
        reports.push(HomeReport {
            name: home.name(),
            available: reply.is_some(),
        });
        repositories.extend(
            reply
                .into_iter()
                .flatten()
                .map(|repository| Located { home, repository }),
        );
    }
    repositories.sort_by(|left, right| {
        natural_cmp(
            &left.repository.display_name,
            &right.repository.display_name,
        )
        .then_with(|| left.home.name().cmp(right.home.name()))
        .then_with(|| left.repository.root_path.cmp(&right.repository.root_path))
    });
    Inventory {
        repositories,
        homes: reports,
    }
}

pub(super) async fn list(cli: &Cli, json: bool, homes: &[Home]) -> Result<ExitCode> {
    commands::reject_top_level_scope(
        cli.scope_path.is_some() || cli.requests_all_repositories() || cli.requests_global_search(),
        "repo",
    )?;
    let inventory = collect(homes).await;
    let unavailable = inventory.unavailable();
    let complete = unavailable.is_empty();
    if json {
        print_json(inventory.json(complete)?)?;
    } else {
        if !inventory.repositories.is_empty() {
            print_home_repository_list(
                inventory
                    .repositories
                    .iter()
                    .map(|entry| (entry.home.name(), &entry.repository)),
            );
        } else if inventory.homes.iter().any(|home| home.available) {
            let suffix = if complete { "" } else { " on reachable homes" };
            println!("No repositories{suffix}.");
        }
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

pub(super) async fn catalog(home: &Home) -> Result<Vec<RepositorySummary>> {
    let repositories = match home {
        Home::Local => {
            let client = RpcClient::new(CocoPaths::from_env()?.socket_path);
            timeout(PROBE_TIMEOUT, client.request(RepositoryListParams {})).await??
        }
        Home::Remote(target) => return remote_catalog(target).await,
    };
    validate_catalog(repositories)
}

pub(super) async fn remote_catalog(target: &Destination) -> Result<Vec<RepositorySummary>> {
    let reply: Repositories = read::remote(
        target,
        RECEIVE_COMMAND,
        &["--no-input", "repo", "list", "--json"],
        PROBE_TIMEOUT,
        MAX_REPOSITORY_BYTES,
    )
    .await
    .context("could not read workspace home repositories")?;
    validate_catalog(reply.repositories)
}

pub(super) fn registration_hint(home: &str) -> String {
    let add = format!("register an existing checkout with `coco --home {home} repo add PATH`");
    if home == "local" {
        return add;
    }
    format!(
        "check `coco --home {home} repo list`; {add} or use `repo clone` / `repo import` if the project is missing"
    )
}

fn validate_catalog(repositories: Vec<RepositorySummary>) -> Result<Vec<RepositorySummary>> {
    let mut ids = HashSet::new();
    ensure!(
        repositories
            .iter()
            .all(|repository| repository.root_path.is_absolute()
                && !repository.display_name.is_empty()
                && !repository.id.is_empty()
                && ids.insert(&repository.id)),
        "invalid workspace home repository listing"
    );
    Ok(repositories)
}
