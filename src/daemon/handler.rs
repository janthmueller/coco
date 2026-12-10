use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tracing::error;
use uuid::Uuid;

use super::doctor::DoctorContext;
use super::workers::{LookupError, RegistrationError, WorkerCatalog};
use crate::codex::CodexError;
use crate::coordinator::{
    Coordinator, CoordinatorError, WorkerError, WorkspaceReadFlags, WorkspaceReadView,
};
use crate::daemon::execution::{ContainmentError, WorkspaceExecutionError};
use crate::protocol::{
    AccountQuotaGetParams, DaemonMethod, DecisionGetParams, DecisionRespondParams, EventListParams,
    HealthParams, HealthResult, HookDeliveryListParams, HookListParams, HookReloadParams,
    LifecycleParams, ModelListParams, RepositoryGitInspectParams, RepositoryProvisionParams,
    RepositoryProvisionResult, RepositoryRemoveParams, RepositoryResolveParams, RuntimeStopParams,
    TurnGetParams, TurnInterruptParams, TurnResultParams, TurnStartParams, WorkerDoctorParams,
    WorkerListParams, WorkerRegisterParams, WorkerRemoveParams, WorkerResolveParams,
    WorkspaceAttachAdoptParams, WorkspaceAttachParams, WorkspaceAttachReleaseParams,
    WorkspaceCloseParams, WorkspaceCreateParams, WorkspaceDeleteParams, WorkspaceDiffParams,
    WorkspaceGetParams, WorkspaceLimitsGetParams, WorkspaceLimitsResetParams,
    WorkspaceLimitsSetParams, WorkspaceListParams, WorkspacePathGetParams, WorkspacePathListParams,
    WorkspaceReopenParams, WorkspaceStatuslineParams, WorkspaceUsageGetParams,
    WorkspaceUsageListParams,
};
use crate::rpc::{RpcErrorPayload, RpcHandler};

pub(crate) struct DaemonHandler {
    coordinator: Arc<Coordinator>,
    doctor: DoctorContext,
    workers: Arc<WorkerCatalog>,
    instance: Uuid,
}

impl DaemonHandler {
    pub(super) fn new(
        coordinator: Arc<Coordinator>,
        doctor: DoctorContext,
        workers: Arc<WorkerCatalog>,
    ) -> Self {
        Self {
            coordinator,
            doctor,
            workers,
            instance: Uuid::new_v4(),
        }
    }

    async fn provision_repository(
        &self,
        request: RepositoryProvisionParams,
    ) -> Result<Value, RpcErrorPayload> {
        use RepositoryProvisionParams as Request;
        use RepositoryProvisionResult as Reply;
        let (instance, path, register) = match request {
            Request::Identity => {
                return encode(Reply::Identity {
                    instance: self.instance,
                });
            }
            Request::Check { instance, path } => (instance, path, false),
            Request::Register { instance, path } => (instance, path, true),
        };
        if instance != self.instance {
            return Err(RpcErrorPayload::new(
                "HOME_INSTANCE_CHANGED",
                "the repository receiver is not connected to the selected Home instance",
            ));
        }
        if !path.is_absolute() {
            return Err(RpcErrorPayload::new(
                "INVALID_PARAMS",
                "an absolute repository path is required",
            ));
        }
        let occupied = || {
            RpcErrorPayload::new(
                "REPOSITORY_PROVISION_OCCUPIED",
                "an existing repository binding owns this destination",
            )
        };
        if register {
            let repository = self
                .coordinator
                .register_provisioned_repository(&path)
                .await
                .map_err(map_coordinator_error)?
                .ok_or_else(occupied)?;
            return encode(Reply::Registered { repository });
        }
        if self
            .coordinator
            .repository_provision_path_occupied(&path)
            .map_err(map_coordinator_error)?
        {
            return Err(occupied());
        }
        encode(Reply::Available)
    }
}

