//! Pure per-frame routing planner used while addon state exists
//! (docs/ADDON_API.md §6). It receives a snapshot of the speaker and of the
//! eligible receivers, decides who gets which packet, and returns the plan.
//! The UDP glue performs the host calls (positions, permission checks,
//! sending) around it, so everything here is natively unit-tested.

use std::collections::HashMap;

use uuid::Uuid;

use super::compile::{CompiledTable, Locator, MergedOverride, Render, Route, Selector, ZoneKey};
use super::geometry::{
    self, STATIC_FALLBACK_HEIGHT, UNITY_GAIN, Vec3, length_squared, sub, translate_to_camera,
};
use crate::state::GroupType;

/// A player's live position as reported by the host.
#[derive(Clone, Debug, PartialEq)]
pub struct Pose {
    pub world: String,
    pub feet: Vec3,
    pub eye: Vec3,
}

/// The speaker of the frame.
#[derive(Clone, Debug)]
pub struct Speaker<'a> {
    pub uuid: Uuid,
    pub group: Option<Uuid>,
    /// Type of the speaker's group, `None` without a (known) group.
    pub group_type: Option<GroupType>,
    pub pose: &'a Pose,
    pub is_spectator: bool,
    pub whispering: bool,
    /// The player whose camera the spectating speaker possesses. Only set by
    /// the caller when [`needs_possession_lookup`] said so and a player was
    /// found, mirroring the pre-existing lookup.
    pub possessed: Option<Uuid>,
}

/// An eligible receiver (connected, compatible, not disabled, not the
/// speaker). `pose` is `None` when the host does not know the player.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub uuid: Uuid,
    pub group: Option<Uuid>,
    pub group_type: Option<GroupType>,
    pub pose: Option<Pose>,
}

/// Configuration values the planner needs.
#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub max_voice_distance: f64,
    pub whisper_distance: f64,
    pub broadcast_range: f64,
    pub spectator_interaction: bool,
    pub spectator_player_possession: bool,
    pub max_deliveries: usize,
}

/// Which re-encoded variant a delivery uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TranscodeKey {
    pub effect: Option<super::compile::EffectKey>,
    /// Extra PCM gain from a route gain above 1, in thousandths.
    pub boost_milli: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Packet {
    /// `GroupSound`.
    Group,
    /// `PlayerSound`.
    Player { distance: f64, whispering: bool },
    /// `LocationSound`.
    Location { position: Vec3, distance: f64 },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Delivery {
    /// Index into the candidate slice.
    pub receiver: usize,
    pub packet: Packet,
    pub channel: Uuid,
    pub category: Option<String>,
    pub transcode: Option<TranscodeKey>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    pub deliveries: Vec<Delivery>,
    /// Deliveries skipped because of `max_deliveries`.
    pub dropped: usize,
}

/// Whether the caller must look up the spectated player (a host call) before
/// planning: only for spectating speakers under `spectator_player_possession`
/// that are not exempt.
#[must_use]
pub fn needs_possession_lookup(
    table: &CompiledTable,
    settings: &Settings,
    speaker: &Uuid,
    is_spectator: bool,
) -> bool {
    is_spectator
        && settings.spectator_player_possession
        && !table
            .override_of(speaker)
            .is_some_and(|merged| merged.spectator_exempt)
}

/// Whether receivers' eye positions are needed (they are the client cameras).
#[must_use]
pub fn needs_receiver_eyes(table: &CompiledTable) -> bool {
    !table.routes.is_empty() || table.has_listen_overrides
}

/// A resolved position: world, feet (for distances and selectors) and
/// ear/mouth (for sound geometry).
#[derive(Clone, Debug, PartialEq)]
struct Point {
    world: String,
    feet: Vec3,
    ear: Vec3,
}

impl Point {
    fn live(pose: &Pose) -> Self {
        Self {
            world: pose.world.clone(),
            feet: pose.feet,
            ear: pose.eye,
        }
    }
}

struct Resolver<'a> {
    locate: &'a mut dyn FnMut(Uuid) -> Option<Pose>,
    cache: HashMap<Uuid, Option<Pose>>,
}

impl Resolver<'_> {
    fn resolve(&mut self, locator: &Locator) -> Option<Point> {
        match locator {
            Locator::Fixed { world, pos } => Some(Point {
                world: world.clone(),
                feet: *pos,
                ear: *pos,
            }),
            Locator::Follow { player, offset } => {
                let pose = match self.cache.get(player) {
                    Some(pose) => pose.clone(),
                    None => {
                        let pose = (self.locate)(*player);
                        self.cache.insert(*player, pose.clone());
                        pose
                    }
                }?;
                Some(Point {
                    world: pose.world,
                    feet: geometry::add(pose.feet, *offset),
                    ear: geometry::add(pose.eye, *offset),
                })
            }
        }
    }
}

