//! A conservative *read-only* proof of the old scope. Production use must
//! keep its admission hold while interpreting the result; these are not
//! atomic observations of the manager and the kernel.

use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::Component;

use super::*;
use anyhow::{Context, Result, ensure};
use std::fs;
use uuid::Uuid;

use crate::domain::transfer_stop::{FileIdentity, KernelIdentity, ScopeIdentity, ScopeObservation};

const CGROUP: &str = "/sys/fs/cgroup";

impl ScopeIdentity {
    pub(super) async fn capture(unit: &str, path: &Path) -> Result<Self> {
        let kernel = KernelIdentity::current()?;
        let Unit::Running {
            invocation,
            path: reported,
        } = read_unit(unit).await?
        else {
            anyhow::bail!("scope not confirmed active");
        };
        ensure!(reported == path, "systemd reported a different scope path");
        let group = group_node(path)?.context("the verified scope disappeared")?;
        ensure!(populated(path)?, "scope has no tasks");
        ensure!(
            kernel == KernelIdentity::current()?,
            "kernel observation context changed"
        );
        Ok(Self {
            kernel,
            unit: unit.to_owned(),
            path: path.to_owned(),
            group,
            invocation,
        })
    }

    pub(super) async fn observe(&self) -> Result<ScopeObservation> {
        if KernelIdentity::current()? != self.kernel {
            return Ok(ScopeObservation::Unconfirmed);
        }
        let unit = read_unit(&self.unit).await?;
        let scope = group_node(&self.path)?;
        let observed = match unit {
            Unit::Missing if scope.is_none() => ScopeObservation::Stopped,
            Unit::Running { invocation, path } if path == self.path && scope.is_some() => {
                if !populated(&self.path)? {
                    ScopeObservation::Unconfirmed
                } else if invocation != self.invocation || scope != Some(self.group) {
                    ScopeObservation::Replaced
                } else {
                    ScopeObservation::Running
                }
            }
            _ => ScopeObservation::Unconfirmed,
        };
        if KernelIdentity::current()? == self.kernel {
            Ok(observed)
        } else {
            Ok(ScopeObservation::Unconfirmed)
        }
    }
}

impl FileIdentity {
    fn of(metadata: &fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

impl KernelIdentity {
    pub(super) fn current() -> Result<Self> {
        ensure!(
            Path::new(CGROUP).join("cgroup.controllers").is_file(),
            "unified cgroups are unavailable"
        );
        Ok(Self {
            boot: Uuid::parse_str(fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim())?,
            namespace: FileIdentity::of(&fs::metadata("/proc/self/ns/cgroup")?),
            cgroup_mount: FileIdentity::of(&fs::metadata(CGROUP)?),
            uid: fs::metadata("/proc/self")?.uid(),
        })
    }
}

fn group_node(path: &Path) -> Result<Option<FileIdentity>> {
    ensure!(
        path.strip_prefix(CGROUP).is_ok_and(|path| {
            !path.as_os_str().is_empty()
                && path.components().all(|c| matches!(c, Component::Normal(_)))
        }),
        "not a kernel child scope"
    );
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.is_dir() && path.canonicalize()? == path,
                "cgroup path is not canonical"
            );
            Ok(Some(FileIdentity::of(&metadata)))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("cannot inspect the old cgroup directory"),
    }
}

fn populated(path: &Path) -> Result<bool> {
    let events = fs::read_to_string(path.join("cgroup.events"))?;
    match events
        .lines()
        .find_map(|line| line.strip_prefix("populated "))
    {
        Some("1") => Ok(true),
        Some("0") => Ok(false),
        _ => anyhow::bail!("invalid cgroup population"),
    }
}

enum Unit {
    Missing,
    Running { invocation: Uuid, path: PathBuf },
    Other,
}

async fn read_unit(unit: &str) -> Result<Unit> {
    ensure!(
        unit.starts_with("coco")
            && unit.ends_with(".scope")
            && unit
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-.".contains(&byte)),
        "not a generated workspace scope name"
    );
    let output = run_command(
        "systemctl",
        &[
            "--user",
            "--no-pager",
            "show",
            "--all",
            "--property=LoadState,ActiveState,ControlGroup,InvocationID",
            "--",
            unit,
        ],
        "observing the exact local workspace stop",
        SYSTEMD_PROBE_TIMEOUT,
    )
    .await?;
    let result = std::str::from_utf8(&output.stdout)?;
    let field = |prefix| result.lines().find_map(|line| line.strip_prefix(prefix));
    let load = field("LoadState=").context("manager did not report load state")?;
    let active = field("ActiveState=").context("manager did not report active state")?;
    let path = field("ControlGroup=").filter(|path| !path.is_empty());
    let invocation = field("InvocationID=")
        .filter(|value| !value.is_empty())
        .map(Uuid::parse_str)
        .transpose()?;
    if load == "not-found"
        && active == "inactive"
        && path.is_none()
        && invocation.is_none_or(|id| id.is_nil())
    {
        // systemctl can itself return nonzero for this structured state.
        return Ok(Unit::Missing);
    }
    ensure!(
        output.status.success(),
        "unknown state for the exact workspace scope"
    );
    if load != "loaded" || active != "active" {
        return Ok(Unit::Other);
    }
    let invocation = invocation
        .filter(|id| !id.is_nil())
        .context("live scope has no invocation identity")?;
    let path = Path::new(path.context("live scope has no cgroup")?).strip_prefix("/")?;
    ensure!(
        path.components()
            .all(|part| matches!(part, Component::Normal(_)))
            && path.file_name().and_then(|name| name.to_str()) == Some(unit),
        "invalid scope path"
    );
    Ok(Unit::Running {
        invocation,
        path: Path::new(CGROUP).join(path),
    })
}
