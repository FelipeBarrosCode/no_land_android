//! Admission and transport preparation for an owned Docker rental.
use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use noland_network_agent::docker_turn::Credentials as TurnCredentials;
use noland_network_contracts::{
    docker_stream::DOCKER_GAMESTREAM_PACKET_CEILING, runtime_qualification::ExecutionBackend,
};
use noland_ssh::Connection;
use sha2::{Digest, Sha256};

use super::{
    app_context::AppContext,
    cloudflare_turn, docker_pairing,
    docker_stream_transport::{self, RelaySession, StartFailure},
    remote_exec::RemoteExec,
    vast_api::VastApiClient,
};
use crate::{
    errors::{AppError, AppResult},
    models::{app_state::PersistedAppState, vast::VastInstance},
    moonlight::{
        application::launch::PreparedStreamStart,
        composition::MoonlightManager,
        domain::{EncryptionMode, RemoteStreamMode},
    },
};

pub(crate) fn enabled() -> bool {
    cfg!(debug_assertions) && super::docker_provisioning::bundled()
}

pub(crate) async fn owned_rental(
    context: &AppContext,
    instance_id: u64,
) -> AppResult<(PersistedAppState, VastInstance)> {
    if !enabled() {
        return Err(AppError::InvalidInput(
            "Docker test rentals require a development build".into(),
        ));
    }
    let state = context.load_state().await;
    if state.credentials.vast_api_key.trim().is_empty() {
        return Err(AppError::Authentication);
    }
    let vast = VastApiClient::new(
        context.http_client.clone(),
        context.config.vast_base_url.clone(),
        state.credentials.vast_api_key.clone(),
    );
    let instances = tokio::time::timeout(Duration::from_secs(10), vast.list_instances())
        .await
        .map_err(|_| AppError::Timeout("Vast did not confirm rental ownership in time".into()))??;
    check_account(context, &state).await?;
    let mut owned = instances.into_iter().filter(|row| row.id == instance_id);
    let instance = owned
        .next()
        .ok_or_else(|| AppError::NotFound("Rental not found in the active Vast account".into()))?;
    if owned.next().is_some()
        || instance.execution_backend() != Some(ExecutionBackend::Docker)
        || !instance.status.eq_ignore_ascii_case("running")
        || instance.ssh_port == 0
        || instance.ssh_host.is_empty()
    {
        return Err(AppError::InvalidInput(
            "Vast must confirm one running Docker rental with a usable SSH endpoint".into(),
        ));
    }
    Ok((state, instance))
}

pub(crate) async fn check_account(
    context: &AppContext,
    state: &PersistedAppState,
) -> AppResult<()> {
    let current = context.state.read().await;
    if current.credentials.vast_api_key != state.credentials.vast_api_key
        || current.ssh.private_key_path != state.ssh.private_key_path
    {
        return Err(AppError::Cancelled);
    }
    Ok(())
}

pub(crate) fn connection(
    context: &AppContext,
    state: &PersistedAppState,
    instance: &VastInstance,
) -> AppResult<Connection> {
    let remote = RemoteExec {
        ssh_user: context.config.ssh_user.clone(),
        ssh_host: instance.ssh_host.clone(),
        ssh_port: instance.ssh_port,
        private_key_path: state.ssh.private_key_path.clone(),
        ssh_password: String::new(),
    };
    let mut connection = remote.connection()?;
    let data_dir = context
        .state_store
        .path()
        .parent()
        .ok_or_else(|| AppError::State("App data directory is unavailable".into()))?;
    let account = hex::encode(Sha256::digest(state.credentials.vast_api_key.as_bytes()));
    connection.known_hosts = data_dir
        .join("docker-ssh")
        .join(account)
        .join(format!("{}.known_hosts", instance.id));
    Ok(connection)
}

/// Only an explicit provisioning action enrolls a new SSH endpoint.
pub(crate) async fn verify_container(connection: &Connection, instance_id: u64) -> AppResult<()> {
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let script = format!(
        r#"
        if {{ [ -f /.dockerenv ] || [ -f /run/.containerenv ]; }} &&
           {{ [ -z "${{CONTAINER_ID:-}}" ] || [ "$CONTAINER_ID" = '{instance_id}' ]; }}; then
            printf '%s\n' '{nonce}'
        fi
    "#
    );
    let response = connection.exec_bounded(&script, Vec::new(), Duration::from_secs(20), 4096)
        .await
        .map_err(|_| AppError::Provisioning("The owned Docker rental did not accept the managed SSH key or its host key changed".into()))?;
    if response.status_code != 0 || response.stdout.trim() != nonce {
        return Err(AppError::Provisioning(
            "SSH did not confirm the expected Docker container".into(),
        ));
    }
    Ok(())
}

