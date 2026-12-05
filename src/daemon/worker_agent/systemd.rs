//! Local supervisor evidence for the worker's exact transient service.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use tokio::process::Command;
use tokio::time::timeout;

const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const TIMEOUT: Duration = Duration::from_secs(8);

pub(super) async fn resource_controllers() -> Result<String> {
    let output = command("systemctl")
        .args([
            "--user",
            "show",
            "--property=ControlGroup",
            "--value",
            "--",
            "-.slice",
        ])
        .output_with_deadline()
        .await?;
    ensure!(
        output.status.success(),
        "worker user manager is unavailable"
    );
    let group = Path::new(std::str::from_utf8(&output.stdout)?.trim()).strip_prefix("/")?;
    ensure!(
        group.components().next().is_some()
            && group
                .components()
                .all(|component| matches!(component, Component::Normal(_))),
        "invalid Worker user-manager cgroup"
    );
    // The host-wide list would overstate what the user manager can delegate.
    // The launcher still checks the exact executor cgroup before spawning.
    Ok(fs::read_to_string(
        Path::new(CGROUP_ROOT)
            .join(group)
            .join("cgroup.controllers"),
    )?)
}

pub(super) async fn live(unit: &str, expected: &Path) -> Result<bool> {
    let observed = inspect_unit(unit).await?;
    if observed.active != "active" {
        return Ok(false);
    }
    ensure!(
        observed.cgroup.as_deref() == Some(expected),
        "owned service changed cgroup identity"
    );
    populated(expected)
}

pub(super) fn process_group_path(pid: u32, unit: &str) -> Result<PathBuf> {
    let text = fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
    let path = text
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .context("missing unified cgroup")?;
    scope_path(path, unit)
}

fn scope_path(path: &str, unit: &str) -> Result<PathBuf> {
    let relative = Path::new(path).strip_prefix("/")?;
    ensure!(
        relative
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
            && relative.file_name().and_then(|name| name.to_str()) == Some(unit),
        "outside the exact owned service cgroup"
    );
    Ok(Path::new(CGROUP_ROOT).join(relative))
}

pub(super) fn populated(cgroup: &Path) -> Result<bool> {
    let events = match fs::read_to_string(cgroup.join("cgroup.events")) {
        Ok(events) => events,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let missing = fs::metadata(cgroup)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
            ensure!(
                missing,
                "cgroup events missing, but cgroup absence unverified"
            );
            return Ok(false);
        }
        Err(error) => return Err(error.into()),
    };
    match events
        .lines()
        .find_map(|line| line.strip_prefix("populated "))
    {
        Some("1") => Ok(true),
        Some("0") => Ok(false),
        _ => anyhow::bail!("unknown cgroup population"),
    }
}

pub(super) async fn stop_scope(unit: &str, known_cgroup: Option<&Path>) -> Result<()> {
    ensure!(
        Path::new(CGROUP_ROOT).join("cgroup.controllers").is_file(),
        "cgroup v2 is unavailable"
    );
    let before = inspect_unit(unit).await?;
    if let (Some(observed), Some(reported)) = (known_cgroup, before.cgroup.as_deref()) {
        ensure!(
            observed == reported,
            "owned service changed cgroup identity"
        );
    }
    let stop = if before.missing() {
        None
    } else {
        Some(
            command("systemctl")
                .args(["--user", "stop", "--", unit])
                .output_with_deadline()
                .await?,
        )
    };
    let after = inspect_unit(unit).await?;
    ensure!(
        after.inactive(),
        "owned test service did not become inactive"
    );
    // A transient service can exit between inspection and the stop job.
    if let Some(output) = stop.filter(|_| !after.missing()) {
        successful(output, "stop the owned test service")?;
    }
    for cgroup in before
        .cgroup
        .as_deref()
        .into_iter()
        .chain(after.cgroup.as_deref())
        .chain(known_cgroup)
    {
        ensure!(
            !populated(cgroup)?,
            "owned test service cgroup still populated"
        );
    }
    Ok(())
}

/// A persisted stop receipt is required separately. This read never stops
/// a service, and an unobservable supervisor does not prove absence.
pub(super) async fn verify_stopped_scope(unit: &str, known_cgroup: Option<&Path>) -> Result<()> {
    ensure!(
        Path::new(CGROUP_ROOT).join("cgroup.controllers").is_file(),
        "cgroup v2 is unavailable"
    );
    let observed = inspect_unit(unit).await?;
    ensure!(
        observed.inactive(),
        "the exact worker service is not inactive"
    );
    if let (Some(expected), Some(reported)) = (known_cgroup, observed.cgroup.as_deref()) {
        ensure!(
            expected == reported,
            "the worker service changed cgroup identity"
        );
    }
    for cgroup in observed.cgroup.as_deref().into_iter().chain(known_cgroup) {
        ensure!(
            !populated(cgroup)?,
            "the worker service cgroup is still populated"
        );
    }
    Ok(())
}

pub(super) struct UnitSnapshot {
    load: String,
    active: String,
    cgroup: Option<PathBuf>,
}

impl UnitSnapshot {
    pub(super) fn missing(&self) -> bool {
        self.load == "not-found" && self.active == "inactive" && self.cgroup.is_none()
    }

    fn inactive(&self) -> bool {
        self.missing() || self.load == "loaded" && self.active == "inactive"
    }
}

pub(super) async fn inspect_unit(unit: &str) -> Result<UnitSnapshot> {
    let output = command("systemctl")
        .args([
            "--user",
            "--no-pager",
            "show",
            "--property=LoadState,ActiveState,ControlGroup",
            "--",
            unit,
        ])
        .output_with_deadline()
        .await?;
    let text = std::str::from_utf8(&output.stdout)?;
    let field = |name| text.lines().find_map(|line| line.strip_prefix(name));
    let snapshot = UnitSnapshot {
        load: field("LoadState=")
            .context("missing service load state")?
            .to_owned(),
        active: field("ActiveState=")
            .context("missing service active state")?
            .to_owned(),
        cgroup: field("ControlGroup=")
            .filter(|path| !path.is_empty())
            .map(|path| scope_path(path, unit))
            .transpose()?,
    };
    ensure!(
        snapshot.missing() || output.status.success() && snapshot.load == "loaded",
        "unknown state for owned test service"
    );
    Ok(snapshot)
}

pub(super) fn command(program: &str) -> Command {
    let mut command = Command::new(program);
    command.stdin(Stdio::null()).kill_on_drop(true);
    command
}

pub(super) trait Deadline {
    async fn output_with_deadline(&mut self) -> Result<Output>;
}

impl Deadline for Command {
    async fn output_with_deadline(&mut self) -> Result<Output> {
        Ok(timeout(TIMEOUT, self.output())
            .await
            .context("systemd proof command timed out")??)
    }
}

pub(super) fn successful(output: Output, action: &str) -> Result<()> {
    ensure!(
        output.status.success(),
        "could not {action}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}
