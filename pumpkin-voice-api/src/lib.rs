//! Wire types for the PumpkinVoice addon API.
//!
//! PumpkinVoice (the Simple Voice Chat server for Pumpkin) accepts JSON
//! requests from other Pumpkin plugins over plugin IPC. This crate contains
//! the request and response types, small builders, and the encoding helpers,
//! with no dependency on Pumpkin or on PumpkinVoice itself, so any plugin can
//! depend on it.
//!
//! The protocol is specified in `docs/ADDON_API.md` of the PumpkinVoice
//! repository. Field ranges listed there are enforced by the server; this
//! crate only describes the shapes.
//!
//! ```
//! use pumpkin_voice_api::*;
//! use uuid::Uuid;
//!
//! let carrier = Uuid::from_u128(1);
//! let state = State {
//!     zones: vec![Zone::new("room:a").ceiling_y(118.0)],
//!     routes: vec![
//!         Route::new("a>carrier", Selector::zone("room:a"), Selector::player(carrier))
//!             .render(Render::locational_at(Locator::follow(carrier).offset([0.0, -0.6, 0.0])))
//!             .gain(0.4)
//!             .hop(1),
//!     ],
//!     ..State::default()
//! };
//! let bytes = Request::set(state).ttl_ms(15_000).encode();
//! // send_ipc_message(PLUGIN_NAME, &bytes) and then:
//! // let lease: Lease = decode_response(&reply)?;
//! # let _ = bytes;
//! ```

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

/// The protocol version this crate speaks (`"v"` in every message).
pub const PROTOCOL_VERSION: u32 = 1;

/// The Pumpkin plugin name to send IPC messages to.
pub const PLUGIN_NAME: &str = "pumpkin_voice";

/// Namespace for [`category_channel_id`].
pub const CATEGORY_CHANNEL_NAMESPACE: Uuid =
    Uuid::from_u128(0x6f0d1c3e_6a55_4c6b_9a0e_61a3b4c5d7e8);

/// Operation names that are reserved for later v1.x releases. A v1 server
/// answers them with [`ErrorCode::NotImplemented`].
pub const RESERVED_OPS: &[&str] = &[
    "subscribe",
    "unsubscribe",
    "create_group",
    "remove_group",
    "set_player_group",
    "play_audio",
    "stop_audio",
];

/// Operation names implemented by protocol v1.
pub const V1_OPS: &[&str] = &[
    "hello",
    "set",
    "patch",
    "heartbeat",
    "clear",
    "get_state",
    "player_state",
    "list_players",
    "list_groups",
    "server_config",
];

/// The channel id PumpkinVoice uses for routed audio that carries a volume
/// category: UUIDv5 of the speaker's UUID bytes followed by the UTF-8
/// category id, in [`CATEGORY_CHANNEL_NAMESPACE`].
#[must_use]
pub fn category_channel_id(speaker: Uuid, category: &str) -> Uuid {
    let mut name = Vec::with_capacity(16 + category.len());
    name.extend_from_slice(speaker.as_bytes());
    name.extend_from_slice(category.as_bytes());
    Uuid::new_v5(&CATEGORY_CHANNEL_NAMESPACE, &name)
}

// ---------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------

/// A request envelope: protocol version, optional correlation id and body.
#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    /// Protocol version, normally [`PROTOCOL_VERSION`].
    pub v: u32,
    /// Optional id echoed by the server.
    pub id: Option<u64>,
    /// The operation.
    pub body: RequestBody,
}

/// The operation and its arguments. Serialized with an `"op"` tag.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum RequestBody {
    /// Capability negotiation; no side effects.
    Hello {},
    /// Atomically replace the caller's whole state.
    Set {
        /// Lease duration; defaults to the previous one or the server default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttl_ms: Option<u64>,
        /// The new state.
        #[serde(default)]
        state: State,
    },
    /// Atomically remove and upsert entries.
    Patch {
        /// Expected current generation (optimistic concurrency).
        #[serde(rename = "gen", default, skip_serializing_if = "Option::is_none")]
        generation: Option<u64>,
        /// Lease duration.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttl_ms: Option<u64>,
        /// Ids to remove (applied first).
        #[serde(default, skip_serializing_if = "Removals::is_empty")]
        remove: Removals,
        /// Entries to insert or replace (applied second).
        #[serde(default, skip_serializing_if = "State::is_empty")]
        upsert: State,
    },
    /// Refresh the lease without changing the state.
    Heartbeat {
        /// Lease duration.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttl_ms: Option<u64>,
    },
    /// Drop the caller's state.
    Clear {},
    /// Read back the caller's own state.
    GetState {},
    /// Voice state of one player.
    PlayerState {
        /// The player.
        player: Uuid,
    },
    /// Voice state of every online player.
    ListPlayers {},
    /// All voice groups.
    ListGroups {},
    /// The server's voice configuration.
    ServerConfig {},
}

