use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use uuid::Uuid;

use super::contract::{
    Action, Attempt, CheckoutExpectation, CodexVersion, LaunchSpec, Phase, SharedPaths,
};
use super::ledger::{FenceError, Ledger};
use crate::diagnostics::CheckoutInspection;
use crate::domain::runtime::{WorkspaceResourcePolicy, WorkspaceResourcePolicySnapshot};

mod resources;
mod state;
mod systemd;

#[tokio::test]
async fn worker_diagnostics_requires_the_expected_branch_or_detached_head() {
    let temporary = tempfile::tempdir().unwrap();
    let worktree = temporary.path().canonicalize().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(&worktree)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "--quiet", "--initial-branch=main"]);
    git(&[
        "-c",
        "user.name=CoCo Tests",
        "-c",
        "user.email=coco@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "--quiet",
        "--allow-empty",
        "-m",
        "worker checkout",
    ]);
    let mut expected = CheckoutExpectation {
        paths: SharedPaths {
            common_dir: worktree.join(".git"),
            worktree: worktree.clone(),
        },
        branch_name: Some("main".into()),
    };
    assert_eq!(
        super::shared::inspect(&expected).await,
        CheckoutInspection::Matches
    );
    git(&["switch", "--quiet", "-c", "other"]);
    assert_eq!(
        super::shared::inspect(&expected).await,
        CheckoutInspection::Mismatch
    );
    git(&["switch", "--quiet", "--detach"]);
    assert_eq!(
        super::shared::inspect(&expected).await,
        CheckoutInspection::Mismatch
    );
    expected.branch_name = None;
    assert_eq!(
        super::shared::inspect(&expected).await,
        CheckoutInspection::Matches
    );
}

impl Attempt {
    fn first(worker: Uuid) -> Self {
        Self {
            worker,
            coordinator: Uuid::new_v4(),
            workspace: Uuid::new_v4(),
            generation: NonZeroU32::MIN,
            ticket: Uuid::new_v4(),
        }
    }

    fn next(self) -> Self {
        Self {
            generation: self.generation.checked_add(1).unwrap(),
            ticket: Uuid::new_v4(),
            ..self
        }
    }
}

impl Ledger {
    fn reserve_only(&mut self, attempt: Attempt) -> Result<Phase, FenceError> {
        self.reserve_with_spec(
            attempt,
            &LaunchSpec {
                paths: SharedPaths {
                    worktree: PathBuf::from("/fixture/worktree"),
                    common_dir: PathBuf::from("/fixture/repository/.git"),
                },
                auth_sha256: "ab".repeat(32),
                witness: Uuid::nil(),
                resource_policy: None,
                codex_version: CodexVersion::default(),
            },
        )
    }

    fn reserve(&mut self, attempt: Attempt) -> Result<Phase, FenceError> {
        let phase = self.reserve_only(attempt)?;
        if phase == Phase::Reserved {
            self.begin_start(attempt, CodexVersion::V171, None)?;
        }
        Ok(phase)
    }

    fn admit(&mut self, attempt: Attempt, unit: &str) -> Result<(), FenceError> {
        self.admit_in_scope(
            attempt,
            &Path::new("/sys/fs/cgroup/fixture.slice").join(unit),
        )
    }
}

fn limited_policy() -> WorkspaceResourcePolicySnapshot {
    WorkspaceResourcePolicySnapshot {
        revision: 1,
        policy: WorkspaceResourcePolicy {
            memory_max_bytes: Some(256 * 1024 * 1024),
            cpu_max_millicores: Some(500),
            tasks_max: Some(128),
            ..Default::default()
        },
    }
}

