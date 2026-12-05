use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::json;
use uuid::Uuid;

use super::{Coordinator, CoordinatorError, NativeThread, WorkerError, validate_non_empty};
use crate::domain::clients::{ClientMetadata, WorkspaceClient};
use crate::domain::{
    CodexThreadStatus, ContextMode, EventKind, EventSource, Workspace, WorkspaceAvailability,
    WorkspaceLifecycle,
};
use crate::profile::load_profile;
use crate::protocol::{
    HomeJumpAttachParams, HomeWorkspaceSelection, RepositoryScope, WorkspaceAttachAdoptParams,
    WorkspaceAttachAdoptResult, WorkspaceAttachLaunch, WorkspaceAttachParams,
    WorkspaceAttachReleaseParams, WorkspaceAttachReleaseResult, WorkspaceAttachRenewParams,
    WorkspaceAttachRenewResult, WorkspaceAttachResult, WorkspaceExecutionEnvironment,
};
use crate::store::{EventDraft, NewThreadBinding};

mod catalog;
mod temporary;

const JUMP_LEASE_TTL: Duration = Duration::from_secs(30);

#[cfg(test)]
mod tests;

struct JumpLease {
    workspace_id: String,
    client: WorkspaceClient,
    expires_at: Instant,
    // Adoption may extend authority, but only a heartbeat extends presence.
    client_expires_at: Instant,
    candidate_thread_id: Option<String>,
    pending_adoption: bool,
    adoption_in_flight: bool,
    release_requested: bool,
    remote_environment: Option<String>,
}

pub(super) struct JumpLeaseRegistry {
    leases: HashMap<String, JumpLease>,
    ttl: Duration,
}

impl Default for JumpLeaseRegistry {
    fn default() -> Self {
        Self {
            leases: HashMap::new(),
            ttl: JUMP_LEASE_TTL,
        }
    }
}

impl JumpLeaseRegistry {
    fn acquire(
        &mut self,
        workspace_id: &str,
        pending_adoption: bool,
        metadata: Option<ClientMetadata>,
    ) -> Result<String, CoordinatorError> {
        self.acquire_with_environment(workspace_id, pending_adoption, metadata, None)
    }

    fn acquire_with_environment(
        &mut self,
        workspace_id: &str,
        pending_adoption: bool,
        metadata: Option<ClientMetadata>,
        remote_environment: Option<String>,
    ) -> Result<String, CoordinatorError> {
        self.prune();
        if self.leases.values().any(|lease| {
            lease.workspace_id == workspace_id && (pending_adoption || lease.pending_adoption)
        }) {
            return Err(CoordinatorError::WorkspaceAttachInProgress);
        }
        let id = Uuid::new_v4().to_string();
        let expires_at = Instant::now() + self.ttl;
        self.leases.insert(
            id.clone(),
            JumpLease {
                workspace_id: workspace_id.to_owned(),
                client: WorkspaceClient {
                    id: Uuid::new_v4().to_string(),
                    metadata: metadata.unwrap_or_default(),
                },
                expires_at,
                client_expires_at: expires_at,
                candidate_thread_id: None,
                pending_adoption,
                adoption_in_flight: false,
                release_requested: false,
                remote_environment,
            },
        );
        Ok(id)
    }

    fn clients(&mut self, workspace_id: &str) -> Vec<WorkspaceClient> {
        self.prune();
        let now = Instant::now();
        let mut clients: Vec<_> = self
            .leases
            .values()
            .filter(|lease| {
                lease.workspace_id == workspace_id
                    && lease.client_expires_at > now
                    && !lease.release_requested
            })
            .map(|lease| lease.client.clone())
            .collect();
        clients.sort_by(|left, right| left.id.cmp(&right.id));
        clients
    }