impl RequestBody {
    /// The wire name of the operation.
    #[must_use]
    pub fn op(&self) -> &'static str {
        match self {
            Self::Hello {} => "hello",
            Self::Set { .. } => "set",
            Self::Patch { .. } => "patch",
            Self::Heartbeat { .. } => "heartbeat",
            Self::Clear {} => "clear",
            Self::GetState {} => "get_state",
            Self::PlayerState { .. } => "player_state",
            Self::ListPlayers {} => "list_players",
            Self::ListGroups {} => "list_groups",
            Self::ServerConfig {} => "server_config",
        }
    }
}

impl Request {
    /// Wraps a body with the current protocol version and no id.
    #[must_use]
    pub fn new(body: RequestBody) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            id: None,
            body,
        }
    }

    /// `hello`.
    #[must_use]
    pub fn hello() -> Self {
        Self::new(RequestBody::Hello {})
    }

    /// `set` with the given state.
    #[must_use]
    pub fn set(state: State) -> Self {
        Self::new(RequestBody::Set {
            ttl_ms: None,
            state,
        })
    }

    /// `patch`: removals first, then upserts.
    #[must_use]
    pub fn patch(remove: Removals, upsert: State) -> Self {
        Self::new(RequestBody::Patch {
            generation: None,
            ttl_ms: None,
            remove,
            upsert,
        })
    }

    /// `heartbeat`.
    #[must_use]
    pub fn heartbeat() -> Self {
        Self::new(RequestBody::Heartbeat { ttl_ms: None })
    }

    /// `clear`.
    #[must_use]
    pub fn clear() -> Self {
        Self::new(RequestBody::Clear {})
    }

    /// `get_state`.
    #[must_use]
    pub fn get_state() -> Self {
        Self::new(RequestBody::GetState {})
    }

    /// `player_state`.
    #[must_use]
    pub fn player_state(player: Uuid) -> Self {
        Self::new(RequestBody::PlayerState { player })
    }

    /// `list_players`.
    #[must_use]
    pub fn list_players() -> Self {
        Self::new(RequestBody::ListPlayers {})
    }

    /// `list_groups`.
    #[must_use]
    pub fn list_groups() -> Self {
        Self::new(RequestBody::ListGroups {})
    }

    /// `server_config`.
    #[must_use]
    pub fn server_config() -> Self {
        Self::new(RequestBody::ServerConfig {})
    }

    /// Sets the correlation id.
    #[must_use]
    pub fn with_id(mut self, id: u64) -> Self {
        self.id = Some(id);
        self
    }

    /// Sets `ttl_ms` on `set`, `patch` and `heartbeat`; ignored otherwise.
    #[must_use]
    pub fn ttl_ms(mut self, value: u64) -> Self {
        match &mut self.body {
            RequestBody::Set { ttl_ms, .. }
            | RequestBody::Patch { ttl_ms, .. }
            | RequestBody::Heartbeat { ttl_ms } => *ttl_ms = Some(value),
            _ => {}
        }
        self
    }

    /// Sets the expected generation on `patch`; ignored otherwise.
    #[must_use]
    pub fn expect_gen(mut self, value: u64) -> Self {
        if let RequestBody::Patch { generation, .. } = &mut self.body {
            *generation = Some(value);
        }
        self
    }

    /// The request as a JSON value (`v`, `op`, `id`, then the fields).
    #[must_use]
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("v".into(), Value::from(self.v));
        if let Ok(Value::Object(body)) = serde_json::to_value(&self.body) {
            // `op` first, then fields, for readable logs.
            if let Some(op) = body.get("op") {
                map.insert("op".into(), op.clone());
            }
            if let Some(id) = self.id {
                map.insert("id".into(), Value::from(id));
            }
            for (key, value) in body {
                if key != "op" {
                    map.insert(key, value);
                }
            }
        }
        Value::Object(map)
    }

    /// The request as JSON bytes, ready for `send_ipc_message`.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        self.to_value().to_string().into_bytes()
    }

    /// Parses a request the way the server does, reporting the error code the
    /// server would answer with.
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let value: Value = serde_json::from_slice(bytes)
            .map_err(|error| DecodeError::new(ErrorCode::BadRequest, error.to_string(), None))?;
        Self::from_value(value)
    }

    /// Like [`Request::decode`], from a parsed JSON value.
    pub fn from_value(value: Value) -> Result<Self, DecodeError> {
        let Value::Object(mut map) = value else {
            return Err(DecodeError::new(
                ErrorCode::BadRequest,
                "request must be a JSON object".into(),
                None,
            ));
        };
        // A malformed id is ignored rather than echoed.
        let id = map.remove("id").and_then(|id| id.as_u64());
        let Some(v) = map.remove("v") else {
            return Err(DecodeError::new(
                ErrorCode::BadRequest,
                "missing field `v`".into(),
                id,
            ));
        };
        let Some(v) = v.as_u64() else {
            return Err(DecodeError::new(
                ErrorCode::BadRequest,
                "`v` must be an unsigned integer".into(),
                id,
            ));
        };
        if v != u64::from(PROTOCOL_VERSION) {
            return Err(DecodeError::new(
                ErrorCode::UnsupportedVersion,
                format!("protocol version {v} is not supported"),
                id,
            ));
        }
        let op = match map.get("op") {
            Some(Value::String(op)) => op.clone(),
            _ => {
                return Err(DecodeError::new(
                    ErrorCode::BadRequest,
                    "missing string field `op`".into(),
                    id,
                ));
            }
        };
        if RESERVED_OPS.contains(&op.as_str()) {
            return Err(DecodeError::new(
                ErrorCode::NotImplemented,
                format!("`{op}` is reserved for a later protocol revision"),
                id,
            ));
        }
        if !V1_OPS.contains(&op.as_str()) {
            return Err(DecodeError::new(
                ErrorCode::UnknownOp,
                format!("unknown op `{op}`"),
                id,
            ));
        }
        let body = serde_json::from_value(Value::Object(map))
            .map_err(|error| DecodeError::new(ErrorCode::InvalidArgument, error.to_string(), id))?;
        Ok(Self {
            v: PROTOCOL_VERSION,
            id,
            body,
        })
    }
}

