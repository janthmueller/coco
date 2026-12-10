//! Coordinator-owned execution route. Remote bindings never silently select a
//! local executor, and an old registered generation isn't adopted on restart.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tokio::sync::watch::Receiver;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

use crate::codex::CodexClient;
use crate::coordinator::{
    ExpectedWorkerCheckout, WorkerCheckoutProbe, WorkerError, WorkerExecutionEnvironment,
};
use crate::daemon::worker_agent::contract as wire;
use crate::domain::remote_worker::{Attempt, Installation, Placement, Route, Stage};
use crate::domain::runtime::{
    WorkspaceExecutorStatus, WorkspaceResourceCapabilities, WorkspaceResourceControllerStatus,
    WorkspaceRuntimeState,
};
use crate::domain::transfer_stop::{ScopeObservation, WorkerStopBoundary};
use crate::store::Store;

use super::{
    WorkerCatalog,
    bridge::{Bridge, Stream, attestation_is_live},
    files, link,
};

mod filesystem;
mod reconnect;
mod resources;

use files::ShareEvidence;
use filesystem::Filesystem;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct RemoteDiagnostic(&'static str);

#[derive(Debug, thiserror::Error)]
#[error("worker Codex does not match the required Home version")]
struct WorkerVersionMismatch {
    expected: wire::CodexVersion,
    inspecting: bool,
}

impl WorkerVersionMismatch {
    fn hint(&self) -> &'static str {
        if self.inspecting {
            return "The existing Worker runtime uses a different Codex version. Use coco runtime stop before retrying";
        }
        match self.expected {
            wire::CodexVersion::V171 => {
                "The Worker must use Codex 0.171.0 to match its Home. Run coco doctor --worker NAME"
            }
            wire::CodexVersion::V175 => {
                "The Worker must use Codex 0.175.0 to match its Home. Run coco doctor --worker NAME"
            }
        }
    }
}

const CHECK_WORKER: RemoteDiagnostic = RemoteDiagnostic(
    "The remote worker could not confirm the operation. Run coco doctor --worker NAME",
);
const CHECK_SHARE: RemoteDiagnostic = RemoteDiagnostic(
    "Could not verify the shared worktree and Git paths. Check the mounts on both hosts",
);
const CHECK_LIMITS: RemoteDiagnostic = RemoteDiagnostic(
    "The assigned Worker could not verify support for the requested limits. Check coco limits show and the Worker setup",
);

pub(in crate::daemon) fn public_error(error: anyhow::Error) -> WorkerError {
    let message = error.downcast_ref::<WorkerVersionMismatch>().map_or_else(
        || {
            error
                .downcast_ref::<RemoteDiagnostic>()
                .unwrap_or(&CHECK_WORKER)
                .0
        },
        WorkerVersionMismatch::hint,
    );
    WorkerError::RemoteExecution {
        message,
        source: error.into_boxed_dyn_error(),
    }
}

#[cfg(test)]
mod tests;

#[derive(Clone)]
pub(in crate::daemon) struct RemoteExecutors(Arc<State>);

impl std::fmt::Debug for RemoteExecutors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteExecutors").finish_non_exhaustive()
    }
}

struct State {
    store: Arc<Store>,
    catalog: Arc<WorkerCatalog>,
    client: CodexClient,
    root: PathBuf,
    enabled: bool,
    entries: Mutex<HashMap<String, Slot>>,
    filesystem: Filesystem,
    resources: resources::Sampler,
}

type Slot = Arc<WorkspaceSlot>;

#[derive(Default)]
struct WorkspaceSlot {
    running: Mutex<Option<Running>>,
    // Kept separately from running: reconnect holds that lock across I/O.
    // Writers publish/retire under the operation lock; readers never await.
    link: std::sync::Mutex<Option<ObservedLink>>,
    filesystem: Arc<Mutex<()>>,
}

struct ObservedLink {
    route: Route,
    attestation: Receiver<bool>,
}

