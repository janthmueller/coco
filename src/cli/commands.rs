use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use uuid::Uuid;

use crate::paths::CocoPaths;
use crate::protocol::{
    HomeWorkspaceSelection, ModelListParams, RepositoryListParams, RepositoryRegisterParams,
    RepositoryRemoveParams, RepositoryResolveParams, RepositoryScope, RepositorySummary,
    ResourcePolicyUpdate, TurnStartParams, WorkspaceAttachParams, WorkspaceBaseRequest,
    WorkspaceChangesRequest, WorkspaceCloseParams, WorkspaceContextRequest, WorkspaceContextSource,
    WorkspaceCreateParams, WorkspaceDeleteParams, WorkspaceDiffParams, WorkspaceGetParams,
    WorkspaceLimitsGetParams, WorkspaceLimitsResetParams, WorkspaceLimitsResult,
    WorkspaceLimitsSetParams, WorkspaceListParams, WorkspaceReopenParams,
    WorkspaceResourcePolicyPatch, WorkspaceResult, WorkspaceWorkerRequest,
    WorkspaceWorktreeRequest,
};
use crate::rpc::{RpcClient, RpcClientError};

use super::args::{
    AiArgs, Cli, CloseArgs, Command, CreateArgs, DeleteArgs, JumpArgs, LimitField, LimitsCommand,
    LimitsSetArgs, LimitsTargetArgs, McpCommand, ModelCommand, RepoCommand, StatusArgs,
    WorkspaceSort,
};
use super::decision::decide;
use super::jump::jump;
use super::lifecycle::Client as LifecycleClient;
use super::output::{
    print_diff, print_json, print_model_list, print_repository_list, print_repository_registered,
    print_repository_removed, print_retirement_plan, print_source_changes_omitted_warning,
    print_status, print_turn_started, print_workspace_closed, print_workspace_created,
    print_workspace_deleted, print_workspace_limits, print_workspace_list,
    print_workspace_reopened, print_workspace_status_list, status_collection_json, status_json,
    versioned, versioned_array,
};
use super::prompt::{Choice, Interaction, TerminalInteraction};
use super::status::{
    CollectionQuery, DetailQuery, StatusLayout, StatusProjection, follow_status,
    follow_status_collection, sort_workspace_collection,
};

#[cfg(test)]
mod resources_tests;
#[cfg(test)]
mod retirement_tests;
use super::turn::wait_for_turn;
use super::workers::WorkerCommand;

use super::workspace_picker;

mod navigation;

#[cfg(test)]
mod picker_tests;

pub(super) async fn run(cli: Cli) -> Result<()> {
    let mut interaction = TerminalInteraction::detect(cli.no_input);
    run_with_interaction(cli, &mut interaction).await
}

pub(super) async fn run_at_home(mut cli: Cli, caller_worker: Option<Uuid>) -> Result<()> {
    let mut interaction = TerminalInteraction::detect(cli.no_input);
    if cli.scope_path.is_none() && matches!(cli.command, Command::Create(_)) {
        let client = RpcClient::new(CocoPaths::from_env()?.socket_path);
        cli.scope_path = Some(choose_home_repository(&client, &mut interaction).await?);
    }
    if let Some(installation_id) = caller_worker {
        let Command::Create(args) = &mut cli.command else {
            bail!("invalid caller worker for this home command");
        };
        if !args.here {
            bail!("invalid caller worker without --here");
        }
        if args.compact_context || args.temporary {
            bail!("remote execution with --here does not support --compact-context or --temporary");
        }
        let paths = CocoPaths::from_env()?;
        args.expected_worker = Some(Box::new(
            super::workers::resolve_caller_worker(&paths, installation_id).await?,
        ));
    }
    run_with_interaction(cli, &mut interaction).await
}

pub(super) async fn run_selected_lifecycle(
    cli: Cli,
    repository_path: PathBuf,
    selection: HomeWorkspaceSelection,
) -> Result<()> {
    let paths = CocoPaths::from_env()?;
    let target = ResolvedWorkspaceTarget {
        scope: RepositoryScope::repository(repository_path),
        workspace: selection.workspace_id.to_string(),
        verified: true,
    };
    let client = LifecycleClient::new(&paths, Some(selection));
    let mut interaction = TerminalInteraction::detect(cli.no_input);
    match cli.command {
        Command::Close(args) => close_target(client, target, args, &mut interaction).await,
        Command::Reopen(_) => reopen_target(client, target).await,
        Command::Delete(args) => delete_target(client, target, args, &mut interaction).await,
        Command::Runtime {
            command: super::runtime::RuntimeCommand::Stop { dry_run, yes, .. },
        } => {
            // Stopping the selected attempt does not need the checkout that
            // discovery showed. Validate a Git path only if the caller set it.
            let scope = if cli.scope_path.is_some() {
                target.scope
            } else {
                RepositoryScope::AllRepositories
            };
            super::runtime::stop_target(
                client,
                scope,
                target.workspace,
                dry_run,
                yes,
                &mut interaction,
            )
            .await
        }
        _ => bail!("invalid selected Home lifecycle command"),
    }
}

async fn run_with_interaction(cli: Cli, interaction: &mut dyn Interaction) -> Result<()> {
    validate_interaction_mode(&cli)?;
    if runs_without_repository(&cli.command) {
        return run_without_repository(&cli, interaction).await;
    }
    let paths = CocoPaths::from_env()?;
    let cwd = std::env::current_dir().context("could not determine current directory")?;
    let all_repos = cli.requests_all_repositories();
    let global = cli.requests_global_search();
    let Cli {
        home,
        scope_path,
        command,
        ..
    } = cli;
    let has_scope_path = scope_path.is_some();
    validate_scope_selection(scope_path.is_some(), all_repos, global)?;
    let has_explicit_scope = scope_path.is_some() || all_repos || global;
    let repository_path = resolve_repository_path(&cwd, scope_path);

    match command {
        Command::Ai(args) => {
            run_ai(
                &paths,
                repository_path,
                args,
                all_repos || global,
                interaction,
            )
            .await
        }
        Command::Doctor { .. }
        | Command::Shell { .. }
        | Command::Home { .. }
        | Command::MovePeer { .. } => {
            unreachable!("unscoped commands are handled before repository lookup")
        }
        Command::Signal { command } => {
            super::signals::run(command, &paths, repository_path, all_repos, global).await
        }
        command @ (Command::Mcp { .. }
        | Command::Hook { .. }
        | Command::Repo { .. }
        | Command::Model { .. }
        | Command::Models { .. }
        | Command::Decide { .. }) => {
            run_unscoped(command, paths, has_explicit_scope, &cwd, interaction).await
        }
        Command::Create(args) => {
            run_create(
                &paths,
                repository_path,
                has_scope_path,
                all_repos || global,
                args,
                home.as_deref(),
                interaction,
            )
            .await
        }
        command @ (Command::Close(_)
        | Command::Reopen(_)
        | Command::Delete(_)
        | Command::Send { .. }
        | Command::Jump(_)
        | Command::Path(_)
        | Command::Cd(_)
        | Command::Diff { .. }) => {
            run_targeted_scoped(
                command,
                &paths,
                &repository_path,
                has_scope_path,
                all_repos,
                global,
                interaction,
            )
            .await
        }
        Command::List { json, closed, .. } => {
            run_list(&paths, repository_path, all_repos, global, json, closed).await
        }
        Command::Status(args) => run_status(&paths, repository_path, args, all_repos, global).await,
        command @ (Command::Move(_)
        | Command::Limits { .. }
        | Command::Runtime { .. }
        | Command::Worker { .. }) => {
            run_workspace_control_scoped(
                command,
                &paths,
                &repository_path,
                has_scope_path,
                all_repos,
                global,
                interaction,
            )
            .await
        }
    }
}