/// Why a request could not be decoded, with the matching error code.
#[derive(Clone, Debug, PartialEq)]
pub struct DecodeError {
    /// The code the server answers with.
    pub code: ErrorCode,
    /// Human-readable detail.
    pub message: String,
    /// The request id, when it could be read.
    pub id: Option<u64>,
}

impl DecodeError {
    fn new(code: ErrorCode, message: String, id: Option<u64>) -> Self {
        Self { code, message, id }
    }
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for DecodeError {}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// The declarative state a plugin owns. Every list is optional on the wire.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    /// Isolation domains.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub zones: Vec<Zone>,
    /// Per-player overrides, keyed by `player`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub players: Vec<PlayerOverride>,
    /// Extra deliveries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<Route>,
    /// DSP presets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<Effect>,
    /// Client volume categories.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub categories: Vec<Category>,
}

impl State {
    /// True when every list is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.zones.is_empty()
            && self.players.is_empty()
            && self.routes.is_empty()
            && self.effects.is_empty()
            && self.categories.is_empty()
    }
}

/// Ids to remove in a `patch`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Removals {
    /// Zone ids.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub zones: Vec<String>,
    /// Players whose override is removed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub players: Vec<Uuid>,
    /// Route ids.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<String>,
    /// Effect ids.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<String>,
    /// Category ids.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub categories: Vec<String>,
}

impl Removals {
    /// True when nothing is removed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.zones.is_empty()
            && self.players.is_empty()
            && self.routes.is_empty()
            && self.effects.is_empty()
            && self.categories.is_empty()
    }
}

/// A position: a fixed point in a world, or following an online player.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Locator {
    /// A fixed point. Used as both feet and ear/mouth position.
    Fixed {
        /// Pumpkin world id (`World::get_id`).
        world: String,
        /// `[x, y, z]`.
        pos: [f64; 3],
    },
    /// An online player's live position plus an offset.
    Follow {
        /// The followed player.
        player: Uuid,
        /// Added to the feet and to the eye position.
        #[serde(default)]
        offset: [f64; 3],
    },
}

impl Locator {
    /// A fixed point.
    #[must_use]
    pub fn fixed(world: impl Into<String>, pos: [f64; 3]) -> Self {
        Self::Fixed {
            world: world.into(),
            pos,
        }
    }

    /// Follows a player with no offset.
    #[must_use]
    pub fn follow(player: Uuid) -> Self {
        Self::Follow {
            player,
            offset: [0.0; 3],
        }
    }

    /// Sets the offset of a `follow` locator; no effect on `fixed`.
    #[must_use]
    pub fn offset(mut self, value: [f64; 3]) -> Self {
        if let Self::Follow { offset, .. } = &mut self {
            *offset = value;
        }
        self
    }
}