#[async_trait]
impl RpcHandler for DaemonHandler {
    async fn handle(&self, method: &str, params: Value) -> Result<Value, RpcErrorPayload> {
        match parse_daemon_method(method)? {
            method @ (DaemonMethod::WorkspaceSetup
            | DaemonMethod::WorkspaceCreationGet
            | DaemonMethod::WorkspaceDeleteOperation
            | DaemonMethod::WorkspaceDeletionGet) => {
                self.handle_public_workspace(method, params).await
            }
            method @ (DaemonMethod::Health
            | DaemonMethod::Doctor
            | DaemonMethod::WorkspaceDoctor
            | DaemonMethod::ModelList
            | DaemonMethod::AccountQuotaGet
            | DaemonMethod::ControlSessionPrepare) => self.handle_global_read(method, params).await,
            method @ (DaemonMethod::WorkerList
            | DaemonMethod::WorkerResolve
            | DaemonMethod::WorkerDoctor
            | DaemonMethod::WorkerRegister
            | DaemonMethod::WorkerRemove) => self.handle_workers(method, params).await,
            method @ (DaemonMethod::WorkerAssign
            | DaemonMethod::WorkspaceRuntimeStop
            | DaemonMethod::WorkspaceTransferSource
            | DaemonMethod::WorkspaceTransferSourceStop
            | DaemonMethod::WorkspaceTransferTarget
            | DaemonMethod::WorkspaceTransferHandoff
            | DaemonMethod::WorkspaceTransferPeer) => {
                self.handle_local_workspace_control(method, params).await
            }
            DaemonMethod::SignalCatalogLoad => {
                execute(self.coordinator.load_signal_catalog(decode(params)?))
            }
            DaemonMethod::SignalTypeList => {
                execute(self.coordinator.list_signal_types(decode(params)?))
            }
            DaemonMethod::SignalEmit => execute(self.coordinator.emit_signal(decode(params)?)),
            DaemonMethod::SignalList => execute(self.coordinator.list_signals(decode(params)?)),
            DaemonMethod::HookList => {
                let params = decode::<HookListParams>(params)?;
                encode(self.coordinator.list_hooks(params))
            }
            DaemonMethod::HookReload => execute(self.coordinator.reload_hooks(decode::<
                HookReloadParams,
            >(
                params
            )?)),
            DaemonMethod::HookDeliveryList => execute(
                self.coordinator
                    .list_hook_deliveries(decode::<HookDeliveryListParams>(params)?),
            ),
            method @ (DaemonMethod::RepositoryRegister
            | DaemonMethod::RepositoryProvision
            | DaemonMethod::RepositoryRemove
            | DaemonMethod::RepositoryResolve
            | DaemonMethod::RepositoryList
            | DaemonMethod::RepositoryGitInspect) => self.handle_repositories(method, params).await,
            method @ (DaemonMethod::WorkspacePathGet
            | DaemonMethod::WorkspacePathList
            | DaemonMethod::WorkspaceHomeJumpCatalog
            | DaemonMethod::WorkspaceHomeJumpAttach) => {
                self.handle_navigation(method, params).await
            }
            method @ (DaemonMethod::WorkspaceList | DaemonMethod::WorkspaceGet) => {
                self.handle_workspace_read(method, params, false, false)
                    .await
            }
            method @ (DaemonMethod::WorkspaceCreate
            | DaemonMethod::WorkspaceClose
            | DaemonMethod::WorkspaceReopen
            | DaemonMethod::WorkspaceDelete
            | DaemonMethod::WorkspaceAttachFinish
            | DaemonMethod::WorkspaceAttachDisarmCleanup
            | DaemonMethod::WorkspaceStatusline
            | DaemonMethod::WorkspaceUsageList
            | DaemonMethod::WorkspaceUsageGet
            | DaemonMethod::WorkspaceLimitsGet
            | DaemonMethod::WorkspaceLimitsSet
            | DaemonMethod::WorkspaceLimitsReset
            | DaemonMethod::WorkspaceAttach
            | DaemonMethod::WorkspaceAttachRenew
            | DaemonMethod::WorkspaceAttachAdopt
            | DaemonMethod::WorkspaceAttachRelease
            | DaemonMethod::WorkspaceDiff) => self.handle_workspace(method, params).await,
            method @ (DaemonMethod::TurnStart
            | DaemonMethod::WorkspaceHomeTurnStart
            | DaemonMethod::TurnResult
            | DaemonMethod::TurnGet
            | DaemonMethod::TurnInterrupt
            | DaemonMethod::DecisionHomeLookup
            | DaemonMethod::DecisionGet
            | DaemonMethod::DecisionRespond) => self.handle_turn(method, params).await,
            DaemonMethod::EventList => execute(
                self.coordinator
                    .list_events(decode::<EventListParams>(params)?)
                    .await,
            ),
            DaemonMethod::AuditRecord => execute(self.coordinator.record_audit(decode(params)?)),
        }
    }

    async fn handle_workspace_projection(
        &self,
        method: &str,
        params: Value,
        include_execution: bool,
        include_executor: bool,
    ) -> Result<Value, RpcErrorPayload> {
        match parse_daemon_method(method)? {
            method @ (DaemonMethod::WorkspaceList | DaemonMethod::WorkspaceGet) => {
                self.handle_workspace_read(method, params, include_execution, include_executor)
                    .await
            }
            _ => self.handle(method, params).await,
        }
    }
}

