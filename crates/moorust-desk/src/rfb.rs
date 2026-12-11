//! The RFB protocol (VNC), version 3.8: what the remote screen speaks. Everything here is
//! pure (bytes in, bytes out) so that hostile input can be tested; the sockets and the
//! compositor are in `server/remote.rs`.
//!
//! Supported: VNC authentication, Raw and ZRLE encodings with dirty rectangles, any
//! true-colour pixel format, pointer, keyboard and clipboard text. Every length read from
//! the viewer is bounded before anything is allocated for it.

use des::cipher::generic_array::GenericArray;
use des::cipher::{BlockEncrypt, KeyInit};
use miniz_oxide::deflate::core::{compress, create_comp_flags_from_zip_params, CompressorOxide, TDEFLFlush, TDEFLStatus};
use std::time::{Duration, Instant};

/// The most clipboard text taken from a viewer; longer text is read and thrown away.
pub const MAX_CUT: usize = 256 * 1024;
/// Beyond this a viewer is not telling the truth about a clipboard: it is disconnected.
const SKIP_LIMIT: u64 = 16 << 20;
pub const MAX_ENCODINGS: usize = 1024;
/// The largest message the parser waits for whole.
pub const MAX_MESSAGE: usize = MAX_CUT + 8;
pub const TILE: usize = 64;
pub const SERVER_VERSION: &[u8; 12] = b"RFB 003.008\n";

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Unknown(u8),
    Bad(&'static str),
    TooLong,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

impl Rect {
    pub fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }

    pub fn meet(&self, o: &Rect) -> Rect {
        let (x, y) = (self.x.max(o.x), self.y.max(o.y));
        let (x2, y2) = ((self.x + self.w).min(o.x + o.w), (self.y + self.h).min(o.y + o.h));
        Rect { x, y, w: x2.saturating_sub(x), h: y2.saturating_sub(y) }
    }
}

// ---- the version and the security handshake ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Version {
    V33,
    V37,
    V38,
}

/// The viewer's twelve bytes: `RFB 003.00x\n`.
pub fn parse_version(b: &[u8]) -> Result<Version, Error> {
    if b.len() != 12 || &b[..8] != b"RFB 003." || b[11] != b'\n' || !b[8..11].iter().all(u8::is_ascii_digit) {
        return Err(Error::Bad("not an RFB version"));
    }
    let minor = (b[8] - b'0') as u32 * 100 + (b[9] - b'0') as u32 * 10 + (b[10] - b'0') as u32;
    Ok(match minor {
        0..=6 => Version::V33,
        7 => Version::V37,
        _ => Version::V38,
    })
}

/// A refusal with its reason: the length and the text.
pub fn reason(text: &str) -> Vec<u8> {
    let text = &text.as_bytes()[..text.len().min(200)];
    let mut out = (text.len() as u32).to_be_bytes().to_vec();
    out.extend_from_slice(text);
    out
}

pub fn server_init(width: usize, height: usize, name: &str) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(width as u16).to_be_bytes());
    out.extend_from_slice(&(height as u16).to_be_bytes());
    NATIVE.write(&mut out);
    let name = &name.as_bytes()[..name.len().min(100)];
    out.extend_from_slice(&(name.len() as u32).to_be_bytes());
    out.extend_from_slice(name);
    out
}

/// One DES block, as the standard defines it (the key's bytes as they are).
fn des_block(key: [u8; 8], block: &mut [u8]) {
    des::Des::new(GenericArray::from_slice(&key)).encrypt_block(GenericArray::from_mut_slice(block));
}

/// What a viewer that knows the password answers to a challenge: the challenge enciphered
/// with DES, the key being the password's first eight bytes with each byte's bits reversed
/// (a quirk of the protocol). Only eight characters of a password count: that is the
/// protocol's limit, which is why the connection is also kept to the loopback.
pub fn vnc_response(password: &str, challenge: &[u8; 16]) -> [u8; 16] {
    let mut key = [0u8; 8];
    for (k, b) in key.iter_mut().zip(password.bytes()) {
        *k = b.reverse_bits();
    }
    let mut out = *challenge;
    for block in out.chunks_exact_mut(8) {
        des_block(key, block);
    }
    out
}

/// Whether a response is the right one, in time that does not tell how much of it was.
pub fn check_response(password: &str, challenge: &[u8; 16], response: &[u8]) -> bool {
    let want = vnc_response(password, challenge);
    response.len() == 16 && want.iter().zip(response).fold(0u8, |d, (a, b)| d | (a ^ b)) == 0
}

/// Slows down guessing: free tries at first, then a wait that doubles with each failure.
#[derive(Default)]
pub struct Throttle {
    fails: u32,
    until: Option<Instant>,
}

const FREE_TRIES: u32 = 3;
const FIRST_WAIT: u64 = 10;
const LONGEST_WAIT: u64 = 900;

