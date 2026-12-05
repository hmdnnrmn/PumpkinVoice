# Changelog

## Unreleased

### Added

- **Addon API** over Pumpkin plugin IPC (protocol v1, `docs/ADDON_API.md`):
  player overrides (speak from / listen at, spectator exemption, addon
  mute/deafen, distance multiplier), zones, routes with exact-gain geometry
  and exactly-once delivery, effects through a pure-Rust Opus transcode with
  a per-tick budget, runtime volume categories, and read-only queries.
  State is namespaced per plugin, limited, and expires without heartbeats.
  Without addon state the audio path is unchanged.
- `pumpkin-voice-api` crate (MIT OR Apache-2.0) with the typed wire format
  for plugins written in Rust.
- Optional `[api]` table in `config.toml`; existing files keep loading.
- `voicechat:remove_category` is sent when a runtime category is withdrawn.

### Changed

- `pumpkin-plugin-api` is pinned to the release tag `0.2.2+26.3-26.60`
  (its v0.1 WIT matches current Pumpkin nightly), instead of following
  `master`. Release 1.2.0 failed to load on current servers ("built against
  a different iteration of the API"); a rebuild with this pin loads.
- The unused direct `wit-bindgen` dependency was removed.
- CI tests, lints and formats the whole workspace.