    fn begin_adoption(
        &mut self,
        workspace_id: &str,
        lease_id: &str,
        thread_id: &str,
    ) -> Result<(), CoordinatorError> {
        self.prune();
        let lease = self
            .leases
            .get_mut(lease_id)
            .filter(|lease| lease.workspace_id == workspace_id && lease.pending_adoption)
            .ok_or(CoordinatorError::InvalidWorkspaceAttachLease)?;
        if lease
            .candidate_thread_id
            .as_deref()
            .is_some_and(|candidate| candidate != thread_id)
        {
            return Err(CoordinatorError::InvalidWorkspaceAttachLease);
        }
        if lease.adoption_in_flight {
            return Err(CoordinatorError::WorkspaceAttachInProgress);
        }
        lease.candidate_thread_id = Some(thread_id.to_owned());
        lease.adoption_in_flight = true;
        lease.expires_at = Instant::now() + self.ttl;
        Ok(())
    }

    fn finish_adoption(
        &mut self,
        workspace_id: &str,
        lease_id: &str,
        bound: bool,
    ) -> Result<(), CoordinatorError> {
        let remove = {
            let lease = self
                .leases
                .get_mut(lease_id)
                .filter(|lease| lease.workspace_id == workspace_id && lease.adoption_in_flight)
                .ok_or(CoordinatorError::InvalidWorkspaceAttachLease)?;
            lease.adoption_in_flight = false;
            if bound {
                lease.pending_adoption = false;
            }
            if lease.release_requested {
                true
            } else {
                lease.expires_at = Instant::now() + self.ttl;
                false
            }
        };
        if remove {
            self.leases.remove(lease_id);
        }
        Ok(())
    }

    fn reconcile_bound(
        &mut self,
        workspace_id: &str,
        lease_id: &str,
    ) -> Result<(), CoordinatorError> {
        self.prune();
        let Some(lease) = self.leases.get(lease_id) else {
            // Durable thread binding is the authority after adoption. A retry
            // may arrive after the completing request lost its response or
            // after its client released the now-unnecessary presence lease.
            return Ok(());
        };
        if lease.workspace_id != workspace_id {
            return Err(CoordinatorError::InvalidWorkspaceAttachLease);
        }
        if lease.adoption_in_flight {
            self.finish_adoption(workspace_id, lease_id, true)
        } else {
            let release_requested = lease.release_requested;
            if release_requested {
                self.leases.remove(lease_id);
            } else {
                let lease = self.leases.get_mut(lease_id).expect("checked lease");
                lease.pending_adoption = false;
                lease.expires_at = Instant::now() + self.ttl;
            }
            Ok(())
        }
    }

    fn reject_active(&mut self, workspace_id: &str) -> Result<(), CoordinatorError> {
        self.prune();
        if self
            .leases
            .values()
            .any(|lease| lease.workspace_id == workspace_id)
        {
            Err(CoordinatorError::WorkspaceAttachInProgress)
        } else {
            Ok(())
        }
    }

    fn reject_pending_adoption(&mut self, workspace_id: &str) -> Result<(), CoordinatorError> {
        self.prune();
        if self
            .leases
            .values()
            .any(|lease| lease.workspace_id == workspace_id && lease.pending_adoption)
        {
            Err(CoordinatorError::WorkspaceAttachInProgress)
        } else {
            Ok(())
        }
    }

    fn renew(
        &mut self,
        workspace_id: &str,
        lease_id: &str,
    ) -> Result<Option<String>, CoordinatorError> {
        self.prune();
        let lease = self
            .leases
            .get_mut(lease_id)
            .filter(|lease| lease.workspace_id == workspace_id)
            .ok_or(CoordinatorError::InvalidWorkspaceAttachLease)?;
        lease.expires_at = Instant::now() + self.ttl;
        lease.client_expires_at = lease.expires_at;
        Ok(lease.remote_environment.clone())
    }

