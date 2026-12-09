//! The mobile app owns the SSH supervisor lease and the local QUIC client.
use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use noland_network_agent::{
    docker_relay::{RelayDiagnostics, TlsIdentity},
    docker_relay_client::ClientSession,
    docker_turn::Credentials as TurnCredentials,
};
use noland_network_contracts::docker_stream::{
    DockerRelayFailure, DockerRelayRoute, DockerRelaySnapshot, DockerRelayState,
};
use noland_ssh::{Connection, Message, Session, SessionChannel};
use rcgen::{
    BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose,
};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use tokio::{
    sync::oneshot,
    task::JoinHandle,
    time::{interval, timeout},
};
use zeroize::Zeroizing;

use crate::errors::{AppError, AppResult};

const HELPER: &str = include_str!("../../../streaming-images/vast-docker/start-relay.py");
const LIFETIME: Duration = Duration::from_secs(28_800);
const SSH_DEADLINE: Duration = Duration::from_secs(20);
const QUIC_DEADLINE: Duration = Duration::from_secs(35);

pub(super) enum StartFailure {
    DirectUnavailable,
    Setup(AppError),
}

impl From<AppError> for StartFailure {
    fn from(error: AppError) -> Self {
        Self::Setup(error)
    }
}

/// Keep this handle for exactly the lifetime of the prepared or active stream.
/// Dropping it, including on cancellation before native startup, closes both leases.
pub(crate) struct RelaySession {
    pub instance_id: u64,
    close: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
    diagnostics: Arc<RelayDiagnostics>,
}

impl RelaySession {
    pub fn loopback(&self) -> Ipv4Addr {
        Ipv4Addr::LOCALHOST
    }

    pub fn diagnostics(&self) -> DockerRelaySnapshot {
        self.diagnostics.snapshot()
    }

    pub async fn stop(mut self) {
        self.request_close();
        if timeout(Duration::from_secs(5), &mut self.task)
            .await
            .is_err()
        {
            self.task.abort();
        }
    }

    fn request_close(&mut self) {
        if let Some(close) = self.close.take() {
            let _ = close.send(());
        }
    }
}

impl Drop for RelaySession {
    fn drop(&mut self) {
        self.request_close();
    }
}

pub(super) async fn start(
    connection: &Connection,
    instance_id: u64,
    endpoint: SocketAddr,
    turn: Option<TurnCredentials>,
) -> Result<RelaySession, StartFailure> {
    if instance_id == 0 || !endpoint.is_ipv4() || endpoint.port() == 0 {
        return Err(
            AppError::InvalidInput("Docker requires an explicit IPv4 UDP mapping".into()).into(),
        );
    }

    let credentials = credentials()?;
    let mut payload = Zeroizing::new(
        serde_json::to_vec(&serde_json::json!({
            "instance_id": instance_id,
            "files": {
                "certificate": STANDARD.encode(&credentials.server.leaf),
                "private-key": STANDARD.encode(&*credentials.server.key),
                "peer-issuer": STANDARD.encode(&credentials.issuer),
                "peer-leaf": STANDARD.encode(&credentials.client.leaf),
            }
        }))
        .map_err(AppError::from)?,
    );
    payload.push(b'\n');
    let (ssh, channel) = timeout(SSH_DEADLINE, open_supervisor(connection, &payload))
        .await
        .map_err(|_| AppError::Timeout("Pinned Docker SSH supervisor did not respond".into()))??;
    drop(payload);

    let client = ClientSession {
        remote: endpoint,
        moonlight_loopback: Ipv4Addr::LOCALHOST,
        identity: TlsIdentity {
            chain: vec![CertificateDer::from(credentials.client.leaf)],
            key: PrivatePkcs8KeyDer::from(credentials.client.key.to_vec()).into(),
        },
        peer_issuer: credentials.issuer.into(),
        peer_leaf: credentials.server.leaf.into(),
        lifetime: LIFETIME,
    };
    let route = if turn.is_some() {
        DockerRelayRoute::CloudflareTurn
    } else {
        DockerRelayRoute::Direct
    };
    let diagnostics = Arc::new(RelayDiagnostics::default());
    diagnostics.set_route(route);
    let (close, closed) = oneshot::channel();
    let (ready, readiness) = oneshot::channel();
    let task = tokio::spawn(supervise(
        ssh,
        channel,
        client,
        turn,
        diagnostics.clone(),
        ready,
        closed,
    ));
    let relay = RelaySession {
        instance_id,
        close: Some(close),
        task,
        diagnostics,
    };
    match timeout(QUIC_DEADLINE, readiness).await {
        Ok(Ok(Ok(()))) => Ok(relay),
        result => {
            let snapshot = relay.diagnostics();
            // Wait for the failed attempt to release the rental's fixed UDP port
            // before trying it again with TURN.
            relay.stop().await;
            if let Ok(Ok(Err(error))) = result {
                return Err(error.into());
            }
            if route == DockerRelayRoute::Direct
                && matches!(
                    snapshot.failure,
                    Some(
                        DockerRelayFailure::QuicSetupFailed
                            | DockerRelayFailure::DatagramsUnavailable
                            | DockerRelayFailure::CapacityBelowBudget
                    )
                )
            {
                return Err(StartFailure::DirectUnavailable);
            }
            Err(AppError::Provisioning(
                match snapshot.failure {
                    Some(DockerRelayFailure::TurnAllocationFailed) => {
                        "Cloudflare TURN allocation failed"
                    }
                    Some(DockerRelayFailure::TurnTransportFailed) => {
                        "Cloudflare TURN forwarding failed"
                    }
                    _ => "Docker relay did not reach authenticated GameStream readiness",
                }
                .into(),
            )
            .into())
        }
    }
}

