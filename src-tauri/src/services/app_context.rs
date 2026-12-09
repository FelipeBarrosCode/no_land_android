use std::sync::Arc;
use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Instant,
};

use tauri::{AppHandle, Emitter};
use tokio::sync::{Mutex, RwLock};
use tracing::{error, warn};

use crate::{
    errors::{AppError, AppResult},
    models::{
        app_state::{OfferCandidate, PersistedAppState},
        events::{
            ProvisioningEvent, SharedStorageProgressEvent, SharedStorageRestoreCompletedEvent,
        },
    },
};

use super::{app_config::AppConfig, state_store::StateStore};

#[path = "active_agent_operations.rs"]
mod active_operations;
pub use active_operations::ActiveAgentOperation;
use active_operations::ActiveAgentOperations;

#[derive(Clone)]
pub struct AppContext {
    pub config: AppConfig,
    pub state_store: Arc<dyn StateStore>,
    pub state: Arc<RwLock<PersistedAppState>>,
    pub http_client: reqwest::Client,
    pub feedback: Arc<super::feedback::FeedbackProgramService>,
    pub provisioning_logs: Arc<RwLock<Vec<ProvisioningEvent>>>,
    pub offer_cache: Arc<RwLock<Vec<OfferCandidate>>>,

    pub orchestration_guard: Arc<Mutex<bool>>,
    pub cancel_requested: Arc<AtomicBool>,
    pub pending_start: Arc<Mutex<Option<OrchestrationStartRequest>>>,
    pub wireguard_mutation_in_progress: Arc<AtomicBool>,
    /// True while Moonlight is connecting, streaming, or reconnecting. This
    /// prevents background transport maintenance from changing a manually
    /// selected path underneath an active stream.
    pub stream_network_active: Arc<AtomicBool>,
    pub network_allocation_lock: Arc<Mutex<()>>,
    pub connection_decisions: Arc<Mutex<HashMap<u64, ConnectionDecisionState>>>,
    pub(crate) storage_catalog_epoch: Arc<AtomicU64>,
    pub shared_storage_progress: tokio::sync::broadcast::Sender<SharedStorageProgressEvent>,
    pub shared_storage_restore_completed:
        tokio::sync::broadcast::Sender<SharedStorageRestoreCompletedEvent>,
    active_agent_operations: Arc<RwLock<ActiveAgentOperations>>,
}

#[derive(Debug, Clone)]
pub struct ConnectionDecisionState {
    pub observed_active: Option<noland_network_contracts::state::TransportKind>,
    pub candidate: Option<noland_network_contracts::state::TransportKind>,
    pub consecutive_wins: u8,
    pub last_transport_change: Option<Instant>,
}

impl Default for ConnectionDecisionState {
    fn default() -> Self {
        Self {
            observed_active: None,
            candidate: None,
            consecutive_wins: 0,
            last_transport_change: None,
        }
    }
}

pub struct WireGuardMutationGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for WireGuardMutationGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone, Copy)]
pub enum OrchestrationStartRequest {
    SelectedOffer,
    ExistingInstance(u64),
}

impl AppContext {
    pub fn new(
        config: AppConfig,
        state_store: Arc<dyn StateStore>,
        initial_state: PersistedAppState,
    ) -> Self {
        let feedback_root = state_store
            .path()
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        let feedback = Arc::new(super::feedback::FeedbackProgramService::new(feedback_root));
        Self {
            config,
            state_store,
            feedback,
            state: Arc::new(RwLock::new(initial_state)),
            http_client: reqwest::Client::new(),
            provisioning_logs: Arc::new(RwLock::new(Vec::new())),
            offer_cache: Arc::new(RwLock::new(Vec::new())),

            orchestration_guard: Arc::new(Mutex::new(false)),
            cancel_requested: Arc::new(AtomicBool::new(false)),
            pending_start: Arc::new(Mutex::new(None)),
            wireguard_mutation_in_progress: Arc::new(AtomicBool::new(false)),
            stream_network_active: Arc::new(AtomicBool::new(false)),
            network_allocation_lock: Arc::new(Mutex::new(())),
            connection_decisions: Arc::new(Mutex::new(HashMap::new())),
            storage_catalog_epoch: Arc::new(AtomicU64::new(0)),
            shared_storage_progress: tokio::sync::broadcast::channel(64).0,
            shared_storage_restore_completed: tokio::sync::broadcast::channel(16).0,
            active_agent_operations: Arc::new(RwLock::new(ActiveAgentOperations::default())),
        }
    }