impl WorkspaceSlot {
    fn publish_link(&self, link: Option<ObservedLink>) {
        *self
            .link
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = link;
    }

    async fn retire(&self, running: &mut Option<Running>) {
        self.publish_link(None);
        if let Some(running) = running.take() {
            running.retire().await;
        }
    }
}

struct Running {
    attempt: Attempt,
    placement: Placement,
    bridge: Bridge,
    stream: Option<Stream>,
    environment: WorkerExecutionEnvironment,
}

impl Running {
    fn matches(&self, route: &Route) -> bool {
        route.attempt == Some(self.attempt) && route.placement == self.placement
    }

    fn ready(&self) -> bool {
        self.stream.as_ref().is_some_and(Stream::live)
    }

    async fn retire(self) {
        self.bridge.retire().await;
    }
}

impl RemoteExecutors {
    pub(in crate::daemon) async fn diagnose_checkout(
        &self,
        placement: &Placement,
        checkout: Option<ExpectedWorkerCheckout<'_>>,
    ) -> WorkerCheckoutProbe {
        self.0.catalog.diagnose_checkout(placement, checkout).await
    }

    pub(in crate::daemon) fn new(
        store: Arc<Store>,
        catalog: Arc<WorkerCatalog>,
        client: CodexClient,
        root: PathBuf,
        enabled: bool,
    ) -> Self {
        Self(Arc::new(State {
            store,
            catalog,
            client,
            root,
            enabled,
            entries: Mutex::new(HashMap::new()),
            filesystem: Filesystem::default(),
            resources: resources::Sampler::default(),
        }))
    }

    pub(in crate::daemon) fn enabled(&self) -> bool {
        self.0.enabled
    }

    pub(in crate::daemon) fn select(&self, name: &str) -> Option<Installation> {
        if !self.enabled() {
            return None;
        }
        self.0.catalog.installation(name)
    }

    pub(in crate::daemon) fn installations_with_id(&self, id: Uuid) -> Vec<Installation> {
        if !self.enabled() {
            return Vec::new();
        }
        self.0.catalog.installations_with_id(id)
    }

    pub(in crate::daemon) fn placed(&self, workspace: &str) -> Result<bool> {
        Ok(self.0.store.remote_route(workspace)?.is_some())
    }

    pub(in crate::daemon) async fn resource_policy_status(
        &self,
        workspace: &str,
    ) -> Result<WorkspaceResourceControllerStatus> {
        let state = &self.0;
        let route = state
            .store
            .remote_route(workspace)?
            .context("remote binding disappeared")?;
        let observation = if state.enabled {
            match Target::new(state, workspace, &route.placement) {
                Ok(target) => target
                    .observe_policy(route.attempt.filter(|a| a.stage.requires_stop()))
                    .await
                    .ok(),
                Err(_) => None,
            }
        } else {
            None
        };
        // A stop or reassignment can race this read. Never show limits as
        // applied to a different generation merely because the same Worker replied.
        if let Some(observation) = observation
            && state.store.remote_route(workspace)?.as_ref() == Some(&route)
        {
            return Ok(observation);
        }
        Ok(WorkspaceResourceControllerStatus {
            capabilities: WorkspaceResourceCapabilities::unavailable(),
            runtime_state: WorkspaceRuntimeState::Unconfirmed,
            applied_policy: None,
        })
    }

