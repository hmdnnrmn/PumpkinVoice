use super::*;
use crate::addon::compile::compile;
use crate::addon::geometry::client_gain;
use pumpkin_voice_api as api;
use pumpkin_voice_api::{Locator as L, PlayerOverride, Route as R, Selector as S, State, Zone};

const SPEAKER: Uuid = Uuid::from_u128(0x5);
const ABSENT: Uuid = Uuid::from_u128(0xdead);

fn uuid(n: u128) -> Uuid {
    Uuid::from_u128(0x100 + n)
}

fn settings() -> Settings {
    Settings {
        max_voice_distance: 48.0,
        whisper_distance: 24.0,
        broadcast_range: -1.0,
        spectator_interaction: false,
        spectator_player_possession: false,
        max_deliveries: 512,
    }
}

fn pose(world: &str, feet: Vec3) -> Pose {
    Pose {
        world: world.into(),
        feet,
        eye: [feet[0], feet[1] + 1.62, feet[2]],
    }
}

fn candidate(n: u128, world: &str, feet: Vec3) -> Candidate {
    Candidate {
        uuid: uuid(n),
        group: None,
        group_type: None,
        pose: Some(pose(world, feet)),
    }
}

fn speaker(pose: &Pose) -> Speaker<'_> {
    Speaker {
        uuid: SPEAKER,
        group: None,
        group_type: None,
        pose,
        is_spectator: false,
        whispering: false,
        possessed: None,
    }
}

fn table(state: State) -> CompiledTable {
    compile([("addon", &state)])
}

/// A table that is active (not inert) but affects nobody in the scenario.
fn unrelated_table() -> CompiledTable {
    table(State {
        players: vec![PlayerOverride::new(ABSENT).mute(true)],
        ..State::default()
    })
}

fn no_locate() -> impl FnMut(Uuid) -> Option<Pose> {
    |_| None
}

fn plan(
    table: &CompiledTable,
    settings: &Settings,
    speaker: &Speaker<'_>,
    candidates: &[Candidate],
) -> Plan {
    plan_frame(table, settings, speaker, candidates, &mut no_locate())
}

fn receivers(plan: &Plan) -> Vec<usize> {
    let mut list: Vec<usize> = plan.deliveries.iter().map(|d| d.receiver).collect();
    list.sort_unstable();
    list
}

fn delivery_for(plan: &Plan, receiver: usize) -> &Delivery {
    plan.deliveries
        .iter()
        .find(|delivery| delivery.receiver == receiver)
        .expect("receiver should have a delivery")
}

/// A literal restatement of the pre-existing routing in
/// `UdpServer::handle_packet`, used to prove that players without addon state
/// are routed exactly as before.
fn legacy(
    settings: &Settings,
    speaker: &Speaker<'_>,
    candidates: &[Candidate],
) -> Vec<(usize, Packet)> {
    let mut out = Vec::new();
    if let Some(group) = speaker.group {
        for (index, candidate) in candidates.iter().enumerate() {
            if candidate.group == Some(group) && candidate.pose.is_some() {
                out.push((index, Packet::Group));
            }
        }
    }
    if speaker.group_type.is_none_or(GroupType::is_open) {
        let distance = if speaker.whispering {
            settings.whisper_distance
        } else {
            settings.max_voice_distance
        };
        let range = if settings.broadcast_range < 0.0 {
            settings.max_voice_distance + 1.0
        } else {
            settings.broadcast_range
        }
        .max(distance);
        let packet = if speaker.is_spectator && settings.spectator_interaction {
            Packet::Location {
                position: speaker.pose.eye,
                distance,
            }
        } else {
            Packet::Player {
                distance,
                whispering: speaker.whispering,
            }
        };
        for (index, candidate) in candidates.iter().enumerate() {
            let same_group = speaker.group.is_some() && speaker.group == candidate.group;
            let isolated = candidate.group_type.is_some_and(GroupType::is_isolated);
            let Some(pose) = &candidate.pose else {
                continue;
            };
            if same_group || isolated || pose.world != speaker.pose.world {
                continue;
            }
            if length_squared(sub(speaker.pose.feet, pose.feet)) <= range * range {
                out.push((index, packet.clone()));
            }
        }
    }
    out.sort_by_key(|(index, _)| *index);
    out
}

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[(self.next() as usize) % items.len()]
    }

    fn coord(&mut self) -> f64 {
        (self.next() % 2000) as f64 / 10.0 - 100.0
    }
}