    pub fn set_stream_network_active(&self, active: bool) {
        self.stream_network_active.store(active, Ordering::SeqCst);
    }

    pub async fn active_agent_operation(
        &self,
        instance_id: u64,
        kind: Option<&str>,
    ) -> Option<ActiveAgentOperation> {
        self.active_agent_operations
            .read()
            .await
            .get(instance_id, kind)
    }

    pub async fn retain_agent_operation(&self, operation: ActiveAgentOperation) {
        self.active_agent_operations.write().await.retain(operation);
    }

    pub async fn agent_operation_by_id(
        &self,
        instance_id: u64,
        operation_id: &str,
    ) -> Option<ActiveAgentOperation> {
        self.active_agent_operations
            .read()
            .await
            .get_by_id(instance_id, operation_id)
    }

    pub async fn clear_agent_operation(&self, instance_id: u64, operation_id: &str) {
        self.active_agent_operations
            .write()
            .await
            .clear(instance_id, operation_id);
    }

    pub fn is_stream_network_active(&self) -> bool {
        self.stream_network_active.load(Ordering::SeqCst)
    }

    pub fn try_begin_wireguard_mutation(&self) -> Option<WireGuardMutationGuard> {
        self.wireguard_mutation_in_progress
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| WireGuardMutationGuard {
                flag: self.wireguard_mutation_in_progress.clone(),
            })
    }

    pub fn begin_wireguard_mutation(&self) -> AppResult<WireGuardMutationGuard> {
        self.try_begin_wireguard_mutation().ok_or_else(|| {
            AppError::Command(
                "A managed tunnel operation is already running. Wait for it to finish before retrying."
                    .to_string(),
            )
        })
    }

    pub async fn update_state<F>(&self, update: F) -> AppResult<PersistedAppState>
    where
        F: FnOnce(&mut PersistedAppState),
    {
        let mut state = self.state.write().await;
        let previous = state.clone();
        let mut next_state = previous.clone();
        update(&mut next_state);
        next_state.normalize_feedback_identifiers();
        self.state_store.save_state(&next_state).await?;
        self.invalidate_storage_catalog(&state, &next_state);
        *state = next_state.clone();
        drop(state);
        // Feedback errors remain isolated from the operational atomic state transaction.
        self.feedback.observe_state(&previous, &next_state).await;
        Ok(next_state)
    }

    pub async fn load_state(&self) -> PersistedAppState {
        self.state.read().await.clone()
    }

    pub async fn reload_state_from_disk(&self) -> AppResult<PersistedAppState> {
        // Loading also migrates/saves the document. Serialize the entire reload
        // with updates so an older snapshot cannot erase a just-saved choice.
        let mut state = self.state.write().await;
        let fresh_state = self.state_store.load_state().await?;
        self.invalidate_storage_catalog(&state, &fresh_state);
        *state = fresh_state;
        drop(state);
        self.feedback.state_reloaded(self).await;
        Ok(self.load_state().await)
    }

    // Update the generation under the same lock that publishes the new state.
    fn invalidate_storage_catalog(&self, current: &PersistedAppState, next: &PersistedAppState) {
        if current.credentials.vast_api_key != next.credentials.vast_api_key
            || current.shared_storage_profiles != next.shared_storage_profiles
            || current.shared_storage_credentials != next.shared_storage_credentials
        {
            self.storage_catalog_epoch.fetch_add(1, Ordering::SeqCst);
        }
    }

    pub async fn emit_progress(&self, app: &AppHandle, event: ProvisioningEvent) {
        {
            let mut logs = self.provisioning_logs.write().await;
            logs.insert(0, event.clone());
            logs.truncate(500);
        }

        if let Err(error) = app.emit("orchestration:progress", event.clone()) {
            warn!("failed to emit orchestration progress: {error}");
        }

        if event.is_error {
            error!("{}", event.message);
            if let Some(details) = event.details {
                error!("{details}");
            }
        }
    }

    pub fn emit_shared_storage_progress(&self, event: SharedStorageProgressEvent) {
        let _ = self.shared_storage_progress.send(event);
    }

    pub fn emit_shared_storage_restore_completed(&self, event: SharedStorageRestoreCompletedEvent) {
        let _ = self.shared_storage_restore_completed.send(event);
    }
}