async fn run_workspace_control_scoped(
    command: Command,
    paths: &CocoPaths,
    repository_path: &Path,
    has_scope_path: bool,
    all_repos: bool,
    global: bool,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    match command {
        Command::Move(args) => {
            if all_repos || global {
                bail!("coco move requires a single repository; omit -a and -g");
            }
            super::move_workspace::run(
                &args,
                paths,
                RepositoryScope::repository(repository_path),
                interaction,
            )
            .await
        }
        Command::Runtime { command } => {
            reject_all_repos_for_reference(all_repos, "runtime stop")?;
            let scope = overview_scope(RepositoryScope::repository(repository_path), global);
            super::runtime::run(command, paths, scope, interaction).await
        }
        Command::Worker {
            command: WorkerCommand::Assign(args),
        } => {
            reject_all_repos_for_reference(all_repos, "worker assign")?;
            let scope = overview_scope(RepositoryScope::repository(repository_path), global);
            super::workers::assign(args, paths, scope, interaction).await
        }
        Command::Limits { command } => {
            run_limits_scoped(
                command,
                paths,
                repository_path,
                has_scope_path,
                all_repos,
                global,
                interaction,
            )
            .await
        }
        _ => unreachable!("unrelated command routed to workspace control"),
    }
}

fn runs_without_repository(command: &Command) -> bool {
    matches!(
        command,
        Command::Doctor { .. }
            | Command::Shell { .. }
            | Command::Home { .. }
            | Command::Worker {
                command: WorkerCommand::List { .. }
                    | WorkerCommand::Setup(_)
                    | WorkerCommand::Remove { .. }
            }
            | Command::MovePeer { .. }
    )
}

async fn run_unscoped(
    command: Command,
    paths: CocoPaths,
    has_scope: bool,
    cwd: &Path,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    match command {
        Command::Mcp { command } => {
            reject_top_level_scope(has_scope, "mcp")?;
            run_mcp(command, paths).await
        }
        Command::Hook { command } => {
            reject_top_level_scope(has_scope, "hook")?;
            super::hooks::run(command, &paths).await
        }
        Command::Repo { command } => {
            reject_top_level_scope(has_scope, "repo")?;
            run_repo(command, &paths, cwd).await
        }
        Command::Model { command } => {
            reject_top_level_scope(has_scope, "model")?;
            run_model(command, &paths).await
        }
        Command::Models { json } => {
            reject_top_level_scope(has_scope, "models")?;
            list_models(&paths, json).await
        }
        Command::Decide { decision, choice } => {
            reject_top_level_scope(has_scope, "decide")?;
            decide(&paths, decision, choice, interaction).await
        }
        _ => unreachable!("only unscoped commands are routed here"),
    }
}

async fn run_ai(
    paths: &CocoPaths,
    repository: PathBuf,
    args: AiArgs,
    scope_flags: bool,
    interaction: &dyn Interaction,
) -> Result<()> {
    if scope_flags {
        bail!("coco ai discovers repositories automatically; omit -a and -g");
    }
    if !interaction.is_interactive() {
        bail!(
            "coco ai requires an interactive terminal; use ordinary commands or MCP for automation"
        );
    }
    super::ai::run(paths, repository, args).await
}

async fn run_without_repository(cli: &Cli, interaction: &mut dyn Interaction) -> Result<()> {
    let has_scope = cli.scope_path.is_some() || cli.all_repos || cli.global;
    match &cli.command {
        Command::Home { command } => {
            reject_top_level_scope(has_scope, "home")?;
            super::homes::run_onboarding(command, interaction).await
        }
        Command::MovePeer { command } => {
            reject_top_level_scope(has_scope, "move-peer")?;
            super::move_workspace::run_peer(command, &CocoPaths::from_env()?).await
        }
        Command::Shell { command } => {
            reject_top_level_scope(has_scope, "shell")?;
            super::shell::run(command)
        }
        Command::Worker {
            command: WorkerCommand::List { json },
        } => {
            reject_top_level_scope(has_scope, "worker")?;
            super::workers::list(*json, &CocoPaths::from_env()?).await
        }
        Command::Worker {
            command: WorkerCommand::Setup(args),
        } => {
            reject_top_level_scope(has_scope, "worker setup")?;
            super::workers::run_setup(args, interaction).await
        }
        Command::Worker {
            command: WorkerCommand::Remove { worker },
        } => {
            reject_top_level_scope(has_scope, "worker remove")?;
            anyhow::ensure!(
                cli.home.as_deref() == Some("local"),
                "worker remove requires --home NAME (or --home local)"
            );
            super::workers::remove(worker.clone(), &CocoPaths::from_env()?).await
        }
        Command::Doctor {
            worker,
            workspace,
            json,
        } => {
            anyhow::ensure!(
                workspace.is_none(),
                "workspace diagnostics require an exact Home selection"
            );
            reject_top_level_scope(has_scope, "doctor")?;
            let paths = CocoPaths::from_env()?;
            match worker.as_deref() {
                None | Some("local") => super::doctor::run(&paths, *json).await,
                Some(name) => super::workers::doctor(&paths, name, *json).await,
            }
        }
        _ => unreachable!("repository-independent command dispatch"),
    }
}

async fn run_list(
    paths: &CocoPaths,
    repository_path: PathBuf,
    all_repos: bool,
    global: bool,
    json: bool,
    closed: bool,
) -> Result<()> {
    if global {
        bail!("coco list accepts --all-repos for an overview, not --global");
    }
    let scope = overview_scope(RepositoryScope::repository(repository_path), all_repos);
    list_workspaces(paths, scope, json, closed).await
}