async fn open_supervisor(
    connection: &Connection,
    payload: &[u8],
) -> AppResult<(Session, SessionChannel)> {
    let command = format!("exec python3 -c '{}'", HELPER.replace('\'', "'\\''"));
    let failure =
        || AppError::Provisioning("Pinned Docker relay supervisor could not be started".into());
    let (session, mut channel) = connection
        .open_pinned_exec(&command, SSH_DEADLINE)
        .await
        .map_err(|_| failure())?;
    channel.data(payload).await.map_err(|_| failure())?;
    let mut ack = Vec::with_capacity(7);
    while let Some(message) = channel.wait().await {
        let data = match message {
            Message::Data { data } => data,
            Message::WindowAdjusted { .. } => continue,
            _ => break,
        };
        if data.len() > 7 - ack.len() {
            return Err(failure());
        }
        ack.extend_from_slice(&data);
        if ack == b"READY1\n" {
            return Ok((session, channel));
        }
        if !b"READY1\n".starts_with(&ack) {
            break;
        }
    }
    Err(failure())
}

async fn supervise(
    _ssh: Session,
    mut channel: SessionChannel,
    client: ClientSession,
    turn: Option<TurnCredentials>,
    diagnostics: Arc<RelayDiagnostics>,
    ready: oneshot::Sender<AppResult<()>>,
    mut closed: oneshot::Receiver<()>,
) {
    let (close_client, client_closed) = oneshot::channel();
    let mut ready = Some(ready);
    let mut heartbeat = interval(Duration::from_secs(2));
    let mut readiness = interval(Duration::from_millis(75));
    let client = async {
        match turn {
            Some(turn) => {
                client
                    .run_through_turn(turn, diagnostics.clone(), client_closed)
                    .await
            }
            None => client.run_direct(diagnostics.clone(), client_closed).await,
        }
    };
    tokio::pin!(client);
    let client_finished = loop {
        tokio::select! {
            biased;
            _ = &mut closed => break false,
            _ = &mut client => break true,
            message = channel.wait() => {
                if matches!(message, Some(Message::WindowAdjusted { .. })) {
                    continue;
                }
                if let Some(ready) = ready.take() {
                    let _ = ready.send(Err(AppError::Provisioning("Docker rental closed its relay lease".into())));
                }
                break false;
            }
            _ = heartbeat.tick() => {
                if !matches!(timeout(Duration::from_secs(1), channel.data(&[1_u8][..])).await, Ok(Ok(()))) {
                    if let Some(ready) = ready.take() {
                        let _ = ready.send(Err(AppError::Provisioning("Docker rental relay lease could not be renewed".into())));
                    }
                    break false;
                }
            }
            _ = readiness.tick(), if ready.is_some() => {
                // The relay publishes Active only after verifying exact peer
                // identity and binding every TCP and UDP GameStream port.
                if diagnostics.snapshot().state == DockerRelayState::Active {
                    if let Some(ready) = ready.take() {
                        if ready.send(Ok(())).is_err() {
                            break false;
                        }
                    }
                }
            }
        }
    };
    let _ = timeout(Duration::from_secs(2), async {
        channel.eof().await?;
        while let Some(message) = channel.wait().await {
            if matches!(message, Message::Close | Message::ExitStatus { .. }) {
                break;
            }
        }
        channel.close().await
    })
    .await;
    if !client_finished {
        let _ = close_client.send(());
        let _ = timeout(Duration::from_secs(2), &mut client).await;
    }
    diagnostics.finish(None);
}

struct Identity {
    leaf: Vec<u8>,
    key: Zeroizing<Vec<u8>>,
}

struct Credentials {
    issuer: Vec<u8>,
    client: Identity,
    server: Identity,
}

fn credentials() -> AppResult<Credentials> {
    let build = || -> Result<Credentials, rcgen::Error> {
        let mut ca = CertificateParams::default();
        ca.not_before = time::OffsetDateTime::now_utc() - time::Duration::minutes(5);
        ca.not_after = time::OffsetDateTime::now_utc() + time::Duration::hours(9);
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        let ca_key = KeyPair::generate()?;
        let (not_before, not_after) = (ca.not_before, ca.not_after);
        let issuer = ca.self_signed(&ca_key)?;
        let make = |server| -> Result<Identity, rcgen::Error> {
            let names = if server {
                vec!["noland-docker-relay.invalid".into()]
            } else {
                vec![]
            };
            let mut params = CertificateParams::new(names)?;
            params.not_before = not_before;
            params.not_after = not_after;
            params.extended_key_usages = vec![if server {
                ExtendedKeyUsagePurpose::ServerAuth
            } else {
                ExtendedKeyUsagePurpose::ClientAuth
            }];
            let key = KeyPair::generate()?;
            Ok(Identity {
                leaf: params.signed_by(&key, &issuer, &ca_key)?.der().to_vec(),
                key: Zeroizing::new(key.serialize_der()),
            })
        };
        Ok(Credentials {
            issuer: issuer.der().to_vec(),
            client: make(false)?,
            server: make(true)?,
        })
    };
    build().map_err(|_| {
        AppError::Provisioning("Unable to generate ephemeral Docker relay identity".into())
    })
}
