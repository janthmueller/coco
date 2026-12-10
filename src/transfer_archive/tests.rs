use std::path::PathBuf;

use super::*;
use crate::domain::workspace_transfer::{MoveCodexVersion, NativeHistorySeal, Participant};

#[test]
fn move_and_repository_import_check_their_own_working_file_limits() {
    let mut prefix = 1u64.to_be_bytes().to_vec();
    append(&mut prefix, b"file");
    prefix.push(1);
    prefix.extend_from_slice(&((WorkingLimits::REPO_IMPORT.per_file + 1) as u64).to_be_bytes());
    // Inside the Move budget, this is a truncated file. For import, the
    // same declared size is already too large before reading a payload.
    let move_error = Reader(&prefix)
        .files(FileLayout::Strict, WorkingLimits::MOVE)
        .err()
        .unwrap();
    assert!(move_error.to_string().contains("truncated snapshot"));
    let import_error = Reader(&prefix)
        .files(FileLayout::Replacements, WorkingLimits::REPO_IMPORT)
        .err()
        .unwrap();
    assert!(import_error.to_string().contains("exceeds its limit"));
}

#[test]
fn rejects_truncation_conflicting_file_layouts_and_unexpected_bytes() {
    let valid = sample(&["a", "dir/b"]);
    let parsed = Archive::parse(&valid).unwrap();
    assert!(parsed.files.contains_key("dir/b"));
    for end in [0, FORMAT.len(), valid.len() - 1] {
        assert!(Archive::parse(&valid[..end]).is_err());
    }
    let mut extra = valid;
    extra.push(0);
    assert!(Archive::parse(&extra).is_err());
    for names in [
        &[".git/config"][..],
        &["a", "a/b"],
        &["a", "a"],
        &["b", "a"],
        &["/absolute"],
    ] {
        assert!(Archive::parse(&sample(names)).is_err());
    }
}

#[test]
fn archive_omits_the_legacy_release_but_pins_the_new_one() {
    let mut header = history_header();
    let wire = serde_json::to_value(&header).unwrap();
    assert!(wire["identity"].get("codex_version").is_none());
    let legacy = encode(FORMAT, &header, b"fixture", &[]);
    assert_eq!(
        Archive::parse(&legacy)
            .unwrap()
            .header
            .identity
            .codex_version,
        MoveCodexVersion::V171
    );
    header.identity.codex_version = MoveCodexVersion::V175;
    let current = encode(FORMAT, &header, b"fixture", &[]);
    assert_eq!(
        Archive::parse(&current).unwrap().header.identity,
        header.identity
    );
    assert_ne!(legacy, current);
    let mut wire = serde_json::to_value(&header).unwrap();
    wire["identity"]["codex_version"] = serde_json::json!("0.176.0");
    assert!(serde_json::from_value::<Header>(wire).is_err());
}

#[test]
fn prepared_archive_requires_an_explicit_source_worktree_and_no_native_data() {
    let mut header = history_header();
    assert!(Archive::parse(&encode(FORMAT, &header, b"", &[])).is_err());
    assert!(Archive::parse(&encode(PREPARED_FORMAT, &header, b"", &[])).is_err());
    header.prepared_cwd = Some("/prepared/source".into());
    assert!(Archive::parse(&encode(FORMAT, &header, b"fixture", &[])).is_err());
    header.conversation = None;
    let bytes = encode(PREPARED_FORMAT, &header, b"", &[]);
    let parsed = Archive::parse(&bytes).unwrap();
    assert_eq!(
        parsed.header.source_cwd(),
        Some(Path::new("/prepared/source"))
    );
    assert!(parsed.header.thread_id().is_none());
    assert!(parsed.rollout.is_empty());
    assert!(Archive::parse(&encode(PREPARED_FORMAT, &header, b"unexpected", &[])).is_err());
    assert!(Archive::parse(&encode(FORMAT, &header, b"", &[])).is_err());
    header.prepared_cwd = Some("relative/path".into());
    assert!(Archive::parse(&encode(PREPARED_FORMAT, &header, b"", &[])).is_err());
    header.prepared_cwd = None;
    assert!(Archive::parse(&encode(PREPARED_FORMAT, &header, b"", &[])).is_err());
}

fn sample(files: &[&str]) -> Vec<u8> {
    encode(FORMAT, &history_header(), b"fixture", files)
}

fn history_header() -> Header {
    let participant = || Participant {
        coordinator: Uuid::new_v4(),
        workspace: Uuid::new_v4().to_string(),
    };
    let thread = Uuid::new_v4();
    Header {
        identity: TransferIdentity {
            id: Uuid::new_v4(),
            source: participant(),
            target: participant(),
            target_repository: None,
            codex_version: Default::default(),
        },
        stop_id: Uuid::new_v4(),
        head: "1".repeat(40),
        worktree_mode: WorktreeMode::Detached,
        branch: None,
        conversation: Some(ArchivedConversation {
            id: thread.to_string(),
            name: None,
            source_cwd: PathBuf::from("/synthetic-source"),
            relative_path: format!("2026/11/24/rollout-fixture-{thread}.jsonl").into(),
            turns: NativeHistorySeal {
                count: 0,
                digest: [0; 32],
            },
        }),
        prepared_cwd: None,
    }
}

fn encode(format: &[u8], header: &Header, rollout: &[u8], files: &[&str]) -> Vec<u8> {
    let mut bytes = format.to_vec();
    append(&mut bytes, &serde_json::to_vec(header).unwrap());
    append(&mut bytes, b"PACK");
    append(&mut bytes, b"");
    append(&mut bytes, rollout);
    bytes.extend_from_slice(&(files.len() as u64).to_be_bytes());
    for name in files {
        append(&mut bytes, name.as_bytes());
        bytes.push(1);
        append(&mut bytes, b"fixture");
    }
    bytes
}

fn append(target: &mut Vec<u8>, bytes: &[u8]) {
    target.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
    target.extend_from_slice(bytes);
}