pub(super) fn validate_interaction_mode(cli: &Cli) -> Result<()> {
    if cli.no_input
        && matches!(
            &cli.command,
            Command::Create(CreateArgs {
                interactive: true,
                ..
            })
        )
    {
        bail!("--interactive cannot be used with --no-input");
    }
    Ok(())
}

async fn run_limits_scoped(
    command: LimitsCommand,
    paths: &CocoPaths,
    repository_path: &Path,
    has_scope_path: bool,
    all_repos: bool,
    global: bool,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    reject_all_repos_for_reference(all_repos, "limits")?;
    match command {
        LimitsCommand::Show(args) => {
            let target = resolve_limits_target(
                paths,
                repository_path,
                has_scope_path,
                global,
                &args,
                "Inspect workspace limits",
                interaction,
            )
            .await?;
            let result = RpcClient::new(paths.socket_path.clone())
                .request(WorkspaceLimitsGetParams {
                    scope: target.scope,
                    workspace: target.workspace,
                })
                .await?;
            print_limits_result(&result, args.json)
        }
        LimitsCommand::Set(args) => {
            let target_args = LimitsTargetArgs {
                workspace: args.workspace.clone(),
                global: args.global,
                sort: args.sort,
                json: args.json,
            };
            let target = resolve_limits_target(
                paths,
                repository_path,
                has_scope_path,
                global,
                &target_args,
                "Configure workspace limits",
                interaction,
            )
            .await?;
            let patch = limits_patch(&args)?;
            let result = RpcClient::new(paths.socket_path.clone())
                .request(WorkspaceLimitsSetParams {
                    scope: target.scope,
                    workspace: target.workspace,
                    patch,
                })
                .await?;
            print_limits_result(&result, args.json)
        }
        LimitsCommand::Reset(args) => {
            let target = resolve_limits_target(
                paths,
                repository_path,
                has_scope_path,
                global,
                &args,
                "Reset workspace limits",
                interaction,
            )
            .await?;
            let result = RpcClient::new(paths.socket_path.clone())
                .request(WorkspaceLimitsResetParams {
                    scope: target.scope,
                    workspace: target.workspace,
                })
                .await?;
            print_limits_result(&result, args.json)
        }
    }
}

async fn resolve_limits_target(
    paths: &CocoPaths,
    repository_path: &Path,
    has_scope_path: bool,
    global: bool,
    args: &LimitsTargetArgs,
    title: &str,
    interaction: &mut dyn Interaction,
) -> Result<ResolvedWorkspaceTarget> {
    resolve_workspace_input_with_phases(
        paths,
        workspace_selection(
            repository_path,
            has_scope_path,
            args.workspace.clone(),
            global,
            args.sort,
        ),
        title,
        Some(
            [
                "prepared",
                "active",
                "waiting_for_approval",
                "waiting_for_input",
                "idle",
                "not_loaded",
                "system_error",
                "unavailable",
                "completed",
                "failed",
                "closed",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        ),
        interaction,
    )
    .await
}

fn limits_patch(args: &LimitsSetArgs) -> Result<WorkspaceResourcePolicyPatch> {
    let clear = args.clear.iter().copied().collect::<HashSet<_>>();
    let patch = WorkspaceResourcePolicyPatch {
        memory_high_bytes: limit_update(
            args.memory_high,
            LimitField::MemoryHigh,
            &clear,
            "memory-high",
        )?,
        memory_max_bytes: limit_update(
            args.memory_max,
            LimitField::MemoryMax,
            &clear,
            "memory-max",
        )?,
        cpu_max_millicores: limit_update(args.cpu_max, LimitField::CpuMax, &clear, "cpu-max")?,
        cpu_weight: limit_update(args.cpu_weight, LimitField::CpuWeight, &clear, "cpu-weight")?,
        tasks_max: limit_update(args.tasks_max, LimitField::TasksMax, &clear, "tasks-max")?,
    };
    if patch.is_empty() {
        bail!("set at least one limit or use --clear <FIELD>");
    }
    Ok(patch)
}

fn limit_update<T>(
    value: Option<T>,
    field: LimitField,
    clear: &HashSet<LimitField>,
    name: &str,
) -> Result<Option<ResourcePolicyUpdate<T>>> {
    if value.is_some() && clear.contains(&field) {
        bail!("--{name} conflicts with --clear {name}");
    }
    Ok(match value {
        Some(value) => Some(ResourcePolicyUpdate::Set(value)),
        None if clear.contains(&field) => Some(ResourcePolicyUpdate::Clear),
        None => None,
    })
}

fn print_limits_result(result: &WorkspaceLimitsResult, json_output: bool) -> Result<()> {
    if json_output {
        print_json(versioned(serde_json::to_value(result)?))
    } else {
        print_workspace_limits(result);
        Ok(())
    }
}

async fn run_targeted_scoped(
    command: Command,
    paths: &CocoPaths,
    repository_path: &Path,
    has_scope_path: bool,
    all_repos: bool,
    global: bool,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    match command {
        command @ (Command::Path(_) | Command::Cd(_)) => {
            navigation::run_scoped(
                command,
                paths,
                repository_path,
                has_scope_path,
                all_repos,
                global,
                interaction,
            )
            .await
        }
        Command::Close(args) => {
            run_close_scoped(
                paths,
                repository_path,
                has_scope_path,
                all_repos,
                global,
                args,
                interaction,
            )
            .await
        }
        Command::Reopen(args) => {
            run_reopen_scoped(
                paths,
                repository_path,
                has_scope_path,
                all_repos,
                global,
                args,
                interaction,
            )
            .await
        }
        Command::Delete(args) => {
            run_delete_scoped(
                paths,
                repository_path,
                has_scope_path,
                all_repos,
                global,
                args,
                interaction,
            )
            .await
        }
        Command::Send {
            workspace,
            message,
            operation_id,
            wait,
            sort,
            ..
        } => {
            run_send_scoped(
                paths,
                repository_path,
                has_scope_path,
                all_repos,
                global,
                workspace,
                sort,
                message,
                operation_id,
                wait,
                interaction,
            )
            .await
        }
        Command::Jump(args) => {
            run_jump_scoped(
                paths,
                repository_path,
                has_scope_path,
                all_repos,
                global,
                args,
                interaction,
            )
            .await
        }
        Command::Diff {
            workspace, sort, ..
        } => {
            reject_all_repos_for_reference(all_repos, "diff")?;
            let selection =
                workspace_selection(repository_path, has_scope_path, workspace, global, sort);
            run_diff(paths, selection, interaction).await
        }
        _ => unreachable!("non-targeted command routed to targeted dispatcher"),
    }
}

async fn run_close_scoped(
    paths: &CocoPaths,
    repository_path: &Path,
    has_scope_path: bool,
    all_repos: bool,
    global: bool,
    args: CloseArgs,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    reject_all_repos_for_reference(all_repos, "close")?;
    let selection = workspace_selection(
        repository_path,
        has_scope_path,
        args.workspace.clone(),
        global,
        args.sort,
    );
    run_close(paths, selection, args, interaction).await
}

async fn run_reopen_scoped(
    paths: &CocoPaths,
    repository_path: &Path,
    has_scope_path: bool,
    all_repos: bool,
    global: bool,
    args: super::args::ReopenArgs,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    reject_all_repos_for_reference(all_repos, "reopen")?;
    let selection = workspace_selection(
        repository_path,
        has_scope_path,
        args.workspace,
        global,
        args.sort,
    );
    run_reopen(paths, selection, interaction).await
}

async fn run_delete_scoped(
    paths: &CocoPaths,
    repository_path: &Path,
    has_scope_path: bool,
    all_repos: bool,
    global: bool,
    args: DeleteArgs,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    reject_all_repos_for_reference(all_repos, "delete")?;
    let selection = workspace_selection(
        repository_path,
        has_scope_path,
        args.workspace.clone(),
        global,
        args.sort,
    );
    run_delete(paths, selection, args, interaction).await
}

#[expect(
    clippy::too_many_arguments,
    reason = "the scoped send adapter keeps each independent CLI input explicit"
)]
async fn run_send_scoped(
    paths: &CocoPaths,
    repository_path: &Path,
    has_scope_path: bool,
    all_repos: bool,
    global: bool,
    workspace: Option<String>,
    sort: WorkspaceSort,
    message: Option<String>,
    operation_id: Option<String>,
    wait: bool,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    reject_all_repos_for_reference(all_repos, "send")?;
    let selection = workspace_selection(repository_path, has_scope_path, workspace, global, sort);
    run_send(paths, selection, message, operation_id, wait, interaction).await
}

