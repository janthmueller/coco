use std::env;
use std::path::Path;
use std::path::PathBuf;

use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CocoPaths {
    pub data_dir: PathBuf,
    pub database_path: PathBuf,
    pub socket_path: PathBuf,
    pub codex_endpoint_path: PathBuf,
    pub codex_token_path: PathBuf,
    pub worktrees_dir: PathBuf,
    pub codex_home: PathBuf,
    pub hooks_path: PathBuf,
    pub workers_path: PathBuf,
}

#[derive(Debug, Error)]
pub enum PathError {
    #[error("HOME is not set and a required CoCo or Codex path has no explicit override")]
    MissingHome,
}

impl CocoPaths {
    pub fn from_env() -> Result<Self, PathError> {
        Self::resolve(|name| env::var_os(name).map(PathBuf::from))
    }

    fn resolve(mut get: impl FnMut(&str) -> Option<PathBuf>) -> Result<Self, PathError> {
        let data_dir = match get("COCO_DATA_DIR") {
            Some(path) => path,
            None => match get("XDG_DATA_HOME") {
                Some(path) => path.join("coco"),
                None => get("HOME")
                    .ok_or(PathError::MissingHome)?
                    .join(".local")
                    .join("share")
                    .join("coco"),
            },
        };
        let runtime_dir = get("XDG_RUNTIME_DIR")
            .map(|path| path.join("coco"))
            .unwrap_or_else(|| data_dir.clone());
        let codex_home = match get("CODEX_HOME") {
            Some(path) => path,
            None => get("HOME").ok_or(PathError::MissingHome)?.join(".codex"),
        };
        let config_dir = get("XDG_CONFIG_HOME")
            .map(|path| path.join("coco"))
            .or_else(|| get("HOME").map(|path| path.join(".config/coco")))
            .unwrap_or_else(|| data_dir.clone());
        let hooks_path = get("COCO_HOOKS_PATH").unwrap_or_else(|| config_dir.join("hooks.json"));
        let workers_path =
            get("COCO_WORKERS_PATH").unwrap_or_else(|| config_dir.join("workers.toml"));

        Ok(Self {
            database_path: get("COCO_DATABASE_PATH").unwrap_or_else(|| data_dir.join("coco.db")),
            socket_path: get("COCO_SOCKET_PATH").unwrap_or_else(|| runtime_dir.join("cocod.sock")),
            codex_endpoint_path: get("COCO_CODEX_ENDPOINT_PATH")
                .unwrap_or_else(|| runtime_dir.join("codex-app-server.json")),
            codex_token_path: get("COCO_CODEX_TOKEN_PATH")
                .unwrap_or_else(|| runtime_dir.join("codex-app-server.token")),
            worktrees_dir: get("COCO_WORKTREES_DIR").unwrap_or_else(|| data_dir.join("worktrees")),
            codex_home,
            hooks_path,
            workers_path,
            data_dir,
        })
    }
}

/// Resolve the executable actually selected by this process without launching
/// it. Canonicalization also makes profile symlinks comparable to live binaries.
pub(crate) fn resolve_executable(program: &Path) -> Option<PathBuf> {
    if program.components().count() > 1 || program.is_absolute() {
        return executable_file(program);
    }
    env::split_paths(&env::var_os("PATH")?)
        .find_map(|directory| executable_file(&directory.join(program)))
}

fn executable_file(path: &Path) -> Option<PathBuf> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    std::fs::canonicalize(path).ok()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::ffi::OsString;

    use super::*;

    #[test]
    fn resolves_xdg_defaults_and_independent_overrides() {
        let values = HashMap::from([
            ("HOME", "/home/test"),
            ("XDG_DATA_HOME", "/data"),
            ("XDG_RUNTIME_DIR", "/run/user/7"),
            ("COCO_DATABASE_PATH", "/private/state.db"),
        ]);
        let paths = CocoPaths::resolve(|name| {
            values
                .get(name)
                .map(|value| PathBuf::from(OsString::from(value)))
        })
        .unwrap();

        assert_eq!(paths.data_dir, PathBuf::from("/data/coco"));
        assert_eq!(paths.database_path, PathBuf::from("/private/state.db"));
        assert_eq!(
            paths.socket_path,
            PathBuf::from("/run/user/7/coco/cocod.sock")
        );
        assert_eq!(
            paths.codex_endpoint_path,
            PathBuf::from("/run/user/7/coco/codex-app-server.json")
        );
        assert_eq!(
            paths.codex_token_path,
            PathBuf::from("/run/user/7/coco/codex-app-server.token")
        );
        assert_eq!(paths.worktrees_dir, PathBuf::from("/data/coco/worktrees"));
        assert_eq!(paths.codex_home, PathBuf::from("/home/test/.codex"));
        assert_eq!(
            paths.hooks_path,
            PathBuf::from("/home/test/.config/coco/hooks.json")
        );
    }

    #[test]
    fn falls_back_to_home() {
        let paths = CocoPaths::resolve(|name| match name {
            "HOME" => Some(PathBuf::from("/home/test")),
            _ => None,
        })
        .unwrap();

        assert_eq!(
            paths.data_dir,
            PathBuf::from("/home/test/.local/share/coco")
        );
        assert_eq!(
            paths.socket_path,
            PathBuf::from("/home/test/.local/share/coco/cocod.sock")
        );
        assert_eq!(
            paths.codex_endpoint_path,
            PathBuf::from("/home/test/.local/share/coco/codex-app-server.json")
        );
        assert_eq!(
            paths.codex_token_path,
            PathBuf::from("/home/test/.local/share/coco/codex-app-server.token")
        );
        assert_eq!(paths.codex_home, PathBuf::from("/home/test/.codex"));
        assert_eq!(
            paths.hooks_path,
            PathBuf::from("/home/test/.config/coco/hooks.json")
        );
    }

    #[test]
    fn explicit_data_and_codex_homes_do_not_require_home() {
        let paths = CocoPaths::resolve(|name| match name {
            "COCO_DATA_DIR" => Some(PathBuf::from("/state/coco")),
            "CODEX_HOME" => Some(PathBuf::from("/state/codex")),
            _ => None,
        })
        .unwrap();

        assert_eq!(paths.data_dir, PathBuf::from("/state/coco"));
        assert_eq!(paths.codex_home, PathBuf::from("/state/codex"));
        assert_eq!(paths.hooks_path, PathBuf::from("/state/coco/hooks.json"));
        assert_eq!(
            paths.workers_path,
            PathBuf::from("/state/coco/workers.toml")
        );
    }

    #[test]
    fn workers_config_respects_xdg_and_its_own_override() {
        let resolve = |overridden| {
            CocoPaths::resolve(|name| match name {
                "HOME" => Some(PathBuf::from("/home/test")),
                "XDG_CONFIG_HOME" => Some(PathBuf::from("/config")),
                "COCO_WORKERS_PATH" if overridden => Some(PathBuf::from("/state/workers.toml")),
                "COCO_HOOKS_PATH" => Some(PathBuf::from("/other/hooks.json")),
                _ => None,
            })
            .unwrap()
        };
        assert_eq!(
            resolve(false).workers_path,
            PathBuf::from("/config/coco/workers.toml")
        );
        assert_eq!(
            resolve(true).workers_path,
            PathBuf::from("/state/workers.toml")
        );
        assert_eq!(resolve(true).hooks_path, PathBuf::from("/other/hooks.json"));
    }
}
