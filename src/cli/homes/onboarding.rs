//! Remember or forget a named workspace home on this client.

use std::ffi::OsString;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::cli::commands::resolve_text_input;
use crate::cli::output::{print_json, versioned_array};
use crate::cli::prompt::Interaction;
use crate::paths::CocoPaths;
use crate::protocol::{HealthParams, LocalTransferHandoffParams, LocalTransferHandoffResult};
use crate::rpc::RpcClient;

use super::config::{HomeRegistry, HomeRemoval, SshHome};
use super::move_setup;
use super::{Destination, decode_frame, read};

pub(in crate::cli) const HOME_PROBE_COMMAND: &str = "__home-probe-v1";
const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Subcommand)]
pub(in crate::cli) enum HomeCommand {
    /// Check an existing home and save it on this client.
    Add {
        /// Name to use with --home on this client.
        name: Option<String>,
        /// Existing SSH alias from this client to the home.
        #[arg(long, value_name = "ALIAS")]
        ssh: Option<String>,
        /// Absolute path to coco on the home, if not on its SSH command path.
        #[arg(long, value_name = "PATH")]
        coco: Option<String>,
        /// Separate restricted SSH alias for workspace moves to this home.
        #[arg(long, value_name = "ALIAS")]
        move_ssh: Option<String>,
        /// Restricted SSH alias to start moves from a repository on this home.
        #[arg(long, value_name = "ALIAS")]
        move_source_ssh: Option<String>,
        /// Separate restricted SSH alias for importing repositories to this home.
        #[arg(long, value_name = "ALIAS")]
        repo_import_ssh: Option<String>,
    },
    /// Forget one saved home on this client.
    #[command(visible_alias = "rm")]
    Remove {
        /// Name saved on this client.
        name: String,
    },
    /// List the remote homes configured on this client, even when offline.
    #[command(visible_alias = "ls")]
    List {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Prepare a restricted SSH link for moving workspaces.
    MoveSetup(move_setup::Args),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProbeParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    purpose: Option<ProbePurpose>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum ProbePurpose {
    MoveTarget,
    RepoImport,
    MoveSetup,
    RuntimeStatus,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProbeReply {
    version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    move_target: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repo_import_instance: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    move_identity: Option<MoveIdentity>,
}

impl ProbeReply {
    fn cli_only() -> Self {
        Self {
            version: VERSION.to_owned(),
            move_target: None,
            repo_import_instance: None,
            move_identity: None,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MoveIdentity {
    pub(super) id: Uuid,
    pub(super) public_key: String,
}

pub(in crate::cli) async fn run(
    command: &HomeCommand,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    match command {
        HomeCommand::Add {
            name,
            ssh,
            coco,
            move_ssh,
            move_source_ssh,
            repo_import_ssh,
        } => {
            add(
                name.clone(),
                ssh.clone(),
                coco.clone(),
                move_ssh.clone(),
                move_source_ssh.clone(),
                repo_import_ssh.clone(),
                interaction,
            )
            .await
        }
        HomeCommand::Remove { name } => remove(name),
        HomeCommand::List { json } => list(*json),
        HomeCommand::MoveSetup(args) => move_setup::run(args, interaction).await,
    }
}

fn list(json: bool) -> Result<()> {
    let entries =
        HomeRegistry::from_env().map_or_else(|| Ok(Vec::new()), |registry| registry.list())?;
    if json {
        return print_json(versioned_array("homes", serde_json::to_value(entries)?));
    }
    if entries.is_empty() {
        println!("No remote homes configured.");
        return Ok(());
    }
    let name_width = entries
        .iter()
        .map(|entry| entry.name.len())
        .max()
        .unwrap_or(0)
        .max(4);
    let ssh_width = entries
        .iter()
        .map(|entry| entry.address.ssh.len())
        .max()
        .unwrap_or(0)
        .max(3);
    println!("{:name_width$}  {:ssh_width$}  SOURCE", "HOME", "SSH");
    for entry in entries {
        println!(
            "{:name_width$}  {:ssh_width$}  {}",
            entry.name,
            entry.address.ssh,
            entry.source_label()
        );
    }
    Ok(())
}

async fn add(
    name: Option<String>,
    ssh: Option<String>,
    coco: Option<String>,
    move_ssh: Option<String>,
    move_source_ssh: Option<String>,
    repo_import_ssh: Option<String>,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    let name = resolve_text_input(name, "home name", "Home name", interaction)?;
    let ssh = resolve_text_input(
        ssh,
        "SSH alias (--ssh)",
        "SSH alias for the home",
        interaction,
    )?;
    let address = SshHome {
        ssh,
        coco,
        move_ssh,
        move_routes: Vec::new(),
        move_source_ssh,
        repo_import_ssh,
    };
    let registry = HomeRegistry::from_env()
        .context("home add needs HOME, XDG_CONFIG_HOME or COCO_HOMES_PATH")?;
    if !registry.load()?.may_add(&name, &address)? {
        println!("Home {name} is already configured");
        return Ok(());
    }
    let target = Destination { name, address };
    probe(&target, None).await.with_context(|| {
        format!(
            "could not check home '{}'; verify SSH and that matching coco and a running cocod are available there",
            target.name
        )
    })?;
    let name = target.name;
    if registry.insert(name.clone(), target.address)? {
        println!("Added home {name}");
    } else {
        println!("Home {name} is already configured");
    }
    Ok(())
}

fn remove(name: &str) -> Result<()> {
    let registry = HomeRegistry::from_env()
        .context("home remove needs HOME, XDG_CONFIG_HOME or COCO_HOMES_PATH")?;
    match registry.remove(name)? {
        HomeRemoval::Removed => println!("Forgot home {name} on this client"),
        HomeRemoval::RemovedWithManualEntry => {
            println!("Forgot saved home {name} on this client; a manual entry remains");
        }
        HomeRemoval::ManualOnly => bail!(
            "home '{name}' is configured manually; edit its entry in your homes configuration file"
        ),
        HomeRemoval::Unknown => bail!("home '{name}' is not configured on this client"),
    }
    Ok(())
}

async fn probe(target: &Destination, purpose: Option<ProbePurpose>) -> Result<ProbeReply> {
    let reply = read_probe(
        target,
        purpose,
        Duration::from_secs(if purpose.is_some() { 8 } else { 6 }),
    )
    .await?;
    ensure!(
        reply.version == VERSION,
        "the home has a different CoCo CLI version; install matching CoCo builds"
    );
    Ok(reply)
}

async fn read_probe(
    target: &Destination,
    purpose: Option<ProbePurpose>,
    deadline: Duration,
) -> Result<ProbeReply> {
    read::remote(
        target,
        HOME_PROBE_COMMAND,
        &ProbeParams { purpose },
        deadline,
        512,
    )
    .await
}

pub(super) async fn supports_runtime_status(target: &Destination) -> bool {
    // Older receivers reject this purpose before reaching the daemon.
    // Compare capability, not build versions: a local build can add the
    // option without changing its package version.
    read_probe(
        target,
        Some(ProbePurpose::RuntimeStatus),
        Duration::from_secs(4),
    )
    .await
    .is_ok()
}

pub(super) async fn move_authority_id(target: &Destination) -> Result<Uuid> {
    probe(target, Some(ProbePurpose::MoveTarget))
        .await
        .with_context(|| {
            format!(
                "could not verify move identity for home '{}'; check home access, matching versions and workspace handoff setup",
                target.name
            )
        })?
        .move_target
        .filter(|id| !id.is_nil())
        .context("the home did not report a valid move identity")
}

pub(super) async fn repo_provision_instance(target: &Destination, operation: &str) -> Result<Uuid> {
    probe(target, Some(ProbePurpose::RepoImport))
        .await
        .with_context(|| {
            format!(
                "could not check repository {operation} for home '{}'",
                target.name
            )
        })?
        .repo_import_instance
        .filter(|id| !id.is_nil())
        .context("the home did not report a repository provisioning identity")
}

pub(super) async fn remote_move_identity(target: &Destination) -> Result<MoveIdentity> {
    probe(target, Some(ProbePurpose::MoveSetup))
        .await
        .with_context(|| format!("could not read move identity for home '{}'", target.name))?
        .move_identity
        .filter(|identity| !identity.id.is_nil())
        .context("the home did not report an initialized Move identity")
}

pub(super) async fn inspect_move_identity(client: &RpcClient) -> Result<MoveIdentity> {
    let LocalTransferHandoffResult::PublicKey {
        coordinator_id,
        public_key,
    } = tokio::time::timeout(
        Duration::from_secs(3),
        client.request(LocalTransferHandoffParams::InspectPublicKey),
    )
    .await
    .context("cocod did not report its move identity")??
    else {
        bail!("cocod did not return a move public key");
    };
    ensure!(!coordinator_id.is_nil(), "invalid Move identity");
    Ok(MoveIdentity {
        id: coordinator_id,
        public_key,
    })
}

pub(in crate::cli) async fn receive(argv: &[OsString]) -> Result<()> {
    let [frame] = argv else {
        bail!("expected one home probe request");
    };
    let request: ProbeParams = decode_frame(frame.to_str().context("invalid home probe request")?)?;
    let reply = if matches!(request.purpose, Some(ProbePurpose::RuntimeStatus)) {
        ProbeReply::cli_only()
    } else {
        probe_running_home(request.purpose).await?
    };
    println!("{}", serde_json::to_string(&reply)?);
    Ok(())
}

async fn probe_running_home(purpose: Option<ProbePurpose>) -> Result<ProbeReply> {
    let paths = CocoPaths::from_env()?;
    let client = RpcClient::new(paths.socket_path);
    let health = tokio::time::timeout(Duration::from_secs(3), client.request(HealthParams {}))
        .await
        .context("cocod did not respond")??;
    ensure!(health.status == "ok", "cocod is not ready");
    let move_target = match purpose {
        None
        | Some(ProbePurpose::RepoImport | ProbePurpose::MoveSetup | ProbePurpose::RuntimeStatus) => {
            None
        }
        Some(ProbePurpose::MoveTarget) => {
            let LocalTransferHandoffResult::Identity { coordinator_id } = tokio::time::timeout(
                Duration::from_secs(3),
                client.request(LocalTransferHandoffParams::Identity),
            )
            .await
            .context("cocod did not report its move identity")??
            else {
                bail!("cocod did not return a move identity");
            };
            Some(coordinator_id)
        }
    };
    let move_identity = if matches!(purpose, Some(ProbePurpose::MoveSetup)) {
        Some(inspect_move_identity(&client).await?)
    } else {
        None
    };
    let repo_import_instance = if matches!(purpose, Some(ProbePurpose::RepoImport)) {
        use crate::protocol::{RepositoryProvisionParams, RepositoryProvisionResult};
        let RepositoryProvisionResult::Identity { instance } = tokio::time::timeout(
            Duration::from_secs(3),
            client.request(RepositoryProvisionParams::Identity),
        )
        .await
        .context("cocod did not report its identity")??
        else {
            bail!("invalid home identity reply");
        };
        Some(instance)
    } else {
        None
    };
    Ok(ProbeReply {
        move_target,
        repo_import_instance,
        move_identity,
        ..ProbeReply::cli_only()
    })
}