    fn release(&mut self, workspace_id: &str, lease_id: &str) -> Result<(), CoordinatorError> {
        self.prune();
        match self.leases.get(lease_id) {
            Some(lease) if lease.workspace_id != workspace_id => {
                return Err(CoordinatorError::InvalidWorkspaceAttachLease);
            }
            Some(lease) if lease.adoption_in_flight => {
                self.leases
                    .get_mut(lease_id)
                    .expect("checked lease")
                    .release_requested = true;
            }
            Some(_) => {
                self.leases.remove(lease_id);
            }
            None if self
                .leases
                .values()
                .any(|lease| lease.workspace_id == workspace_id) =>
            {
                return Err(CoordinatorError::InvalidWorkspaceAttachLease);
            }
            None => {}
        }
        Ok(())
    }

    fn prune(&mut self) {
        let now = Instant::now();
        self.leases
            .retain(|_, lease| lease.adoption_in_flight || lease.expires_at > now);
    }

    fn clear(&mut self) {
        self.leases.retain(|_, lease| {
            if lease.adoption_in_flight {
                lease.release_requested = true;
                true
            } else {
                false
            }
        });
    }
}

enum AttachTarget<'a> {
    Reference {
        scope: &'a RepositoryScope,
        workspace: &'a str,
    },
    Selected(&'a HomeWorkspaceSelection),
}

impl Coordinator {
    pub(crate) async fn attach_workspace(
        &self,
        params: WorkspaceAttachParams,
    ) -> Result<WorkspaceAttachResult, CoordinatorError> {
        self.attach_target(
            AttachTarget::Reference {
                scope: &params.scope,
                workspace: &params.workspace,
            },
            params.client,
        )
        .await
    }

    pub(crate) async fn home_jump_attach(
        &self,
        params: HomeJumpAttachParams,
    ) -> Result<WorkspaceAttachResult, CoordinatorError> {
        self.attach_target(
            AttachTarget::Selected(&params.selection),
            Some(params.client),
        )
        .await
    }

    fn resolve_attach_target(
        &self,
        target: &AttachTarget<'_>,
    ) -> Result<Workspace, CoordinatorError> {
        match target {
            AttachTarget::Reference { scope, workspace } => {
                self.resolve_workspace(scope, workspace)
            }
            AttachTarget::Selected(selection) => self.resolve_home_selection(selection),
        }
    }

    async fn attach_target(
        &self,
        target: AttachTarget<'_>,
        client: Option<ClientMetadata>,
    ) -> Result<WorkspaceAttachResult, CoordinatorError> {
        if client.as_ref().is_some_and(|client| !client.is_valid()) {
            return Err(CoordinatorError::InvalidParams(
                "client metadata must be bounded, nonempty text without control characters"
                    .to_owned(),
            ));
        }
        let resolved = self.resolve_attach_target(&target)?;
        let repository_lock = self.repository_lock(&resolved.repository_id).await;
        let _guard = repository_lock.lock().await;
        let workspace = self.resolve_attach_target(&target)?;
        self.store.require_workspace_authority(&workspace.id)?;

        if workspace.availability != WorkspaceAvailability::Open {
            return Err(CoordinatorError::InvalidWorkspaceState {
                expected: "open",
                actual: workspace.phase,
            });
        }

        if workspace.codex_thread_id.is_some() {
            return self.resume_launch(workspace, client).await;
        }
        if workspace.lifecycle != WorkspaceLifecycle::Ready {
            return Err(CoordinatorError::InvalidWorkspaceState {
                expected: "ready",
                actual: workspace.phase,
            });
        }
        if self.has_worker_mcp(&workspace)? {
            // An empty native thread has no resumable rollout on 0.166.0.
            // Starting it here and binding it would strand this workspace.
            // The supported first-send path binds only after acceptance.
            return Err(CoordinatorError::WorkerMcpFirstSendRequired);
        }
        if self.store.remote_route(&workspace.id)?.is_some()
            || (workspace.context_mode == ContextMode::Fresh
                && self.worker.home_execution_binding().is_some())
        {
            let workspace = self.prepare_first_placed_jump(workspace).await?;
            return self.resume_launch(workspace, client).await;
        }
        if workspace.context_mode == ContextMode::Fork {
            let workspace = self.materialize_workspace_thread(workspace).await?;
            return self.resume_launch(workspace, client).await;
        }
        if workspace.context_mode != ContextMode::Fresh {
            return Err(CoordinatorError::InvalidParams(
                "only fresh or fork context can be opened in the Codex terminal UI".to_owned(),
            ));
        }

        self.validate_workspace_profile(&workspace)?;
        let thread_scoped = self.thread_scoped_attach()?;
        let execution_environment = self.prepare_attach_environment(&workspace).await?;
        let lease_id = self
            .jump_leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .acquire(&workspace.id, true, client)?;
        Ok(WorkspaceAttachResult {
            workspace,
            launch: WorkspaceAttachLaunch::Start { lease_id },
            thread_scoped,
            execution_environment,
        })
    }

