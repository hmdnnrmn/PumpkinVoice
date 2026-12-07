//! In-process tests of the IPC surface (request bytes in, response bytes out).

use super::*;
use std::time::Duration;

use crate::config::ApiConfig;
use crate::state::Group;
use uuid::Uuid;

const PLAYER: Uuid = Uuid::from_u128(0x42);

fn api_with(config: &VoicechatConfig) -> AddonApi {
    AddonApi::new(Arc::new(StateManager::from_config(config)), config)
}

fn call(
    api: &AddonApi,
    config: &VoicechatConfig,
    sender: &str,
    request: &str,
    now: Instant,
) -> Value {
    let mut logs = Vec::new();
    let bytes = api.respond(sender, request.as_bytes(), config, now, &mut logs);
    serde_json::from_slice(&bytes).unwrap()
}

fn error_code(response: &Value) -> &str {
    response["error"]["code"].as_str().unwrap_or("<ok>")
}

#[test]
fn hello_announces_protocol_features_and_limits() {
    let config = VoicechatConfig::default();
    let api = api_with(&config);
    let response = call(
        &api,
        &config,
        "Addon",
        r#"{"v":1,"op":"hello","id":1}"#,
        Instant::now(),
    );
    assert_eq!(response["ok"], json!(true));
    assert_eq!(response["id"], json!(1));
    let hello: HelloResult = serde_json::from_value(response["result"].clone()).unwrap();
    assert_eq!(hello.protocol, 1);
    assert!(hello.has_feature("routes") && hello.has_feature("effects"));
    assert_eq!(hello.limits.max_routes, 256);
    assert!(!api.is_active(), "hello creates no state");

    let no_transcode = VoicechatConfig {
        api: ApiConfig {
            transcode: false,
            ..ApiConfig::default()
        },
        ..VoicechatConfig::default()
    };
    let response = call(
        &api,
        &no_transcode,
        "Addon",
        r#"{"v":1,"op":"hello"}"#,
        Instant::now(),
    );
    let hello: HelloResult = serde_json::from_value(response["result"].clone()).unwrap();
    assert!(!hello.has_feature("effects"));
    assert!(!hello.transcode.available);
}

