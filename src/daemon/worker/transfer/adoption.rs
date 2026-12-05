//! Publish only the accepted rollout after a verified source grant. Keep
//! the mapped workspace held until the live native binding is checked.

use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

use super::{NATIVE_VERSION, blocked, history::require_seal, request, validate_rollout};
use crate::coordinator::WorkerRuntime as _;
use crate::daemon::worker::{CodexWorker, WorkerError};
use crate::domain::workspace_transfer::ArchivedConversation;

type Result<T> = std::result::Result<T, WorkerError>;

impl CodexWorker {
    pub(in crate::daemon::worker) async fn check_native_handoff(
        &self,
        home: &Path,
        cwd: &Path,
        history: &ArchivedConversation,
        rollout: &[u8],
        allow_adoption: bool,
    ) -> Result<()> {
        if self.client.server_version() != Some(NATIVE_VERSION) {
            return Err(blocked(
                "mapped history requires the verified Codex version",
            ));
        }
        let provider = validate_rollout(rollout, &history.id, &history.source_cwd)?;
        self.check_adoption_config(cwd, &provider).await?;
        let path = sessions(home)?.join(&history.relative_path);
        let present = entry_exists(&path)?;
        if (!allow_adoption && present)
            || (!present
                && (self.locate_thread(&history.id).await?.is_some()
                    || self.read_native_thread_loaded(&history.id).await?))
        {
            return Err(blocked(
                "the native thread ID or rollout is already present at the target",
            ));
        }
        Ok(())
    }

    pub(in crate::daemon::worker) async fn adopt_native_handoff(
        &self,
        home: &Path,
        cwd: &Path,
        history: &ArchivedConversation,
        rollout: &[u8],
    ) -> Result<()> {
        self.check_native_handoff(home, cwd, history, rollout, true)
            .await?;
        let (path, was_present) = install_rollout(home, &history.relative_path, rollout)?;
        let native = self.read_adoption_thread(history, &path).await?;
        let reported_cwd = native["cwd"].as_str().map(Path::new);
        if reported_cwd != Some(cwd) {
            if reported_cwd != Some(history.source_cwd.as_path())
                || native["status"]["type"] != "notLoaded"
            {
                return Err(blocked("native adoption did not find the held source copy"));
            }
            if was_present {
                // A recovered pre-resume install can proceed only from the
                // untouched source bytes, never by replacing a live file.
                let saved = crate::transfer_files::read(
                    &sessions(home)?,
                    &history.relative_path,
                    rollout.len(),
                )
                .map_err(WorkerError::runtime)?
                .ok_or_else(|| blocked("installed rollout disappeared"))?;
                if saved.bytes != rollout {
                    return Err(blocked(
                        "pre-resume rollout no longer matches the granted copy",
                    ));
                }
            }
            let provider = validate_rollout(rollout, &history.id, &history.source_cwd)?;
            let resumed = self.resume_import(history, cwd, &provider).await?;
            check_binding(&resumed, history, &path)?;
            check_cwd(&resumed, cwd)?;
        }
        let rollout_bytes = rollout.len() as u64;
        self.verify_adoption_history(history, &path, cwd, rollout_bytes)
            .await?;
        if let Some(name) = &history.name {
            request(
                &self.client,
                "thread/name/set",
                json!({"threadId":history.id,"name":name}),
            )
            .await?;
        }
        self.unsubscribe_thread(&history.id).await?;
        let after = self
            .verify_adoption_history(history, &path, cwd, rollout_bytes)
            .await?;
        if after["name"].as_str() != history.name.as_deref() {
            return Err(blocked(
                "live native title did not match the granted conversation",
            ));
        }
        Ok(())
    }

    async fn verify_adoption_history(
        &self,
        history: &ArchivedConversation,
        path: &Path,
        cwd: &Path,
        rollout_bytes: u64,
    ) -> Result<Value> {
        check_cwd(&self.read_adoption_thread(history, path).await?, cwd)?;
        require_seal(&self.client, history, rollout_bytes).await?;
        let after = self.read_adoption_thread(history, path).await?;
        check_cwd(&after, cwd)?;
        Ok(after)
    }

    async fn check_adoption_config(&self, cwd: &Path, provider: &str) -> Result<()> {
        let config = request(
            &self.client,
            "config/read",
            json!({"cwd":cwd,"includeLayers":false}),
        )
        .await?;
        let effective = config["config"].as_object().ok_or_else(|| {
            blocked("could not inspect the target's effective Codex configuration")
        })?;
        let configured = effective
            .get("model_provider")
            .and_then(Value::as_str)
            .unwrap_or("openai");
        if configured != provider || !self.read_control_mcp_servers(cwd).await?.is_empty() {
            return Err(blocked(
                "handoff requires the recorded provider and no target MCP recipes",
            ));
        }
        Ok(())
    }