    async fn prepare_first_placed_jump(
        &self,
        workspace: Workspace,
    ) -> Result<Workspace, CoordinatorError> {
        // On the pinned worker contract, the existing start/name path makes
        // an empty thread durable. Check that before binding it or handing
        // the TUI a resume ID. Managed placements never let the TUI choose
        // its own start-time execution settings, including at the home.
        let pending = self.start_fresh_workspace_thread(&workspace).await?;
        let native = self
            .read_materialized_fresh_thread(&workspace, &pending.started.id)
            .await?;
        if !native.is_some_and(|thread| thread.status == CodexThreadStatus::Idle) {
            return Err(WorkerError::InvalidThreadRead(
                "Codex did not confirm a saved, idle thread for this workspace".into(),
            )
            .into());
        }
        self.bind_materialized_fresh_thread(&workspace, &pending)
    }

    pub(crate) async fn adopt_workspace_thread(
        &self,
        params: WorkspaceAttachAdoptParams,
    ) -> Result<WorkspaceAttachAdoptResult, CoordinatorError> {
        validate_non_empty("workspaceId", &params.workspace_id)?;
        validate_non_empty("leaseId", &params.lease_id)?;
        validate_non_empty("threadId", &params.thread_id)?;
        let workspace = self
            .store
            .workspace_by_id(&params.workspace_id)?
            .ok_or_else(|| CoordinatorError::WorkspaceNotFound {
                reference: params.workspace_id.clone(),
                candidates: Vec::new(),
            })?;
        let repository_lock = self.repository_lock(&workspace.repository_id).await;
        let _guard = repository_lock.lock().await;
        let workspace = self
            .store
            .workspace_by_id(&params.workspace_id)?
            .ok_or_else(|| CoordinatorError::WorkspaceNotFound {
                reference: params.workspace_id.clone(),
                candidates: Vec::new(),
            })?;

        self.store.require_workspace_authority(&workspace.id)?;
        if let Some(bound) = workspace.codex_thread_id.as_deref() {
            if bound != params.thread_id {
                return Err(CoordinatorError::InvalidWorkspaceAttachLease);
            }
            return self.finish_adoption(workspace, &params.lease_id).await;
        }
        self.jump_leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .begin_adoption(&params.workspace_id, &params.lease_id, &params.thread_id)?;
        let result = self
            .adopt_unbound_workspace_thread(workspace, &params.thread_id)
            .await;
        match result {
            Ok(Some(workspace)) => self.finish_adoption(workspace, &params.lease_id).await,
            Ok(None) => {
                self.jump_leases
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .finish_adoption(&params.workspace_id, &params.lease_id, false)?;
                Ok(WorkspaceAttachAdoptResult::Pending)
            }
            Err(error) => {
                self.jump_leases
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .finish_adoption(&params.workspace_id, &params.lease_id, false)?;
                Err(error)
            }
        }
    }