fn parse_daemon_method(method: &str) -> Result<DaemonMethod, RpcErrorPayload> {
    DaemonMethod::parse(method).ok_or_else(|| {
        RpcErrorPayload::new(
            "METHOD_NOT_FOUND",
            format!("unknown daemon method {method:?}"),
        )
    })
}

impl DaemonHandler {
    async fn handle_local_workspace_control(
        &self,
        method: DaemonMethod,
        params: Value,
    ) -> Result<Value, RpcErrorPayload> {
        match method {
            DaemonMethod::WorkerAssign => {
                execute(self.coordinator.assign_worker(decode(params)?).await)
            }
            DaemonMethod::WorkspaceRuntimeStop => execute(
                self.coordinator
                    .stop_lost_runtime(decode::<LifecycleParams<RuntimeStopParams>>(params)?)
                    .await,
            ),
            DaemonMethod::WorkspaceTransferSource => {
                execute(self.coordinator.transfer_source(decode(params)?).await)
            }
            DaemonMethod::WorkspaceTransferSourceStop => {
                execute(self.coordinator.stop_transfer_source(decode(params)?).await)
            }
            DaemonMethod::WorkspaceTransferTarget => {
                execute(self.coordinator.transfer_target(decode(params)?).await)
            }
            DaemonMethod::WorkspaceTransferHandoff => {
                execute(self.coordinator.transfer_handoff(decode(params)?).await)
            }
            DaemonMethod::WorkspaceTransferPeer => {
                execute(self.coordinator.transfer_peer(decode(params)?).await)
            }
            _ => unreachable!("only private workspace control methods reach this handler"),
        }
    }

    async fn handle_repositories(
        &self,
        method: DaemonMethod,
        params: Value,
    ) -> Result<Value, RpcErrorPayload> {
        match method {
            DaemonMethod::RepositoryRegister => {
                execute(self.coordinator.register_repository(decode(params)?).await)
            }
            DaemonMethod::RepositoryProvision => self.provision_repository(decode(params)?).await,
            DaemonMethod::RepositoryRemove => execute(
                self.coordinator
                    .remove_repository(decode::<RepositoryRemoveParams>(params)?)
                    .await,
            ),
            DaemonMethod::RepositoryResolve => execute(
                self.coordinator
                    .resolve_repository(decode::<RepositoryResolveParams>(params)?),
            ),
            DaemonMethod::RepositoryList => {
                execute(self.coordinator.list_repositories(decode(params)?))
            }
            DaemonMethod::RepositoryGitInspect => {
                let params = decode::<RepositoryGitInspectParams>(params)?;
                let coordinator = Arc::clone(&self.coordinator);
                let inspection = params.clone();
                let result = tokio::task::spawn_blocking(move || {
                    coordinator.inspect_repository_git(inspection)
                })
                .await
                .map_err(|_| RpcErrorPayload::new("INTERNAL", "Git inspection failed"))?;
                let mut state = result.map_err(map_coordinator_error)?;
                self.coordinator
                    .enrich_git_inspection(&mut state, &params)
                    .await;
                encode(state)
            }
            _ => unreachable!("non-repository method"),
        }
    }

    async fn handle_public_workspace(
        &self,
        method: DaemonMethod,
        params: Value,
    ) -> Result<Value, RpcErrorPayload> {
        match method {
            DaemonMethod::WorkspaceDeleteOperation => execute(
                self.coordinator
                    .delete_workspace_operation(decode(params)?)
                    .await,
            ),
            DaemonMethod::WorkspaceDeletionGet => {
                execute(self.coordinator.get_workspace_deletion(decode(params)?))
            }
            DaemonMethod::WorkspaceSetup => execute(
                self.coordinator
                    .setup_workspace(decode::<crate::protocol::WorkspaceSetupParams>(params)?)
                    .await,
            ),
            DaemonMethod::WorkspaceCreationGet => {
                execute(self.coordinator.get_workspace_creation(decode::<
                    crate::protocol::WorkspaceCreationGetParams,
                >(params)?))
            }
            _ => unreachable!("non-public operation routed to public workspace handler"),
        }
    }

    async fn handle_navigation(
        &self,
        method: DaemonMethod,
        params: Value,
    ) -> Result<Value, RpcErrorPayload> {
        match method {
            DaemonMethod::WorkspacePathGet => execute(self.coordinator.workspace_path(decode::<
                WorkspacePathGetParams,
            >(
                params
            )?)),
            DaemonMethod::WorkspacePathList => execute(
                self.coordinator
                    .list_workspace_paths(decode::<WorkspacePathListParams>(params)?)
                    .await,
            ),
            DaemonMethod::WorkspaceHomeJumpCatalog => {
                execute(self.coordinator.home_jump_catalog(decode(params)?).await)
            }
            DaemonMethod::WorkspaceHomeJumpAttach => {
                execute(self.coordinator.home_jump_attach(decode(params)?).await)
            }
            _ => unreachable!("non-navigation method"),
        }
    }