    pub(in crate::daemon) fn observe_executor(
        &self,
        workspace: &str,
        route: &Route,
    ) -> WorkspaceExecutorStatus {
        use WorkspaceExecutorStatus::{Connected, Disconnected, Unconfirmed, Unknown};

        match route.attempt.map(|attempt| attempt.stage) {
            None | Some(Stage::Planned) => return WorkspaceExecutorStatus::Inactive,
            Some(Stage::Stopped) => return WorkspaceExecutorStatus::Stopped,
            Some(Stage::Requested | Stage::Registered) => {}
        }
        let Ok(entries) = self.0.entries.try_lock() else {
            return Unknown;
        };
        let Some(slot) = entries.get(workspace).cloned() else {
            return Unconfirmed;
        };
        drop(entries);
        let Ok(observation) = slot.link.try_lock() else {
            return Unknown;
        };
        if let Some(link) = observation.as_ref() {
            return if link.route != *route {
                Unknown
            } else if attestation_is_live(&link.attestation) {
                Connected
            } else {
                Disconnected
            };
        }
        drop(observation);
        if slot.running.try_lock().is_ok() {
            Unconfirmed
        } else {
            Unknown
        }
    }

    pub(in crate::daemon) fn admit_home_execution(
        &self,
        workspace: &str,
        binding: Option<&str>,
    ) -> Result<Option<Uuid>> {
        Ok(self.0.store.admit_home_execution(workspace, binding)?)
    }

    pub(in crate::daemon) async fn check_assignment_target(
        &self,
        workspace: &str,
        installation: &Installation,
        cwd: &Path,
        common_dir: &Path,
    ) -> Result<()> {
        let state = &self.0;
        ensure!(
            state.enabled && state.codex_version().is_some(),
            CHECK_WORKER
        );
        let alias = state
            .catalog
            .target(&installation.name, installation.id)
            .context(CHECK_WORKER)?;
        let slot = state.slot(workspace).await;
        let evidence = ShareEvidence {
            paths: wire::SharedPaths {
                worktree: cwd.to_owned(),
                common_dir: common_dir.to_owned(),
            },
            worker: installation.id,
            nonce: Uuid::new_v4(),
        };
        let result = state.check_shared_files(&slot, &alias, &evidence).await;
        state.filesystem.cleanup(move || evidence.clear());
        result
    }

    pub(in crate::daemon) async fn ready(
        &self,
        workspace: &str,
        environment_id: &str,
    ) -> Result<bool> {
        let state = &self.0;
        let Some(slot) = state.entries.lock().await.get(workspace).cloned() else {
            return Ok(false);
        };
        let Ok(active) = slot.running.try_lock() else {
            // Lease renewal is observation only. Do not wait on or start a
            // probe or stop, including in a relay's pre-forward admission.
            return Ok(false);
        };
        let Some(running) = active.as_ref() else {
            return Ok(false);
        };
        Ok(state.enabled
            && running.environment.environment_id == environment_id
            && running.ready()
            && state
                .store
                .remote_route(workspace)?
                .is_some_and(|route| running.matches(&route)))
    }

    pub(in crate::daemon) async fn ensure(
        &self,
        workspace: &str,
        cwd: &Path,
    ) -> Result<Option<WorkerExecutionEnvironment>> {
        let state = &self.0;
        // The only local fallback is absence of a remote assignment.
        if !self.placed(workspace)? {
            return Ok(None);
        }
        ensure!(
            state.enabled,
            RemoteDiagnostic("Experimental remote execution is disabled")
        );
        let slot = state.slot(workspace).await;
        let mut active = slot.running.lock().await;
        let route = state
            .store
            .remote_route(workspace)?
            .context("remote binding disappeared")?;
        let target = Target::new(state, workspace, &route.placement)?;
        state
            .verify_checkout(&slot, workspace, cwd, &route.placement)
            .await?;
        ensure!(
            state.codex_version().is_some(),
            "App Server version not verified for remote execution"
        );
        let attempt = state.store.plan_remote_attempt(workspace)?;
        if attempt.stage == Stage::Registered {
            let running = active.as_mut().filter(|running| running.matches(&route))
                .context(RemoteDiagnostic("The saved remote executor is detached. Confirm its stop with coco runtime stop"))?;
            if !running.ready() {
                state.reconnect(workspace, &slot, running).await?;
            }
            return Ok(Some(running.environment.clone()));
        }
        ensure!(active.is_none(), "another remote runtime is still attached");
        let running = target.connect(&slot, attempt).await?;
        let environment = running.environment.clone();
        state.watch_loss(workspace, &slot, &running);
        *active = Some(running);
        Ok(Some(environment))
    }