#[test]
fn players_without_addon_state_are_routed_exactly_as_before() {
    let groups = [Uuid::from_u128(0xa), Uuid::from_u128(0xb)];
    let types = [GroupType::Normal, GroupType::Open, GroupType::Isolated];
    let mut rng = Lcg(42);
    let table = unrelated_table();
    assert!(!table.is_inert());
    for _ in 0..2000 {
        let mut settings = settings();
        settings.broadcast_range = rng.pick(&[-1.0, 10.0, 30.0, 100.0]);
        settings.spectator_interaction = rng.pick(&[false, true]);
        let speaker_pose = pose(
            rng.pick(&["world", "nether"]),
            [rng.coord(), 64.0, rng.coord()],
        );
        let mut speaker = speaker(&speaker_pose);
        speaker.whispering = rng.pick(&[false, true]);
        speaker.is_spectator = rng.pick(&[false, true]);
        if rng.pick(&[false, true]) {
            speaker.group = Some(rng.pick(&groups));
            speaker.group_type = Some(rng.pick(&types));
        }
        let candidates: Vec<Candidate> = (0..(rng.next() % 12))
            .map(|n| {
                let mut c = candidate(
                    u128::from(n),
                    rng.pick(&["world", "nether"]),
                    [rng.coord(), rng.coord() / 4.0 + 64.0, rng.coord()],
                );
                if rng.pick(&[false, false, true]) {
                    c.group = Some(rng.pick(&groups));
                    c.group_type = Some(rng.pick(&types));
                }
                if rng.pick(&[false, false, false, false, true]) {
                    c.pose = None;
                }
                c
            })
            .collect();
        let planned = plan(&table, &settings, &speaker, &candidates);
        let mut got: Vec<(usize, Packet)> = planned
            .deliveries
            .iter()
            .map(|delivery| {
                assert_eq!(delivery.channel, SPEAKER);
                assert_eq!(delivery.category, None);
                assert_eq!(delivery.transcode, None);
                (delivery.receiver, delivery.packet.clone())
            })
            .collect();
        got.sort_by_key(|(index, _)| *index);
        assert_eq!(got, legacy(&settings, &speaker, &candidates));
    }
}

#[test]
fn mute_drops_everything_and_deafen_removes_the_receiver() {
    let speaker_pose = pose("world", [0.0, 64.0, 0.0]);
    let mut speaker = speaker(&speaker_pose);
    speaker.group = Some(Uuid::from_u128(0xa));
    speaker.group_type = Some(GroupType::Open);
    let mut member = candidate(1, "world", [1.0, 64.0, 0.0]);
    member.group = speaker.group;
    member.group_type = speaker.group_type;
    let near = candidate(2, "world", [2.0, 64.0, 0.0]);
    let candidates = [member, near];

    let muted = table(State {
        players: vec![PlayerOverride::new(SPEAKER).mute(true)],
        ..State::default()
    });
    assert!(
        plan(&muted, &settings(), &speaker, &candidates)
            .deliveries
            .is_empty()
    );

    let deaf = table(State {
        players: vec![PlayerOverride::new(uuid(1)).deafen(true)],
        ..State::default()
    });
    assert_eq!(
        receivers(&plan(&deaf, &settings(), &speaker, &candidates)),
        vec![1]
    );
}