    async fn handle_turn(
        &self,
        method: DaemonMethod,
        params: Value,
    ) -> Result<Value, RpcErrorPayload> {
        match method {
            DaemonMethod::TurnStart => execute(
                self.coordinator
                    .start_turn(decode::<TurnStartParams>(params)?)
                    .await,
            ),
            DaemonMethod::WorkspaceHomeTurnStart => {
                execute(self.coordinator.start_home_turn(decode(params)?).await)
            }
            DaemonMethod::TurnResult => execute(self.coordinator.turn_result(decode::<
                TurnResultParams,
            >(
                params
            )?)),
            DaemonMethod::TurnGet => execute(
                self.coordinator
                    .get_turn(decode::<TurnGetParams>(params)?)
                    .await,
            ),
            DaemonMethod::TurnInterrupt => execute(
                self.coordinator
                    .interrupt_turn(decode::<TurnInterruptParams>(params)?)
                    .await,
            ),
            DaemonMethod::DecisionHomeLookup => {
                encode(self.coordinator.lookup_home_decision(decode(params)?))
            }
            DaemonMethod::DecisionGet => execute(self.coordinator.get_decision(decode::<
                DecisionGetParams,
            >(
                params
            )?)),
            DaemonMethod::DecisionRespond => execute(
                self.coordinator
                    .respond_decision(decode::<DecisionRespondParams>(params)?)
                    .await,
            ),
            _ => unreachable!("non-turn method routed to turn controls"),
        }
    }

    async fn handle_global_read(
        &self,
        method: DaemonMethod,
        params: Value,
    ) -> Result<Value, RpcErrorPayload> {
        match method {
            DaemonMethod::Doctor => {
                decode::<crate::protocol::DoctorParams>(params)?;
                encode(self.doctor.report(&self.coordinator).await)
            }
            DaemonMethod::WorkspaceDoctor => {
                execute(self.coordinator.doctor_workspace(decode(params)?).await)
            }
            DaemonMethod::ControlSessionPrepare => execute(
                self.coordinator
                    .prepare_control_session(decode(params)?)
                    .await,
            ),
            DaemonMethod::Health => {
                decode::<HealthParams>(params)?;
                encode(HealthResult {
                    status: "ok".to_owned(),
                })
            }
            DaemonMethod::ModelList => {
                decode::<ModelListParams>(params)?;
                execute(self.coordinator.list_models().await)
            }
            DaemonMethod::AccountQuotaGet => execute(
                self.coordinator
                    .get_account_quota(decode::<AccountQuotaGetParams>(params)?)
                    .await,
            ),
            _ => unreachable!("non-global method routed to global reads"),
        }
    }

    async fn handle_workers(
        &self,
        method: DaemonMethod,
        params: Value,
    ) -> Result<Value, RpcErrorPayload> {
        match method {
            DaemonMethod::WorkerList => {
                decode::<WorkerListParams>(params)?;
                encode(self.workers.list())
            }
            DaemonMethod::WorkerResolve => {
                let params: WorkerResolveParams = decode(params)?;
                execute(
                    self.coordinator
                        .resolve_caller_worker(params.installation_id),
                )
            }
            DaemonMethod::WorkerRegister => {
                let params: WorkerRegisterParams = decode(params)?;
                encode(
                    self.workers
                        .register(params)
                        .await
                        .map_err(worker_registration_error)?,
                )
            }
            DaemonMethod::WorkerRemove => {
                let params: WorkerRemoveParams = decode(params)?;
                if !self.workers.removal_allowed() {
                    return Err(worker_registration_error(
                        RegistrationError::RemovalNotAllowed,
                    ));
                }
                let _placement = self
                    .coordinator
                    .try_worker_removal_guard()
                    .ok_or_else(|| worker_registration_error(RegistrationError::PlacementBusy))?;
                encode(
                    self.workers
                        .remove(&params.worker)
                        .map_err(worker_registration_error)?,
                )
            }
            DaemonMethod::WorkerDoctor => {
                let params = decode::<WorkerDoctorParams>(params)?;
                let report = self
                    .workers
                    .diagnose(&params.worker, self.doctor.codex_version())
                    .await
                    .map_err(|source| {
                        let code = match source {
                            LookupError::Unknown => "WORKER_NOT_CONFIGURED",
                            LookupError::Local => "INVALID_PARAMS",
                            LookupError::Busy => "WORKER_CHECK_BUSY",
                        };
                        RpcErrorPayload::new(code, source.to_string())
                    })?;
                encode(report)
            }
            _ => unreachable!("non-worker method routed to worker administration"),
        }
    }

