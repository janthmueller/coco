use super::*;

impl WorkspaceExecutors {
    pub(in crate::daemon) fn home_binding(&self) -> Option<String> {
        self.inner.containment.home_binding()
    }

    /// Assignment can explicitly retry the saved, nonreusable scope after a
    /// restart. Only the held identity is considered; the entry may be gone.
    pub(in crate::daemon) async fn stop_held_home_scope(
        &self,
        workspace: &str,
        expected: &ScopeIdentity,
    ) -> Result<ScopeObservation, WorkspaceExecutionError> {
        let id = workspace.to_owned();
        let expected = expected.clone();
        self.mutate(workspace, move |inner, mut entry| async move {
            if entry
                .runtime
                .as_ref()
                .is_some_and(|runtime| runtime.containment.unit() != Some(expected.unit.as_str()))
            {
                return Ok(ScopeObservation::Replaced);
            }
            let observation = inner
                .containment
                .stop_held_home_scope(&id, &expected)
                .await?;
            if observation == ScopeObservation::Stopped
                && let Some(runtime) = entry.runtime.take()
            {
                runtime.stderr_task.abort();
                let _ = runtime.stderr_task.await;
            }
            Ok(observation)
        })
        .await
    }

    pub(in crate::daemon) async fn capture_transfer_stop(
        &self,
        workspace: &str,
        cwd: &Path,
    ) -> Result<ScopeIdentity, WorkspaceExecutionError> {
        let _live = self.begin_operation().await?;
        let slot = self
            .existing_entry(workspace)
            .await
            .ok_or(WorkspaceExecutionError::TransferScopeChanged)?;
        let mut slot = slot.lock().await;
        let runtime = slot
            .runtime
            .as_mut()
            .filter(|runtime| runtime.cwd == cwd)
            .ok_or(WorkspaceExecutionError::TransferScopeChanged)?;
        runtime.capture_transfer_stop().await
    }

    pub(in crate::daemon) async fn stop_owned_transfer_scope(
        &self,
        workspace: &str,
        expected: &ScopeIdentity,
    ) -> Result<(), WorkspaceExecutionError> {
        let expected = expected.clone();
        self.mutate(workspace, move |_, mut slot| async move {
            let runtime = slot
                .runtime
                .as_mut()
                .ok_or(WorkspaceExecutionError::TransferScopeChanged)?;
            if runtime.capture_transfer_stop().await? != expected {
                return Err(WorkspaceExecutionError::TransferScopeChanged);
            }
            let runtime = slot
                .runtime
                .take()
                .expect("exact runtime just checked under its slot");
            // One submission from the live owner only. After a lost reply,
            // a generic registry cleanup must not retry the unit by name.
            let stopped = runtime.containment.stop().await;
            runtime.stderr_task.abort();
            let _ = runtime.stderr_task.await;
            stopped?;
            Ok(())
        })
        .await
    }

    pub(in crate::daemon) async fn observe_transfer_stop(
        &self,
        workspace: &str,
        identity: &ScopeIdentity,
    ) -> Result<ScopeObservation, WorkspaceExecutionError> {
        Ok(self
            .inner
            .containment
            .observe_transfer_stop(workspace, identity)
            .await?)
    }
}

impl ManagedExecServer {
    async fn capture_transfer_stop(&mut self) -> Result<ScopeIdentity, WorkspaceExecutionError> {
        if self
            .child
            .try_wait()
            .map_err(WorkspaceExecutionError::ProcessInspection)?
            .is_some()
        {
            return Err(WorkspaceExecutionError::TransferScopeChanged);
        }
        Ok(self.containment.capture_transfer_stop().await?)
    }
}
