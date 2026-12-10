use std::os::unix::fs::DirBuilderExt as _;

use super::*;
use crate::protocol::{
    LocalTransferHandoffParams, LocalTransferPeerAction, LocalTransferPeerParams,
    TransferPeerCheck, TransferPeerResult,
};

fn check(source: &Source) -> LocalTransferSourceParams {
    LocalTransferSourceParams {
        transfer_id: Uuid::nil(),
        ..source.params(Action::Check { anchor: None })
    }
}

#[tokio::test]
async fn ignored_files_block_a_fresh_move_before_any_reservation() -> anyhow::Result<()> {
    let source = Source::prepared().await;
    let cwd = source.workspace.worktree_path.as_ref().unwrap();
    fs::write(cwd.join(".gitignore"), "/ignored/\n")?;
    let directory = cwd.join("ignored");
    fs::create_dir(&directory)?;
    let clean = source.coordinator.transfer_source(check(&source)).await?;
    assert!(matches!(clean, Outcome::Checked { .. }));

    let file = directory.join("local-fixture");
    fs::write(&file, b"ignored bytes")?;
    for request in [check(&source), source.reserve()] {
        let error = source
            .coordinator
            .transfer_source(request)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("source worktree contains ignored files"),
            "{error}"
        );
    }
    assert!(!source.fixture.store.has_workspace_transfer_holds()?);
    assert!(!source.data.join("workspace-transfers").exists());
    assert_eq!(fs::read(&file)?, b"ignored bytes");

    fs::rename(&file, source.data.join("saved-fixture"))?;
    assert!(matches!(
        source.coordinator.transfer_source(check(&source)).await?,
        Outcome::Checked { .. }
    ));
    assert_eq!(
        source.coordinator.transfer_source(source.reserve()).await?,
        Outcome::Reserved
    );
    Ok(())
}

#[tokio::test]
async fn dry_run_checks_individual_and_total_working_file_sizes() -> anyhow::Result<()> {
    const LIMIT: u64 = 64 * 1024 * 1024;
    let source = Source::prepared().await;
    let cwd = source.workspace.worktree_path.as_ref().unwrap();
    let large = fs::File::create(cwd.join("large-fixture"))?;
    large.set_len(LIMIT + 1)?;
    let error = source
        .coordinator
        .transfer_source(check(&source))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("64 MiB Move limit"), "{error}");

    large.set_len(LIMIT)?;
    for i in 0..3 {
        fs::File::create(cwd.join(format!("more-{i}")))?.set_len(LIMIT)?;
    }
    let error = source
        .coordinator
        .transfer_source(check(&source))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("256 MiB Move limit"), "{error}");
    assert!(!source.data.join("workspace-transfers").exists());
    assert!(!source.fixture.store.has_workspace_transfer_holds()?);

    large.set_len(0)?;
    // An unstaged deletion of a tracked file is a supported state.
    fs::remove_file(cwd.join("README.md"))?;
    assert!(matches!(
        source.coordinator.transfer_source(check(&source)).await?,
        Outcome::Checked { .. }
    ));
    Ok(())
}

#[tokio::test]
async fn dry_run_source_preserves_the_worktree_process_and_database() {
    let source = Source::new().await;
    let check = || LocalTransferSourceParams {
        transfer_id: Uuid::nil(),
        ..source.params(Action::Check { anchor: None })
    };
    source.fixture.worker.set_native_status(
        source.thread(),
        CodexThreadStatus::Active {
            active_flags: vec![],
        },
    );
    let error = source
        .coordinator
        .transfer_source(check())
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("not idle or unloaded"),
        "{error}"
    );

    source
        .fixture
        .worker
        .set_native_status(source.thread(), CodexThreadStatus::Idle);
    let baseline = source
        .fixture
        .store
        .workspace_by_id(&source.workspace.id)
        .unwrap();
    let result = source.coordinator.transfer_source(check()).await.unwrap();
    assert_eq!(
        result,
        Outcome::Checked {
            name: source.workspace.name.clone(),
            anchor: source.workspace.base_sha.clone().unwrap(),
            conversation_bytes: Some(b"fixture complete native history\n".len() as u64),
        }
    );
    assert_eq!(
        source
            .fixture
            .store
            .workspace_by_id(&source.workspace.id)
            .unwrap(),
        baseline
    );
    assert!(!source.fixture.store.has_workspace_transfer_holds().unwrap());
    assert!(
        source
            .fixture
            .store
            .existing_transfer_authority()
            .unwrap()
            .is_none()
    );
    assert!(source.workspace.worktree_path.as_ref().unwrap().is_dir());
    assert!(!source.data.join("workspace-transfers").exists());
    assert_eq!(
        source
            .fixture
            .worker
            .transfer_stop
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .dispatches,
        0
    );
}

