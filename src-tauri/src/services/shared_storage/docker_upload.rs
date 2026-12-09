//! Shared Storage calls for the dedicated Docker desktop, through its pinned SSH bridge.
use std::{sync::atomic::Ordering, time::Duration};

use noland_network_contracts::runtime_qualification::ExecutionBackend;
use noland_ssh::Connection;
use serde_json::{json, Value};
use uuid::Uuid;

use super::{
    agent_handoff::{self, wait_for_agent_operation_with},
    browse::BrowseMutationGuard,
    operation_submission::{submit_with_id, SubmissionAttemptError, SubmissionFailure},
    provider_profiles::shared_profile_manager,
    rclone_adapter::mint_ephemeral_session,
    shared_storage_manager::{ActiveSharedStorageProfile, SharedStorageManager},
};
use crate::{
    errors::{AppError, AppResult},
    models::{
        app_state::{PersistedAppState, SharedStorageObjectEntry},
        application_bundle::StorageProvider,
    },
    services::{
        app_context::{ActiveAgentOperation, AppContext},
        docker_play, runtime_manager,
    },
};

#[derive(Clone)]
pub(super) struct Agent {
    context: AppContext,
    connection: Connection,
    api_key: String,
    key_path: String,
    rental: u64,
    identity: Option<String>,
}

pub(crate) fn selected_in_state(state: &PersistedAppState, instance_id: u64) -> bool {
    state.provisioned_servers.iter().any(|server| {
        server.instance_id == instance_id
            && server.execution_backend == Some(ExecutionBackend::Docker)
    })
}

pub(crate) async fn selected(context: &AppContext, instance_id: u64) -> bool {
    selected_in_state(&*context.state.read().await, instance_id)
}

impl Agent {
    pub(super) async fn connect(context: &AppContext, rental: u64) -> AppResult<Self> {
        let (state, instance) = docker_play::owned_rental(context, rental).await?;
        let connection = docker_play::connection(context, &state, &instance)?;
        let mut agent = Self {
            context: context.clone(),
            connection,
            api_key: state.credentials.vast_api_key,
            key_path: state.ssh.private_key_path,
            rental,
            identity: None,
        };
        let health = agent.call("GetHealth", json!({})).await?;
        agent.identity = Some(
            health["instance_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    AppError::State("Docker Shared Storage agent identity was missing".into())
                })?
                .to_owned(),
        );
        Ok(agent)
    }

    pub(super) fn bound_to(&self, api_key: &str, key_path: &str) -> bool {
        self.api_key == api_key && self.key_path == key_path
    }

    async fn check_account(&self) -> AppResult<()> {
        let state = self.context.state.read().await;
        if !self.bound_to(&state.credentials.vast_api_key, &state.ssh.private_key_path) {
            return Err(AppError::Cancelled);
        }
        Ok(())
    }

    pub(super) async fn call(&self, method: &str, params: Value) -> AppResult<Value> {
        self.check_account().await?;
        let script = include_str!("../../../../scripts/runtime/call-container-storage.py");
        let command = format!(
            "python3 -I -c '{}' {}",
            script.replace('\'', "'\\''"),
            self.rental
        );
        let id = Uuid::new_v4().to_string();
        let input = serde_json::to_vec(&json!({
            "agentInstanceId": self.identity,
            "request": {"id": id, "method": method, "params": super::analytics::bind(method, params)},
        }))?;
        let seconds = if method == "PrepareDeletion" { 315 } else { 90 };
        let output = self
            .connection
            .exec_pinned(
                &command,
                Some(input),
                Duration::from_secs(seconds),
                8 * 1024 * 1024,
            )
            .await
            .map_err(|error| match error {
                noland_ssh::Error::Timeout => {
                    AppError::Timeout("Docker Shared Storage request timed out".into())
                }
                _ => AppError::Command("Pinned Docker storage connection failed".into()),
            })?;
        self.check_account().await?;
        if output.status_code != 0 {
            return Err(AppError::Command(
                "Docker storage agent could not validate the managed runtime or operation".into(),
            ));
        }
        let response: Value = serde_json::from_str(&output.stdout)?;
        if response["id"].as_str() != Some(id.as_str()) {
            return Err(AppError::State(
                "Docker storage response identity changed".into(),
            ));
        }
        if let Some(error) = response["error"].as_str() {
            return Err(AppError::Provisioning(error.to_owned()));
        }
        response
            .get("result")
            .cloned()
            .ok_or_else(|| AppError::State("Docker storage response missing result".into()))
    }

    pub(super) async fn browse(
        &self,
        cloud: Option<(ActiveSharedStorageProfile, &str)>,
    ) -> AppResult<Vec<SharedStorageObjectEntry>> {
        if let Some((mut profile, master_key)) = cloud {
            super::faststore::authorize(&mut profile, true).await?;
            let params = storage_params(&profile, master_key, &Uuid::new_v4().to_string())?;
            let catalog = self.call("ListCloudCatalog", params).await?;
            agent_handoff::parse_agent_catalog(&catalog)?;
            return Ok(agent_handoff::catalog_to_entries(&catalog));
        }
        let apps = self.upload_inventory().await?;
        Ok(apps
            .iter()
            .filter_map(|app| {
                let id = app["app_id"].as_str()?;
                (app["upload_ready"] == true).then(|| SharedStorageObjectEntry {
                    path: format!("/apps/{id}"),
                    name: app["display_name"].as_str().unwrap_or(id).to_owned(),
                    parent_path: "/".into(),
                    is_dir: false,
                })
            })
            .collect())
    }

    async fn upload_inventory(&self) -> AppResult<Vec<Value>> {
        let apps = self.call("ListDockerUploadApps", json!({})).await?;
        apps.as_array()
            .cloned()
            .ok_or_else(|| AppError::State("Invalid Docker application inventory".into()))
    }
}