async fn run_jump_scoped(
    paths: &CocoPaths,
    repository_path: &Path,
    has_scope_path: bool,
    all_repos: bool,
    global: bool,
    args: JumpArgs,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    reject_all_repos_for_reference(all_repos, "jump")?;
    let selection = workspace_selection(
        repository_path,
        has_scope_path,
        args.workspace,
        global,
        args.sort,
    );
    run_jump(paths, selection, interaction).await
}

async fn run_model(command: ModelCommand, paths: &CocoPaths) -> Result<()> {
    let ModelCommand::List { json } = command;
    list_models(paths, json).await
}

async fn run_create(
    paths: &CocoPaths,
    repository_path: PathBuf,
    has_explicit_path: bool,
    has_collection_scope: bool,
    args: CreateArgs,
    home: Option<&str>,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    if has_collection_scope {
        bail!("coco create requires one repository; omit --all-repos and --global");
    }
    if args.name.is_none() {
        require_interactive(interaction, "workspace name")?;
    } else if args.interactive {
        require_interactive(interaction, "interactive workspace creation")?;
    }
    let (repository_path, repository_root) =
        resolve_creation_repository(paths, repository_path, has_explicit_path, interaction).await?;
    let location = super::create::ReviewLocation {
        repository_root: repository_root.as_deref(),
        home,
    };
    create_workspace(paths, repository_path, args, location, interaction).await
}

async fn list_models(paths: &CocoPaths, json_output: bool) -> Result<()> {
    let models = RpcClient::new(paths.socket_path.clone())
        .request(ModelListParams {})
        .await?;
    if json_output {
        print_json(versioned_array("models", serde_json::to_value(models)?))
    } else {
        print_model_list(&models);
        Ok(())
    }
}

pub(super) fn validate_scope_selection(
    has_path: bool,
    all_repos: bool,
    global: bool,
) -> Result<()> {
    if all_repos && global {
        bail!("--all-repos and --global cannot be used together");
    }
    if has_path && all_repos {
        bail!("a repository path and --all-repos cannot be used together");
    }
    if has_path && global {
        bail!("a repository path and --global cannot be used together");
    }
    Ok(())
}

fn resolve_repository_path(cwd: &Path, path: Option<PathBuf>) -> PathBuf {
    match path {
        Some(path) if path.is_absolute() => path,
        Some(path) => cwd.join(path),
        None => cwd.to_path_buf(),
    }
}

pub(super) fn reject_top_level_scope(has_explicit_scope: bool, command: &str) -> Result<()> {
    if has_explicit_scope {
        bail!("coco {command} does not accept a leading repository path, --all-repos, or --global");
    }
    Ok(())
}

pub(super) fn overview_scope(scope: RepositoryScope, all_repos: bool) -> RepositoryScope {
    if all_repos {
        RepositoryScope::AllRepositories
    } else {
        scope
    }
}

pub(super) fn scope_for_reference(
    scope: RepositoryScope,
    reference: &str,
    global: bool,
) -> RepositoryScope {
    if global || Uuid::parse_str(reference).is_ok() {
        RepositoryScope::AllRepositories
    } else {
        scope
    }
}

pub(super) fn reject_all_repos_for_reference(all_repos: bool, command: &str) -> Result<()> {
    if all_repos {
        bail!(
            "coco {command} targets one workspace; use --global to resolve its name across repositories"
        );
    }
    Ok(())
}

struct WorkspaceSelection {
    repository_scope: RepositoryScope,
    has_explicit_path: bool,
    workspace: Option<String>,
    global: bool,
    sort: WorkspaceSort,
}

struct ResolvedWorkspaceTarget {
    scope: RepositoryScope,
    workspace: String,
    verified: bool,
}

fn workspace_selection(
    repository_path: &Path,
    has_explicit_path: bool,
    workspace: Option<String>,
    global: bool,
    sort: WorkspaceSort,
) -> WorkspaceSelection {
    WorkspaceSelection {
        repository_scope: RepositoryScope::repository(repository_path.to_path_buf()),
        has_explicit_path,
        workspace,
        global,
        sort,
    }
}

async fn resolve_interactive_repository(
    paths: &CocoPaths,
    requested_path: PathBuf,
    has_explicit_path: bool,
    interaction: &mut dyn Interaction,
) -> Result<PathBuf> {
    let client = RpcClient::new(paths.socket_path.clone());
    match client
        .request(RepositoryResolveParams {
            path: requested_path.clone(),
        })
        .await
    {
        Ok(_) => Ok(requested_path),
        Err(error)
            if !has_explicit_path
                && interaction.is_interactive()
                && is_unresolved_repository(&error) =>
        {
            choose_repository(&client, interaction).await
        }
        Err(error) => Err(error.into()),
    }
}