    async fn adopt_unbound_workspace_thread(
        &self,
        workspace: Workspace,
        thread_id: &str,
    ) -> Result<Option<Workspace>, CoordinatorError> {
        validate_fresh_adoption_target(&workspace)?;
        self.validate_workspace_profile(&workspace)?;
        if self
            .read_materialized_fresh_thread(&workspace, thread_id)
            .await?
            .is_none()
        {
            return Ok(None);
        }

        self.worker
            .set_thread_name(thread_id, &workspace.name)
            .await?;
        let workspace = self
            .store
            .bind_thread_with_event(
                &workspace.id,
                WorkspaceLifecycle::Ready,
                WorkspaceLifecycle::Ready,
                NewThreadBinding {
                    thread_id: thread_id.to_owned(),
                    parent_thread_id: None,
                },
                EventDraft::workspace(
                    EventKind::AgentStarted,
                    EventSource::Codex,
                    json!({
                        "threadId": thread_id,
                        "contextMode": ContextMode::Fresh,
                        "source": "remoteTui",
                    }),
                ),
            )?
            .0;
        Ok(Some(workspace))
    }

    async fn read_materialized_fresh_thread(
        &self,
        workspace: &Workspace,
        thread_id: &str,
    ) -> Result<Option<NativeThread>, CoordinatorError> {
        let worktree = workspace
            .worktree_path
            .as_deref()
            .ok_or(CoordinatorError::IncompleteWorkspace("worktree"))?;
        let Some(native) = self
            .worker
            .find_materialized_thread(thread_id, worktree)
            .await?
        else {
            return Ok(None);
        };
        if native.id != thread_id {
            return Err(WorkerError::ThreadIdMismatch {
                expected: thread_id.to_owned(),
                actual: native.id,
            }
            .into());
        }
        if native.cwd != worktree {
            return Err(WorkerError::CwdMismatch {
                expected: worktree.to_owned(),
                actual: native.cwd,
            }
            .into());
        }
        if native.forked_from_id.is_some() {
            return Err(CoordinatorError::InvalidParams(
                "a fresh workspace cannot bind a forked thread".to_owned(),
            ));
        }
        Ok(Some(native))
    }

    async fn finish_adoption(
        &self,
        workspace: Workspace,
        lease_id: &str,
    ) -> Result<WorkspaceAttachAdoptResult, CoordinatorError> {
        self.jump_leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .reconcile_bound(&workspace.id, lease_id)?;
        let workspace = self.ensure_workspace_thread_loaded(workspace).await?;
        Ok(WorkspaceAttachAdoptResult::Bound {
            workspace: Box::new(workspace),
        })
    }

    pub(crate) async fn renew_workspace_attach(
        &self,
        params: WorkspaceAttachRenewParams,
    ) -> Result<WorkspaceAttachRenewResult, CoordinatorError> {
        validate_non_empty("workspaceId", &params.workspace_id)?;
        validate_non_empty("leaseId", &params.lease_id)?;
        self.store
            .require_workspace_authority(&params.workspace_id)?;
        let environment = self
            .jump_leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .renew(&params.workspace_id, &params.lease_id)?;
        let remote_execution_ready = match environment {
            Some(environment) => Some(
                self.worker
                    .remote_environment_ready(&params.workspace_id, &environment)
                    .await?,
            ),
            None => None,
        };
        Ok(WorkspaceAttachRenewResult {
            remote_execution_ready,
        })
    }

    pub(crate) fn release_workspace_attach(
        &self,
        params: WorkspaceAttachReleaseParams,
    ) -> Result<WorkspaceAttachReleaseResult, CoordinatorError> {
        validate_non_empty("workspaceId", &params.workspace_id)?;
        validate_non_empty("leaseId", &params.lease_id)?;
        self.jump_leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .release(&params.workspace_id, &params.lease_id)?;
        Ok(WorkspaceAttachReleaseResult {})
    }

    pub(super) fn reject_workspace_attachment(
        &self,
        workspace_id: &str,
    ) -> Result<(), CoordinatorError> {
        self.jump_leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .reject_active(workspace_id)
    }

    pub(super) fn reject_pending_adoption(
        &self,
        workspace_id: &str,
    ) -> Result<(), CoordinatorError> {
        self.jump_leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .reject_pending_adoption(workspace_id)
    }

