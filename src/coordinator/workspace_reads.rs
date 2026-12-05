//! Match runtime readings and execution placement to the same saved route.

use std::collections::HashMap;

use tracing::warn;

use super::Coordinator;
use crate::domain::remote_worker::{Stage, WorkspaceRoute};
use crate::domain::runtime::WorkspaceRuntimeResources;
use crate::domain::{Workspace, WorkspaceAvailability, WorkspaceLifecycle};
use crate::protocol::{
    WorkspaceExecutionTarget, WorkspaceExecutorStatus, WorkspaceListItem, WorkspaceStatusResult,
};

pub(crate) struct WorkspaceReadFlags {
    pub(crate) execution: bool,
    pub(crate) executor: bool,
    pub(crate) resources: bool,
}

pub(crate) struct WorkspaceReadView<'a> {
    workspace: &'a Workspace,
    execution: &'a mut Option<WorkspaceExecutionTarget>,
    executor: &'a mut Option<WorkspaceExecutorStatus>,
    resources: &'a mut Option<WorkspaceRuntimeResources>,
}

impl<'a> From<&'a mut WorkspaceListItem> for WorkspaceReadView<'a> {
    fn from(row: &'a mut WorkspaceListItem) -> Self {
        Self {
            workspace: &row.workspace,
            execution: &mut row.execution,
            executor: &mut row.executor_status,
            resources: &mut row.runtime_resources,
        }
    }
}

impl<'a> From<&'a mut WorkspaceStatusResult> for WorkspaceReadView<'a> {
    fn from(row: &'a mut WorkspaceStatusResult) -> Self {
        Self {
            workspace: &row.workspace,
            execution: &mut row.execution,
            executor: &mut row.executor_status,
            resources: &mut row.runtime_resources,
        }
    }
}

impl Coordinator {
    pub(crate) async fn enrich_workspace_reads(
        &self,
        views: Vec<WorkspaceReadView<'_>>,
        flags: WorkspaceReadFlags,
    ) {
        if !flags.resources {
            if flags.execution || flags.executor {
                for view in views {
                    let (execution, executor) =
                        self.observe_workspace_execution(&view.workspace.id, flags.executor);
                    if flags.execution {
                        *view.execution = execution;
                    }
                    *view.executor = executor;
                }
            }
            return;
        }

        let targets = views
            .iter()
            .filter_map(|view| {
                let workspace = view.workspace;
                if !active_checkout(workspace) {
                    return None;
                }
                match self.saved_workspace_route(&workspace.id)? {
                    WorkspaceRoute::Worker(route)
                        if route
                            .attempt
                            .is_some_and(|attempt| attempt.stage == Stage::Registered) =>
                    {
                        Some((workspace.id.clone(), route))
                    }
                    _ => None,
                }
            })
            .collect::<Vec<_>>();
        let mut readings = if targets.is_empty() {
            HashMap::new()
        } else {
            self.worker.observe_remote_resources(&targets).await
        };
        let routes: HashMap<_, _> = targets.into_iter().collect();
        for view in views {
            let id = &view.workspace.id;
            let route = self.saved_workspace_route(id);
            match &route {
                Some(WorkspaceRoute::Home) => {}
                Some(WorkspaceRoute::Worker(route)) if routes.get(id) == Some(route) => {
                    *view.resources = readings.remove(id).filter(|_| {
                        matches!(self.store.workspace_transfer_hold(id), Ok(None))
                            && self
                                .store
                                .workspace_by_id(id)
                                .ok()
                                .flatten()
                                .is_some_and(|current| active_checkout(&current))
                    });
                }
                _ => *view.resources = None,
            }
            if flags.execution || flags.executor {
                let (execution, executor) = self.execution_projection(id, route, flags.executor);
                if flags.execution {
                    *view.execution = execution;
                }
                *view.executor = executor;
            }
        }
    }

    fn saved_workspace_route(&self, workspace_id: &str) -> Option<WorkspaceRoute> {
        match self.store.workspace_route(workspace_id) {
            Ok(route) => route,
            Err(error) => {
                warn!(%workspace_id, %error, "could not read workspace execution assignment");
                None
            }
        }
    }

    pub(crate) fn observe_workspace_execution(
        &self,
        workspace_id: &str,
        include_executor: bool,
    ) -> (
        Option<WorkspaceExecutionTarget>,
        Option<WorkspaceExecutorStatus>,
    ) {
        self.execution_projection(
            workspace_id,
            self.saved_workspace_route(workspace_id),
            include_executor,
        )
    }

    fn execution_projection(
        &self,
        workspace_id: &str,
        route: Option<WorkspaceRoute>,
        include_executor: bool,
    ) -> (
        Option<WorkspaceExecutionTarget>,
        Option<WorkspaceExecutorStatus>,
    ) {
        let Some(route) = route else {
            return (None, None);
        };
        let executor = include_executor
            .then(|| self.worker.observe_workspace_executor(workspace_id, &route))
            .flatten();
        let execution = match route {
            WorkspaceRoute::Home => WorkspaceExecutionTarget::Home,
            WorkspaceRoute::Worker(route) => WorkspaceExecutionTarget::Worker {
                name: route.placement.name,
            },
        };
        (Some(execution), executor)
    }
}

fn active_checkout(workspace: &Workspace) -> bool {
    workspace.availability == WorkspaceAvailability::Open
        && workspace.lifecycle == WorkspaceLifecycle::Ready
        && !workspace.phase.is_transfer()
}