impl Throttle {
    /// How long a new attempt has to wait, if it does.
    pub fn wait(&self, now: Instant) -> Option<Duration> {
        self.until.and_then(|t| t.checked_duration_since(now)).filter(|d| !d.is_zero())
    }

    pub fn failed(&mut self, now: Instant) {
        self.fails = self.fails.saturating_add(1);
        if self.fails >= FREE_TRIES {
            let doubled = FIRST_WAIT.saturating_mul(1u64 << (self.fails - FREE_TRIES).min(20));
            self.until = Some(now + Duration::from_secs(doubled.min(LONGEST_WAIT)));
        }
    }

    pub fn succeeded(&mut self) {
        *self = Throttle::default();
    }

    pub fn fails(&self) -> u32 {
        self.fails
    }
}

// ---- pixel formats ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelFormat {
    pub bpp: u8,
    pub depth: u8,
    pub big: bool,
    pub max: [u16; 3],
    pub shift: [u8; 3],
}

/// What the desktop's frame is: 0x00RRGGBB, as little-endian 32 bits.
pub const NATIVE: PixelFormat = PixelFormat { bpp: 32, depth: 24, big: false, max: [255; 3], shift: [16, 8, 0] };

impl PixelFormat {
    /// Sixteen bytes from a viewer. Only true colour with channels of up to eight bits.
    pub fn parse(b: &[u8]) -> Result<PixelFormat, Error> {
        if b.len() != 16 {
            return Err(Error::Bad("pixel format"));
        }
        let (bpp, depth) = (b[0], b[1]);
        if !matches!(bpp, 8 | 16 | 32) || depth == 0 || depth > bpp {
            return Err(Error::Bad("pixel size"));
        }
        if b[3] == 0 {
            return Err(Error::Bad("colour maps are not supported"));
        }
        let max = [u16::from_be_bytes([b[4], b[5]]), u16::from_be_bytes([b[6], b[7]]), u16::from_be_bytes([b[8], b[9]])];
        let shift = [b[10], b[11], b[12]];
        for i in 0..3 {
            if max[i] == 0 || max[i] > 255 || max[i] & (max[i] + 1) != 0 || shift[i] as u32 + max[i].count_ones() > bpp as u32 {
                return Err(Error::Bad("colour channel"));
            }
        }
        Ok(PixelFormat { bpp, depth, big: b[2] != 0, max, shift })
    }

    pub fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&[self.bpp, self.depth, self.big as u8, 1]);
        for m in self.max {
            out.extend_from_slice(&m.to_be_bytes());
        }
        out.extend_from_slice(&self.shift);
        out.extend_from_slice(&[0; 3]);
    }

    fn pack(&self, px: u32) -> u32 {
        let c = |from: u32, i: usize| (((px >> from) & 255) * self.max[i] as u32 + 127) / 255 << self.shift[i];
        c(16, 0) | c(8, 1) | c(0, 2)
    }

    pub fn put(&self, px: u32, out: &mut Vec<u8>) {
        if *self == NATIVE {
            return out.extend_from_slice(&px.to_le_bytes());
        }
        let v = self.pack(px);
        match (self.bpp, self.big) {
            (8, _) => out.push(v as u8),
            (16, false) => out.extend_from_slice(&(v as u16).to_le_bytes()),
            (16, true) => out.extend_from_slice(&(v as u16).to_be_bytes()),
            (_, false) => out.extend_from_slice(&v.to_le_bytes()),
            (_, true) => out.extend_from_slice(&v.to_be_bytes()),
        }
    }

    /// ZRLE's compressed pixel: three bytes where the colours leave a byte unused.
    fn put_c(&self, px: u32, out: &mut Vec<u8>) {
        let all = (0..3).fold(0u32, |m, i| m | (self.max[i] as u32) << self.shift[i]);
        if self.bpp == 32 && self.depth <= 24 && (all <= 0x00ff_ffff || all & 0xff == 0) {
            let v = self.pack(px);
            let v = if all <= 0x00ff_ffff { v } else { v >> 8 };
            let b = v.to_le_bytes();
            out.extend_from_slice(&if self.big { [b[2], b[1], b[0]] } else { [b[0], b[1], b[2]] });
        } else {
            self.put(px, out);
        }
    }
}

// ---- messages from the viewer ----

#[derive(Debug, PartialEq)]
pub enum Msg {
    Format(PixelFormat),
    Encodings(Vec<i32>),
    Request { incremental: bool, rect: Rect },
    Key { down: bool, sym: u32 },
    Pointer { buttons: u8, x: usize, y: usize },
    Cut(Vec<u8>),
}

#[derive(Default)]
pub struct Parser {
    skip: u64,
}

