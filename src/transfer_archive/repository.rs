//! Dedicated repository-import payload. No workspace or conversation state.

use std::collections::BTreeMap;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use super::{FileBytes, Reader};
use crate::transfer_files::{CapturedFile, FileLayout, WorkingLimits};

const MAGIC: &[u8] = b"COCO_REPO_IMPORT\x01";
const MAX_HEADER: usize = 1024 * 1024;
pub(crate) const MAX_PACK: usize = 64 * 1024 * 1024;
const MAX_INDEX: usize = 16 * 1024 * 1024;
pub(crate) const MAX_BYTES: usize = 128 * 1024 * 1024;
pub(crate) const MAX_REFS: usize = 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Carry {
    #[default]
    Committed,
    Tracked,
    Dirty,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Header {
    pub(crate) head: String,
    /// Fully qualified local branch, or None for detached HEAD.
    pub(crate) branch: Option<String>,
    pub(crate) refs: Vec<Reference>,
    pub(crate) carry: Carry,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Reference {
    pub(crate) name: String,
    pub(crate) oid: String,
}

impl Header {
    pub(crate) fn validate(&self) -> Result<()> {
        let oid_len = self.head.len();
        ensure!(
            matches!(oid_len, 40 | 64) && valid_oid(&self.head, oid_len),
            "invalid repository import HEAD"
        );
        ensure!(
            self.refs.len() <= MAX_REFS,
            "too many local refs for import"
        );
        let mut previous: Option<&str> = None;
        for reference in &self.refs {
            let name = reference.name.as_str();
            ensure!(
                (name.starts_with("refs/heads/") || name.starts_with("refs/tags/"))
                    && name.len() <= 1024
                    && !name.chars().any(|ch| ch.is_control() || ch.is_whitespace())
                    && previous.is_none_or(|last| last < name)
                    && valid_oid(&reference.oid, oid_len),
                "invalid or duplicate local ref in repository import"
            );
            previous = Some(name);
        }
        if let Some(branch) = &self.branch {
            ensure!(
                branch.starts_with("refs/heads/")
                    && self
                        .refs
                        .iter()
                        .any(|r| r.name == *branch && r.oid == self.head),
                "repository import HEAD does not match the selected branch"
            );
        }
        Ok(())
    }
}

fn valid_oid(oid: &str, length: usize) -> bool {
    oid.len() == length
        && oid
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        && oid.bytes().any(|b| b != b'0')
}

// Other Unix platforms can validate and send an archive, but do not install it.
#[cfg_attr(not(any(test, target_os = "linux")), allow(dead_code))]
pub(crate) struct Archive<'a> {
    pub(crate) header: Header,
    pub(crate) pack: &'a [u8],
    pub(crate) index: &'a [u8],
    pub(crate) files: BTreeMap<&'a str, Option<FileBytes<'a>>>,
}

impl<'a> Archive<'a> {
    pub(crate) fn parse(bytes: &'a [u8]) -> Result<Self> {
        ensure!(
            bytes.len() <= MAX_BYTES,
            "repository import payload is too large"
        );
        let mut reader = Reader(bytes);
        ensure!(
            reader.take(MAGIC.len())? == MAGIC,
            "invalid repository import format"
        );
        let header: Header = serde_json::from_slice(reader.part(MAX_HEADER)?)?;
        header.validate()?;
        let pack = reader.part(MAX_PACK)?;
        ensure!(
            pack.starts_with(b"PACK"),
            "missing repository import Git pack"
        );
        let index = reader.part(MAX_INDEX)?;
        let files = reader.files(FileLayout::Replacements, WorkingLimits::REPO_IMPORT)?;
        ensure!(reader.0.is_empty(), "trailing repository import data");
        ensure!(
            header.carry != Carry::Committed || (index.is_empty() && files.is_empty()),
            "unexpected working files in committed-only import"
        );
        Ok(Self {
            header,
            pack,
            index,
            files,
        })
    }
}

pub(crate) fn encode(
    header: &Header,
    pack: &[u8],
    index: &[u8],
    files: &BTreeMap<String, Option<CapturedFile>>,
) -> Result<Vec<u8>> {
    let header = serde_json::to_vec(header)?;
    ensure!(
        header.len() <= MAX_HEADER && index.len() <= MAX_INDEX,
        "repository import metadata is too large"
    );
    let mut bytes = Vec::new();
    bytes.extend_from_slice(MAGIC);
    component(&mut bytes, &header);
    component(&mut bytes, pack);
    component(&mut bytes, index);
    bytes.extend_from_slice(&(files.len() as u64).to_be_bytes());
    for (name, file) in files {
        component(&mut bytes, name.as_bytes());
        bytes.push(match file {
            None => 0,
            Some(file) if file.executable => 2,
            Some(_) => 1,
        });
        if let Some(file) = file {
            component(&mut bytes, &file.bytes);
        }
    }
    // Do not transmit a payload the receiving parser would reject.
    Archive::parse(&bytes)?;
    Ok(bytes)
}

fn component(bytes: &mut Vec<u8>, value: &[u8]) {
    bytes.extend_from_slice(&(value.len() as u64).to_be_bytes());
    bytes.extend_from_slice(value);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repository_import_rejects_overlapping_present_files() {
        let header = Header {
            head: "a".repeat(40),
            branch: None,
            refs: vec![],
            carry: Carry::Dirty,
        };
        let file = || {
            Some(CapturedFile {
                bytes: Vec::new(),
                executable: false,
            })
        };
        let files = BTreeMap::from([
            ("file".to_owned(), file()),
            ("file/child".to_owned(), file()),
        ]);
        let error = encode(&header, b"PACK", b"", &files).unwrap_err();
        assert!(error.to_string().contains("conflicting snapshot paths"));
    }
}
