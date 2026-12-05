//! Client-owned entries, independent of the operator's configuration.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

use super::{
    Config, HomeEntry, MAX_CONFIG_BYTES, MoveLink, SshHome, listing, read, validate_remote_name,
};

pub(in crate::cli::homes) struct HomeRegistry {
    manual: PathBuf,
    managed: PathBuf,
    manual_optional: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::cli::homes) enum HomeRemoval {
    Removed,
    RemovedWithManualEntry,
    ManualOnly,
    Unknown,
}

impl HomeRegistry {
    pub(in crate::cli::homes) fn from_env() -> Option<Self> {
        if let Some(path) = env::var_os("COCO_HOMES_PATH") {
            return Some(Self::new(path.into(), false));
        }
        let directory = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
        Some(Self::new(directory.join("coco/homes.toml"), true))
    }

    fn new(manual: PathBuf, manual_optional: bool) -> Self {
        let managed = suffix(&manual, ".managed");
        Self {
            manual,
            managed,
            manual_optional,
        }
    }

    pub(in crate::cli::homes) fn load(&self) -> Result<Config> {
        self.merge(&read(&self.managed, true, true)?)
    }

    pub(in crate::cli::homes) fn list(&self) -> Result<Vec<HomeEntry>> {
        let manual = read(&self.manual, self.manual_optional, false)?;
        let managed = read(&self.managed, true, true)?;
        Ok(listing::entries(manual, managed))
    }

    fn merge(&self, managed: &Config) -> Result<Config> {
        let mut manual = read(&self.manual, self.manual_optional, false)?;
        for (name, address) in &managed.homes {
            if manual
                .may_add(name, address)
                .context("could not combine manual and saved homes")?
            {
                manual.homes.insert(name.clone(), address.clone());
            }
        }
        Ok(manual)
    }

    pub(in crate::cli::homes) fn insert(&self, name: String, address: SshHome) -> Result<bool> {
        fs::create_dir_all(self.parent())
            .context("could not create the client home configuration directory")?;
        let _lock = self.lock()?;
        let mut managed = read(&self.managed, true, true)?;
        if !self.merge(&managed)?.may_add(&name, &address)? {
            return Ok(false);
        }
        self.require_distinct_files()?;
        managed.homes.insert(name, address);
        self.publish(&managed.homes)?;
        Ok(true)
    }

    pub(in crate::cli::homes) fn save_move_link(
        &self,
        name: &str,
        expected: &SshHome,
        link: &MoveLink,
    ) -> Result<bool> {
        let desired = expected.with_move_link(name, link)?;
        // A manual entry may already contain the exact link. It can be
        // verified but is never edited or shadowed by a saved entry.
        if self.load()?.destination(name)?.address == desired {
            return Ok(false);
        }
        self.require_saved_home(name)?;
        let _lock = self.lock()?;
        let mut managed = read(&self.managed, true, true)?;
        self.require_saved_home(name)?;
        let current = self.merge(&managed)?.destination(name)?.address;
        if current == desired {
            return Ok(false);
        }
        ensure!(
            current == *expected && managed.homes.contains_key(name),
            "saved home '{name}' changed; run the Move setup again"
        );
        self.require_distinct_files()?;
        managed.homes.insert(name.to_owned(), desired);
        self.publish(&managed.homes)?;
        Ok(true)
    }

    fn require_saved_home(&self, name: &str) -> Result<()> {
        ensure!(
            !self.has_manual_entry(name)?,
            "home '{name}' is configured manually; add the previewed settings to its existing entry in {}",
            self.manual.display()
        );
        Ok(())
    }

    pub(in crate::cli::homes) fn remove(&self, name: &str) -> Result<HomeRemoval> {
        validate_remote_name(name)?;
        let initial = read(&self.managed, true, true)?;
        let Some(expected) = initial.homes.get(name) else {
            return self.missing(name);
        };
        let _lock = self.lock()?;
        let mut managed = read(&self.managed, true, true)?;
        let Some(current) = managed.homes.remove(name) else {
            return self.missing(name);
        };
        ensure!(
            current == *expected,
            "saved home '{name}' changed; check the entry and retry"
        );
        self.require_distinct_files()?;
        // Do not merge: removal can resolve a conflict between these files.
        let manual = self.has_manual_entry(name)?;
        self.publish(&managed.homes)?;
        Ok(if manual {
            HomeRemoval::RemovedWithManualEntry
        } else {
            HomeRemoval::Removed
        })
    }

    fn missing(&self, name: &str) -> Result<HomeRemoval> {
        Ok(if self.has_manual_entry(name)? {
            HomeRemoval::ManualOnly
        } else {
            HomeRemoval::Unknown
        })
    }

    fn has_manual_entry(&self, name: &str) -> Result<bool> {
        Ok(read(&self.manual, self.manual_optional, false)?
            .homes
            .contains_key(name))
    }

