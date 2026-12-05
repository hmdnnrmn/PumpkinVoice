//! Decode once per speaker, re-encode once per (speaker, effect), under a
//! per-tick CPU budget (docs/ADDON_API.md §7). Codec state is created lazily
//! and evicted when idle. Every failure path returns `None`, which makes the
//! caller send the original frame instead.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use opus_pure::{Application, Bandwidth, OpusDecoder, OpusEncoder};
use pumpkin_voice_api as api;
use uuid::Uuid;

use super::compile::EffectSpec;
use super::dsp::EffectChain;
use super::plan::TranscodeKey;
use crate::net::voice_packets::MAX_OPUS_PAYLOAD_SIZE;

/// Opus frame sizes (samples at 48 kHz) the encoder accepts and the SVC
/// client produces (it uses 20 ms).
const VALID_FRAME_SIZES: [usize; 6] = [120, 240, 480, 960, 1920, 2880];
/// Largest Opus packet duration (120 ms) at 48 kHz.
const MAX_FRAME_SAMPLES: usize = 5760;
const SWEEP_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TranscodeSettings {
    pub enabled: bool,
    pub budget: Duration,
    pub max_streams: usize,
    pub complexity: i32,
    pub idle: Duration,
    pub application: Application,
}

impl TranscodeSettings {
    #[must_use]
    pub fn from_config(config: &crate::config::VoicechatConfig) -> Self {
        Self {
            enabled: config.api.transcode,
            budget: Duration::from_micros(config.api.transcode_budget_us),
            max_streams: config.api.max_transcode_streams as usize,
            complexity: i32::from(config.api.transcode_complexity),
            idle: Duration::from_millis(config.api.transcode_idle_ms),
            application: match config.codec.as_str() {
                "AUDIO" => Application::Audio,
                "RESTRICTED_LOWDELAY" => Application::RestrictedLowDelay,
                _ => Application::Voip,
            },
        }
    }
}

struct DecoderSlot {
    decoder: OpusDecoder,
    pcm: Vec<f32>,
    samples: usize,
    /// Sequence number of the frame currently in `pcm`.
    sequence: Option<i64>,
    last_used: Instant,
}

struct EncoderSlot {
    encoder: OpusEncoder,
    chain: EffectChain,
    scratch: Vec<f32>,
    last_used: Instant,
}

/// Why a frame was not transcoded (for statistics and tests).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fallback {
    Disabled,
    Budget,
    Streams,
    Codec,
}

pub struct Transcoder {
    settings: TranscodeSettings,
    decoders: HashMap<Uuid, DecoderSlot>,
    encoders: HashMap<(Uuid, TranscodeKey), EncoderSlot>,
    spent: Duration,
    last_sweep: Option<Instant>,
    /// Fallbacks because of the budget or the stream cap since the last
    /// [`Transcoder::take_degraded`].
    degraded: u64,
}

impl Transcoder {
    #[must_use]
    pub fn new(settings: TranscodeSettings) -> Self {
        Self {
            settings,
            decoders: HashMap::new(),
            encoders: HashMap::new(),
            spent: Duration::ZERO,
            last_sweep: None,
            degraded: 0,
        }
    }

    #[must_use]
    pub fn settings(&self) -> &TranscodeSettings {
        &self.settings
    }

    /// Number of live encoder streams.
    #[must_use]
    pub fn streams(&self) -> usize {
        self.encoders.len()
    }

    /// Time spent in the current tick.
    #[must_use]
    pub fn spent(&self) -> Duration {
        self.spent
    }

    /// Returns and resets the degradation counter.
    pub fn take_degraded(&mut self) -> u64 {
        std::mem::take(&mut self.degraded)
    }

    /// Starts a new server tick: resets the budget and, about once a second,
    /// evicts idle codec state.
    pub fn begin_tick(&mut self, now: Instant) {
        self.spent = Duration::ZERO;
        if self
            .last_sweep
            .is_some_and(|last| now.saturating_duration_since(last) < SWEEP_INTERVAL)
        {
            return;
        }
        self.last_sweep = Some(now);
        let idle = self.settings.idle;
        self.decoders
            .retain(|_, slot| now.saturating_duration_since(slot.last_used) < idle);
        self.encoders
            .retain(|_, slot| now.saturating_duration_since(slot.last_used) < idle);
    }

