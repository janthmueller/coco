//! Opt-in preview with no native implicit executor selection. Never edits a
//! Codex configuration file or silently enables placement.

use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::codex::CodexClient;
use crate::daemon::worker_agent::contract::CodexVersion;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeEnvironments {
    default: String,
    include_local: bool,
}

pub(in crate::daemon) fn enabled(codex_home: Option<&Path>) -> Result<bool> {
    let enabled = match std::env::var("COCO_EXPERIMENTAL_REMOTE_WORKERS") {
        Err(std::env::VarError::NotPresent) => false,
        Ok(value) if value == "0" => false,
        Ok(value) if value == "1" => true,
        _ => anyhow::bail!("COCO_EXPERIMENTAL_REMOTE_WORKERS must be 0 or 1"),
    };
    if !enabled {
        return Ok(false);
    }
    ensure!(
        !std::env::vars_os()
            .any(|(name, _)| name.to_string_lossy().starts_with("CODEX_EXEC_SERVER_")),
        "native executor environment overrides are incompatible with experimental remote placement"
    );
    validate(codex_home.context("remote placement requires an explicit Codex home")?)?;
    Ok(true)
}

pub(in crate::daemon) async fn confirm_version(client: &CodexClient, enabled: bool) -> Result<()> {
    if enabled && CodexVersion::from_release(client.server_version()).is_none() {
        let _ = client.close().await;
        anyhow::bail!(
            "experimental remote placement requires Codex {}",
            CodexVersion::SUPPORTED
        );
    }
    Ok(())
}

fn validate(home: &Path) -> Result<()> {
    const HINT: &str = "experimental remote placement requires environments.toml with only default = \"none\" and include_local = true";
    let path = home.join("environments.toml");
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .context(HINT)?;
    ensure!(file.metadata()?.is_file(), "{HINT}");
    let mut bytes = String::new();
    file.take(4097).read_to_string(&mut bytes)?;
    ensure!(bytes.len() <= 4096, "{HINT}");
    let config: NativeEnvironments = toml::from_str(&bytes).map_err(|_| anyhow::anyhow!(HINT))?;
    ensure!(config.default == "none" && config.include_local, "{HINT}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_an_explicit_local_executor_and_no_global_default() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("environments.toml");
        assert!(validate(home.path()).is_err());
        for content in [
            "default='local'\ninclude_local=true",
            "default='none'",
            "default='none'\ninclude_local=false",
            "default='none'\ninclude_local=true\nenvironments=[]",
        ] {
            std::fs::write(&path, content).unwrap();
            assert!(validate(home.path()).is_err());
        }
        std::fs::write(path, "default='none'\ninclude_local=true").unwrap();
        validate(home.path()).unwrap();
    }
}