/// A named isolation domain.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Zone {
    /// Zone id.
    pub id: String,
    /// Members hear proximity audio from outside the zone.
    #[serde(default)]
    pub hears_outside: bool,
    /// Members are heard by proximity outside the zone.
    #[serde(default)]
    pub heard_outside: bool,
    /// Ceiling height for `overhead` routes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ceiling_y: Option<f64>,
    /// Default speaking distance for members.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distance: Option<f64>,
}

impl Zone {
    /// A soundproof zone.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            hears_outside: false,
            heard_outside: false,
            ceiling_y: None,
            distance: None,
        }
    }

    /// Sets `hears_outside`.
    #[must_use]
    pub fn hears_outside(mut self, value: bool) -> Self {
        self.hears_outside = value;
        self
    }

    /// Sets `heard_outside`.
    #[must_use]
    pub fn heard_outside(mut self, value: bool) -> Self {
        self.heard_outside = value;
        self
    }

    /// Sets the ceiling height.
    #[must_use]
    pub fn ceiling_y(mut self, value: f64) -> Self {
        self.ceiling_y = Some(value);
        self
    }

    /// Sets the default speaking distance.
    #[must_use]
    pub fn distance(mut self, value: f64) -> Self {
        self.distance = Some(value);
        self
    }
}

/// Per-player changes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlayerOverride {
    /// The player.
    pub player: Uuid,
    /// Merge priority across plugins.
    #[serde(default)]
    pub priority: i32,
    /// Zone id; none = default zone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone: Option<String>,
    /// Where the player's voice comes from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speak_from: Option<Locator>,
    /// Where the player hears from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen_at: Option<Locator>,
    /// Ignore the server's spectator settings for this speaker.
    #[serde(default)]
    pub spectator_exempt: bool,
    /// Drop all of the player's audio.
    #[serde(default)]
    pub mute: bool,
    /// Deliver nothing to the player.
    #[serde(default)]
    pub deafen: bool,
    /// Scales speaking distance and proximity range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distance_multiplier: Option<f64>,
}

impl PlayerOverride {
    /// An override that changes nothing yet.
    #[must_use]
    pub fn new(player: Uuid) -> Self {
        Self {
            player,
            priority: 0,
            zone: None,
            speak_from: None,
            listen_at: None,
            spectator_exempt: false,
            mute: false,
            deafen: false,
            distance_multiplier: None,
        }
    }

    /// Sets the merge priority.
    #[must_use]
    pub fn priority(mut self, value: i32) -> Self {
        self.priority = value;
        self
    }

    /// Puts the player into a zone.
    #[must_use]
    pub fn zone(mut self, value: impl Into<String>) -> Self {
        self.zone = Some(value.into());
        self
    }

    /// Sets where the player speaks from.
    #[must_use]
    pub fn speak_from(mut self, value: Locator) -> Self {
        self.speak_from = Some(value);
        self
    }

    /// Sets where the player listens at.
    #[must_use]
    pub fn listen_at(mut self, value: Locator) -> Self {
        self.listen_at = Some(value);
        self
    }

    /// Speaks and listens at the same locator.
    #[must_use]
    pub fn body(self, value: Locator) -> Self {
        self.speak_from(value.clone()).listen_at(value)
    }

    /// Sets `spectator_exempt`.
    #[must_use]
    pub fn spectator_exempt(mut self, value: bool) -> Self {
        self.spectator_exempt = value;
        self
    }

    /// Sets `mute`.
    #[must_use]
    pub fn mute(mut self, value: bool) -> Self {
        self.mute = value;
        self
    }

    /// Sets `deafen`.
    #[must_use]
    pub fn deafen(mut self, value: bool) -> Self {
        self.deafen = value;
        self
    }

    /// Sets the distance multiplier.
    #[must_use]
    pub fn distance_multiplier(mut self, value: f64) -> Self {
        self.distance_multiplier = Some(value);
        self
    }
}

/// Who a route applies to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Selector {
    /// Every player.
    All,
    /// One player.
    Player(Uuid),
    /// Any listed player.
    Players(Vec<Uuid>),
    /// Members of one of the caller's zones.
    Zone(String),
    /// Players whose effective position is in this world.
    World(String),
    /// Players within `radius` of a locator.
    Near {
        /// Centre.
        at: Locator,
        /// Radius in blocks.
        radius: f64,
    },
    /// Members of a voice group.
    Group(Uuid),
    /// Any sub-selector matches.
    AnyOf(Vec<Selector>),
    /// Every sub-selector matches.
    AllOf(Vec<Selector>),
    /// The sub-selector does not match.
    Not(Box<Selector>),
}