#[test]
fn governance_rejects_disabled_unlisted_and_oversized_requests() {
    let base = VoicechatConfig::default();
    let api = api_with(&base);
    let now = Instant::now();
    let disabled = VoicechatConfig {
        api: ApiConfig {
            enabled: false,
            ..ApiConfig::default()
        },
        ..VoicechatConfig::default()
    };
    assert_eq!(
        error_code(&call(&api, &disabled, "A", r#"{"v":1,"op":"hello"}"#, now)),
        "api_disabled"
    );
    let listed = VoicechatConfig {
        api: ApiConfig {
            allowed_plugins: vec!["Good".into()],
            max_message_bytes: 2048,
            ..ApiConfig::default()
        },
        ..VoicechatConfig::default()
    };
    assert_eq!(
        error_code(&call(&api, &listed, "Evil", r#"{"v":1,"op":"hello"}"#, now)),
        "forbidden"
    );
    assert_eq!(
        error_code(&call(&api, &listed, "Good", r#"{"v":1,"op":"hello"}"#, now)),
        "<ok>"
    );
    let big = format!(r#"{{"v":1,"op":"hello","pad":"{}"}}"#, "x".repeat(4096));
    assert_eq!(
        error_code(&call(&api, &listed, "Good", &big, now)),
        "limit_exceeded"
    );
    // Decoding errors echo the id when it could be read.
    let response = call(&api, &base, "A", r#"{"v":7,"op":"hello","id":5}"#, now);
    assert_eq!(error_code(&response), "unsupported_version");
    assert_eq!(response["id"], json!(5));
    assert_eq!(error_code(&call(&api, &base, "A", "{", now)), "bad_request");
    assert_eq!(
        error_code(&call(&api, &base, "A", r#"{"v":1,"op":"play_audio"}"#, now)),
        "not_implemented"
    );
}

#[test]
fn set_patch_and_clear_toggle_the_fast_path() {
    let config = VoicechatConfig::default();
    let api = api_with(&config);
    let now = Instant::now();
    let set = format!(
        r#"{{"v":1,"op":"set","state":{{"zones":[{{"id":"room"}}],"players":[{{"player":"{PLAYER}","zone":"room"}}]}}}}"#
    );
    let response = call(&api, &config, "Addon", &set, now);
    assert_eq!(
        response["result"],
        json!({"gen": 1, "expires_in_ms": 10000})
    );
    assert!(api.is_active());
    assert_eq!(api.table().override_of(&PLAYER).unwrap().zone, Some(0));

    let stale = call(
        &api,
        &config,
        "Addon",
        r#"{"v":1,"op":"patch","gen":7}"#,
        now,
    );
    assert_eq!(error_code(&stale), "gen_mismatch");
    assert_eq!(stale["error"]["details"]["current"], json!(1));

    let patch = format!(r#"{{"v":1,"op":"patch","gen":1,"remove":{{"players":["{PLAYER}"]}}}}"#);
    assert_eq!(
        call(&api, &config, "Addon", &patch, now)["result"]["gen"],
        json!(2)
    );
    // Only a zone left: nothing can change routing, so the fast path is back.
    assert!(!api.is_active());

    let state = call(&api, &config, "Addon", r#"{"v":1,"op":"get_state"}"#, now);
    assert_eq!(
        state["result"]["state"],
        json!({"zones": [{"id": "room", "hears_outside": false, "heard_outside": false}]})
    );

    assert_eq!(
        call(&api, &config, "Addon", r#"{"v":1,"op":"clear"}"#, now)["result"],
        json!({"cleared": true})
    );
    assert_eq!(
        call(&api, &config, "Addon", r#"{"v":1,"op":"clear"}"#, now)["result"],
        json!({"cleared": false})
    );
    assert_eq!(
        error_code(&call(
            &api,
            &config,
            "Addon",
            r#"{"v":1,"op":"heartbeat"}"#,
            now
        )),
        "no_state"
    );
}

#[test]
fn leases_expire_on_tick_and_heartbeats_extend_them() {
    let config = VoicechatConfig::default();
    let api = api_with(&config);
    let t0 = Instant::now();
    let set = format!(
        r#"{{"v":1,"op":"set","ttl_ms":2000,"state":{{"players":[{{"player":"{PLAYER}","mute":true}}]}}}}"#
    );
    call(&api, &config, "Addon", &set, t0);
    assert!(api.is_active());
    assert!(
        api.tick(t0 + Duration::from_millis(1500))
            .expired
            .is_empty()
    );
    call(
        &api,
        &config,
        "Addon",
        r#"{"v":1,"op":"heartbeat"}"#,
        t0 + Duration::from_millis(1500),
    );
    assert!(
        api.tick(t0 + Duration::from_millis(3000))
            .expired
            .is_empty()
    );
    let output = api.tick(t0 + Duration::from_millis(3500));
    assert_eq!(output.expired, vec!["Addon".to_string()]);
    assert!(!api.is_active());
    assert!(api.table().override_of(&PLAYER).is_none());
    // Nothing left to do afterwards.
    assert!(api.tick(t0 + Duration::from_secs(60)).expired.is_empty());
}

#[test]
fn categories_are_announced_synced_and_withdrawn() {
    let config = VoicechatConfig::default();
    let api = api_with(&config);
    let now = Instant::now();
    call(
        &api,
        &config,
        "Addon",
        r#"{"v":1,"op":"set","state":{"categories":[{"id":"arena","name":"Arena"}]}}"#,
        now,
    );
    // A category alone does not leave the fast path.
    assert!(!api.is_active());
    let arena = VolumeCategory {
        id: "arena".into(),
        name: "Arena".into(),
        description: None,
    };
    assert_eq!(
        api.tick(now).category_changes,
        vec![CategoryChange::Add(arena.clone())]
    );
    assert!(api.tick(now).category_changes.is_empty());
    assert!(api.state_manager.get_categories_sync().contains(&arena));

    let conflict = call(
        &api,
        &config,
        "Other",
        r#"{"v":1,"op":"set","state":{"categories":[{"id":"arena","name":"Mine"}]}}"#,
        now,
    );
    assert_eq!(error_code(&conflict), "conflict");
    let config_conflict = call(
        &api,
        &config,
        "Other",
        r#"{"v":1,"op":"set","state":{"categories":[{"id":"radio","name":"Mine"}]}}"#,
        now,
    );
    assert_eq!(error_code(&config_conflict), "conflict");

    let server = call(
        &api,
        &config,
        "Other",
        r#"{"v":1,"op":"server_config"}"#,
        now,
    );
    let categories = &server["result"]["categories"];
    assert_eq!(categories[0]["id"], json!("arena"));
    assert_eq!(categories[0]["owner"], json!("Addon"));
    assert_eq!(categories[1]["id"], json!("radio"));
    assert_eq!(categories[1]["owner"], Value::Null);
    assert_eq!(server["result"]["broadcast_range"], json!(49.0));

    call(&api, &config, "Addon", r#"{"v":1,"op":"clear"}"#, now);
    assert_eq!(
        api.tick(now).category_changes,
        vec![CategoryChange::Remove("arena".into())]
    );
    assert!(!api.state_manager.get_categories_sync().contains(&arena));
}

#[test]
fn queries_report_voice_state_groups_and_addon_flags() {
    let config = VoicechatConfig::default();
    let api = api_with(&config);
    let now = Instant::now();
    let manager = &api.state_manager;
    manager.add_player_sync(PLAYER, "Steve".into());
    manager.set_client_compatibility_sync(&PLAYER, 20);
    let address = "127.0.0.1:30000".parse().unwrap();
    manager.authenticate_voice_sync(&PLAYER, address);
    manager.mark_voice_connected_sync(&PLAYER, address);
    let group = Group {
        id: Uuid::from_u128(0x9),
        name: "Builders".into(),
        password: Some("secret".into()),
        persistent: false,
        hidden: false,
        group_type: GroupType::Open,
    };
    manager.create_group_for_player_sync(&PLAYER, group.clone());
    call(
        &api,
        &config,
        "Addon",
        &format!(
            r#"{{"v":1,"op":"set","state":{{"players":[{{"player":"{PLAYER}","deafen":true}}]}}}}"#
        ),
        now,
    );

    let response = call(
        &api,
        &config,
        "Q",
        &format!(r#"{{"v":1,"op":"player_state","player":"{PLAYER}"}}"#),
        now,
    );
    assert_eq!(
        response["result"],
        json!({"found": true, "player": {
            "uuid": PLAYER, "name": "Steve", "mod_installed": true, "protocol_version": 20,
            "compatible": true, "connected": true, "disabled": false, "group": group.id,
            "api_muted": false, "api_deafened": true}})
    );
    let missing = call(
        &api,
        &config,
        "Q",
        r#"{"v":1,"op":"player_state","player":"00000000-0000-0000-0000-000000000001"}"#,
        now,
    );
    assert_eq!(missing["result"], json!({"found": false}));
    let players = call(&api, &config, "Q", r#"{"v":1,"op":"list_players"}"#, now);
    assert_eq!(players["result"]["players"].as_array().unwrap().len(), 1);
    let groups = call(&api, &config, "Q", r#"{"v":1,"op":"list_groups"}"#, now);
    assert_eq!(
        groups["result"]["groups"],
        json!([{"id": group.id, "name": "Builders", "type": "open", "has_password": true,
                "persistent": false, "hidden": false, "members": [PLAYER]}])
    );
}

#[test]
fn an_unused_api_stays_on_the_fast_path() {
    let config = VoicechatConfig::default();
    let api = api_with(&config);
    assert!(!api.is_active());
    assert!(!api.needs_tick());
    assert!(api.table().is_inert());
    // Queries and hello never create state.
    let now = Instant::now();
    for request in [
        r#"{"v":1,"op":"hello"}"#,
        r#"{"v":1,"op":"list_players"}"#,
        r#"{"v":1,"op":"server_config"}"#,
        r#"{"v":1,"op":"heartbeat"}"#,
        r#"{"v":1,"op":"bogus"}"#,
    ] {
        call(&api, &config, "Addon", request, now);
    }
    assert!(!api.is_active());
    assert!(!api.needs_tick());
    // A state that cannot change routing (zones without members, categories)
    // keeps the audio fast path; only the lease bookkeeping runs per tick.
    call(
        &api,
        &config,
        "Addon",
        r#"{"v":1,"op":"set","state":{"zones":[{"id":"empty"}]}}"#,
        now,
    );
    assert!(!api.is_active());
    assert!(api.needs_tick());
    call(&api, &config, "Addon", r#"{"v":1,"op":"clear"}"#, now);
    assert!(!api.needs_tick());
}

/// Cost of a full `set` at the default limits (parse, validate, compile).
/// `cargo test --release --target x86_64-unknown-linux-gnu benchmark_full_set
/// -- --ignored --nocapture`
#[test]
#[ignore = "manual microbenchmark"]
fn benchmark_full_set() {
    let config = VoicechatConfig::default();
    let api = api_with(&config);
    let players: Vec<Value> = (0..1024u128)
        .map(|n| json!({"player": Uuid::from_u128(n), "zone": format!("z{}", n % 256)}))
        .collect();
    let zones: Vec<Value> = (0..256)
        .map(|n| json!({"id": format!("z{n}"), "ceiling_y": 100.0}))
        .collect();
    let routes: Vec<Value> = (0..256u128)
        .map(|n| {
            json!({"id": format!("r{n}"), "from": {"zone": format!("z{n}")},
                   "to": {"player": Uuid::from_u128(n)}, "render": {"mode": "overhead"}, "hop": 1})
        })
        .collect();
    let request = json!({"v": 1, "op": "set", "state": {"zones": zones, "players": players, "routes": routes}})
        .to_string();
    let started = Instant::now();
    let runs = 50;
    for _ in 0..runs {
        assert_eq!(
            error_code(&call(&api, &config, "Addon", &request, Instant::now())),
            "<ok>"
        );
    }
    eprintln!(
        "full_set bytes={} us_per_set={:.0}",
        request.len(),
        started.elapsed().as_secs_f64() * 1e6 / f64::from(runs)
    );
}
