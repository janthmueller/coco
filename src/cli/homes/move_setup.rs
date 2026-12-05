//! Prepare public, repo-scoped SSH grants. Only an explicit, verified apply
//! can change the client-owned CoCo link; SSH configuration stays external.

use std::io::Read as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use clap::Args as ClapArgs;

use super::config::{HomeRegistry, MoveLink, MoveRoute};
use super::onboarding::{self, MoveIdentity};
use super::{Destination, Home, repositories};
use crate::cli::commands::resolve_text_input;
use crate::cli::move_workspace::{check_source_grant, check_target_grant};
use crate::cli::prompt::{Choice, Interaction};
use crate::domain::workspace_transfer::{TransferRepository, valid_repository_path};
use crate::paths::CocoPaths;
use crate::rpc::RpcClient;

#[derive(Debug, ClapArgs)]
pub(in crate::cli) struct Args {
    /// Configure access to a remote source from this client.
    #[arg(long, value_name = "HOME")]
    from: Option<String>,
    /// Configure a route from this source home to a destination.
    #[arg(long, value_name = "HOME")]
    to: Option<String>,
    /// Registered checkout on the source home.
    #[arg(long, value_name = "PATH")]
    from_repo: Option<PathBuf>,
    /// Registered checkout on the destination home.
    #[arg(long, value_name = "PATH")]
    to_repo: Option<PathBuf>,
    /// Separate SSH alias for the restricted grant.
    #[arg(long, value_name = "ALIAS")]
    ssh: Option<String>,
    /// Login public key to use in the preview (an Ed25519 .pub file).
    #[arg(long, value_name = "FILE", conflicts_with = "apply")]
    public_key: Option<PathBuf>,
    /// Check the installed SSH grant and save the link in CoCo.
    #[arg(long)]
    apply: bool,
}

struct Setup {
    home: Destination,
    link: MoveLink,
    repository: TransferRepository,
    remote: MoveIdentity,
    local: Option<MoveIdentity>,
}

pub(super) async fn run(args: &Args, ui: &mut dyn Interaction) -> Result<()> {
    let remote_source = args.from.as_deref().filter(|name| *name != "local");
    ensure!(
        remote_source.is_none() || (args.to.is_none() && args.to_repo.is_none()),
        "set up one link at a time: use --from HOME on a client or --to HOME on the source"
    );
    let registry = HomeRegistry::from_env().context("no CoCo homes configuration directory")?;
    let setup = Setup::prepare(args, &registry, remote_source, ui).await?;
    setup.warn_about_legacy_route();
    if args.apply {
        setup.verify().await?;
        if registry.save_move_link(&setup.home.name, &setup.home.address, &setup.link)? {
            println!("Move link saved for '{}'.", setup.home.name);
        } else {
            println!(
                "Move link verified for '{}' (already configured).",
                setup.home.name
            );
        }
        println!("Check a workspace with `coco move WORKSPACE --to HOME --dry-run`.");
        return Ok(());
    }

    let path = match &args.public_key {
        Some(path) => path.clone(),
        None => PathBuf::from(resolve_text_input(
            None,
            "SSH login public key (--public-key)",
            "SSH login public key (.pub file)",
            ui,
        )?),
    };
    setup.preview(&read_login_key(&path)?)
}

