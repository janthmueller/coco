use tokio::time::Instant;

use super::super::{CoordinatorError, ExpectedWorkerCheckout, WorkerCheckoutProbe};
use super::Coordinator;
use crate::diagnostics::{CheckoutInspection, PROBE_TIMEOUT};
use crate::domain::remote_worker::{Assignment, ExecutionPlacement, Placement};
use crate::domain::{Workspace, WorkspaceAvailability, WorkspaceLifecycle, WorktreeMode};
use crate::protocol::{
    DiagnosticCheck, DiagnosticStatus, WorkspaceDoctorParams, WorkspaceDoctorResult,
};
use crate::store::DiagnosticWorkspaceBinding;

impl Coordinator {
    pub(crate) async fn doctor_workspace(
        &self,
        params: WorkspaceDoctorParams,
    ) -> Result<WorkspaceDoctorResult, CoordinatorError> {
        let workspace = self.resolve_home_selection(&params.selection)?;
        let repository = self.repository_by_id(&workspace.repository_id)?;
        let binding = DiagnosticWorkspaceBinding {
            id: workspace.id.clone(),
            name: workspace.name.clone(),
            repository_path: repository.root_path,
            git_common_dir: repository.git_common_dir,
            availability: workspace.availability,
            lifecycle: workspace.lifecycle,
            worktree_mode: workspace.worktree_mode,
            branch_name: workspace.branch_name.clone(),
            worktree_path: workspace.worktree_path.clone(),
            thread_id: workspace.codex_thread_id.clone(),
            thread_archived: workspace.thread_archived,
        };
        let assignment = self.store.worker_assignment(&workspace.id).ok();
        let placement = assignment.as_ref().and_then(assigned_worker);
        let ((mut home, home_complete), worker) = tokio::join!(
            self.doctor_worktree(&binding, Instant::now() + PROBE_TIMEOUT),
            self.doctor_worker_checkout(&binding, assignment.as_ref()),
        );
        home.id = "workspaceDoctor.homeCheckout".to_owned();
        home.label = "Home checkout".to_owned();
        let mut report = WorkspaceDoctorResult {
            workspace_id: params.selection.workspace_id,
            workspace_name: workspace.name.clone(),
            worker: placement.map(|placement| placement.name.clone()),
            complete: home_complete && worker.complete,
            checks: vec![home],
        };
        report.checks.extend(worker.checks);
        let current = self.store.workspace_by_id(&workspace.id)?;
        let current_assignment = self.store.worker_assignment(&workspace.id).ok();
        if !current.is_some_and(|current| same_checkout(&workspace, &current))
            || saved_assignment(assignment.as_ref())
                != saved_assignment(current_assignment.as_ref())
        {
            report.worker = None;
            report.complete = false;
            report.checks = vec![
                DiagnosticCheck::new(
                    "workspaceDoctor.changed",
                    "Workspace",
                    DiagnosticStatus::Error,
                    "Workspace checkout or Worker assignment changed during the check",
                )
                .hint("Run coco doctor again for the current workspace."),
            ];
        }
        Ok(report)
    }