async fn resolve_creation_repository(
    paths: &CocoPaths,
    requested_path: PathBuf,
    has_explicit_path: bool,
    interaction: &mut dyn Interaction,
) -> Result<(PathBuf, Option<PathBuf>)> {
    let client = RpcClient::new(paths.socket_path.clone());
    match client
        .request(RepositoryResolveParams {
            path: requested_path.clone(),
        })
        .await
    {
        Ok(repository) => Ok((requested_path, Some(repository.root_path))),
        Err(error) if remote_error_code(&error) == Some("REPOSITORY_NOT_REGISTERED") => {
            Ok((requested_path, None))
        }
        Err(error)
            if !has_explicit_path
                && interaction.is_interactive()
                && remote_error_code(&error) == Some("NOT_A_GIT_REPOSITORY") =>
        {
            let root = choose_repository(&client, interaction).await?;
            Ok((root.clone(), Some(root)))
        }
        Err(error) => Err(error.into()),
    }
}

fn is_unresolved_repository(error: &RpcClientError) -> bool {
    matches!(
        remote_error_code(error),
        Some("REPOSITORY_NOT_REGISTERED" | "NOT_A_GIT_REPOSITORY")
    )
}

fn remote_error_code(error: &RpcClientError) -> Option<&str> {
    let RpcClientError::Remote(payload) = error else {
        return None;
    };
    Some(&payload.code)
}

fn is_dirty_source(error: &RpcClientError) -> bool {
    matches!(
        error,
        RpcClientError::Remote(payload) if payload.code == "DIRTY_SOURCE"
    )
}

fn dirty_source_path(error: &RpcClientError) -> Option<&str> {
    let RpcClientError::Remote(payload) = error else {
        return None;
    };
    payload.data.as_ref()?.get("repositoryPath")?.as_str()
}

async fn choose_repository(
    client: &RpcClient,
    interaction: &mut dyn Interaction,
) -> Result<PathBuf> {
    let repositories = client.request(RepositoryListParams {}).await?;
    select_repository(&repositories, interaction)
}

async fn choose_home_repository(
    client: &RpcClient,
    interaction: &mut dyn Interaction,
) -> Result<PathBuf> {
    let repositories = client.request(RepositoryListParams {}).await?;
    match repositories.as_slice() {
        [] => bail!(
            "no repositories are registered on this home; pass an absolute path before create or use repo add"
        ),
        [repository] => Ok(repository.root_path.clone()),
        [_, _, ..] if !interaction.is_interactive() => {
            bail!(
                "this home has multiple repositories; pass an absolute repository path before create"
            )
        }
        _ => select_repository(&repositories, interaction),
    }
}

fn select_repository(
    repositories: &[RepositorySummary],
    interaction: &mut dyn Interaction,
) -> Result<PathBuf> {
    if repositories.is_empty() {
        bail!("no repositories are registered; run `coco repo add <PATH>` first");
    }
    let choices = repositories
        .iter()
        .map(repository_choice)
        .collect::<Vec<_>>();
    let selected = interaction.select("Repository", &choices)?;
    Ok(repositories[selected].root_path.clone())
}

fn repository_choice(repository: &RepositorySummary) -> Choice {
    Choice::new(
        repository.display_name.clone(),
        Some(repository.root_path.display().to_string()),
    )
}

async fn resolve_workspace_input(
    paths: &CocoPaths,
    selection: WorkspaceSelection,
    title: &str,
    interaction: &mut dyn Interaction,
) -> Result<ResolvedWorkspaceTarget> {
    resolve_workspace_input_with_phases(paths, selection, title, None, interaction).await
}

async fn resolve_workspace_input_with_phases(
    paths: &CocoPaths,
    selection: WorkspaceSelection,
    title: &str,
    phases: Option<Vec<String>>,
    interaction: &mut dyn Interaction,
) -> Result<ResolvedWorkspaceTarget> {
    let WorkspaceSelection {
        repository_scope,
        has_explicit_path,
        workspace,
        global,
        sort,
    } = selection;
    if let Some(workspace) = workspace {
        return Ok(ResolvedWorkspaceTarget {
            scope: scope_for_reference(repository_scope, &workspace, global),
            workspace,
            verified: false,
        });
    }
    require_interactive(interaction, "workspace")?;
    let client = RpcClient::new(paths.socket_path.clone());
    let scope = if global {
        RepositoryScope::AllRepositories
    } else {
        let RepositoryScope::Repository { path } = repository_scope else {
            unreachable!("a non-global workspace picker always begins with a repository scope")
        };
        RepositoryScope::repository(
            resolve_interactive_repository(paths, path, has_explicit_path, interaction).await?,
        )
    };
    let mut workspaces = client
        .request(WorkspaceListParams {
            include_clients: false,
            scope,
            phases,
            include_resources: false,
            include_activity: false,
        })
        .await?;
    let had_transfers = workspaces
        .iter()
        .any(|row| row.workspace.phase.is_transfer());
    workspaces.retain(|row| !row.workspace.phase.is_transfer());
    if workspaces.is_empty() {
        if had_transfers {
            bail!("no workspaces are available to select; use `coco status` to see pending moves");
        }
        let scope_hint = if global {
            "across registered repositories"
        } else {
            "in the selected repository; use --global to choose across repositories"
        };
        bail!("no workspaces are available {scope_hint}; create one with `coco create <NAME>`");
    }
    let choices = workspace_picker::choices(
        &mut workspaces,
        sort,
        global,
        chrono::Utc::now().timestamp_millis(),
    );
    let selected = interaction.select(title, &choices)?;
    Ok(ResolvedWorkspaceTarget {
        scope: RepositoryScope::AllRepositories,
        workspace: workspaces[selected].workspace.id.clone(),
        verified: true,
    })
}

fn require_interactive(interaction: &dyn Interaction, field: &str) -> Result<()> {
    if interaction.is_interactive() {
        Ok(())
    } else {
        bail!(
            "{field} is required without interactive input; pass it explicitly or run from a terminal without --no-input"
        )
    }
}

pub(super) fn resolve_text_input(
    value: Option<String>,
    field: &str,
    prompt: &str,
    interaction: &mut dyn Interaction,
) -> Result<String> {
    if let Some(value) = value {
        return Ok(value);
    }
    require_interactive(interaction, field)?;
    interaction.text(prompt)
}

async fn run_mcp(command: McpCommand, paths: CocoPaths) -> Result<()> {
    let McpCommand::Serve {
        repository,
        allow_create,
        allow_send,
        allow_interrupt,
        allow_delete,
        allow_close,
        allow_reopen,
        confirm_changes,
        allowed_signals,
        signal_catalog,
    } = command;
    crate::mcp::serve(
        repository,
        crate::mcp::ServePermissions {
            allow_create,
            allow_send,
            allow_interrupt,
            allow_delete,
            allow_close,
            allow_reopen,
            confirm_changes,
        },
        paths.socket_path,
        allowed_signals,
        signal_catalog,
    )
    .await
}