impl Setup {
    async fn prepare(
        args: &Args,
        registry: &HomeRegistry,
        remote_source: Option<&str>,
        ui: &mut dyn Interaction,
    ) -> Result<Self> {
        let name = match remote_source.or(args.to.as_deref()) {
            Some(name) => name.to_owned(),
            None => {
                let entries = registry.list()?;
                choose(
                    entries.iter().map(|entry| entry.name.clone()).collect(),
                    |name| Choice::new(name, None),
                    "Move to home",
                    "--to HOME",
                    ui,
                )?
            }
        };
        let home = registry.load()?.destination(&name)?;
        let remote_repo_flag = if remote_source.is_some() {
            (
                "Source repository",
                "--from-repo",
                args.from_repo.as_deref(),
            )
        } else {
            (
                "Destination repository",
                "--to-repo",
                args.to_repo.as_deref(),
            )
        };
        let repository = select_repository(
            &Home::Remote(Destination {
                name,
                address: home.address.clone(),
            }),
            remote_repo_flag,
            ui,
        )
        .await?;
        let remote = onboarding::remote_move_identity(&home).await?;
        let (link, local) = if remote_source.is_some() {
            let alias = select_alias(args, home.address.move_source_ssh.as_deref(), ui)?;
            (MoveLink::Source(alias), None)
        } else {
            let source = select_repository(
                &Home::Local,
                (
                    "Source repository",
                    "--from-repo",
                    args.from_repo.as_deref(),
                ),
                ui,
            )
            .await?;
            let local = onboarding::inspect_move_identity(&local_client()?).await?;
            ensure!(
                local.id != remote.id,
                "source and destination are the same home"
            );
            let prior = home
                .address
                .move_routes
                .iter()
                .find(|route| route.source == source.path && route.target == repository.path);
            let link = MoveLink::Route(MoveRoute {
                source: source.path,
                target: repository.path.clone(),
                ssh: select_alias(args, prior.map(|route| route.ssh.as_str()), ui)?,
            });
            (link, Some(local))
        };
        home.address.with_move_link(&home.name, &link)?;
        Ok(Self {
            home,
            link,
            repository,
            remote,
            local,
        })
    }

    fn warn_about_legacy_route(&self) {
        if matches!(self.link, MoveLink::Route(_))
            && self.home.address.move_ssh.is_some()
            && self.home.address.move_routes.is_empty()
        {
            eprintln!(
                "Adding the first route makes named moves to '{}' use only repo-specific routes. The old alias remains usable with --to-ssh.",
                self.home.name
            );
        }
    }

    async fn verify(&self) -> Result<()> {
        match (&self.link, &self.local) {
            (MoveLink::Route(route), Some(local)) => check_target_grant(
                &local_client()?,
                &route.ssh,
                local.id,
                self.remote.id,
                self.repository.clone(),
            )
            .await
            .with_context(|| {
                format!(
                    "could not verify destination Move grant via '{}'",
                    route.ssh
                )
            }),
            (MoveLink::Source(alias), None) => {
                check_source_grant(alias, self.remote.id, self.repository.clone())
                    .await
                    .with_context(|| format!("could not verify source Move grant via '{alias}'"))
            }
            _ => unreachable!("setup link role and local identity are selected together"),
        }
    }

    fn preview(&self, login_key: &str) -> Result<()> {
        let executable = self.home.address.coco.as_deref().unwrap_or("coco");
        let repository = self
            .repository
            .path
            .to_str()
            .context("repository path is not UTF-8")?;
        let remote_key = ed25519(&self.remote.public_key)?;
        let (alias, line, settings) = match (&self.link, &self.local) {
            (MoveLink::Route(route), Some(local)) => {
                let local_key = ed25519(&local.public_key)?;
                ensure!(
                    local_key != remote_key && login_key != local_key && login_key != remote_key,
                    "use separate SSH login and Move signing keys"
                );
                let source_id = local.id.to_string();
                let line = forced_key(
                    [
                        executable,
                        "move-peer",
                        "receive",
                        "--source",
                        &source_id,
                        "--repository",
                        repository,
                    ],
                    login_key,
                )?;
                println!(
                    "Verify both signing keys independently before trusting them on the opposite home.\nSource: {}  {local_key}\nDestination: {}  {remote_key}\n",
                    local.id, self.remote.id
                );
                let settings = format!(
                    "[[homes.{}.move_routes]]\n{}",
                    self.home.name,
                    toml::to_string(route)?
                );
                (&route.ssh, line, settings)
            }
            (MoveLink::Source(alias), None) => {
                ensure!(
                    login_key != remote_key,
                    "use a login key separate from the Move signing key"
                );
                let line = forced_key(
                    [
                        executable,
                        "move-peer",
                        "source",
                        "--repository",
                        repository,
                    ],
                    login_key,
                )?;
                (alias, line, format!("move_source_ssh = \"{alias}\""))
            }
            _ => unreachable!("setup link role and local identity are selected together"),
        };
        println!(
            "Add this public key grant to authorized_keys on '{}' for the account running CoCo:\n\n{line}\n\nConfigure SSH alias '{alias}' here with that login key and the verified SSH host key.\n\nLink settings for '{}':\n\n{}\n\nFor a saved home, run setup again with --apply instead of --public-key.\nFor a manually configured home, add these settings to its existing entry.\nNo settings changed.",
            self.home.name,
            self.home.name,
            settings.trim_end(),
        );
        Ok(())
    }
}