impl Selector {
    /// `{"player": id}`.
    #[must_use]
    pub fn player(id: Uuid) -> Self {
        Self::Player(id)
    }

    /// `{"zone": id}`.
    #[must_use]
    pub fn zone(id: impl Into<String>) -> Self {
        Self::Zone(id.into())
    }

    /// `{"world": id}`.
    #[must_use]
    pub fn world(id: impl Into<String>) -> Self {
        Self::World(id.into())
    }

    /// `{"near": {"at": locator, "radius": r}}`.
    #[must_use]
    pub fn near(at: Locator, radius: f64) -> Self {
        Self::Near { at, radius }
    }

    /// Both this and `other`.
    #[must_use]
    pub fn and(self, other: Selector) -> Self {
        match self {
            Self::AllOf(mut list) => {
                list.push(other);
                Self::AllOf(list)
            }
            first => Self::AllOf(vec![first, other]),
        }
    }

    /// This or `other`.
    #[must_use]
    pub fn or(self, other: Selector) -> Self {
        match self {
            Self::AnyOf(mut list) => {
                list.push(other);
                Self::AnyOf(list)
            }
            first => Self::AnyOf(vec![first, other]),
        }
    }

    /// The negation.
    #[must_use]
    #[allow(clippy::should_implement_trait)]
    pub fn not(self) -> Self {
        Self::Not(Box::new(self))
    }
}

/// How routed audio is placed for the listener.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum Render {
    /// Attached to the speaker's entity (`PlayerSound`) where valid.
    Entity {},
    /// At an anchor with natural falloff and true direction (`LocationSound`).
    Locational {
        /// Anchor; none = the speaker.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anchor: Option<Locator>,
    },
    /// From straight above the listener, no falloff.
    Overhead {
        /// Absolute ceiling height.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        y: Option<f64>,
        /// Height above the ear when no ceiling is known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height: Option<f64>,
    },
    /// Non-positional (`GroupSound`).
    Static {},
}

impl Default for Render {
    fn default() -> Self {
        Self::Locational { anchor: None }
    }
}

impl Render {
    /// Locational at the speaker.
    #[must_use]
    pub fn locational() -> Self {
        Self::Locational { anchor: None }
    }

    /// Locational at an anchor.
    #[must_use]
    pub fn locational_at(anchor: Locator) -> Self {
        Self::Locational {
            anchor: Some(anchor),
        }
    }

    /// Overhead using the listener's zone ceiling.
    #[must_use]
    pub fn overhead() -> Self {
        Self::Overhead {
            y: None,
            height: None,
        }
    }
}

/// Whether whispered frames are routed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WhisperPolicy {
    /// Whispered frames are not routed.
    #[default]
    Drop,
    /// Whispered frames are routed with the whisper distance as base.
    Relay,
}

fn default_gain() -> f64 {
    1.0
}

fn default_hop() -> u8 {
    1
}

fn is_default_render(render: &Render) -> bool {
    *render == Render::default()
}

/// "Audio of speakers matching `from` is also delivered to listeners
/// matching `to`."
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    /// Route id.
    pub id: String,
    /// Speaker selector.
    pub from: Selector,
    /// Listener selector.
    pub to: Selector,
    /// Placement.
    #[serde(default, skip_serializing_if = "is_default_render")]
    pub render: Render,
    /// `[0, 4]`; `0` suppresses.
    #[serde(default = "default_gain")]
    pub gain: f64,
    /// Attenuation distance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distance: Option<f64>,
    /// Effect id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<String>,
    /// Volume category id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Ordering; higher first.
    #[serde(default)]
    pub priority: i32,
    /// Relay depth tag; lower first among equal priority.
    #[serde(default = "default_hop")]
    pub hop: u8,
    /// Whisper handling.
    #[serde(default)]
    pub whisper: WhisperPolicy,
    /// Also route group-only audio (admin opt-in required).
    #[serde(default)]
    pub include_group_audio: bool,
    /// Also deliver to listeners in ISOLATED groups.
    #[serde(default)]
    pub reach_isolated_groups: bool,
}

impl Route {
    /// A locational route at the speaker with gain 1, priority 0, hop 1.
    #[must_use]
    pub fn new(id: impl Into<String>, from: Selector, to: Selector) -> Self {
        Self {
            id: id.into(),
            from,
            to,
            render: Render::default(),
            gain: 1.0,
            distance: None,
            effect: None,
            category: None,
            priority: 0,
            hop: 1,
            whisper: WhisperPolicy::Drop,
            include_group_audio: false,
            reach_isolated_groups: false,
        }
    }

