//! The effect chain applied between decoding and re-encoding
//! (docs/ADDON_API.md §7): gain, Butterworth high-pass and low-pass made of
//! cascaded biquads, and Opus's soft clipper. Pure and allocation-free per
//! frame once built.

use opus_pure::SoftClip;

use super::compile::EffectSpec;

/// Simple Voice Chat always uses 48 kHz mono.
pub const SAMPLE_RATE: f64 = 48_000.0;
const NYQUIST_GUARD: f64 = 0.45;

/// One second-order section, transposed direct form II, normalised by `a0`.
#[derive(Clone, Debug)]
pub struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Biquad {
    fn from_coefficients(b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) -> Self {
        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    /// RBJ cookbook low-pass.
    #[must_use]
    pub fn lowpass(cutoff: f64, q: f64) -> Self {
        let w0 = std::f64::consts::TAU * clamp_cutoff(cutoff) / SAMPLE_RATE;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * q);
        Self::from_coefficients(
            (1.0 - cos) / 2.0,
            1.0 - cos,
            (1.0 - cos) / 2.0,
            1.0 + alpha,
            -2.0 * cos,
            1.0 - alpha,
        )
    }

    /// RBJ cookbook high-pass.
    #[must_use]
    pub fn highpass(cutoff: f64, q: f64) -> Self {
        let w0 = std::f64::consts::TAU * clamp_cutoff(cutoff) / SAMPLE_RATE;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * q);
        Self::from_coefficients(
            (1.0 + cos) / 2.0,
            -(1.0 + cos),
            (1.0 + cos) / 2.0,
            1.0 + alpha,
            -2.0 * cos,
            1.0 - alpha,
        )
    }

    #[inline]
    pub fn process(&mut self, input: f64) -> f64 {
        let output = self.b0 * input + self.z1;
        self.z1 = self.b1 * input - self.a1 * output + self.z2;
        self.z2 = self.b2 * input - self.a2 * output;
        output
    }
}

fn clamp_cutoff(cutoff: f64) -> f64 {
    if cutoff.is_finite() {
        cutoff.clamp(10.0, SAMPLE_RATE * NYQUIST_GUARD)
    } else {
        SAMPLE_RATE * NYQUIST_GUARD
    }
}

/// Q factors of the second-order sections of a Butterworth filter of order
/// `2 * stages`, so the cascade has a maximally flat passband.
#[must_use]
pub fn butterworth_q(stages: u8) -> Vec<f64> {
    let order = 2.0 * f64::from(stages.max(1));
    (0..stages.max(1))
        .map(|k| {
            let angle = std::f64::consts::PI * (2.0 * f64::from(k) + 1.0) / (2.0 * order);
            1.0 / (2.0 * angle.cos())
        })
        .collect()
}

/// A configured effect with its per-stream filter state.
#[derive(Clone, Debug)]
pub struct EffectChain {
    gain: f64,
    filters: Vec<Biquad>,
    soft_clip: Option<SoftClip>,
}

impl EffectChain {
    /// `boost` is the extra gain of a route above 1 (1.0 for none).
    #[must_use]
    pub fn new(spec: Option<&EffectSpec>, boost: f64) -> Self {
        let mut filters = Vec::new();
        let (gain, soft_clip) = match spec {
            Some(spec) => {
                let qs = butterworth_q(spec.stages);
                if let Some(cutoff) = spec.highpass_hz {
                    filters.extend(qs.iter().map(|q| Biquad::highpass(cutoff, *q)));
                }
                if let Some(cutoff) = spec.lowpass_hz {
                    filters.extend(qs.iter().map(|q| Biquad::lowpass(cutoff, *q)));
                }
                (spec.gain * boost, spec.soft_clip)
            }
            None => (boost, true),
        };
        Self {
            gain,
            filters,
            soft_clip: soft_clip.then(|| SoftClip::new(1)),
        }
    }

