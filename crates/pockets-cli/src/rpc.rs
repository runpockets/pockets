//! JSON RPC dispatcher mapping frontend command names to `pockets-core` calls.

use serde::Deserialize;
use serde_json::{json, Value};

use pockets_core::{
    creation, development_commands, fs_browser, github_install, hub, project_lifecycle,
    project_preview, resource_monitor, revision_commands, runtime_settings, upstream, AppContext,
};

fn parse_args<T: for<'de> Deserialize<'de>>(body: Value) -> Result<T, String> {
    serde_json::from_value(body).map_err(|err| format!("Invalid command arguments: {err}"))
}

fn to_json<T: serde::Serialize>(value: T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|err| format!("Could not serialize response: {err}"))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IdArg {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectIdArg {
    project_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PreviewStatusArgs {
    project_id: String,
    cursor: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PreviewReviewArgs {
    project_id: String,
    decision: project_preview::ApiDecision,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PreviewNetworkSetArgs {
    project_id: String,
    hosts: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateDevArgs {
    parent_path: String,
    name: String,
    folder_name: String,
    #[serde(default)]
    id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportDevArgs {
    id: String,
    parent_path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinkDevArgs {
    #[serde(default)]
    id: Option<String>,
    folder_path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InspectPocketizeArgs {
    folder_path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PocketizeDevArgs {
    folder_path: String,
    name: String,
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportArgs {
    folder_path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RestoreRevisionArgs {
    id: String,
    revision_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RestoreVersionArgs {
    id: String,
    revision_id: String,
    subject: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetTailscaleArgs {
    id: String,
    enabled: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StorageEnvArgs {
    id: String,
    environment: runtime_settings::Environment,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetStorageGrantArgs {
    id: String,
    environment: runtime_settings::Environment,
    kind: pockets_core::storage_grants::GrantKind,
    name: String,
    service: String,
    mount_target: String,
    host_path: String,
    access: pockets_core::manifest::FolderAccess,
    #[serde(default)]
    workload: Option<pockets_core::manifest::WorkloadKind>,
}

fn default_folder_access() -> pockets_core::manifest::FolderAccess {
    pockets_core::manifest::FolderAccess::ReadOnly
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AddStorageGrantArgs {
    id: String,
    environment: runtime_settings::Environment,
    #[serde(default)]
    service: Option<String>,
    host_path: String,
    #[serde(default = "default_folder_access")]
    access: pockets_core::manifest::FolderAccess,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AddNasStorageGrantArgs {
    id: String,
    environment: runtime_settings::Environment,
    #[serde(default)]
    service: Option<String>,
    share_url: String,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default = "default_folder_access")]
    access: pockets_core::manifest::FolderAccess,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RevokeStorageGrantArgs {
    id: String,
    environment: runtime_settings::Environment,
    kind: pockets_core::storage_grants::GrantKind,
    name: String,
    service: String,
    mount_target: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReconnectNasGrantArgs {
    id: String,
    environment: runtime_settings::Environment,
    name: String,
    service: String,
    mount_target: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectLogsArgs {
    id: String,
    #[serde(default)]
    service: Option<String>,
    #[serde(default)]
    tail: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetNetworkModeArgs {
    id: String,
    mode: pockets_core::projects::NetworkMode,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetMemoryLimitArgs {
    id: String,
    #[serde(default)]
    memory_bytes: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetPodmanMemoryArgs {
    memory_mib: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RestoreDataSnapshotArgs {
    id: String,
    snapshot_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeSettingsArgs {
    id: String,
    environment: runtime_settings::Environment,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChangeRuntimeSettingsArgs {
    id: String,
    environment: runtime_settings::Environment,
    change: runtime_settings::Change,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AddGitHubArgs {
    source: String,
    #[serde(default)]
    dest_parent: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InspectGitHubArgs {
    source: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportGitHubRepoArgs {
    source: String,
    dest_parent: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    folder_name: Option<String>,
    #[serde(default)]
    strategy: github_install::GitHubImportStrategy,
    #[serde(default)]
    watch_upstream: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InspectPastedComposeArgs {
    compose_yaml: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportPastedComposeArgs {
    compose_yaml: String,
    dest_parent: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    folder_name: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ListHubArgs {
    #[serde(default)]
    force: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckHubSubmissionArgs {
    id: String,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    verify_remote: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckUpstreamArgs {
    id: String,
    #[serde(default)]
    force: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WatchUpstreamArgs {
    id: String,
    source: String,
}

fn default_pull_mode() -> upstream::PullMode {
    upstream::PullMode::FastForward
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullUpstreamArgs {
    id: String,
    #[serde(default = "default_pull_mode")]
    mode: upstream::PullMode,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BrowseDirectoryArgs {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    show_hidden: bool,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CheckAppUpdateArgs {
    #[serde(default)]
    force: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetDefaultRuntimeArgs {
    engine: pockets_core::engine::EngineKind,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct BootstrapRuntimeEngineArgs {
    #[serde(default)]
    engine: Option<pockets_core::engine::EngineKind>,
}

pub async fn dispatch(
    ctx: &AppContext,
    command: &str,
    body: Value,
    remote_client: bool,
    request_host: Option<&str>,
) -> Result<Value, String> {
    match command {
        "check_app_update" => {
            let args: CheckAppUpdateArgs = if body.is_null() {
                CheckAppUpdateArgs::default()
            } else {
                parse_args(body)?
            };
            to_json(pockets_core::app_update::check_for_update(args.force).await)
        }
        "apply_app_update" => to_json(pockets_core::app_update::apply_update().await?),
        "detect_runtime" => to_json(pockets_core::detect_runtime_for_context(ctx).await),
        "detect_runtime_overview" => to_json(pockets_core::detect_runtime_overview(ctx).await),
        "set_default_runtime" => {
            let args: SetDefaultRuntimeArgs = parse_args(body)?;
            to_json(pockets_core::set_default_runtime(ctx, args.engine).await?)
        }
        "bootstrap_runtime" => to_json(
            pockets_core::bootstrap_runtime_for_context(ctx, None)
                .await
                .active
                .to_legacy_report(),
        ),
        "bootstrap_runtime_engine" => {
            let args: BootstrapRuntimeEngineArgs = if body.is_null() {
                BootstrapRuntimeEngineArgs::default()
            } else {
                parse_args(body)?
            };
            to_json(pockets_core::bootstrap_runtime_for_context(ctx, args.engine).await)
        }
        "inspect_podman_external_drives_plan" => {
            to_json(pockets_core::podman_volumes::inspect_podman_external_drives_plan(ctx).await?)
        }
        "enable_podman_external_drives" => {
            to_json(pockets_core::podman_volumes::enable_podman_external_drives(ctx).await?)
        }
        "disable_podman_external_drives" => {
            to_json(pockets_core::podman_volumes::disable_podman_external_drives(ctx).await?)
        }
        "set_podman_machine_memory" => {
            let args: SetPodmanMemoryArgs = parse_args(body)?;
            to_json(
                pockets_core::podman_volumes::set_podman_machine_memory(ctx, args.memory_mib)
                    .await?,
            )
        }
        "detect_tailscale" => to_json(pockets_core::detect_tailscale(ctx).await?),

        "list_projects" => to_json(creation::list_projects(ctx).await?),
        "import_project" => {
            let args: ImportArgs = parse_args(body)?;
            to_json(
                creation::import_project(ctx, fs_browser::expand_tilde(&args.folder_path)).await?,
            )
        }
        "build_project" => {
            let args: IdArg = parse_args(body)?;
            to_json(creation::build_project(ctx, args.id).await?)
        }
        "project_build_status" => {
            let args: IdArg = parse_args(body)?;
            to_json(creation::project_build_status(ctx, args.id).await?)
        }

        "development_status" => {
            let args: IdArg = parse_args(body)?;
            let mut status = development_commands::development_status(ctx, args.id).await?;
            if remote_client || is_headless_host() {
                status.remote_host = true;
                let remote_hostname = remote_client
                    .then_some(request_host)
                    .flatten()
                    .map(strip_host_port);
                status.ssh_target = Some(ssh_target_hint(remote_hostname));
            }
            to_json(status)
        }
        "create_development_project" => {
            let args: CreateDevArgs = parse_args(body)?;
            to_json(
                development_commands::create_development_project(
                    ctx,
                    fs_browser::expand_tilde(&args.parent_path),
                    args.name,
                    args.folder_name,
                    args.id,
                )
                .await?,
            )
        }
        "export_development_project" => {
            let args: ExportDevArgs = parse_args(body)?;
            to_json(
                development_commands::export_development_project(
                    ctx,
                    args.id,
                    fs_browser::expand_tilde(&args.parent_path),
                )
                .await?,
            )
        }
        "link_development_folder" => {
            let args: LinkDevArgs = parse_args(body)?;
            to_json(
                development_commands::link_development_folder(
                    ctx,
                    args.id,
                    fs_browser::expand_tilde(&args.folder_path),
                )
                .await?,
            )
        }
        "inspect_pocketize_folder" => {
            let args: InspectPocketizeArgs = parse_args(body)?;
            to_json(
                development_commands::inspect_pocketize_folder(
                    ctx,
                    fs_browser::expand_tilde(&args.folder_path),
                )
                .await?,
            )
        }
        "pocketize_development_folder" => {
            let args: PocketizeDevArgs = parse_args(body)?;
            to_json(
                development_commands::pocketize_development_folder(
                    ctx,
                    fs_browser::expand_tilde(&args.folder_path),
                    args.name,
                    args.id,
                )
                .await?,
            )
        }
        "unlink_development_folder" => {
            let args: IdArg = parse_args(body)?;
            development_commands::unlink_development_folder(ctx, args.id).await?;
            Ok(Value::Null)
        }
        "sync_development_project" => {
            let args: IdArg = parse_args(body)?;
            to_json(development_commands::sync_development_project(ctx, args.id).await?)
        }
        "open_development_folder" => {
            let args: IdArg = parse_args(body)?;
            development_commands::open_development_folder(ctx, args.id).await?;
            Ok(Value::Null)
        }
        "copy_development_location" => {
            let args: IdArg = parse_args(body)?;
            to_json(development_commands::copy_development_location(ctx, args.id).await?)
        }
        "restore_project_version" => {
            let args: RestoreVersionArgs = parse_args(body)?;
            to_json(
                development_commands::restore_project_version(
                    ctx,
                    args.id,
                    args.revision_id,
                    args.subject,
                )
                .await?,
            )
        }

        "project_preview_start" => {
            let args: ProjectIdArg = parse_args(body)?;
            to_json(
                project_preview::project_preview_start(ctx, args.project_id, remote_client).await?,
            )
        }
        "project_preview_status" => {
            let args: PreviewStatusArgs = parse_args(body)?;
            to_json(
                project_preview::project_preview_status(
                    ctx,
                    args.project_id,
                    args.cursor,
                    remote_client,
                )
                .await?,
            )
        }
        "project_preview_stop" => {
            let args: ProjectIdArg = parse_args(body)?;
            to_json(project_preview::project_preview_stop(ctx, args.project_id).await?)
        }
        "project_preview_open" => {
            let args: ProjectIdArg = parse_args(body)?;
            to_json(
                project_preview::project_preview_open(ctx, args.project_id, false, remote_client)
                    .await?,
            )
        }
        "project_preview_logs" => {
            let args: ProjectIdArg = parse_args(body)?;
            to_json(project_preview::project_preview_logs(ctx, args.project_id).await?)
        }
        "project_preview_network" => {
            let args: ProjectIdArg = parse_args(body)?;
            to_json(project_preview::project_preview_network(ctx, args.project_id).await?)
        }
        "set_project_preview_network" => {
            let args: PreviewNetworkSetArgs = parse_args(body)?;
            to_json(
                project_preview::set_project_preview_network(ctx, args.project_id, args.hosts)
                    .await?,
            )
        }
        "project_preview_review_api_access" => {
            let args: PreviewReviewArgs = parse_args(body)?;
            to_json(
                project_preview::project_preview_review_api_access(
                    ctx,
                    args.project_id,
                    args.decision,
                    remote_client,
                )
                .await?,
            )
        }

        "list_project_revisions" => {
            let args: IdArg = parse_args(body)?;
            to_json(revision_commands::list_project_revisions(ctx, args.id).await?)
        }
        "restore_project_revision" => {
            let args: RestoreRevisionArgs = parse_args(body)?;
            to_json(
                revision_commands::restore_project_revision(ctx, args.id, args.revision_id).await?,
            )
        }
        "list_project_versions" => {
            let args: IdArg = parse_args(body)?;
            to_json(revision_commands::list_project_versions(ctx, args.id).await?)
        }

        "project_status" => {
            let args: IdArg = parse_args(body)?;
            to_json(project_lifecycle::project_status(ctx, args.id).await?)
        }
        "start_project" => {
            let args: IdArg = parse_args(body)?;
            to_json(project_lifecycle::start_project(ctx, args.id).await?)
        }
        "stop_project" => {
            let args: IdArg = parse_args(body)?;
            to_json(project_lifecycle::stop_project(ctx, args.id).await?)
        }
        "delete_project" => {
            let args: IdArg = parse_args(body)?;
            project_lifecycle::delete_project(ctx, args.id).await?;
            Ok(Value::Null)
        }
        "reset_project_data" => {
            let args: IdArg = parse_args(body)?;
            to_json(project_lifecycle::reset_project_data(ctx, args.id).await?)
        }
        "open_project" => {
            let args: IdArg = parse_args(body)?;
            to_json(project_lifecycle::open_project(ctx, args.id, false, remote_client).await?)
        }
        "set_project_tailscale" => {
            let args: SetTailscaleArgs = parse_args(body)?;
            to_json(project_lifecycle::set_project_tailscale(ctx, args.id, args.enabled).await?)
        }
        "project_logs" => {
            let args: ProjectLogsArgs = parse_args(body)?;
            to_json(
                project_lifecycle::project_service_logs(ctx, args.id, args.service, args.tail)
                    .await?,
            )
        }
        "set_project_network_mode" => {
            let args: SetNetworkModeArgs = parse_args(body)?;
            to_json(project_lifecycle::set_project_network_mode(ctx, args.id, args.mode).await?)
        }
        "set_project_memory_limit" => {
            let args: SetMemoryLimitArgs = parse_args(body)?;
            to_json(
                project_lifecycle::set_project_memory_limit(ctx, args.id, args.memory_bytes)
                    .await?,
            )
        }
        "list_project_data_snapshots" => {
            let args: IdArg = parse_args(body)?;
            to_json(project_lifecycle::list_project_data_snapshots(ctx, args.id).await?)
        }
        "project_backup_coverage" => {
            let args: IdArg = parse_args(body)?;
            to_json(project_lifecycle::project_backup_coverage(ctx, args.id).await?)
        }
        "restore_project_data_snapshot" => {
            let args: RestoreDataSnapshotArgs = parse_args(body)?;
            to_json(
                project_lifecycle::restore_project_data_snapshot(ctx, args.id, args.snapshot_id)
                    .await?,
            )
        }

        "project_runtime_settings" => {
            let args: RuntimeSettingsArgs = parse_args(body)?;
            to_json(
                runtime_settings::project_runtime_settings(ctx, args.id, args.environment).await?,
            )
        }
        "change_project_runtime_settings" => {
            let args: ChangeRuntimeSettingsArgs = parse_args(body)?;
            to_json(
                runtime_settings::change_project_runtime_settings(
                    ctx,
                    args.id,
                    args.environment,
                    args.change,
                )
                .await?,
            )
        }

        "resource_snapshot" => to_json(resource_monitor::resource_snapshot(ctx).await?),

        "list_storage_slots" => {
            let args: IdArg = parse_args(body)?;
            to_json(project_lifecycle::list_project_storage_slots(ctx, args.id).await?)
        }
        "list_storage_grants" => {
            let args: StorageEnvArgs = parse_args(body)?;
            to_json(
                project_lifecycle::list_project_storage_grants(ctx, args.id, args.environment)
                    .await?,
            )
        }
        "set_storage_grant" => {
            let args: SetStorageGrantArgs = parse_args(body)?;
            to_json(
                project_lifecycle::set_project_storage_grant(
                    ctx,
                    args.id,
                    args.environment,
                    args.kind,
                    args.name,
                    args.service,
                    args.mount_target,
                    fs_browser::expand_tilde(&args.host_path),
                    args.access,
                    args.workload,
                )
                .await?,
            )
        }
        "add_storage_grant" => {
            let args: AddStorageGrantArgs = parse_args(body)?;
            to_json(
                project_lifecycle::add_project_storage_grant(
                    ctx,
                    args.id,
                    args.environment,
                    args.service,
                    fs_browser::expand_tilde(&args.host_path),
                    args.access,
                )
                .await?,
            )
        }
        "add_nas_storage_grant" => {
            let args: AddNasStorageGrantArgs = parse_args(body)?;
            to_json(
                project_lifecycle::add_project_nas_grant(
                    ctx,
                    args.id,
                    args.environment,
                    args.service,
                    args.share_url,
                    args.username,
                    args.password,
                    args.access,
                )
                .await?,
            )
        }
        "reconnect_nas_storage_grant" => {
            let args: ReconnectNasGrantArgs = parse_args(body)?;
            to_json(
                project_lifecycle::reconnect_project_nas_grant(
                    ctx,
                    args.id,
                    args.environment,
                    args.name,
                    args.service,
                    args.mount_target,
                )
                .await?,
            )
        }
        "revoke_storage_grant" => {
            let args: RevokeStorageGrantArgs = parse_args(body)?;
            to_json(
                project_lifecycle::revoke_project_storage_grant(
                    ctx,
                    args.id,
                    args.environment,
                    args.kind,
                    args.name,
                    args.service,
                    args.mount_target,
                )
                .await?,
            )
        }
        "check_storage_health" => {
            let args: StorageEnvArgs = parse_args(body)?;
            to_json(
                project_lifecycle::check_project_storage_health(ctx, args.id, args.environment)
                    .await?,
            )
        }

        "list_hub_pockets" => {
            let args: ListHubArgs = if body.is_null() {
                ListHubArgs::default()
            } else {
                parse_args(body)?
            };
            to_json(hub::list_hub_pockets(ctx, args.force).await?)
        }

        "check_hub_submission" => {
            let args: CheckHubSubmissionArgs = parse_args(body)?;
            to_json(hub::check_hub_submission(ctx, &args.id, args.repo, args.verify_remote).await?)
        }

        "inspect_github_pocket" => {
            let args: InspectGitHubArgs = parse_args(body)?;
            to_json(github_install::inspect_github_pocket(ctx, &args.source).await?)
        }

        "inspect_github_repo" => {
            let args: InspectGitHubArgs = parse_args(body)?;
            to_json(github_install::inspect_github_repo(ctx, &args.source).await?)
        }

        "add_github_pocket" => {
            let args: AddGitHubArgs = parse_args(body)?;
            to_json(
                github_install::add_github_pocket(
                    ctx,
                    &args.source,
                    args.dest_parent.as_deref().map(fs_browser::expand_tilde),
                )
                .await?,
            )
        }

        "import_github_repo" => {
            let args: ImportGitHubRepoArgs = parse_args(body)?;
            to_json(
                github_install::import_github_repo(
                    ctx,
                    &args.source,
                    fs_browser::expand_tilde(&args.dest_parent),
                    args.name,
                    args.id,
                    args.folder_name,
                    args.strategy,
                    args.watch_upstream,
                )
                .await?,
            )
        }

        "inspect_pasted_compose" => {
            let args: InspectPastedComposeArgs = parse_args(body)?;
            to_json(github_install::inspect_pasted_compose(&args.compose_yaml)?)
        }

        "import_pasted_compose" => {
            let args: ImportPastedComposeArgs = parse_args(body)?;
            to_json(
                github_install::import_pasted_compose(
                    ctx,
                    &args.compose_yaml,
                    fs_browser::expand_tilde(&args.dest_parent),
                    args.name,
                    args.id,
                    args.folder_name,
                )
                .await?,
            )
        }

        "check_project_upstream" => {
            let args: CheckUpstreamArgs = parse_args(body)?;
            to_json(upstream::check_project_upstream(ctx, &args.id, args.force).await?)
        }

        "pull_project_upstream" => {
            let args: PullUpstreamArgs = parse_args(body)?;
            to_json(upstream::pull_project_upstream(ctx, &args.id, args.mode).await?)
        }

        "watch_project_upstream" => {
            let args: WatchUpstreamArgs = parse_args(body)?;
            to_json(upstream::watch_project_upstream(ctx, &args.id, &args.source).await?)
        }

        "unwatch_project_upstream" => {
            let args: IdArg = parse_args(body)?;
            let ctx = ctx.clone();
            tokio::task::spawn_blocking(move || upstream::unwatch_project_upstream(&ctx, &args.id))
                .await
                .map_err(|_| "Stopping upstream watch was interrupted.".to_owned())??;
            Ok(json!(null))
        }

        "acknowledge_project_upstream" => {
            let args: IdArg = parse_args(body)?;
            let ctx = ctx.clone();
            tokio::task::spawn_blocking(move || {
                upstream::acknowledge_project_upstream(&ctx, &args.id)
            })
            .await
            .map_err(|_| "Acknowledging upstream update was interrupted.".to_owned())??
            .pipe(to_json)
        }

        "browse_directory" => {
            let args: BrowseDirectoryArgs = parse_args(body)?;
            tokio::task::spawn_blocking(move || {
                fs_browser::browse_directory(args.path.as_deref(), args.show_hidden)
            })
            .await
            .map_err(|_| "Reading folder contents was interrupted.".to_owned())??
            .pipe(to_json)
        }

        // Web daemon uses deterministic icon/accent cards rather than macOS WKWebView captures.
        "pocket_thumb" => Ok(Value::Null),
        "pocket_thumb_capture" | "project_preview_set_bounds" | "project_preview_hide" => {
            Ok(json!(null))
        }

        other => Err(format!("Unknown Pockets command '{other}'.")),
    }
}

trait Pipe: Sized {
    fn pipe<R>(self, f: impl FnOnce(Self) -> R) -> R {
        f(self)
    }
}

impl<T> Pipe for T {}

fn is_headless_host() -> bool {
    let has_ssh = std::env::var_os("SSH_CONNECTION").is_some_and(|v| !v.is_empty())
        || std::env::var_os("SSH_TTY").is_some_and(|v| !v.is_empty())
        || std::env::var_os("SSH_CLIENT").is_some_and(|v| !v.is_empty());
    #[cfg(target_os = "macos")]
    {
        has_ssh
    }
    #[cfg(not(target_os = "macos"))]
    {
        let has_display = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
            || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        has_ssh || !has_display
    }
}

fn strip_host_port(host_header: &str) -> &str {
    let trimmed = host_header.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((v6, _)) = rest.split_once(']') {
            return v6;
        }
    }
    trimmed
        .rsplit_once(':')
        .filter(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
        .map(|(host, _)| host)
        .unwrap_or(trimmed)
}

fn is_safe_ssh_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 253
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':'))
}

fn ssh_target_hint(remote_hostname: Option<&str>) -> String {
    let user = std::env::var("USER")
        .ok()
        .filter(|u| is_safe_ssh_token(u))
        .or_else(|| {
            std::env::var("LOGNAME")
                .ok()
                .filter(|u| is_safe_ssh_token(u))
        })
        .unwrap_or_else(|| "user".to_owned());
    let host = remote_hostname
        .map(str::trim)
        .filter(|h| is_safe_ssh_token(h))
        .map(str::to_owned)
        .or_else(|| {
            std::env::var("HOSTNAME")
                .ok()
                .filter(|h| is_safe_ssh_token(h))
        })
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|h| is_safe_ssh_token(h))
        })
        .unwrap_or_else(|| "<vm-host>".to_owned());
    format!("{user}@{host}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_host_port_handles_ipv4_hostname_and_ipv6() {
        assert_eq!(
            strip_host_port("minipc.tail1234.ts.net:18786"),
            "minipc.tail1234.ts.net"
        );
        assert_eq!(
            strip_host_port("minipc.tail1234.ts.net"),
            "minipc.tail1234.ts.net"
        );
        assert_eq!(strip_host_port("192.168.1.50:18786"), "192.168.1.50");
        assert_eq!(
            strip_host_port("[fd7a:115c:a1e0::1]:18786"),
            "fd7a:115c:a1e0::1"
        );
    }

    #[test]
    fn ssh_target_hint_prefers_valid_remote_hostname_and_rejects_shell_chars() {
        let valid = ssh_target_hint(Some("minipc.tail1234.ts.net"));
        assert!(valid.ends_with("@minipc.tail1234.ts.net"), "got {valid}");
        let unsafe_host = ssh_target_hint(Some("bad host;rm -rf /"));
        assert!(!unsafe_host.contains("rm"));
        assert!(!unsafe_host.contains(' '));
    }
}