#[tokio::test]
async fn dry_run_target_requires_a_registered_anchor_without_creating_transfer_storage()
-> anyhow::Result<()> {
    let mut site = Source::with_worker(FakeWorker {
        transfer_fixture: true,
        ..FakeWorker::default()
    })
    .await;
    site.coordinator = site
        .coordinator
        .with_local_transfer_target(&site.data)
        .with_local_transfer_handoff(&site.data);
    let keys = site.data.join("workspace-transfer-keys");
    fs::DirBuilder::new().mode(0o700).create(&keys)?;
    keys::key(&keys, "signing").await?;
    let source = Uuid::new_v4();
    keys::key(&keys, &source.to_string()).await?;
    assert!(
        site.coordinator
            .transfer_handoff(LocalTransferHandoffParams::Identity)
            .await
            .is_err()
    );
    assert!(site.fixture.store.existing_transfer_authority()?.is_none());
    let target = site.fixture.store.transfer_authority()?;
    let request = |action| LocalTransferPeerParams {
        source_id: source,
        repository: site.fixture.source.clone(),
        expected_repository: None,
        action,
    };
    assert!(
        matches!(site.coordinator.transfer_peer(request(LocalTransferPeerAction::Hello {
        nonce: Uuid::new_v4(), expected_target: Some(target), check_only: true, cancellation_only: false,
    })).await?, TransferPeerResult::Hello { hello } if hello.proof.source == source)
    );
    let anchor = site.workspace.base_sha.as_deref().unwrap();
    let check = |workspace: &str, anchor: &str| {
        request(LocalTransferPeerAction::Check {
            check: TransferPeerCheck {
                workspace: workspace.to_owned(),
                anchor: anchor.to_owned(),
            },
        })
    };
    assert!(matches!(
        site.coordinator
            .transfer_peer(check("other/workspace", anchor))
            .await?,
        TransferPeerResult::Checked
    ));
    let missing = site
        .coordinator
        .transfer_peer(check("other/workspace", &"1".repeat(anchor.len())))
        .await
        .unwrap_err();
    assert!(
        missing
            .to_string()
            .contains("does not contain the exact Git anchor"),
        "{missing}"
    );
    let conflict = site
        .coordinator
        .transfer_peer(check(&site.workspace.name, anchor))
        .await
        .unwrap_err();
    assert!(
        conflict
            .to_string()
            .contains("already has a workspace with this name"),
        "{conflict}"
    );
    let mut untrusted = check("other/workspace", anchor);
    untrusted.source_id = Uuid::new_v4();
    assert!(site.coordinator.transfer_peer(untrusted).await.is_err());
    assert!(
        site.fixture
            .store
            .workspace_by_name(&site.workspace.repository_id, "other/workspace")?
            .is_none()
    );
    assert!(!site.fixture.store.has_workspace_transfer_holds()?);
    assert!(!site.data.join("workspace-transfers").exists());
    // An actual move still checks that it can prepare the destination before
    // the source stops. Only the read-only mode skips directory creation.
    site.coordinator
        .transfer_peer(request(LocalTransferPeerAction::Hello {
            nonce: Uuid::new_v4(),
            expected_target: Some(target),
            check_only: false,
            cancellation_only: false,
        }))
        .await?;
    assert!(site.data.join("workspace-transfers").is_dir());
    Ok(())
}