    /// Processes one frame of mono PCM in place.
    pub fn process(&mut self, pcm: &mut [f32]) {
        for sample in pcm.iter_mut() {
            let mut value = f64::from(*sample) * self.gain;
            for filter in &mut self.filters {
                value = filter.process(value);
            }
            *sample = value as f32;
        }
        if let Some(clip) = &mut self.soft_clip {
            clip.apply(pcm);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(frequency: f64, samples: usize) -> Vec<f32> {
        (0..samples)
            .map(|n| {
                (0.5 * (std::f64::consts::TAU * frequency * n as f64 / SAMPLE_RATE).sin()) as f32
            })
            .collect()
    }

    /// RMS of the second half (after the filter has settled).
    fn settled_rms(pcm: &[f32]) -> f64 {
        let tail = &pcm[pcm.len() / 2..];
        (tail.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / tail.len() as f64).sqrt()
    }

    fn spec(lowpass: Option<f64>, highpass: Option<f64>, stages: u8) -> EffectSpec {
        EffectSpec {
            gain: 1.0,
            lowpass_hz: lowpass,
            highpass_hz: highpass,
            stages,
            bandwidth: None,
            soft_clip: false,
        }
    }

    fn run(chain: &mut EffectChain, mut pcm: Vec<f32>) -> Vec<f32> {
        for frame in pcm.chunks_mut(960) {
            chain.process(frame);
        }
        pcm
    }

    #[test]
    fn lowpass_attenuates_a_high_tone_and_keeps_a_low_one() {
        let input_rms = settled_rms(&tone(200.0, 9600));
        let mut chain = EffectChain::new(Some(&spec(Some(900.0), None, 2)), 1.0);
        let low = settled_rms(&run(&mut chain, tone(200.0, 9600)));
        let mut chain = EffectChain::new(Some(&spec(Some(900.0), None, 2)), 1.0);
        let high = settled_rms(&run(&mut chain, tone(4000.0, 9600)));
        // 200 Hz passes almost unchanged; 4 kHz is ~2.2 octaves above the
        // cutoff of a 4th-order filter: about -52 dB.
        assert!(
            (low / input_rms - 1.0).abs() < 0.02,
            "low tone ratio {}",
            low / input_rms
        );
        assert!(
            high / input_rms < 0.01,
            "high tone ratio {}",
            high / input_rms
        );
        // At the cutoff a Butterworth filter is -3 dB regardless of order.
        for stages in 1..=4 {
            let mut chain = EffectChain::new(Some(&spec(Some(900.0), None, stages)), 1.0);
            let at_cutoff = settled_rms(&run(&mut chain, tone(900.0, 19200)));
            assert!(
                (at_cutoff / input_rms - std::f64::consts::FRAC_1_SQRT_2).abs() < 0.02,
                "stages {stages}: {}",
                at_cutoff / input_rms
            );
        }
    }

    #[test]
    fn highpass_attenuates_a_low_tone() {
        let input_rms = settled_rms(&tone(100.0, 9600));
        let mut chain = EffectChain::new(Some(&spec(None, Some(800.0), 2)), 1.0);
        let low = settled_rms(&run(&mut chain, tone(100.0, 9600)));
        let mut chain = EffectChain::new(Some(&spec(None, Some(800.0), 2)), 1.0);
        let high = settled_rms(&run(&mut chain, tone(5000.0, 9600)));
        assert!(low / input_rms < 0.01);
        assert!((high / input_rms - 1.0).abs() < 0.02);
    }

    #[test]
    fn gain_scales_and_soft_clip_bounds_the_output() {
        let input = tone(300.0, 4800);
        let mut chain = EffectChain::new(None, 0.5);
        chain.soft_clip = None;
        let half = run(&mut chain, input.clone());
        assert!((settled_rms(&half) / settled_rms(&input) - 0.5).abs() < 1e-6);

        let mut loud = EffectChain::new(
            Some(&EffectSpec {
                gain: 8.0,
                soft_clip: true,
                ..spec(None, None, 1)
            }),
            4.0,
        );
        let out = run(&mut loud, input);
        assert!(
            out.iter()
                .all(|sample| sample.abs() <= 1.0 && sample.is_finite())
        );
    }

    #[test]
    fn butterworth_sections_have_the_textbook_q() {
        assert!((butterworth_q(1)[0] - std::f64::consts::FRAC_1_SQRT_2).abs() < 1e-12);
        let q = butterworth_q(2);
        assert!((q[0] - 0.541_196_100_146_197).abs() < 1e-9);
        assert!((q[1] - 1.306_562_964_876_376_6).abs() < 1e-9);
    }

    #[test]
    fn cutoffs_are_kept_below_nyquist() {
        let mut filter = Biquad::lowpass(1.0e9, 0.707);
        let mut filter_nan = Biquad::lowpass(f64::NAN, 0.707);
        for n in 0..1000 {
            let x = (n as f64 * 0.3).sin();
            assert!(filter.process(x).is_finite());
            assert!(filter_nan.process(x).is_finite());
        }
    }
}