fn be16(b: &[u8]) -> usize {
    u16::from_be_bytes([b[0], b[1]]) as usize
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

impl Parser {
    /// Take the first message off `buf`, if it is all there. An unknown message cannot be
    /// skipped (its length is not known), so it is an error, as is anything absurd.
    pub fn next(&mut self, buf: &mut Vec<u8>) -> Result<Option<Msg>, Error> {
        if self.skip > 0 {
            let n = self.skip.min(buf.len() as u64) as usize;
            buf.drain(..n);
            self.skip -= n as u64;
            if self.skip > 0 {
                return Ok(None);
            }
        }
        let Some(&kind) = buf.first() else { return Ok(None) };
        let need = match kind {
            0 => 20,
            2 => {
                if buf.len() < 4 {
                    return Ok(None);
                }
                let n = be16(&buf[2..4]);
                if n > MAX_ENCODINGS {
                    return Err(Error::TooLong);
                }
                4 + 4 * n
            }
            3 => 10,
            4 => 8,
            5 => 6,
            6 => {
                if buf.len() < 8 {
                    return Ok(None);
                }
                let len = be32(&buf[4..8]) as u64;
                if len > MAX_CUT as u64 {
                    if len > SKIP_LIMIT {
                        return Err(Error::TooLong);
                    }
                    buf.drain(..8);
                    self.skip = len;
                    return self.next(buf);
                }
                8 + len as usize
            }
            k => return Err(Error::Unknown(k)),
        };
        if buf.len() < need {
            return Ok(None);
        }
        let m = &buf[..need];
        let msg = match kind {
            0 => Msg::Format(PixelFormat::parse(&m[4..20])?),
            2 => Msg::Encodings(m[4..].chunks_exact(4).map(|c| be32(c) as i32).collect()),
            3 => Msg::Request { incremental: m[1] != 0, rect: Rect { x: be16(&m[2..4]), y: be16(&m[4..6]), w: be16(&m[6..8]), h: be16(&m[8..10]) } },
            4 => Msg::Key { down: m[1] != 0, sym: be32(&m[4..8]) },
            5 => Msg::Pointer { buttons: m[1], x: be16(&m[2..4]), y: be16(&m[4..6]) },
            _ => Msg::Cut(m[8..].to_vec()),
        };
        buf.drain(..need);
        Ok(Some(msg))
    }
}

// ---- keys ----

#[derive(Debug, PartialEq, Eq)]
pub enum Key {
    /// A key by its code (modifiers, arrows, function keys...).
    Code(u32),
    /// A character: the key that types it in the layout, and whether it needs Shift.
    Typed(u32, bool),
}

/// The key for an X11 keysym, in a keyboard layout (see `keys::LAYOUTS`).
pub fn key_for(sym: u32, layout: usize) -> Option<Key> {
    let code = match sym {
        0x20..=0x7e => return crate::keys::find_in(layout, sym as u8 as char).map(|(c, s)| Key::Typed(c, s)),
        0xff08 => 14,
        0xff09 | 0xfe20 => 15,
        0xff0d => 28,
        0xff1b => 1,
        0xffff => 111,
        0xff50 => 102,
        0xff51 => 105,
        0xff52 => 103,
        0xff53 => 106,
        0xff54 => 108,
        0xff55 => 104,
        0xff56 => 109,
        0xff57 => 107,
        0xff63 => 110,
        0xffbe..=0xffc7 => 59 + (sym - 0xffbe),
        0xffc8 => 87,
        0xffc9 => 88,
        0xffe1 => 42,
        0xffe2 => 54,
        0xffe3 => 29,
        0xffe4 => 97,
        0xffe5 => 58,
        0xffe9 | 0xffe7 => 56,
        0xffea | 0xffe8 => 100,
        0xffeb => 125,
        0xffec => 126,
        0xff7f => 69,
        0xff8d => 96,
        0xffaa => 55,
        0xffab => 78,
        0xffad => 74,
        0xffae => 83,
        0xffaf => 98,
        0xffb0..=0xffb9 => [82, 79, 80, 81, 75, 76, 77, 71, 72, 73][(sym - 0xffb0) as usize],
        _ => return None,
    };
    Some(Key::Code(code))
}

// ---- pictures ----

/// The tiles of a frame that differ from `old`, joined into rectangles. Tiles in `force`
/// count as different.
pub fn dirty_rects(old: &[u32], new: &[u32], w: usize, h: usize, force: Option<&Rect>) -> Vec<Rect> {
    if w == 0 || h == 0 || old.len() != w * h || new.len() != w * h {
        return Vec::new();
    }
    let (cols, rows) = (w.div_ceil(TILE), h.div_ceil(TILE));
    let mut rects: Vec<Rect> = Vec::new();
    let mut above: Vec<usize> = Vec::new();
    for ty in 0..rows {
        let (y, th) = (ty * TILE, TILE.min(h - ty * TILE));
        let changed = |tx: usize| {
            let (x, tw) = (tx * TILE, TILE.min(w - tx * TILE));
            if force.is_some_and(|f| !f.meet(&Rect { x, y, w: tw, h: th }).is_empty()) {
                return true;
            }
            (y..y + th).any(|row| old[row * w + x..row * w + x + tw] != new[row * w + x..row * w + x + tw])
        };
        let mut here = Vec::new();
        let mut tx = 0;
        while tx < cols {
            if !changed(tx) {
                tx += 1;
                continue;
            }
            let start = tx;
            while tx < cols && changed(tx) {
                tx += 1;
            }
            let (x, width) = (start * TILE, (tx * TILE).min(w) - start * TILE);
            match above.iter().copied().find(|&i| rects[i].x == x && rects[i].w == width) {
                Some(i) => {
                    rects[i].h += th;
                    here.push(i);
                }
                None => {
                    rects.push(Rect { x, y, w: width, h: th });
                    here.push(rects.len() - 1);
                }
            }
        }
        above = here;
    }
    rects
}

pub struct Encoder {
    pub fmt: PixelFormat,
    pub zrle: bool,
    width: usize,
    height: usize,
    z: Box<CompressorOxide>,
    /// What the viewer has been sent so far; None before the first picture.
    sent: Option<Vec<u32>>,
}

impl Encoder {
    pub fn new(width: usize, height: usize) -> Encoder {
        Encoder { fmt: NATIVE, zrle: false, width, height, z: new_compressor(), sent: None }
    }

    pub fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    /// Take the viewer's list of encodings. Raw is always possible; ZRLE when it asks.
    pub fn choose(&mut self, encodings: &[i32]) {
        self.zrle = encodings.contains(&16);
    }

    /// A FramebufferUpdate with what changed inside `want` since the last one, or all of
    /// `want` when `force`; None when nothing did.
    pub fn update(&mut self, frame: &[u32], want: &Rect, force: bool) -> Option<Vec<u8>> {
        let (w, h) = (self.width, self.height);
        if frame.len() != w * h {
            return None;
        }
        let whole = Rect { x: 0, y: 0, w, h };
        let want = want.meet(&whole);
        if want.is_empty() {
            return None;
        }
        let first = self.sent.is_none();
        let sent = self.sent.get_or_insert_with(|| vec![0; w * h]);
        let force = (force || first).then_some(&want);
        let rects: Vec<Rect> = dirty_rects(sent, frame, w, h, force).iter().map(|r| r.meet(&want)).filter(|r| !r.is_empty()).collect();
        if rects.is_empty() {
            return None;
        }
        let mut out = vec![0, 0];
        out.extend_from_slice(&(rects.len() as u16).to_be_bytes());
        for r in &rects {
            for v in [r.x, r.y, r.w, r.h] {
                out.extend_from_slice(&(v as u16).to_be_bytes());
            }
            if self.zrle {
                out.extend_from_slice(&16i32.to_be_bytes());
                let mut data = Vec::new();
                for ty in (r.y..r.y + r.h).step_by(TILE) {
                    for tx in (r.x..r.x + r.w).step_by(TILE) {
                        let t = Rect { x: tx, y: ty, w: TILE.min(r.x + r.w - tx), h: TILE.min(r.y + r.h - ty) };
                        zrle_tile(&self.fmt, frame, w, &t, &mut data);
                    }
                }
                let mut packed = Vec::new();
                deflate(&mut self.z, &data, &mut packed);
                out.extend_from_slice(&(packed.len() as u32).to_be_bytes());
                out.extend_from_slice(&packed);
            } else {
                out.extend_from_slice(&0i32.to_be_bytes());
                for row in r.y..r.y + r.h {
                    for &px in &frame[row * w + r.x..row * w + r.x + r.w] {
                        self.fmt.put(px, &mut out);
                    }
                }
            }
            for row in r.y..r.y + r.h {
                sent[row * w + r.x..row * w + r.x + r.w].copy_from_slice(&frame[row * w + r.x..row * w + r.x + r.w]);
            }
        }
        Some(out)
    }
}

fn new_compressor() -> Box<CompressorOxide> {
    // Level 2: the screen is mostly flat colour, and the desktop waits while this runs.
    Box::new(CompressorOxide::new(create_comp_flags_from_zip_params(2, 15, 0)))
}

/// Add `data` to the connection's one zlib stream and end the piece with a sync flush, so
/// that the viewer can inflate everything so far.
fn deflate(z: &mut CompressorOxide, data: &[u8], out: &mut Vec<u8>) {
    let mut chunk = [0u8; 16384];
    let mut at = 0;
    loop {
        let (status, used, written) = compress(z, &data[at..], &mut chunk, TDEFLFlush::Sync);
        out.extend_from_slice(&chunk[..written]);
        at += used;
        if !matches!(status, TDEFLStatus::Okay) || (at >= data.len() && written < chunk.len()) {
            break;
        }
    }
}

fn zrle_tile(fmt: &PixelFormat, frame: &[u32], stride: usize, t: &Rect, out: &mut Vec<u8>) {
    let mut palette: Vec<u32> = Vec::new();
    for row in t.y..t.y + t.h {
        for &px in &frame[row * stride + t.x..row * stride + t.x + t.w] {
            if !palette.contains(&px) {
                if palette.len() == 16 {
                    // More than sixteen colours: plain pixels.
                    out.push(0);
                    for row in t.y..t.y + t.h {
                        for &px in &frame[row * stride + t.x..row * stride + t.x + t.w] {
                            fmt.put_c(px, out);
                        }
                    }
                    return;
                }
                palette.push(px);
            }
        }
    }
    if palette.len() == 1 {
        out.push(1);
        fmt.put_c(palette[0], out);
        return;
    }
    out.push(palette.len() as u8);
    for &p in &palette {
        fmt.put_c(p, out);
    }
    let bits = match palette.len() {
        2 => 1,
        3..=4 => 2,
        _ => 4,
    };
    for row in t.y..t.y + t.h {
        let (mut byte, mut filled) = (0u8, 0);
        for &px in &frame[row * stride + t.x..row * stride + t.x + t.w] {
            let i = palette.iter().position(|&p| p == px).unwrap_or(0) as u8;
            byte = byte << bits | i;
            filled += bits;
            if filled == 8 {
                out.push(byte);
                (byte, filled) = (0, 0);
            }
        }
        if filled > 0 {
            out.push(byte << (8 - filled));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miniz_oxide::inflate::stream::{inflate, InflateState};
    use miniz_oxide::{DataFormat, MZFlush};

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len() / 2).map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn des_matches_the_standard() {
        // The classic worked example of the DES standard.
        let mut block = hex("0123456789abcdef");
        des_block(hex("133457799bbcdff1").try_into().unwrap(), &mut block);
        assert_eq!(block, hex("85e813540f0ab405"));
    }

    #[test]
    fn password_check() {
        let challenge: [u8; 16] = std::array::from_fn(|i| i as u8 * 7);
        let good = vnc_response("Sandi123", &challenge);
        assert!(check_response("Sandi123", &challenge, &good));
        assert!(!check_response("Sandi124", &challenge, &good));
        // Only eight characters count, as in every VNC.
        assert!(check_response("Sandi123xyz", &challenge, &good));
        assert!(!check_response("Sandi123", &challenge, &good[..15]));
        assert!(!check_response("Sandi123", &challenge, &[]));
        let mut bad = good;
        bad[15] ^= 1;
        assert!(!check_response("Sandi123", &challenge, &bad));
    }

    #[test]
    fn throttle_slows_down() {
        let now = Instant::now();
        let mut t = Throttle::default();
        t.failed(now);
        t.failed(now);
        assert_eq!(t.wait(now), None);
        t.failed(now);
        assert_eq!(t.wait(now), Some(Duration::from_secs(10)));
        assert_eq!(t.wait(now + Duration::from_secs(11)), None);
        t.failed(now);
        assert_eq!(t.wait(now), Some(Duration::from_secs(20)));
        for _ in 0..200 {
            t.failed(now);
        }
        assert_eq!(t.wait(now), Some(Duration::from_secs(LONGEST_WAIT)));
        t.succeeded();
        assert_eq!(t.wait(now), None);
    }

    #[test]
    fn versions() {
        assert_eq!(parse_version(b"RFB 003.008\n"), Ok(Version::V38));
        assert_eq!(parse_version(b"RFB 003.889\n"), Ok(Version::V38));
        assert_eq!(parse_version(b"RFB 003.007\n"), Ok(Version::V37));
        assert_eq!(parse_version(b"RFB 003.003\n"), Ok(Version::V33));
        assert!(parse_version(b"RFB 004.000\n").is_err());
        assert!(parse_version(b"RFB 003.00x\n").is_err());
        assert!(parse_version(b"GET / HTTP/1").is_err());
        assert!(parse_version(b"RFB 003.008").is_err());
        assert!(parse_version(b"").is_err());
    }

    #[test]
    fn pixel_formats() {
        let mut ok = Vec::new();
        NATIVE.write(&mut ok);
        assert_eq!(PixelFormat::parse(&ok), Ok(NATIVE));
        let broken = |f: &dyn Fn(&mut Vec<u8>)| {
            let mut b = ok.clone();
            f(&mut b);
            PixelFormat::parse(&b).is_err()
        };
        assert!(broken(&|b| b[0] = 24));
        assert!(broken(&|b| b[0] = 0));
        assert!(broken(&|b| b[1] = 0));
        assert!(broken(&|b| b[1] = 33));
        assert!(broken(&|b| b[3] = 0));
        assert!(broken(&|b| b[5] = 6));
        assert!(broken(&|b| b[4] = 1));
        assert!(broken(&|b| b[10] = 30));
        assert!(broken(&|b| b[12] = 255));
        assert!(PixelFormat::parse(&ok[..15]).is_err());
        // 16 bits, 5-6-5.
        let mut b = ok.clone();
        b[0] = 16;
        b[1] = 16;
        b[4..10].copy_from_slice(&[0, 31, 0, 63, 0, 31]);
        b[10..13].copy_from_slice(&[11, 5, 0]);
        let f = PixelFormat::parse(&b).unwrap();
        let mut out = Vec::new();
        f.put(0xffffff, &mut out);
        assert_eq!(out, [0xff, 0xff]);
        out.clear();
        f.put(0xff0000, &mut out);
        assert_eq!(out, [0x00, 0xf8]);
    }

    #[test]
    fn messages() {
        let mut p = Parser::default();
        let mut buf = vec![4, 1, 0, 0, 0, 0, 0xff, 0x0d];
        assert_eq!(p.next(&mut buf), Ok(Some(Msg::Key { down: true, sym: 0xff0d })));
        assert!(buf.is_empty());
        let mut buf = vec![5, 5, 0, 10, 0, 20];
        assert_eq!(p.next(&mut buf), Ok(Some(Msg::Pointer { buttons: 5, x: 10, y: 20 })));
        let mut buf = vec![3, 1, 0, 1, 0, 2, 0, 3, 0, 4];
        assert_eq!(p.next(&mut buf), Ok(Some(Msg::Request { incremental: true, rect: Rect { x: 1, y: 2, w: 3, h: 4 } })));
        let mut buf = vec![2, 0, 0, 2, 0, 0, 0, 16, 0xff, 0xff, 0xef, 0xff, 9];
        assert_eq!(p.next(&mut buf), Ok(Some(Msg::Encodings(vec![16, -4097]))));
        assert_eq!(buf, [9]);
        // Whole messages only.
        let mut buf = vec![4, 1, 0, 0];
        assert_eq!(p.next(&mut buf), Ok(None));
        assert_eq!(buf.len(), 4);
        let mut buf = vec![6, 0, 0, 0, 0, 0, 0, 3, b'a', b'b'];
        assert_eq!(p.next(&mut buf), Ok(None));
        buf.push(b'c');
        assert_eq!(p.next(&mut buf), Ok(Some(Msg::Cut(b"abc".to_vec()))));
    }

    #[test]
    fn hostile_messages() {
        let mut p = Parser::default();
        assert_eq!(p.next(&mut vec![200]), Err(Error::Unknown(200)));
        assert_eq!(p.next(&mut vec![1]), Err(Error::Unknown(1)));
        assert_eq!(p.next(&mut vec![250, 0, 0]), Err(Error::Unknown(250)));
        // Too many encodings: refused before waiting for them.
        assert_eq!(p.next(&mut vec![2, 0, 0xff, 0xff]), Err(Error::TooLong));
        assert_eq!(p.next(&mut vec![2, 0, 0x04, 0x01]), Err(Error::TooLong));
        // A clipboard of four gigabytes (or a negative length) ends the connection.
        assert_eq!(p.next(&mut vec![6, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]), Err(Error::TooLong));
        assert_eq!(p.next(&mut vec![6, 0, 0, 0, 0x80, 0, 0, 0]), Err(Error::TooLong));
        // A bad pixel format.
        let mut buf = vec![0; 20];
        assert!(p.next(&mut buf).is_err());
        // A big but bearable clipboard is read and dropped, in pieces, without being kept.
        let len = (MAX_CUT + 1000) as u32;
        let mut p = Parser::default();
        let mut buf = vec![6, 0, 0, 0];
        buf.extend_from_slice(&len.to_be_bytes());
        buf.extend_from_slice(&vec![b'x'; 500]);
        assert_eq!(p.next(&mut buf), Ok(None));
        assert!(buf.is_empty());
        buf.extend_from_slice(&vec![b'x'; MAX_CUT]);
        assert_eq!(p.next(&mut buf), Ok(None));
        assert!(buf.is_empty());
        // The last bytes of the clipboard, and then an ordinary message.
        buf.extend_from_slice(&vec![b'x'; 500]);
        buf.extend_from_slice(&[5, 0, 0, 1, 0, 2]);
        assert_eq!(p.next(&mut buf), Ok(Some(Msg::Pointer { buttons: 0, x: 1, y: 2 })));
    }

    #[test]
    fn garbage_never_panics_or_grows() {
        let mut seed = 0x9e3779b97f4a7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..3000 {
            let mut p = Parser::default();
            let mut buf = Vec::new();
            'stream: for _ in 0..40 {
                let n = (next() % 40) as usize;
                // Mostly plausible message starts, so that the parser gets somewhere.
                let first = [0u8, 2, 3, 4, 5, 6, 7, 255][(next() % 8) as usize];
                buf.push(first);
                buf.extend((0..n).map(|_| next() as u8));
                loop {
                    match p.next(&mut buf) {
                        Ok(Some(_)) => {}
                        Ok(None) => break,
                        Err(_) => break 'stream,
                    }
                }
                assert!(buf.len() <= MAX_MESSAGE);
            }
        }
    }

    #[test]
    fn keys() {
        assert_eq!(key_for(b'a' as u32, 0), Some(Key::Typed(30, false)));
        assert_eq!(key_for(b'A' as u32, 0), Some(Key::Typed(30, true)));
        assert_eq!(key_for(b'@' as u32, 0), Some(Key::Typed(3, true)));
        assert_eq!(key_for(b'h' as u32, 1), Some(Key::Typed(36, false)));
        assert_eq!(key_for(0xff0d, 0), Some(Key::Code(28)));
        assert_eq!(key_for(0xffbe, 0), Some(Key::Code(59)));
        assert_eq!(key_for(0xffc7, 0), Some(Key::Code(68)));
        assert_eq!(key_for(0xffb5, 0), Some(Key::Code(76)));
        for sym in [0, 0x1f, 0x7f, 0x100, 0xe9, 0xffffff, u32::MAX, 0xffa0, 0xffba] {
            assert_eq!(key_for(sym, 0), None, "{:x}", sym);
        }
    }

    fn picture(w: usize, h: usize) -> Vec<u32> {
        (0..w * h).map(|i| match (i % w / 50 + i / w / 50) % 4 {
            0 => 0x1f2b24,
            1 => 0xffffff,
            // Many colours in one tile.
            2 => (i as u32).wrapping_mul(2654435761) & 0xffffff,
            _ => 0xdadada ^ (i % 3) as u32,
        }).collect()
    }

    /// A viewer's side of ZRLE, for the tests: rebuild pixels from an update.
    struct Viewer {
        w: usize,
        screen: Vec<u32>,
        inflater: Box<InflateState>,
    }

    impl Viewer {
        fn new(w: usize, h: usize) -> Viewer {
            Viewer { w, screen: vec![0; w * h], inflater: InflateState::new_boxed(DataFormat::Zlib) }
        }

        fn take(&mut self, update: &[u8], fmt: &PixelFormat, zrle: bool) -> usize {
            assert_eq!(update[0], 0);
            let n = be16(&update[2..4]);
            let mut at = 4;
            for _ in 0..n {
                let r = Rect { x: be16(&update[at..]), y: be16(&update[at + 2..]), w: be16(&update[at + 4..]), h: be16(&update[at + 6..]) };
                let enc = be32(&update[at + 8..]) as i32;
                at += 12;
                let px = |b: &[u8]| -> u32 {
                    // Back to 0x00RRGGBB from the viewer's format (32 bit only here).
                    assert_eq!(fmt.bpp, 32);
                    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
                };
                if enc == 0 {
                    assert!(!zrle);
                    for y in r.y..r.y + r.h {
                        for x in r.x..r.x + r.w {
                            self.screen[y * self.w + x] = px(&update[at..]);
                            at += 4;
                        }
                    }
                    continue;
                }
                assert_eq!(enc, 16);
                let len = be32(&update[at..]) as usize;
                at += 4;
                let mut raw = vec![0u8; 1 << 22];
                let r2 = inflate(&mut self.inflater, &update[at..at + len], &mut raw, MZFlush::Sync);
                assert!(r2.status.is_ok(), "{:?}", r2.status);
                assert_eq!(r2.bytes_consumed, len);
                let mut t = &raw[..r2.bytes_written];
                at += len;
                for ty in (r.y..r.y + r.h).step_by(TILE) {
                    for tx in (r.x..r.x + r.w).step_by(TILE) {
                        let (tw, th) = (TILE.min(r.x + r.w - tx), TILE.min(r.y + r.h - ty));
                        let kind = t[0];
                        t = &t[1..];
                        let cpixel = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], 0]);
                        match kind {
                            1 => {
                                let c = cpixel(t);
                                t = &t[3..];
                                for y in 0..th {
                                    for x in 0..tw {
                                        self.screen[(ty + y) * self.w + tx + x] = c;
                                    }
                                }
                            }
                            0 => {
                                for y in 0..th {
                                    for x in 0..tw {
                                        self.screen[(ty + y) * self.w + tx + x] = cpixel(t);
                                        t = &t[3..];
                                    }
                                }
                            }
                            k @ 2..=16 => {
                                let palette: Vec<u32> = (0..k as usize).map(|i| cpixel(&t[3 * i..])).collect();
                                t = &t[3 * k as usize..];
                                let bits = match k {
                                    2 => 1,
                                    3..=4 => 2,
                                    _ => 4,
                                };
                                for y in 0..th {
                                    let row_bytes = (tw * bits).div_ceil(8);
                                    for x in 0..tw {
                                        let byte = t[x * bits / 8];
                                        let shift = 8 - bits - (x * bits % 8);
                                        let i = (byte >> shift) as usize & ((1 << bits) - 1);
                                        self.screen[(ty + y) * self.w + tx + x] = palette[i];
                                    }
                                    t = &t[row_bytes..];
                                }
                            }
                            k => panic!("subencoding {}", k),
                        }
                    }
                }
                assert!(t.is_empty());
            }
            assert_eq!(at, update.len());
            n
        }
    }

    #[test]
    fn dirty_rectangles() {
        let (w, h) = (200, 150);
        let a = vec![0u32; w * h];
        let mut b = a.clone();
        assert!(dirty_rects(&a, &b, w, h, None).is_empty());
        // One pixel: its tile.
        b[70 * w + 130] = 1;
        assert_eq!(dirty_rects(&a, &b, w, h, None), [Rect { x: 128, y: 64, w: 64, h: 64 }]);
        // Corner tiles are cut to the screen.
        b[149 * w + 199] = 1;
        let r = dirty_rects(&a, &b, w, h, None);
        assert_eq!(r[1], Rect { x: 192, y: 128, w: 8, h: 22 });
        // Tiles beside and below each other join.
        let mut b = a.clone();
        for (x, y) in [(5, 5), (70, 5), (5, 70), (70, 70)] {
            b[y * w + x] = 1;
        }
        assert_eq!(dirty_rects(&a, &b, w, h, None), [Rect { x: 0, y: 0, w: 128, h: 128 }]);
        // Forced: everything inside the region.
        let f = Rect { x: 0, y: 0, w: 10, h: 10 };
        assert_eq!(dirty_rects(&a, &a, w, h, Some(&f)), [Rect { x: 0, y: 0, w: 64, h: 64 }]);
        // Wrong sizes give nothing rather than panic.
        assert!(dirty_rects(&a, &b[..5], w, h, None).is_empty());
        assert!(dirty_rects(&[], &[], 0, 0, None).is_empty());
    }

    #[test]
    fn raw_and_zrle_rebuild_the_picture() {
        for zrle in [false, true] {
            let (w, h) = (230, 170);
            let mut shown = picture(w, h);
            let mut enc = Encoder::new(w, h);
            enc.zrle = zrle;
            let mut viewer = Viewer::new(w, h);
            let all = Rect { x: 0, y: 0, w, h };
            let first = enc.update(&shown, &all, false).unwrap();
            assert!(viewer.take(&first, &enc.fmt, zrle) > 0);
            assert_eq!(viewer.screen, shown);
            // Nothing changed: nothing to send.
            assert!(enc.update(&shown, &all, false).is_none());
            // A change in two places: only those, and a second update through the same stream.
            shown[10 * w + 10] = 0x123456;
            shown[160 * w + 225] = 0x654321;
            let second = enc.update(&shown, &all, false).unwrap();
            assert!(second.len() < first.len() / 2, "{} {}", second.len(), first.len());
            assert_eq!(viewer.take(&second, &enc.fmt, zrle), 2);
            assert_eq!(viewer.screen, shown);
            // Asked outside of the changed place: not sent yet, then sent when asked.
            shown[100 * w + 100] = 0xabcdef;
            let corner = Rect { x: 0, y: 0, w: 20, h: 20 };
            assert!(enc.update(&shown, &corner, false).is_none());
            let rest = enc.update(&shown, &all, false).unwrap();
            viewer.take(&rest, &enc.fmt, zrle);
            assert_eq!(viewer.screen, shown);
            // A full refresh on request, though nothing changed.
            let again = enc.update(&shown, &all, true).unwrap();
            viewer.take(&again, &enc.fmt, zrle);
            assert_eq!(viewer.screen, shown);
            // Absurd requests do not panic.
            assert!(enc.update(&shown, &Rect { x: 9999, y: 9999, w: 5, h: 5 }, true).is_none());
            assert!(enc.update(&shown, &Rect { x: 0, y: 0, w: 0, h: 0 }, true).is_none());
            assert!(enc.update(&shown[..10], &all, true).is_none());
        }
    }

    #[test]
    fn zrle_is_small_for_a_flat_screen() {
        let (w, h) = (1280, 800);
        let flat = vec![0x1f2b24u32; w * h];
        let mut enc = Encoder::new(w, h);
        enc.zrle = true;
        let update = enc.update(&flat, &Rect { x: 0, y: 0, w, h }, true).unwrap();
        assert!(update.len() < 20_000, "{}", update.len());
    }

    #[test]
    fn other_pixel_formats_have_the_right_size() {
        let (w, h) = (70, 70);
        let shown = picture(w, h);
        let mut enc = Encoder::new(w, h);
        enc.fmt = PixelFormat { bpp: 16, depth: 16, big: true, max: [31, 63, 31], shift: [11, 5, 0] };
        let all = Rect { x: 0, y: 0, w, h };
        let update = enc.update(&shown, &all, true).unwrap();
        assert_eq!(update.len(), 4 + 12 + w * h * 2);
        let mut enc = Encoder::new(w, h);
        enc.fmt = PixelFormat { bpp: 8, depth: 8, big: false, max: [7, 7, 3], shift: [0, 3, 6] };
        enc.zrle = true;
        assert!(enc.update(&shown, &all, true).is_some());
        // A 32 bit format with the colours in the high bytes sends three bytes in ZRLE.
        let mut out = Vec::new();
        PixelFormat { bpp: 32, depth: 24, big: false, max: [255; 3], shift: [24, 16, 8] }.put_c(0x112233, &mut out);
        assert_eq!(out, [0x33, 0x22, 0x11]);
        out.clear();
        NATIVE.put_c(0x112233, &mut out);
        assert_eq!(out, [0x33, 0x22, 0x11]);
    }
}
