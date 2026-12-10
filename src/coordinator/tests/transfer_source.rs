use super::*;
use crate::domain::transfer_stop::{FileIdentity, KernelIdentity, ScopeIdentity, ScopeObservation};
use crate::domain::workspace_transfer::TransferDestination;
use crate::protocol::{
    LocalTransferSourceAction as Action, LocalTransferSourceParams,
    LocalTransferSourceResult as Outcome, LocalTransferStopParams, LocalTransferStopResult,
};
use uuid::Uuid;

#[cfg(target_os = "linux")]
mod cancellation;
#[cfg(target_os = "linux")]
mod completion;
#[cfg(target_os = "linux")]
mod keys;
#[cfg(target_os = "linux")]
mod preflight;
mod prepared;
mod recovery;
mod remote;
#[cfg(target_os = "linux")]
mod ssh;

struct Source {
    fixture: Fixture,
    coordinator: Coordinator,
    workspace: Workspace,
    transfer: Uuid,
    destination: TransferDestination,
    data: PathBuf,
}

#[tokio::test]
async fn a_missing_picked_id_does_not_resolve_to_another_workspaces_name() {
    let source = Source::new().await;
    let missing = Uuid::new_v4().to_string();
    let params = fresh_create_params(source.fixture.source.clone(), &missing, "uuid-name");
    let replacement = source
        .fixture
        .coordinator
        .create_workspace(params)
        .await
        .unwrap()
        .workspace;
    assert_ne!(replacement.id, missing);
    let mut request = source.params(Action::Describe);
    request.workspace = missing.clone();
    assert!(matches!(
        source.coordinator.transfer_source(request).await,
        Err(CoordinatorError::WorkspaceNotFound { reference, .. }) if reference == missing
    ));
}

impl Source {
    async fn new() -> Self {
        Self::with_worker(FakeWorker::default()).await
    }

    async fn with_worker(worker: FakeWorker) -> Self {
        Self::setup(worker, true).await
    }

    async fn prepared() -> Self {
        Self::setup(FakeWorker::default(), false).await
    }

    async fn setup(worker: FakeWorker, materialize: bool) -> Self {
        let fixture = Fixture::new_persistent(worker);
        fixture.register().await;
        let workspace = if materialize {
            let workspace = fixture
                .create_and_materialize(fixture.create_params())
                .await;
            fixture
                .store
                .admit_home_execution(&workspace.id, Some("fixture-binding"))
                .unwrap();
            workspace
        } else {
            fixture
                .coordinator
                .create_workspace(fixture.create_params())
                .await
                .unwrap()
                .workspace
        };
        let node = FileIdentity {
            device: 7,
            inode: 10,
        };
        *fixture.worker.transfer_stop.lock().unwrap() =
            Some(super::workspace_transfers::StopFixture {
                store: Arc::clone(&fixture.store),
                scope: ScopeIdentity {
                    kernel: KernelIdentity {
                        boot: Uuid::new_v4(),
                        namespace: node,
                        cgroup_mount: node,
                        uid: 1000,
                    },
                    unit: "fixture.scope".into(),
                    path: "/sys/fs/cgroup/fixture.scope".into(),
                    group: node,
                    invocation: Uuid::new_v4(),
                },
                observation: ScopeObservation::Running,
                dispatches: 0,
            });
        let data = fixture._temp.path().join("transfer-data");
        let mut create = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut create, 0o700);
        create.create(&data).unwrap();
        let coordinator = fixture
            .recovery_coordinator(Arc::clone(&fixture.worker), "source")
            .with_local_transfer_capture(&data);
        Self {
            fixture,
            coordinator,
            workspace,
            transfer: Uuid::new_v4(),
            destination: TransferDestination {
                coordinator_id: Uuid::new_v4(),
                workspace_id: Uuid::new_v4(),
                repository: None,
                codex_version: Default::default(),
            },
            data,
        }
    }

    fn params(&self, action: Action) -> LocalTransferSourceParams {
        LocalTransferSourceParams {
            scope: RepositoryScope::repository(&self.fixture.source),
            workspace: self.workspace.id.clone(),
            transfer_id: self.transfer,
            action,
        }
    }

    fn reserve(&self) -> LocalTransferSourceParams {
        self.params(Action::Reserve {
            destination: self.destination.clone(),
        })
    }

    fn path(&self) -> PathBuf {
        self.data
            .join("workspace-transfers")
            .join(format!("{}.source", self.transfer.simple()))
    }

    fn thread(&self) -> &str {
        self.workspace.codex_thread_id.as_deref().unwrap()
    }

    fn set_observation(&self, observation: ScopeObservation) {
        self.fixture
            .worker
            .transfer_stop
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .observation = observation;
    }

    async fn stop(&self) {
        assert_eq!(
            self.coordinator
                .transfer_source(self.reserve())
                .await
                .unwrap(),
            Outcome::Reserved
        );
        let params = LocalTransferStopParams {
            scope: RepositoryScope::repository(&self.fixture.source),
            workspace: self.workspace.id.clone(),
            transfer_id: self.transfer,
        };
        assert_eq!(
            self.coordinator
                .stop_transfer_source(params.clone())
                .await
                .unwrap(),
            LocalTransferStopResult::Pending
        );
        self.set_observation(ScopeObservation::Stopped);
        assert_eq!(
            self.coordinator.stop_transfer_source(params).await.unwrap(),
            LocalTransferStopResult::Confirmed
        );
    }
}

