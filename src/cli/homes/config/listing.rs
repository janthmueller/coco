//! Display the two sources without resolving conflicting destinations.

use serde::Serialize;

use super::{Config, SshHome};

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Source {
    Manual,
    Saved,
    Both,
}

#[derive(Serialize)]
pub(in crate::cli::homes) struct HomeEntry {
    pub(in crate::cli::homes) name: String,
    #[serde(flatten)]
    pub(in crate::cli::homes) address: SshHome,
    source: Source,
    conflict: bool,
}

impl HomeEntry {
    pub(in crate::cli::homes) fn source_label(&self) -> &'static str {
        match (self.source, self.conflict) {
            (Source::Both, _) => "Manual + saved",
            (Source::Manual, false) => "Manual",
            (Source::Saved, false) => "Saved",
            (Source::Manual, true) => "Manual (conflict)",
            (Source::Saved, true) => "Saved (conflict)",
        }
    }
}

pub(super) fn entries(manual: Config, mut managed: Config) -> Vec<HomeEntry> {
    let mut entries = Vec::new();
    for (name, address) in manual.homes {
        let source = match managed.homes.remove(&name) {
            Some(saved) if saved == address => Source::Both,
            Some(saved) => {
                entries.push(HomeEntry {
                    name: name.clone(),
                    address,
                    source: Source::Manual,
                    conflict: true,
                });
                entries.push(HomeEntry {
                    name,
                    address: saved,
                    source: Source::Saved,
                    conflict: true,
                });
                continue;
            }
            None => Source::Manual,
        };
        entries.push(HomeEntry {
            name,
            address,
            source,
            conflict: false,
        });
    }
    entries.extend(managed.homes.into_iter().map(|(name, address)| HomeEntry {
        name,
        address,
        source: Source::Saved,
        conflict: false,
    }));
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    entries
}