async fn run_repo(command: RepoCommand, paths: &CocoPaths, cwd: &Path) -> Result<()> {
    let client = RpcClient::new(paths.socket_path.clone());
    match command {
        RepoCommand::Import(_) | RepoCommand::Clone { .. } | RepoCommand::ReceiveImport { .. } => {
            bail!("repository provisioning requires its dedicated home connection")
        }
        RepoCommand::Add { path } => {
            let path = resolve_repository_path(cwd, Some(path));
            let result = client.request(RepositoryRegisterParams { path }).await?;
            print_repository_registered(&result);
            Ok(())
        }
        RepoCommand::Remove { path } => {
            let path = resolve_repository_path(cwd, Some(path));
            let result = client.request(RepositoryRemoveParams { path }).await?;
            print_repository_removed(&result);
            Ok(())
        }
        RepoCommand::List { json } => {
            let result = client.request(RepositoryListParams {}).await?;
            if json {
                print_json(versioned_array(
                    "repositories",
                    serde_json::to_value(result)?,
                ))
            } else {
                print_repository_list(&result);
                Ok(())
            }
        }
    }
}

async fn create_workspace(
    paths: &CocoPaths,
    cwd: PathBuf,
    mut args: CreateArgs,
    location: super::create::ReviewLocation<'_>,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    if super::create::walkthrough_requested(&args) {
        args = super::create::walkthrough(paths, cwd.clone(), args, location, interaction).await?;
    } else {
        args.name = Some(resolve_text_input(
            args.name.take(),
            "workspace name",
            "Workspace name",
            interaction,
        )?);
        args = super::create::resolve_current_context(paths, &cwd, args).await?;
    }
    let (mut params, initial_message, should_jump) =
        normalize_create_args(cwd, args, Uuid::new_v4().to_string())?;
    let name = params.name.clone();
    let repository_path = params.repository_path.clone();
    let client = RpcClient::new(paths.socket_path.clone());
    let mut result: WorkspaceResult = match client.request(params.clone()).await {
        Ok(result) => result,
        Err(error)
            if params.changes == WorkspaceChangesRequest::Reject && is_dirty_source(&error) =>
        {
            let path = dirty_source_path(&error)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| repository_path.display().to_string());
            print_source_changes_omitted_warning(&path);
            params.changes = WorkspaceChangesRequest::Ignore;
            client.request(params).await?
        }
        Err(error) => return Err(error.into()),
    };
    let workspace_id = result.workspace.id.clone();
    let sent = initial_message.is_some();
    if let Some(message) = initial_message {
        result = request_turn(
            &client,
            RepositoryScope::repository(repository_path.clone()),
            workspace_id.clone(),
            message,
            None,
        )
        .await
        .with_context(|| {
            format!("workspace {name:?} was created, but its initial message was not accepted")
        })?;
    }
    print_workspace_created(&result);
    if should_jump {
        attach_and_jump(
            paths,
            &client,
            RepositoryScope::repository(repository_path),
            workspace_id,
        )
        .await
        .with_context(|| {
            if sent {
                format!(
                    "workspace {name:?} was created and its initial turn was accepted, but the Codex terminal UI did not open"
                )
            } else {
                format!("workspace {name:?} was created, but the Codex terminal UI did not open")
            }
        })?;
    }
    Ok(())
}

pub(super) fn normalize_create_args(
    repository_path: PathBuf,
    args: CreateArgs,
    operation_id: String,
) -> Result<(WorkspaceCreateParams, Option<String>, bool)> {
    super::create::validate_local_change_flags(
        args.carry_changes,
        args.carry_untracked,
        args.dirty,
    )?;
    let CreateArgs {
        name,
        worker,
        here: _,
        expected_worker,
        expected_base_sha,
        interactive: _,
        sort: _,
        temporary,
        keep_thread,
        base,
        base_workspace,
        context,
        fork_from,
        compact_context,
        branch,
        checkout,
        detached,
        carry_changes,
        carry_untracked,
        dirty,
        profile,
        model,
        send: initial_message,
        jump: should_jump,
    } = args;
    let name = name.context("workspace name must be resolved before creation")?;
    if checkout.is_some() && (base.is_some() || base_workspace.is_some() || fork_from.is_some()) {
        bail!("--checkout cannot be combined with --base, --base-workspace, or --fork-from");
    }
    let (base, context) = if let Some(source) = fork_from {
        (
            WorkspaceBaseRequest::Workspace {
                workspace: source.clone(),
            },
            WorkspaceContextRequest::Fork {
                source: WorkspaceContextSource::Workspace { workspace: source },
                compact: compact_context,
            },
        )
    } else {
        let base = match base_workspace {
            Some(workspace) => WorkspaceBaseRequest::Workspace { workspace },
            None => WorkspaceBaseRequest::Revision {
                revision: base.unwrap_or_else(|| "HEAD".to_owned()),
            },
        };
        let context = match context {
            Some(reference) => WorkspaceContextRequest::Fork {
                source: WorkspaceContextSource::Reference { reference },
                compact: compact_context,
            },
            None if compact_context => {
                bail!("--compact-context requires --context or --fork-from")
            }
            None => WorkspaceContextRequest::Fresh,
        };
        (base, context)
    };
    let worktree = if let Some(branch) = checkout {
        WorkspaceWorktreeRequest::ExistingBranch { branch }
    } else if detached {
        WorkspaceWorktreeRequest::Detached { base }
    } else {
        WorkspaceWorktreeRequest::NewBranch { branch, base }
    };
    let changes = if dirty || carry_untracked {
        WorkspaceChangesRequest::CarryTrackedAndUntracked
    } else if carry_changes {
        WorkspaceChangesRequest::CarryTracked
    } else {
        WorkspaceChangesRequest::Reject
    };
    Ok((
        WorkspaceCreateParams {
            repository_path,
            worker: expected_worker
                .map(|worker| WorkspaceWorkerRequest::Pinned(*worker))
                .or_else(|| worker.map(WorkspaceWorkerRequest::Named)),
            expected_base_sha,
            temporary: temporary.then_some(crate::domain::TemporaryWorkspacePolicy { keep_thread }),
            name: name.clone(),
            context,
            worktree,
            changes,
            profile: profile.unwrap_or_else(|| super::args::DEFAULT_PROFILE_NAME.to_owned()),
            model,
            operation_id,
        },
        initial_message,
        should_jump,
    ))
}