struct Subject<'a> {
    uuid: Uuid,
    group: Option<Uuid>,
    zone: Option<ZoneKey>,
    point: &'a Point,
}

fn matches(selector: &Selector, subject: &Subject<'_>, resolver: &mut Resolver<'_>) -> bool {
    match selector {
        Selector::All => true,
        Selector::Players(players) => players.binary_search(&subject.uuid).is_ok(),
        Selector::Zone(zone) => subject.zone == Some(*zone),
        Selector::World(world) => subject.point.world == *world,
        Selector::Near { at, radius } => resolver.resolve(at).is_some_and(|centre| {
            centre.world == subject.point.world
                && length_squared(sub(subject.point.feet, centre.feet)) <= radius * radius
        }),
        Selector::Group(group) => subject.group == Some(*group),
        Selector::AnyOf(list) => list
            .iter()
            .any(|selector| matches(selector, subject, resolver)),
        Selector::AllOf(list) => list
            .iter()
            .all(|selector| matches(selector, subject, resolver)),
        Selector::Not(inner) => !matches(inner, subject, resolver),
        Selector::Nothing => false,
    }
}

/// Proximity between two zones (docs §6.4).
fn zones_allow(table: &CompiledTable, speaker: Option<ZoneKey>, receiver: Option<ZoneKey>) -> bool {
    if speaker == receiver {
        return true;
    }
    let speaker_open =
        speaker.is_none_or(|key| table.zone(key).is_some_and(|zone| zone.heard_outside));
    let receiver_open =
        receiver.is_none_or(|key| table.zone(key).is_some_and(|zone| zone.hears_outside));
    speaker_open && receiver_open
}

