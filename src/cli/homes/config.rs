use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{Destination, Home};
use crate::domain::workspace_transfer::valid_repository_path;

const MAX_CONFIG_BYTES: u64 = 64 * 1024;
const MAX_HOMES: usize = 64;

mod listing;
mod managed;
pub(super) use listing::HomeEntry;
pub(super) use managed::{HomeRegistry, HomeRemoval};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    include_local: Option<bool>,
    #[serde(rename = "default_home")]
    legacy_default_home: Option<String>,
    #[serde(default)]
    homes: BTreeMap<String, SshHome>,
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SshHome {
    pub(super) ssh: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) coco: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) move_ssh: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) move_routes: Vec<MoveRoute>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) move_source_ssh: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) repo_import_ssh: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MoveRoute {
    pub(super) source: PathBuf,
    pub(super) target: PathBuf,
    pub(super) ssh: String,
}

pub(super) enum MoveLink {
    Route(MoveRoute),
    Source(String),
}

pub(super) fn load() -> Result<Config> {
    match HomeRegistry::from_env() {
        Some(registry) => registry.load(),
        None => Ok(Config::default()),
    }
}

fn read(path: &Path, optional: bool, managed: bool) -> Result<Config> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK | if managed { libc::O_NOFOLLOW } else { 0 });
    }
    let file = match options.open(path) {
        Err(error) if optional && error.kind() == io::ErrorKind::NotFound => {
            if matches!(path.symlink_metadata(), Err(error) if error.kind() == io::ErrorKind::NotFound)
            {
                return Ok(Config::default());
            }
            return Err(error).with_context(|| format!("could not open {}", path.display()));
        }
        result => result.with_context(|| format!("could not open {}", path.display()))?,
    };
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_CONFIG_BYTES,
        "CoCo home configuration must be a regular file of at most 64 KiB"
    );
    let mut input = String::new();
    file.take(MAX_CONFIG_BYTES + 1).read_to_string(&mut input)?;
    ensure!(
        input.len() as u64 <= MAX_CONFIG_BYTES,
        "CoCo home configuration exceeds 64 KiB"
    );
    let config = Config::parse(&input)
        .with_context(|| format!("invalid CoCo home configuration at {}", path.display()))?;
    ensure!(
        !managed || (config.include_local.is_none() && config.legacy_default_home.is_none()),
        "managed home configuration may only contain named homes"
    );
    Ok(config)
}

impl Config {
    pub(super) fn parse(input: &str) -> Result<Self> {
        let config: Self = toml::from_str(input)
            .map_err(|_| anyhow::anyhow!("expected [homes.NAME] with an ssh alias"))?;
        ensure!(
            config.homes.len() <= MAX_HOMES,
            "at most {MAX_HOMES} homes may be configured"
        );
        for (name, home) in &config.homes {
            home.validate(name)?;
        }
        Ok(config)
    }

    pub(super) fn may_add(&self, name: &str, address: &SshHome) -> Result<bool> {
        address.validate(name)?;
        if let Some(existing) = self.homes.get(name) {
            ensure!(
                existing == address,
                "workspace home '{name}' is already configured differently"
            );
            return Ok(false);
        }
        ensure!(
            self.homes.len() < MAX_HOMES,
            "at most {MAX_HOMES} homes may be configured"
        );
        Ok(true)
    }

    pub(super) fn destination(&self, name: &str) -> Result<Destination> {
        ensure!(valid_name(name), "invalid workspace home name");
        let address = self.homes.get(name).with_context(|| {
            format!("workspace home '{name}' is not configured; use coco home add or --home local")
        })?;
        Ok(Destination {
            name: name.to_owned(),
            address: address.clone(),
        })
    }

    pub(super) fn move_destination(&self, name: &str) -> Result<Option<Destination>> {
        ensure!(
            name != "local",
            "a move needs another home; use --to-ssh if local is an SSH alias"
        );
        if self.homes.is_empty() {
            // Preserve the earlier raw --to form for clients without homes.
            return Ok(None);
        }
        self.destination(name).map(Some).with_context(|| {
            format!(
                "could not select move destination '{name}'; use --to-ssh for a direct SSH alias"
            )
        })
    }

    pub(super) fn inventory_homes(&self) -> Vec<Home> {
        if self.homes.is_empty() {
            return Vec::new();
        }
        // Old "local" configuration opted the local daemon into discovery.
        // Preserve that membership only; all legacy routing is ignored.
        let local = self
            .include_local
            .unwrap_or(self.legacy_default_home.as_deref() == Some("local"))
            .then_some(Home::Local);
        local
            .into_iter()
            .chain(self.homes.iter().map(|(name, address)| {
                Home::Remote(Destination {
                    name: name.clone(),
                    address: address.clone(),
                })
            }))
            .collect()
    }
}