    fn require_distinct_files(&self) -> Result<()> {
        if let (Ok(manual), Ok(managed)) = (self.manual.canonicalize(), self.managed.canonicalize())
        {
            ensure!(
                manual != managed,
                "manual and managed home configuration must be distinct files"
            );
        }
        Ok(())
    }

    fn parent(&self) -> &Path {
        self.managed
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
    }

    fn lock(&self) -> Result<File> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let lock = options
            .open(suffix(&self.managed, ".lock"))
            .context("could not open the client home configuration lock")?;
        ensure!(
            lock.metadata()?.is_file(),
            "home configuration lock must be a regular file"
        );
        lock.try_lock()
            .context("client home configuration is being changed; retry shortly")?;
        Ok(lock)
    }

    fn publish(&self, homes: &BTreeMap<String, SshHome>) -> Result<()> {
        let parent = self.parent();
        let text = toml::to_string(&BTreeMap::from([("homes", homes)]))?;
        ensure!(
            text.len() as u64 <= MAX_CONFIG_BYTES,
            "saved home configuration exceeds 64 KiB"
        );
        let mut temp = tempfile::NamedTempFile::new_in(parent)
            .context("could not create temporary home configuration")?;
        temp.write_all(text.as_bytes())?;
        temp.as_file().sync_all()?;
        temp.persist(&self.managed)
            .context("could not save the client home configuration")?;
        #[cfg(unix)]
        File::open(parent)?.sync_all()?;
        Ok(())
    }
}