    /// Sets the render mode.
    #[must_use]
    pub fn render(mut self, value: Render) -> Self {
        self.render = value;
        self
    }

    /// Sets the gain.
    #[must_use]
    pub fn gain(mut self, value: f64) -> Self {
        self.gain = value;
        self
    }

    /// Sets the attenuation distance.
    #[must_use]
    pub fn distance(mut self, value: f64) -> Self {
        self.distance = Some(value);
        self
    }

    /// Sets the effect.
    #[must_use]
    pub fn effect(mut self, value: impl Into<String>) -> Self {
        self.effect = Some(value.into());
        self
    }

    /// Sets the volume category.
    #[must_use]
    pub fn category(mut self, value: impl Into<String>) -> Self {
        self.category = Some(value.into());
        self
    }

    /// Sets the priority.
    #[must_use]
    pub fn priority(mut self, value: i32) -> Self {
        self.priority = value;
        self
    }

    /// Sets the hop tag.
    #[must_use]
    pub fn hop(mut self, value: u8) -> Self {
        self.hop = value;
        self
    }

    /// Sets the whisper policy.
    #[must_use]
    pub fn whisper(mut self, value: WhisperPolicy) -> Self {
        self.whisper = value;
        self
    }

    /// Sets `include_group_audio`.
    #[must_use]
    pub fn include_group_audio(mut self, value: bool) -> Self {
        self.include_group_audio = value;
        self
    }

    /// Sets `reach_isolated_groups`.
    #[must_use]
    pub fn reach_isolated_groups(mut self, value: bool) -> Self {
        self.reach_isolated_groups = value;
        self
    }
}

/// Opus encoder bandwidth cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Bandwidth {
    /// 4 kHz audio band.
    Narrowband,
    /// 6 kHz.
    Mediumband,
    /// 8 kHz.
    Wideband,
    /// 12 kHz.
    Superwideband,
    /// 20 kHz.
    Fullband,
}

fn default_stages() -> u8 {
    2
}

fn default_true() -> bool {
    true
}

/// A DSP preset applied by re-encoding.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Effect {
    /// Effect id.
    pub id: String,
    /// Linear PCM gain.
    #[serde(default = "default_gain")]
    pub gain: f64,
    /// Low-pass cutoff in Hz.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lowpass_hz: Option<f64>,
    /// High-pass cutoff in Hz.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highpass_hz: Option<f64>,
    /// Biquad sections per filter.
    #[serde(default = "default_stages")]
    pub stages: u8,
    /// Encoder bandwidth cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bandwidth: Option<Bandwidth>,
    /// Soft clip after the gain.
    #[serde(default = "default_true")]
    pub soft_clip: bool,
}

impl Effect {
    /// An effect that changes nothing yet.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            gain: 1.0,
            lowpass_hz: None,
            highpass_hz: None,
            stages: 2,
            bandwidth: None,
            soft_clip: true,
        }
    }

    /// The common "muffled through a wall" preset.
    #[must_use]
    pub fn muffled(id: impl Into<String>, cutoff_hz: f64) -> Self {
        Self::new(id)
            .lowpass_hz(cutoff_hz)
            .bandwidth(Bandwidth::Narrowband)
    }

    /// Sets the PCM gain.
    #[must_use]
    pub fn gain(mut self, value: f64) -> Self {
        self.gain = value;
        self
    }

    /// Sets the low-pass cutoff.
    #[must_use]
    pub fn lowpass_hz(mut self, value: f64) -> Self {
        self.lowpass_hz = Some(value);
        self
    }

    /// Sets the high-pass cutoff.
    #[must_use]
    pub fn highpass_hz(mut self, value: f64) -> Self {
        self.highpass_hz = Some(value);
        self
    }

    /// Sets the number of biquad sections.
    #[must_use]
    pub fn stages(mut self, value: u8) -> Self {
        self.stages = value;
        self
    }

    /// Sets the bandwidth cap.
    #[must_use]
    pub fn bandwidth(mut self, value: Bandwidth) -> Self {
        self.bandwidth = Some(value);
        self
    }

    /// Sets `soft_clip`.
    #[must_use]
    pub fn soft_clip(mut self, value: bool) -> Self {
        self.soft_clip = value;
        self
    }
}

/// A client volume category.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Category {
    /// `^[a-z_]{1,16}$`.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Tooltip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl Category {
    /// A category without description.
    #[must_use]
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            description: None,
        }
    }

    /// Sets the description.
    #[must_use]
    pub fn description(mut self, value: impl Into<String>) -> Self {
        self.description = Some(value.into());
        self
    }
}