    pub(in crate::daemon) async fn stop(&self, workspace: &str) -> Result<bool> {
        if !self.placed(workspace)? {
            return Ok(false);
        }
        let state = &self.0;
        let slot = state.slot(workspace).await;
        let mut active = slot.running.lock().await;
        let route = state
            .store
            .remote_route(workspace)?
            .context("remote binding disappeared")?;
        // Retire the endpoint before issuing Stop. Even a lost stop receipt
        // must not let a reconnect reuse this in-memory ownership.
        slot.retire(&mut active).await;
        if let Some(attempt) = route
            .attempt
            .filter(|attempt| attempt.stage.requires_stop())
        {
            Target::new(state, workspace, &route.placement)?
                .stop(attempt)
                .await?;
        }
        Ok(true)
    }

    pub(in crate::daemon) async fn stop_lost(
        &self,
        workspace: &str,
        reviewed: Attempt,
    ) -> Result<WorkerExecutionEnvironment, WorkerError> {
        let state = &self.0;
        if !state.enabled {
            return Err(WorkerError::RuntimeStopBlocked(
                "experimental remote placement must be enabled",
            ));
        }
        let slot = state.slot(workspace).await;
        let mut active = slot.running.lock().await;
        let route = state
            .store
            .remote_route(workspace)
            .map_err(WorkerError::runtime)?
            .ok_or(WorkerError::RuntimeStopBlocked(
                "worker placement no longer exists",
            ))?;
        let Some(attempt) = route.attempt.filter(|attempt| *attempt == reviewed) else {
            return Err(WorkerError::RuntimeStopBlocked(
                "the reviewed worker generation changed",
            ));
        };
        if active
            .as_ref()
            .is_some_and(|running| !running.matches(&route) || running.ready())
        {
            return Err(WorkerError::RuntimeStopBlocked(
                "the worker is still connected; only lost runtimes can be stopped here",
            ));
        }
        let environment = selected_environment(&route.placement, attempt);
        if attempt.stage == Stage::Stopped {
            return Ok(environment);
        }
        if !attempt.stage.requires_stop() {
            return Err(WorkerError::RuntimeStopBlocked(
                "no dispatched remote generation to stop",
            ));
        }
        slot.retire(&mut active).await;
        let result = match Target::new(state, workspace, &route.placement) {
            Ok(target) => target.stop(attempt).await,
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            tracing::warn!(workspace_id = workspace, %error, "could not confirm exact worker stop");
            return Err(WorkerError::RuntimeStopUnconfirmed);
        }
        Ok(environment)
    }

    pub(in crate::daemon) async fn observe_transfer_stop(
        &self,
        workspace: &str,
        boundary: &WorkerStopBoundary,
    ) -> Result<ScopeObservation> {
        let (_, target) = self.transfer_target(workspace, boundary)?;
        let response = target
            .request(wire::Action::InspectStop {
                attempt: target.wire_attempt(boundary.attempt),
            })
            .await?;
        // A different local route cannot make this inspection authoritative.
        self.transfer_target(workspace, boundary)?;
        match response {
            wire::Response::Runtime {
                phase: wire::Phase::Stopped,
                port: None,
            } => Ok(ScopeObservation::Stopped),
            wire::Response::Runtime { port: None, .. }
                if boundary.attempt.stage != Stage::Stopped =>
            {
                Ok(ScopeObservation::Running)
            }
            _ => Ok(ScopeObservation::Unconfirmed),
        }
    }