    pub(super) fn clear_jump_leases(&self) {
        self.jump_leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    #[cfg(test)]
    pub(super) fn set_jump_lease_ttl(&self, ttl: Duration) {
        self.jump_leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .ttl = ttl;
    }

    async fn resume_launch(
        &self,
        workspace: Workspace,
        client: Option<ClientMetadata>,
    ) -> Result<WorkspaceAttachResult, CoordinatorError> {
        let thread_scoped = self.thread_scoped_attach()?;
        let workspace = self.ensure_workspace_thread_loaded(workspace).await?;
        let thread_id = workspace
            .codex_thread_id
            .clone()
            .ok_or(CoordinatorError::IncompleteWorkspace("Codex thread"))?;
        let execution_environment = self.prepare_attach_environment(&workspace).await?;
        let remote_environment = execution_environment
            .as_ref()
            .filter(|environment| environment.remote)
            .map(|environment| environment.environment_id.clone());
        let lease_id = self
            .jump_leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .acquire_with_environment(&workspace.id, false, client, remote_environment)?;
        Ok(WorkspaceAttachResult {
            execution_environment,
            thread_scoped,
            workspace,
            launch: WorkspaceAttachLaunch::Resume {
                thread_id,
                lease_id,
            },
        })
    }

    fn thread_scoped_attach(&self) -> Result<bool, CoordinatorError> {
        // Scope every lease before a transfer can reserve its first hold,
        // including leases for other local workspaces on this coordinator.
        // Saved holds/placements still need protection with the flags off.
        Ok(self.transfer_capture.is_some()
            || self.transfer_target.is_some()
            || self.transfer_keys.is_some()
            || self.worker.remote_placement_enabled()
            || self.store.has_remote_workspaces()?
            || self.store.has_workspace_transfer_holds()?)
    }

    pub(super) fn workspace_clients(&self, workspace_id: &str) -> Vec<WorkspaceClient> {
        self.jump_leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clients(workspace_id)
    }

    async fn prepare_attach_environment(
        &self,
        workspace: &Workspace,
    ) -> Result<Option<WorkspaceExecutionEnvironment>, CoordinatorError> {
        let remote = self.store.remote_route(&workspace.id)?.is_some();
        let worktree = workspace
            .worktree_path
            .as_deref()
            .ok_or(CoordinatorError::IncompleteWorkspace("worktree"))?;
        self.require_workspace_resource_policy_support(&workspace.id)?;
        let environment = self
            .worker
            .prepare_workspace_execution(&workspace.id, worktree)
            .await?;
        if remote && environment.is_none() {
            return Err(CoordinatorError::InvalidParams(
                "remote workspace environment is not available".into(),
            ));
        }
        Ok(
            environment.map(|environment| WorkspaceExecutionEnvironment {
                environment_id: environment.environment_id,
                cwd: environment.cwd,
                runtime_workspace_roots: environment.runtime_workspace_roots,
                remote,
            }),
        )
    }

    fn validate_workspace_profile(&self, workspace: &Workspace) -> Result<(), CoordinatorError> {
        let current = load_profile(&workspace.profile.name, &self.codex_home)?;
        if super::recovery::same_profile_source(&current.snapshot, &workspace.profile) {
            Ok(())
        } else {
            Err(CoordinatorError::ProfileChanged(
                workspace.profile.name.clone(),
            ))
        }
    }
}

fn validate_fresh_adoption_target(workspace: &Workspace) -> Result<(), CoordinatorError> {
    if workspace.lifecycle != WorkspaceLifecycle::Ready {
        return Err(CoordinatorError::InvalidWorkspaceState {
            expected: "ready",
            actual: workspace.phase,
        });
    }
    if workspace.context_mode != ContextMode::Fresh {
        return Err(CoordinatorError::InvalidParams(
            "only a fresh workspace may adopt a TUI-created thread".to_owned(),
        ));
    }
    Ok(())
}