pub(crate) async fn library_records(
    context: &AppContext,
    rental: u64,
) -> AppResult<(
    Vec<agent_handoff::AgentAppRecord>,
    Vec<agent_handoff::AgentCatalogAppRecord>,
)> {
    let agent = Agent::connect(context, rental).await?;
    let local = agent_handoff::parse_agent_apps(&agent.call("ListApps", json!({})).await?)?;
    let cloud = async {
        let (mut profile, key, epoch) = {
            let state = context.state.read().await;
            let profile = SharedStorageManager::profile_from_state(&state, None)?;
            let key =
                super::provider_profiles::repository_key_from_state(&state, &profile.profile.id)?;
            let epoch = context.storage_catalog_epoch.load(Ordering::SeqCst);
            (profile, key, epoch)
        };
        super::faststore::authorize(&mut profile, true).await?;
        let key = zeroize::Zeroizing::new(key);
        let key = zeroize::Zeroizing::new(hex::encode(&*key));
        let params = storage_params(&profile, &key, &Uuid::new_v4().to_string())?;
        let rows = agent.call("ListCloudCatalog", params).await?;
        check_profile(context, &profile.profile.id, Some(epoch)).await?;
        agent_handoff::parse_agent_catalog(&rows)
    }
    .await;
    Ok((local, cloud.unwrap_or_default()))
}

pub(crate) async fn refresh_index(context: &AppContext, rental: u64) -> AppResult<()> {
    let agent = Agent::connect(context, rental).await?;
    agent.call("RefreshIndex", json!({})).await?;
    Ok(())
}