#[test]
fn start_with_limits_is_additive_but_old_workers_cannot_ignore_it() {
    #[derive(serde::Deserialize)]
    #[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
    enum LegacyAction {
        Start { attempt: Attempt },
    }
    let attempt = Attempt::first(Uuid::new_v4());
    let ordinary = serde_json::to_value(Action::Start {
        attempt,
        resource_policy: None,
    })
    .unwrap();
    let LegacyAction::Start { attempt: legacy } = serde_json::from_value(ordinary.clone()).unwrap();
    assert_eq!(legacy, attempt);
    assert!(matches!(
        serde_json::from_value::<Action>(ordinary).unwrap(),
        Action::Start {
            resource_policy: None,
            ..
        }
    ));
    let limited = serde_json::to_value(Action::Start {
        attempt,
        resource_policy: Some(limited_policy()),
    })
    .unwrap();
    assert!(serde_json::from_value::<LegacyAction>(limited.clone()).is_err());
    let Action::Start {
        resource_policy, ..
    } = serde_json::from_value::<Action>(limited).unwrap()
    else {
        panic!("expected Start")
    };
    assert_eq!(resource_policy, Some(limited_policy()));
}

#[test]
fn worker_freezes_policy_for_one_dispatch_and_keeps_other_workspaces_unchanged() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("executor.db");
    let mut ledger = Ledger::provision(&path).unwrap();
    let attempt = Attempt::first(ledger.worker());
    let other = Attempt::first(ledger.worker());
    let policy = limited_policy();
    let mut invalid = policy.clone();
    invalid.policy.tasks_max = Some(0);
    ledger.reserve_only(attempt).unwrap();
    assert!(matches!(
        ledger.begin_start(attempt, CodexVersion::V171, Some(&invalid)),
        Err(FenceError::WrongSpec)
    ));
    assert!(
        ledger
            .begin_start(attempt, CodexVersion::V171, Some(&policy))
            .unwrap()
    );
    ledger.reserve(other).unwrap();
    drop(ledger);

    let mut ledger = Ledger::open(&path, attempt.worker).unwrap();
    assert_eq!(
        ledger.spec(attempt).unwrap().resource_policy.as_ref(),
        Some(&policy)
    );
    assert!(ledger.spec(other).unwrap().resource_policy.is_none());
    assert_eq!(ledger.reserve_only(attempt).unwrap(), Phase::Reserved);
    assert!(
        !ledger
            .begin_start(attempt, CodexVersion::V171, Some(&policy))
            .unwrap()
    );
    assert!(matches!(
        ledger.begin_start(attempt, CodexVersion::V171, None),
        Err(FenceError::WrongSpec)
    ));
    let mut changed = policy;
    changed.revision += 1;
    assert!(matches!(
        ledger.begin_start(attempt, CodexVersion::V171, Some(&changed)),
        Err(FenceError::WrongSpec)
    ));
}

#[test]
fn codex_version_is_frozen_at_dispatch_and_survives_reopen() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("executor.db");
    let mut ledger = Ledger::provision(&path).unwrap();
    let attempt = Attempt::first(ledger.worker());
    ledger.reserve_only(attempt).unwrap();
    let pre_upgrade = ledger.spec(attempt).unwrap();
    assert_eq!(pre_upgrade.codex_version, CodexVersion::V171);
    assert!(
        serde_json::to_value(pre_upgrade)
            .unwrap()
            .get("codexVersion")
            .is_none()
    );
    assert!(
        ledger
            .begin_start(attempt, CodexVersion::V175, None)
            .unwrap()
    );
    drop(ledger);

    let mut ledger = Ledger::open(&path, attempt.worker).unwrap();
    let pinned = ledger.spec(attempt).unwrap();
    assert_eq!(pinned.codex_version, CodexVersion::V175);
    assert_eq!(ledger.reserve_only(attempt).unwrap(), Phase::Reserved);
    assert!(ledger.spec(attempt).unwrap() == pinned);
    assert!(
        !ledger
            .begin_start(attempt, CodexVersion::V175, None)
            .unwrap()
    );
    assert!(matches!(
        ledger.begin_start(attempt, CodexVersion::V171, None),
        Err(FenceError::WrongSpec)
    ));
}
