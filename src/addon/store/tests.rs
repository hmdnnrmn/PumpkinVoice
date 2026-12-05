use super::*;
use api::{Category, Effect, PlayerOverride, Removals, Route, Selector as S, State, Zone};
use uuid::Uuid;

const P: Uuid = Uuid::from_u128(1);

fn config() -> ApiConfig {
    ApiConfig::default()
}

fn ctx(config: &ApiConfig) -> Context<'_> {
    Context {
        config,
        config_categories: &CONFIG_CATEGORIES,
    }
}

static CONFIG_CATEGORIES: std::sync::LazyLock<Vec<String>> =
    std::sync::LazyLock::new(|| vec!["radio".to_string()]);

fn room_state() -> State {
    State {
        zones: vec![Zone::new("room")],
        players: vec![PlayerOverride::new(P).zone("room")],
        routes: vec![Route::new("r", S::zone("room"), S::All)],
        ..State::default()
    }
}

fn code(result: Result<Lease, ApiError>) -> ErrorCode {
    result.unwrap_err().code
}

#[test]
fn set_patch_heartbeat_and_clear_track_generation_and_lease() {
    let config = config();
    let ctx = ctx(&config);
    let mut store = Store::default();
    let t0 = Instant::now();

    let lease = store.set("a", Some(5000), room_state(), &ctx, t0).unwrap();
    assert_eq!(
        lease,
        Lease {
            generation: 1,
            expires_in_ms: 5000
        }
    );

    let lease = store
        .patch(
            "a",
            Some(1),
            None,
            &Removals {
                routes: vec!["r".into()],
                ..Removals::default()
            },
            State {
                routes: vec![Route::new("r2", S::All, S::zone("room"))],
                ..State::default()
            },
            &ctx,
            t0 + Duration::from_secs(1),
        )
        .unwrap();
    // The previous TTL is kept when none is given.
    assert_eq!(
        lease,
        Lease {
            generation: 2,
            expires_in_ms: 5000
        }
    );
    let snapshot = store.snapshot("a", t0 + Duration::from_secs(2)).unwrap();
    assert_eq!(snapshot.generation, 2);
    assert_eq!(snapshot.expires_in_ms, 4000);
    assert_eq!(snapshot.state.routes.len(), 1);
    assert_eq!(snapshot.state.routes[0].id, "r2");

    // A stale generation is refused and changes nothing.
    let stale = store.patch(
        "a",
        Some(1),
        None,
        &Removals::default(),
        State::default(),
        &ctx,
        t0,
    );
    let error = stale.unwrap_err();
    assert_eq!(error.code, ErrorCode::GenMismatch);
    assert_eq!(error.details, Some(json!({"current": 2})));

    let lease = store
        .heartbeat("a", Some(60_000), &config, t0 + Duration::from_secs(3))
        .unwrap();
    assert_eq!(
        lease,
        Lease {
            generation: 2,
            expires_in_ms: 60_000
        }
    );

    let lease = store.set("a", None, State::default(), &ctx, t0).unwrap();
    assert_eq!(lease.generation, 3);
    assert_eq!(lease.expires_in_ms, 60_000);

    assert!(store.clear("a"));
    assert!(!store.clear("a"));
    assert!(store.is_empty());
    assert_eq!(
        code(store.heartbeat("a", None, &config, t0)),
        ErrorCode::NoState
    );
    assert_eq!(
        code(store.patch(
            "a",
            None,
            None,
            &Removals::default(),
            State::default(),
            &ctx,
            t0
        )),
        ErrorCode::NoState
    );
    // After clearing, generations start again, so old patches always fail.
    assert_eq!(
        store
            .set("a", None, State::default(), &ctx, t0)
            .unwrap()
            .generation,
        1
    );
}

#[test]
fn ttl_is_clamped_and_expired_documents_are_dropped() {
    let config = config();
    let ctx = ctx(&config);
    let mut store = Store::default();
    let t0 = Instant::now();
    assert_eq!(
        store
            .set("a", Some(1), State::default(), &ctx, t0)
            .unwrap()
            .expires_in_ms,
        1000
    );
    assert_eq!(
        store
            .set("b", Some(u64::MAX), State::default(), &ctx, t0)
            .unwrap()
            .expires_in_ms,
        300_000
    );
    assert_eq!(
        store
            .set("c", None, State::default(), &ctx, t0)
            .unwrap()
            .expires_in_ms,
        10_000
    );
    assert_eq!(store.next_expiry(), Some(t0 + Duration::from_millis(1000)));

    assert!(store.expire(t0 + Duration::from_millis(999)).is_empty());
    assert_eq!(
        store.expire(t0 + Duration::from_millis(1000)),
        vec!["a".to_string()]
    );
    assert_eq!(
        store.expire(t0 + Duration::from_secs(20)),
        vec!["c".to_string()]
    );
    assert_eq!(
        store.states().map(|(name, _)| name).collect::<Vec<_>>(),
        vec!["b"]
    );
}