pub(crate) async fn transfer(
    context: &AppContext,
    rental: u64,
    paths: &[String],
    restore: bool,
) -> AppResult<String> {
    if paths.is_empty() {
        return Err(AppError::InvalidInput(
            "Choose a specific Docker app or backup bundle".into(),
        ));
    }
    let mut selections = paths
        .iter()
        .map(|path| {
            if restore {
                let (app, bundle) = super::shared_storage_manager::parse_catalog_selection(path)?;
                return Ok((app, Some(bundle)));
            }
            let id = path
                .strip_prefix("/apps/")
                .unwrap_or_default()
                .trim_end_matches('/');
            if id.is_empty() || id == "*" || id.contains('/') || id.chars().any(char::is_control) {
                return Err(AppError::InvalidInput(
                    "Choose a specific Docker application".into(),
                ));
            }
            Ok((id.to_owned(), None))
        })
        .collect::<AppResult<Vec<_>>>()?;
    selections.sort();
    selections.dedup();
    let _invalidate = BrowseMutationGuard::new(context);
    let agent = Agent::connect(context, rental).await?;
    let (active, epoch) = verified_active_profile(context).await?;
    let key = hex::encode(
        shared_profile_manager()
            .retrieve_repository_key(context, &active.profile)
            .await?,
    );
    if !restore {
        for (app, _) in &selections {
            agent
                .call(
                    "GetUploadPreparation",
                    json!({"app_id": app, "mode": "complete_application"}),
                )
                .await?;
        }
    }
    for (app, bundle) in selections {
        check_profile(context, &active.profile.id, Some(epoch)).await?;
        let mut active = active.clone();
        super::faststore::authorize(&mut active, false).await?;
        let id = Uuid::new_v4().to_string();
        let mut params = storage_params(&active, &key, &id)?;
        super::faststore::renew_docker_while_running(&agent, &active, &params["session"]).await?;
        params["operation_id"] = json!(id);
        params["app_id"] = json!(app);
        params["mode"] = json!("complete_application");
        let (method, kind) = if let Some(bundle) = &bundle {
            params["bundle_id"] = json!(bundle);
            ("StartRestore", "restore")
        } else {
            params["performance_mode"] = json!("fast");
            ("StartBackup", "backup")
        };
        check_profile(context, &active.profile.id, Some(epoch)).await?;
        let receipt = submit_with_id(
            id.clone(),
            |operation_id| async move {
                context
                    .retain_agent_operation(ActiveAgentOperation {
                        instance_id: rental,
                        operation_id,
                        kind: kind.into(),
                    })
                    .await;
            },
            |_| {
                let params = params.clone();
                let agent = &agent;
                async move {
                    agent
                        .call(method, params)
                        .await
                        .map_err(|error| match error {
                            AppError::Provisioning(message) => {
                                SubmissionAttemptError::Rejected(message)
                            }
                            _ => SubmissionAttemptError::Unavailable,
                        })
                }
            },
            |status| agent_handoff::emit_operation_progress(context, rental, kind, &id, status),
        )
        .await;
        if matches!(receipt, Err(SubmissionFailure::Rejected(_))) {
            context.clear_agent_operation(rental, &id).await;
        }
        let receipt = receipt.map_err(|error| match error {
            SubmissionFailure::Rejected(message) => AppError::Provisioning(message),
            SubmissionFailure::Incompatible(message) | SubmissionFailure::Unconfirmed(message) => {
                AppError::Timeout(message)
            }
        })?;
        let status = wait_for_agent_operation_with(
            context,
            rental,
            &id,
            kind,
            None,
            None,
            Duration::from_secs(7200),
            receipt.status,
            |operation_id| {
                let agent = &agent;
                async move {
                    agent
                        .call(
                            "GetOperationStatus",
                            json!({"operation_id": operation_id, "projection": "progress"}),
                        )
                        .await
                }
            },
        )
        .await?;
        if let Some(bundle) = bundle {
            check_profile(context, &active.profile.id, Some(epoch)).await?;
            register_restore(&agent, &app, &bundle, &status).await?;
        }
    }
    Ok(if restore {
        "Selected games restored"
    } else {
        "Selected games backed up"
    }
    .into())
}

pub(crate) async fn backup_before_pause(context: &AppContext, rental: u64) -> AppResult<()> {
    let agent = Agent::connect(context, rental).await?;
    let apps = agent.upload_inventory().await?;
    let mut paths = Vec::with_capacity(apps.len());
    for app in apps {
        let id = app["app_id"]
            .as_str()
            .filter(|_| app["upload_ready"] == true)
            .ok_or_else(|| {
                AppError::State(
                    "An installed Docker application cannot be backed up safely before pausing"
                        .into(),
                )
            })?;
        paths.push(format!("/apps/{id}"));
    }
    if !paths.is_empty() {
        transfer(context, rental, &paths, false).await?;
    }
    Ok(())
}

pub(crate) async fn cancel(
    context: &AppContext,
    rental: u64,
    operation_id: &str,
) -> AppResult<String> {
    let agent = Agent::connect(context, rental).await?;
    Ok(agent
        .call("CancelOperation", json!({"operation_id": operation_id}))
        .await?
        .to_string())
}

pub(super) async fn deletion_params(context: &AppContext, agent: &Agent) -> AppResult<Value> {
    let (active, epoch) = verified_active_profile(context).await?;
    if !matches!(
        active.profile.provider,
        StorageProvider::GoogleDrive | StorageProvider::FastStore
    ) {
        return Err(AppError::InvalidInput(
            "Docker cloud deletion requires Google Drive or FastStore".into(),
        ));
    }
    let key = hex::encode(
        shared_profile_manager()
            .retrieve_repository_key(context, &active.profile)
            .await?,
    );
    let params = storage_params(&active, &key, &Uuid::new_v4().to_string())?;
    super::faststore::renew_docker_while_running(agent, &active, &params["session"]).await?;
    check_profile(context, &active.profile.id, Some(epoch)).await?;
    Ok(params)
}