    pub(in crate::daemon) async fn stop_for_transfer(
        &self,
        workspace: &str,
        boundary: &WorkerStopBoundary,
    ) -> Result<()> {
        let slot = self.0.slot(workspace).await;
        let mut active = slot.running.lock().await;
        let (route, target) = self.transfer_target(workspace, boundary)?;
        ensure!(
            active
                .as_ref()
                .is_none_or(|running| running.matches(&route)),
            "a different worker attempt owns the bridge"
        );
        slot.retire(&mut active).await;
        let attempt = route
            .attempt
            .context("the pinned worker attempt disappeared")?;
        if attempt.stage.requires_stop() {
            target.request_stop(attempt).await?;
            target.cleanup(attempt, true);
        }
        // The transfer journal records the stopped stage only after a
        // separate, exact worker observation, not from this dispatch result.
        Ok(())
    }

    fn transfer_target<'a>(
        &'a self,
        workspace: &'a str,
        boundary: &'a WorkerStopBoundary,
    ) -> Result<(Route, Target<'a>)> {
        let state = &self.0;
        ensure!(
            state.enabled
                && state.client.server_version() == Some(wire::CodexVersion::V171.release()),
            CHECK_WORKER
        );
        let route = state
            .store
            .remote_route(workspace)?
            .filter(|route| boundary.matches(route))
            .context("the pinned worker route changed")?;
        Ok((route, Target::new(state, workspace, &boundary.placement)?))
    }
}

fn selected_environment(placement: &Placement, attempt: Attempt) -> WorkerExecutionEnvironment {
    WorkerExecutionEnvironment {
        environment_id: format!("coco-remote-{}", attempt.ticket.simple()),
        cwd: placement.worktree.clone(),
        runtime_workspace_roots: vec![placement.worktree.clone()],
    }
}

impl State {
    fn codex_version(&self) -> Option<wire::CodexVersion> {
        wire::CodexVersion::from_release(self.client.server_version())
    }

    async fn check_shared_files(
        &self,
        slot: &Slot,
        alias: &str,
        evidence: &ShareEvidence,
    ) -> Result<()> {
        let prepare = evidence.clone();
        self.filesystem
            .check(&slot.filesystem, move || prepare.prepare())
            .await
            .context(CHECK_SHARE)?;
        let response = link::request(
            alias,
            evidence.worker,
            wire::Action::CheckShare {
                paths: evidence.paths.clone(),
                nonce: evidence.nonce,
            },
        )
        .await
        .context(CHECK_SHARE)?;
        ensure!(
            matches!(response, wire::Response::SharedPathsSeen),
            CHECK_SHARE
        );
        let verify = evidence.clone();
        self.filesystem
            .check(&slot.filesystem, move || verify.verify())
            .await
            .context(CHECK_SHARE)
    }

    fn cleanup_attempt(&self, placement: &Placement, attempt: Attempt, remove_bearer: bool) {
        let root = self.root.clone();
        let evidence = share_evidence(placement, attempt.witness);
        self.filesystem.cleanup(move || {
            if remove_bearer {
                files::clear_bearer(&root, attempt);
            }
            evidence.clear();
        });
    }

    async fn slot(&self, workspace: &str) -> Slot {
        self.entries
            .lock()
            .await
            .entry(workspace.to_owned())
            .or_default()
            .clone()
    }

    async fn verify_checkout(
        &self,
        slot: &Slot,
        workspace: &str,
        cwd: &Path,
        placement: &Placement,
    ) -> Result<()> {
        let saved = self
            .store
            .workspace_by_id(workspace)?
            .context("workspace missing")?;
        let repo = self
            .store
            .repository_by_id(&saved.repository_id)?
            .context("repository missing")?;
        ensure!(
            saved.worktree_path.as_deref() == Some(cwd)
                && cwd == placement.worktree
                && repo.git_common_dir == placement.common_dir,
            CHECK_SHARE
        );
        let worktree = cwd.to_owned();
        let common_dir = placement.common_dir.clone();
        self.filesystem
            .check(&slot.filesystem, move || {
                ensure!(
                    worktree.canonicalize()? == worktree
                        && common_dir.canonicalize()? == common_dir,
                    "workspace paths changed since remote placement"
                );
                Ok(())
            })
            .await
            .context(CHECK_SHARE)
    }
}