    async fn handle_workspace_read(
        &self,
        method: DaemonMethod,
        params: Value,
        include_execution: bool,
        include_executor: bool,
    ) -> Result<Value, RpcErrorPayload> {
        match method {
            DaemonMethod::WorkspaceList => {
                let params: WorkspaceListParams = decode(params)?;
                let resources = params.include_resources;
                let mut items = self
                    .coordinator
                    .list_workspaces(params)
                    .await
                    .map_err(map_coordinator_error)?;
                if include_execution || include_executor || resources {
                    self.coordinator
                        .enrich_workspace_reads(
                            items.iter_mut().map(WorkspaceReadView::from).collect(),
                            WorkspaceReadFlags {
                                execution: include_execution,
                                executor: include_executor,
                                resources,
                            },
                        )
                        .await;
                }
                encode(items)
            }
            DaemonMethod::WorkspaceGet => {
                let params: WorkspaceGetParams = decode(params)?;
                let resources = params.include_resources;
                let mut status = self
                    .coordinator
                    .get_workspace(params)
                    .await
                    .map_err(map_coordinator_error)?;
                if include_execution || include_executor || resources {
                    self.coordinator
                        .enrich_workspace_reads(
                            vec![WorkspaceReadView::from(&mut status)],
                            WorkspaceReadFlags {
                                execution: include_execution,
                                executor: include_executor,
                                resources,
                            },
                        )
                        .await;
                }
                encode(status)
            }
            _ => unreachable!("non-workspace-read method routed to workspace read handler"),
        }
    }

    async fn handle_workspace(
        &self,
        method: DaemonMethod,
        params: Value,
    ) -> Result<Value, RpcErrorPayload> {
        match method {
            DaemonMethod::WorkspaceCreate => execute(
                self.coordinator
                    .create_workspace(decode::<WorkspaceCreateParams>(params)?)
                    .await,
            ),
            DaemonMethod::WorkspaceClose => execute(
                self.coordinator
                    .close_workspace(decode::<LifecycleParams<WorkspaceCloseParams>>(params)?)
                    .await,
            ),
            DaemonMethod::WorkspaceReopen => execute(
                self.coordinator
                    .reopen_workspace(decode::<LifecycleParams<WorkspaceReopenParams>>(params)?)
                    .await,
            ),
            DaemonMethod::WorkspaceDelete => execute(
                self.coordinator
                    .delete_workspace(decode::<LifecycleParams<WorkspaceDeleteParams>>(params)?)
                    .await,
            ),
            DaemonMethod::WorkspaceStatusline => execute(
                self.coordinator
                    .workspace_statusline(decode::<WorkspaceStatuslineParams>(params)?)
                    .await,
            ),
            DaemonMethod::WorkspaceUsageList => execute(
                self.coordinator
                    .list_workspace_usage(decode::<WorkspaceUsageListParams>(params)?)
                    .await,
            ),
            DaemonMethod::WorkspaceUsageGet => execute(
                self.coordinator
                    .get_workspace_usage(decode::<WorkspaceUsageGetParams>(params)?)
                    .await,
            ),
            DaemonMethod::WorkspaceLimitsGet => execute(
                self.coordinator
                    .get_workspace_limits(decode::<WorkspaceLimitsGetParams>(params)?)
                    .await,
            ),
            DaemonMethod::WorkspaceLimitsSet => execute(
                self.coordinator
                    .set_workspace_limits(decode::<WorkspaceLimitsSetParams>(params)?)
                    .await,
            ),
            DaemonMethod::WorkspaceLimitsReset => execute(
                self.coordinator
                    .reset_workspace_limits(decode::<WorkspaceLimitsResetParams>(params)?)
                    .await,
            ),
            DaemonMethod::WorkspaceAttach => execute(
                self.coordinator
                    .attach_workspace(decode::<WorkspaceAttachParams>(params)?)
                    .await,
            ),
            DaemonMethod::WorkspaceAttachRenew => {
                let params = decode(params)?;
                execute(self.coordinator.renew_workspace_attach(params).await)
            }
            DaemonMethod::WorkspaceAttachAdopt => execute(
                self.coordinator
                    .adopt_workspace_thread(decode::<WorkspaceAttachAdoptParams>(params)?)
                    .await,
            ),
            DaemonMethod::WorkspaceAttachRelease => execute(
                self.coordinator
                    .release_workspace_attach(decode::<WorkspaceAttachReleaseParams>(params)?),
            ),
            DaemonMethod::WorkspaceAttachFinish => execute(
                self.coordinator
                    .finish_workspace_attach(
                        decode::<crate::protocol::WorkspaceAttachFinishParams>(params)?,
                    )
                    .await,
            ),
            DaemonMethod::WorkspaceAttachDisarmCleanup => {
                execute(self.coordinator.disarm_workspace_cleanup(decode::<
                    crate::protocol::WorkspaceAttachDisarmCleanupParams,
                >(params)?))
            }
            DaemonMethod::WorkspaceDiff => execute(self.coordinator.workspace_diff(decode::<
                WorkspaceDiffParams,
            >(
                params
            )?)),
            _ => unreachable!("non-workspace method routed to workspace handler"),
        }
    }
}