#[test]
fn zones_isolate_proximity_with_one_way_flags() {
    let speaker_pose = pose("world", [0.0, 64.0, 0.0]);
    let speaker = speaker(&speaker_pose);
    let candidates = [
        candidate(1, "world", [3.0, 64.0, 0.0]), // in the room
        candidate(2, "world", [4.0, 64.0, 0.0]), // outside
        candidate(3, "world", [5.0, 64.0, 0.0]), // in the booth
    ];
    let state = |room: Zone, booth: Zone, speaker_zone: Option<&str>| {
        let mut speaker_override = PlayerOverride::new(SPEAKER);
        speaker_override.zone = speaker_zone.map(str::to_string);
        table(State {
            zones: vec![room, booth],
            players: vec![
                speaker_override,
                PlayerOverride::new(uuid(1)).zone("room"),
                PlayerOverride::new(uuid(3)).zone("booth"),
            ],
            ..State::default()
        })
    };
    // Soundproof room: the speaker inside reaches only the room.
    let soundproof = state(Zone::new("room"), Zone::new("booth"), Some("room"));
    assert_eq!(
        receivers(&plan(&soundproof, &settings(), &speaker, &candidates)),
        vec![0]
    );
    // Outside speaker: neither room nor booth hear unless they hear outside.
    let outside = state(
        Zone::new("room"),
        Zone::new("booth").hears_outside(true),
        None,
    );
    assert_eq!(
        receivers(&plan(&outside, &settings(), &speaker, &candidates)),
        vec![1, 2]
    );
    // A room heard outside: outside listeners hear it; the booth (which hears
    // outside) does too, since both flags are open.
    let open_room = state(
        Zone::new("room").heard_outside(true),
        Zone::new("booth").hears_outside(true),
        Some("room"),
    );
    assert_eq!(
        receivers(&plan(&open_room, &settings(), &speaker, &candidates)),
        vec![0, 1, 2]
    );
}

#[test]
fn zone_distance_and_multiplier_scale_distance_and_range() {
    let speaker_pose = pose("world", [0.0, 64.0, 0.0]);
    let speaker = speaker(&speaker_pose);
    let candidates = [
        candidate(1, "world", [15.0, 64.0, 0.0]),
        candidate(2, "world", [17.5, 64.0, 0.0]),
    ];
    let small = table(State {
        zones: vec![
            Zone::new("z")
                .distance(16.0)
                .heard_outside(true)
                .hears_outside(true),
        ],
        players: vec![PlayerOverride::new(SPEAKER).zone("z")],
        ..State::default()
    });
    // distance 48 -> 16, range 49 -> 16.333..
    let planned = plan(&small, &settings(), &speaker, &candidates);
    assert_eq!(receivers(&planned), vec![0]);
    assert_eq!(
        delivery_for(&planned, 0).packet,
        Packet::Player {
            distance: 16.0,
            whispering: false
        }
    );
    let doubled = table(State {
        zones: vec![
            Zone::new("z")
                .distance(16.0)
                .heard_outside(true)
                .hears_outside(true),
        ],
        players: vec![
            PlayerOverride::new(SPEAKER)
                .zone("z")
                .distance_multiplier(2.0),
        ],
        ..State::default()
    });
    let planned = plan(&doubled, &settings(), &speaker, &candidates);
    assert_eq!(receivers(&planned), vec![0, 1]);
    assert_eq!(
        delivery_for(&planned, 1).packet,
        Packet::Player {
            distance: 32.0,
            whispering: false
        }
    );
}

#[test]
fn speak_and_listen_overrides_translate_into_the_camera_frame() {
    // The speaker's camera flies far away; their body stays at the origin.
    let speaker_pose = pose("world", [500.0, 100.0, 500.0]);
    let speaker = speaker(&speaker_pose);
    let body = [0.0, 65.62, 0.0];
    let listener_body = [6.0, 65.62, 8.0];
    let candidates = [
        candidate(1, "world", [3.0, 64.0, 4.0]),
        // Listener whose camera is elsewhere but who listens at their body.
        candidate(2, "nether", [90.0, 30.0, 90.0]),
        // Near the speaker's camera, not the body: hears nothing.
        candidate(3, "world", [501.0, 100.0, 500.0]),
    ];
    let state = table(State {
        players: vec![
            PlayerOverride::new(SPEAKER)
                .body(L::fixed("world", body))
                .spectator_exempt(true),
            PlayerOverride::new(uuid(2)).listen_at(L::fixed("world", listener_body)),
        ],
        ..State::default()
    });
    let planned = plan(&state, &settings(), &speaker, &candidates);
    assert_eq!(receivers(&planned), vec![0, 1]);
    // Plain listener: the source is the body itself.
    assert_eq!(
        delivery_for(&planned, 0).packet,
        Packet::Location {
            position: body,
            distance: 48.0
        }
    );
    // Body listener: camera + (mouth - ear).
    let camera = candidates[1].pose.as_ref().unwrap().eye;
    let Packet::Location { position, distance } = delivery_for(&planned, 1).packet else {
        panic!("expected a location packet");
    };
    let expected = translate_to_camera(camera, listener_body, body);
    assert_eq!(position, expected);
    assert_eq!(distance, 48.0);
    // The client hears it at the body-to-body distance.
    let real = geometry::length(sub(body, listener_body));
    assert!((client_gain(camera, position, distance) - (1.0 - real / 48.0)).abs() < 1e-9);
}