    /// Drops all state of a speaker (end of transmission, or leaving).
    pub fn reset_speaker(&mut self, speaker: &Uuid) {
        self.decoders.remove(speaker);
        self.encoders.retain(|(owner, _), _| owner != speaker);
    }

    /// Returns the re-encoded frame for `key`, or why it could not be made.
    /// An empty frame (end of transmission) passes through and resets the
    /// speaker's codec state.
    pub fn transcode(
        &mut self,
        speaker: Uuid,
        sequence: i64,
        opus: &[u8],
        key: TranscodeKey,
        effects: &[EffectSpec],
        now: Instant,
    ) -> Result<Vec<u8>, Fallback> {
        if !self.settings.enabled {
            return Err(Fallback::Disabled);
        }
        if opus.is_empty() {
            self.reset_speaker(&speaker);
            return Ok(Vec::new());
        }
        if self.spent >= self.settings.budget {
            self.degraded = self.degraded.saturating_add(1);
            return Err(Fallback::Budget);
        }
        if !self.encoders.contains_key(&(speaker, key))
            && self.encoders.len() >= self.settings.max_streams
        {
            self.degraded = self.degraded.saturating_add(1);
            return Err(Fallback::Streams);
        }

        let started = Instant::now();
        let result = self.transcode_inner(speaker, sequence, opus, key, effects, now);
        self.spent = self.spent.saturating_add(started.elapsed());
        result
    }

    fn transcode_inner(
        &mut self,
        speaker: Uuid,
        sequence: i64,
        opus: &[u8],
        key: TranscodeKey,
        effects: &[EffectSpec],
        now: Instant,
    ) -> Result<Vec<u8>, Fallback> {
        let decoder = match self.decoders.entry(speaker) {
            std::collections::hash_map::Entry::Occupied(slot) => slot.into_mut(),
            std::collections::hash_map::Entry::Vacant(slot) => slot.insert(DecoderSlot {
                decoder: OpusDecoder::new(48_000, 1).map_err(|_| Fallback::Codec)?,
                pcm: vec![0.0; MAX_FRAME_SAMPLES],
                samples: 0,
                sequence: None,
                last_used: now,
            }),
        };
        decoder.last_used = now;
        if decoder.sequence != Some(sequence) {
            decoder.sequence = None;
            let samples = decoder
                .decoder
                .decode(opus, MAX_FRAME_SAMPLES, &mut decoder.pcm)
                .map_err(|_| Fallback::Codec)?;
            decoder.samples = samples;
            decoder.sequence = Some(sequence);
        }
        let samples = decoder.samples;
        if !VALID_FRAME_SIZES.contains(&samples) {
            return Err(Fallback::Codec);
        }
        let Some(pcm) = decoder.pcm.get(..samples) else {
            return Err(Fallback::Codec);
        };

        let effect = key.effect.and_then(|index| effects.get(index as usize));
        let encoder = match self.encoders.entry((speaker, key)) {
            std::collections::hash_map::Entry::Occupied(slot) => slot.into_mut(),
            std::collections::hash_map::Entry::Vacant(slot) => {
                let mut encoder = OpusEncoder::new(48_000, 1, self.settings.application)
                    .map_err(|_| Fallback::Codec)?;
                encoder.complexity = self.settings.complexity;
                encoder.max_bandwidth = effect
                    .and_then(|effect| effect.bandwidth)
                    .map_or(Bandwidth::Fullband, opus_bandwidth);
                slot.insert(EncoderSlot {
                    encoder,
                    chain: EffectChain::new(effect, f64::from(key.boost_milli) / 1000.0),
                    scratch: Vec::with_capacity(MAX_FRAME_SAMPLES),
                    last_used: now,
                })
            }
        };
        encoder.last_used = now;
        encoder.scratch.clear();
        encoder.scratch.extend_from_slice(pcm);
        encoder.chain.process(&mut encoder.scratch);
        let mut packet = vec![0u8; MAX_OPUS_PAYLOAD_SIZE];
        let length = encoder
            .encoder
            .encode(&encoder.scratch, samples, &mut packet)
            .map_err(|_| Fallback::Codec)?;
        if length == 0 || length > MAX_OPUS_PAYLOAD_SIZE {
            return Err(Fallback::Codec);
        }
        packet.truncate(length);
        Ok(packet)
    }
}