#[tokio::test]
async fn only_the_enabled_scoped_reservation_can_hold_and_cancel_the_exact_source() {
    let source = Source::new().await;
    assert!(
        source
            .fixture
            .coordinator
            .transfer_source(source.reserve())
            .await
            .is_err()
    );
    let mut unscoped = source.reserve();
    unscoped.scope = RepositoryScope::AllRepositories;
    assert!(source.coordinator.transfer_source(unscoped).await.is_err());
    source.fixture.worker.set_native_status(
        source.thread(),
        CodexThreadStatus::Active {
            active_flags: vec![],
        },
    );
    assert!(
        source
            .coordinator
            .transfer_source(source.reserve())
            .await
            .is_err()
    );
    source
        .fixture
        .store
        .require_workspace_authority(&source.workspace.id)
        .unwrap();
    source
        .fixture
        .worker
        .set_native_status(source.thread(), CodexThreadStatus::Idle);
    for _ in 0..2 {
        assert_eq!(
            source
                .coordinator
                .transfer_source(source.reserve())
                .await
                .unwrap(),
            Outcome::Reserved
        );
    }
    let changed = source.params(Action::Reserve {
        destination: TransferDestination {
            coordinator_id: source.destination.coordinator_id,
            workspace_id: Uuid::new_v4(),
            repository: None,
            codex_version: source.destination.codex_version,
        },
    });
    assert_eq!(
        source
            .coordinator
            .transfer_source(changed)
            .await
            .unwrap_err()
            .code(),
        "WORKSPACE_TRANSFER_CONFLICT"
    );
    assert!(
        source
            .coordinator
            .transfer_source(source.params(Action::Seal))
            .await
            .is_err()
    );
    assert!(!source.path().exists());
    for _ in 0..2 {
        assert_eq!(
            source
                .coordinator
                .transfer_source(source.params(Action::Cancel))
                .await
                .unwrap(),
            Outcome::Cancelled
        );
    }
    assert_eq!(
        source
            .coordinator
            .transfer_source(source.reserve())
            .await
            .unwrap(),
        Outcome::Cancelled
    );
    source
        .fixture
        .store
        .require_workspace_authority(&source.workspace.id)
        .unwrap();
}

