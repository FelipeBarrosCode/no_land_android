use crate::{
    errors::{AppError, FrontendError},
    services::{
        app_context::AppContext,
        runtime_manager::{self, RuntimeStatus},
    },
};
use tauri::State;

#[tauri::command]
pub async fn get_instance_runtime_status(
    instance_id: u64,
    context: State<'_, AppContext>,
) -> Result<RuntimeStatus, FrontendError> {
    #[cfg(any(target_os = "ios", target_os = "android"))]
    if crate::services::shared_storage::docker_upload::selected(context.inner(), instance_id).await
    {
        let (state, instance) =
            crate::services::docker_play::owned_rental(context.inner(), instance_id).await?;
        let connection =
            crate::services::docker_play::connection(context.inner(), &state, &instance)?;
        let installed = runtime_manager::run_docker(&connection, instance_id, &["installed"])
            .await?["installed"]
            == true;
        let details = if installed {
            Some(
                runtime_manager::run_docker(&connection, instance_id, &["status", "--json"])
                    .await?,
            )
        } else {
            None
        };
        return Ok(RuntimeStatus {
            enabled: installed,
            release_configured: true,
            details,
        });
    }
    let remote = super::build_remote_exec_for_instance(context.inner(), instance_id).await?;
    Ok(runtime_manager::status(&remote, &context.config.audio_target_user).await?)
}

#[tauri::command]
pub async fn instance_runtime_action(
    instance_id: u64,
    action: String,
    file: Option<String>,
    app_id: Option<String>,
    artifact_sha256: Option<String>,
    context: State<'_, AppContext>,
) -> Result<serde_json::Value, FrontendError> {
    #[cfg(any(target_os = "ios", target_os = "android"))]
    let docker =
        crate::services::shared_storage::docker_upload::selected(context.inner(), instance_id)
            .await;
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    let docker = false;
    if docker
        && matches!(
            action.as_str(),
            "enable" | "install" | "rollback" | "cancel"
        )
    {
        return Err(AppError::InvalidInput(
            "Docker Runtime is managed by rental provisioning. Use Provisioning to resume setup."
                .into(),
        )
        .into());
    }
    if action == "enable" {
        let remote = super::build_remote_exec_for_instance(context.inner(), instance_id).await?;
        let user = &context.config.audio_target_user;
        runtime_manager::enable(&remote, user).await?;
        return Ok(runtime_manager::run(&remote, user, &["create-shortcut"]).await?);
    }
    let args = match action.as_str() {
        "plan" => vec!["plan"],
        "install" => vec!["ensure", "--approve", "--background", "--expected-sha256", artifact_sha256.as_deref().ok_or_else(|| AppError::InvalidInput("Review and approve the signed runtime download first".into()))?],
        "cancel" => vec!["cancel"],
        "doctor" => vec!["doctor", "--json"],
        "rollback" => vec!["rollback"],
        "register" => vec!["register", "--file", file.as_deref().filter(|p| p.starts_with('/') && !p.contains(['\0', '\r', '\n'])).ok_or_else(|| AppError::InvalidInput("Enter an absolute application path on the remote Linux PC, not on this device".into()))?],
        "launch" => vec!["launch", "--app-id", app_id.as_deref().ok_or_else(|| AppError::InvalidInput("Select a registered app".into()))?],
        "shortcut" => vec!["create-shortcut", "--app-id", app_id.as_deref().ok_or_else(|| AppError::InvalidInput("Select a registered app".into()))?],
        _ => return Err(AppError::InvalidInput("Unsupported runtime operation".into()).into()),
    };
    #[cfg(any(target_os = "ios", target_os = "android"))]
    if docker {
        let _action = crate::services::instance_lifecycle::InstanceLifecycleService::begin_action(
            context.inner(),
            instance_id,
            "Docker Runtime",
        )
        .await?;
        let (state, instance) =
            crate::services::docker_play::owned_rental(context.inner(), instance_id).await?;
        let connection =
            crate::services::docker_play::connection(context.inner(), &state, &instance)?;
        crate::services::docker_play::check_account(context.inner(), &state).await?;
        return Ok(runtime_manager::run_docker(&connection, instance_id, &args).await?);
    }
    let remote = super::build_remote_exec_for_instance(context.inner(), instance_id).await?;
    let user = &context.config.audio_target_user;
    Ok(runtime_manager::run(&remote, user, &args).await?)
}
