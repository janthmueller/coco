use anyhow::Result;
use clap::Parser;
use std::{env, ffi::OsString, process::ExitCode};

mod ai;
mod args;
mod clients;
mod commands;
mod create;
mod decision;
mod doctor;
mod follow;
mod git_tracking;
mod homes;
mod hooks;
mod jump;
mod lifecycle;
mod move_workspace;
mod output;
mod prompt;
mod repo_import;
mod runtime;
mod shell;
mod signals;
mod status;
mod style;
mod transfer_wire;
mod turn;
mod workers;
mod workspace_picker;

#[cfg(test)]
mod tests;

pub use args::Cli;

pub async fn run_from_env() -> Result<ExitCode> {
    let argv: Vec<_> = env::args_os().skip(1).collect();
    if let Some((mode, arguments)) = argv.split_first() {
        if mode == homes::RECEIVE_COMMAND {
            return command_exit(homes::receive(arguments).await);
        }
        if mode == homes::JUMP_COMMAND {
            return command_exit(homes::receive_jump(arguments).await);
        }
        if mode == homes::STATUS_COMMAND {
            return command_exit(homes::receive_status(arguments).await);
        }
        if mode == homes::FOLLOW_COMMAND {
            return command_exit(homes::receive_follow(arguments).await);
        }
        if mode == homes::DETAIL_COMMAND {
            return command_exit(homes::receive_detail(arguments).await);
        }
        if mode == homes::SEND_COMMAND {
            return command_exit(homes::receive_send(arguments).await);
        }
        if mode == homes::DECISION_LOOKUP_COMMAND {
            return command_exit(homes::receive_decision_lookup(arguments).await);
        }
        if mode == homes::WORKER_ASSIGN_COMMAND {
            return command_exit(homes::receive_worker_assignment(arguments).await);
        }
        if mode == homes::WORKER_REGISTER_COMMAND {
            return command_exit(homes::receive_worker_registration(arguments).await);
        }
        if mode == homes::WORKER_REMOVE_COMMAND {
            return command_exit(homes::receive_worker_removal(arguments).await);
        }
        if mode == homes::HOME_PROBE_COMMAND {
            return command_exit(homes::receive_home_probe(arguments).await);
        }
    }

    let cli = Cli::parse_from(std::iter::once(OsString::from("coco")).chain(argv.iter().cloned()));
    if let Some(exit) = homes::route(&cli, &argv).await? {
        return Ok(exit);
    }
    command_exit(commands::run(cli).await)
}

fn command_exit(result: Result<()>) -> Result<ExitCode> {
    match result {
        Err(error) if error.is::<doctor::ReportFailed>() => Ok(ExitCode::FAILURE),
        result => result.map(|_| ExitCode::SUCCESS),
    }
}