fn local_client() -> Result<RpcClient> {
    Ok(RpcClient::new(CocoPaths::from_env()?.socket_path))
}

fn select_alias(args: &Args, saved: Option<&str>, ui: &mut dyn Interaction) -> Result<String> {
    resolve_text_input(
        args.ssh.clone().or_else(|| saved.map(str::to_owned)),
        "restricted SSH alias (--ssh)",
        "Restricted SSH alias",
        ui,
    )
}

async fn select_repository(
    home: &Home,
    (label, flag, requested): (&str, &str, Option<&Path>),
    ui: &mut dyn Interaction,
) -> Result<TransferRepository> {
    let mut repos: Vec<_> = repositories::catalog(home)
        .await
        .with_context(|| format!("could not list repositories on '{}'", home.name()))?
        .into_iter()
        .map(|repo| TransferRepository {
            id: repo.id,
            path: repo.root_path,
        })
        .filter(TransferRepository::is_valid)
        .collect();
    repos.sort_by(|left, right| left.path.cmp(&right.path));
    ensure!(
        !repos.is_empty(),
        "no registered Move checkouts on '{}'; {}",
        home.name(),
        repositories::registration_hint(home.name())
    );
    ensure!(
        repos.windows(2).all(|pair| pair[0].path != pair[1].path),
        "ambiguous registered repository paths on '{}'",
        home.name()
    );
    if let Some(path) = requested {
        ensure!(
            valid_repository_path(path),
            "{flag} needs a normalized absolute repository path"
        );
        return repos
            .into_iter()
            .find(|repo| repo.path == path)
            .with_context(|| {
                format!(
                    "{} is not an exact registered repository path on '{}'; {}",
                    path.display(),
                    home.name(),
                    repositories::registration_hint(home.name())
                )
            });
    }
    choose(
        repos,
        |repo| Choice::new(repo.path.display().to_string(), None),
        &format!("{label} · {}", home.name()),
        &format!("{flag} PATH"),
        ui,
    )
}

fn choose<T>(
    mut choices: Vec<T>,
    display: impl Fn(&T) -> Choice,
    label: &str,
    flag: &str,
    ui: &mut dyn Interaction,
) -> Result<T> {
    ensure!(!choices.is_empty(), "no options for {label}");
    if choices.len() == 1 {
        return Ok(choices.remove(0));
    }
    ensure!(ui.is_interactive(), "choose {label} with {flag}");
    let rows: Vec<_> = choices.iter().map(display).collect();
    let index = ui.select(label, &rows)?;
    choices
        .into_iter()
        .nth(index)
        .context("invalid Move setup selection")
}

fn read_login_key(path: &Path) -> Result<String> {
    ensure!(
        path.extension().is_some_and(|ext| ext == "pub"),
        "pass the SSH public key (.pub), not the private key"
    );
    let mut text = String::new();
    crate::transfer_files::open(path)
        .context("could not open a regular SSH public key file")?
        .take(4097)
        .read_to_string(&mut text)
        .context("could not read an SSH public key")?;
    ed25519(&text)
}