async fn verified_active_profile(
    context: &AppContext,
) -> AppResult<(ActiveSharedStorageProfile, u64)> {
    let active = SharedStorageManager::resolve_active_profile(context).await?;
    if active.profile.provider == StorageProvider::GoogleDrive {
        let test =
            super::drive_destination::verify(context, Some(&active.profile.id), false).await?;
        if !test.repository_accessible {
            return Err(AppError::InvalidInput(test.error.unwrap_or_else(|| {
                "Google Drive destination was not verified".into()
            })));
        }
    }
    let (mut frozen, epoch) = {
        let state = context.state.read().await;
        let frozen = SharedStorageManager::profile_from_state(&state, None)?;
        let epoch = context.storage_catalog_epoch.load(Ordering::SeqCst);
        (frozen, epoch)
    };
    if frozen.profile.id != active.profile.id
        || frozen.profile.bucket != active.profile.bucket
        || frozen.profile.prefix != active.profile.prefix
        || frozen.profile.provider != active.profile.provider
    {
        return Err(AppError::Cancelled);
    }
    frozen.require_destination_ready()?;
    super::faststore::authorize(&mut frozen, false).await?;
    Ok((frozen, epoch))
}

async fn check_profile(context: &AppContext, id: &str, expected: Option<u64>) -> AppResult<u64> {
    let state = context.state.read().await;
    let epoch = context.storage_catalog_epoch.load(Ordering::SeqCst);
    let mut active = state
        .shared_storage_profiles
        .iter()
        .filter(|profile| profile.active);
    if !active.next().is_some_and(|profile| profile.id == id)
        || active.next().is_some()
        || expected.is_some_and(|expected| expected != epoch)
    {
        return Err(AppError::Cancelled);
    }
    Ok(epoch)
}

fn storage_params(
    active: &ActiveSharedStorageProfile,
    key: &str,
    operation_id: &str,
) -> AppResult<Value> {
    let session = mint_ephemeral_session(
        &active.profile.provider,
        &active.credentials,
        &active.provider_fields,
        active.profile.bucket.as_deref(),
        active.profile.prefix.as_deref(),
        &active.remote_name,
        operation_id,
    )?;
    Ok(json!({"session": session, "master_key_hex": key}))
}

async fn register_restore(agent: &Agent, app: &str, bundle: &str, status: &Value) -> AppResult<()> {
    let details = &status["progress"]["detail_json"];
    let import = &details["runtime_import"];
    if import.is_null() {
        return Ok(());
    }
    if details["bundle_id"].as_str() != Some(bundle) || status["app_id"].as_str() != Some(app) {
        return Err(AppError::State(
            "Runtime import belongs to a different restore".into(),
        ));
    }
    let name = import["display_name"]
        .as_str()
        .ok_or_else(|| AppError::State("Missing Docker workspace name".into()))?;
    let path = import["source_executable"]
        .as_str()
        .ok_or_else(|| AppError::State("Missing Docker workspace path".into()))?;
    let (_, anchor) = path
        .rsplit_once("/noland-runtime/app-data/")
        .ok_or_else(|| AppError::State("Invalid Docker workspace path".into()))?;
    let (source_id, tail) = anchor
        .split_once('/')
        .ok_or_else(|| AppError::State("Invalid Docker workspace path".into()))?;
    if !path.starts_with('/')
        || !Uuid::parse_str(source_id).is_ok_and(|uuid| uuid.to_string() == source_id)
        || noland_runtime_contracts::storage::validate_relative(tail).is_err()
        || matches!(name, "" | "." | "..")
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control)
    {
        return Err(AppError::State(
            "Invalid restored Docker workspace identity".into(),
        ));
    }
    agent.check_account().await?;
    let archive = blake3::hash(app.as_bytes()).to_hex();
    let result = runtime_manager::run_docker(
        &agent.connection,
        agent.rental,
        &["library-import", name, archive.as_str(), path],
    )
    .await?;
    if result["imported"] != true {
        return Err(AppError::State(
            "Files were restored but the Docker workspace was not registered".into(),
        ));
    }
    Ok(())
}