async fn list_workspaces(
    paths: &CocoPaths,
    scope: RepositoryScope,
    json_output: bool,
    closed: bool,
) -> Result<()> {
    let include_repository = matches!(scope, RepositoryScope::AllRepositories);
    let mut result = RpcClient::new(paths.socket_path.clone())
        .request(WorkspaceListParams {
            include_clients: false,
            scope,
            phases: closed.then(|| vec!["closed".to_owned()]),
            include_resources: false,
            include_activity: false,
        })
        .await?;
    sort_workspace_collection(&mut result);
    if json_output {
        print_json(versioned_array("workspaces", serde_json::to_value(result)?))
    } else {
        print_workspace_list(&result, include_repository, false);
        Ok(())
    }
}

async fn run_status(
    paths: &CocoPaths,
    repository_path: PathBuf,
    args: StatusArgs,
    all_repos: bool,
    global: bool,
) -> Result<()> {
    let projection = StatusProjection::from(&args);
    let layout = StatusLayout::from(&args);
    let query = CollectionQuery::new(&args.sort, &args.state, &args.exclude_state, projection)?;
    let repository_scope = RepositoryScope::repository(repository_path);
    if let Some(workspace) = args.workspace {
        if all_repos {
            bail!(
                "coco status WORKSPACE targets one workspace; use --global to resolve its name across repositories"
            );
        }
        let scope = scope_for_reference(repository_scope, &workspace, global);
        return show_status(paths, scope, workspace, args.follow, projection, args.json).await;
    }
    if global {
        bail!(
            "coco status --global requires a workspace name or ID; use --all-repos for an overview"
        );
    }
    let scope = overview_scope(repository_scope, all_repos);
    if args.follow {
        follow_status_collection(
            &RpcClient::new(paths.socket_path.clone()),
            scope,
            projection,
            layout,
            query,
        )
        .await
    } else {
        show_status_collection(paths, scope, projection, layout, query, args.json).await
    }
}

async fn show_status_collection(
    paths: &CocoPaths,
    scope: RepositoryScope,
    projection: StatusProjection,
    layout: StatusLayout,
    query: CollectionQuery,
    json_output: bool,
) -> Result<()> {
    let include_repository = matches!(scope, RepositoryScope::AllRepositories);
    let client = RpcClient::new(paths.socket_path.clone());
    let snapshot = query.read(&client, scope, projection, json_output).await?;
    if json_output {
        print_json(status_collection_json(
            &snapshot.workspaces,
            snapshot.usage.as_deref(),
            snapshot.quota.as_ref(),
        )?)
    } else {
        print_workspace_status_list(
            &snapshot.workspaces,
            include_repository,
            layout,
            snapshot.usage.as_deref(),
            snapshot.quota.as_ref(),
            query.filtered(),
        );
        Ok(())
    }
}

async fn run_close(
    paths: &CocoPaths,
    selection: WorkspaceSelection,
    args: CloseArgs,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    let target = resolve_workspace_input(paths, selection, "Close workspace", interaction).await?;
    close_target(LifecycleClient::new(paths, None), target, args, interaction).await
}

async fn close_target(
    client: LifecycleClient,
    target: ResolvedWorkspaceTarget,
    args: CloseArgs,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    let mut discard_changes = args.discard_changes;
    let mut preview = client
        .request(WorkspaceCloseParams {
            scope: target.scope.clone(),
            workspace: target.workspace.clone(),
            archive_thread: args.archive_thread,
            discard_changes,
            dry_run: true,
            expected_plan: None,
        })
        .await?;
    if args.dry_run {
        print_retirement_plan("Close", &preview.plan);
        return Ok(());
    }

    if preview.plan.has_local_changes() && !discard_changes {
        if args.yes || !interaction.is_interactive() {
            print_retirement_plan("Close", &preview.plan);
        }
        if args.yes {
            bail!(
                "--yes does not discard local changes; add --discard-changes after reviewing them"
            );
        }
        require_interactive(interaction, "confirmation")?;
        discard_changes = true;
        preview = client
            .request(WorkspaceCloseParams {
                scope: target.scope.clone(),
                workspace: preview.plan.workspace_id.clone(),
                archive_thread: args.archive_thread,
                discard_changes,
                dry_run: true,
                expected_plan: None,
            })
            .await?;
    }
    if !preview.plan.blockers.is_empty() {
        print_retirement_plan("Close", &preview.plan);
        bail!("workspace cannot be closed while the listed blockers remain");
    }
    if discard_changes && preview.plan.has_local_changes() && !args.yes {
        print_retirement_plan("Close", &preview.plan);
        require_interactive(interaction, "confirmation")?;
        if !interaction.confirm("Discard every listed local change and close this workspace?")? {
            bail!("workspace close cancelled");
        }
    }
    let result = client
        .request(WorkspaceCloseParams {
            scope: target.scope,
            workspace: preview.plan.workspace_id.clone(),
            archive_thread: args.archive_thread,
            discard_changes,
            dry_run: false,
            expected_plan: Some(preview.plan),
        })
        .await?;
    print_workspace_closed(&result);
    Ok(())
}

async fn run_reopen(
    paths: &CocoPaths,
    selection: WorkspaceSelection,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    let target = resolve_workspace_input_with_phases(
        paths,
        selection,
        "Reopen workspace",
        Some(vec!["closed".to_owned()]),
        interaction,
    )
    .await?;
    reopen_target(LifecycleClient::new(paths, None), target).await
}

async fn reopen_target(client: LifecycleClient, target: ResolvedWorkspaceTarget) -> Result<()> {
    let result = client
        .request(WorkspaceReopenParams {
            scope: target.scope,
            workspace: target.workspace,
        })
        .await?;
    print_workspace_reopened(&result);
    Ok(())
}