fn suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut target = path.as_os_str().to_os_string();
    target.push(suffix);
    target.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::homes::config::MoveRoute;

    fn address(ssh: &str) -> SshHome {
        SshHome {
            ssh: ssh.into(),
            coco: None,
            move_ssh: None,
            move_routes: Vec::new(),
            move_source_ssh: None,
            repo_import_ssh: None,
        }
    }

    fn route(alias: &str) -> MoveLink {
        MoveLink::Route(MoveRoute {
            source: "/srv/source".into(),
            target: "/srv/target".into(),
            ssh: alias.into(),
        })
    }

    #[test]
    fn move_setup_updates_only_the_verified_link_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let registry = HomeRegistry::new(dir.path().join("homes.toml"), true);
        let mut initial = address("lab-control");
        initial.coco = Some("/opt/coco".into());
        initial.move_ssh = Some("legacy-route".into());
        initial.repo_import_ssh = Some("import".into());
        registry.insert("lab".into(), initial.clone()).unwrap();
        registry.insert("other".into(), address("other")).unwrap();
        assert!(
            registry
                .save_move_link("lab", &initial, &route("lab-move"))
                .unwrap()
        );
        assert!(
            !registry
                .save_move_link("lab", &initial, &route("lab-move"))
                .unwrap()
        );
        let current = registry.load().unwrap().destination("lab").unwrap().address;
        assert!(current == initial.with_move_link("lab", &route("lab-move")).unwrap());
        assert!(
            registry
                .save_move_link("lab", &current, &route("replacement"))
                .is_err()
        );
        assert!(
            registry
                .save_move_link("lab", &current, &MoveLink::Source("LAB-CONTROL".into()))
                .is_err()
        );
        assert!(
            registry
                .save_move_link("lab", &initial, &MoveLink::Source("source".into()))
                .is_err()
        );
        assert!(
            registry
                .save_move_link("lab", &current, &MoveLink::Source("source".into()))
                .unwrap()
        );
        assert!(
            registry
                .load()
                .unwrap()
                .destination("other")
                .unwrap()
                .address
                == address("other")
        );
    }

    #[test]
    fn move_setup_never_shadows_or_edits_a_manual_home() {
        let dir = tempfile::tempdir().unwrap();
        let registry = HomeRegistry::new(dir.path().join("homes.toml"), true);
        let initial = "[homes.lab]\nssh = 'lab-control'\n";
        fs::write(&registry.manual, initial).unwrap();
        let saved = address("lab-control");
        assert!(
            registry
                .save_move_link("lab", &saved, &route("lab-move"))
                .is_err()
        );
        assert_eq!(fs::read_to_string(&registry.manual).unwrap(), initial);
        assert!(!registry.managed.exists());

        fs::write(
            &registry.manual,
            format!("{initial}move_source_ssh = 'source'\n"),
        )
        .unwrap();
        assert!(
            !registry
                .save_move_link("lab", &saved, &MoveLink::Source("source".into()))
                .unwrap()
        );
        assert!(!registry.managed.exists());
    }

    #[test]
    fn a_new_client_saves_only_a_managed_config_and_does_not_replace_existing_entries() {
        let dir = tempfile::tempdir().unwrap();
        let registry = HomeRegistry::new(dir.path().join("coco/homes.toml"), true);
        assert!(registry.load().unwrap().inventory_homes().is_empty());
        assert!(registry.insert("lab".into(), address("lab-ssh")).unwrap());
        assert!(!registry.manual.exists());
        let saved = fs::read(&registry.managed).unwrap();
        assert!(!registry.insert("lab".into(), address("lab-ssh")).unwrap());
        assert!(registry.insert("lab".into(), address("other-ssh")).is_err());
        assert_eq!(fs::read(&registry.managed).unwrap(), saved);
        assert_eq!(
            registry
                .load()
                .unwrap()
                .destination("lab")
                .unwrap()
                .address
                .ssh,
            "lab-ssh"
        );
    }

    #[test]
    fn refusing_a_concurrent_save_does_not_lose_the_existing_entries() {
        let dir = tempfile::tempdir().unwrap();
        let registry = HomeRegistry::new(dir.path().join("homes.toml"), true);
        assert!(registry.insert("lab".into(), address("lab-ssh")).unwrap());
        let lock = registry.lock().unwrap();
        let error = registry
            .insert("other".into(), address("other-ssh"))
            .unwrap_err();
        assert!(error.to_string().contains("being changed"), "{error}");
        drop(lock);
        assert!(
            registry
                .insert("other".into(), address("other-ssh"))
                .unwrap()
        );
        assert_eq!(registry.load().unwrap().inventory_homes().len(), 2);
        fs::write(&registry.manual, "[homes.lab]\nssh = 'manual-ssh'\n").unwrap();
        assert!(registry.load().is_err());
    }

    #[test]
    fn removing_a_conflicting_saved_home_preserves_the_manual_entry_and_other_homes() {
        let dir = tempfile::tempdir().unwrap();
        let registry = HomeRegistry::new(dir.path().join("homes.toml"), true);
        registry.insert("lab".into(), address("one-host")).unwrap();
        registry
            .insert("other".into(), address("other-host"))
            .unwrap();
        let manual = "[homes.lab]\nssh = 'manual-host'\n";
        fs::write(&registry.manual, manual).unwrap();
        assert!(registry.load().is_err());

        let old = fs::read(&registry.managed).unwrap();
        let lock = registry.lock().unwrap();
        assert!(
            registry
                .remove("lab")
                .unwrap_err()
                .to_string()
                .contains("being changed")
        );
        assert_eq!(fs::read(&registry.managed).unwrap(), old);
        drop(lock);

        assert_eq!(
            registry.remove("lab").unwrap(),
            HomeRemoval::RemovedWithManualEntry
        );
        assert_eq!(registry.remove("lab").unwrap(), HomeRemoval::ManualOnly);
        assert_eq!(fs::read_to_string(&registry.manual).unwrap(), manual);
        let config = registry.load().unwrap();
        assert_eq!(
            config.destination("lab").unwrap().address.ssh,
            "manual-host"
        );
        assert_eq!(
            config.destination("other").unwrap().address.ssh,
            "other-host"
        );
    }

    #[test]
    fn unknown_home_does_not_create_files_and_forgetting_the_last_link_restores_local_only() {
        let dir = tempfile::tempdir().unwrap();
        let registry = HomeRegistry::new(dir.path().join("coco/homes.toml"), true);
        assert_eq!(registry.remove("absent").unwrap(), HomeRemoval::Unknown);
        assert!(registry.remove("local").is_err());
        assert!(!registry.parent().exists());
        assert!(registry.insert("lab".into(), address("lab-ssh")).unwrap());
        assert_eq!(registry.remove("lab").unwrap(), HomeRemoval::Removed);
        assert!(registry.load().unwrap().inventory_homes().is_empty());
        assert_eq!(registry.remove("lab").unwrap(), HomeRemoval::Unknown);
    }

    #[cfg(unix)]
    #[test]
    fn the_managed_file_cannot_alias_a_manual_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let registry = HomeRegistry::new(dir.path().join("homes.toml"), true);
        assert!(registry.insert("lab".into(), address("lab-ssh")).unwrap());
        let saved = fs::read(&registry.managed).unwrap();
        std::os::unix::fs::symlink(&registry.managed, &registry.manual).unwrap();
        let error = registry
            .insert("other".into(), address("other-ssh"))
            .unwrap_err();
        assert!(error.to_string().contains("distinct files"), "{error}");
        let error = registry.remove("lab").unwrap_err();
        assert!(error.to_string().contains("distinct files"), "{error}");
        assert_eq!(fs::read(&registry.managed).unwrap(), saved);
        let separate = HomeRegistry::new(dir.path().join("different.toml"), true);
        std::os::unix::fs::symlink(&registry.managed, &separate.managed).unwrap();
        assert!(separate.load().is_err());
        assert!(
            separate
                .insert("other".into(), address("other-ssh"))
                .is_err()
        );
        assert_eq!(fs::read(&registry.managed).unwrap(), saved);
    }
}