#[test]
fn unresolvable_follow_override_fails_closed() {
    let speaker_pose = pose("world", [0.0, 64.0, 0.0]);
    let mut speaker = speaker(&speaker_pose);
    speaker.group = Some(Uuid::from_u128(0xa));
    speaker.group_type = Some(GroupType::Open);
    let mut member = candidate(1, "world", [1.0, 64.0, 0.0]);
    member.group = speaker.group;
    let candidates = [member, candidate(2, "world", [2.0, 64.0, 0.0])];
    let state = table(State {
        players: vec![PlayerOverride::new(SPEAKER).speak_from(L::follow(ABSENT))],
        routes: vec![R::new("r", S::All, S::All)],
        ..State::default()
    });
    // Group audio only.
    assert_eq!(
        receivers(&plan(&state, &settings(), &speaker, &candidates)),
        vec![0]
    );
    // Listener side: an unresolvable listen_at gets nothing but group audio.
    let speaker = super::tests::speaker(&speaker_pose);
    let state = table(State {
        players: vec![PlayerOverride::new(uuid(2)).listen_at(L::follow(ABSENT))],
        ..State::default()
    });
    assert!(
        plan(&state, &settings(), &speaker, &candidates[1..])
            .deliveries
            .is_empty()
    );
}

#[test]
fn follow_locators_track_the_followed_player() {
    let speaker_pose = pose("world", [0.0, 64.0, 0.0]);
    let speaker = speaker(&speaker_pose);
    let carrier = Uuid::from_u128(0xc);
    let candidates = [candidate(1, "world", [10.0, 64.0, 0.0])];
    let state = table(State {
        routes: vec![
            R::new("r", S::All, S::All)
                .render(api::Render::locational_at(
                    L::follow(carrier).offset([0.0, -1.0, 0.0]),
                ))
                .distance(48.0),
        ],
        ..State::default()
    });
    let mut calls = 0;
    let mut locate = |player: Uuid| {
        calls += 1;
        (player == carrier).then(|| pose("world", [10.0, 64.0, 12.0]))
    };
    // Zone-isolate the listener from proximity so only the route applies.
    let mut isolated = state.clone();
    isolated.zones.push(crate::addon::compile::Zone {
        hears_outside: false,
        heard_outside: false,
        ceiling_y: None,
        distance: None,
    });
    isolated.overrides.insert(
        uuid(1),
        MergedOverride {
            zone: Some(0),
            ..MergedOverride::default()
        },
    );
    let planned = plan_frame(&isolated, &settings(), &speaker, &candidates, &mut locate);
    let Packet::Location { position, distance } = delivery_for(&planned, 0).packet else {
        panic!("expected location");
    };
    // The anchor is the carrier's eye minus one block: 12 blocks away from the
    // listener's eye along +z, at unity gain exactly the translated anchor.
    assert!((position[2] - 12.0).abs() < 1e-9 && (position[1] - 64.62).abs() < 1e-9);
    assert_eq!(distance, 48.0);
    assert_eq!(calls, 1, "lookups are cached per frame");
}