async fn run_delete(
    paths: &CocoPaths,
    selection: WorkspaceSelection,
    args: DeleteArgs,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    let target = resolve_workspace_input_with_phases(
        paths,
        selection,
        "Delete workspace",
        Some(
            [
                "prepared",
                "active",
                "waiting_for_approval",
                "waiting_for_input",
                "idle",
                "not_loaded",
                "system_error",
                "unavailable",
                "provisioning",
                "starting",
                "completed",
                "failed",
                "closed",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        ),
        interaction,
    )
    .await?;
    delete_target(LifecycleClient::new(paths, None), target, args, interaction).await
}

async fn delete_target(
    client: LifecycleClient,
    target: ResolvedWorkspaceTarget,
    args: DeleteArgs,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    let mut params = WorkspaceDeleteParams {
        scope: target.scope,
        workspace: target.workspace,
        delete_thread: !args.keep_thread,
        delete_branch: !args.keep_branch,
        discard_changes: args.discard_changes,
        discard_unretained_commits: args.discard_unretained_commits,
        dry_run: true,
        expected_plan: None,
    };
    let mut preview = client.request(params.clone()).await?;
    if args.dry_run {
        print_retirement_plan("Delete", &preview.plan);
        return Ok(());
    }
    params.workspace = preview.plan.workspace_id.clone();
    // Only the explicit final discard question may expand loss policy in an
    // interactive run. --yes merely skips that question for supplied policies.
    let needs_discard = (preview.plan.has_local_changes() && !params.discard_changes)
        || (preview.plan.unretained_commit_count > 0 && !params.discard_unretained_commits);
    if needs_discard && !args.yes && interaction.is_interactive() {
        params.discard_changes |= preview.plan.has_local_changes();
        params.discard_unretained_commits |= preview.plan.unretained_commit_count > 0;
        preview = client.request(params.clone()).await?;
    }
    print_retirement_plan("Delete", &preview.plan);
    if !preview.plan.blockers.is_empty() {
        bail!(
            "workspace cannot be deleted while the listed blockers remain; --yes does not authorize discarding changes or commits"
        );
    }
    if !args.yes {
        require_interactive(interaction, "confirmation")?;
        let question = deletion_confirmation(&preview.plan);
        if !interaction.confirm(question)? {
            bail!("workspace deletion cancelled");
        }
    }
    params.workspace = preview.plan.workspace_id.clone();
    params.dry_run = false;
    params.expected_plan = Some(preview.plan);
    let result = client.request(params).await?;
    print_workspace_deleted(&result);
    Ok(())
}

fn deletion_confirmation(plan: &crate::protocol::WorkspaceRetirementPlan) -> &'static str {
    match (plan.has_local_changes(), plan.unretained_commit_count > 0) {
        (true, true) => {
            "Discard the listed local changes and unretained commits, and permanently delete this workspace?"
        }
        (true, false) => "Discard the listed local changes and permanently delete this workspace?",
        (false, true) => {
            "Discard the listed unretained commits and permanently delete this workspace?"
        }
        (false, false) => "Permanently apply this deletion plan?",
    }
}

async fn run_send(
    paths: &CocoPaths,
    selection: WorkspaceSelection,
    message: Option<String>,
    operation_id: Option<String>,
    wait: bool,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    let mut target =
        resolve_workspace_input(paths, selection, "Send to workspace", interaction).await?;
    if message.is_none() && !target.verified {
        let result = RpcClient::new(paths.socket_path.clone())
            .request(WorkspaceGetParams {
                include_clients: false,
                scope: target.scope.clone(),
                workspace: target.workspace.clone(),
                include_resources: false,
            })
            .await?;
        if let Ok(id) = Uuid::try_parse(&target.workspace)
            && result.workspace.id != id.to_string()
        {
            bail!("the exact workspace ID is no longer available");
        }
        target.workspace = result.workspace.id;
        target.verified = true;
    }
    let message = resolve_text_input(message, "message", "Message", interaction)?;
    send(
        paths,
        target.scope,
        target.workspace,
        message,
        operation_id,
        wait,
    )
    .await
}

async fn show_status(
    paths: &CocoPaths,
    scope: RepositoryScope,
    workspace: String,
    follow: bool,
    projection: StatusProjection,
    json_output: bool,
) -> Result<()> {
    let client = RpcClient::new(paths.socket_path.clone());
    let query = DetailQuery {
        scope,
        reference: &workspace,
        projection,
        json: json_output,
        exact_id: false,
    };
    if follow {
        return follow_status(projection, None, async || query.read(&client).await).await;
    }
    let detail = query.read(&client).await?;
    if json_output {
        print_json(status_json(
            &detail.status,
            detail.usage.as_ref(),
            detail.quota.as_ref(),
        )?)
    } else {
        print_status(
            &detail.status,
            projection.resources,
            detail.usage.as_ref(),
            detail.quota.as_ref(),
        );
        Ok(())
    }
}

async fn send(
    paths: &CocoPaths,
    scope: RepositoryScope,
    workspace: String,
    message: String,
    operation_id: Option<String>,
    wait: bool,
) -> Result<()> {
    let client = RpcClient::new(paths.socket_path.clone());
    let operation_id = operation_id.unwrap_or_else(|| Uuid::new_v4().to_string());
    let result = request_turn(
        &client,
        scope,
        workspace,
        message,
        Some(operation_id.clone()),
    )
    .await?;
    if wait {
        wait_for_turn(&client, &operation_id).await
    } else {
        print_turn_started(&result);
        Ok(())
    }
}

async fn run_jump(
    paths: &CocoPaths,
    selection: WorkspaceSelection,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    let target = resolve_workspace_input(paths, selection, "Open workspace", interaction).await?;
    jump_to_workspace(paths, target.scope, target.workspace).await
}

async fn request_turn(
    client: &RpcClient,
    scope: RepositoryScope,
    workspace: String,
    message: String,
    operation_id: Option<String>,
) -> Result<WorkspaceResult> {
    if message.trim().is_empty() {
        bail!("message must not be empty");
    }
    let operation_id = operation_id.unwrap_or_else(|| Uuid::new_v4().to_string());
    client
        .request(TurnStartParams {
            scope,
            workspace,
            message,
            operation_id: operation_id.clone(),
        })
        .await
        .with_context(|| {
            format!(
                "turn operation ID: {operation_id}; reuse it with --operation-id only when retrying this exact send"
            )
        })
}

async fn jump_to_workspace(
    paths: &CocoPaths,
    scope: RepositoryScope,
    workspace: String,
) -> Result<()> {
    attach_and_jump(
        paths,
        &RpcClient::new(paths.socket_path.clone()),
        scope,
        workspace,
    )
    .await
}

async fn attach_and_jump(
    paths: &CocoPaths,
    client: &RpcClient,
    scope: RepositoryScope,
    workspace: String,
) -> Result<()> {
    let result = client
        .request(WorkspaceAttachParams {
            scope,
            workspace,
            client: Some(super::clients::native_tui_metadata().await),
        })
        .await?;
    jump(paths, client, result).await
}

async fn show_diff(paths: &CocoPaths, scope: RepositoryScope, workspace: String) -> Result<()> {
    let result = RpcClient::new(paths.socket_path.clone())
        .request(WorkspaceDiffParams {
            scope,
            workspace,
            max_bytes: None,
        })
        .await?;
    print_diff(&result);
    Ok(())
}

async fn run_diff(
    paths: &CocoPaths,
    selection: WorkspaceSelection,
    interaction: &mut dyn Interaction,
) -> Result<()> {
    let target =
        resolve_workspace_input(paths, selection, "Inspect workspace", interaction).await?;
    show_diff(paths, target.scope, target.workspace).await
}