struct Target<'a> {
    state: &'a State,
    workspace: &'a str,
    id: Uuid,
    placement: &'a Placement,
    alias: String,
}

impl<'a> Target<'a> {
    fn new(state: &'a State, workspace: &'a str, placement: &'a Placement) -> Result<Self> {
        let alias = state
            .catalog
            .target(&placement.name, placement.worker)
            .context(RemoteDiagnostic(
                "The workspace's pinned worker installation is not configured",
            ))?;
        Ok(Self {
            state,
            workspace,
            id: Uuid::parse_str(workspace)?,
            placement,
            alias,
        })
    }

    fn wire_attempt(&self, attempt: Attempt) -> wire::Attempt {
        wire::Attempt {
            worker: self.placement.worker,
            coordinator: self.placement.coordinator,
            workspace: self.id,
            generation: attempt.generation,
            ticket: attempt.ticket,
        }
    }

    async fn request(&self, action: wire::Action) -> Result<wire::Response> {
        link::request(&self.alias, self.placement.worker, action)
            .await
            .context(CHECK_WORKER)
    }

    async fn request_execution(&self, action: wire::Action) -> Result<wire::Response> {
        let expected = self.state.codex_version().context(CHECK_WORKER)?;
        let inspecting = matches!(action, wire::Action::Inspect { .. });
        match link::request_version(&self.alias, self.placement.worker, action, expected).await {
            Err(link::Error::Rejected(wire::Rejection::CodexVersionMismatch)) => {
                Err(WorkerVersionMismatch {
                    expected,
                    inspecting,
                }
                .into())
            }
            result => result.context(CHECK_WORKER),
        }
    }

    async fn observe_policy(
        &self,
        attempt: Option<Attempt>,
    ) -> Result<WorkspaceResourceControllerStatus> {
        match self
            .request(wire::Action::ObserveResourcePolicy {
                attempt: attempt.map(|attempt| self.wire_attempt(attempt)),
            })
            .await?
        {
            wire::Response::ResourcePolicyObserved { status } => Ok(status),
            _ => anyhow::bail!("Worker did not report resource policy support"),
        }
    }

    async fn reserve(&self, slot: &Slot, attempt: Attempt, bearer: &str) -> Result<()> {
        let evidence = share_evidence(self.placement, attempt.witness);
        self.state
            .check_shared_files(slot, &self.alias, &evidence)
            .await?;
        let response = self
            .request_execution(wire::Action::Reserve {
                attempt: self.wire_attempt(attempt),
                spec: wire::LaunchSpec {
                    paths: evidence.paths,
                    witness: attempt.witness,
                    auth_sha256: hex::encode(Sha256::digest(bearer.as_bytes())),
                    resource_policy: None,
                    codex_version: wire::CodexVersion::default(),
                },
            })
            .await?;
        ensure!(
            matches!(
                response,
                wire::Response::Runtime {
                    phase: wire::Phase::Reserved,
                    port: None
                }
            ),
            "worker reservation unconfirmed"
        );
        Ok(())
    }