#[test]
fn state_is_namespaced_per_plugin() {
    let config = config();
    let ctx = ctx(&config);
    let mut store = Store::default();
    let t0 = Instant::now();
    store.set("a", None, room_state(), &ctx, t0).unwrap();
    // "b" cannot reference "a"'s zone, and its own `room` is independent.
    let foreign = State {
        routes: vec![Route::new("r", S::zone("room"), S::All)],
        ..State::default()
    };
    assert_eq!(
        code(store.set("b", None, foreign, &ctx, t0)),
        ErrorCode::InvalidArgument
    );
    store.set("b", None, room_state(), &ctx, t0).unwrap();
    store.clear("b");
    assert_eq!(store.snapshot("a", t0).unwrap().state, room_state());
    assert_eq!(
        code(Err(store.snapshot("b", t0).unwrap_err())),
        ErrorCode::NoState
    );
}

#[test]
fn limits_are_enforced_per_plugin_and_for_callers() {
    let config = ApiConfig {
        max_routes: 2,
        max_callers: 2,
        max_selector_terms: 3,
        ..ApiConfig::default()
    };
    let ctx = ctx(&config);
    let mut store = Store::default();
    let t0 = Instant::now();
    let routes = |count: usize| State {
        routes: (0..count)
            .map(|index| Route::new(format!("r{index}"), S::All, S::All))
            .collect(),
        ..State::default()
    };
    store.set("a", None, routes(2), &ctx, t0).unwrap();
    let error = store.set("a", None, routes(3), &ctx, t0).unwrap_err();
    assert_eq!(error.code, ErrorCode::LimitExceeded);
    assert_eq!(
        error.details,
        Some(json!({"limit": "max_routes", "max": 2, "requested": 3}))
    );
    // A failed patch leaves the previous state untouched.
    let upsert = State {
        routes: vec![Route::new("extra", S::All, S::All)],
        ..State::default()
    };
    assert_eq!(
        code(store.patch("a", None, None, &Removals::default(), upsert, &ctx, t0)),
        ErrorCode::LimitExceeded
    );
    assert_eq!(store.snapshot("a", t0).unwrap().generation, 1);

    store.set("b", None, State::default(), &ctx, t0).unwrap();
    assert_eq!(
        code(store.set("c", None, State::default(), &ctx, t0)),
        ErrorCode::LimitExceeded
    );
    // An existing caller may still replace its state.
    store.set("b", None, State::default(), &ctx, t0).unwrap();

    let terms = State {
        routes: vec![Route::new(
            "big",
            S::Players(vec![P, Uuid::from_u128(2), Uuid::from_u128(3)]).or(S::All),
            S::All,
        )],
        ..State::default()
    };
    assert_eq!(
        code(store.set("a", None, terms, &ctx, t0)),
        ErrorCode::LimitExceeded
    );
}

#[test]
fn invalid_values_report_their_path() {
    let config = config();
    let ctx = ctx(&config);
    let store_with = |state: State| {
        let mut store = Store::default();
        store
            .set("a", None, state, &ctx, Instant::now())
            .unwrap_err()
    };
    let cases: Vec<(State, &str)> = vec![
        (
            State {
                routes: vec![Route::new("r", S::All, S::All).gain(4.5)],
                ..State::default()
            },
            "routes[0].gain",
        ),
        (
            State {
                routes: vec![Route::new("r", S::All, S::All).gain(f64::NAN)],
                ..State::default()
            },
            "routes[0].gain",
        ),
        (
            State {
                routes: vec![Route::new("bad id", S::All, S::All)],
                ..State::default()
            },
            "routes[0].id",
        ),
        (
            State {
                routes: vec![
                    Route::new("r", S::All, S::All),
                    Route::new("r", S::All, S::All),
                ],
                ..State::default()
            },
            "routes[1].id",
        ),
        (
            State {
                routes: vec![Route::new("r", S::All, S::All).hop(0)],
                ..State::default()
            },
            "routes[0].hop",
        ),
        (
            State {
                routes: vec![Route::new("r", S::All, S::All).effect("missing")],
                ..State::default()
            },
            "routes[0].effect",
        ),
        (
            State {
                routes: vec![Route::new("r", S::All, S::All).category("music")],
                ..State::default()
            },
            "routes[0].category",
        ),
        (
            State {
                routes: vec![Route::new(
                    "r",
                    S::All,
                    S::near(api::Locator::fixed("w", [0.0, f64::INFINITY, 0.0]), 4.0),
                )],
                ..State::default()
            },
            "routes[0].to.near.at.fixed.pos",
        ),
        (
            State {
                routes: vec![Route::new("r", S::All, S::AnyOf(vec![]))],
                ..State::default()
            },
            "routes[0].to",
        ),
        (
            State {
                routes: vec![Route::new("r", S::All.not().not().not().not(), S::All)],
                ..State::default()
            },
            "routes[0].from.not.not.not.not",
        ),
        (
            State {
                players: vec![PlayerOverride::new(P).distance_multiplier(0.0)],
                ..State::default()
            },
            "players[0].distance_multiplier",
        ),
        (
            State {
                players: vec![PlayerOverride::new(P), PlayerOverride::new(P)],
                ..State::default()
            },
            "players[1].player",
        ),
        (
            State {
                players: vec![PlayerOverride::new(P).zone("nowhere")],
                ..State::default()
            },
            "players[0].zone",
        ),
        (
            State {
                effects: vec![Effect::new("e").lowpass_hz(500.0).highpass_hz(800.0)],
                ..State::default()
            },
            "effects[0].highpass_hz",
        ),
        (
            State {
                effects: vec![Effect::new("e").stages(5)],
                ..State::default()
            },
            "effects[0].stages",
        ),
        (
            State {
                zones: vec![Zone::new("z").distance(0.0)],
                ..State::default()
            },
            "zones[0].distance",
        ),
        (
            State {
                categories: vec![Category::new("Radio2", "x")],
                ..State::default()
            },
            "categories[0].id",
        ),
        (
            State {
                categories: vec![Category::new("long_name", "a name of seventeen")],
                ..State::default()
            },
            "categories[0].name",
        ),
    ];
    for (state, path) in cases {
        let error = store_with(state);
        assert_eq!(error.code, ErrorCode::InvalidArgument, "{path}: {error}");
        assert_eq!(error.details, Some(json!({ "path": path })), "{error}");
    }
}