fn decode<T>(params: Value) -> Result<T, RpcErrorPayload>
where
    T: DeserializeOwned,
{
    serde_json::from_value(params).map_err(|source| {
        RpcErrorPayload::new(
            "INVALID_PARAMS",
            format!("invalid request parameters: {source}"),
        )
    })
}

fn execute<T>(result: Result<T, CoordinatorError>) -> Result<Value, RpcErrorPayload>
where
    T: Serialize,
{
    result.map_err(map_coordinator_error).and_then(encode)
}

fn encode<T>(result: T) -> Result<Value, RpcErrorPayload>
where
    T: Serialize,
{
    serde_json::to_value(result).map_err(|source| {
        error!(%source, "daemon result serialization failed");
        RpcErrorPayload::new("INTERNAL", "CoCo could not encode the result")
    })
}

fn worker_registration_error(source: RegistrationError) -> RpcErrorPayload {
    let code = match &source {
        RegistrationError::NotAllowed => "WORKER_REGISTRATION_NOT_ALLOWED",
        RegistrationError::RemovalNotAllowed => "WORKER_REMOVAL_NOT_ALLOWED",
        RegistrationError::Busy => "WORKER_REGISTRATION_BUSY",
        RegistrationError::PlacementBusy => "WORKER_PLACEMENT_BUSY",
        RegistrationError::NotRegistered => "WORKER_NOT_REGISTERED",
        RegistrationError::Static => "WORKER_STATIC_CONFIGURATION",
        RegistrationError::InUse(_) => "WORKER_IN_USE",
        RegistrationError::Invalid => "INVALID_PARAMS",
        RegistrationError::Conflict => "WORKER_REGISTRATION_CONFLICT",
        RegistrationError::Full => "WORKER_CATALOG_FULL",
        RegistrationError::Unverified => "WORKER_INSTALLATION_UNVERIFIED",
        RegistrationError::Store(_) => {
            error!(%source, "could not persist worker catalog change");
            return RpcErrorPayload::new(
                "WORKER_REGISTRATION_FAILED",
                "could not save worker catalog change; check the home log",
            );
        }
    };
    RpcErrorPayload::new(code, source.to_string())
}

fn map_coordinator_error(source: CoordinatorError) -> RpcErrorPayload {
    let code = source.code();
    let data = source.data();
    let message = public_coordinator_message(&source);
    RpcErrorPayload {
        code: code.to_owned(),
        message,
        data,
    }
}

fn public_coordinator_message(source: &CoordinatorError) -> String {
    match source {
        CoordinatorError::WorkspaceDeletionIncomplete { source, .. } => format!(
            "The worktree is gone, but deletion is incomplete. Inspect status and retry delete to finish cleanup. {}",
            public_coordinator_message(source),
        ),
        CoordinatorError::Worker(error) => {
            error!(%error, "Codex operation failed");
            public_worker_error(error)
        }
        CoordinatorError::ResourcePolicyApplication(error) => {
            error!(%error, "workspace resource limit application failed");
            public_worker_error(error)
        }
        CoordinatorError::Store(error) => {
            error!(%error, "persistence operation failed");
            if source.code() == "INTERNAL" {
                "CoCo could not persist the operation".to_owned()
            } else {
                source.to_string()
            }
        }
        _ => source.to_string(),
    }
}

fn public_worker_error(error: &WorkerError) -> String {
    if matches!(
        error,
        WorkerError::ContextBoundaryUnsupported
            | WorkerError::ApprovalPolicyUnconfirmed
            | WorkerError::ExactInterruptUnsupported
            | WorkerError::BestEffortInterruptUnsupported
            | WorkerError::TurnInterruptRejected
            | WorkerError::TurnInterruptTimedOut
            | WorkerError::RuntimeStopBlocked(_)
            | WorkerError::TransferHistoryTooLarge { .. }
            | WorkerError::RuntimeStopUnconfirmed
            | WorkerError::RemoteExecution { .. }
    ) {
        return error.to_string();
    }
    if let WorkerError::ResourcePolicyUnsupported { fields } = error {
        return format!(
            "The selected workspace execution backend cannot enforce: {}",
            fields.join(", ")
        );
    }
    let (WorkerError::Runtime(source) | WorkerError::TurnRejected(source)) = error else {
        return "Codex returned a response CoCo could not use".to_owned();
    };
    if let Some(error) = source.downcast_ref::<WorkspaceExecutionError>() {
        return public_workspace_execution_error(error);
    }
    let Some(native_error @ CodexError::Rpc { code, message, .. }) =
        source.downcast_ref::<CodexError>()
    else {
        return "Codex could not accept the operation".to_owned();
    };
    if native_error.is_model_provider_mismatch() {
        return "Codex's model provider does not match this conversation. Match model_provider in the main Codex configuration, keep the workspace profile unchanged, then restart cocod after active work stops".to_owned();
    }
    format!(
        "Codex rejected the operation ({code}): {}",
        bounded_single_line(message, 512)
    )
}

