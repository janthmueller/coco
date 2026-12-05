use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::Path;

/// A short repo name normally suffices. Several workspaces in the same
/// checkout don't count as several repos.
pub(super) struct Locations<'a>(HashMap<(&'a str, &'a OsStr), HashSet<&'a Path>>);

impl<'a> Locations<'a> {
    pub(super) fn new(entries: impl IntoIterator<Item = (&'a str, &'a Path)>) -> Self {
        let mut names = HashMap::<_, HashSet<_>>::new();
        for (home, path) in entries {
            names
                .entry((home, basename(path)))
                .or_default()
                .insert(path);
        }
        Self(names)
    }

    pub(super) fn workspace_hint(&self, home: &str, repo: &Path) -> String {
        if self.collides(home, repo) {
            format!("{} · {home}", repo.display())
        } else {
            format!("{} · {home}", basename(repo).to_string_lossy())
        }
    }

    pub(super) fn repo_hint(&self, home: &str, repo: &Path) -> String {
        if self.collides(home, repo) {
            format!("{} · {home}", repo.display())
        } else {
            home.to_owned()
        }
    }

    fn collides(&self, home: &str, repo: &Path) -> bool {
        self.0
            .get(&(home, basename(repo)))
            .is_some_and(|paths| paths.len() > 1)
    }
}

fn basename(path: &Path) -> &OsStr {
    path.file_name().unwrap_or(path.as_os_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_home_distinguishes_same_names_across_homes_and_paths_distinguish_within_one() {
        let project = Path::new("/projects/api");
        let clone = Path::new("/other/api");
        let ordinary = Locations::new([("lab", project), ("lab", project), ("desktop", clone)]);
        assert_eq!(ordinary.workspace_hint("lab", project), "api · lab");
        assert_eq!(ordinary.workspace_hint("desktop", clone), "api · desktop");
        assert_eq!(ordinary.repo_hint("desktop", clone), "desktop");

        let duplicate = Locations::new([("lab", project), ("lab", clone), ("desktop", clone)]);
        assert_eq!(
            duplicate.workspace_hint("lab", project),
            "/projects/api · lab"
        );
        assert_eq!(duplicate.repo_hint("lab", clone), "/other/api · lab");
        assert_eq!(duplicate.workspace_hint("desktop", clone), "api · desktop");
    }
}
