use anyhow::{Result, ensure};
use clap::Args;

use crate::cli::commands::resolve_text_input;
use crate::cli::prompt::Interaction;
use crate::domain::remote_worker::valid_worker_name;
use crate::protocol::WorkerRegisterParams;

#[derive(Debug, Args)]
pub(in crate::cli) struct SetupArgs {
    /// Name to use for this worker on its home.
    name: Option<String>,
    /// SSH alias the home uses to reach this worker.
    #[arg(long, value_name = "ALIAS")]
    ssh: Option<String>,
}

impl SetupArgs {
    pub(in crate::cli) fn needs_input(&self) -> bool {
        self.name.is_none() || self.ssh.is_none()
    }
}

pub(in crate::cli) async fn run(args: &SetupArgs, interaction: &mut dyn Interaction) -> Result<()> {
    let WorkerRegisterParams {
        name,
        ssh,
        installation_id,
    } = prepare(args, None, interaction).await?;
    println!("[workers.{name}]\nssh = \"{ssh}\"\ninstallation_id = \"{installation_id}\"");
    eprintln!(
        "Add this block to workers.toml on the home, or rerun with --home NAME to register directly."
    );
    Ok(())
}

pub(in crate::cli) async fn prepare(
    args: &SetupArgs,
    home: Option<&str>,
    interaction: &mut dyn Interaction,
) -> Result<WorkerRegisterParams> {
    ensure!(cfg!(target_os = "linux"), "worker setup requires Linux");
    let name = resolve_text_input(args.name.clone(), "worker name", "Worker name", interaction)?;
    ensure!(
        valid_worker_name(&name),
        "worker names must use lowercase letters, digits or hyphens; local is reserved"
    );
    let ssh_prompt = home.map_or_else(
        || "SSH alias from the home".to_owned(),
        |name| format!("SSH alias from {name}"),
    );
    let ssh = resolve_text_input(
        args.ssh.clone(),
        "SSH alias (--ssh)",
        &ssh_prompt,
        interaction,
    )?;
    ensure!(
        crate::ssh::valid_alias(&ssh),
        "use a valid SSH alias from your home's SSH configuration"
    );
    let installation_id = super::worker_identity(
        "setup",
        "could not prepare this worker; use a matching cocod and check that the existing state is intact and private",
    ).await?;
    Ok(WorkerRegisterParams {
        name,
        ssh,
        installation_id,
    })
}