// ---------------------------------------------------------------------------
// Responses
// ---------------------------------------------------------------------------

/// Stable error codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// Not JSON, not an object, or missing `v`/`op`.
    BadRequest,
    /// `v` is not supported.
    UnsupportedVersion,
    /// Unknown `op`.
    UnknownOp,
    /// Reserved `op`.
    NotImplemented,
    /// The API is disabled in the server config.
    ApiDisabled,
    /// Not allowed for this caller.
    Forbidden,
    /// A field is invalid.
    InvalidArgument,
    /// A configured limit was exceeded.
    LimitExceeded,
    /// `patch` expected another generation.
    GenMismatch,
    /// The caller has no live state.
    NoState,
    /// A category id is taken.
    Conflict,
    /// Server-side failure.
    Internal,
    /// A code this crate does not know (from a newer server).
    #[serde(other)]
    Unknown,
}

impl ErrorCode {
    /// The wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BadRequest => "bad_request",
            Self::UnsupportedVersion => "unsupported_version",
            Self::UnknownOp => "unknown_op",
            Self::NotImplemented => "not_implemented",
            Self::ApiDisabled => "api_disabled",
            Self::Forbidden => "forbidden",
            Self::InvalidArgument => "invalid_argument",
            Self::LimitExceeded => "limit_exceeded",
            Self::GenMismatch => "gen_mismatch",
            Self::NoState => "no_state",
            Self::Conflict => "conflict",
            Self::Internal => "internal",
            Self::Unknown => "unknown",
        }
    }
}

/// An error answer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ApiError {
    /// Stable code.
    pub code: ErrorCode,
    /// Human-readable text.
    pub message: String,
    /// Structured detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl ApiError {
    /// An error without details.
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: None,
        }
    }

    /// Adds details.
    #[must_use]
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for ApiError {}

impl From<DecodeError> for ApiError {
    fn from(error: DecodeError) -> Self {
        Self::new(error.code, error.message)
    }
}

/// Encodes a success response.
#[must_use]
pub fn encode_ok<T: Serialize>(id: Option<u64>, result: &T) -> Vec<u8> {
    let mut map = Map::new();
    map.insert("v".into(), Value::from(PROTOCOL_VERSION));
    if let Some(id) = id {
        map.insert("id".into(), Value::from(id));
    }
    map.insert("ok".into(), Value::Bool(true));
    map.insert(
        "result".into(),
        serde_json::to_value(result).unwrap_or(Value::Null),
    );
    Value::Object(map).to_string().into_bytes()
}

/// Encodes an error response.
#[must_use]
pub fn encode_err(id: Option<u64>, error: &ApiError) -> Vec<u8> {
    let mut map = Map::new();
    map.insert("v".into(), Value::from(PROTOCOL_VERSION));
    if let Some(id) = id {
        map.insert("id".into(), Value::from(id));
    }
    map.insert("ok".into(), Value::Bool(false));
    map.insert(
        "error".into(),
        serde_json::to_value(error).unwrap_or(Value::Null),
    );
    Value::Object(map).to_string().into_bytes()
}

/// Decodes a response into the expected result type, or the server's error.
/// A reply that is not a valid response maps to [`ErrorCode::Internal`].
pub fn decode_response<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, ApiError> {
    let value: Value = serde_json::from_slice(bytes).map_err(|error| {
        ApiError::new(ErrorCode::Internal, format!("invalid response: {error}"))
    })?;
    let ok = value.get("ok").and_then(Value::as_bool);
    match ok {
        Some(true) => {
            let result = value.get("result").cloned().unwrap_or(Value::Null);
            serde_json::from_value(result).map_err(|error| {
                ApiError::new(ErrorCode::Internal, format!("unexpected result: {error}"))
            })
        }
        Some(false) => Err(value
            .get("error")
            .cloned()
            .and_then(|error| serde_json::from_value(error).ok())
            .unwrap_or_else(|| ApiError::new(ErrorCode::Internal, "malformed error response"))),
        None => Err(ApiError::new(
            ErrorCode::Internal,
            "response has no `ok` field",
        )),
    }
}

/// `hello` result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HelloResult {
    /// Protocol the server prefers.
    pub protocol: u32,
    /// All protocol versions accepted.
    pub supported_versions: Vec<u32>,
    /// PumpkinVoice version.
    pub plugin_version: String,
    /// Accepted feature names.
    pub features: Vec<String>,
    /// Transcoder status.
    pub transcode: TranscodeInfo,
    /// Lease bounds.
    pub ttl_ms: TtlInfo,
    /// Configured limits.
    pub limits: Limits,
    /// Whether routes may set `include_group_audio`.
    pub allow_group_audio_routes: bool,
}

