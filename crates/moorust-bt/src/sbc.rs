//! SBC, the codec every A2DP device understands: an encoder for 48 kHz with 8 subbands,
//! after appendix B of the A2DP specification. Floating point; on x86_64 this is a few
//! thousandths of one core.

pub const RATE: u32 = 48000;
pub const SUBBANDS: usize = 8;

const SYNC: u8 = 0x9C;
/// The header's code for 48 kHz.
const FREQUENCY_48K: u8 = 3;
/// Loudness offsets per subband at 48 kHz.
const OFFSETS: [i32; SUBBANDS] = [-4, 0, 0, 0, 0, 0, 1, 2];

/// The prototype filter of the specification for 8 subbands (80 taps).
#[rustfmt::skip]
#[allow(clippy::excessive_precision)]
const PROTO: [f32; 80] = [
    0.00000000E+00, 1.56575398E-04, 3.43256425E-04, 5.54620202E-04, 8.23919506E-04, 1.13992507E-03, 1.47640169E-03, 1.78371725E-03,
    2.01182542E-03, 2.10371989E-03, 1.99454554E-03, 1.61656283E-03, 9.02154502E-04, -1.78805361E-04, -1.64973098E-03, -3.49717454E-03,
    5.65949473E-03, 8.02941163E-03, 1.04584443E-02, 1.27472335E-02, 1.46525263E-02, 1.59045603E-02, 1.62208471E-02, 1.53184106E-02,
    1.29371806E-02, 8.85757540E-03, 2.92408442E-03, -4.91578024E-03, -1.46404076E-02, -2.61098752E-02, -3.90751381E-02, -5.31873032E-02,
    6.79989431E-02, 8.29847578E-02, 9.75753918E-02, 1.11196689E-01, 1.23264548E-01, 1.33264415E-01, 1.40753505E-01, 1.45389847E-01,
    1.46955068E-01, 1.45389847E-01, 1.40753505E-01, 1.33264415E-01, 1.23264548E-01, 1.11196689E-01, 9.75753918E-02, 8.29847578E-02,
    -6.79989431E-02, -5.31873032E-02, -3.90751381E-02, -2.61098752E-02, -1.46404076E-02, -4.91578024E-03, 2.92408442E-03, 8.85757540E-03,
    1.29371806E-02, 1.53184106E-02, 1.62208471E-02, 1.59045603E-02, 1.46525263E-02, 1.27472335E-02, 1.04584443E-02, 8.02941163E-03,
    -5.65949473E-03, -3.49717454E-03, -1.64973098E-03, -1.78805361E-04, 9.02154502E-04, 1.61656283E-03, 1.99454554E-03, 2.10371989E-03,
    2.01182542E-03, 1.78371725E-03, 1.47640169E-03, 1.13992507E-03, 8.23919506E-04, 5.54620202E-04, 3.43256425E-04, 1.56575398E-04,
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Mono = 0,
    Dual = 1,
    Stereo = 2,
    Joint = 3,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Config {
    pub mode: Mode,
    /// 4, 8, 12 or 16.
    pub blocks: usize,
    /// Bit allocation by signal-to-noise ratio instead of loudness.
    pub snr: bool,
    pub bitpool: u8,
}

impl Config {
    pub fn channels(&self) -> usize {
        if self.mode == Mode::Mono {
            1
        } else {
            2
        }
    }

    /// Stereo sample frames that one SBC frame holds.
    pub fn samples(&self) -> usize {
        self.blocks * SUBBANDS
    }

    /// The most bitpool the format allows for this mode.
    pub fn most_bitpool(mode: Mode) -> u8 {
        match mode {
            Mode::Mono | Mode::Dual => (16 * SUBBANDS) as u8,
            Mode::Stereo | Mode::Joint => 250,
        }
    }

    /// Bytes of one encoded frame.
    pub fn frame_len(&self) -> usize {
        let pools = if self.mode == Mode::Dual { 2 } else { 1 };
        let mut bits = self.blocks * self.bitpool as usize * pools;
        if self.mode == Mode::Mono {
            bits = self.blocks * self.bitpool as usize;
        }
        if self.mode == Mode::Joint {
            bits += SUBBANDS;
        }
        4 + (4 * SUBBANDS * self.channels()) / 8 + bits.div_ceil(8)
    }
}

pub struct Encoder {
    pub config: Config,
    /// The last 80 input samples of each channel, newest first.
    history: [[f32; 80]; 2],
    cosine: [[f32; 16]; SUBBANDS],
}

/// CRC-8 (x^8 + x^4 + x^3 + x^2 + 1) over single bits.
fn crc(mut value: u8, data: u32, bits: u32) -> u8 {
    for i in (0..bits).rev() {
        let bit = ((data >> i) & 1) as u8;
        let top = value >> 7;
        value <<= 1;
        if top ^ bit != 0 {
            value ^= 0x1D;
        }
    }
    value
}

struct Bits<'a> {
    out: &'a mut Vec<u8>,
    held: u32,
    count: u32,
}