    async fn doctor_worker_checkout(
        &self,
        binding: &DiagnosticWorkspaceBinding,
        assignment: Option<&Assignment>,
    ) -> WorkerChecks {
        let Some(assignment) = assignment else {
            return WorkerChecks::connection(
                DiagnosticStatus::Error,
                "Could not read the saved execution assignment",
                false,
            );
        };
        let Some(placement) = assigned_worker(assignment) else {
            return WorkerChecks::connection(DiagnosticStatus::Skipped, "Runs on its Home", true);
        };
        if binding.availability != WorkspaceAvailability::Open
            || binding.lifecycle != WorkspaceLifecycle::Ready
        {
            return WorkerChecks::connection(
                DiagnosticStatus::Skipped,
                "No open, prepared checkout to check on the Worker",
                binding.availability == WorkspaceAvailability::Closed,
            );
        }
        let matches_binding = binding.worktree_path.as_ref() == Some(&placement.worktree)
            && binding.git_common_dir == placement.common_dir;
        let checkout = match (
            matches_binding,
            binding.worktree_mode,
            binding.branch_name.as_deref(),
        ) {
            (true, WorktreeMode::Detached, _) => Some(ExpectedWorkerCheckout::Detached),
            (true, _, Some(name)) => Some(ExpectedWorkerCheckout::Branch(name)),
            _ => None,
        };
        let probe = self
            .worker
            .diagnose_worker_checkout(placement, checkout)
            .await;
        let mut checks = match probe {
            WorkerCheckoutProbe::Verified { .. } => WorkerChecks::connection(
                DiagnosticStatus::Ok,
                "Saved Worker installation responded",
                true,
            ),
            WorkerCheckoutProbe::Unconfirmed => WorkerChecks::connection(
                DiagnosticStatus::Error,
                "Could not verify the saved Worker over SSH",
                false,
            ),
            WorkerCheckoutProbe::NotConfigured => WorkerChecks::connection(
                DiagnosticStatus::Error,
                "Saved Worker installation is not configured on this Home",
                false,
            ),
            WorkerCheckoutProbe::Busy => WorkerChecks::connection(
                DiagnosticStatus::Warning,
                "Another Worker check is running; try again shortly",
                false,
            ),
        };
        if checkout.is_none() {
            checks.checks.push(worker_checkout_check(
                DiagnosticStatus::Error,
                "Saved Worker paths or branch do not match this workspace's Git binding",
            ));
            checks.complete = false;
        } else {
            let (check, complete) = match probe {
                WorkerCheckoutProbe::Verified {
                    inspection: Some(inspection),
                } => inspected_worker_checkout(inspection),
                _ => (
                    worker_checkout_check(
                        DiagnosticStatus::Skipped,
                        "Requires a verified Worker connection",
                    ),
                    false,
                ),
            };
            checks.checks.push(check);
            checks.complete &= complete;
        }
        checks
    }
}

struct WorkerChecks {
    checks: Vec<DiagnosticCheck>,
    complete: bool,
}

impl WorkerChecks {
    fn connection(status: DiagnosticStatus, message: &'static str, complete: bool) -> Self {
        let check = DiagnosticCheck::new("workspaceDoctor.worker", "Worker", status, message);
        Self {
            checks: vec![if status == DiagnosticStatus::Error {
                check.hint("Check the Worker registration and SSH access from this Home. Use coco doctor --worker for prerequisites.")
            } else {
                check
            }],
            complete,
        }
    }
}

fn worker_checkout_check(status: DiagnosticStatus, message: &'static str) -> DiagnosticCheck {
    DiagnosticCheck::new(
        "workspaceDoctor.workerCheckout",
        "Worker checkout",
        status,
        message,
    )
}

fn inspected_worker_checkout(inspection: CheckoutInspection) -> (DiagnosticCheck, bool) {
    let check = match inspection {
        CheckoutInspection::Matches => worker_checkout_check(
            DiagnosticStatus::Ok,
            "Git checkout matches the saved binding",
        ),
        CheckoutInspection::Mismatch => worker_checkout_check(
            DiagnosticStatus::Error,
            "Checkout does not match the saved Git paths or branch",
        )
        .hint("Check the worktree path and branch on the Worker."),
        CheckoutInspection::TimedOut => {
            worker_checkout_check(DiagnosticStatus::Error, "Checkout check timed out")
                .timed_out()
                .hint("Check that the Worker can reach the shared storage before retrying.")
        }
        CheckoutInspection::Unavailable => worker_checkout_check(
            DiagnosticStatus::Error,
            "Could not inspect the Git checkout",
        )
        .hint("Check that Git is installed and the Worker can read the checkout."),
    };
    let complete = matches!(
        inspection,
        CheckoutInspection::Matches | CheckoutInspection::Mismatch
    );
    (check, complete)
}

fn assigned_worker(assignment: &Assignment) -> Option<&Placement> {
    match &assignment.placement {
        ExecutionPlacement::Worker(route) => Some(&route.placement),
        ExecutionPlacement::Home(_) => None,
    }
}

fn saved_assignment(
    assignment: Option<&Assignment>,
) -> Option<(Option<uuid::Uuid>, Option<&Placement>)> {
    assignment.map(|assignment| (assignment.revision, assigned_worker(assignment)))
}

fn same_checkout(before: &Workspace, after: &Workspace) -> bool {
    before.repository_id == after.repository_id
        && before.availability == after.availability
        && before.lifecycle == after.lifecycle
        && before.worktree_path == after.worktree_path
        && before.worktree_mode == after.worktree_mode
        && before.branch_name == after.branch_name
}