#[test]
fn routes_deliver_exactly_once_in_priority_then_hop_order() {
    let speaker_pose = pose("pockets", [0.0, 64.0, 0.0]);
    let speaker = speaker(&speaker_pose);
    let carrier = candidate(1, "world", [100.0, 64.0, 100.0]);
    let candidates = [carrier, candidate(2, "pockets", [2.0, 64.0, 0.0])];
    let state = table(State {
        zones: vec![Zone::new("room")],
        players: vec![
            PlayerOverride::new(SPEAKER).zone("room"),
            PlayerOverride::new(uuid(2)).zone("room"),
        ],
        routes: vec![
            // Declared first but hop 2: must lose against hop 1.
            R::new("hop2", S::zone("room"), S::player(uuid(1)))
                .render(api::Render::Static {})
                .hop(2),
            R::new("hop1", S::zone("room"), S::player(uuid(1)))
                .render(api::Render::overhead())
                .gain(0.4)
                .hop(1),
            // Occupant already served by proximity: no second packet.
            R::new("all", S::All, S::All).render(api::Render::Static {}),
        ],
        ..State::default()
    });
    let planned = plan(&state, &settings(), &speaker, &candidates);
    assert_eq!(receivers(&planned), vec![0, 1]);
    assert!(matches!(
        delivery_for(&planned, 0).packet,
        Packet::Location { .. }
    ));
    assert!(matches!(
        delivery_for(&planned, 1).packet,
        Packet::Player { .. }
    ));
}

#[test]
fn positive_priority_routes_and_suppression_preempt_proximity() {
    let speaker_pose = pose("world", [0.0, 64.0, 0.0]);
    let speaker = speaker(&speaker_pose);
    let candidates = [
        candidate(1, "world", [3.0, 64.0, 0.0]),
        candidate(2, "world", [4.0, 64.0, 0.0]),
    ];
    let state = table(State {
        routes: vec![
            R::new("pa", S::player(SPEAKER), S::player(uuid(1)))
                .render(api::Render::Static {})
                .priority(10),
            R::new("block", S::player(SPEAKER), S::player(uuid(2)))
                .gain(0.0)
                .priority(10),
            // Lower priority: never reached for either listener.
            R::new("late", S::All, S::All)
                .priority(5)
                .render(api::Render::overhead()),
        ],
        ..State::default()
    });
    let planned = plan(&state, &settings(), &speaker, &candidates);
    assert_eq!(receivers(&planned), vec![0]);
    assert_eq!(delivery_for(&planned, 0).packet, Packet::Group);
}

#[test]
fn whisper_group_and_isolation_policies_are_honoured() {
    let speaker_pose = pose("world", [0.0, 64.0, 0.0]);
    let far = candidate(1, "world", [300.0, 64.0, 0.0]);
    let mut isolated = candidate(2, "world", [301.0, 64.0, 0.0]);
    isolated.group = Some(Uuid::from_u128(0xb));
    isolated.group_type = Some(GroupType::Isolated);
    let candidates = [far, isolated];
    let route = R::new("r", S::All, S::All).render(api::Render::Static {});

    let mut whisperer = speaker(&speaker_pose);
    whisperer.whispering = true;
    let drop = table(State {
        routes: vec![route.clone()],
        ..State::default()
    });
    assert!(
        plan(&drop, &settings(), &whisperer, &candidates)
            .deliveries
            .is_empty()
    );
    let relay = table(State {
        routes: vec![
            route
                .clone()
                .whisper(api::WhisperPolicy::Relay)
                .reach_isolated_groups(true),
        ],
        ..State::default()
    });
    assert_eq!(
        receivers(&plan(&relay, &settings(), &whisperer, &candidates)),
        vec![0, 1]
    );

    // A speaker in a NORMAL group is never routed unless the route opts in.
    let mut grouped = speaker(&speaker_pose);
    grouped.group = Some(Uuid::from_u128(0xa));
    grouped.group_type = Some(GroupType::Normal);
    assert!(
        plan(&drop, &settings(), &grouped, &candidates)
            .deliveries
            .is_empty()
    );
    let opted = table(State {
        routes: vec![route.include_group_audio(true)],
        ..State::default()
    });
    assert_eq!(
        receivers(&plan(&opted, &settings(), &grouped, &candidates)),
        vec![0]
    );
}

