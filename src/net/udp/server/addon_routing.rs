//! Host-side glue of the addon API: gathers the per-frame snapshot (host
//! calls), runs the pure planner, then checks permissions and sends.
//! Only used while [`AddonApi::is_active`]; otherwise the original routing
//! in `server.rs` runs unchanged.

use std::collections::HashMap;
use std::time::Instant;

use pumpkin_plugin_api::{Player, Server};
use uuid::Uuid;

use super::UdpServer;
use crate::addon::CategoryChange;
use crate::addon::plan::{self, Candidate, Packet, Pose, Settings, Speaker, TranscodeKey};
use crate::net::udp::crypto::{encode_packet, send_encoded_packet};
use crate::net::voice_packets::{
    GroupSoundPacket, LocationSoundPacket, MicPacket, PlayerSoundPacket, VoicePacket,
};
use crate::state::PlayerState;
use crate::util::permission_notice::VoicePermission;

fn pose_of(player: &Player, with_eye: bool) -> Pose {
    let feet = player.get_position();
    let feet = [feet.0, feet.1, feet.2];
    let eye = if with_eye {
        let eye = player.as_entity().get_eye_position();
        [eye.0, eye.1, eye.2]
    } else {
        // Only differences between camera and ear are used when receivers
        // have no listening override, so any common point works.
        feet
    };
    Pose {
        world: player.get_world().get_id(),
        feet,
        eye,
    }
}

impl UdpServer {
    /// Once per tick: expire addon leases and announce category changes.
    pub(super) fn addon_tick(&self, server: &Server) {
        if !self.addon.needs_tick() {
            return;
        }
        let output = self.addon.tick(Instant::now());
        for plugin in output.expired {
            tracing::info!(
                "{}",
                crate::i18n::translate_str_with(
                    crate::i18n::default_locale(),
                    "log.api.state_expired",
                    &[plugin],
                )
            );
        }
        for change in output.category_changes {
            match change {
                CategoryChange::Add(category) => {
                    crate::net::sync::broadcast_add_category(
                        server,
                        &self.state_manager,
                        &category,
                    );
                }
                CategoryChange::Remove(id) => {
                    crate::net::sync::broadcast_remove_category(server, &self.state_manager, &id);
                }
            }
        }
    }