fn opus_bandwidth(bandwidth: api::Bandwidth) -> Bandwidth {
    match bandwidth {
        api::Bandwidth::Narrowband => Bandwidth::Narrowband,
        api::Bandwidth::Mediumband => Bandwidth::Mediumband,
        api::Bandwidth::Wideband => Bandwidth::Wideband,
        api::Bandwidth::Superwideband => Bandwidth::Superwideband,
        api::Bandwidth::Fullband => Bandwidth::Fullband,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> TranscodeSettings {
        TranscodeSettings {
            enabled: true,
            budget: Duration::from_secs(10),
            max_streams: 4,
            complexity: 2,
            idle: Duration::from_secs(10),
            application: Application::Voip,
        }
    }

    /// 20 ms frames of a 200 Hz + 4 kHz mix, Opus-encoded as a client would.
    fn speech_like(frames: usize) -> Vec<Vec<u8>> {
        let mut encoder = OpusEncoder::new(48_000, 1, Application::Voip).unwrap();
        (0..frames)
            .map(|frame| {
                let pcm: Vec<f32> = (0..960)
                    .map(|n| {
                        let t = (frame * 960 + n) as f32 / 48_000.0;
                        0.3 * (std::f32::consts::TAU * 200.0 * t).sin()
                            + 0.3 * (std::f32::consts::TAU * 4000.0 * t).sin()
                    })
                    .collect();
                let mut out = vec![0u8; 1275];
                let length = encoder.encode(&pcm, 960, &mut out).unwrap();
                out.truncate(length);
                out
            })
            .collect()
    }

    /// Energy near `frequency` (Goertzel) of the decoded second half.
    fn tone_energy(packets: &[Vec<u8>], frequency: f32) -> f32 {
        let mut decoder = OpusDecoder::new(48_000, 1).unwrap();
        let mut pcm = Vec::new();
        for packet in packets {
            let mut frame = vec![0.0f32; 5760];
            let n = decoder.decode(packet, 5760, &mut frame).unwrap();
            pcm.extend_from_slice(&frame[..n]);
        }
        let tail = &pcm[pcm.len() / 2..];
        let k = 2.0 * (std::f32::consts::TAU * frequency / 48_000.0).cos();
        let (mut s1, mut s2) = (0.0f32, 0.0f32);
        for sample in tail {
            let s = sample + k * s1 - s2;
            s2 = s1;
            s1 = s;
        }
        (s1 * s1 + s2 * s2 - k * s1 * s2).sqrt() / tail.len() as f32
    }

    fn muffle() -> Vec<EffectSpec> {
        vec![EffectSpec {
            gain: 1.0,
            lowpass_hz: Some(900.0),
            highpass_hz: None,
            stages: 2,
            bandwidth: Some(api::Bandwidth::Narrowband),
            soft_clip: true,
        }]
    }

    const MUFFLED: TranscodeKey = TranscodeKey {
        effect: Some(0),
        boost_milli: 1000,
    };

    #[test]
    fn muffle_effect_removes_the_high_tone_after_a_real_opus_round_trip() {
        let input = speech_like(50);
        let mut transcoder = Transcoder::new(settings());
        let now = Instant::now();
        let speaker = Uuid::from_u128(1);
        let output: Vec<Vec<u8>> = input
            .iter()
            .enumerate()
            .map(|(sequence, packet)| {
                transcoder
                    .transcode(speaker, sequence as i64, packet, MUFFLED, &muffle(), now)
                    .unwrap()
            })
            .collect();
        let low_in = tone_energy(&input, 200.0);
        let high_in = tone_energy(&input, 4000.0);
        let low_out = tone_energy(&output, 200.0);
        let high_out = tone_energy(&output, 4000.0);
        assert!(high_in > 0.05 && low_in > 0.05, "input {low_in} {high_in}");
        assert!(
            low_out > 0.5 * low_in,
            "low tone kept: {low_out} vs {low_in}"
        );
        assert!(
            high_out < 0.05 * high_in,
            "high tone removed: {high_out} vs {high_in}"
        );
    }

    #[test]
    fn one_decode_per_frame_and_one_encoder_per_key() {
        let input = speech_like(3);
        let mut transcoder = Transcoder::new(settings());
        let now = Instant::now();
        let speaker = Uuid::from_u128(1);
        let louder = TranscodeKey {
            effect: None,
            boost_milli: 1500,
        };
        for (sequence, packet) in input.iter().enumerate() {
            let a = transcoder.transcode(speaker, sequence as i64, packet, MUFFLED, &muffle(), now);
            let b = transcoder.transcode(speaker, sequence as i64, packet, louder, &muffle(), now);
            assert!(a.is_ok() && b.is_ok());
        }
        assert_eq!(transcoder.decoders.len(), 1);
        assert_eq!(transcoder.streams(), 2);

        // End of transmission passes through and resets the speaker.
        assert_eq!(
            transcoder.transcode(speaker, 9, &[], MUFFLED, &muffle(), now),
            Ok(Vec::new())
        );
        assert_eq!(transcoder.streams(), 0);
        assert!(transcoder.decoders.is_empty());
    }

    #[test]
    fn budget_stream_cap_and_errors_fall_back() {
        let input = speech_like(2);
        let now = Instant::now();
        let mut transcoder = Transcoder::new(TranscodeSettings {
            budget: Duration::ZERO,
            ..settings()
        });
        assert_eq!(
            transcoder.transcode(Uuid::from_u128(1), 0, &input[0], MUFFLED, &muffle(), now),
            Err(Fallback::Budget)
        );
        assert_eq!(transcoder.take_degraded(), 1);
        assert_eq!(transcoder.take_degraded(), 0);

        let mut transcoder = Transcoder::new(TranscodeSettings {
            max_streams: 1,
            ..settings()
        });
        assert!(
            transcoder
                .transcode(Uuid::from_u128(1), 0, &input[0], MUFFLED, &muffle(), now)
                .is_ok()
        );
        assert_eq!(
            transcoder.transcode(Uuid::from_u128(2), 0, &input[0], MUFFLED, &muffle(), now),
            Err(Fallback::Streams)
        );

        let mut disabled = Transcoder::new(TranscodeSettings {
            enabled: false,
            ..settings()
        });
        assert_eq!(
            disabled.transcode(Uuid::from_u128(1), 0, &input[0], MUFFLED, &muffle(), now),
            Err(Fallback::Disabled)
        );

        // Garbage never panics.
        let mut transcoder = Transcoder::new(settings());
        let mut seed = 7u32;
        for sequence in 0..2000 {
            let length = (seed % 400) as usize + 1;
            let packet: Vec<u8> = (0..length)
                .map(|_| {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                    (seed >> 16) as u8
                })
                .collect();
            let _ = transcoder.transcode(
                Uuid::from_u128(3),
                sequence,
                &packet,
                MUFFLED,
                &muffle(),
                now,
            );
        }
    }

    #[test]
    fn idle_streams_are_evicted() {
        let input = speech_like(1);
        let mut transcoder = Transcoder::new(settings());
        let start = Instant::now();
        transcoder
            .transcode(Uuid::from_u128(1), 0, &input[0], MUFFLED, &muffle(), start)
            .unwrap();
        transcoder.begin_tick(start + Duration::from_secs(5));
        assert_eq!(transcoder.streams(), 1);
        transcoder.begin_tick(start + Duration::from_secs(11));
        assert_eq!(transcoder.streams(), 0);
        assert!(transcoder.decoders.is_empty());
    }

    /// Per-frame cost of one effected stream (decode + filter + encode).
    /// `cargo test --release --target x86_64-unknown-linux-gnu
    /// benchmark_effected_stream -- --ignored --nocapture`
    #[test]
    #[ignore = "manual microbenchmark"]
    fn benchmark_effected_stream() {
        let input = speech_like(500);
        for complexity in [0, 2, 5] {
            let mut transcoder = Transcoder::new(TranscodeSettings {
                complexity,
                ..settings()
            });
            let started = Instant::now();
            for (sequence, packet) in input.iter().enumerate() {
                transcoder
                    .transcode(
                        Uuid::from_u128(1),
                        sequence as i64,
                        packet,
                        MUFFLED,
                        &muffle(),
                        Instant::now(),
                    )
                    .unwrap();
            }
            eprintln!(
                "effected_stream complexity={complexity} frames={} us_per_frame={:.1}",
                input.len(),
                started.elapsed().as_secs_f64() * 1e6 / input.len() as f64
            );
        }
    }
}
