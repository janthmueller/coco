//! Only discovery fans out. The prompt and response stay on one home.

use std::ffi::OsString;
use std::io;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use tokio::time::timeout;
use uuid::Uuid;

use crate::cli::decision;
use crate::cli::prompt::TerminalInteraction;
use crate::domain::DecisionState;
use crate::paths::CocoPaths;
use crate::protocol::{HomeDecisionLookup, HomeDecisionLookupParams};
use crate::rpc::RpcClient;

use super::{Cli, Command, Home, decode_frame, read, scope};

pub(in crate::cli) const DECISION_LOOKUP_COMMAND: &str = "__home-decision-lookup-v1";
const PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_REPLY_BYTES: usize = 1024;

pub(super) async fn run(cli: &Cli, argv: &[OsString], homes: &[Home]) -> Result<ExitCode> {
    scope::validate(cli)?;
    let Command::Decide { decision, choice } = &cli.command else {
        unreachable!("only decide uses home decision lookup");
    };
    let decision_id =
        Uuid::try_parse(decision).context("use the decision ID shown by coco status")?;
    ensure!(
        decision_id.to_string() == *decision,
        "use the exact decision ID shown by coco status"
    );
    let params = HomeDecisionLookupParams { decision_id };
    let replies = read::collect(homes, DISCOVERY_TIMEOUT, |home| probe(home, params)).await;
    let target = owner(homes, &replies, decision_id)?;
    eprintln!("Home: {}", target.name());
    match target {
        Home::Local => {
            decision::decide(
                &CocoPaths::from_env()?,
                decision.clone(),
                *choice,
                &mut TerminalInteraction::detect(cli.no_input),
            )
            .await?;
            Ok(ExitCode::SUCCESS)
        }
        Home::Remote(target) => super::run(target, cli, argv).await,
    }
}

fn owner<'a>(
    homes: &'a [Home],
    replies: &[Option<HomeDecisionLookup>],
    expected: Uuid,
) -> Result<&'a Home> {
    let mut matches = Vec::new();
    let mut unavailable = Vec::new();
    for (home, reply) in homes.iter().zip(replies) {
        match reply {
            Some(HomeDecisionLookup::Missing { decision_id }) if *decision_id == expected => {}
            Some(HomeDecisionLookup::Found { decision_id, state }) if *decision_id == expected => {
                matches.push((home, *state));
            }
            _ => unavailable.push(home.name()),
        }
    }
    ensure!(
        unavailable.is_empty(),
        "could not check workspace homes: {}; use --home NAME to answer on a specific home",
        unavailable.join(", ")
    );
    match matches.as_slice() {
        [] => bail!("decision {expected} was not found on any configured home; check coco status"),
        [(home, DecisionState::Pending)] => Ok(home),
        [(home, state)] => bail!(
            "decision {expected} is {} on {}; only pending decisions can be answered",
            state.as_str(),
            home.name()
        ),
        _ => {
            let names = matches
                .iter()
                .map(|(home, _)| home.name())
                .collect::<Vec<_>>();
            bail!(
                "decision {expected} matches multiple homes: {}; use --home NAME",
                names.join(", ")
            )
        }
    }
}

async fn probe(home: &Home, params: HomeDecisionLookupParams) -> Result<HomeDecisionLookup> {
    match home {
        Home::Local => Ok(timeout(PROBE_TIMEOUT, local_lookup(params)).await??),
        Home::Remote(target) => {
            read::remote(
                target,
                DECISION_LOOKUP_COMMAND,
                &params,
                PROBE_TIMEOUT,
                MAX_REPLY_BYTES,
            )
            .await
        }
    }
}

async fn local_lookup(params: HomeDecisionLookupParams) -> Result<HomeDecisionLookup> {
    Ok(RpcClient::new(CocoPaths::from_env()?.socket_path)
        .request(params)
        .await?)
}

pub(in crate::cli) async fn receive_lookup(argv: &[OsString]) -> Result<()> {
    let [frame] = argv else {
        bail!("expected one CoCo home decision lookup");
    };
    let params = decode_frame(
        frame
            .to_str()
            .context("invalid CoCo home decision lookup")?,
    )?;
    let reply = local_lookup(params).await?;
    serde_json::to_writer(io::stdout().lock(), &reply)?;
    Ok(())
}

#[cfg(test)]
mod tests;