    /// Routes one microphone frame through the addon planner.
    pub(super) fn route_with_addons(
        &self,
        server: &Server,
        speaker_id: Uuid,
        speaker_state: &PlayerState,
        speaker_player: &Player,
        mic: &MicPacket,
    ) {
        let settings = {
            let config = crate::config::CONFIG
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Settings {
                max_voice_distance: config.max_voice_distance,
                whisper_distance: config.whisper_distance,
                broadcast_range: config.broadcast_range,
                spectator_interaction: config.spectator_interaction,
                spectator_player_possession: config.spectator_player_possession,
                max_deliveries: config.api.max_deliveries_per_frame as usize,
            }
        };
        let table = self.addon.table();
        let is_spectator = matches!(
            speaker_player.get_gamemode(),
            pumpkin_plugin_api::common::GameMode::Spectator
        );
        let group_type = speaker_state
            .group
            .and_then(|group| self.state_manager.get_group_sync(&group))
            .map(|group| group.group_type);
        let speaker_pose = pose_of(speaker_player, true);

        let possessed =
            if plan::needs_possession_lookup(&table, &settings, &speaker_id, is_spectator) {
                let camera = speaker_player.get_camera_entity_id();
                server
                    .get_all_players()
                    .into_iter()
                    .find(|player| {
                        player.as_entity().get_id() == camera
                            && crate::util::wit_uuid_to_uuid(player.get_id()) != speaker_id
                    })
                    .map(|player| crate::util::wit_uuid_to_uuid(player.get_id()))
            } else {
                None
            };

        let targets = self.state_manager.get_audio_targets_sync(speaker_id);
        let with_eyes = plan::needs_receiver_eyes(&table);
        let mut players: Vec<Option<Player>> = Vec::with_capacity(targets.len());
        let mut candidates: Vec<Candidate> = Vec::with_capacity(targets.len());
        for target in &targets {
            let player = server.get_player_by_uuid(crate::util::uuid_to_wit_uuid(target.uuid));
            candidates.push(Candidate {
                uuid: target.uuid,
                group: target.group,
                group_type: target.group_type,
                pose: player.as_ref().map(|player| pose_of(player, with_eyes)),
            });
            players.push(player);
        }

        let speaker = Speaker {
            uuid: speaker_id,
            group: speaker_state.group,
            group_type,
            pose: &speaker_pose,
            is_spectator,
            whispering: mic.whispering,
            possessed,
        };
        // `follow` locators: receivers and the speaker are known; anyone else
        // is looked up (once per frame, cached by the planner).
        let mut locate = |player: Uuid| -> Option<Pose> {
            if player == speaker_id {
                return Some(speaker_pose.clone());
            }
            if let Some(index) = targets.iter().position(|target| target.uuid == player)
                && let Some(Some(handle)) = players.get(index)
            {
                return Some(pose_of(handle, true));
            }
            server
                .get_player_by_uuid(crate::util::uuid_to_wit_uuid(player))
                .map(|handle| pose_of(&handle, true))
        };
        let plan = plan::plan_frame(&table, &settings, &speaker, &candidates, &mut locate);
        if plan.dropped > 0 {
            tracing::debug!(
                "{}",
                crate::i18n::translate_str_with(
                    crate::i18n::default_locale(),
                    "log.api.deliveries_dropped",
                    &[plan.dropped.to_string(), speaker_id.to_string()],
                )
            );
        }

        // Effects: one decode per speaker and one encode per variant, inside
        // the transcoder's per-tick budget. Any failure keeps the original.
        let mut variants: HashMap<TranscodeKey, Vec<u8>> = HashMap::new();
        if plan
            .deliveries
            .iter()
            .any(|delivery| delivery.transcode.is_some())
        {
            let now = Instant::now();
            let degraded = self.addon.with_transcoder(|transcoder| {
                for key in plan
                    .deliveries
                    .iter()
                    .filter_map(|delivery| delivery.transcode)
                {
                    if variants.contains_key(&key) {
                        continue;
                    }
                    if let Ok(bytes) = transcoder.transcode(
                        speaker_id,
                        mic.sequence_number,
                        &mic.data,
                        key,
                        &table.effects,
                        now,
                    ) {
                        variants.insert(key, bytes);
                    }
                }
                transcoder.take_degraded()
            });
            if degraded > 0 && self.addon.should_log_degraded(now) {
                tracing::info!(
                    "{}",
                    crate::i18n::translate_str(
                        crate::i18n::default_locale(),
                        "log.api.transcode_degraded"
                    )
                );
            }
        }

        for delivery in plan.deliveries {
            let (Some(target), Some(Some(player))) = (
                targets.get(delivery.receiver),
                players.get(delivery.receiver),
            ) else {
                continue;
            };
            if !self.has_voice_permission(player, VoicePermission::Listen) {
                tracing::debug!(
                    "{}",
                    crate::i18n::translate_str_with(
                        crate::i18n::default_locale(),
                        "log.udp.listen_permission_missing",
                        &[target.uuid.to_string()],
                    )
                );
                continue;
            }
            let data = delivery
                .transcode
                .and_then(|key| variants.get(&key))
                .unwrap_or(&mic.data)
                .clone();
            let packet = match delivery.packet {
                Packet::Group => VoicePacket::GroupSound(GroupSoundPacket {
                    channel_id: delivery.channel,
                    sender: speaker_id,
                    data,
                    sequence_number: mic.sequence_number,
                    category: delivery.category,
                }),
                Packet::Player {
                    distance,
                    whispering,
                } => VoicePacket::PlayerSound(PlayerSoundPacket {
                    channel_id: delivery.channel,
                    sender: speaker_id,
                    data,
                    sequence_number: mic.sequence_number,
                    distance: distance as f32,
                    whispering,
                    category: delivery.category,
                }),
                Packet::Location { position, distance } => {
                    VoicePacket::LocationSound(LocationSoundPacket {
                        channel_id: delivery.channel,
                        sender: speaker_id,
                        location: position,
                        data,
                        sequence_number: mic.sequence_number,
                        distance: distance as f32,
                        category: delivery.category,
                    })
                }
            };
            let _ = send_encoded_packet(
                &self.socket,
                target.socket_addr,
                &encode_packet(&packet),
                &target.secret,
            );
        }
    }
}
