//! The addon API: lets other Pumpkin plugins shape voice routing over IPC.
//! See `docs/ADDON_API.md` for the protocol and the semantics.
//!
//! Threading model: every entry point here only touches in-memory state and
//! never calls the Pumpkin host, so no lock is ever held across a host call.
//! The IPC handler mutates the store and publishes a new immutable
//! [`compile::CompiledTable`]; the audio path reads it through an `Arc`.
//! Effects visible to clients (category announcements) are queued and
//! flushed by the UDP task on the next tick.

pub mod compile;
pub mod dsp;
pub mod geometry;
pub mod plan;
pub mod store;
pub mod transcode;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Instant;

use pumpkin_voice_api::{
    self as api, ApiError, CategoryInfo, Cleared, ErrorCode, GroupInfo, GroupsResult, HelloResult,
    Limits, PlayerStateResult, PlayerVoiceInfo, PlayersResult, Request, RequestBody,
    ServerConfigResult, TranscodeInfo, TtlInfo, encode_err, encode_ok,
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::config::{API_MIN_TTL_MS, VoicechatConfig};
use crate::net::VolumeCategory;
use crate::state::{GroupType, PlayerState, StateManager};
use compile::CompiledTable;
use store::{Context, Store};
use transcode::{TranscodeSettings, Transcoder};

const DEGRADED_LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// A client-visible category change to broadcast on the next tick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CategoryChange {
    Add(VolumeCategory),
    Remove(String),
}

/// Work for the UDP task after [`AddonApi::tick`].
#[derive(Debug, Default)]
pub struct TickOutput {
    pub expired: Vec<String>,
    pub category_changes: Vec<CategoryChange>,
}

/// A log line produced while a lock was held, emitted afterwards.
enum LogLine {
    Info(String),
    Debug(String),
}

#[derive(Default)]
struct Inner {
    store: Store,
    announced: Vec<VolumeCategory>,
    outbox: Vec<CategoryChange>,
}