fn public_workspace_execution_error(error: &WorkspaceExecutionError) -> String {
    match error {
        WorkspaceExecutionError::Spawn(source)
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            "CoCo could not start the workspace runtime process; check that the configured Codex executable and `systemd-run` (when enabled) are available to cocod"
                .to_owned()
        }
        WorkspaceExecutionError::Registration {
            source:
                CodexError::Rpc {
                    code: -32601 | -32602,
                    ..
                },
        } => {
            "The installed Codex does not provide the workspace runtime API CoCo needs; update Codex or set COCO_WORKSPACE_EXECUTION=shared before starting cocod"
                .to_owned()
        }
        WorkspaceExecutionError::Registration { .. }
        | WorkspaceExecutionError::Connection { .. }
        | WorkspaceExecutionError::EarlyExit { .. }
        | WorkspaceExecutionError::StartupTimeout => {
            "The Codex workspace runtime could not start; check the cocod log or set COCO_WORKSPACE_EXECUTION=shared before restarting cocod"
                .to_owned()
        }
        WorkspaceExecutionError::Containment(ContainmentError::UnsupportedPolicy { fields }) => {
            format!(
                "The selected workspace execution backend cannot enforce: {}",
                fields.join(", ")
            )
        }
        WorkspaceExecutionError::Containment(
            ContainmentError::MemoryMaximumBelowCurrent { requested, current },
        ) => format!(
            "The requested memory maximum ({requested} bytes) is below the workspace's current use ({current} bytes)"
        ),
        WorkspaceExecutionError::Containment(
            ContainmentError::CpuMaximumRemovalRequiresRestart,
        ) => "The CPU maximum can be removed after the workspace runtime restarts".to_owned(),
        WorkspaceExecutionError::InvalidResourcePolicy(error) => error.to_string(),
        WorkspaceExecutionError::TransferScopeChanged => error.to_string(),
        WorkspaceExecutionError::Containment(_) => {
            "The Linux workspace containment failed; check the cocod log or set COCO_WORKSPACE_CONTAINMENT=process-tree before restarting cocod"
                .to_owned()
        }
        _ => "The Codex workspace runtime failed; check the cocod log".to_owned(),
    }
}

