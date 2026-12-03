//! Pure DSP: no allocation, no I/O, safe to call from the audio thread.
//! Internal channel order is SMPTE/ITU: L R C LFE Ls Rs.

use std::f32::consts::{FRAC_1_SQRT_2, FRAC_PI_2};

pub const L: usize = 0;
pub const R: usize = 1;
pub const C: usize = 2;
pub const LFE: usize = 3;
pub const LS: usize = 4;
pub const RS: usize = 5;
pub const CHANNELS: usize = 6;
pub const NAMES: [&str; CHANNELS] = ["L", "R", "C", "LFE", "Ls", "Rs"];

/// Speakers clockwise from front centre (ITU-R BS.775 angles, degrees).
const RING: [(usize, f32); 5] = [(C, 0.0), (R, 30.0), (RS, 110.0), (LS, 250.0), (L, 330.0)];

/// Pairwise constant-power pan. `azimuth_deg`: 0 = front, 90 = right, 180 = rear.
/// LFE is never fed by the panner; use a separate send.
pub fn pan_gains(azimuth_deg: f32) -> [f32; CHANNELS] {
    let az = azimuth_deg.rem_euclid(360.0);
    let mut g = [0.0f32; CHANNELS];
    for i in 0..RING.len() {
        let (ch_a, a0) = RING[i];
        let (ch_b, mut a1) = RING[(i + 1) % RING.len()];
        if a1 <= a0 {
            a1 += 360.0;
        }
        let x = if az < a0 { az + 360.0 } else { az };
        if x >= a0 && x <= a1 {
            let theta = (x - a0) / (a1 - a0) * FRAC_PI_2;
            g[ch_a] = theta.cos();
            g[ch_b] = theta.sin();
            break;
        }
    }
    g
}

/// ITU-R BS.775 stereo downmix of one 6-channel frame (LFE omitted).
pub fn downmix_stereo(f: &[f32; CHANNELS]) -> (f32, f32) {
    let k = 1.0 / (1.0 + FRAC_1_SQRT_2); // prevents clipping at full scale
    (
        (f[L] + FRAC_1_SQRT_2 * f[C] + FRAC_1_SQRT_2 * f[LS]) * k,
        (f[R] + FRAC_1_SQRT_2 * f[C] + FRAC_1_SQRT_2 * f[RS]) * k,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_is_constant() {
        for deg in 0..360 {
            let g = pan_gains(deg as f32);
            let p: f32 = g.iter().map(|x| x * x).sum();
            assert!((p - 1.0).abs() < 1e-4, "az {deg}: power {p}");
        }
    }

    #[test]
    fn cardinal_points() {
        assert!((pan_gains(0.0)[C] - 1.0).abs() < 1e-6);
        assert!((pan_gains(30.0)[R] - 1.0).abs() < 1e-6);
        assert!((pan_gains(250.0)[LS] - 1.0).abs() < 1e-6);
        assert_eq!(pan_gains(123.0)[LFE], 0.0);
    }
}

// ---------------------------------------------------------------------------
// Headphone virtualizer (approximate binaural model, not a measured HRTF).
// Each of the five speakers is rendered with:
//   - interaural time difference (Woodworth model, integer-sample delay)
//   - head shadow on the far ear (low-pass + level drop)
//   - a gentle low-pass and level drop for rear speakers (front/back cue)
// No allocation; safe on the audio thread.
// ---------------------------------------------------------------------------
use std::f32::consts::TAU;

const BUF: usize = 128; // power of two; covers the max ITD up to 96 kHz

fn lp_coeff(fc: f32, sr: f32) -> f32 {
    1.0 - (-TAU * fc / sr).exp()
}

struct VirtualSpeaker {
    ch: usize,
    centered: bool,
    right_near: bool,
    delay: usize,
    far_gain: f32,
    far_a: f32,
    rear_a: f32,
    rear_gain: f32,
    buf: [f32; BUF],
    w: usize,
    far_z: f32,
    rear_z: f32,
}

impl VirtualSpeaker {
    fn new(ch: usize, az_deg: f32, sr: f32) -> Self {
        let az = az_deg.to_radians();
        let side = az.sin();
        let lateral = side.abs().min(1.0); // sin of the angle from the median plane
        let theta = lateral.asin();
        let rear = (-az.cos()).max(0.0); // 0 = front, 1 = directly behind
        let nyq = sr * 0.45;
        let itd = 0.0875 / 343.0 * (theta + lateral); // seconds
        let far_fc = (16000.0 * (1.0 - lateral) + 1800.0 * lateral).min(nyq);
        let rear_fc = (16000.0 * (1.0 - rear) + 4500.0 * rear).min(nyq);
        Self {
            ch,
            centered: lateral < 0.01,
            right_near: side > 0.0,
            delay: ((itd * sr).round() as usize).min(BUF - 1),
            far_gain: 1.0 - 0.4 * lateral,
            far_a: lp_coeff(far_fc, sr),
            rear_a: lp_coeff(rear_fc, sr),
            rear_gain: 1.0 - 0.2 * rear,
            buf: [0.0; BUF],
            w: 0,
            far_z: 0.0,
            rear_z: 0.0,
        }
    }
}

pub struct Binaural {
    spk: [VirtualSpeaker; 5],
}

impl Binaural {
    pub fn new(sample_rate: f32) -> Self {
        Self {
            spk: [
                VirtualSpeaker::new(L, 330.0, sample_rate),
                VirtualSpeaker::new(R, 30.0, sample_rate),
                VirtualSpeaker::new(C, 0.0, sample_rate),
                VirtualSpeaker::new(LS, 250.0, sample_rate),
                VirtualSpeaker::new(RS, 110.0, sample_rate),
            ],
        }
    }

    /// One 6-channel frame in, one stereo frame out. LFE is not included here.
    pub fn process(&mut self, f: &[f32; CHANNELS]) -> (f32, f32) {
        let (mut l, mut r) = (0.0f32, 0.0f32);
        for s in self.spk.iter_mut() {
            s.rear_z += s.rear_a * (f[s.ch] - s.rear_z);
            let x = s.rear_z * s.rear_gain;
            if s.centered {
                l += x;
                r += x;
                continue;
            }
            s.buf[s.w] = x;
            let d = s.buf[(s.w + BUF - s.delay) & (BUF - 1)];
            s.w = (s.w + 1) & (BUF - 1);
            s.far_z += s.far_a * (d - s.far_z);
            let far = s.far_z * s.far_gain;
            if s.right_near {
                r += x;
                l += far;
            } else {
                l += x;
                r += far;
            }
        }
        (l, r)
    }
}

#[cfg(test)]
mod binaural_tests {
    use super::*;

    fn ear_energy(ch: usize) -> (f32, f32) {
        let mut b = Binaural::new(48000.0);
        let (mut el, mut er) = (0.0f32, 0.0f32);
        for n in 0..512 {
            let mut f = [0.0f32; CHANNELS];
            if n == 0 {
                f[ch] = 1.0;
            }
            let (l, r) = b.process(&f);
            el += l * l;
            er += r * r;
        }
        (el, er)
    }

    #[test]
    fn right_speaker_is_louder_in_right_ear() {
        let (l, r) = ear_energy(R);
        assert!(r > l);
    }

    #[test]
    fn left_surround_is_louder_in_left_ear() {
        let (l, r) = ear_energy(LS);
        assert!(l > r);
    }

    #[test]
    fn centre_is_equal_in_both_ears() {
        let (l, r) = ear_energy(C);
        assert!((l - r).abs() < 1e-6);
    }
}