pub struct AddonApi {
    state_manager: Arc<StateManager>,
    inner: Mutex<Inner>,
    table: RwLock<Arc<CompiledTable>>,
    /// The table can change routing: the audio path must use the planner.
    active: AtomicBool,
    /// Documents exist or category changes are queued: `tick` has work.
    pending: AtomicBool,
    transcoder: Mutex<Transcoder>,
    last_degraded_log: Mutex<Option<Instant>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl AddonApi {
    #[must_use]
    pub fn new(state_manager: Arc<StateManager>, config: &VoicechatConfig) -> Self {
        Self {
            state_manager,
            inner: Mutex::new(Inner::default()),
            table: RwLock::new(Arc::new(CompiledTable::default())),
            active: AtomicBool::new(false),
            pending: AtomicBool::new(false),
            transcoder: Mutex::new(Transcoder::new(TranscodeSettings::from_config(config))),
            last_degraded_log: Mutex::new(None),
        }
    }

    /// One relaxed load: the only cost of the API on the audio path when no
    /// plugin uses it.
    #[inline]
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// The current routing table.
    #[must_use]
    pub fn table(&self) -> Arc<CompiledTable> {
        self.table
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Runs `f` with the transcoder. `f` must not call the host.
    pub fn with_transcoder<R>(&self, f: impl FnOnce(&mut Transcoder) -> R) -> R {
        f(&mut lock(&self.transcoder))
    }

    /// Rate-limits the "transcoding budget exhausted" log to once per 30 s.
    pub fn should_log_degraded(&self, now: Instant) -> bool {
        let mut last = lock(&self.last_degraded_log);
        if last.is_some_and(|last| now.saturating_duration_since(last) < DEGRADED_LOG_INTERVAL) {
            return false;
        }
        *last = Some(now);
        true
    }

    /// Whether [`AddonApi::tick`] has anything to do (two atomic loads), so
    /// an unused API costs no clock read per tick either.
    #[inline]
    #[must_use]
    pub fn needs_tick(&self) -> bool {
        self.is_active() || self.pending.load(Ordering::Relaxed)
    }

    /// Expires stale documents and hands out queued category changes.
    pub fn tick(&self, now: Instant) -> TickOutput {
        if self.is_active() {
            lock(&self.transcoder).begin_tick(now);
        }
        if !self.pending.load(Ordering::Relaxed) {
            return TickOutput::default();
        }
        let mut inner = lock(&self.inner);
        let mut output = TickOutput::default();
        if inner
            .store
            .next_expiry()
            .is_some_and(|expiry| expiry <= now)
        {
            output.expired = inner.store.expire(now);
            self.publish(&mut inner);
        }
        output.category_changes = std::mem::take(&mut inner.outbox);
        self.pending
            .store(!inner.store.is_empty(), Ordering::Relaxed);
        output
    }

    /// Handles one IPC request from plugin `sender`. Never fails: errors are
    /// encoded in the JSON answer.
    pub fn handle_ipc(&self, sender: &str, message: &[u8], now: Instant) -> Vec<u8> {
        let config = crate::config::CONFIG
            .read()
            .map(|config| config.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone());
        let mut logs = Vec::new();
        let response = self.respond(sender, message, &config, now, &mut logs);
        // No lock is held here.
        for line in logs {
            match line {
                LogLine::Info(text) => tracing::info!("{text}"),
                LogLine::Debug(text) => tracing::debug!("{text}"),
            }
        }
        response
    }

    fn respond(
        &self,
        sender: &str,
        message: &[u8],
        config: &VoicechatConfig,
        now: Instant,
        logs: &mut Vec<LogLine>,
    ) -> Vec<u8> {
        let reject = |logs: &mut Vec<LogLine>, id: Option<u64>, error: ApiError| {
            logs.push(LogLine::Debug(crate::i18n::translate_str_with(
                crate::i18n::default_locale(),
                "log.api.request_rejected",
                &[sender.to_string(), error.to_string()],
            )));
            encode_err(id, &error)
        };
        if !config.api.enabled {
            return reject(
                logs,
                None,
                ApiError::new(
                    ErrorCode::ApiDisabled,
                    "the addon API is disabled on this server",
                ),
            );
        }
        if !config.api.allowed_plugins.is_empty()
            && !config.api.allowed_plugins.iter().any(|name| name == sender)
        {
            return reject(
                logs,
                None,
                ApiError::new(
                    ErrorCode::Forbidden,
                    format!("plugin `{sender}` is not in api.allowed_plugins"),
                ),
            );
        }
        if message.len() as u64 > config.api.max_message_bytes {
            return reject(
                logs,
                None,
                ApiError::new(ErrorCode::LimitExceeded, "request too large").with_details(json!({
                    "limit": "max_message_bytes",
                    "max": config.api.max_message_bytes,
                    "requested": message.len(),
                })),
            );
        }
        let request = match Request::decode(message) {
            Ok(request) => request,
            Err(error) => return reject(logs, error.id, error.into()),
        };
        match self.dispatch(sender, request.body, config, now, logs) {
            Ok(value) => encode_ok(request.id, &value),
            Err(error) => reject(logs, request.id, error),
        }
    }

    fn dispatch(
        &self,
        sender: &str,
        body: RequestBody,
        config: &VoicechatConfig,
        now: Instant,
        logs: &mut Vec<LogLine>,
    ) -> Result<Value, ApiError> {
        match body {
            RequestBody::Hello {} => to_value(&self.hello(config)),
            RequestBody::Set { ttl_ms, state } => {
                let config_categories = self.state_manager.config_category_ids_sync();
                let mut inner = lock(&self.inner);
                let lease = inner.store.set(
                    sender,
                    ttl_ms,
                    state,
                    &Context {
                        config: &config.api,
                        config_categories: &config_categories,
                    },
                    now,
                )?;
                logs.push(changed_line(sender, &inner.store));
                self.publish(&mut inner);
                to_value(&lease)
            }
            RequestBody::Patch {
                generation,
                ttl_ms,
                remove,
                upsert,
            } => {
                let config_categories = self.state_manager.config_category_ids_sync();
                let mut inner = lock(&self.inner);
                let lease = inner.store.patch(
                    sender,
                    generation,
                    ttl_ms,
                    &remove,
                    upsert,
                    &Context {
                        config: &config.api,
                        config_categories: &config_categories,
                    },
                    now,
                )?;
                logs.push(changed_line(sender, &inner.store));
                self.publish(&mut inner);
                to_value(&lease)
            }
            RequestBody::Heartbeat { ttl_ms } => {
                let lease = lock(&self.inner)
                    .store
                    .heartbeat(sender, ttl_ms, &config.api, now)?;
                to_value(&lease)
            }
            RequestBody::Clear {} => {
                let mut inner = lock(&self.inner);
                let cleared = inner.store.clear(sender);
                if cleared {
                    logs.push(LogLine::Info(crate::i18n::translate_str_with(
                        crate::i18n::default_locale(),
                        "log.api.state_cleared",
                        &[sender.to_string()],
                    )));
                    self.publish(&mut inner);
                }
                to_value(&Cleared { cleared })
            }
            RequestBody::GetState {} => {
                let snapshot = lock(&self.inner).store.snapshot(sender, now)?;
                to_value(&snapshot)
            }
            RequestBody::PlayerState { player } => {
                let table = self.table();
                let result = match self.state_manager.get_player_sync(&player) {
                    Some(state) => PlayerStateResult {
                        found: true,
                        player: Some(player_info(&state, &table)),
                    },
                    None => PlayerStateResult {
                        found: false,
                        player: None,
                    },
                };
                to_value(&result)
            }
            RequestBody::ListPlayers {} => {
                let table = self.table();
                let mut players: Vec<PlayerVoiceInfo> = self
                    .state_manager
                    .get_all_players_sync()
                    .iter()
                    .map(|state| player_info(state, &table))
                    .collect();
                players.sort_by_key(|player| player.uuid);
                to_value(&PlayersResult { players })
            }
            RequestBody::ListGroups {} => {
                let players = self.state_manager.get_all_players_sync();
                let mut groups: Vec<GroupInfo> = self
                    .state_manager
                    .get_all_groups_sync()
                    .into_iter()
                    .map(|group| {
                        let mut members: Vec<uuid::Uuid> = players
                            .iter()
                            .filter(|player| player.group == Some(group.id))
                            .map(|player| player.uuid)
                            .collect();
                        members.sort();
                        GroupInfo {
                            id: group.id,
                            name: group.name,
                            group_type: match group.group_type {
                                GroupType::Normal => api::GroupType::Normal,
                                GroupType::Open => api::GroupType::Open,
                                GroupType::Isolated => api::GroupType::Isolated,
                            },
                            has_password: group.password.is_some(),
                            persistent: group.persistent,
                            hidden: group.hidden,
                            members,
                        }
                    })
                    .collect();
                groups.sort_by_key(|group| group.id);
                to_value(&GroupsResult { groups })
            }
            RequestBody::ServerConfig {} => {
                let mut categories: Vec<CategoryInfo> = config
                    .categories
                    .iter()
                    .map(|category| CategoryInfo {
                        id: category.id.clone(),
                        name: category.name.clone(),
                        description: category.description.clone(),
                        owner: None,
                    })
                    .collect();
                categories.extend(lock(&self.inner).store.categories().into_iter().map(
                    |(owner, category)| CategoryInfo {
                        id: category.id,
                        name: category.name,
                        description: category.description,
                        owner: Some(owner),
                    },
                ));
                categories.sort_by(|left, right| left.id.cmp(&right.id));
                to_value(&ServerConfigResult {
                    max_voice_distance: config.max_voice_distance,
                    whisper_distance: config.whisper_distance,
                    broadcast_range: effective_broadcast_range(config),
                    codec: config.codec.clone(),
                    mtu_size: config.mtu_size,
                    groups_enabled: config.enable_groups,
                    spectator_interaction: config.spectator_interaction,
                    spectator_player_possession: config.spectator_player_possession,
                    categories,
                })
            }
        }
    }

    fn hello(&self, config: &VoicechatConfig) -> HelloResult {
        let api_config = &config.api;
        let mut features: Vec<String> = ["overrides", "zones", "routes"]
            .into_iter()
            .map(str::to_string)
            .collect();
        if api_config.transcode {
            features.push("effects".into());
        }
        features.push("categories".into());
        features.push("queries".into());
        HelloResult {
            protocol: api::PROTOCOL_VERSION,
            supported_versions: vec![api::PROTOCOL_VERSION],
            plugin_version: env!("CARGO_PKG_VERSION").to_string(),
            features,
            transcode: TranscodeInfo {
                available: api_config.transcode,
                budget_us_per_tick: api_config.transcode_budget_us,
                max_streams: api_config.max_transcode_streams,
            },
            ttl_ms: TtlInfo {
                default: api_config.default_ttl_ms,
                min: API_MIN_TTL_MS,
                max: api_config.max_ttl_ms,
            },
            limits: Limits {
                max_zones: api_config.max_zones,
                max_players: api_config.max_players,
                max_routes: api_config.max_routes,
                max_effects: api_config.max_effects,
                max_categories: api_config.max_categories,
                max_selector_terms: api_config.max_selector_terms,
                max_deliveries_per_frame: api_config.max_deliveries_per_frame,
                max_message_bytes: api_config.max_message_bytes,
            },
            allow_group_audio_routes: api_config.allow_group_audio_routes,
        }
    }

    /// Recompiles the table and queues category changes. Called with the
    /// inner lock held; makes no host calls.
    fn publish(&self, inner: &mut Inner) {
        let table = compile::compile(inner.store.states());
        let active = !table.is_inert();
        *self
            .table
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(table);
        self.active.store(active, Ordering::Relaxed);

        let current: Vec<VolumeCategory> = inner
            .store
            .categories()
            .into_iter()
            .map(|(_, category)| VolumeCategory {
                id: category.id,
                name: category.name,
                description: category.description,
            })
            .collect();
        for old in &inner.announced {
            if !current.iter().any(|category| category.id == old.id) {
                inner.outbox.push(CategoryChange::Remove(old.id.clone()));
            }
        }
        for category in &current {
            if !inner.announced.contains(category) {
                inner.outbox.push(CategoryChange::Add(category.clone()));
            }
        }
        if current != inner.announced {
            self.state_manager
                .set_addon_categories_sync(current.clone());
            inner.announced = current;
        }
        self.pending.store(
            !inner.store.is_empty() || !inner.outbox.is_empty(),
            Ordering::Relaxed,
        );
    }
}

fn to_value<T: Serialize>(value: &T) -> Result<Value, ApiError> {
    serde_json::to_value(value)
        .map_err(|error| ApiError::new(ErrorCode::Internal, error.to_string()))
}

fn changed_line(sender: &str, store: &Store) -> LogLine {
    let (generation, zones, players, routes) =
        store.document(sender).map_or((0, 0, 0, 0), |document| {
            (
                document.generation,
                document.state.zones.len(),
                document.state.players.len(),
                document.state.routes.len(),
            )
        });
    LogLine::Debug(crate::i18n::translate_str_with(
        crate::i18n::default_locale(),
        "log.api.state_changed",
        &[
            sender.to_string(),
            generation.to_string(),
            zones.to_string(),
            players.to_string(),
            routes.to_string(),
        ],
    ))
}

#[must_use]
pub fn effective_broadcast_range(config: &VoicechatConfig) -> f64 {
    if config.broadcast_range < 0.0 {
        config.max_voice_distance + 1.0
    } else {
        config.broadcast_range
    }
}

fn player_info(state: &PlayerState, table: &CompiledTable) -> PlayerVoiceInfo {
    let merged = table.override_of(&state.uuid);
    PlayerVoiceInfo {
        uuid: state.uuid,
        name: state.name.clone(),
        mod_installed: state.compatibility_version.is_some(),
        protocol_version: state.compatibility_version,
        compatible: state.compatibility_version
            == Some(crate::net::custom_payloads::VOICECHAT_COMPATIBILITY_VERSION),
        connected: !state.disconnected && state.socket_addr.is_some(),
        disabled: state.disabled,
        group: state.group,
        api_muted: merged.is_some_and(|merged| merged.mute),
        api_deafened: merged.is_some_and(|merged| merged.deafen),
    }
}

#[cfg(test)]
mod tests;
