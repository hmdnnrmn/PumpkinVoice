//! Placement formulas for routed audio (docs/ADDON_API.md §6.3 and §6.6).
//!
//! The Simple Voice Chat client attenuates positional audio linearly with
//! reference distance 0: `gain = 1 - min(d, D) / D`, where `d` is the distance
//! from its camera to the source and `D` the packet distance
//! (`PositionalAudioUtils.getDistanceVolume`). There is no volume field in the
//! protocol, so every gain below 1 is produced by choosing where the source is.

pub type Vec3 = [f64; 3];

/// Gains at or above this are treated as exactly 1 where a source at the
/// camera would otherwise lose its direction.
pub const UNITY_GAIN: f64 = 0.9999;
/// Smallest height used for overhead sources.
pub const MIN_OVERHEAD_HEIGHT: f64 = 0.5;
/// Overhead height when neither the route nor the listener's zone has one.
pub const DEFAULT_OVERHEAD_HEIGHT: f64 = 2.0;
/// Height used when a `static` route with gain < 1 is rendered overhead.
pub const STATIC_FALLBACK_HEIGHT: f64 = 1.0;

#[must_use]
pub fn add(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

#[must_use]
pub fn sub(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[must_use]
pub fn scale(a: Vec3, factor: f64) -> Vec3 {
    [a[0] * factor, a[1] * factor, a[2] * factor]
}

#[must_use]
pub fn length_squared(a: Vec3) -> f64 {
    a[0] * a[0] + a[1] * a[1] + a[2] * a[2]
}

#[must_use]
pub fn length(a: Vec3) -> f64 {
    length_squared(a).sqrt()
}

/// What the client will compute for a source at `source` heard from `camera`
/// with packet distance `distance` (the formula of the SVC client).
#[must_use]
pub fn client_gain(camera: Vec3, source: Vec3, distance: f64) -> f64 {
    if distance <= 0.0 {
        return 0.0;
    }
    let d = length(sub(source, camera)).min(distance);
    1.0 - d / distance
}

/// A positional packet: where the source is and the packet distance.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    pub position: Vec3,
    pub distance: f64,
}

/// The source of a proximity packet for a listener whose listening position
/// differs from the camera: the speaker's mouth translated into the camera's
/// frame. Distance and direction are as seen from the listening ear.
#[must_use]
pub fn translate_to_camera(camera: Vec3, ear: Vec3, mouth: Vec3) -> Vec3 {
    add(camera, sub(mouth, ear))
}

/// `locational`: a source at `anchor`, heard from `ear`, with route gain `g`
/// (0..=1) and attenuation distance `distance`. Returns `None` when the anchor
/// is out of range. Otherwise the target gain is `g * (1 - d / distance)` and
/// the source is placed on the true direction at the distance that makes the
/// client produce exactly that gain.
#[must_use]
pub fn locational(
    camera: Vec3,
    ear: Vec3,
    anchor: Vec3,
    g: f64,
    distance: f64,
) -> Option<Placement> {
    if distance.is_nan() || distance <= 0.0 {
        return None;
    }
    let delta = sub(anchor, ear);
    let d = length(delta);
    if d > distance {
        return None;
    }
    let target = g.clamp(0.0, 1.0) * (1.0 - d / distance);
    let offset = distance * (1.0 - target);
    // A source exactly at the ear has no direction; straight up keeps the
    // gain exact.
    let position = if d > 1e-9 {
        add(camera, scale(delta, offset / d))
    } else {
        add(camera, [0.0, offset, 0.0])
    };
    Some(Placement { position, distance })
}

/// `overhead`: constant gain `g` from straight above, `height` blocks over
/// the listener. The packet distance is chosen so the client yields `g`.
#[must_use]
pub fn overhead(camera: Vec3, height: f64, g: f64, unity_distance: f64) -> Placement {
    let g = g.clamp(0.0, 1.0);
    if g >= UNITY_GAIN {
        return Placement {
            position: camera,
            distance: unity_distance,
        };
    }
    let h = if height.is_finite() {
        height.max(MIN_OVERHEAD_HEIGHT)
    } else {
        DEFAULT_OVERHEAD_HEIGHT
    };
    Placement {
        position: add(camera, [0.0, h, 0.0]),
        distance: h / (1.0 - g),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPS: f64 = 1e-4;

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() <= EPS,
            "expected {expected}, got {actual}"
        );
    }

    fn direction(a: Vec3) -> Vec3 {
        scale(a, 1.0 / length(a))
    }

    #[test]
    fn locational_gain_is_exact_for_every_route_gain_and_distance() {
        let camera = [100.0, 70.0, -20.0];
        let ear = [5.0, 64.0, 5.0];
        for g in [0.0, 0.05, 0.16, 0.4, 0.5, 0.7, 0.99, 1.0] {
            for anchor in [
                [5.0, 64.0, 15.0],
                [-10.0, 60.0, 5.0],
                [5.0, 64.0, 5.0],
                [30.0, 80.0, 40.0],
            ] {
                let distance = 48.0;
                let d = length(sub(anchor, ear));
                let placement = locational(camera, ear, anchor, g, distance).unwrap();
                let expected = g * (1.0 - d / distance);
                assert_close(
                    client_gain(camera, placement.position, placement.distance),
                    expected,
                );
                assert_eq!(placement.distance, distance);
                if d > 0.0 && expected < 1.0 {
                    // True direction, as seen from the ear, in the camera frame.
                    let heard = direction(sub(placement.position, camera));
                    let real = direction(sub(anchor, ear));
                    for axis in 0..3 {
                        assert_close(heard[axis], real[axis]);
                    }
                }
            }
        }
    }

    #[test]
    fn locational_at_unity_gain_is_the_anchor_translated_into_the_camera_frame() {
        let camera = [0.0, 100.0, 0.0];
        let ear = [10.0, 64.0, 10.0];
        let anchor = [13.0, 68.0, 10.0];
        let placement = locational(camera, ear, anchor, 1.0, 24.0).unwrap();
        for (axis, expected) in [3.0, 104.0, 0.0].into_iter().enumerate() {
            assert_close(placement.position[axis], expected);
        }
        assert_eq!(translate_to_camera(camera, ear, anchor), [3.0, 104.0, 0.0]);
        // Without a listening override the camera is the ear: the anchor itself.
        let placement = locational(ear, ear, anchor, 1.0, 24.0).unwrap();
        for (actual, expected) in placement.position.into_iter().zip(anchor) {
            assert_close(actual, expected);
        }
    }

    #[test]
    fn locational_out_of_range_is_not_delivered() {
        assert!(locational([0.0; 3], [0.0; 3], [49.0, 0.0, 0.0], 1.0, 48.0).is_none());
        assert!(locational([0.0; 3], [0.0; 3], [48.0, 0.0, 0.0], 1.0, 48.0).is_some());
        assert!(locational([0.0; 3], [0.0; 3], [1.0, 0.0, 0.0], 1.0, 0.0).is_none());
        assert!(locational([0.0; 3], [0.0; 3], [1.0, 0.0, 0.0], 1.0, f64::NAN).is_none());
    }

    #[test]
    fn overhead_gain_is_exact_and_independent_of_the_listener() {
        for camera in [[0.0, 64.0, 0.0], [500.0, -30.0, 12.5]] {
            for g in [0.05, 0.4, 0.7, 0.9, 0.999] {
                for height in [0.1, 0.5, 3.0, 54.0] {
                    let placement = overhead(camera, height, g, 48.0);
                    assert_close(
                        client_gain(camera, placement.position, placement.distance),
                        g,
                    );
                    // Straight above.
                    assert_eq!(placement.position[0], camera[0]);
                    assert_eq!(placement.position[2], camera[2]);
                    assert!(placement.position[1] >= camera[1] + MIN_OVERHEAD_HEIGHT);
                }
            }
            let unity = overhead(camera, 10.0, 1.0, 48.0);
            assert_eq!(unity.position, camera);
            assert_eq!(unity.distance, 48.0);
            assert_close(client_gain(camera, unity.position, unity.distance), 1.0);
        }
    }

    #[test]
    fn overhead_sits_at_the_ceiling_when_it_is_above_the_ear() {
        let placement = overhead([0.0, 64.0, 0.0], 54.0, 0.5, 48.0);
        assert_close(placement.position[1], 118.0);
        assert_close(placement.distance, 108.0);
    }
}