#[test]
fn locational_routes_stay_in_the_listeners_world_with_exact_gain() {
    let speaker_pose = pose("world", [0.0, 64.0, 0.0]);
    let speaker = speaker(&speaker_pose);
    let radio_b = [100.0, 40.0, 5.0];
    let candidates = [
        candidate(1, "nether", [110.0, 40.0, 5.0]),
        candidate(2, "nether", [100.0, 40.0, 50.0]),
        candidate(3, "world", [100.0, 40.0, 5.0]),
    ];
    let state = table(State {
        routes: vec![
            R::new(
                "a>b",
                S::near(L::fixed("world", [0.0, 64.0, 0.0]), 4.0),
                S::near(L::fixed("nether", radio_b), 24.0),
            )
            .render(api::Render::locational_at(L::fixed("nether", radio_b)))
            .distance(24.0)
            .gain(0.5),
        ],
        ..State::default()
    });
    let planned = plan(&state, &settings(), &speaker, &candidates);
    assert_eq!(receivers(&planned), vec![0]);
    let Packet::Location { position, distance } = delivery_for(&planned, 0).packet else {
        panic!("expected location");
    };
    let listener = candidates[0].pose.as_ref().unwrap();
    let d = geometry::length(sub(radio_b, listener.eye));
    let expected = 0.5 * (1.0 - d / 24.0);
    assert!((client_gain(listener.eye, position, distance) - expected).abs() < 1e-4);
}

#[test]
fn overhead_uses_the_zone_ceiling_and_reaches_other_worlds() {
    let speaker_pose = pose("world", [0.0, 64.0, 0.0]);
    let speaker = speaker(&speaker_pose);
    let candidates = [candidate(1, "pockets", [5.0, 100.0, 5.0])];
    let state = table(State {
        zones: vec![Zone::new("room").ceiling_y(118.0)],
        players: vec![PlayerOverride::new(uuid(1)).zone("room")],
        routes: vec![
            R::new("in", S::player(SPEAKER), S::zone("room"))
                .render(api::Render::overhead())
                .gain(0.7),
        ],
        ..State::default()
    });
    let planned = plan(&state, &settings(), &speaker, &candidates);
    let Packet::Location { position, distance } = delivery_for(&planned, 0).packet else {
        panic!("expected location");
    };
    let camera = candidates[0].pose.as_ref().unwrap().eye;
    assert!((position[1] - 118.0).abs() < 1e-9);
    assert!((client_gain(camera, position, distance) - 0.7).abs() < 1e-4);
}

#[test]
fn categories_effects_and_boost_select_channel_and_transcode_key() {
    let speaker_pose = pose("world", [0.0, 64.0, 0.0]);
    let speaker = speaker(&speaker_pose);
    let candidates = [
        candidate(1, "world", [300.0, 64.0, 0.0]),
        candidate(2, "world", [-300.0, 64.0, 0.0]),
    ];
    let state = table(State {
        effects: vec![api::Effect::muffled("m", 900.0)],
        routes: vec![
            R::new("a", S::All, S::player(uuid(1)))
                .render(api::Render::Static {})
                .category("radio")
                .effect("m"),
            R::new("b", S::All, S::player(uuid(2)))
                .render(api::Render::Static {})
                .gain(1.5),
        ],
        ..State::default()
    });
    let planned = plan(&state, &settings(), &speaker, &candidates);
    let first = delivery_for(&planned, 0);
    assert_eq!(first.channel, api::category_channel_id(SPEAKER, "radio"));
    assert_eq!(first.category.as_deref(), Some("radio"));
    assert_eq!(
        first.transcode,
        Some(TranscodeKey {
            effect: Some(0),
            boost_milli: 1000
        })
    );
    let second = delivery_for(&planned, 1);
    assert_eq!(second.channel, SPEAKER);
    assert_eq!(second.packet, Packet::Group);
    assert_eq!(
        second.transcode,
        Some(TranscodeKey {
            effect: None,
            boost_milli: 1500
        })
    );
}

