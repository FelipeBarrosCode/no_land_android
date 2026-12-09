//! In-process client for the Docker Linux relay. The executable and mobile
//! applications can own the same transport with different lifecycle adapters.
use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use anyhow::{ensure, Result};
use noland_network_contracts::docker_stream::{
    DockerRelayFailure, DockerRelayRoute, DockerRelayState,
};
use quinn::Endpoint;
use rustls::pki_types::CertificateDer;
use tokio::{
    sync::oneshot,
    time::{sleep, timeout},
};
use webrtc_util::Conn;

use crate::{
    docker_relay::{
        client_config, desktop_client_config, run_desktop_with_diagnostics, RelayDiagnostics,
        TlsIdentity, SERVER_NAME,
    },
    docker_turn::{self, Credentials},
};

pub struct ClientSession {
    pub remote: SocketAddr,
    pub moonlight_loopback: Ipv4Addr,
    pub identity: TlsIdentity,
    pub peer_issuer: CertificateDer<'static>,
    pub peer_leaf: CertificateDer<'static>,
    pub lifetime: Duration,
}

impl ClientSession {
    pub async fn run_direct(
        self,
        diagnostics: Arc<RelayDiagnostics>,
        mut closed: oneshot::Receiver<()>,
    ) -> Result<()> {
        ensure!(
            self.moonlight_loopback.is_loopback(),
            "Moonlight relay must bind loopback"
        );
        ensure!(
            self.remote.port() != 0 && !self.remote.ip().is_unspecified(),
            "An explicit remote UDP endpoint is required"
        );
        let bind = if self.remote.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        };
        let mut endpoint = Endpoint::client(bind.parse()?)?;
        endpoint.set_default_client_config(client_config(self.identity, self.peer_issuer)?);
        let connection = endpoint.connect(self.remote, SERVER_NAME)?;
        let result = tokio::select! {
            result = run_desktop_with_diagnostics(connection, &self.peer_leaf, self.moonlight_loopback, diagnostics.clone()) => result,
            _ = &mut closed => Ok(()),
            _ = sleep(self.lifetime) => {
                diagnostics.finish(Some(DockerRelayFailure::LifetimeExpired));
                Err(anyhow::anyhow!("QUIC session expired"))
            }
        };
        endpoint.close(0u32.into(), b"relay lease ended");
        result
    }

    pub async fn run_through_turn(
        self,
        credentials: Credentials,
        diagnostics: Arc<RelayDiagnostics>,
        mut closed: oneshot::Receiver<()>,
    ) -> Result<()> {
        ensure!(
            self.moonlight_loopback.is_loopback(),
            "Moonlight relay must bind loopback"
        );
        ensure!(
            self.remote.is_ipv4() && self.remote.port() != 0 && !self.remote.ip().is_unspecified(),
            "Docker TURN requires an IPv4 rental endpoint"
        );
        diagnostics.set_route(DockerRelayRoute::CloudflareTurn);
        let allocate_client = async {
            let remaining = credentials.remaining()?;
            let deadline = tokio::time::Instant::now()
                + remaining.min(self.lifetime.saturating_sub(Duration::from_secs(3)));
            Ok::<_, anyhow::Error>((credentials.client().await?, deadline))
        };
        let (client, deadline) = tokio::select! {
            result = timeout(Duration::from_secs(12), allocate_client) => {
                result.ok().and_then(Result::ok).ok_or_else(|| {
                    diagnostics.finish(Some(DockerRelayFailure::TurnAllocationFailed));
                    anyhow::anyhow!("Cloudflare TURN client setup failed")
                })?
            },
            _ = &mut closed => return Ok(()),
        };
        let lease = async {
            client.listen().await?;
            let relay = client.allocate().await?;
            Ok::<_, anyhow::Error>(relay)
        };
        let lease = tokio::select! {
            result = timeout(Duration::from_secs(12), lease) => result.ok().and_then(Result::ok),
            _ = &mut closed => None,
        };
        let Some(relay) = lease else {
            let _ = timeout(Duration::from_secs(1), client.close()).await;
            diagnostics.finish(Some(DockerRelayFailure::TurnAllocationFailed));
            anyhow::bail!("Cloudflare TURN allocation failed or its lease closed");
        };
        let result = async {
            let (mut endpoint, proxy) = docker_turn::quic_endpoint().await?;
            endpoint.set_default_client_config(desktop_client_config(self.identity, self.peer_issuer, true)?);
            let connection = endpoint.connect(proxy.local_addr()?, SERVER_NAME)?;
            let result = tokio::select! {
                result = run_desktop_with_diagnostics(connection, &self.peer_leaf, self.moonlight_loopback, diagnostics.clone()) => {
                    if result.is_err() && diagnostics.snapshot().state == DockerRelayState::Starting {
                        diagnostics.finish(Some(DockerRelayFailure::QuicSetupFailed));
                    }
                    result
                },
                result = docker_turn::forward(&relay, &proxy, self.remote) => {
                    diagnostics.finish(Some(DockerRelayFailure::TurnTransportFailed));
                    result
                },
                _ = sleep(deadline.saturating_duration_since(tokio::time::Instant::now())) => {
                    diagnostics.finish(Some(DockerRelayFailure::LifetimeExpired));
                    Err(anyhow::anyhow!("TURN session or credentials expired"))
                },
                _ = &mut closed => Ok(()),
            };
            endpoint.close(0u32.into(), b"relay lease ended");
            result
        }.await;
        let _ = timeout(Duration::from_secs(1), relay.close()).await;
        let _ = timeout(Duration::from_secs(1), client.close()).await;
        result
    }
}