fn bounded_single_line(value: &str, limit: usize) -> String {
    let mut sanitized = value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .take(limit + 1)
        .collect::<String>();
    if sanitized.chars().count() > limit {
        sanitized = sanitized.chars().take(limit.saturating_sub(1)).collect();
        sanitized.push('…');
    }
    sanitized
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn unsupported_context_boundary_explains_the_source_repair() {
        let payload = map_coordinator_error(CoordinatorError::Worker(
            WorkerError::ContextBoundaryUnsupported,
        ));
        assert_eq!(payload.code, "CONTEXT_SOURCE_UNSUPPORTED");
        assert!(payload.message.contains("Finish a new turn in the source"));
        assert_eq!(payload.data, None);
    }

    #[test]
    fn exposes_only_the_bounded_codex_rpc_message() {
        let payload = map_coordinator_error(CoordinatorError::Worker(WorkerError::runtime(
            CodexError::Rpc {
                code: -32600,
                message: "experimental capability required\n\u{1b}[31m".to_owned(),
                data: Some(json!({"secret": "must-not-escape"})),
            },
        )));

        assert_eq!(payload.code, "CODEX_ERROR");
        assert_eq!(
            payload.message,
            "Codex rejected the operation (-32600): experimental capability required  [31m"
        );
        assert_eq!(payload.data, None);
        assert!(!payload.message.contains("must-not-escape"));
    }

    #[test]
    fn keeps_non_rpc_runtime_failures_private() {
        let payload = map_coordinator_error(CoordinatorError::Worker(WorkerError::runtime(
            std::io::Error::other("private transport detail"),
        )));

        assert_eq!(payload.message, "Codex could not accept the operation");
    }

    #[test]
    fn provider_mismatch_has_actionable_guidance_without_forwarding_private_fields() {
        for rejected in [false, true] {
            let error = CodexError::Rpc {
                code: -32600,
                message: "private upstream details".to_owned(),
                data: Some(json!({
                    "type": "modelProviderMismatch",
                    "modelProvider": "private-saved-provider",
                    "currentModelProvider": "private-current-provider",
                })),
            };
            let error = if rejected {
                WorkerError::TurnRejected(Box::new(error))
            } else {
                WorkerError::runtime(error)
            };
            let payload = map_coordinator_error(CoordinatorError::Worker(error));
            assert_eq!(payload.code, "CODEX_ERROR");
            assert!(payload.message.contains("Match model_provider"));
            assert!(payload.message.contains("after active work stops"));
            assert!(!payload.message.contains("private"));
            assert_eq!(payload.data, None);
        }
    }

    #[test]
    fn incomplete_deletion_reports_partial_effects_without_leaking_private_errors() {
        let payload = map_coordinator_error(CoordinatorError::WorkspaceDeletionIncomplete {
            workspace_id: "workspace-id".into(),
            source: Box::new(CoordinatorError::Worker(WorkerError::runtime(
                std::io::Error::other("private detail"),
            ))),
        });
        assert_eq!(payload.code, "WORKSPACE_DELETION_INCOMPLETE");
        assert!(payload.message.contains("worktree is gone"));
        assert!(payload.message.contains("retry delete"));
        assert!(!payload.message.contains("private detail"));
        assert_eq!(payload.data.unwrap()["causeCode"], "CODEX_ERROR");
    }

    #[test]
    fn workspace_runtime_api_incompatibility_offers_a_safe_fallback() {
        for code in [-32601, -32602] {
            let payload = map_coordinator_error(CoordinatorError::Worker(WorkerError::runtime(
                WorkspaceExecutionError::Registration {
                    source: CodexError::Rpc {
                        code,
                        message: "private upstream detail".to_owned(),
                        data: Some(json!({"secret": true})),
                    },
                },
            )));

            assert_eq!(
                payload.message,
                "The installed Codex does not provide the workspace runtime API CoCo needs; update Codex or set COCO_WORKSPACE_EXECUTION=shared before starting cocod"
            );
            assert!(!payload.message.contains("private upstream detail"));
        }
    }

    #[test]
    fn other_workspace_runtime_registration_failures_do_not_claim_api_incompatibility() {
        let failures = [
            CodexError::Closed {
                reason: "private disconnect reason".to_owned(),
                stderr: "private stderr".to_owned(),
            },
            CodexError::Rpc {
                code: -32000,
                message: "private upstream failure".to_owned(),
                data: Some(json!({"secret": true})),
            },
        ];

        for source in failures {
            let payload = map_coordinator_error(CoordinatorError::Worker(WorkerError::runtime(
                WorkspaceExecutionError::Registration { source },
            )));

            assert_eq!(
                payload.message,
                "The Codex workspace runtime could not start; check the cocod log or set COCO_WORKSPACE_EXECUTION=shared before restarting cocod"
            );
            assert!(!payload.message.contains("private"));
            assert!(!payload.message.contains("update Codex"));
        }
    }

    #[test]
    fn missing_workspace_runtime_launcher_reports_executable_availability() {
        let payload = map_coordinator_error(CoordinatorError::Worker(WorkerError::runtime(
            WorkspaceExecutionError::Spawn(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "private executable path",
            )),
        )));

        assert_eq!(
            payload.message,
            "CoCo could not start the workspace runtime process; check that the configured Codex executable and `systemd-run` (when enabled) are available to cocod"
        );
        assert!(!payload.message.contains("private executable path"));
        assert!(
            !payload
                .message
                .contains("does not provide `codex exec-server`")
        );
    }

    #[test]
    fn dirty_source_errors_expose_only_the_checkout_path_needed_for_recovery() {
        let path = std::path::PathBuf::from("/projects/example");
        let payload = map_coordinator_error(CoordinatorError::Git(
            crate::git::GitError::DirtyRepository(path.clone()),
        ));

        assert_eq!(payload.code, "DIRTY_SOURCE");
        assert_eq!(payload.data, Some(json!({"repositoryPath": path})));
    }

    #[test]
    fn repository_removal_blocker_exposes_a_bounded_actionable_count() {
        let path = std::path::PathBuf::from("/projects/example");
        let payload = map_coordinator_error(CoordinatorError::RepositoryHasWorkspaces {
            path: path.clone(),
            workspace_count: 2,
        });

        assert_eq!(payload.code, "REPOSITORY_HAS_WORKSPACES");
        assert!(payload.message.contains("delete them first"));
        assert_eq!(
            payload.data,
            Some(json!({"repositoryPath": path, "workspaceCount": 2}))
        );
    }
}