impl Bits<'_> {
    /// At most 16 bits at a time.
    fn put(&mut self, value: u32, bits: u32) {
        self.held = (self.held << bits) | (value & ((1 << bits) - 1));
        self.count += bits;
        while self.count >= 8 {
            self.count -= 8;
            self.out.push((self.held >> self.count) as u8);
        }
    }

    fn finish(mut self) {
        if self.count > 0 {
            self.put(0, 8 - self.count);
        }
    }
}

/// The smallest scale factor whose range holds `largest`.
fn scale_factor(largest: f32) -> u8 {
    (0..15u8).find(|&f| largest < (2u32 << f) as f32).unwrap_or(15)
}

/// Share the bitpool over the subbands of the channels given (one for mono and dual, two
/// for stereo and joint), as the specification's loudness and SNR methods say.
fn allocate(factors: &[[u8; SUBBANDS]], snr: bool, bitpool: usize, bits: &mut [[u8; SUBBANDS]]) {
    let channels = factors.len();
    let mut need = [[0i32; SUBBANDS]; 2];
    for ch in 0..channels {
        for sb in 0..SUBBANDS {
            let factor = factors[ch][sb] as i32;
            need[ch][sb] = if snr {
                factor
            } else if factor == 0 {
                -5
            } else {
                let loudness = factor - OFFSETS[sb];
                if loudness > 0 {
                    loudness / 2
                } else {
                    loudness
                }
            };
        }
    }
    let most = need[..channels].iter().flatten().copied().max().unwrap_or(0);
    let (mut count, mut slices, mut slice) = (0, 0, most + 1);
    loop {
        slice -= 1;
        count += slices;
        slices = 0;
        for &n in need[..channels].iter().flatten() {
            if n > slice + 1 && n < slice + 16 {
                slices += 1;
            } else if n == slice + 1 {
                slices += 2;
            }
        }
        // The floor only stops a bitpool larger than all subbands together can take.
        if count + slices >= bitpool || slice < -32 {
            break;
        }
    }
    if count + slices == bitpool {
        count += slices;
        slice -= 1;
    }
    for ch in 0..channels {
        for sb in 0..SUBBANDS {
            bits[ch][sb] = if need[ch][sb] < slice + 2 { 0 } else { (need[ch][sb] - slice).min(16) as u8 };
        }
    }
    // What is left goes one bit at a time, left and right of a subband in turn.
    for sb in 0..SUBBANDS {
        for ch in 0..channels {
            if count >= bitpool {
                return;
            }
            if bits[ch][sb] >= 2 && bits[ch][sb] < 16 {
                bits[ch][sb] += 1;
                count += 1;
            } else if need[ch][sb] == slice + 1 && bitpool > count + 1 {
                bits[ch][sb] = 2;
                count += 2;
            }
        }
    }
    for sb in 0..SUBBANDS {
        for ch in 0..channels {
            if count >= bitpool {
                return;
            }
            if bits[ch][sb] < 16 {
                bits[ch][sb] += 1;
                count += 1;
            }
        }
    }
}

impl Encoder {
    pub fn new(config: Config) -> Encoder {
        let mut cosine = [[0f32; 16]; SUBBANDS];
        for (sb, row) in cosine.iter_mut().enumerate() {
            for (i, c) in row.iter_mut().enumerate() {
                *c = ((sb as f64 + 0.5) * (i as f64 - 4.0) * std::f64::consts::PI / 8.0).cos() as f32;
            }
        }
        Encoder { config, history: [[0.0; 80]; 2], cosine }
    }

    /// One block of 8 new samples of a channel into 8 subband samples.
    fn analyze(&mut self, channel: usize, input: [f32; SUBBANDS]) -> [f32; SUBBANDS] {
        let x = &mut self.history[channel];
        x.copy_within(..72, SUBBANDS);
        for (i, &s) in input.iter().enumerate() {
            x[SUBBANDS - 1 - i] = s;
        }
        let mut y = [0f32; 16];
        for (i, y) in y.iter_mut().enumerate() {
            *y = (0..5).map(|k| x[i + 16 * k] * PROTO[i + 16 * k]).sum();
        }
        let mut out = [0f32; SUBBANDS];
        for (o, row) in out.iter_mut().zip(&self.cosine) {
            *o = row.iter().zip(&y).map(|(c, y)| c * y).sum();
        }
        out
    }

