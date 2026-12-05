use tracing::warn;

use super::{
    Assignment, Coordinator, CoordinatorError, ExecutionPlacement, HomeExecution, Workspace,
    blocked,
};
use crate::domain::transfer_stop::ScopeObservation;
use crate::store::StoreError;

pub(super) fn has_pending_stop(placement: &ExecutionPlacement) -> bool {
    matches!(
        placement,
        ExecutionPlacement::Home(HomeExecution::Managed { stop: Some(_), .. })
    )
}

impl Coordinator {
    pub(super) fn check_home_execution(
        &self,
        placement: &ExecutionPlacement,
    ) -> Result<(), CoordinatorError> {
        match placement {
            ExecutionPlacement::Home(HomeExecution::Unverified) => Err(blocked(
                "cannot verify the previous home execution was isolated; leave this workspace on its home or specify --worker when creating a new one",
            )),
            ExecutionPlacement::Home(HomeExecution::Managed { binding, stop })
                if !stop.as_ref().is_some_and(|stop| stop.confirmed)
                    && self.worker.home_execution_binding().as_ref() != Some(binding) =>
            {
                Err(blocked(
                    "the previous home execution's systemd containment is unavailable",
                ))
            }
            _ => Ok(()),
        }
    }

    pub(super) async fn fence_home_execution(
        &self,
        workspace: &Workspace,
        old: &mut Assignment,
    ) -> Result<(), CoordinatorError> {
        let mut held = match &old.placement {
            ExecutionPlacement::Home(HomeExecution::Unused) => return Ok(()),
            ExecutionPlacement::Home(HomeExecution::Managed {
                stop: Some(held), ..
            }) => (**held).clone(),
            ExecutionPlacement::Home(HomeExecution::Managed { stop: None, .. }) => {
                let cwd = workspace
                    .worktree_path
                    .as_deref()
                    .ok_or(CoordinatorError::IncompleteWorkspace("worktree"))?;
                let scope = self.worker.capture_home_scope(&workspace.id, cwd).await.map_err(|error| {
                    warn!(%error, "could not capture the owned home executor scope");
                    blocked("cannot verify the owned home executor; start it on the home and retry when idle")
                })?;
                self.store
                    .begin_home_assignment_stop(&workspace.id, old, &scope)?
            }
            _ => return Err(StoreError::RemoteWorkerConflict.into()),
        };
        if !held.confirmed {
            match self
                .worker
                .stop_held_home_scope(&workspace.id, &held.scope)
                .await
            {
                Ok(ScopeObservation::Stopped) => (),
                Ok(_) => return Err(StoreError::HomeExecutionStopPending.into()),
                Err(error) => {
                    warn!(%error, "could not confirm the held home executor stopped");
                    return Err(StoreError::HomeExecutionStopPending.into());
                }
            }
            self.store
                .confirm_home_assignment_stop(&workspace.id, &held.scope)?;
            held.confirmed = true;
        }
        let ExecutionPlacement::Home(HomeExecution::Managed { stop, .. }) = &mut old.placement
        else {
            unreachable!("only checked home execution can reach this point")
        };
        *stop = Some(Box::new(held));
        Ok(())
    }
}
