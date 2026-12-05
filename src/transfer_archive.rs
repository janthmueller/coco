//! Bounded local snapshot framing. The target must know the seal independently.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::domain::WorktreeMode;
use crate::domain::workspace_transfer::{
    ArchivedConversation, MAX_MOVE_ROLLOUT_BYTES, SnapshotDigest, TransferIdentity,
};
use crate::transfer_files::{self, FileLayout, WorkingLimits};

pub(crate) mod repository;

pub(crate) const FORMAT: &[u8] = b"COCO_LOCAL_SOURCE\x02";
const PREPARED_FORMAT: &[u8] = b"COCO_LOCAL_SOURCE\x03";
pub(crate) const MAX_ARCHIVE: u64 = 512 * 1024 * 1024;
pub(crate) const MAX_PACK: usize = 128 * 1024 * 1024;
const MAX_INDEX: usize = 16 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Header {
    pub(crate) identity: TransferIdentity,
    pub(crate) stop_id: Uuid,
    pub(crate) head: String,
    pub(crate) worktree_mode: WorktreeMode,
    pub(crate) branch: Option<String>,
    pub(crate) conversation: Option<ArchivedConversation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) prepared_cwd: Option<std::path::PathBuf>,
}

impl Header {
    pub(crate) fn format(&self) -> &'static [u8] {
        if self.conversation.is_some() {
            FORMAT
        } else {
            PREPARED_FORMAT
        }
    }

    pub(crate) fn source_cwd(&self) -> Option<&Path> {
        match (&self.conversation, self.prepared_cwd.as_deref()) {
            (Some(native), None) => Some(&native.source_cwd),
            (None, Some(path)) => Some(path),
            _ => None,
        }
    }

    pub(crate) fn thread_id(&self) -> Option<&str> {
        self.conversation.as_ref().map(|native| native.id.as_str())
    }
}

pub(crate) struct Archive<'a> {
    pub(crate) header: Header,
    pub(crate) pack: &'a [u8],
    pub(crate) index: &'a [u8],
    pub(crate) rollout: &'a [u8],
    pub(crate) files: BTreeMap<&'a str, Option<FileBytes<'a>>>,
}

pub(crate) struct FileBytes<'a> {
    pub(crate) bytes: &'a [u8],
    pub(crate) executable: bool,
}

pub(crate) fn read_incoming(path: &Path, digest: SnapshotDigest) -> anyhow::Result<Vec<u8>> {
    let file = crate::transfer_files::open(path)?;
    let metadata = file.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        ensure!(
            metadata.permissions().mode() & 0o777 == 0o600,
            "incoming snapshot must be private"
        );
    }
    ensure!(
        metadata.len() <= MAX_ARCHIVE,
        "incoming snapshot is too large"
    );
    let bytes = transfer_files::read_sized(file, metadata.len())
        .context("could not read the exact incoming snapshot")?;
    let actual: SnapshotDigest = Sha256::digest(&bytes).into();
    ensure!(
        actual == digest,
        "incoming snapshot does not match the expected seal"
    );
    Ok(bytes)
}

impl<'a> Archive<'a> {
    pub(crate) fn parse(bytes: &'a [u8]) -> anyhow::Result<Self> {
        ensure!(bytes.len() as u64 <= MAX_ARCHIVE, "snapshot is too large");
        let (mut reader, has_history) = if let Some(body) = bytes.strip_prefix(FORMAT) {
            (Reader(body), true)
        } else if let Some(body) = bytes.strip_prefix(PREPARED_FORMAT) {
            (Reader(body), false)
        } else {
            anyhow::bail!("unsupported snapshot format");
        };
        let header: Header = serde_json::from_slice(reader.part(64 * 1024)?)
            .map_err(|_| anyhow::anyhow!("invalid snapshot header"))?;
        validate_header(&header)?;
        ensure!(
            header.conversation.is_some() == has_history,
            "conversation does not match snapshot format"
        );
        let pack = reader.part(MAX_PACK)?;
        ensure!(
            pack.starts_with(b"PACK"),
            "snapshot does not contain a Git pack"
        );
        let index = reader.part(MAX_INDEX)?;
        let rollout = reader.part(MAX_MOVE_ROLLOUT_BYTES as usize)?;
        ensure!(
            rollout.is_empty() != has_history,
            "rollout does not match snapshot conversation"
        );
        let files = reader.files(FileLayout::Strict, WorkingLimits::MOVE)?;
        ensure!(reader.0.is_empty(), "snapshot has trailing bytes");
        Ok(Self {
            header,
            pack,
            index,
            rollout,
            files,
        })
    }
}