    /// Encode one frame from interleaved stereo samples, appended to `out`. `pcm` holds
    /// `2 * config.samples()` values; a missing end counts as silence.
    pub fn encode(&mut self, pcm: &[i16], out: &mut Vec<u8>) {
        let Config { mode, blocks, snr, bitpool } = self.config;
        let channels = self.config.channels();
        let blocks = blocks.min(16);
        let at = |i: usize| pcm.get(i).copied().unwrap_or(0) as f32;
        let mut samples = [[[0f32; SUBBANDS]; 2]; 16];
        for (block, samples) in samples[..blocks].iter_mut().enumerate() {
            for (ch, samples) in samples[..channels].iter_mut().enumerate() {
                let mut input = [0f32; SUBBANDS];
                for (i, v) in input.iter_mut().enumerate() {
                    let frame = block * SUBBANDS + i;
                    *v = if mode == Mode::Mono { (at(frame * 2) + at(frame * 2 + 1)) / 2.0 } else { at(frame * 2 + ch) };
                }
                *samples = self.analyze(ch, input);
            }
        }
        let largest = |samples: &[[[f32; SUBBANDS]; 2]], ch: usize, sb: usize| samples.iter().fold(0f32, |m, b| m.max(b[ch][sb].abs()));
        let mut factors = [[0u8; SUBBANDS]; 2];
        for (ch, factors) in factors[..channels].iter_mut().enumerate() {
            for (sb, f) in factors.iter_mut().enumerate() {
                *f = scale_factor(largest(&samples[..blocks], ch, sb));
            }
        }
        // Joint stereo: sum and difference where that needs smaller numbers. Never the
        // last subband.
        let mut join = 0u32;
        if mode == Mode::Joint {
            for sb in 0..SUBBANDS - 1 {
                let (mut mid, mut side) = (0f32, 0f32);
                for b in &samples[..blocks] {
                    mid = mid.max(((b[0][sb] + b[1][sb]) / 2.0).abs());
                    side = side.max(((b[0][sb] - b[1][sb]) / 2.0).abs());
                }
                let (mid, side) = (scale_factor(mid), scale_factor(side));
                if mid as u32 + (side as u32) < factors[0][sb] as u32 + factors[1][sb] as u32 {
                    join |= 1 << (SUBBANDS - 1 - sb);
                    (factors[0][sb], factors[1][sb]) = (mid, side);
                    for b in &mut samples[..blocks] {
                        let (l, r) = (b[0][sb], b[1][sb]);
                        (b[0][sb], b[1][sb]) = ((l + r) / 2.0, (l - r) / 2.0);
                    }
                }
            }
        }
        let mut bits = [[0u8; SUBBANDS]; 2];
        match mode {
            Mode::Mono | Mode::Dual => {
                for (f, b) in factors.iter().zip(bits.iter_mut()).take(channels) {
                    allocate(std::slice::from_ref(f), snr, bitpool as usize, std::slice::from_mut(b));
                }
            }
            Mode::Stereo | Mode::Joint => allocate(&factors, snr, bitpool as usize, &mut bits),
        }

        let second = FREQUENCY_48K << 6 | ((blocks / 4 - 1) as u8) << 4 | (mode as u8) << 2 | (snr as u8) << 1 | 1;
        let mut check = crc(crc(0x0F, second as u32, 8), bitpool as u32, 8);
        if mode == Mode::Joint {
            check = crc(check, join, SUBBANDS as u32);
        }
        for f in factors[..channels].iter().flatten() {
            check = crc(check, *f as u32, 4);
        }
        out.extend([SYNC, second, bitpool, check]);
        let mut w = Bits { out, held: 0, count: 0 };
        if mode == Mode::Joint {
            w.put(join, SUBBANDS as u32);
        }
        for f in factors[..channels].iter().flatten() {
            w.put(*f as u32, 4);
        }
        for block in &samples[..blocks] {
            for ch in 0..channels {
                for sb in 0..SUBBANDS {
                    let n = bits[ch][sb] as u32;
                    if n == 0 {
                        continue;
                    }
                    let levels = (1u32 << n) - 1;
                    let range = (2u32 << factors[ch][sb]) as f32;
                    let q = ((block[ch][sb] / range + 1.0) * levels as f32 / 2.0).floor();
                    w.put((q.max(0.0) as u32).min(levels), n);
                }
            }
        }
        w.finish();
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use nanoaudio_sbc::SbcDecoder;

    /// Two different tones with some noise, interleaved.
    pub fn signal(frames: usize) -> Vec<i16> {
        let mut noise = 12345u32;
        (0..frames)
            .flat_map(|i| {
                let t = i as f32 / RATE as f32;
                noise = noise.wrapping_mul(1103515245).wrapping_add(12345);
                let n = ((noise >> 16) as f32 - 32768.0) / 400.0;
                let l = (t * 440.0 * std::f32::consts::TAU).sin() * 9000.0 + n;
                let r = (t * 1000.0 * std::f32::consts::TAU).sin() * 6000.0 + (t * 440.0 * std::f32::consts::TAU).sin() * 3000.0;
                [l as i16, r as i16]
            })
            .collect()
    }

    /// Decode with another implementation, which also checks every frame's CRC.
    pub fn decode(data: &[u8]) -> Vec<i16> {
        let mut decoder = SbcDecoder::new();
        let mut out = Vec::new();
        let mut at = 0;
        let mut buf = vec![0i16; 4096];
        while at < data.len() {
            let p = decoder.decode_into(&data[at..], &mut buf).expect("a good frame");
            if p.consumed == 0 && p.produced == 0 {
                break;
            }
            at += p.consumed;
            out.extend_from_slice(&buf[..p.produced]);
        }
        out
    }

    /// Signal to noise ratio in dB of what came back, at the delay that fits best.
    pub fn snr(original: &[i16], decoded: &[i16], channels: usize) -> f64 {
        let n = original.len().min(decoded.len()) - 400 * channels;
        (0..200)
            .map(|delay| {
                let (mut signal, mut noise) = (0f64, 0f64);
                for i in 200 * channels..n {
                    let a = original[i] as f64;
                    let b = decoded[i + delay * channels] as f64;
                    signal += a * a;
                    noise += (a - b) * (a - b);
                }
                10.0 * (signal / noise.max(1.0)).log10()
            })
            .fold(f64::MIN, f64::max)
    }

    fn encode(config: Config, pcm: &[i16]) -> Vec<u8> {
        let mut e = Encoder::new(config);
        let mut out = Vec::new();
        for chunk in pcm.chunks_exact(config.samples() * 2) {
            let before = out.len();
            e.encode(chunk, &mut out);
            assert_eq!(out.len() - before, config.frame_len(), "{:?}", config);
        }
        out
    }

    #[test]
    fn header_and_length() {
        // The usual high quality setting: 119 bytes a frame.
        let config = Config { mode: Mode::Joint, blocks: 16, snr: false, bitpool: 53 };
        assert_eq!((config.frame_len(), config.samples()), (119, 128));
        let data = encode(config, &[0; 256]);
        assert_eq!(&data[..3], &[0x9C, 0xFD, 53]);
        // CRC of an all-silent frame, computed bit by bit: header bytes FD 35, then 72 zero bits.
        let want = (0..9).fold(crc(crc(0x0F, 0xFD, 8), 53, 8), |c, _| crc(c, 0, 8));
        assert_eq!(data[3], want);
    }

    #[test]
    fn an_independent_decoder_hears_the_same() {
        let pcm = signal(48000 / 4);
        for (mode, bitpool, snr_method, least) in [
            (Mode::Joint, 51, false, 25.0),
            (Mode::Joint, 53, true, 28.0),
            (Mode::Stereo, 51, false, 25.0),
            (Mode::Dual, 32, false, 28.0),
            (Mode::Mono, 32, false, 25.0),
        ] {
            let config = Config { mode, blocks: 16, snr: snr_method, bitpool };
            let decoded = decode(&encode(config, &pcm));
            let original: Vec<i16> = if mode == Mode::Mono { pcm.chunks(2).map(|c| ((c[0] as i32 + c[1] as i32) / 2) as i16).collect() } else { pcm.clone() };
            let got = snr(&original, &decoded, config.channels());
            assert!(got > least, "{:?}: {:.1} dB", config, got);
        }
    }

    #[test]
    fn extremes_stay_within_the_format() {
        // Full scale square waves, and tiny and huge bitpools.
        let loud: Vec<i16> = (0..4096).map(|i| if (i / 14) % 2 == 0 { i16::MAX } else { i16::MIN }).collect();
        for mode in [Mode::Mono, Mode::Dual, Mode::Stereo, Mode::Joint] {
            for bitpool in [2, 19, Config::most_bitpool(mode)] {
                for blocks in [4, 8, 12, 16] {
                    let config = Config { mode, blocks, snr: false, bitpool };
                    decode(&encode(config, &loud));
                    decode(&encode(config, &[0; 512]));
                }
            }
        }
    }
}