#[test]
fn entity_render_falls_back_to_locational_when_invalid() {
    let speaker_pose = pose("world", [0.0, 64.0, 0.0]);
    let speaker = speaker(&speaker_pose);
    let candidates = [
        candidate(1, "world", [10.0, 64.0, 0.0]),
        candidate(2, "nether", [10.0, 64.0, 0.0]),
    ];
    let state = table(State {
        zones: vec![Zone::new("elsewhere")],
        players: vec![PlayerOverride::new(SPEAKER).zone("elsewhere")],
        routes: vec![R::new("e", S::All, S::All).render(api::Render::Entity {})],
        ..State::default()
    });
    let planned = plan(&state, &settings(), &speaker, &candidates);
    // Same world: a real PlayerSound. Other world: no valid rendering.
    assert_eq!(receivers(&planned), vec![0]);
    assert_eq!(
        delivery_for(&planned, 0).packet,
        Packet::Player {
            distance: 48.0,
            whispering: false
        }
    );
    let quieter = table(State {
        zones: vec![Zone::new("elsewhere")],
        players: vec![PlayerOverride::new(SPEAKER).zone("elsewhere")],
        routes: vec![
            R::new("e", S::All, S::All)
                .render(api::Render::Entity {})
                .gain(0.5),
        ],
        ..State::default()
    });
    let planned = plan(&quieter, &settings(), &speaker, &candidates);
    assert!(matches!(
        delivery_for(&planned, 0).packet,
        Packet::Location { .. }
    ));
}

#[test]
fn spectator_rules_apply_unless_exempt() {
    let speaker_pose = pose("world", [0.0, 64.0, 0.0]);
    let mut spectator = speaker(&speaker_pose);
    spectator.is_spectator = true;
    spectator.possessed = Some(uuid(2));
    let candidates = [
        candidate(1, "world", [3.0, 64.0, 0.0]),
        candidate(2, "world", [30.0, 64.0, 0.0]),
    ];
    let mut settings = settings();
    settings.spectator_player_possession = true;
    let plain = unrelated_table();
    assert!(needs_possession_lookup(&plain, &settings, &SPEAKER, true));
    let planned = plan(&plain, &settings, &spectator, &candidates);
    assert_eq!(receivers(&planned), vec![1]);
    assert_eq!(delivery_for(&planned, 1).packet, Packet::Group);

    let exempt = table(State {
        players: vec![PlayerOverride::new(SPEAKER).spectator_exempt(true)],
        ..State::default()
    });
    assert!(!needs_possession_lookup(&exempt, &settings, &SPEAKER, true));
    let planned = plan(&exempt, &settings, &spectator, &candidates);
    assert_eq!(receivers(&planned), vec![0, 1]);
    assert!(matches!(
        delivery_for(&planned, 0).packet,
        Packet::Player { .. }
    ));
}

#[test]
fn delivery_cap_bounds_the_work_per_frame() {
    let speaker_pose = pose("world", [0.0, 64.0, 0.0]);
    let speaker = speaker(&speaker_pose);
    let candidates: Vec<Candidate> = (0..10)
        .map(|n| candidate(n, "world", [n as f64, 64.0, 0.0]))
        .collect();
    let mut settings = settings();
    settings.max_deliveries = 4;
    let planned = plan(&unrelated_table(), &settings, &speaker, &candidates);
    assert_eq!(planned.deliveries.len(), 4);
    assert_eq!(planned.dropped, 6);
}

#[test]
fn selectors_combine_with_boolean_operators() {
    let speaker_pose = pose("world", [0.0, 64.0, 0.0]);
    let speaker = speaker(&speaker_pose);
    let mut grouped = candidate(3, "nether", [0.0, 64.0, 0.0]);
    grouped.group = Some(Uuid::from_u128(0xa));
    grouped.group_type = Some(GroupType::Open);
    let candidates = [
        candidate(1, "nether", [0.0, 64.0, 0.0]),
        candidate(2, "nether", [100.0, 64.0, 0.0]),
        grouped,
        candidate(4, "end", [0.0, 64.0, 0.0]),
    ];
    let selector = S::world("nether")
        .and(S::near(L::fixed("nether", [0.0, 64.0, 0.0]), 10.0).not())
        .or(S::Group(Uuid::from_u128(0xa)))
        .or(S::Players(vec![uuid(4)]));
    let state = table(State {
        routes: vec![R::new("r", S::All, selector).render(api::Render::Static {})],
        ..State::default()
    });
    assert_eq!(
        receivers(&plan(&state, &settings(), &speaker, &candidates)),
        vec![1, 2, 3]
    );
}