impl HelloResult {
    /// True when `features` contains `name`.
    #[must_use]
    pub fn has_feature(&self, name: &str) -> bool {
        self.features.iter().any(|feature| feature == name)
    }
}

/// Transcoder status in `hello`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscodeInfo {
    /// Effects and gains above 1 are applied.
    pub available: bool,
    /// Time budget per server tick.
    pub budget_us_per_tick: u64,
    /// Concurrent codec streams.
    pub max_streams: u32,
}

/// Lease bounds in `hello`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TtlInfo {
    /// Default lease.
    pub default: u64,
    /// Minimum lease.
    pub min: u64,
    /// Maximum lease.
    pub max: u64,
}

/// Configured limits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// Zones per plugin.
    pub max_zones: u32,
    /// Player overrides per plugin.
    pub max_players: u32,
    /// Routes per plugin.
    pub max_routes: u32,
    /// Effects per plugin.
    pub max_effects: u32,
    /// Categories per plugin.
    pub max_categories: u32,
    /// Terms per selector.
    pub max_selector_terms: u32,
    /// Packets planned per frame.
    pub max_deliveries_per_frame: u32,
    /// Request size.
    pub max_message_bytes: u64,
}

/// Result of `set`, `patch` and `heartbeat`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    /// Current generation.
    #[serde(rename = "gen")]
    pub generation: u64,
    /// Time until expiry.
    pub expires_in_ms: u64,
}

/// Result of `clear`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cleared {
    /// Whether there was state to drop.
    pub cleared: bool,
}

/// Result of `get_state`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StateSnapshot {
    /// Current generation.
    #[serde(rename = "gen")]
    pub generation: u64,
    /// Time until expiry.
    pub expires_in_ms: u64,
    /// The normalised state.
    pub state: State,
}

/// Result of `player_state`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlayerStateResult {
    /// Whether the player is online.
    pub found: bool,
    /// The voice state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub player: Option<PlayerVoiceInfo>,
}

/// One player's voice state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayerVoiceInfo {
    /// Player UUID.
    pub uuid: Uuid,
    /// Player name.
    pub name: String,
    /// The client announced the Simple Voice Chat mod.
    pub mod_installed: bool,
    /// The announced compatibility version.
    pub protocol_version: Option<i32>,
    /// The version matches the server.
    pub compatible: bool,
    /// The UDP voice connection is up.
    pub connected: bool,
    /// The player disabled voice chat in the client.
    pub disabled: bool,
    /// Current voice group.
    pub group: Option<Uuid>,
    /// Merged addon mute.
    pub api_muted: bool,
    /// Merged addon deafen.
    pub api_deafened: bool,
}

/// Result of `list_players`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayersResult {
    /// Sorted by UUID.
    pub players: Vec<PlayerVoiceInfo>,
}

/// Voice group type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupType {
    /// Members hear only each other.
    Normal,
    /// Members also take part in proximity chat.
    Open,
    /// Members hear only each other and are not reached by proximity.
    Isolated,
}

/// One voice group.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupInfo {
    /// Group id.
    pub id: Uuid,
    /// Display name.
    pub name: String,
    /// Group type.
    #[serde(rename = "type")]
    pub group_type: GroupType,
    /// Protected by a password.
    pub has_password: bool,
    /// Survives becoming empty.
    pub persistent: bool,
    /// Hidden from listings.
    pub hidden: bool,
    /// Member UUIDs, sorted.
    pub members: Vec<Uuid>,
}

/// Result of `list_groups`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupsResult {
    /// Sorted by id.
    pub groups: Vec<GroupInfo>,
}

/// A registered category in `server_config`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryInfo {
    /// Category id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Tooltip.
    pub description: Option<String>,
    /// Registering plugin; `None` for config categories.
    pub owner: Option<String>,
}

/// Result of `server_config`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ServerConfigResult {
    /// `max_voice_distance`.
    pub max_voice_distance: f64,
    /// `whisper_distance`.
    pub whisper_distance: f64,
    /// Effective broadcast range.
    pub broadcast_range: f64,
    /// `codec`.
    pub codec: String,
    /// `mtu_size`.
    pub mtu_size: i32,
    /// `enable_groups`.
    pub groups_enabled: bool,
    /// `spectator_interaction`.
    pub spectator_interaction: bool,
    /// `spectator_player_possession`.
    pub spectator_player_possession: bool,
    /// Config and runtime categories, sorted by id.
    pub categories: Vec<CategoryInfo>,
}

#[cfg(test)]
mod tests;