/// Plans one microphone frame.
pub fn plan_frame(
    table: &CompiledTable,
    settings: &Settings,
    speaker: &Speaker<'_>,
    candidates: &[Candidate],
    locate: &mut dyn FnMut(Uuid) -> Option<Pose>,
) -> Plan {
    let mut plan = Plan::default();
    let no_override = MergedOverride::default();
    let speaker_override = table.override_of(&speaker.uuid).unwrap_or(&no_override);
    if speaker_override.mute {
        return plan;
    }
    let mut resolver = Resolver {
        locate,
        cache: HashMap::new(),
    };

    // Receivers that cannot get anything are "served" from the start.
    let mut served: Vec<bool> = candidates
        .iter()
        .map(|candidate| {
            candidate.pose.is_none()
                || table
                    .override_of(&candidate.uuid)
                    .is_some_and(|merged| merged.deafen)
        })
        .collect();

    let mut push = |plan: &mut Plan, served: &mut [bool], delivery: Delivery| {
        if plan.deliveries.len() >= settings.max_deliveries {
            plan.dropped = plan.dropped.saturating_add(1);
            return;
        }
        if let Some(slot) = served.get_mut(delivery.receiver) {
            *slot = true;
        }
        plan.deliveries.push(delivery);
    };

    // 1. Group audio, unchanged.
    if let Some(group) = speaker.group {
        for (index, candidate) in candidates.iter().enumerate() {
            if !served[index] && candidate.group == Some(group) {
                push(
                    &mut plan,
                    &mut served,
                    Delivery {
                        receiver: index,
                        packet: Packet::Group,
                        channel: speaker.uuid,
                        category: None,
                        transcode: None,
                    },
                );
            }
        }
    }

    let proximity_allowed = speaker.group_type.is_none_or(GroupType::is_open);
    let speaking = match &speaker_override.speak_from {
        Some(locator) => resolver.resolve(locator),
        None => Some(Point::live(speaker.pose)),
    };
    // An unresolvable speaking position keeps group audio only (docs §6.8).
    let Some(speaking) = speaking else {
        return plan;
    };

    let base = if speaker.whispering {
        settings.whisper_distance
    } else {
        settings.max_voice_distance
    };
    let zone_scale = speaker_override
        .zone
        .and_then(|key| table.zone(key))
        .and_then(|zone| zone.distance)
        .map_or(1.0, |distance| distance / settings.max_voice_distance);
    let scale = zone_scale * speaker_override.distance_multiplier.unwrap_or(1.0);
    let distance = base * scale;
    let legacy_range = if settings.broadcast_range < 0.0 {
        settings.max_voice_distance + 1.0
    } else {
        settings.broadcast_range
    }
    .max(base);
    let range = legacy_range * scale;

    let exempt = speaker_override.spectator_exempt;
    let speaker_subject = Subject {
        uuid: speaker.uuid,
        group: speaker.group,
        zone: speaker_override.zone,
        point: &speaking,
    };

    let ctx = RouteContext {
        table,
        speaker,
        speaker_override,
        speaking: &speaking,
        speaker_subject: &speaker_subject,
        distance,
        proximity_allowed,
    };

    // 2. Routes that outrank proximity.
    for route in table.routes.iter().filter(|route| route.priority > 0) {
        apply_route(
            &ctx,
            route,
            candidates,
            &mut served,
            &mut plan,
            &mut resolver,
            &mut push,
        );
    }

    // 3. Proximity.
    if proximity_allowed {
        let possessed =
            if needs_possession_lookup(table, settings, &speaker.uuid, speaker.is_spectator) {
                speaker.possessed
            } else {
                None
            };
        if let Some(target) = possessed {
            // Upstream sends only to the possessed player and does not fall
            // back to proximity, even if that player cannot receive.
            if let Some(index) = candidates
                .iter()
                .position(|candidate| candidate.uuid == target)
                && !served[index]
            {
                push(
                    &mut plan,
                    &mut served,
                    Delivery {
                        receiver: index,
                        packet: Packet::Group,
                        channel: speaker.uuid,
                        category: None,
                        transcode: None,
                    },
                );
            }
        } else {
            let location_audio = speaker.is_spectator && settings.spectator_interaction && !exempt;
            let range_squared = range * range;
            for (index, candidate) in candidates.iter().enumerate() {
                if served[index] {
                    continue;
                }
                if speaker.group.is_some() && speaker.group == candidate.group {
                    continue;
                }
                if candidate.group_type.is_some_and(GroupType::is_isolated) {
                    continue;
                }
                let Some(pose) = &candidate.pose else {
                    continue;
                };
                let receiver_override = table.override_of(&candidate.uuid);
                let listen_override =
                    receiver_override.and_then(|merged| merged.listen_at.as_ref());
                let listening = match listen_override {
                    Some(locator) => match resolver.resolve(locator) {
                        Some(point) => point,
                        None => continue,
                    },
                    None => Point::live(pose),
                };
                if !zones_allow(
                    table,
                    speaker_override.zone,
                    receiver_override.and_then(|merged| merged.zone),
                ) {
                    continue;
                }
                if listening.world != speaking.world {
                    continue;
                }
                if length_squared(sub(speaking.feet, listening.feet)) > range_squared {
                    continue;
                }
                let packet = if speaker_override.speak_from.is_none() && listen_override.is_none() {
                    if location_audio {
                        Packet::Location {
                            position: speaker.pose.eye,
                            distance,
                        }
                    } else {
                        Packet::Player {
                            distance,
                            whispering: speaker.whispering,
                        }
                    }
                } else {
                    Packet::Location {
                        position: translate_to_camera(pose.eye, listening.ear, speaking.ear),
                        distance,
                    }
                };
                push(
                    &mut plan,
                    &mut served,
                    Delivery {
                        receiver: index,
                        packet,
                        channel: speaker.uuid,
                        category: None,
                        transcode: None,
                    },
                );
            }
        }
    }

    // 4. Remaining routes.
    for route in table.routes.iter().filter(|route| route.priority <= 0) {
        apply_route(
            &ctx,
            route,
            candidates,
            &mut served,
            &mut plan,
            &mut resolver,
            &mut push,
        );
    }

    plan
}

struct RouteContext<'a> {
    table: &'a CompiledTable,
    speaker: &'a Speaker<'a>,
    speaker_override: &'a MergedOverride,
    speaking: &'a Point,
    speaker_subject: &'a Subject<'a>,
    distance: f64,
    proximity_allowed: bool,
}