#[tokio::test]
async fn sealed_copy_replays_after_database_reopen_but_damage_or_replacement_fail_closed() {
    let source = Source::new().await;
    let cwd = source.workspace.worktree_path.as_deref().unwrap();
    fs::write(cwd.join("README.md"), "staged version\n").unwrap();
    run_git(cwd, &["add", "README.md"]);
    fs::write(cwd.join("README.md"), "working version\n").unwrap();
    fs::write(cwd.join("extra"), "ordinary untracked input\n").unwrap();
    fs::write(cwd.join(".gitignore"), "/ignored\n").unwrap();
    source.stop().await;
    // Files can be added after reservation. An ignored addition still must
    // not become part of the transfer or be removed during source cleanup.
    fs::write(cwd.join("ignored"), "excluded ignored sentinel\n").unwrap();
    source.set_observation(ScopeObservation::Replaced);
    assert!(
        source
            .coordinator
            .transfer_source(source.params(Action::Cancel))
            .await
            .is_err()
    );
    source.set_observation(ScopeObservation::Stopped);
    assert_eq!(
        source
            .coordinator
            .transfer_source(source.params(Action::Seal))
            .await
            .unwrap(),
        Outcome::WaitingForNativeUnload
    );
    assert!(!source.path().exists());
    source
        .fixture
        .worker
        .set_native_status(source.thread(), CodexThreadStatus::NotLoaded);
    let result = source
        .coordinator
        .transfer_source(source.params(Action::Seal))
        .await
        .unwrap();
    let Outcome::Sealed { sha256 } = &result else {
        panic!("did not seal")
    };
    let content = fs::read(source.path()).unwrap();
    use sha2::Digest as _;
    assert_eq!(*sha256, hex::encode(sha2::Sha256::digest(&content)));
    import_pack_for_test(&source.data, &content);
    assert!(contains(&content, b"working version\n"));
    assert!(contains(&content, b"ordinary untracked input\n"));
    assert!(contains(&content, b"fixture complete native history\n"));
    assert!(!contains(&content, b"excluded ignored sentinel\n"));

    let reopened =
        Arc::new(Store::open(source.fixture._temp.path().join("coordinator.db")).unwrap());
    let restarted = Coordinator::new(
        Arc::clone(&reopened),
        Git::default(),
        source.fixture.worker.clone(),
        source.fixture.worktrees.clone(),
        source.fixture.codex_home.clone(),
        Arc::new(HookRegistry::empty()),
        "restarted".into(),
    )
    .with_local_transfer_capture(&source.data);
    assert_eq!(
        restarted
            .transfer_source(source.params(Action::Seal))
            .await
            .unwrap(),
        result
    );
    assert!(
        reopened
            .require_workspace_authority(&source.workspace.id)
            .is_err()
    );
    source.set_observation(ScopeObservation::Replaced);
    assert!(
        restarted
            .transfer_source(source.params(Action::Seal))
            .await
            .is_err()
    );
    source.set_observation(ScopeObservation::Stopped);
    fs::write(source.path(), b"damaged snapshot").unwrap();
    assert_eq!(
        restarted
            .transfer_source(source.params(Action::Seal))
            .await
            .unwrap_err()
            .code(),
        "WORKSPACE_TRANSFER_SNAPSHOT_UNAVAILABLE"
    );
    assert_eq!(
        fs::read(source.path()).unwrap(),
        b"damaged snapshot",
        "a committed seal must not be silently replaced"
    );
}

#[tokio::test]
async fn changed_native_bytes_do_not_seal_but_retry_can_capture_the_same_stopped_source() {
    let source = Source::new().await;
    source.stop().await;
    source
        .fixture
        .worker
        .set_native_status(source.thread(), CodexThreadStatus::NotLoaded);
    source
        .fixture
        .worker
        .transfer_history
        .lock()
        .unwrap()
        .extend([
            b"first bounded sample".to_vec(),
            b"second bounded sample".to_vec(),
        ]);
    assert!(
        source
            .coordinator
            .transfer_source(source.params(Action::Seal))
            .await
            .is_err()
    );
    assert!(!source.path().exists());
    assert!(matches!(
        source
            .coordinator
            .transfer_source(source.params(Action::Seal))
            .await
            .unwrap(),
        Outcome::Sealed { .. }
    ));
}

fn contains(bytes: &[u8], pattern: &[u8]) -> bool {
    bytes
        .windows(pattern.len())
        .any(|candidate| candidate == pattern)
}