fn ed25519(input: &str) -> Result<String> {
    let line = input
        .strip_suffix("\r\n")
        .or_else(|| input.strip_suffix('\n'))
        .unwrap_or(input);
    ensure!(
        input.len() <= 4096 && !line.chars().any(|c| c != '\t' && c.is_control()),
        "expected one Ed25519 public key"
    );
    let mut fields = line.split_ascii_whitespace();
    ensure!(
        fields.next() == Some("ssh-ed25519"),
        "expected an Ed25519 public key"
    );
    let blob = fields
        .next()
        .context("missing Ed25519 public key material")?;
    // At 51 bytes the wire key is unpadded. Its first 19 bytes are the two
    // SSH string lengths and "ssh-ed25519", before the 32-byte public point.
    ensure!(
        blob.len() == 68
            && blob.starts_with("AAAAC3NzaC1lZDI1NTE5AAAAI")
            && matches!(blob.as_bytes()[25], b'A'..=b'P')
            && blob
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+/".contains(&b)),
        "invalid Ed25519 public key material"
    );
    Ok(format!("ssh-ed25519 {blob}"))
}

fn forced_key<'a>(argv: impl IntoIterator<Item = &'a str>, login_key: &str) -> Result<String> {
    let args: Vec<_> = argv.into_iter().collect();
    ensure!(
        args.iter().all(|arg| !arg.chars().any(char::is_control)),
        "control characters are not supported in a Move SSH grant"
    );
    // Quote first for the login shell, then for OpenSSH's command option.
    // In OpenSSH opt_dequote, only backslash followed by a quote is escaped.
    let shell = shlex::try_join(args)?.replace('"', "\\\"");
    let line = format!("restrict,command=\"{shell}\" {login_key}");
    ensure!(
        line.len() < 8192,
        "Move SSH grant exceeds the authorized_keys line limit"
    );
    Ok(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_key() -> String {
        format!("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI{}", "A".repeat(43))
    }

    #[test]
    fn accepts_one_plain_ed25519_public_key_and_drops_the_comment() {
        let key = synthetic_key();
        assert_eq!(
            ed25519(&format!("{key} operator comment\r\n")).unwrap(),
            key
        );
        for invalid in [
            format!("restrict {key}"),
            format!("{key}\n{key}"),
            format!("{key}\n\n"),
            "-----BEGIN OPENSSH PRIVATE KEY-----".into(),
            "ssh-ed25519 AAAA".into(),
            key.replace("AAAAIA", "AAAAIQ"),
        ] {
            assert!(ed25519(&invalid).is_err());
        }
    }

    #[test]
    fn requires_a_regular_public_key_file_with_a_bound() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("login");
        std::fs::write(&key, synthetic_key()).unwrap();
        assert!(read_login_key(&key).is_err());
        let public = dir.path().join("login.pub");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&key, &public).unwrap();
            assert!(read_login_key(&public).is_err());
            std::fs::remove_file(&public).unwrap();
        }
        std::fs::write(&public, format!("{} {}", synthetic_key(), "x".repeat(4096))).unwrap();
        assert!(read_login_key(&public).is_err());
        std::fs::write(&public, synthetic_key()).unwrap();
        assert_eq!(read_login_key(&public).unwrap(), synthetic_key());
    }

    #[test]
    fn shell_arguments_survive_openssh_dequoting() {
        let path = "/srv/checkout with apostrophe ' and \"quote\" \\ literal";
        let key = synthetic_key();
        let line = forced_key(
            ["/opt/a coco", "move-peer", "source", "--repository", path],
            &key,
        )
        .unwrap();
        let command = line
            .strip_prefix("restrict,command=\"")
            .unwrap()
            .strip_suffix(&format!("\" {key}"))
            .unwrap()
            .replace("\\\"", "\"");
        assert_eq!(
            shlex::split(&command).unwrap(),
            ["/opt/a coco", "move-peer", "source", "--repository", path]
        );
        assert!(forced_key(["/repo\nsecond"], &key).is_err());
        assert!(forced_key([&" ".repeat(8192)[..]], &key).is_err());
    }
}
