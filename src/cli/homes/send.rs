//! The only mutation in this transport is one exact, revalidated turn start.
//! Following that turn issues read-only polls on the same session.

use std::ffi::OsString;
use std::future::Future;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tokio::time::timeout;
use uuid::Uuid;

use crate::cli::output::print_turn_started;
use crate::cli::prompt::{Interaction, TerminalInteraction};
use crate::cli::turn::wait_for_turn_with;
use crate::paths::CocoPaths;
use crate::protocol::{HomeTurnStartParams, TurnResult, TurnResultParams, WorkspaceResult};
use crate::rpc::{RpcClient, RpcClientError, RpcErrorPayload};

use super::session::{Server, Session};
use super::{Cli, Command, Home, commands, decode_frame, discovery, scope};

pub(in crate::cli) const SEND_COMMAND: &str = "__home-send-v1";
const POLL_TIMEOUT: Duration = Duration::from_secs(12);

type Reply<T> = std::result::Result<T, RpcErrorPayload>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    start: HomeTurnStartParams,
    wait: bool,
}

pub(super) async fn run(cli: &Cli, homes: &[Home]) -> Result<ExitCode> {
    let Command::Send {
        workspace,
        message,
        wait,
        sort,
        ..
    } = &cli.command
    else {
        unreachable!("only send uses this adapter");
    };
    scope::validate(cli)?;
    commands::reject_all_repos_for_reference(cli.requests_all_repositories(), "send")?;
    let reference = workspace.as_deref();
    let mut interaction = TerminalInteraction::detect(cli.no_input);
    ensure!(
        reference.is_some() || interaction.is_interactive(),
        "workspace is required without interactive input; pass a name or workspace ID"
    );
    let mut inventory = if let Some(reference) = reference {
        discovery::lookup_named(homes, reference).await?
    } else {
        discovery::lookup_open(homes, None, *sort).await?
    };
    let selected = {
        // Restore terminal input before spawning the transport.
        let selected = inventory.select_send(reference, *sort, &mut interaction)?;
        let prompt = format!(
            "Message for {} on {}",
            selected.candidate.name,
            selected.home.name()
        );
        let message =
            commands::resolve_text_input(message.clone(), "message", &prompt, &mut interaction)?;
        (
            selected.home,
            Request {
                start: HomeTurnStartParams {
                    selection: selected.selection(),
                    message,
                    operation_id: Uuid::new_v4().to_string(),
                },
                wait: *wait,
            },
        )
    };
    execute(selected.0, selected.1).await?;
    Ok(ExitCode::SUCCESS)
}

async fn execute(home: &Home, request: Request) -> Result<()> {
    let workspace_id = request.start.selection.workspace_id.to_string();
    let operation_id = request.start.operation_id.clone();
    let prefix = format!("coco --home {}", home.name());
    let retry = format!(
        "Operation ID: {operation_id}. Check with `{prefix} status {workspace_id}`. To retry, use `{prefix} send {workspace_id} --operation-id {operation_id}` with the exact same message."
    );
    let wait = request.wait;
    match home {
        Home::Local => {
            let client = local_client()?;
            start_once(
                async { Ok(client.request(request.start).await?) },
                &workspace_id,
                &retry,
                wait,
            )
            .await?;
            if wait {
                wait_for_turn_with(&retry, async || {
                    Ok(client
                        .request(TurnResultParams {
                            operation_id: operation_id.clone(),
                        })
                        .await?)
                })
                .await
                .with_context(|| retry.clone())?;
            }
        }
        Home::Remote(home) => {
            let mut session = Session::open(home, SEND_COMMAND, &())
                .context("could not start SSH for the chosen home")?;
            start_once(
                async {
                    let reply: Reply<WorkspaceResult> = session
                        .exchange(&request)
                        .await
                        .context("lost or invalid send response; submission was not confirmed")?;
                    reply.map_err(|error| RpcClientError::Remote(error).into())
                },
                &workspace_id,
                &retry,
                wait,
            )
            .await?;
            if wait {
                wait_for_turn_with(&retry, async || {
                    let reply: Reply<TurnResult> = timeout(POLL_TIMEOUT, session.poll()).await??;
                    reply.map_err(|error| RpcClientError::Remote(error).into())
                })
                .await
                .with_context(|| retry.clone())?;
            }
        }
    }
    Ok(())
}

async fn start_once(
    start: impl Future<Output = Result<WorkspaceResult>>,
    expected_id: &str,
    retry: &str,
    wait: bool,
) -> Result<()> {
    let started = async {
        let result = tokio::select! {
            result = start => result?,
            signal = tokio::signal::ctrl_c() => {
                signal?;
                bail!("stopped before CoCo confirmed whether the turn was accepted");
            }
        };
        ensure!(
            result.workspace.id == expected_id && result.turn_id.is_some(),
            "unexpected send response; submission was not confirmed"
        );
        Ok::<_, anyhow::Error>(result)
    }
    .await
    .with_context(|| retry.to_owned())?;
    if !wait {
        print_turn_started(&started);
    }
    Ok(())
}

pub(in crate::cli) async fn receive(argv: &[OsString]) -> Result<()> {
    let [frame] = argv else {
        bail!("expected one workspace home send header");
    };
    decode_frame::<()>(
        frame
            .to_str()
            .context("invalid workspace home send header")?,
    )?;
    let mut pipe = Server::new();
    let request: Request = pipe
        .request()
        .await
        .context("invalid workspace home send request")?;
    let client = local_client()?;
    let operation_id = request.start.operation_id.clone();
    let reply = reported(client.request(request.start).await)?;
    pipe.reply(&reply).await?;
    if request.wait && reply.is_ok() {
        pipe.serve(POLL_TIMEOUT, async || {
            reported(
                client
                    .request(TurnResultParams {
                        operation_id: operation_id.clone(),
                    })
                    .await,
            )
        })
        .await?;
    }
    Ok(())
}

fn local_client() -> Result<RpcClient> {
    Ok(RpcClient::new(CocoPaths::from_env()?.socket_path))
}

fn reported<T>(outcome: std::result::Result<T, RpcClientError>) -> Result<Reply<T>> {
    match outcome {
        Ok(result) => Ok(Ok(result)),
        Err(RpcClientError::Remote(error)) => Ok(Err(error)),
        Err(error) => Err(error.into()),
    }
}
