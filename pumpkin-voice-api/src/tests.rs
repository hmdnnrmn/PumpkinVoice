//! Golden wire-format tests. The JSON strings here are the contract with
//! PumpkinVoice; changing one is a protocol change.

use super::*;
use serde_json::json;

const P1: Uuid = Uuid::from_u128(0x069a79f4_44e9_4726_a5be_fca90e38aaf5);
const P2: Uuid = Uuid::from_u128(0x61699b2e_d327_4a01_9f1e_0ea8c3f06bc6);

fn round_trip(request: &Request, golden: &str) {
    let encoded = String::from_utf8(request.encode()).unwrap();
    assert_eq!(encoded, golden);
    assert_eq!(&Request::decode(golden.as_bytes()).unwrap(), request);
}

#[test]
fn hello_and_simple_ops_match_golden_json() {
    round_trip(&Request::hello(), r#"{"v":1,"op":"hello"}"#);
    round_trip(
        &Request::hello().with_id(7),
        r#"{"v":1,"op":"hello","id":7}"#,
    );
    round_trip(&Request::clear(), r#"{"v":1,"op":"clear"}"#);
    round_trip(&Request::get_state(), r#"{"v":1,"op":"get_state"}"#);
    round_trip(
        &Request::heartbeat().ttl_ms(9000),
        r#"{"v":1,"op":"heartbeat","ttl_ms":9000}"#,
    );
    round_trip(
        &Request::player_state(P1),
        r#"{"v":1,"op":"player_state","player":"069a79f4-44e9-4726-a5be-fca90e38aaf5"}"#,
    );
    round_trip(&Request::list_players(), r#"{"v":1,"op":"list_players"}"#);
    round_trip(&Request::list_groups(), r#"{"v":1,"op":"list_groups"}"#);
    round_trip(&Request::server_config(), r#"{"v":1,"op":"server_config"}"#);
}

#[test]
fn set_with_every_primitive_matches_golden_json() {
    let state = State {
        zones: vec![Zone::new("room:a").ceiling_y(118.0).distance(16.0)],
        players: vec![
            PlayerOverride::new(P1)
                .zone("room:a")
                .body(Locator::fixed("pockets", [1.5, 100.0, -2.5]))
                .spectator_exempt(true),
        ],
        routes: vec![
            Route::new("a>c", Selector::zone("room:a"), Selector::player(P2))
                .render(Render::locational_at(
                    Locator::follow(P2).offset([0.0, -0.6, 0.0]),
                ))
                .gain(0.4)
                .effect("wall1")
                .hop(1),
            Route::new("c>a", Selector::player(P2), Selector::zone("room:a"))
                .render(Render::overhead()),
        ],
        effects: vec![Effect::muffled("wall1", 1200.0)],
        categories: vec![Category::new("arena", "Arena").description("Voices in the arena")],
    };
    let golden = concat!(
        r#"{"v":1,"op":"set","ttl_ms":15000,"state":{"#,
        r#""zones":[{"id":"room:a","hears_outside":false,"heard_outside":false,"ceiling_y":118.0,"distance":16.0}],"#,
        r#""players":[{"player":"069a79f4-44e9-4726-a5be-fca90e38aaf5","priority":0,"zone":"room:a","#,
        r#""speak_from":{"fixed":{"world":"pockets","pos":[1.5,100.0,-2.5]}},"#,
        r#""listen_at":{"fixed":{"world":"pockets","pos":[1.5,100.0,-2.5]}},"#,
        r#""spectator_exempt":true,"mute":false,"deafen":false}],"#,
        r#""routes":[{"id":"a>c","from":{"zone":"room:a"},"to":{"player":"61699b2e-d327-4a01-9f1e-0ea8c3f06bc6"},"#,
        r#""render":{"mode":"locational","anchor":{"follow":{"player":"61699b2e-d327-4a01-9f1e-0ea8c3f06bc6","offset":[0.0,-0.6,0.0]}}},"#,
        r#""gain":0.4,"effect":"wall1","priority":0,"hop":1,"whisper":"drop","include_group_audio":false,"reach_isolated_groups":false},"#,
        r#"{"id":"c>a","from":{"player":"61699b2e-d327-4a01-9f1e-0ea8c3f06bc6"},"to":{"zone":"room:a"},"#,
        r#""render":{"mode":"overhead"},"gain":1.0,"priority":0,"hop":1,"whisper":"drop","include_group_audio":false,"reach_isolated_groups":false}],"#,
        r#""effects":[{"id":"wall1","gain":1.0,"lowpass_hz":1200.0,"stages":2,"bandwidth":"narrowband","soft_clip":true}],"#,
        r#""categories":[{"id":"arena","name":"Arena","description":"Voices in the arena"}]}}"#,
    );
    round_trip(&Request::set(state).ttl_ms(15_000), golden);
}

#[test]
fn patch_matches_golden_json() {
    let request = Request::patch(
        Removals {
            routes: vec!["old".into()],
            players: vec![P1],
            ..Removals::default()
        },
        State {
            routes: vec![
                Route::new("pa", Selector::player(P1), Selector::world("lobby"))
                    .render(Render::Static {})
                    .category("announce")
                    .priority(10),
            ],
            ..State::default()
        },
    )
    .expect_gen(4);
    let golden = concat!(
        r#"{"v":1,"op":"patch","gen":4,"remove":{"players":["069a79f4-44e9-4726-a5be-fca90e38aaf5"],"routes":["old"]},"#,
        r#""upsert":{"routes":[{"id":"pa","from":{"player":"069a79f4-44e9-4726-a5be-fca90e38aaf5"},"to":{"world":"lobby"},"#,
        r#""render":{"mode":"static"},"gain":1.0,"category":"announce","priority":10,"hop":1,"whisper":"drop","#,
        r#""include_group_audio":false,"reach_isolated_groups":false}]}}"#,
    );
    round_trip(&request, golden);
}

#[test]
fn selectors_cover_every_form() {
    let selector = Selector::All
        .or(Selector::Players(vec![P1, P2]))
        .or(Selector::Group(P1))
        .or(
            Selector::near(Locator::fixed("world", [0.0, 64.0, 0.0]), 8.0)
                .and(Selector::zone("z").not()),
        );
    let value = serde_json::to_value(&selector).unwrap();
    assert_eq!(
        value,
        json!({"any_of": [
            "all",
            {"players": [P1, P2]},
            {"group": P1},
            {"all_of": [
                {"near": {"at": {"fixed": {"world": "world", "pos": [0.0, 64.0, 0.0]}}, "radius": 8.0}},
                {"not": {"zone": "z"}}
            ]}
        ]})
    );
    assert_eq!(serde_json::from_value::<Selector>(value).unwrap(), selector);
}

#[test]
fn defaults_fill_in_when_fields_are_omitted() {
    let request = Request::decode(
        br#"{"v":1,"op":"set","state":{"routes":[{"id":"r","from":"all","to":{"world":"w"}}],
            "effects":[{"id":"e"}],"zones":[{"id":"z"}],"players":[{"player":"069a79f4-44e9-4726-a5be-fca90e38aaf5"}]}}"#,
    )
    .unwrap();
    let RequestBody::Set { ttl_ms, state } = request.body else {
        panic!("expected set");
    };
    assert_eq!(ttl_ms, None);
    assert_eq!(
        state.routes[0],
        Route::new("r", Selector::All, Selector::world("w"))
    );
    assert_eq!(state.effects[0], Effect::new("e"));
    assert_eq!(state.zones[0], Zone::new("z"));
    assert_eq!(state.players[0], PlayerOverride::new(P1));
    // An empty set is valid.
    assert_eq!(
        Request::decode(br#"{"v":1,"op":"set"}"#).unwrap().body,
        RequestBody::Set {
            ttl_ms: None,
            state: State::default()
        }
    );
}

#[test]
fn decoding_reports_the_server_error_codes() {
    let code = |bytes: &[u8]| Request::decode(bytes).unwrap_err().code;
    assert_eq!(code(b"not json"), ErrorCode::BadRequest);
    assert_eq!(code(b"[1]"), ErrorCode::BadRequest);
    assert_eq!(code(br#"{"op":"hello"}"#), ErrorCode::BadRequest);
    assert_eq!(code(br#"{"v":"1","op":"hello"}"#), ErrorCode::BadRequest);
    assert_eq!(code(br#"{"v":1}"#), ErrorCode::BadRequest);
    assert_eq!(
        code(br#"{"v":2,"op":"hello"}"#),
        ErrorCode::UnsupportedVersion
    );
    assert_eq!(code(br#"{"v":1,"op":"dance"}"#), ErrorCode::UnknownOp);
    assert_eq!(
        code(br#"{"v":1,"op":"subscribe"}"#),
        ErrorCode::NotImplemented
    );
    assert_eq!(
        code(br#"{"v":1,"op":"hello","x":1}"#),
        ErrorCode::InvalidArgument
    );
    assert_eq!(
        code(br#"{"v":1,"op":"set","state":{"zones":[{"id":"z","ceilng_y":1}]}}"#),
        ErrorCode::InvalidArgument
    );
    assert_eq!(
        code(br#"{"v":1,"op":"set","state":{"routes":[{"id":"r","from":"all","to":"all","render":{"mode":"sideways"}}]}}"#),
        ErrorCode::InvalidArgument
    );
    let error = Request::decode(br#"{"v":2,"op":"hello","id":9}"#).unwrap_err();
    assert_eq!(error.id, Some(9));
}

#[test]
fn responses_round_trip_and_unknown_codes_are_tolerated() {
    let ok = encode_ok(
        Some(3),
        &Lease {
            generation: 2,
            expires_in_ms: 10_000,
        },
    );
    assert_eq!(
        String::from_utf8(ok.clone()).unwrap(),
        r#"{"v":1,"id":3,"ok":true,"result":{"gen":2,"expires_in_ms":10000}}"#
    );
    assert_eq!(
        decode_response::<Lease>(&ok).unwrap(),
        Lease {
            generation: 2,
            expires_in_ms: 10_000
        }
    );

    let err = encode_err(
        None,
        &ApiError::new(ErrorCode::GenMismatch, "stale").with_details(json!({"current": 5})),
    );
    assert_eq!(
        String::from_utf8(err.clone()).unwrap(),
        r#"{"v":1,"ok":false,"error":{"code":"gen_mismatch","message":"stale","details":{"current":5}}}"#
    );
    let error = decode_response::<Lease>(&err).unwrap_err();
    assert_eq!(error.code, ErrorCode::GenMismatch);
    assert_eq!(error.details, Some(json!({"current": 5})));

    let future = br#"{"v":1,"ok":false,"error":{"code":"quota_spent","message":"later"}}"#;
    assert_eq!(
        decode_response::<Lease>(future).unwrap_err().code,
        ErrorCode::Unknown
    );
    assert_eq!(
        decode_response::<Lease>(b"garbage").unwrap_err().code,
        ErrorCode::Internal
    );
}

#[test]
fn every_error_code_serializes_to_its_wire_name() {
    for code in [
        ErrorCode::BadRequest,
        ErrorCode::UnsupportedVersion,
        ErrorCode::UnknownOp,
        ErrorCode::NotImplemented,
        ErrorCode::ApiDisabled,
        ErrorCode::Forbidden,
        ErrorCode::InvalidArgument,
        ErrorCode::LimitExceeded,
        ErrorCode::GenMismatch,
        ErrorCode::NoState,
        ErrorCode::Conflict,
        ErrorCode::Internal,
    ] {
        assert_eq!(serde_json::to_value(code).unwrap(), json!(code.as_str()));
    }
}

#[test]
fn query_results_match_golden_json() {
    let groups = GroupsResult {
        groups: vec![GroupInfo {
            id: P2,
            name: "Builders".into(),
            group_type: GroupType::Open,
            has_password: false,
            persistent: false,
            hidden: false,
            members: vec![P1],
        }],
    };
    assert_eq!(
        serde_json::to_string(&groups).unwrap(),
        concat!(
            r#"{"groups":[{"id":"61699b2e-d327-4a01-9f1e-0ea8c3f06bc6","name":"Builders","type":"open","#,
            r#""has_password":false,"persistent":false,"hidden":false,"members":["069a79f4-44e9-4726-a5be-fca90e38aaf5"]}]}"#
        )
    );
    let player = PlayerStateResult {
        found: true,
        player: Some(PlayerVoiceInfo {
            uuid: P1,
            name: "Steve".into(),
            mod_installed: true,
            protocol_version: Some(20),
            compatible: true,
            connected: true,
            disabled: false,
            group: None,
            api_muted: false,
            api_deafened: true,
        }),
    };
    assert_eq!(
        serde_json::to_string(&player).unwrap(),
        concat!(
            r#"{"found":true,"player":{"uuid":"069a79f4-44e9-4726-a5be-fca90e38aaf5","name":"Steve","#,
            r#""mod_installed":true,"protocol_version":20,"compatible":true,"connected":true,"disabled":false,"#,
            r#""group":null,"api_muted":false,"api_deafened":true}}"#
        )
    );
    assert_eq!(
        serde_json::to_string(&PlayerStateResult {
            found: false,
            player: None
        })
        .unwrap(),
        r#"{"found":false}"#
    );
}

#[test]
fn category_channel_id_is_stable_and_distinct_from_the_speaker() {
    let channel = category_channel_id(P1, "radio");
    assert_ne!(channel, P1);
    assert_eq!(channel, category_channel_id(P1, "radio"));
    assert_ne!(channel, category_channel_id(P1, "music"));
    assert_ne!(channel, category_channel_id(P2, "radio"));
    assert_eq!(channel.get_version_num(), 5);
    // Pinned (computed independently with Python's hashlib) so that clients
    // and server agree forever.
    assert_eq!(channel.to_string(), "e31993f3-3262-5e93-a6d1-d8a39a984374");
}