    async fn read_adoption_thread(
        &self,
        history: &ArchivedConversation,
        path: &Path,
    ) -> Result<Value> {
        let mut response = request(
            &self.client,
            "thread/read",
            json!({"threadId":history.id,"includeTurns":false}),
        )
        .await?;
        let native = response["thread"].take();
        check_binding(&native, history, path)?;
        Ok(native)
    }

    async fn resume_import(
        &self,
        history: &ArchivedConversation,
        cwd: &Path,
        provider: &str,
    ) -> Result<Value> {
        let mut response = request(
            &self.client,
            "thread/resume",
            json!({
                "threadId": history.id,
                "excludeTurns": true,
                "cwd": cwd,
                "runtimeWorkspaceRoots": [cwd],
                "modelProvider": provider,
                "config": {"features": {"hooks": false, "goals": false}},
            }),
        )
        .await?;
        if response["cwd"].as_str().map(Path::new) != Some(cwd) {
            return Err(blocked(
                "native adoption resumed outside the mapped workspace",
            ));
        }
        Ok(response["thread"].take())
    }
}

fn check_cwd(native: &Value, cwd: &Path) -> Result<()> {
    if native["cwd"].as_str().map(Path::new) != Some(cwd) {
        return Err(blocked(
            "live native cwd differs from the granted conversation",
        ));
    }
    Ok(())
}

fn check_binding(native: &Value, history: &ArchivedConversation, path: &Path) -> Result<()> {
    if native["id"] != history.id
        || native["path"].as_str().map(Path::new) != Some(path)
        || !matches!(
            native["status"]["type"].as_str(),
            Some("idle" | "notLoaded")
        )
    {
        return Err(blocked("native target has a conflicting or active binding"));
    }
    Ok(())
}

fn sessions(home: &Path) -> Result<PathBuf> {
    Ok(home
        .canonicalize()
        .map_err(WorkerError::runtime)?
        .join("sessions"))
}

fn entry_exists(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(WorkerError::runtime(error)),
    }
}

fn install_rollout(home: &Path, relative: &Path, rollout: &[u8]) -> Result<(PathBuf, bool)> {
    let root = sessions(home)?;
    if !relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(blocked("invalid native rollout destination"));
    }
    let dest = root.join(relative);
    let parent = dest
        .parent()
        .ok_or_else(|| blocked("native rollout destination has no parent"))?;
    prepare_private_parents(&root, parent).map_err(WorkerError::runtime)?;
    if let Some(saved) = crate::transfer_files::read(&root, relative, 64 * 1024 * 1024)
        .map_err(WorkerError::runtime)?
    {
        if !saved.bytes.starts_with(rollout) {
            return Err(blocked("refusing to replace an unrelated native rollout"));
        }
        return Ok((dest, true));
    }
    let mut copy = tempfile::NamedTempFile::new_in(parent).map_err(WorkerError::runtime)?;
    copy.write_all(rollout).map_err(WorkerError::runtime)?;
    copy.as_file().sync_all().map_err(WorkerError::runtime)?;
    copy.persist_noclobber(&dest)
        .map_err(|error| WorkerError::runtime(error.error))?;
    File::open(parent)
        .and_then(|dir| dir.sync_all())
        .map_err(WorkerError::runtime)?;
    Ok((dest, false))
}

fn prepare_private_parents(root: &Path, parent: &Path) -> io::Result<()> {
    use std::fs::DirBuilder;
    #[cfg(unix)]
    use std::os::unix::fs::DirBuilderExt as _;
    let mut create = DirBuilder::new();
    #[cfg(unix)]
    create.mode(0o700);
    let mut current = root.to_owned();
    for segment in std::iter::once(None).chain(
        parent
            .strip_prefix(root)
            .map_err(io::Error::other)?
            .components()
            .map(Some),
    ) {
        if let Some(segment) = segment {
            current.push(segment.as_os_str());
        }
        match create.create(&current) {
            Ok(()) => File::open(current.parent().expect("canonical root"))?.sync_all()?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error),
        }
        if !fs::symlink_metadata(&current)?.is_dir() {
            return Err(io::Error::other("native sessions path redirects"));
        }
    }
    Ok(())
}
