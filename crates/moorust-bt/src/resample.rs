//! Between the 48 kHz stereo of our programs and the 8 kHz mono of a voice link: a
//! windowed sinc low-pass below 4 kHz, and every sixth sample.

use std::f32::consts::PI;

const FACTOR: usize = 6;
const TAPS: usize = 96;
/// The edge of what passes, in Hz at 48 kHz.
const CUTOFF: f32 = 3500.0;

fn filter() -> [f32; TAPS] {
    let mut h = [0.0; TAPS];
    for (i, v) in h.iter_mut().enumerate() {
        let t = i as f32 - (TAPS - 1) as f32 / 2.0;
        let x = 2.0 * CUTOFF / 48000.0;
        let sinc = if t == 0.0 { x } else { (PI * x * t).sin() / (PI * t) };
        // Hamming window.
        *v = sinc * (0.54 - 0.46 * (2.0 * PI * i as f32 / (TAPS - 1) as f32).cos());
    }
    let sum: f32 = h.iter().sum();
    h.map(|v| v / sum)
}

fn clip(v: f32) -> i16 {
    v.round().clamp(-32768.0, 32767.0) as i16
}

/// 48 kHz stereo to 8 kHz mono.
pub struct Down {
    h: [f32; TAPS],
    history: [f32; TAPS],
    at: usize,
    count: usize,
}

impl Down {
    pub fn new() -> Down {
        Down { h: filter(), history: [0.0; TAPS], at: 0, count: 0 }
    }

    pub fn push(&mut self, stereo: &[i16], mut out: impl FnMut(i16)) {
        for f in stereo.as_chunks::<2>().0 {
            self.history[self.at] = (f[0] as f32 + f[1] as f32) / 2.0;
            self.at = (self.at + 1) % TAPS;
            self.count += 1;
            if self.count == FACTOR {
                self.count = 0;
                let v: f32 = self.h.iter().enumerate().map(|(k, h)| h * self.history[(self.at + k) % TAPS]).sum();
                out(clip(v));
            }
        }
    }
}

/// 8 kHz mono to 48 kHz stereo.
pub struct Up {
    h: [f32; TAPS],
    history: [f32; TAPS / FACTOR],
}

impl Up {
    pub fn new() -> Up {
        Up { h: filter(), history: [0.0; TAPS / FACTOR] }
    }

    pub fn push(&mut self, sample: i16, out: &mut Vec<i16>) {
        self.history.rotate_right(1);
        self.history[0] = sample as f32;
        for phase in 0..FACTOR {
            let v: f32 = self.history.iter().enumerate().map(|(k, x)| x * self.h[k * FACTOR + phase]).sum();
            let s = clip(v * FACTOR as f32);
            out.extend([s, s]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn level(samples: &[i16]) -> f32 {
        (samples.iter().map(|&s| (s as f32).powi(2)).sum::<f32>() / samples.len() as f32).sqrt()
    }

    fn down(hz: f32) -> Vec<i16> {
        let stereo: Vec<i16> = (0..48000).flat_map(|i| { let s = ((i as f32 * hz * 2.0 * PI / 48000.0).sin() * 10000.0) as i16; [s, s] }).collect();
        let mut out = Vec::new();
        Down::new().push(&stereo, |s| out.push(s));
        out
    }

    #[test]
    fn voice_passes_and_the_rest_does_not() {
        let low = down(1000.0);
        assert_eq!(low.len(), 8000);
        assert!((6700.0..7400.0).contains(&level(&low[100..])), "{}", level(&low[100..]));
        assert!(level(&down(6000.0)[100..]) < 100.0);
        // Back up: the same tone, the same strength.
        let (mut up, mut out) = (Up::new(), Vec::new());
        for &s in &low {
            up.push(s, &mut out);
        }
        assert_eq!(out.len(), 96000);
        assert!((6700.0..7400.0).contains(&level(&out[2000..])), "{}", level(&out[2000..]));
        // Full scale does not wrap around.
        let mut loud = Vec::new();
        Down::new().push(&[i16::MIN; 960], |s| loud.push(s));
        assert!(loud[40..].iter().all(|&s| s < -32000));
    }
}
