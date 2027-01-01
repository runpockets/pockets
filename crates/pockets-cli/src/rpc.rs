//! JSON RPC dispatcher mapping frontend command names to `pockets-core` calls.

use serde::Deserialize;
use serde_json::{json, Value};

use pockets_core::data_snapshots::SnapshotPolicy;
use pockets_core::{
    creation, development_commands, fs_browser, github_install, hub, project_lifecycle,
    project_preview, releases, resource_monitor, revision_commands, runtime_settings, upstream,
    AppContext,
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
struct SetUpEncryptedBackupsArgs {
    folder: String,
    key: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetAutomaticEncryptedBackupArgs {
    id: String,
    automatic: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RestoreEncryptedBackupArgs {
    pocket_id: String,
    mode: pockets_core::encrypted_backups::RestoreMode,
    backup_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BuildArgs {
    id: String,
    /// The owner chose to update without a data snapshot, this time only.
    #[serde(default)]
    without_snapshot: bool,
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
    #[serde(default)]
    include_edition_brand: bool,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CreateExamplePocketArgs {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    folder_name: Option<String>,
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
    #[serde(default)]
    service: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetPodmanMemoryArgs {
    memory_mib: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecoverProjectArgs {
    id: String,
    /// Recover from this stored snapshot instead of the data on this engine.
    #[serde(default)]
    snapshot_id: Option<String>,
    #[serde(default)]
    allow_empty: bool,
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
struct PublishArgs {
    id: String,
    plan: releases::ReleasePlan,
    #[serde(default)]
    title: String,
    notes: String,
}

#[derive(Deserialize)]
struct UpdateBranchArgs {
    id: String,
    remote: String,
    branch: Option<String>,
}

#[derive(Deserialize)]
struct ChannelArgs {
    id: String,
    channel: upstream::UpdateChannel,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AddGitHubArgs {
    source: String,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    dest_parent: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InspectGitHubArgs {
    source: String,
    #[serde(default)]
    branch: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportGitHubRepoArgs {
    source: String,
    #[serde(default)]
    branch: Option<String>,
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
    branch: Option<String>,
    #[serde(default)]
    verify_remote: bool,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CheckAllUpstreamsArgs {
    #[serde(default)]
    force: bool,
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
    expected_ref: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BrowseDirectoryArgs {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    show_hidden: bool,
    #[serde(default)]
    create_subfolder: Option<String>,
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetLanArgs {
    id: String,
    settings: Option<pockets_core::lan::Settings>,
}

/// Runs work in its own task, so that closing or reloading the page that asked
/// for it cannot abandon an update or restore halfway.
pub(crate) async fn run_to_completion<T: Send + 'static>(
    work: impl std::future::Future<Output = Result<T, String>> + Send + 'static,
) -> Result<T, String> {
    tokio::spawn(work)
        .await
        .map_err(|err| format!("The operation stopped unexpectedly: {err}"))?
}

pub async fn dispatch(
    ctx: &AppContext,
    command: &str,
    body: Value,
    remote_client: bool,
    request_host: Option<&str>,
) -> Result<Value, String> {
    match command {
        "lan_interfaces" if remote_client => {
            Err("Choose a LAN on the computer running Pockets.".into())
        }
        "lan_interfaces" => to_json(pockets_core::lan::interfaces()?),
        "list_lan_shares" => to_json(ctx.controller.lan.list().await),
        "set_project_lan" => {
            let args: SetLanArgs = parse_args(body)?;
            if remote_client && args.settings.is_some() {
                return Err("Turn on LAN sharing on the computer running Pockets.".into());
            }
            Box::pin(project_lifecycle::set_project_lan(
                ctx,
                args.id,
                args.settings,
            ))
            .await?;
            to_json(ctx.controller.lan.list().await)
        }
        "repair_restic" => {
            to_json(run_to_completion(pockets_core::app_update::repair_restic()).await?)
        }
        "check_app_update"
        | "apply_app_update"
        | "detect_runtime"
        | "detect_runtime_overview"
        | "set_default_runtime"
        | "bootstrap_runtime"
        | "bootstrap_runtime_engine"
        | "inspect_podman_external_drives_plan"
        | "enable_podman_external_drives"
        | "disable_podman_external_drives"
        | "set_podman_machine_memory"
        | "detect_tailscale"
        | "resource_snapshot"
        | "storage_snapshot" => Box::pin(dispatch_runtime(ctx, command, body)).await,

        "list_projects"
        | "import_project"
        | "build_project"
        | "project_build_status"
        | "estimate_project_pull_size"
        | "development_status"
        | "create_development_project"
        | "create_example_pocket"
        | "export_development_project"
        | "link_development_folder"
        | "inspect_pocketize_folder"
        | "pocketize_development_folder"
        | "unlink_development_folder"
        | "sync_development_project"
        | "open_development_folder"
        | "copy_development_location"
        | "restore_project_version" => {
            Box::pin(dispatch_development(
                ctx,
                command,
                body,
                remote_client,
                request_host,
            ))
            .await
        }

        "project_preview_start"
        | "project_preview_status"
        | "project_preview_stop"
        | "project_preview_open"
        | "project_preview_logs"
        | "project_preview_network"
        | "set_project_preview_network"
        | "project_preview_review_api_access"
        | "list_project_revisions"
        | "restore_project_revision"
        | "list_project_versions" => {
            Box::pin(dispatch_preview_and_revisions(
                ctx,
                command,
                body,
                remote_client,
            ))
            .await
        }

        "project_status"
        | "start_project"
        | "stop_project"
        | "delete_project"
        | "reset_project_data"
        | "cancel_export_project_data"
        | "open_project"
        | "set_project_tailscale"
        | "project_logs"
        | "set_project_network_mode"
        | "set_project_memory_limit"
        | "list_project_data_snapshots"
        | "project_backup_coverage"
        | "preview_project_data_snapshot"
        | "restore_project_data_snapshot"
        | "check_project_recovery"
        | "recover_project"
        | "project_runtime_settings"
        | "change_project_runtime_settings" => {
            Box::pin(dispatch_lifecycle(ctx, command, body, remote_client)).await
        }

        "encrypted_backup_status"
        | "set_up_encrypted_backups"
        | "confirm_encrypted_backup_key"
        | "disconnect_encrypted_backups"
        | "list_encrypted_backups"
        | "create_encrypted_backup"
        | "restore_encrypted_backup"
        | "set_automatic_encrypted_backup" => {
            Box::pin(dispatch_encrypted_backups(ctx, command, body)).await
        }

        "list_storage_slots"
        | "list_storage_grants"
        | "set_storage_grant"
        | "add_storage_grant"
        | "add_nas_storage_grant"
        | "reconnect_nas_storage_grant"
        | "revoke_storage_grant"
        | "check_storage_health" => Box::pin(dispatch_storage(ctx, command, body)).await,

        "list_hub_pockets"
        | "check_hub_submission"
        | "inspect_github_pocket"
        | "inspect_github_repo"
        | "prepare_release"
        | "publish_release"
        | "list_update_branches"
        | "set_update_branch"
        | "set_update_channel"
        | "add_hub_pocket"
        | "add_github_pocket"
        | "import_github_repo"
        | "inspect_pasted_compose"
        | "import_pasted_compose"
        | "check_all_upstreams"
        | "check_project_upstream"
        | "pull_project_upstream"
        | "watch_project_upstream"
        | "unwatch_project_upstream"
        | "acknowledge_project_upstream"
        | "browse_directory" => Box::pin(dispatch_hub_and_upstream(ctx, command, body)).await,

        // Web daemon uses deterministic icon/accent cards rather than macOS WKWebView captures.
        "pocket_thumb" => Ok(Value::Null),
        "pocket_thumb_capture" | "project_preview_set_bounds" | "project_preview_hide" => {
            Ok(json!(null))
        }

        other => Err(format!("Unknown Pockets command '{other}'.")),
    }
}

async fn dispatch_encrypted_backups(
    ctx: &AppContext,
    command: &str,
    body: Value,
) -> Result<Value, String> {
    use pockets_core::encrypted_backups;
    match command {
        "encrypted_backup_status" => to_json(encrypted_backups::status(ctx).await?),
        "set_up_encrypted_backups" => {
            let args: SetUpEncryptedBackupsArgs = parse_args(body)?;
            let ctx = ctx.clone();
            // Abandoning this could leave a new location whose key is lost.
            to_json(
                run_to_completion(async move {
                    let folder = std::path::Path::new(&args.folder);
                    encrypted_backups::set_up(&ctx, folder, args.key.as_deref()).await
                })
                .await?,
            )
        }
        "confirm_encrypted_backup_key" => to_json(encrypted_backups::confirm_key(ctx).await?),
        "disconnect_encrypted_backups" => to_json(encrypted_backups::disconnect(ctx).await?),
        "set_automatic_encrypted_backup" => {
            let args: SetAutomaticEncryptedBackupArgs = parse_args(body)?;
            to_json(
                encrypted_backups::schedule::set_automatic(ctx, &args.id, args.automatic).await?,
            )
        }
        "list_encrypted_backups" => to_json(encrypted_backups::list(ctx).await?),
        "create_encrypted_backup" => {
            let args: IdArg = parse_args(body)?;
            let ctx = ctx.clone();
            // Closing the page must not abandon a Pocket stopped for its backup.
            to_json(
                run_to_completion(async move {
                    let (cancel, _active) = ctx.backup_exports.register(&args.id);
                    encrypted_backups::back_up(&ctx, args.id, cancel).await
                })
                .await?,
            )
        }
        "restore_encrypted_backup" => {
            let args: RestoreEncryptedBackupArgs = parse_args(body)?;
            let ctx = ctx.clone();
            to_json(
                run_to_completion(async move {
                    encrypted_backups::restore(&ctx, &args.backup_id, &args.pocket_id, args.mode)
                        .await
                })
                .await?,
            )
        }
        other => Err(format!("Unknown Pockets command '{other}'.")),
    }
}

async fn dispatch_runtime(ctx: &AppContext, command: &str, body: Value) -> Result<Value, String> {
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
        "enable_podman_external_drives" => to_json(
            Box::pin(pockets_core::podman_volumes::enable_podman_external_drives(
                ctx,
            ))
            .await?,
        ),
        "disable_podman_external_drives" => to_json(
            Box::pin(pockets_core::podman_volumes::disable_podman_external_drives(ctx)).await?,
        ),
        "set_podman_machine_memory" => {
            let args: SetPodmanMemoryArgs = parse_args(body)?;
            to_json(
                Box::pin(pockets_core::podman_volumes::set_podman_machine_memory(
                    ctx,
                    args.memory_mib,
                ))
                .await?,
            )
        }
        "detect_tailscale" => to_json(pockets_core::detect_tailscale(ctx).await?),
        "resource_snapshot" => to_json(resource_monitor::resource_snapshot(ctx).await?),
        "storage_snapshot" => to_json(pockets_core::storage_usage::storage_snapshot(ctx).await?),
        other => Err(format!("Unknown Pockets command '{other}'.")),
    }
}

async fn dispatch_development(
    ctx: &AppContext,
    command: &str,
    body: Value,
    remote_client: bool,
    request_host: Option<&str>,
) -> Result<Value, String> {
    match command {
        "list_projects" => to_json(creation::list_projects(ctx).await?),
        "import_project" => {
            let args: ImportArgs = parse_args(body)?;
            to_json(
                creation::import_project(ctx, fs_browser::expand_tilde(&args.folder_path)).await?,
            )
        }
        "build_project" => {
            let args: BuildArgs = parse_args(body)?;
            let policy = if args.without_snapshot {
                SnapshotPolicy::Skip
            } else {
                SnapshotPolicy::Required
            };
            let ctx = ctx.clone();
            let build = async move {
                Box::pin(creation::build_project_with_policy(&ctx, args.id, policy)).await
            };
            to_json(run_to_completion(build).await?)
        }
        "project_build_status" => {
            let args: IdArg = parse_args(body)?;
            to_json(creation::project_build_status(ctx, args.id).await?)
        }
        "estimate_project_pull_size" => {
            let args: IdArg = parse_args(body)?;
            to_json(creation::estimate_project_pull_size(ctx, args.id).await?)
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
                development_commands::create_development_project_with_options(
                    ctx,
                    fs_browser::expand_tilde(&args.parent_path),
                    args.name,
                    args.folder_name,
                    args.id,
                    args.include_edition_brand,
                )
                .await?,
            )
        }
        "create_example_pocket" => {
            let args: CreateExamplePocketArgs = if body.is_null() {
                CreateExamplePocketArgs::default()
            } else {
                parse_args(body)?
            };
            to_json(
                development_commands::create_example_pocket(ctx, args.name, args.folder_name)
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
        other => Err(format!("Unknown Pockets command '{other}'.")),
    }
}

async fn dispatch_preview_and_revisions(
    ctx: &AppContext,
    command: &str,
    body: Value,
    remote_client: bool,
) -> Result<Value, String> {
    match command {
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
        other => Err(format!("Unknown Pockets command '{other}'.")),
    }
}

async fn dispatch_lifecycle(
    ctx: &AppContext,
    command: &str,
    body: Value,
    remote_client: bool,
) -> Result<Value, String> {
    match command {
        "project_status" => {
            let args: IdArg = parse_args(body)?;
            to_json(project_lifecycle::project_status(ctx, args.id).await?)
        }
        "start_project" => {
            let args: IdArg = parse_args(body)?;
            to_json(Box::pin(project_lifecycle::start_project(ctx, args.id)).await?)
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
                project_lifecycle::set_project_memory_limit(
                    ctx,
                    args.id,
                    args.memory_bytes,
                    args.service,
                )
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
        "cancel_export_project_data" => {
            let args: IdArg = parse_args(body)?;
            to_json(project_lifecycle::cancel_project_data_export(ctx, args.id).await)
        }
        "preview_project_data_snapshot" => {
            let args: RestoreDataSnapshotArgs = parse_args(body)?;
            to_json(
                project_lifecycle::preview_project_data_snapshot(ctx, args.id, args.snapshot_id)
                    .await?,
            )
        }
        "check_project_recovery" => {
            let args: IdArg = parse_args(body)?;
            to_json(project_lifecycle::check_project_recovery(ctx, args.id).await?)
        }
        "recover_project" => {
            let args: RecoverProjectArgs = parse_args(body)?;
            let from = match args.snapshot_id {
                Some(snapshot) => project_lifecycle::RecoverFrom::Snapshot(snapshot),
                None => project_lifecycle::RecoverFrom::Current {
                    allow_empty: args.allow_empty,
                },
            };
            let ctx = ctx.clone();
            to_json(
                run_to_completion(async move {
                    project_lifecycle::recover_project(&ctx, args.id, from).await
                })
                .await?,
            )
        }
        "restore_project_data_snapshot" => {
            let args: RestoreDataSnapshotArgs = parse_args(body)?;
            let ctx = ctx.clone();
            to_json(
                run_to_completion(async move {
                    project_lifecycle::restore_project_data_snapshot(
                        &ctx,
                        args.id,
                        args.snapshot_id,
                    )
                    .await
                })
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
        other => Err(format!("Unknown Pockets command '{other}'.")),
    }
}

async fn dispatch_storage(ctx: &AppContext, command: &str, body: Value) -> Result<Value, String> {
    match command {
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
        other => Err(format!("Unknown Pockets command '{other}'.")),
    }
}

async fn dispatch_hub_and_upstream(
    ctx: &AppContext,
    command: &str,
    body: Value,
) -> Result<Value, String> {
    match command {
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
            to_json(
                hub::check_hub_submission(
                    ctx,
                    &args.id,
                    args.repo,
                    args.branch,
                    args.verify_remote,
                )
                .await?,
            )
        }

        "inspect_github_pocket" => {
            let args: InspectGitHubArgs = parse_args(body)?;
            to_json(
                github_install::inspect_github_pocket(ctx, &args.source, args.branch.as_deref())
                    .await?,
            )
        }

        "inspect_github_repo" => {
            let args: InspectGitHubArgs = parse_args(body)?;
            to_json(
                github_install::inspect_github_repo(ctx, &args.source, args.branch.as_deref())
                    .await?,
            )
        }

        "prepare_release" => {
            let args: IdArg = parse_args(body)?;
            to_json(releases::prepare_release(ctx, &args.id).await?)
        }
        "publish_release" => {
            let args: PublishArgs = parse_args(body)?;
            to_json(
                releases::publish_release(ctx, &args.id, args.plan, args.title, args.notes).await?,
            )
        }
        "list_update_branches" => {
            let args: UpdateBranchArgs = parse_args(body)?;
            to_json(upstream::list_update_branches(ctx, &args.id, &args.remote).await?)
        }
        "set_update_branch" => {
            let args: UpdateBranchArgs = parse_args(body)?;
            to_json(upstream::set_update_branch(ctx, &args.id, &args.remote, args.branch).await?)
        }
        "set_update_channel" => {
            let args: ChannelArgs = parse_args(body)?;
            to_json(upstream::set_update_channel(ctx, &args.id, args.channel).await?)
        }
        "add_hub_pocket" => {
            let args: AddGitHubArgs = parse_args(body)?;
            to_json(
                github_install::add_hub_pocket(
                    ctx,
                    &args.source,
                    args.branch.as_deref(),
                    args.dest_parent.as_deref().map(fs_browser::expand_tilde),
                )
                .await?,
            )
        }
        "add_github_pocket" => {
            let args: AddGitHubArgs = parse_args(body)?;
            to_json(
                github_install::add_github_pocket(
                    ctx,
                    &args.source,
                    args.branch.as_deref(),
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
                    args.branch.as_deref(),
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

        "check_all_upstreams" => {
            let args: CheckAllUpstreamsArgs = if body.is_null() {
                CheckAllUpstreamsArgs::default()
            } else {
                parse_args(body)?
            };
            to_json(upstream::check_all_projects_upstream(ctx, args.force).await?)
        }

        "check_project_upstream" => {
            let args: CheckUpstreamArgs = parse_args(body)?;
            to_json(upstream::check_project_upstream(ctx, &args.id, args.force).await?)
        }

        "pull_project_upstream" => {
            let args: PullUpstreamArgs = parse_args(body)?;
            to_json(
                upstream::pull_project_upstream_checked(
                    ctx,
                    &args.id,
                    args.mode,
                    args.expected_ref,
                )
                .await?,
            )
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
            let store = ctx.store();
            tokio::task::spawn_blocking(move || {
                let listing = fs_browser::browse_directory(args.path.as_deref(), args.show_hidden)?;
                let mut result = to_json(&listing)?;
                if let Some(child) = args.create_subfolder {
                    let path = fs_browser::expand_tilde(&listing.current_path).join(child);
                    if let Some(root) = pockets_core::development::enclosing_project(&store, &path)?
                    {
                        result["enclosingPocket"] = json!({
                            "name": root.name,
                            "id": root.id,
                            "exact": path == root.path,
                            "siblingParent": root.path.parent().map(fs_browser::abbreviate_home_dir)
                        });
                    }
                }
                Ok::<_, String>(result)
            })
            .await
            .map_err(|_| "Reading folder contents was interrupted.".to_owned())??
            .pipe(to_json)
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

    #[tokio::test]
    async fn lan_approval_requires_local_dashboard_and_revocation_works_without_engine() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = AppContext::new(temp.path().join("store"));
        let id = "a".repeat(32);
        let settings =
            json!({"port":25565,"network":{"name":"en0","ip":"172.20.10.3","prefix":28}});
        let result = dispatch(
            &ctx,
            "set_project_lan",
            json!({"id":id,"settings":settings}),
            true,
            None,
        )
        .await;
        assert!(result.unwrap_err().contains("computer running Pockets"));
        assert!(dispatch(&ctx, "lan_interfaces", json!({}), true, None)
            .await
            .is_err());
        assert!(dispatch(
            &ctx,
            "set_project_lan",
            json!({"id":id,"settings":settings,"target":18786}),
            false,
            None
        )
        .await
        .is_err());
        assert_eq!(
            dispatch(
                &ctx,
                "set_project_lan",
                json!({"id":id,"settings":null}),
                true,
                None
            )
            .await
            .unwrap(),
            json!({})
        );
    }

    #[tokio::test]
    async fn picker_detects_nested_and_vacated_paths() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = AppContext::new(temp.path().join("store"));
        let project = development_commands::create_development_project(
            &ctx,
            temp.path().into(),
            "Notes".into(),
            "notes".into(),
            None,
        )
        .await
        .unwrap();
        let root = temp.path().join("notes");
        let nested = dispatch(
            &ctx,
            "browse_directory",
            json!({"path": root.join("lib"), "createSubfolder":"new"}),
            false,
            None,
        )
        .await
        .unwrap();
        assert_eq!(nested["enclosingPocket"]["exact"], false);
        assert_eq!(
            nested["enclosingPocket"]["siblingParent"],
            fs_browser::abbreviate_home_dir(&std::fs::canonicalize(temp.path()).unwrap())
        );
        std::fs::rename(root, temp.path().join("moved")).unwrap();
        let stale = dispatch(
            &ctx,
            "browse_directory",
            json!({"path":temp.path(), "createSubfolder":"notes"}),
            false,
            None,
        )
        .await
        .unwrap();
        assert_eq!(stale["enclosingPocket"]["exact"], true);
        assert_eq!(stale["enclosingPocket"]["id"], project.id);
    }

    #[tokio::test]
    async fn an_update_finishes_after_its_page_is_closed() {
        let (started_tx, started) = tokio::sync::oneshot::channel();
        let (finish, finish_rx) = tokio::sync::oneshot::channel::<()>();
        let (done_tx, done) = tokio::sync::oneshot::channel();
        let request = run_to_completion(async move {
            let _ = started_tx.send(());
            let _ = finish_rx.await;
            let _ = done_tx.send(());
            Ok(())
        });
        tokio::select! {
            _ = request => panic!("the work cannot finish yet"),
            _ = started => {}
        }
        // The request is gone; the work must still be there to finish.
        finish.send(()).expect("work was abandoned");
        done.await.expect("work did not finish");
    }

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

    #[test]
    fn dispatch_build_project_fits_on_default_tokio_worker_stack() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_stack_size(2 * 1024 * 1024)
            .enable_all()
            .build()
            .expect("build runtime");
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = AppContext::new(dir.path().to_path_buf());
        let outcome = rt.block_on(async move {
            tokio::spawn(async move {
                dispatch(
                    &ctx,
                    "build_project",
                    json!({ "id": "00000000000000000000000000000000" }),
                    false,
                    Some("localhost:1420"),
                )
                .await
            })
            .await
            .expect("worker task did not panic or overflow")
        });
        assert!(outcome.is_err(), "non-existent project should return Err");
    }

    /// The page asking for these can be closed at any time.
    #[tokio::test]
    async fn an_abandoned_restore_request_still_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = AppContext::new(dir.path().to_path_buf());
        let id = "0".repeat(32);
        let snapshot = "a".repeat(32);
        let backups = dir.path().join("backups").join(&id);
        std::fs::create_dir_all(&backups).unwrap();
        std::fs::write(backups.join(format!("{snapshot}.tar")), vec![0u8; 1024]).unwrap();
        let busy = std::fs::File::create(dir.path().join(pockets_core::LIFECYCLE_LOCK)).unwrap();
        busy.lock().unwrap();
        let tasks = || {
            tokio::runtime::Handle::current()
                .metrics()
                .num_alive_tasks()
        };
        let before = tasks();
        let request = dispatch(
            &ctx,
            "restore_project_data_snapshot",
            json!({ "id": id, "snapshotId": snapshot }),
            false,
            None,
        );
        let page = tokio::time::timeout(std::time::Duration::from_millis(500), request).await;
        assert!(page.is_err(), "it should be waiting: {page:?}");
        assert_eq!(
            tasks(),
            before + 1,
            "the restore was abandoned with its page"
        );
        drop(busy);
        while tasks() > before {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
}