impl SshHome {
    pub(super) fn with_move_link(&self, name: &str, link: &MoveLink) -> Result<Self> {
        let mut updated = self.clone();
        let (alias, other) = match link {
            MoveLink::Route(route) => {
                if let Some(existing) = self.move_routes.iter().find(|existing| {
                    existing.source == route.source && existing.target == route.target
                }) {
                    ensure!(
                        existing == route,
                        "this repo pair already has a different Move route on '{name}'"
                    );
                } else {
                    updated.move_routes.push(route.clone());
                }
                ensure!(
                    !self.move_routes.iter().any(|existing| {
                        existing.ssh.eq_ignore_ascii_case(&route.ssh)
                            && existing.target != route.target
                    }),
                    "this SSH alias already grants a different target repository on '{name}'"
                );
                (&route.ssh, self.move_source_ssh.as_deref())
            }
            MoveLink::Source(alias) => {
                ensure!(
                    self.move_source_ssh
                        .as_ref()
                        .is_none_or(|saved| saved == alias),
                    "'{name}' already has a different Move source SSH alias"
                );
                ensure!(
                    self.move_ssh
                        .as_deref()
                        .is_none_or(|saved| !saved.eq_ignore_ascii_case(alias))
                        && self
                            .move_routes
                            .iter()
                            .all(|route| !route.ssh.eq_ignore_ascii_case(alias)),
                    "use a separate SSH alias for the Move source grant"
                );
                updated.move_source_ssh = Some(alias.clone());
                (alias, None)
            }
        };
        ensure!(
            valid_alias(alias)
                && !alias.eq_ignore_ascii_case(&self.ssh)
                && other.is_none_or(|saved| !saved.eq_ignore_ascii_case(alias))
                && self
                    .repo_import_ssh
                    .as_deref()
                    .is_none_or(|saved| !saved.eq_ignore_ascii_case(alias)),
            "use a separate, valid SSH alias for the Move grant"
        );
        updated.validate(name)?;
        Ok(updated)
    }

    fn validate(&self, name: &str) -> Result<()> {
        validate_remote_name(name)?;
        ensure!(
            valid_alias(&self.ssh),
            "invalid SSH alias for workspace home '{name}'"
        );
        ensure!(
            self.move_ssh.as_deref().is_none_or(valid_alias),
            "invalid move SSH alias for workspace home '{name}'"
        );
        ensure!(
            self.move_source_ssh.as_deref().is_none_or(valid_alias),
            "invalid move source SSH alias for workspace home '{name}'"
        );
        ensure!(
            self.repo_import_ssh.as_deref().is_none_or(|alias| {
                valid_alias(alias)
                    && alias != self.ssh
                    && Some(alias) != self.move_ssh.as_deref()
                    && Some(alias) != self.move_source_ssh.as_deref()
            }),
            "workspace home '{name}' needs a separate, valid repository import SSH alias"
        );
        self.validate_move_routes(name)?;
        if let Some(path) = &self.coco {
            ensure!(
                Path::new(path).is_absolute()
                    && path.len() <= 4096
                    && !path.chars().any(char::is_control),
                "coco must be an absolute executable path for workspace home '{name}'"
            );
        }
        Ok(())
    }

    fn validate_move_routes(&self, name: &str) -> Result<()> {
        ensure!(
            self.move_routes.len() <= 16,
            "home '{name}' has more than 16 Move routes"
        );
        let mut pairs = BTreeSet::new();
        for route in &self.move_routes {
            ensure!(
                valid_repository_path(&route.source) && valid_repository_path(&route.target),
                "Move routes for '{name}' need absolute, normalized repository paths"
            );
            ensure!(
                valid_alias(&route.ssh)
                    && route.ssh != self.ssh
                    && self.move_source_ssh.as_ref() != Some(&route.ssh)
                    && self.repo_import_ssh.as_ref() != Some(&route.ssh),
                "Move routes for '{name}' need a separate restricted SSH alias"
            );
            ensure!(
                pairs.insert((&route.source, &route.target)),
                "duplicate Move route for home '{name}'"
            );
        }
        Ok(())
    }
}

pub(super) fn validate_remote_name(name: &str) -> Result<()> {
    ensure!(
        valid_name(name) && name != "local",
        "home names must use lowercase letters, digits or hyphens; local is reserved"
    );
    Ok(())
}

fn valid_name(name: &str) -> bool {
    let alphanumeric = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let bytes = name.as_bytes();
    bytes.len() <= 63
        && bytes.first().is_some_and(alphanumeric)
        && bytes.last().is_some_and(alphanumeric)
        && bytes.iter().all(|b| alphanumeric(b) || *b == b'-')
}

fn valid_alias(alias: &str) -> bool {
    alias.len() <= 253
        && alias
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && alias
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}