#[tokio::test]
async fn existing_context_forks_and_unsupported_git_are_rejected_without_a_hold() {
    let source = Source::new().await;
    let cwd = source.workspace.worktree_path.as_deref().unwrap();
    run_git(cwd, &["update-index", "--skip-worktree", "README.md"]);
    assert!(
        source
            .coordinator
            .transfer_source(source.reserve())
            .await
            .is_err()
    );
    source
        .fixture
        .store
        .require_workspace_authority(&source.workspace.id)
        .unwrap();
    run_git(cwd, &["update-index", "--no-skip-worktree", "README.md"]);
    source
        .fixture
        .worker
        .set_descendants(source.thread(), &["a-native-child"]);
    assert!(
        source
            .coordinator
            .transfer_source(source.reserve())
            .await
            .is_err()
    );
    source
        .fixture
        .store
        .require_workspace_authority(&source.workspace.id)
        .unwrap();
    source.fixture.worker.set_descendants(source.thread(), &[]);
    assert_eq!(
        source
            .coordinator
            .transfer_source(source.reserve())
            .await
            .unwrap(),
        Outcome::Reserved
    );
    let mut fork = source
        .fixture
        .fork_params(&source.workspace, "refused-fork", false);
    fork.context = WorkspaceContextRequest::Fork {
        source: WorkspaceContextSource::Thread {
            thread_id: source.thread().into(),
        },
        compact: false,
    };
    assert_eq!(
        source
            .coordinator
            .create_workspace(fork)
            .await
            .unwrap_err()
            .code(),
        "WORKSPACE_TRANSFER_HELD"
    );
}

#[tokio::test]
async fn a_file_published_before_the_journal_update_can_only_be_reused_if_it_matches() {
    let source = Source::new().await;
    source.stop().await;
    source
        .fixture
        .worker
        .set_native_status(source.thread(), CodexThreadStatus::NotLoaded);
    let old_seal = source
        .coordinator
        .transfer_source(source.params(Action::Seal))
        .await
        .unwrap();
    // Recover the durable file with a pre-seal journal, as if the daemon
    // was killed after fsync but before the SQLite transaction committed.
    let database =
        rusqlite::Connection::open(source.fixture._temp.path().join("coordinator.db")).unwrap();
    assert_eq!(database.execute(
        "UPDATE workspace_transfers SET phase='source_draining', snapshot_digest=NULL WHERE transfer_id=?1",
        [source.transfer.to_string()],
    ).unwrap(), 1);
    drop(database);
    let cwd = source.workspace.worktree_path.as_deref().unwrap();
    fs::write(cwd.join("README.md"), "different since publication").unwrap();
    let before = fs::read(source.path()).unwrap();
    assert_eq!(
        source
            .coordinator
            .transfer_source(source.params(Action::Seal))
            .await
            .unwrap_err()
            .code(),
        "WORKSPACE_TRANSFER_SNAPSHOT_UNAVAILABLE",
    );
    assert_eq!(fs::read(source.path()).unwrap(), before);
    fs::write(cwd.join("README.md"), "fixture\n").unwrap();
    assert_eq!(
        source
            .coordinator
            .transfer_source(source.params(Action::Seal))
            .await
            .unwrap(),
        old_seal
    );
}

fn import_pack_for_test(base: &Path, content: &[u8]) {
    use std::io::Write as _;
    use std::process::Stdio;
    let content = content
        .strip_prefix(crate::transfer_archive::FORMAT)
        .unwrap();
    let (header, content) = take_part(content);
    let (pack, content) = take_part(content);
    let (index, _) = take_part(content);
    let header: Value = serde_json::from_slice(header).unwrap();
    let head = header["head"].as_str().unwrap();
    let line = std::str::from_utf8(index).unwrap();
    let staged = line.split_ascii_whitespace().nth(1).unwrap();
    let git = base.join("probe");
    fs::create_dir(&git).unwrap();
    run_git(&git, &["init", "--bare"]);
    let mut child = Command::new("git")
        .current_dir(&git)
        .args(["index-pack", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(pack).unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(git_output(&git, &["cat-file", "-t", head]), "commit");
    assert_eq!(
        git_output(&git, &["cat-file", "blob", staged]),
        "staged version"
    );
}

fn take_part(bytes: &[u8]) -> (&[u8], &[u8]) {
    let (field, bytes) = bytes.split_at(8);
    bytes.split_at(usize::try_from(u64::from_be_bytes(field.try_into().unwrap())).unwrap())
}
