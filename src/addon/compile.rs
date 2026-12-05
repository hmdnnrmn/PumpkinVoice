//! Turns the validated per-plugin documents into one immutable routing table
//! (docs/ADDON_API.md §6.2 and §6.5). The table is rebuilt on every state
//! change (control-plane rate) and read by the audio path through an `Arc`.

use std::collections::HashMap;

use pumpkin_voice_api as api;
use uuid::Uuid;

/// A resolved-at-compile-time locator.
#[derive(Clone, Debug, PartialEq)]
pub enum Locator {
    Fixed { world: String, pos: [f64; 3] },
    Follow { player: Uuid, offset: [f64; 3] },
}

impl From<&api::Locator> for Locator {
    fn from(locator: &api::Locator) -> Self {
        match locator {
            api::Locator::Fixed { world, pos } => Self::Fixed {
                world: world.clone(),
                pos: *pos,
            },
            api::Locator::Follow { player, offset } => Self::Follow {
                player: *player,
                offset: *offset,
            },
        }
    }
}

/// Index into [`CompiledTable::zones`].
pub type ZoneKey = u32;
/// Index into [`CompiledTable::effects`].
pub type EffectKey = u32;

#[derive(Clone, Debug, PartialEq)]
pub struct Zone {
    pub hears_outside: bool,
    pub heard_outside: bool,
    pub ceiling_y: Option<f64>,
    pub distance: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MergedOverride {
    pub zone: Option<ZoneKey>,
    pub speak_from: Option<Locator>,
    pub listen_at: Option<Locator>,
    pub spectator_exempt: bool,
    pub mute: bool,
    pub deafen: bool,
    pub distance_multiplier: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Selector {
    All,
    /// Sorted, for binary search.
    Players(Vec<Uuid>),
    Zone(ZoneKey),
    World(String),
    Near {
        at: Locator,
        radius: f64,
    },
    Group(Uuid),
    AnyOf(Vec<Selector>),
    AllOf(Vec<Selector>),
    Not(Box<Selector>),
    /// A reference that could not be resolved (never produced for validated
    /// state; kept so compilation itself cannot fail).
    Nothing,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Render {
    Entity,
    Locational(Option<Locator>),
    Overhead { y: Option<f64>, height: Option<f64> },
    Static,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Route {
    pub from: Selector,
    pub to: Selector,
    pub render: Render,
    pub gain: f64,
    pub distance: Option<f64>,
    pub effect: Option<EffectKey>,
    pub category: Option<String>,
    pub priority: i32,
    pub hop: u8,
    pub relay_whisper: bool,
    pub include_group_audio: bool,
    pub reach_isolated_groups: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EffectSpec {
    pub gain: f64,
    pub lowpass_hz: Option<f64>,
    pub highpass_hz: Option<f64>,
    pub stages: u8,
    pub bandwidth: Option<api::Bandwidth>,
    pub soft_clip: bool,
}

impl From<&api::Effect> for EffectSpec {
    fn from(effect: &api::Effect) -> Self {
        Self {
            gain: effect.gain,
            lowpass_hz: effect.lowpass_hz,
            highpass_hz: effect.highpass_hz,
            stages: effect.stages,
            bandwidth: effect.bandwidth,
            soft_clip: effect.soft_clip,
        }
    }
}

/// The merged routing state of every plugin.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CompiledTable {
    pub overrides: HashMap<Uuid, MergedOverride>,
    pub zones: Vec<Zone>,
    /// Sorted by priority desc, hop asc, plugin name asc, declaration order.
    pub routes: Vec<Route>,
    pub effects: Vec<EffectSpec>,
    pub has_listen_overrides: bool,
}

impl CompiledTable {
    /// True when the table cannot change any routing decision, so the audio
    /// path may use the pre-existing code.
    #[must_use]
    pub fn is_inert(&self) -> bool {
        self.overrides.is_empty() && self.routes.is_empty()
    }

    #[must_use]
    pub fn override_of(&self, player: &Uuid) -> Option<&MergedOverride> {
        self.overrides.get(player)
    }

    #[must_use]
    pub fn zone(&self, key: ZoneKey) -> Option<&Zone> {
        self.zones.get(key as usize)
    }
}

/// Builds the table. `documents` must be sorted by plugin name (a `BTreeMap`
/// iteration order), which is the documented tie-break.
#[must_use]
pub fn compile<'a>(
    documents: impl IntoIterator<Item = (&'a str, &'a api::State)>,
) -> CompiledTable {
    let mut table = CompiledTable::default();
    // Per field: (priority, plugin order) of the current winner.
    struct Winners {
        zone: Option<(i32, usize)>,
        speak_from: Option<(i32, usize)>,
        listen_at: Option<(i32, usize)>,
        distance_multiplier: Option<(i32, usize)>,
    }
    let mut winners: HashMap<Uuid, Winners> = HashMap::new();
    let mut ordered_routes: Vec<(i32, u8, usize, usize, Route)> = Vec::new();

    for (plugin_index, (_name, state)) in documents.into_iter().enumerate() {
        let mut zone_keys: HashMap<&str, ZoneKey> = HashMap::new();
        for zone in &state.zones {
            let Ok(key) = ZoneKey::try_from(table.zones.len()) else {
                break;
            };
            zone_keys.insert(zone.id.as_str(), key);
            table.zones.push(Zone {
                hears_outside: zone.hears_outside,
                heard_outside: zone.heard_outside,
                ceiling_y: zone.ceiling_y,
                distance: zone.distance,
            });
        }
        let mut effect_keys: HashMap<&str, EffectKey> = HashMap::new();
        for effect in &state.effects {
            let Ok(key) = EffectKey::try_from(table.effects.len()) else {
                break;
            };
            effect_keys.insert(effect.id.as_str(), key);
            table.effects.push(EffectSpec::from(effect));
        }

        for player in &state.players {
            let merged = table.overrides.entry(player.player).or_default();
            let won = winners.entry(player.player).or_insert(Winners {
                zone: None,
                speak_from: None,
                listen_at: None,
                distance_multiplier: None,
            });
            merged.mute |= player.mute;
            merged.deafen |= player.deafen;
            merged.spectator_exempt |= player.spectator_exempt;
            let rank = (player.priority, plugin_index);
            // Higher priority wins; on a tie the earlier plugin (by name) wins.
            let beats = |current: Option<(i32, usize)>| {
                current.is_none_or(|(priority, index)| {
                    rank.0 > priority || (rank.0 == priority && rank.1 < index)
                })
            };
            if let Some(zone) = &player.zone
                && beats(won.zone)
            {
                merged.zone = zone_keys.get(zone.as_str()).copied();
                won.zone = Some(rank);
            }
            if let Some(locator) = &player.speak_from
                && beats(won.speak_from)
            {
                merged.speak_from = Some(Locator::from(locator));
                won.speak_from = Some(rank);
            }
            if let Some(locator) = &player.listen_at
                && beats(won.listen_at)
            {
                merged.listen_at = Some(Locator::from(locator));
                won.listen_at = Some(rank);
            }
            if let Some(multiplier) = player.distance_multiplier
                && beats(won.distance_multiplier)
            {
                merged.distance_multiplier = Some(multiplier);
                won.distance_multiplier = Some(rank);
            }
        }

        for (index, route) in state.routes.iter().enumerate() {
            let compiled = Route {
                from: compile_selector(&route.from, &zone_keys),
                to: compile_selector(&route.to, &zone_keys),
                render: match &route.render {
                    api::Render::Entity {} => Render::Entity,
                    api::Render::Locational { anchor } => {
                        Render::Locational(anchor.as_ref().map(Locator::from))
                    }
                    api::Render::Overhead { y, height } => Render::Overhead {
                        y: *y,
                        height: *height,
                    },
                    api::Render::Static {} => Render::Static,
                },
                gain: route.gain,
                distance: route.distance,
                effect: route
                    .effect
                    .as_deref()
                    .and_then(|id| effect_keys.get(id).copied()),
                category: route.category.clone(),
                priority: route.priority,
                hop: route.hop,
                relay_whisper: route.whisper == api::WhisperPolicy::Relay,
                include_group_audio: route.include_group_audio,
                reach_isolated_groups: route.reach_isolated_groups,
            };
            ordered_routes.push((route.priority, route.hop, plugin_index, index, compiled));
        }
    }

    ordered_routes.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then(left.1.cmp(&right.1))
            .then(left.2.cmp(&right.2))
            .then(left.3.cmp(&right.3))
    });
    table.routes = ordered_routes
        .into_iter()
        .map(|(_, _, _, _, route)| route)
        .collect();
    table.has_listen_overrides = table
        .overrides
        .values()
        .any(|merged| merged.listen_at.is_some());
    table
}

fn compile_selector(selector: &api::Selector, zones: &HashMap<&str, ZoneKey>) -> Selector {
    match selector {
        api::Selector::All => Selector::All,
        api::Selector::Player(player) => Selector::Players(vec![*player]),
        api::Selector::Players(players) => {
            let mut players = players.clone();
            players.sort_unstable();
            players.dedup();
            Selector::Players(players)
        }
        api::Selector::Zone(id) => zones
            .get(id.as_str())
            .map_or(Selector::Nothing, |key| Selector::Zone(*key)),
        api::Selector::World(world) => Selector::World(world.clone()),
        api::Selector::Near { at, radius } => Selector::Near {
            at: Locator::from(at),
            radius: *radius,
        },
        api::Selector::Group(group) => Selector::Group(*group),
        api::Selector::AnyOf(list) => Selector::AnyOf(
            list.iter()
                .map(|selector| compile_selector(selector, zones))
                .collect(),
        ),
        api::Selector::AllOf(list) => Selector::AllOf(
            list.iter()
                .map(|selector| compile_selector(selector, zones))
                .collect(),
        ),
        api::Selector::Not(inner) => Selector::Not(Box::new(compile_selector(inner, zones))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use api::{PlayerOverride, Route as ApiRoute, Selector as Sel, State, Zone as ApiZone};

    const P: Uuid = Uuid::from_u128(1);

    #[test]
    fn empty_documents_compile_to_an_inert_table() {
        let empty = State::default();
        let table = compile([("a", &empty)]);
        assert!(table.is_inert());
        let categories_only = State {
            categories: vec![api::Category::new("radio", "Radio")],
            ..State::default()
        };
        assert!(compile([("a", &categories_only)]).is_inert());
    }

    #[test]
    fn override_fields_merge_by_priority_then_plugin_name() {
        let first = State {
            zones: vec![ApiZone::new("z")],
            players: vec![
                PlayerOverride::new(P)
                    .zone("z")
                    .distance_multiplier(2.0)
                    .mute(true),
            ],
            ..State::default()
        };
        let second = State {
            zones: vec![ApiZone::new("y")],
            players: vec![
                PlayerOverride::new(P)
                    .priority(5)
                    .zone("y")
                    .spectator_exempt(true)
                    .listen_at(api::Locator::fixed("w", [0.0; 3])),
            ],
            ..State::default()
        };
        let table = compile([("alpha", &first), ("beta", &second)]);
        let merged = table.override_of(&P).unwrap();
        // beta has the higher priority for the zone; its zone is the second.
        assert_eq!(merged.zone, Some(1));
        assert_eq!(merged.distance_multiplier, Some(2.0));
        assert!(merged.mute && merged.spectator_exempt && !merged.deafen);
        assert!(table.has_listen_overrides);

        // Equal priority: the plugin whose name sorts first wins.
        let mut tie = second.clone();
        tie.players[0].priority = 0;
        let table = compile([("alpha", &first), ("beta", &tie)]);
        assert_eq!(table.override_of(&P).unwrap().zone, Some(0));
    }

    #[test]
    fn routes_are_ordered_by_priority_hop_plugin_and_declaration() {
        let route = |id: &str, priority: i32, hop: u8| {
            ApiRoute::new(id, Sel::All, Sel::All)
                .priority(priority)
                .hop(hop)
                .gain(f64::from(hop) / 100.0 + f64::from(priority))
        };
        let a = State {
            routes: vec![
                route("a1", 0, 2),
                route("a2", 0, 1).distance(1.0),
                route("a3", 5, 3),
            ],
            ..State::default()
        };
        let b = State {
            routes: vec![route("b1", 0, 1).distance(2.0), route("b2", -1, 1)],
            ..State::default()
        };
        let table = compile([("a", &a), ("b", &b)]);
        let order: Vec<(i32, u8)> = table.routes.iter().map(|r| (r.priority, r.hop)).collect();
        assert_eq!(order, vec![(5, 3), (0, 1), (0, 1), (0, 2), (-1, 1)]);
        // Among the two (0, 1) routes, plugin "a" comes first.
        assert_eq!(table.routes[1].distance, Some(1.0));
        assert_eq!(table.routes[2].distance, Some(2.0));
    }

    #[test]
    fn zone_selectors_resolve_only_within_the_owning_plugin() {
        let a = State {
            zones: vec![ApiZone::new("room")],
            routes: vec![ApiRoute::new("r", Sel::zone("room"), Sel::All)],
            ..State::default()
        };
        let b = State {
            zones: vec![ApiZone::new("room")],
            routes: vec![ApiRoute::new("r", Sel::zone("room"), Sel::All)],
            ..State::default()
        };
        let table = compile([("a", &a), ("b", &b)]);
        assert_eq!(table.routes[0].from, Selector::Zone(0));
        assert_eq!(table.routes[1].from, Selector::Zone(1));
    }
}