pub(crate) async fn prepare(
    context: &AppContext,
    moonlight: &MoonlightManager,
    state: &PersistedAppState,
    instance: &VastInstance,
    connection: &Connection,
) -> AppResult<(String, RelaySession)> {
    check_account(context, state).await?;
    let host: Ipv4Addr = instance.public_ip.parse().map_err(|_| {
        AppError::InvalidInput("Vast did not supply a usable IPv4 relay mapping".into())
    })?;
    let port = instance.docker_relay_udp_port.ok_or_else(|| {
        AppError::InvalidInput("Vast must provide an explicit mapping for 6240/UDP".into())
    })?;
    let endpoint = SocketAddr::from((host, port));
    let relay = match docker_stream_transport::start(connection, instance.id, endpoint, None).await
    {
        Ok(relay) => relay,
        Err(StartFailure::DirectUnavailable) if state.cloudflare_turn.enabled => {
            check_account(context, state).await?;
            let turn = cloudflare_turn::generate_runtime_credentials(&context.http_client).await?;
            let url = turn.urls.into_iter().next().ok_or_else(|| {
                AppError::Provisioning("Cloudflare did not provide a UDP TURN endpoint".into())
            })?;
            let expires = chrono::DateTime::parse_from_rfc3339(&turn.expires_at).map_err(|_| {
                AppError::Provisioning("Cloudflare returned an invalid TURN expiry".into())
            })?;
            let credentials = TurnCredentials::new(
                url,
                turn.username,
                turn.credential,
                expires.with_timezone(&chrono::Utc),
            )
            .map_err(|_| {
                AppError::Provisioning("Cloudflare TURN credentials were unusable".into())
            })?;
            check_account(context, state).await?;
            docker_stream_transport::start(connection, instance.id, endpoint, Some(credentials))
                .await
                .map_err(start_error)?
        }
        Err(error) => return Err(start_error(error)),
    };
    let host_id = docker_pairing::pair(
        context,
        moonlight,
        connection,
        instance.id,
        relay.loopback(),
        &state.credentials,
    )
    .await?;
    check_account(context, state).await?;
    Ok((host_id, relay))
}

fn start_error(error: StartFailure) -> AppError {
    match error {
        StartFailure::Setup(error) => error,
        StartFailure::DirectUnavailable => AppError::Provisioning(
            "Direct Docker QUIC could not establish a usable connection. Check the rental UDP mapping or enable Cloudflare TURN.".into()
        ),
    }
}

pub(crate) fn use_loopback(prepared: &mut PreparedStreamStart) -> AppResult<()> {
    let loopback = Ipv4Addr::LOCALHOST.to_string();
    if prepared.host_address != loopback {
        return Err(AppError::Provisioning(
            "Docker streaming requires the authenticated relay loopback".into(),
        ));
    }
    if let Some(session_url) = prepared.launch_result.rtsp_session_url.as_mut() {
        let mut url = reqwest::Url::parse(session_url)
            .map_err(|_| AppError::Provisioning("Invalid Docker RTSP session URL".into()))?;
        if url.scheme() != "rtsp" && url.scheme() != "rtspenc" {
            return Err(AppError::Provisioning(
                "Invalid Docker RTSP session scheme".into(),
            ));
        }
        url.set_host(Some(&loopback)).map_err(|_| {
            AppError::Provisioning("Docker RTSP endpoint could not be bound to loopback".into())
        })?;
        url.set_port(Some(48010))
            .map_err(|_| AppError::Provisioning("Invalid Docker RTSP session port".into()))?;
        *session_url = url.to_string();
    }
    let preferences = &mut prepared.preferences;
    let packet_size = preferences
        .network
        .packet_size
        .min(preferences.latency.remote_packet_size)
        .min(DOCKER_GAMESTREAM_PACKET_CEILING);
    let packet_size = packet_size - packet_size % 16;
    if packet_size < 960 {
        return Err(AppError::InvalidInput(
            "Docker packet size must be at least 960 bytes".into(),
        ));
    }
    preferences.latency.remote_packet_size = packet_size;
    preferences.network.packet_size = packet_size;
    preferences.latency.remote_stream_mode = RemoteStreamMode::ForceRemote;
    if preferences.network.encryption == EncryptionMode::All {
        preferences.network.encryption = EncryptionMode::Control;
    }
    preferences.latency.adaptive_packet_size_enabled = false;
    preferences.latency.auto_reconnect_on_unexpected_termination = false;
    preferences.reconnection.enabled = false;
    Ok(())
}