#[test]
fn categories_are_global_and_group_audio_needs_admin_consent() {
    let config = config();
    let ctx = ctx(&config);
    let mut store = Store::default();
    let t0 = Instant::now();
    let category = |id: &str| State {
        categories: vec![Category::new(id, "Name")],
        ..State::default()
    };
    // Config category ids are taken.
    assert_eq!(
        code(store.set("a", None, category("radio"), &ctx, t0)),
        ErrorCode::Conflict
    );
    store.set("a", None, category("music"), &ctx, t0).unwrap();
    assert_eq!(
        code(store.set("b", None, category("music"), &ctx, t0)),
        ErrorCode::Conflict
    );
    // Re-registering one's own category is fine.
    store.set("a", None, category("music"), &ctx, t0).unwrap();
    // Routes may use config, own and foreign categories.
    let uses = |id: &str| State {
        routes: vec![Route::new("r", S::All, S::All).category(id)],
        ..State::default()
    };
    store.set("b", None, uses("music"), &ctx, t0).unwrap();
    store.set("b", None, uses("radio"), &ctx, t0).unwrap();
    assert_eq!(
        store.categories(),
        vec![("a".to_string(), Category::new("music", "Name"))]
    );

    let group_route = State {
        routes: vec![Route::new("r", S::All, S::All).include_group_audio(true)],
        ..State::default()
    };
    assert_eq!(
        code(store.set("c", None, group_route.clone(), &ctx, t0)),
        ErrorCode::Forbidden
    );
    let permissive = ApiConfig {
        allow_group_audio_routes: true,
        ..ApiConfig::default()
    };
    store
        .set("c", None, group_route, &self::ctx(&permissive), t0)
        .unwrap();
}

#[test]
fn patch_upserts_replace_by_id_and_keep_order() {
    let config = config();
    let ctx = ctx(&config);
    let mut store = Store::default();
    let t0 = Instant::now();
    let state = State {
        routes: vec![
            Route::new("a", S::All, S::All),
            Route::new("b", S::All, S::All),
        ],
        ..State::default()
    };
    store.set("x", None, state, &ctx, t0).unwrap();
    store
        .patch(
            "x",
            None,
            None,
            &Removals::default(),
            State {
                routes: vec![
                    Route::new("a", S::All, S::All).gain(0.5),
                    Route::new("c", S::All, S::All),
                ],
                players: vec![PlayerOverride::new(P).mute(true)],
                ..State::default()
            },
            &ctx,
            t0,
        )
        .unwrap();
    let state = store.snapshot("x", t0).unwrap().state;
    let ids: Vec<&str> = state.routes.iter().map(|route| route.id.as_str()).collect();
    assert_eq!(ids, vec!["a", "b", "c"]);
    assert_eq!(state.routes[0].gain, 0.5);
    assert!(state.players[0].mute);
    // Removing an absent id is not an error; removal and upsert of the same
    // id in one patch keeps the upserted entry.
    store
        .patch(
            "x",
            None,
            None,
            &Removals {
                routes: vec!["nope".into(), "b".into()],
                ..Removals::default()
            },
            State {
                routes: vec![Route::new("b", S::All, S::All).hop(3)],
                ..State::default()
            },
            &ctx,
            t0,
        )
        .unwrap();
    let state = store.snapshot("x", t0).unwrap().state;
    let ids: Vec<&str> = state.routes.iter().map(|route| route.id.as_str()).collect();
    assert_eq!(ids, vec!["a", "c", "b"]);
}