    async fn connect(&self, slot: &Slot, mut attempt: Attempt) -> Result<Running> {
        let root = self.state.root.clone();
        let token = self
            .state
            .filesystem
            .check(&slot.filesystem, move || files::bearer(&root, attempt))
            .await?;
        let key = self.wire_attempt(attempt);
        let snapshot = self.state.store.workspace_resource_policy(self.workspace)?;
        let limited = !snapshot.policy.is_empty();
        if attempt.stage == Stage::Planned {
            if limited {
                let status = self.observe_policy(None).await.context(CHECK_LIMITS)?;
                let unsupported = status.capabilities.unsupported_fields(&snapshot.policy);
                ensure!(unsupported.is_empty(), CHECK_LIMITS);
            }
            self.reserve(slot, attempt, &token).await?;
            attempt = self.state.store.request_remote_start(
                self.workspace,
                attempt,
                snapshot.revision,
            )?;
            // Commit before dispatch. Both success and loss are resolved by
            // exact inspection, not by sending Start again.
            let _ = self
                .request_execution(wire::Action::Start {
                    attempt: key,
                    resource_policy: limited.then_some(snapshot),
                })
                .await;
        }
        let ready = self.await_ready(key).await;
        if limited {
            ready.context(RemoteDiagnostic(
                "Worker start with limits was not confirmed. Use coco runtime stop before changing limits or retrying",
            ))?;
        } else {
            ready?;
        }
        let bridge = Bridge::bind(self.alias.to_owned(), key).await?;
        let environment = selected_environment(self.placement, attempt);
        let stream = self.register(&bridge, &environment, &token).await?;
        let attempt =
            self.state
                .store
                .advance_remote_attempt(self.workspace, attempt, Stage::Registered)?;
        self.cleanup(attempt, false);
        Ok(Running {
            attempt,
            placement: self.placement.clone(),
            bridge,
            stream: Some(stream),
            environment,
        })
    }

    async fn await_ready(&self, key: wire::Attempt) -> Result<()> {
        timeout(Duration::from_secs(12), async {
            loop {
                match self
                    .request_execution(wire::Action::Inspect { attempt: key })
                    .await?
                {
                    wire::Response::Runtime {
                        phase: wire::Phase::Admitted,
                        port: Some(1..=u16::MAX),
                    } => return Ok(()),
                    wire::Response::Runtime {
                        phase: wire::Phase::Reserved | wire::Phase::Admitted,
                        port: None,
                    } => sleep(Duration::from_millis(300)).await,
                    _ => anyhow::bail!("the exact remote executor is not confirmed live"),
                }
            }
        })
        .await
        .context(RemoteDiagnostic(
            "Worker start is unconfirmed; use coco runtime stop to recover the same attempt",
        ))?
    }

    async fn register(
        &self,
        bridge: &Bridge,
        env: &WorkerExecutionEnvironment,
        token: &str,
    ) -> Result<Stream> {
        let stream = bridge.grant()?;
        let result = timeout(
            Duration::from_secs(6),
            self.state.client.request(
                "environment/add",
                json!({
                    "environmentId": env.environment_id, "execServerUrl": bridge.endpoint(),
                    "authBearerToken": token, "connectTimeoutMs": 6000,
                }),
            ),
        )
        .await;
        ensure!(
            matches!(result, Ok(Ok(_))),
            "could not confirm the remote Codex environment"
        );
        reconnect::confirm_registration(&self.state.client, env, &stream).await?;
        Ok(stream)
    }

    async fn stop(&self, attempt: Attempt) -> Result<()> {
        self.request_stop(attempt).await?;
        let stopped =
            self.state
                .store
                .advance_remote_attempt(self.workspace, attempt, Stage::Stopped)?;
        self.cleanup(stopped, true);
        Ok(())
    }

    async fn request_stop(&self, attempt: Attempt) -> Result<()> {
        let key = self.wire_attempt(attempt);
        ensure!(
            attempt.stage.requires_stop(),
            "worker Start was not dispatched"
        );
        let response = self.request(wire::Action::Stop { attempt: key }).await?;
        ensure!(
            matches!(
                response,
                wire::Response::Runtime {
                    phase: wire::Phase::Stopped,
                    port: None
                }
            ),
            "remote executor stop unconfirmed"
        );
        Ok(())
    }

    fn cleanup(&self, attempt: Attempt, remove_bearer: bool) {
        self.state
            .cleanup_attempt(self.placement, attempt, remove_bearer);
    }
}

fn share_evidence(placement: &Placement, nonce: Uuid) -> ShareEvidence {
    ShareEvidence {
        paths: wire::SharedPaths {
            worktree: placement.worktree.clone(),
            common_dir: placement.common_dir.clone(),
        },
        worker: placement.worker,
        nonce,
    }
}