#[allow(clippy::too_many_arguments)]
fn apply_route(
    ctx: &RouteContext<'_>,
    route: &Route,
    candidates: &[Candidate],
    served: &mut [bool],
    plan: &mut Plan,
    resolver: &mut Resolver<'_>,
    push: &mut dyn FnMut(&mut Plan, &mut [bool], Delivery),
) {
    if !(ctx.proximity_allowed || route.include_group_audio) {
        return;
    }
    if ctx.speaker.whispering && !route.relay_whisper {
        return;
    }
    if !matches(&route.from, ctx.speaker_subject, resolver) {
        return;
    }
    let distance = route.distance.unwrap_or(ctx.distance);
    let gain = route.gain.clamp(0.0, 1.0);
    let suppress = route.gain == 0.0;
    let transcode = (route.effect.is_some() || route.gain > 1.0).then(|| TranscodeKey {
        effect: route.effect,
        boost_milli: if route.gain > 1.0 {
            // Bounded by validation (gain <= 4).
            (route.gain * 1000.0).round().clamp(1000.0, 4000.0) as u32
        } else {
            1000
        },
    });
    let channel = route
        .category
        .as_deref()
        .map_or(ctx.speaker.uuid, |category| {
            pumpkin_voice_api::category_channel_id(ctx.speaker.uuid, category)
        });

    for (index, candidate) in candidates.iter().enumerate() {
        if served.get(index).copied().unwrap_or(true) {
            continue;
        }
        if ctx.speaker.group.is_some() && ctx.speaker.group == candidate.group {
            continue;
        }
        if candidate.group_type.is_some_and(GroupType::is_isolated) && !route.reach_isolated_groups
        {
            continue;
        }
        let Some(pose) = &candidate.pose else {
            continue;
        };
        let receiver_override = ctx.table.override_of(&candidate.uuid);
        let listen_override = receiver_override.and_then(|merged| merged.listen_at.as_ref());
        let listening = match listen_override {
            Some(locator) => match resolver.resolve(locator) {
                Some(point) => point,
                None => continue,
            },
            None => Point::live(pose),
        };
        let receiver_zone = receiver_override.and_then(|merged| merged.zone);
        let subject = Subject {
            uuid: candidate.uuid,
            group: candidate.group,
            zone: receiver_zone,
            point: &listening,
        };
        if !matches(&route.to, &subject, resolver) {
            continue;
        }
        if suppress {
            if let Some(slot) = served.get_mut(index) {
                *slot = true;
            }
            continue;
        }
        let camera = pose.eye;
        let packet = match &route.render {
            Render::Entity
                if gain >= UNITY_GAIN
                    && ctx.speaker_override.speak_from.is_none()
                    && listen_override.is_none()
                    && ctx.speaker.pose.world == pose.world
                    && length_squared(sub(ctx.speaker.pose.eye, camera)) <= distance * distance =>
            {
                Some(Packet::Player {
                    distance,
                    whispering: ctx.speaker.whispering,
                })
            }
            Render::Entity => locational(ctx.speaking, &listening, camera, gain, distance),
            Render::Locational(anchor) => {
                let anchor = match anchor {
                    Some(locator) => resolver.resolve(locator),
                    None => Some(ctx.speaking.clone()),
                };
                anchor.and_then(|anchor| locational(&anchor, &listening, camera, gain, distance))
            }
            Render::Overhead { y, height } => {
                let ceiling = y.or_else(|| {
                    receiver_zone
                        .and_then(|key| ctx.table.zone(key))
                        .and_then(|zone| zone.ceiling_y)
                });
                let h = match ceiling {
                    Some(ceiling) => ceiling - listening.ear[1],
                    None => height.unwrap_or(geometry::DEFAULT_OVERHEAD_HEIGHT),
                };
                let placement = geometry::overhead(camera, h, gain, distance);
                Some(Packet::Location {
                    position: placement.position,
                    distance: placement.distance,
                })
            }
            Render::Static if gain >= UNITY_GAIN => Some(Packet::Group),
            Render::Static => {
                let placement = geometry::overhead(camera, STATIC_FALLBACK_HEIGHT, gain, distance);
                Some(Packet::Location {
                    position: placement.position,
                    distance: placement.distance,
                })
            }
        };
        let Some(packet) = packet else {
            continue;
        };
        push(
            plan,
            served,
            Delivery {
                receiver: index,
                packet,
                channel,
                category: route.category.clone(),
                transcode,
            },
        );
    }
}

fn locational(
    anchor: &Point,
    listening: &Point,
    camera: Vec3,
    gain: f64,
    distance: f64,
) -> Option<Packet> {
    if anchor.world != listening.world {
        return None;
    }
    geometry::locational(camera, listening.ear, anchor.ear, gain, distance).map(|placement| {
        Packet::Location {
            position: placement.position,
            distance: placement.distance,
        }
    })
}

#[cfg(test)]
mod tests;
