# pumpkin-voice-api

Wire types and helpers for the [PumpkinVoice](https://github.com/hmdnnrmn/PumpkinVoice)
addon API: the JSON-over-IPC protocol (v1) that lets other Pumpkin plugins add
zones, player overrides, routes, effects and volume categories to Simple Voice
Chat on a Pumpkin server.

The protocol is specified in [`docs/ADDON_API.md`](../docs/ADDON_API.md). This
crate has no dependency on Pumpkin or on PumpkinVoice, so any plugin can use it:

```toml
[dependencies]
pumpkin-voice-api = { git = "https://github.com/hmdnnrmn/PumpkinVoice", package = "pumpkin-voice-api" }
```

```rust,ignore
use pumpkin_plugin_api::ipc::send_ipc_message;
use pumpkin_voice_api::*;

let reply = send_ipc_message(PLUGIN_NAME, &Request::hello().encode());
match reply {
    Err(()) => { /* PumpkinVoice is not installed */ }
    Ok(Err(_)) => { /* PumpkinVoice is older than the addon API */ }
    Ok(Ok(bytes)) => {
        let hello: HelloResult = decode_response(&bytes)?;
        if hello.has_feature("routes") { /* … */ }
    }
}
```

Licensed under either of MIT or Apache-2.0, at your option, so plugins under
any license can depend on it. (PumpkinVoice itself is GPL-3.0.)
