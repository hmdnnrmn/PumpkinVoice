# PumpkinVoice addon API (protocol v1)

PumpkinVoice lets other Pumpkin plugins ("addons") shape who hears whom, from
where, and how it sounds. Addons talk to PumpkinVoice through Pumpkin's
plugin IPC (`send_ipc_message("pumpkin_voice", bytes)`) with JSON messages.

The API is **declarative**: an addon describes a small routing *state* (zones,
player overrides, routes, effects, volume categories) and updates it when its
own world changes. PumpkinVoice evaluates that state for every audio frame,
against live player positions, inside its existing UDP routing. Addons never
handle audio frames themselves.

The vocabulary follows the Simple Voice Chat (SVC) server API where it fits:
*entity*, *locational* and *static* sound, *volume categories*, *groups*,
*connections*. Readers who know SVC addons should feel at home; the main
difference is that SVC addons push audio packets imperatively, while this API
asks for rules.

A Rust client crate with all message types lives in
[`pumpkin-voice-api/`](../pumpkin-voice-api). Any plugin, in any language that
can produce JSON, can use the protocol directly; the crate is a convenience.

- [1. Design goals](#1-design-goals)
- [2. Concepts](#2-concepts)
- [3. Transport and governance](#3-transport-and-governance)
- [4. Messages](#4-messages)
- [5. State schema](#5-state-schema)
- [6. Routing semantics](#6-routing-semantics)
- [7. Effects and transcoding](#7-effects-and-transcoding)
- [8. Volume categories](#8-volume-categories)
- [9. Limits and configuration](#9-limits-and-configuration)
- [10. Security and privacy](#10-security-and-privacy)
- [11. Performance](#11-performance)
- [12. Versioning policy](#12-versioning-policy)
- [13. Reserved for v1.x](#13-reserved-for-v1x)
- [14. Worked examples](#14-worked-examples)

---

## 1. Design goals

1. **Zero change when unused.** Without addon state, the audio path is the
   pre-existing code, taken behind one atomic flag check: no extra host calls,
   no allocation, byte-identical packets.
2. **General primitives.** Overrides, zones, routes, effects and categories
   are each useful on their own (a soundproof room needs only a zone; a
   spectator fix needs only an override) and compose for complex topologies.
3. **Control plane only over IPC.** Addons send state on *change* plus a
   heartbeat. Nothing is sent per audio frame. PumpkinVoice resolves selectors
   against live positions itself.
4. **Safe by construction.** State is namespaced per calling plugin, bounded by
   configurable limits, expires when the caller stops heartbeating, and can be
   restricted to an allow-list of plugins. Speak/listen permissions are always
   enforced.
5. **Exact, testable semantics.** Every gain and position below is computed by
   formulas that match the SVC client's playback model, so an addon can predict
   precisely what a listener hears.

## 2. Concepts

| Concept | What it is | Typical use |
| --- | --- | --- |
| **Player override** | Per-player changes: where the player *speaks from*, where they *listen at*, zone membership, exemption from the spectator settings, addon mute/deafen, distance multiplier. | Spectators heard from their body; a "ventriloquist"; an addon-level mute. |
| **Zone** | A named isolation domain. Default proximity audio stays inside a zone. Flags open a zone one way or both ways. A zone can carry a ceiling height and a default voice distance. | Soundproof room, arena, pocket dimension, booth. |
| **Route** | A rule "audio of speakers matching selector A is *also* delivered to listeners matching selector B", with a render mode (entity, locational, overhead, static), gain, distance, effect, category, priority and hop tag. | Public address, radio, a relay through the wall of a pocket dimension. |
| **Effect** | A named DSP preset (gain with soft clip, low-pass, high-pass, Opus bandwidth cap) applied by decoding and re-encoding the speaker's audio once per (speaker, effect). | Muffled, underwater, telephone, megaphone. |
| **Volume category** | A category registered at runtime; the SVC client shows a volume slider per category. Routes can tag their audio with it. | "Radio", "Announcements". |
| **Queries** | Read-only views of players' voice state, groups and the server voice configuration. | Deciding whether to set up routes; showing status. |

"Speaker" means the player whose microphone frame is being routed. "Listener"
or "receiver" means a player who may get it.

## 3. Transport and governance

### 3.1 IPC

- Recipient plugin name: `pumpkin_voice`.
- Request and response bodies are UTF-8 JSON objects. Maximum request size:
  `api.max_message_bytes` (default 1 MiB).
- The IPC call itself always succeeds when PumpkinVoice is loaded: the handler
  returns `Ok(json)` for both successes and API errors, so callers parse one
  shape. An outer `Err(())` from `send_ipc_message` means PumpkinVoice is not
  loaded. An inner `Err(String)` only appears for releases older than this API
  (`"This plugin cannot receive messages."`), which is how an addon detects an
  old PumpkinVoice.
- The calling plugin's identity is the `sender` name supplied by the Pumpkin
  host (the caller's metadata name). It cannot be forged by the message body.
- The handler performs **no host calls** and holds its lock only while
  mutating in-memory state, so calling it from any event handler or task is
  safe and cheap. Any client-visible side effect (category announcements) is
  flushed on PumpkinVoice's next tick.

### 3.2 Envelope

Request:

```json
{ "v": 1, "op": "hello", "id": 7 }
```

- `v` (required, integer): protocol version. v1 servers accept only `1`.
- `op` (required, string): operation name.
- `id` (optional, unsigned integer): echoed in the response; useful for logs.
- Remaining fields depend on `op`. Unknown fields are rejected
  (`invalid_argument`), so typos never silently do nothing.

Success response:

```json
{ "v": 1, "id": 7, "ok": true, "result": { } }
```

Error response:

```json
{ "v": 1, "id": 7, "ok": false,
  "error": { "code": "limit_exceeded", "message": "too many routes: 300 > 256",
             "details": { "limit": "max_routes", "max": 256, "requested": 300 } } }
```

`id` is omitted when the request had none or could not be parsed.

### 3.3 Error codes

Codes are stable; messages are human-readable English and may change.

| Code | Meaning | Caller action |
| --- | --- | --- |
| `bad_request` | Not JSON, not an object, or missing `v`/`op`. | Fix the client. |
| `unsupported_version` | `v` is not supported. `details.supported` lists versions. | Downgrade or stop. |
| `unknown_op` | `op` is not part of v1. | Check `hello.features`. |
| `not_implemented` | `op` is reserved for a later v1.x (§13). | Check `hello.features`. |
| `api_disabled` | `api.enabled = false` in the server config. | Stop; log once. |
| `forbidden` | The caller is not in `api.allowed_plugins`, or the request needs a permission the admin did not grant (`api.allow_group_audio_routes`). | Stop; log once. |
| `invalid_argument` | A field is out of range, an id is malformed, a reference is dangling, or an unknown field was sent. `details.path` points at the field. | Fix the state. |
| `limit_exceeded` | A count exceeds a configured limit. `details` has `limit`, `max`, `requested`. | Reduce the state. |
| `gen_mismatch` | A `patch` named an expected `gen` that is not current. `details.current` is the current generation (0 = no state). | Resend a full `set`. |
| `no_state` | `patch`, `heartbeat` or `get_state` without live state (never set, cleared, or expired, or PumpkinVoice reloaded). | Resend a full `set`. |
| `conflict` | A volume category id is already registered by the config or by another plugin. | Pick another id. |
| `internal` | A server-side failure that is not the caller's fault. | Retry later. |

### 3.4 Namespacing

Every zone, route, effect and category id, and every player override, belongs
to the calling plugin. One plugin can neither see nor change another plugin's
state; selectors and references (`zone`, `effect`) resolve only inside the
caller's own state. Volume category ids are the exception: the SVC client has
one global category list, so category ids are globally unique and first come,
first served (§8).

When several plugins override the same player, the merge rules in §6.2 apply.

### 3.5 Lifetime: generation, TTL, heartbeat

- Each caller has at most one state document. It starts at generation `0`
  (absent).
- `set` replaces the whole document atomically and increments `gen`.
- `patch` applies removals and upserts atomically (all or nothing) and
  increments `gen`. If the request names `gen`, it must equal the current
  generation, otherwise `gen_mismatch`.
- Every successful `set`, `patch` or `heartbeat` refreshes the expiry to
  `now + ttl_ms` (the request's `ttl_ms`, else the previous one, else
  `api.default_ttl_ms`). `ttl_ms` is clamped to `[1000, api.max_ttl_ms]`.
- When the expiry passes (checked every tick), the document is dropped as if
  `clear` had been called. A crashed or unloaded addon therefore leaves nothing
  behind after at most one TTL. Recommended heartbeat: every `ttl_ms / 3`.
- After expiry or a PumpkinVoice reload, `patch`/`heartbeat` answer `no_state`
  and the caller resends `set`. The generation restarts at 1, so a stale patch
  from before always fails `gen_mismatch`.

## 4. Messages

All examples omit `"v": 1` for brevity in the request listings below, but it
is required on the wire.

### 4.1 `hello`

Capability negotiation. Has no side effects and creates no state.

```json
{ "v": 1, "op": "hello" }
```

```json
{ "v": 1, "ok": true, "result": {
  "protocol": 1,
  "supported_versions": [1],
  "plugin_version": "1.2.0",
  "features": ["overrides", "zones", "routes", "effects", "categories", "queries"],
  "transcode": { "available": true, "budget_us_per_tick": 3000, "max_streams": 32 },
  "ttl_ms": { "default": 10000, "min": 1000, "max": 300000 },
  "limits": { "max_zones": 256, "max_players": 1024, "max_routes": 256,
              "max_effects": 16, "max_categories": 8, "max_selector_terms": 256,
              "max_deliveries_per_frame": 512, "max_message_bytes": 1048576 },
  "allow_group_audio_routes": false
} }
```

`features` lists what this server will accept. `effects` is absent when
`api.transcode = false`; routes may still reference effects in that case
(they are stored and validated), but audio is delivered without the effect.

### 4.2 `set`

```json
{ "v": 1, "op": "set", "ttl_ms": 15000, "state": { "zones": [], "players": [], "routes": [],
                                                    "effects": [], "categories": [] } }
```

All `state` lists are optional and default to empty. Result:

```json
{ "gen": 1, "expires_in_ms": 15000 }
```

An empty state is valid and keeps a (harmless) document alive. Use `clear` to
drop it.

### 4.3 `patch`

```json
{ "v": 1, "op": "patch", "gen": 1,
  "remove": { "routes": ["pa-hall"], "players": ["069a79f4-44e9-4726-a5be-fca90e38aaf5"] },
  "upsert": { "routes": [ { "id": "pa-hall", "from": { "player": "…" }, "to": { "world": "lobby" } } ] } }
```

- `remove` lists ids per kind (`zones`, `players`, `routes`, `effects`,
  `categories`); removing an absent id is not an error.
- `upsert` has the same shape as `state`; an entry replaces the entry with the
  same id (player overrides are keyed by `player`).
- Removals apply first, then upserts. The result must pass the same validation
  and limits as `set`; otherwise nothing changes.
- `gen` (optional): expected current generation.

Result: `{ "gen": 2, "expires_in_ms": 15000 }`.

### 4.4 `heartbeat`

```json
{ "v": 1, "op": "heartbeat", "ttl_ms": 15000 }
```

Result: `{ "gen": 2, "expires_in_ms": 15000 }`, or error `no_state`.

### 4.5 `clear`

Drops the caller's whole document (and unregisters its categories).
Result: `{ "cleared": true }` (`false` when there was nothing).

### 4.6 `get_state`

Returns the caller's own document, normalised (defaults filled in):
`{ "gen": 2, "expires_in_ms": 9120, "state": { … } }`, or `no_state`.

### 4.7 `player_state`

```json
{ "v": 1, "op": "player_state", "player": "069a79f4-44e9-4726-a5be-fca90e38aaf5" }
```

```json
{ "found": true, "player": {
  "uuid": "069a79f4-44e9-4726-a5be-fca90e38aaf5", "name": "Steve",
  "mod_installed": true, "protocol_version": 20, "compatible": true,
  "connected": true, "disabled": false,
  "group": "9d2c…", "api_muted": false, "api_deafened": false } }
```

- `mod_installed`: the client sent `voicechat:request_secret` (any version).
- `compatible`: the version equals the one this server speaks (20).
- `connected`: the UDP voice connection is up.
- `disabled`: the player disabled voice chat in the client (SVC's "disabled",
  shown as a crossed-out speaker).
- `api_muted` / `api_deafened`: the merged addon mute/deafen (§6.2).
- `found: false` when the player is not online.

### 4.8 `list_players`

`{ "players": [ <same objects as above> ] }`, sorted by UUID.

### 4.9 `list_groups`

```json
{ "groups": [ { "id": "9d2c…", "name": "Builders", "type": "open",
                "has_password": false, "persistent": false, "hidden": false,
                "members": ["069a…"] } ] }
```

`type` is `normal`, `open` or `isolated`. Passwords are never revealed.

### 4.10 `server_config`

```json
{ "max_voice_distance": 48.0, "whisper_distance": 24.0, "broadcast_range": 49.0,
  "codec": "VOIP", "mtu_size": 1024, "groups_enabled": true,
  "spectator_interaction": false, "spectator_player_possession": false,
  "categories": [ { "id": "radio", "name": "Radio", "description": "…", "owner": null } ] }
```

`broadcast_range` is the effective value (a negative config value already
resolved to `max_voice_distance + 1`). Category `owner` is `null` for config
categories and the plugin name for runtime ones.

## 5. State schema

Identifiers (`zone`, `route`, `effect` ids): 1–64 printable ASCII
characters without spaces (`!` to `~`, so `room:a`, `a>c` and `jar/3` are
fine). UUIDs use the hyphenated form. Positions are `[x, y, z]`
in blocks, finite. Distances and radii are finite and in `(0, 1_000_000]`.

### 5.1 Locator

Where something is. Two forms:

```json
{ "fixed":  { "world": "minecraft:overworld", "pos": [10.5, 64.0, -3.5] } }
{ "follow": { "player": "069a79f4-…", "offset": [0.0, -0.6, 0.0] } }
```

- `fixed`: a point in a world. `world` is the Pumpkin world id
  (`World::get_id()`, the world name, e.g. `world`, `world_nether`, or a
  plugin-created world name). The point is used both as the "feet" position
  (for distances and selectors) and as the "ear/mouth" position (for sound
  geometry).
- `follow`: tracks an online player's live position, plus an optional offset
  (default zero). Feet = the player's position + offset; ear/mouth = the
  player's eye position + offset; world = the player's world.
  A `follow` locator whose player is offline is **unresolvable** (§6.8).
  Following arbitrary non-player entities is reserved until the Pumpkin plugin
  API exposes entity lookup by UUID.

### 5.2 Player override

```json
{ "player": "069a79f4-…",
  "priority": 0,
  "zone": "room-1",
  "speak_from": { "fixed": { "world": "w", "pos": [0, 64, 0] } },
  "listen_at":  { "follow": { "player": "…" } },
  "spectator_exempt": true,
  "mute": false,
  "deafen": false,
  "distance_multiplier": 0.5 }
```

| Field | Default | Meaning |
| --- | --- | --- |
| `player` | required | The player this override applies to. Need not be online. |
| `priority` | `0` | Merge priority across plugins (§6.2). `i32`. |
| `zone` | none | Zone id (of the caller's zones). None = the default zone ("outside"). |
| `speak_from` | none | Where this player's voice comes from (§6.3). |
| `listen_at` | none | Where this player hears from (§6.3). |
| `spectator_exempt` | `false` | Ignore `spectator_interaction` and `spectator_player_possession` for this player as a speaker. |
| `mute` | `false` | Drop all of this player's audio: group, proximity and routes. |
| `deafen` | `false` | Deliver nothing to this player: group, proximity and routes. |
| `distance_multiplier` | none (= 1) | Scales the player's speaking distance and proximity range, `(0, 16]`. |

### 5.3 Zone

```json
{ "id": "room-1", "hears_outside": false, "heard_outside": false,
  "ceiling_y": 118.0, "distance": 16.0 }
```

| Field | Default | Meaning |
| --- | --- | --- |
| `id` | required | Zone id. |
| `hears_outside` | `false` | Members hear proximity audio from speakers outside this zone. |
| `heard_outside` | `false` | Members are heard by proximity outside this zone. |
| `ceiling_y` | none | Ceiling height used by `overhead` routes for listeners in this zone. |
| `distance` | none | Default speaking distance for members, replacing `max_voice_distance` (whisper distance scales proportionally). |

### 5.4 Route

```json
{ "id": "pa",
  "from": { "player": "069a79f4-…" },
  "to": { "world": "lobby" },
  "render": { "mode": "overhead", "height": 3.0 },
  "gain": 0.8,
  "distance": 64.0,
  "effect": "megaphone",
  "category": "announce",
  "priority": 10,
  "hop": 1,
  "whisper": "drop",
  "include_group_audio": false,
  "reach_isolated_groups": false }
```

| Field | Default | Meaning |
| --- | --- | --- |
| `id` | required | Route id. |
| `from` | required | Selector matched against the speaker (§5.5). |
| `to` | required | Selector matched against each candidate listener. |
| `render` | `{"mode":"locational"}` | How the audio is placed (§6.6). |
| `gain` | `1.0` | `[0, 4]`. `≤ 1` is applied exactly through geometry; `> 1` needs transcoding (§7); exactly `0` *suppresses* (§6.5). |
| `distance` | speaker's distance | Attenuation distance `D` sent to the client, `(0, 1e6]`. |
| `effect` | none | Effect id (of the caller's effects). |
| `category` | none | Volume category id (config or registered). |
| `priority` | `0` | Ordering (§6.5). `i32`. |
| `hop` | `1` | Relay depth tag, `1..=32`. Lower hops win ties (§6.5). PumpkinVoice does not chain routes itself. |
| `whisper` | `"drop"` | `"drop"`: whispered frames are not routed. `"relay"`: they are, with whisper distance as the base. |
| `include_group_audio` | `false` | Also route frames of speakers in a NORMAL or ISOLATED group (whose audio normally never leaves the group). Requires `api.allow_group_audio_routes = true`. |
| `reach_isolated_groups` | `false` | Also deliver to listeners in ISOLATED groups. |

### 5.5 Selector

A selector is one of:

| Form | Matches |
| --- | --- |
| `"all"` | Every player. |
| `{"player": "<uuid>"}` | That player. |
| `{"players": ["<uuid>", …]}` | Any listed player. |
| `{"zone": "<id>"}` | Members of the caller's zone. |
| `{"world": "<world id>"}` | Players whose effective position (§6.3) is in that world. |
| `{"near": {"at": <Locator>, "radius": r}}` | Players whose effective position is in the locator's world and within `r` blocks (Euclidean, feet positions). |
| `{"group": "<uuid>"}` | Members of that voice group. |
| `{"any_of": [<sel>, …]}` | Any sub-selector matches. |
| `{"all_of": [<sel>, …]}` | Every sub-selector matches. |
| `{"not": <sel>}` | The sub-selector does not match. |

For `from` the effective position is the speaker's speaking position; for `to`
it is the listener's listening position. Nesting depth is at most 4; the total
number of terms in one selector (each UUID in `players` counts) is at most
`api.max_selector_terms`.

### 5.6 Effect

```json
{ "id": "muffled", "gain": 1.0, "lowpass_hz": 900.0, "highpass_hz": null,
  "stages": 2, "bandwidth": "narrowband", "soft_clip": true }
```

| Field | Default | Meaning |
| --- | --- | --- |
| `gain` | `1.0` | Linear PCM gain, `[0, 8]`. |
| `lowpass_hz` | none | Butterworth low-pass cutoff, `[50, 20000]`. |
| `highpass_hz` | none | Butterworth high-pass cutoff, `[20, 20000]`. |
| `stages` | `2` | Cascaded biquad sections per filter, `1..=4` (12 dB/octave each). |
| `bandwidth` | none (= fullband) | Opus encoder bandwidth cap: `narrowband` (4 kHz), `mediumband`, `wideband` (8 kHz), `superwideband`, `fullband`. |
| `soft_clip` | `true` | Apply Opus's soft clipper after gain, so gains above 1 saturate smoothly. |

Presets that work well: *muffled* = low-pass 900 Hz, 2 stages, narrowband;
*underwater* = low-pass 450 Hz, 3 stages, gain 1.2, narrowband; *telephone* =
high-pass 300 Hz + low-pass 3400 Hz, narrowband; *megaphone* = gain 1.8,
high-pass 500 Hz, wideband.

### 5.7 Volume category

```json
{ "id": "announce", "name": "Announcements", "description": "Public address" }
```

`id` matches `^[a-z_]{1,16}$`; `name` ≤ 16 UTF-16 units; `description`
optional, ≤ 32767 UTF-16 units (the SVC wire limits). Icons are not supported
(the SVC 16×16 icon may come in v1.x).

## 6. Routing semantics

### 6.1 Evaluation order (per microphone frame)

For a microphone frame from speaker `S` (decrypted, rate-limited and checked
for `pumpkin_voice:speak` exactly as before):

0. **Fast path.** If no plugin has state, run the unchanged pre-existing code.
   Everything below applies only while at least one document exists.
1. **Mute.** If `S`'s merged override has `mute`, stop.
2. **Candidates** are the existing eligible receivers (connected, compatible,
   not disabled, not `S`), minus those whose merged override has `deafen`.
   Every candidate gets **at most one packet for this frame** ("served" set).
3. **Group.** If `S` is in a group, every candidate in that group gets the
   unchanged `GroupSound` and is served.
4. **Proximity** (only if `S` has no group or an OPEN group, as before):
   - 4a. Spectator rules, unless `S` is `spectator_exempt`: with
     `spectator_player_possession`, a spectating `S` whose camera is another
     player sends only to that player (unchanged `GroupSound`) and skips 4b;
     with `spectator_interaction`, `S`'s proximity packets are `LocationSound`s
     at `S`'s live eye.
   - 4b. Every unserved candidate `R` that is not in `S`'s group and not in an
     ISOLATED group, passes the zone rule (§6.4), is in the same world as `S`
     (effective positions) and within range (§6.3), is served with a
     proximity packet (§6.3).
5. **Routes**, if `S`'s audio is routable for the route: proximity is allowed
   for `S`, or the route has `include_group_audio`; and the frame is not
   whispered, or the route has `whisper: "relay"`. Routes are tried in the
   order of §6.5. For each route whose `from` matches `S`, every unserved
   candidate `R` that matches `to`, is not in an ISOLATED group (unless
   `reach_isolated_groups`), and for which the render mode yields a packet
   (§6.6), is served with that packet.
6. Each planned delivery is checked against `pumpkin_voice:listen` (with the
   usual cooldown notice) and sent.

Consequences: group members always get group audio and nothing else from `S`;
proximity beats any route of equal or lower priority (§6.5); a route never
sends to the speaker; a listener never gets two copies of one frame.

### 6.2 Merging overrides from several plugins

For each player, the overrides from all plugins are merged per field:

- `mute`, `deafen`, `spectator_exempt`: logical OR.
- `zone`, `speak_from`, `listen_at`, `distance_multiplier`: the value from the
  override with the highest `priority` that sets the field; ties go to the
  plugin whose name sorts first (byte order).

Zone membership refers to the winning plugin's zone. Routes of other plugins
see that player as "not in any of my zones".

### 6.3 Effective positions and proximity geometry

Notation: config `D_max = max_voice_distance`, `D_w = whisper_distance`,
`B = broadcast_range`. For a player `X`:

- Live: world `W(X)`, feet `F(X)` (`Player::get_position`), eye `E(X)`
  (`Entity::get_eye_position`). The SVC client spatialises around its camera,
  which is the live eye, so the **camera** is `C(X) = E(X)`.
- Speaking position of `S`: `speak_from` resolved (world, feet, mouth), else
  (`W(S)`, `F(S)`, `E(S)`).
- Listening position of `R`: `listen_at` resolved (world, feet, ear), else
  (`W(R)`, `F(R)`, `E(R)`).

Speaker scale: `k = (zone(S).distance ?? D_max) / D_max × (distance_multiplier ?? 1)`.

- Speaking distance `D = (whispering ? D_w : D_max) × k`.
- Range `R_range = ((B < 0 ? D_max + 1 : B) max (whispering ? D_w : D_max)) × k`.
  With `k = 1` both equal the pre-existing values exactly.
- Proximity needs `W_speak(S) = W_listen(R)` and
  `|feet_speak(S) − feet_listen(R)| ≤ R_range`.

Proximity packet for `R`:

- Neither `S` has `speak_from` nor `R` has `listen_at`: the unchanged packet —
  `PlayerSound(distance = D, whispering)`, or `LocationSound(E(S), D)` when the
  spectator-interaction rule applies.
- Otherwise: `LocationSound` at `C(R) + (mouth(S) − ear(R))` with distance
  `D`. The client hears it at distance `|mouth(S) − ear(R)|`, in the direction
  of `S` as seen from `R`'s listening position — i.e. *as if `R`'s head were at
  the listening position*. (A `PlayerSound` cannot be used: the client plays
  it at the sender entity it knows, and drops it when that entity is not in its
  world.)

### 6.4 Zone rule

With `Z(S)`, `Z(R)` the merged zones (none = default zone):

proximity is allowed iff `Z(S) = Z(R)`, or
`(Z(S) is none or Z(S).heard_outside) and (Z(R) is none or Z(R).hears_outside)`.

So the default zone behaves exactly as today; a zone with both flags `false`
is soundproof; `hears_outside` only makes a one-way listening booth; both
`true` makes a zone that only changes distance/ceiling. Zones do not change
world or range checks. Routes ignore zones except through `{"zone": …}`
selectors.

### 6.5 Route order and exactly-once

Routes from all plugins form one list, sorted by:

1. `priority`, descending;
2. `hop`, ascending;
3. plugin name, ascending (byte order);
4. position in that plugin's `routes` list, ascending.

Group audio (step 3) and proximity (step 4) are evaluated before the list, so
they win over routes of priority ≤ 0. A route with priority > 0 is evaluated
**before** proximity: candidates it serves are not served again by
proximity. (Formally, proximity is a route with priority 0 that sorts first
among priority-0 routes.)

A route with `gain: 0` is a **suppression rule**: matching candidates are
marked served and get nothing. With a high priority this removes listeners
from proximity ("this person cannot hear that one") without any other effect.

A candidate for which a route's render mode yields no packet (wrong world, out
of range, unresolvable position) is *not* served by that route and stays
available to later routes.

At most `api.max_deliveries_per_frame` packets (group, proximity and route
packets together) are planned per frame while the API is active; the rest
are dropped and counted in a debug log line.

### 6.6 Render modes and exact gain

The SVC client plays positional audio with OpenAL linear attenuation,
reference distance 0: **gain = 1 − min(d, D) / D**, where `d` is the distance
from the client camera to the source position and `D` is the packet distance
(`PositionalAudioUtils.getDistanceVolume`). It drops positional packets with
`d > D + 1`. There is no per-packet volume field, so PumpkinVoice reaches a
target gain `G ∈ [0, 1]` by choosing the source position:

> Source at `C(R) + u · D · (1 − G)` for a unit direction `u` ⇒ the client
> computes `d = D(1 − G)` and plays at gain exactly `G`, from direction `u`.

Let `g = min(gain, 1)`, `D_r = route.distance ?? D` (the speaker's speaking
distance from §6.3), and `ear(R)` the listening ear position.

- **`entity`** — a `PlayerSound(distance = D_r, whispering)` attached to the
  speaker's entity, rendered by the client exactly like normal proximity.
  Valid only if `g = 1`, `S` has no `speak_from`, `R` has no `listen_at`,
  `W(S) = W(R)` and `|E(S) − E(R)| ≤ D_r`. Otherwise the route renders as
  `locational` with the speaker as anchor (and may then fail its world check).
- **`locational`** — `{"mode":"locational","anchor": <Locator>?}`. The anchor
  `A` defaults to the speaker's mouth. Requires `world(A) = W_listen(R)`.
  With `δ = A − ear(R)`, `d = |δ|`: not delivered if `d > D_r`; otherwise the
  target gain is `G = g · (1 − d / D_r)` and the packet is
  `LocationSound(C(R) + (δ/d) · D_r · (1 − G), D_r)` (when `d = 0` the direction
  is straight up). For `g = 1` this is exactly the anchor translated into the
  listener's camera frame; for `g < 1` the direction stays true and the gain is
  exact. Locational routes never cross worlds: to bridge worlds, anchor the
  sound in the *listener's* world (see the radio example).
- **`overhead`** — `{"mode":"overhead","y": f64?, "height": f64?}`. No falloff;
  the sound comes from straight above the listener, at the same gain `G = g`
  wherever the listener is. Height `h = max(Y − ear(R).y, 0.5)` where `Y` is
  `render.y`, else the listener's zone `ceiling_y`; if neither exists,
  `h = render.height ?? 2.0`. Packet: if `G ≥ 0.9999`,
  `LocationSound(C(R), D_r)` (gain 1, no direction); else
  `LocationSound(C(R) + (0, h, 0), h / (1 − G))`, so the source sits at the
  ceiling and the client computes gain `G`. Works across worlds.
- **`static`** — `GroupSound` (non-positional; the client applies only its
  volume sliders). If `g < 1`, it is rendered as `overhead` with `h = 1.0`
  to keep the exact gain. Works across worlds.

Gain above 1 (`gain > 1`) is applied as PCM gain by the transcoder (§7), on
top of the effect's own gain; geometry then uses `g = 1`. Without
transcoding, it is treated as `1`.

### 6.7 Channel ids, sequence numbers, categories, whisper

- Every packet carries the speaker's original sequence number.
- Proximity packets and route packets **without** a category use the speaker's
  UUID as channel id, like today. The client therefore applies its per-player
  volume slider, and a stray duplicate on the same channel would be discarded
  by the client's sequence check.
- Route packets **with** a `category` use the channel id
  `UUIDv5(6f0d1c3e-6a55-4c6b-9a0e-61a3b4c5d7e8, speaker_uuid_bytes ‖ category_id_utf8)`.
  The SVC client uses a known player's per-player volume *instead of* the
  category volume when the channel id is a player UUID, so a distinct channel
  is required for the category slider to work. Trade-off: on that route the
  per-player slider does not apply, and the client may show a separate
  speaking indicator.
- `PlayerSound` keeps the frame's whisper flag; other packet types have none.
  Whispered frames use `whisper_distance` as their base distance everywhere.
- An empty Opus frame (SVC's end-of-transmission marker) is routed like any
  other frame so clients reset their decoders.

### 6.8 Missing players and worlds

- An override for an offline player is kept and applies when they join.
- A `follow` locator whose player is offline is unresolvable:
  - in `speak_from`: the speaker gets group audio only (no proximity, no
    routes);
  - in `listen_at`: the listener gets group audio only;
  - as a route anchor or `near` centre: the route does not deliver / the
    selector does not match.
  This fails closed: an override exists because the live position is wrong
  for the addon's purpose.
- A world that does not exist simply contains nobody; no error is raised.
- A `player`, `players` or `group` selector naming someone offline or a group
  that does not exist matches nobody.

### 6.9 Permissions and visibility

`pumpkin_voice:speak` is checked before anything else; `pumpkin_voice:listen`
is checked for every planned delivery, with the existing cooldown notice.
Vanish/visibility does not mute audio (unchanged); routes follow the same
policy.

## 7. Effects and transcoding

Opus is passed through undecoded unless a delivery needs an effect or a gain
above 1. Then, for that frame:

1. The speaker's frame is **decoded once** (one decoder per speaker).
2. For each distinct `(effect, boost)` among the planned deliveries, the PCM is
   processed — `boost × effect.gain`, high-pass, low-pass (cascaded
   Butterworth biquads, state kept per stream), soft clip — and **encoded
   once** (one encoder per (speaker, effect, boost)), with the server's codec
   application (`codec`), `api.transcode_complexity` and the effect's
   bandwidth cap.
3. Every listener of that combination gets the same re-encoded bytes.

Codec state is created lazily, kept per stream so filters and encoders stay
continuous, reset on an end-of-transmission frame, and evicted after
`api.transcode_idle_ms` without use.

**Budget and graceful degradation.** Transcoding runs on the server tick.
PumpkinVoice measures the time spent per tick; once it exceeds
`api.transcode_budget_us`, or when a new stream would exceed
`api.max_transcode_streams`, further deliveries of that tick fall back to the
original frame (same route, same geometry, no effect). A decode or encode
error also falls back. Audio is never dropped because of the budget.

Implementation: [`opus-pure`](https://crates.io/crates/opus-pure) 0.2.6, a
pure-Rust Opus codec without dependencies (BSD-3-Clause, compatible with
GPL-3.0), which compiles to `wasm32-wasip2` unchanged. Measured cost: see §11.

## 8. Volume categories

Categories in a caller's state are announced to every compatible client
(`voicechat:add_category`) on the next tick, included in the full sync sent to
joining clients, and removed (`voicechat:remove_category`) when the caller
removes them, clears, or expires. Ids are global: registering an id that the
config or another plugin already uses fails with `conflict`. Config
categories cannot be removed through the API. A route may use any category
that exists when the route is validated (config, own, or another plugin's —
the latter only shares the client slider, nothing else).

## 9. Limits and configuration

`config.toml` gains an optional `[api]` table. It is optional so existing
configuration files keep loading unchanged (the rest of the file stays
strict); unknown keys inside `[api]` are still rejected. Defaults:

```toml
[api]
enabled = true                  # false: every request answers api_disabled
allowed_plugins = []            # empty: any plugin; otherwise only these names
max_callers = 16                # plugins with live state at once
max_zones = 256                 # per plugin
max_players = 1024              # player overrides per plugin
max_routes = 256                # per plugin
max_effects = 16                # per plugin
max_categories = 8              # per plugin
max_selector_terms = 256        # per selector
max_deliveries_per_frame = 512  # route + proximity packets per frame
max_message_bytes = 1048576
default_ttl_ms = 10000
max_ttl_ms = 300000
allow_group_audio_routes = false
transcode = true
transcode_budget_us = 3000      # per server tick
max_transcode_streams = 32
transcode_complexity = 2        # Opus encoder complexity 0..=10
transcode_idle_ms = 10000
```

## 10. Security and privacy

What an addon **can** do (with the API enabled and the addon allowed):

- make any player's proximity-eligible audio audible to any other connected
  player, anywhere, at full volume (that is what routes are for);
- stop players from hearing or being heard (zones, mute, deafen, suppression);
- move where a player speaks from or listens at;
- register up to `max_categories` client volume categories.

What an addon **cannot** do:

- read or inject audio, see encryption secrets, or learn players' addresses;
- bypass `pumpkin_voice:speak`/`listen` or the client's own mute, deafen and
  disable;
- route private group audio (NORMAL/ISOLATED groups) unless the admin sets
  `allow_group_audio_routes = true`;
- see or change another plugin's state, or remove config categories;
- reveal group passwords.

Pumpkin plugins are trusted server code, so the API is on by default. Admins
who want to limit eavesdropping-capable plugins set `allowed_plugins`.
`/voicechat status` and the logs never print addon state contents.

## 11. Performance

Measured on the Pumpkin nightly server (`0.2.2+26.3-26.63`, wasm32-wasip2,
two connected fake clients, 250 frames per case; time from the decrypted
microphone frame to the last packet sent, median / p90):

| Case | Per frame |
| --- | --- |
| API unused (the original code path) | 98 µs / 152 µs |
| API active, one overhead route | 125 µs / 240 µs |
| API active, one effected route (muffle, narrowband, complexity 2) | 394 µs / 487 µs |
| … of which decode + filter + encode | 247 µs / 290 µs |

- **Unused API:** one relaxed atomic load per microphone frame and two per
  tick; otherwise the pre-existing code runs (the two "unused" runs above,
  before and after a `clear`, differ only by noise).
- **Active API:** the frame planner runs on a per-frame snapshot. It makes the
  same per-receiver host calls as before (player, world, position), plus the
  eye position for receivers and `follow` lookups when routes or listening
  overrides need them, cached per frame. Selector evaluation is pure and
  bounded by the limits above.
- **Transcoding:** one effected speaker costs about 50 × 0.25 ms = 12 ms of
  CPU per second (≈ 0.6 ms per tick). The default budget of 3000 µs per tick
  therefore covers roughly four or five simultaneously talking effected
  speakers; beyond it, audio degrades to the un-effected route, never to
  silence. Natively the same work takes about 90 µs per frame
  (`benchmark_effected_stream`, an ignored test in `src/addon/transcode.rs`).
- **IPC:** a `set` at the default maximum (1024 overrides, 256 zones, 256
  routes, 106 KB of JSON) takes about 1.5 ms natively (`benchmark_full_set`
  in `src/addon/tests.rs`); it makes no host calls. Use `patch` for
  incremental changes.

## 12. Versioning policy

- The protocol version `v` changes only for incompatible changes. v1 requests
  are valid forever on servers that list `1` in `supported_versions`.
- Compatible additions (new ops, new optional fields, new selectors, new
  render modes, new features) keep `v = 1` and are announced in
  `hello.features`. Because unknown fields are rejected, clients must check
  `features` before using an addition. Feature names added later in v1.x:
  `subscriptions`, `managed_groups`, `audio_player`, `entity_follow`,
  `category_icons`.
- Error codes are stable; new codes may be added, and clients should treat
  unknown codes like `internal`.

## 13. Reserved for v1.x

Not in v1, specified here so the shape is agreed before it is built. Requests
for these ops answer `not_implemented`.

- **Event subscriptions** (`subscribe` / `unsubscribe`, events
  `voice_connected`, `voice_disconnected`, `group_joined`, `group_left`,
  `talking_started`, `talking_stopped`). Delivery would be PumpkinVoice calling
  the subscriber's `handle_ipc_message` from its tick task — a nested guest
  call into another plugin on every event. That needs an agreed backpressure
  and failure policy (queue bound, drop-on-error, unsubscribe on unload)
  first. Until then, `player_state` / `list_players` polled at control-plane
  rate covers the use cases. Talking events would be emitted only on
  transitions, never per frame.
- **Managed groups** (`create_group`, `remove_group`, `set_player_group`,
  including persistent and hidden groups). The state store already supports
  them, but group lifecycle interacts with the client GUI (passwords, the
  "joined group" screen, empty-group cleanup); it deserves its own review.
- **Server-originated audio** (`play_audio`, SVC's `AudioPlayer`). Feeding
  frames over IPC every 20 ms is exactly the per-frame traffic this design
  avoids; the likely shape is uploading a short Opus clip once and playing it
  through a route-like target. Needs a size limit and storage policy.
- **Following non-player entities** (`entity_follow`), pending an entity
  lookup by UUID in the Pumpkin plugin API.
- **Category icons** (`category_icons`): the SVC 16×16 RGBA icon.

## 14. Worked examples

UUIDs are shortened (`P1`, `P2`, …) for readability; on the wire they are full
UUIDs.

### 14.1 Soundproof room

Players inside the recording studio hear each other normally and nobody else.

```json
{ "v": 1, "op": "set", "state": {
  "zones": [ { "id": "studio" } ],
  "players": [ { "player": "P1", "zone": "studio" }, { "player": "P2", "zone": "studio" } ] } }
```

When P3 walks in: `patch` with `upsert.players = [{"player":"P3","zone":"studio"}]`.
When P1 leaves: `patch` with `remove.players = ["P1"]`. A listening booth
(hear the hall, not heard by it) is the same zone with `"hears_outside": true`.

### 14.2 Public address / announcer

The announcer is heard everywhere in the `arena` world, at 80 % volume, from
above, on its own client slider, through a megaphone effect, even by players
who are already nearby (priority 10 beats proximity).

```json
{ "v": 1, "op": "set", "state": {
  "categories": [ { "id": "announce", "name": "Announcer" } ],
  "effects": [ { "id": "megaphone", "gain": 1.6, "highpass_hz": 500.0, "bandwidth": "wideband" } ],
  "routes": [ { "id": "pa", "from": { "player": "P1" }, "to": { "world": "arena" },
                "render": { "mode": "overhead", "height": 6.0 }, "gain": 0.8,
                "effect": "megaphone", "category": "announce", "priority": 10 } ] } }
```

### 14.3 Cross-world radio

Two radios: one at `(0, 70, 0)` in `world`, one at `(100, 40, 5)` in
`world_nether`. Whoever stands within 4 blocks of one radio is heard by
everyone within 24 blocks of the other, from the other radio's position, with
natural falloff and a "telephone" effect.

```json
{ "v": 1, "op": "set", "state": {
  "effects": [ { "id": "radio", "highpass_hz": 300.0, "lowpass_hz": 3400.0, "bandwidth": "narrowband" } ],
  "routes": [
    { "id": "a-to-b",
      "from": { "near": { "at": { "fixed": { "world": "world", "pos": [0, 70, 0] } }, "radius": 4 } },
      "to":   { "near": { "at": { "fixed": { "world": "world_nether", "pos": [100, 40, 5] } }, "radius": 24 } },
      "render": { "mode": "locational", "anchor": { "fixed": { "world": "world_nether", "pos": [100, 40, 5] } } },
      "distance": 24, "effect": "radio" },
    { "id": "b-to-a",
      "from": { "near": { "at": { "fixed": { "world": "world_nether", "pos": [100, 40, 5] } }, "radius": 4 } },
      "to":   { "near": { "at": { "fixed": { "world": "world", "pos": [0, 70, 0] } }, "radius": 24 } },
      "render": { "mode": "locational", "anchor": { "fixed": { "world": "world", "pos": [0, 70, 0] } } },
      "distance": 24, "effect": "radio" } ] } }
```

The anchor is in the **listener's** world, so the locational geometry is
meaningful there.

### 14.4 Spectators heard from their body

A minigame turns dead players into spectators whose camera flies freely, but
who should keep speaking and hearing from where they died (`B1`), unaffected
by the server's spectator settings.

```json
{ "v": 1, "op": "patch", "upsert": { "players": [
  { "player": "P4", "spectator_exempt": true,
    "speak_from": { "fixed": { "world": "world", "pos": [12.5, 65.62, -40.5] } },
    "listen_at":  { "fixed": { "world": "world", "pos": [12.5, 65.62, -40.5] } } } ] } }
```

Players near `B1` hear P4 as a `LocationSound` at `B1`; P4 hears them relative
to `B1` (translated into the camera frame), wherever the camera is.

### 14.5 Pocket dimensions carried by players (nested, multi-hop)

A plugin offers portable "pocket rooms": each room's interior is a region of a
separate world `pockets`, and the room can be carried as an item by a player
or placed as a block. The plugin wants:

- people inside a room hear each other normally and are isolated from other
  rooms (zones);
- people inside are heard by whoever carries the room, quietly and muffled,
  from the carrier's hip; the carrier is heard inside from the ceiling with no
  falloff;
- a placed room is heard by bystanders around the block, and they are heard
  inside;
- rooms can be nested; each wall the sound crosses applies the treatment
  **again** (the muffle and quieting compound per hop); a containment loop
  stops the relay at the point where it would repeat;
- a player looking around as a spectator speaks and hears from their body.

PumpkinVoice knows nothing about rooms. The plugin computes the containment
chain itself (it knows who carries what), cuts loops at the repeat point, and
expresses every hop as a precomputed route with a `hop` tag and the compounded
gain and effect. PumpkinVoice only guarantees the ordering and exactly-once
delivery.

Common definitions in each `set` (per room `R` with ceiling `Y_R`):

```json
"zones": [ { "id": "room:A", "ceiling_y": 118.0 }, { "id": "room:B", "ceiling_y": 118.0 } ],
"effects": [ { "id": "wall1", "lowpass_hz": 1200.0, "stages": 2, "bandwidth": "narrowband" },
             { "id": "wall2", "lowpass_hz": 700.0,  "stages": 2, "bandwidth": "narrowband" },
             { "id": "wall3", "lowpass_hz": 400.0,  "stages": 3, "bandwidth": "narrowband" } ]
```

**Room A carried by player C; occupants O1, O2.**

```json
"players": [ { "player": "O1", "zone": "room:A" }, { "player": "O2", "zone": "room:A" } ],
"routes": [
  { "id": "A>C",  "from": { "zone": "room:A" }, "to": { "player": "C" },
    "render": { "mode": "locational", "anchor": { "follow": { "player": "C", "offset": [0, -0.6, 0] } } },
    "gain": 0.4, "effect": "wall1", "hop": 1 },
  { "id": "C>A",  "from": { "player": "C" }, "to": { "zone": "room:A" },
    "render": { "mode": "overhead" }, "gain": 1.0, "hop": 1 } ]
```

C is outside zone `room:A`, so no proximity crosses the wall; the routes do.
`A>C` uses a `follow` anchor, so the voice follows C's hip as C walks.

**C hands room A to D.** One `patch` replaces both routes (same ids, `C`
replaced by `D`). No other change; the next frame uses D.

**Placed room A at block X in `world`.**

```json
{ "id": "A>X", "from": { "zone": "room:A" },
  "to": { "near": { "at": { "fixed": { "world": "world", "pos": [X] } }, "radius": 48 } },
  "render": { "mode": "locational", "anchor": { "fixed": { "world": "world", "pos": [X] } } },
  "distance": 48, "gain": 0.4, "effect": "wall1", "hop": 1 },
{ "id": "X>A", "from": { "near": { "at": { "fixed": { "world": "world", "pos": [X] } }, "radius": 48 } },
  "to": { "zone": "room:A" }, "render": { "mode": "overhead" }, "hop": 1 }
```

Bystanders hear the room with natural falloff from the block.

**Nested: room B placed inside room A (at point Y in `pockets`, inside zone
`room:A`), A carried by C.** Outward from B, each hop compounds (gain ×0.4,
next muffle level):

```json
{ "id": "B>A", "from": { "zone": "room:B" },
  "to": { "all_of": [ { "zone": "room:A" },
                      { "near": { "at": { "fixed": { "world": "pockets", "pos": [Y] } }, "radius": 48 } } ] },
  "render": { "mode": "locational", "anchor": { "fixed": { "world": "pockets", "pos": [Y] } } },
  "distance": 48, "gain": 0.4, "effect": "wall1", "hop": 1 },
{ "id": "B>C", "from": { "zone": "room:B" }, "to": { "player": "C" },
  "render": { "mode": "locational", "anchor": { "follow": { "player": "C", "offset": [0, -0.6, 0] } } },
  "gain": 0.16, "effect": "wall2", "hop": 2 }
```

Inward, the carrier is heard in A (hop 1) and, one wall further, in B
(hop 2, quieter and muffled); occupants of A near B are heard in B:

```json
{ "id": "C>A", "from": { "player": "C" }, "to": { "zone": "room:A" }, "render": { "mode": "overhead" }, "hop": 1 },
{ "id": "C>B", "from": { "player": "C" }, "to": { "zone": "room:B" }, "render": { "mode": "overhead" },
  "gain": 0.7, "effect": "wall1", "hop": 2 },
{ "id": "A>B", "from": { "all_of": [ { "zone": "room:A" },
                       { "near": { "at": { "fixed": { "world": "pockets", "pos": [Y] } }, "radius": 48 } } ] },
  "to": { "zone": "room:B" }, "render": { "mode": "overhead" }, "hop": 1 }
```

If a loop exists (room A placed inside room B while B is inside A), the
plugin's walk stops at the first repeated room, so no route for the repeating
hop is emitted. Should two routes still reach the same listener (for example
outward hop 1 and inward hop 2 in a ring), the exactly-once rule delivers only
the first in order (lower hop), so nobody hears a frame twice.

**A spectator whose body stays in room A** while the camera follows the
carrier C: the override makes them speak and hear from the body, so A's
occupants hear them by proximity, C hears them through `A>C` exactly once
(C is not in zone `room:A`, so never also by proximity), and they hear C from
A's ceiling:

```json
{ "player": "S1", "zone": "room:A", "spectator_exempt": true,
  "speak_from": { "fixed": { "world": "pockets", "pos": [BODY] } },
  "listen_at":  { "fixed": { "world": "pockets", "pos": [BODY] } } }
```