fn validate_header(header: &Header) -> anyhow::Result<()> {
    let identity = &header.identity;
    let uuid = |value: &str| {
        Uuid::parse_str(value).is_ok_and(|id| !id.is_nil() && id.to_string() == value)
    };
    ensure!(
        !identity.id.is_nil()
            && !header.stop_id.is_nil()
            && !identity.source.coordinator.is_nil()
            && !identity.target.coordinator.is_nil()
            && identity.source.coordinator != identity.target.coordinator
            && uuid(&identity.source.workspace)
            && uuid(&identity.target.workspace),
        "invalid transfer identity",
    );
    ensure!(
        header.source_cwd().is_some_and(Path::is_absolute),
        "invalid source worktree binding"
    );
    ensure!(
        identity
            .target_repository
            .as_ref()
            .is_none_or(|repo| repo.is_valid()),
        "invalid target repository binding"
    );
    let Some(native) = &header.conversation else {
        return Ok(());
    };
    let relative = native
        .relative_path
        .to_str()
        .context("invalid rollout location")?;
    check_relative(relative)?;
    ensure!(
        uuid(&native.id)
            && native
                .relative_path
                .file_name()
                .and_then(|segment| segment.to_str())
                .is_some_and(|name| {
                    name.starts_with("rollout-") && name.ends_with(&format!("-{}.jsonl", native.id))
                }),
        "invalid native rollout binding",
    );
    Ok(())
}

fn check_relative(path: &str) -> anyhow::Result<()> {
    ensure!(
        path.len() <= 4096
            && !path.contains(['\\', ':', '\0'])
            && path.split('/').count() <= 64
            && path
                .split('/')
                .all(|part| !matches!(part, "" | "." | "..") && !part.eq_ignore_ascii_case(".git")),
        "invalid relative snapshot path",
    );
    Ok(())
}

struct Reader<'a>(&'a [u8]);

#[cfg(test)]
mod tests;

impl<'a> Reader<'a> {
    fn take(&mut self, size: usize) -> anyhow::Result<&'a [u8]> {
        let (part, rest) = self
            .0
            .split_at_checked(size)
            .context("truncated snapshot")?;
        self.0 = rest;
        Ok(part)
    }

    fn integer(&mut self, bound: usize) -> anyhow::Result<usize> {
        let value = u64::from_be_bytes(self.take(8)?.try_into()?);
        ensure!(value <= bound as u64, "snapshot field exceeds its limit");
        Ok(usize::try_from(value)?)
    }

    fn part(&mut self, bound: usize) -> anyhow::Result<&'a [u8]> {
        let size = self.integer(bound)?;
        self.take(size)
    }

    fn files(
        &mut self,
        layout: FileLayout,
        limits: WorkingLimits,
    ) -> anyhow::Result<BTreeMap<&'a str, Option<FileBytes<'a>>>> {
        let mut files = BTreeMap::<_, Option<FileBytes<'_>>>::new();
        let mut remaining = limits.total;
        let mut last: Option<&str> = None;
        for _ in 0..self.integer(4096)? {
            let path =
                std::str::from_utf8(self.part(4096)?).context("invalid snapshot path encoding")?;
            check_relative(path)?;
            ensure!(
                last.is_none_or(|previous| previous < path),
                "unordered or duplicate working file"
            );
            last = Some(path);
            let mode = self.take(1)?[0];
            let file = match mode {
                0 => None,
                1 | 2 => {
                    let bytes = self.part(remaining.min(limits.per_file))?;
                    remaining -= bytes.len();
                    Some(FileBytes {
                        bytes,
                        executable: mode == 2,
                    })
                }
                _ => anyhow::bail!("invalid snapshot file mode"),
            };
            // Only physically present files may conflict during import.
            // An absent indexed path can name a directory or sit under a
            // replacement file without writing anything to that path.
            for (slash, _) in path.match_indices('/') {
                ensure!(
                    !files.get(&path[..slash]).is_some_and(|parent| {
                        layout == FileLayout::Strict || (parent.is_some() && file.is_some())
                    }),
                    "conflicting snapshot paths"
                );
            }
            files.insert(path, file);
        }
        Ok(files)
    }
}
