//! WAV files, brought to what the card is set to: 48 kHz, 16 bit, stereo.

use std::io::Read;

use crate::RATE;

/// Longest file taken, in bytes (about 8 minutes of CD audio).
const LIMIT: u64 = 90 << 20;

pub fn load(path: &str) -> Result<Vec<i16>, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {}", path, e))?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("not a file".into());
    }
    let mut data = Vec::new();
    file.take(LIMIT).read_to_end(&mut data).map_err(|e| e.to_string())?;
    parse(&data)
}

/// Write 48 kHz, 16 bit, stereo samples.
pub fn save(path: &str, samples: &[i16]) -> Result<(), String> {
    let size = (samples.len() * 2) as u32;
    let mut data = b"RIFF".to_vec();
    data.extend((36 + size).to_le_bytes());
    data.extend(b"WAVEfmt ");
    for field in [16, 1 | 2 << 16, RATE, RATE * 4, 4 | 16 << 16] {
        data.extend(u32::to_le_bytes(field));
    }
    data.extend(b"data");
    data.extend(size.to_le_bytes());
    data.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
    std::fs::write(path, data).map_err(|e| format!("{}: {}", path, e))
}

fn parse(data: &[u8]) -> Result<Vec<i16>, String> {
    if data.len() < 12 || &data[..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        return Err("not a WAV file".into());
    }
    let le16 = |b: &[u8]| u16::from_le_bytes([b[0], b[1]]);
    let le32 = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let (mut format, mut samples, mut at) = (None, &data[..0], 12);
    while at + 8 <= data.len() {
        let size = le32(&data[at + 4..]) as usize;
        let body = &data[at + 8..data.len().min((at + 8).saturating_add(size))];
        match &data[at..at + 4] {
            b"fmt " if body.len() >= 16 => format = Some((le16(body), le16(&body[2..]) as usize, le32(&body[4..]), le16(&body[14..]))),
            b"data" => samples = body,
            _ => {}
        }
        at = (at + 8).saturating_add(size + (size & 1));
    }
    let (kind, channels, rate, bits) = format.ok_or("no format in the file")?;
    if !(kind == 1 || kind == 0xfffe) || !(bits == 8 || bits == 16) || !(1..=8).contains(&channels) || !(4000..=192_000).contains(&rate) {
        return Err("only plain 8 or 16 bit WAV files are played".into());
    }
    let one: Vec<i16> = if bits == 8 { samples.iter().map(|&b| (b as i16 - 128) << 8).collect() } else { samples.chunks_exact(2).map(|b| le16(b) as i16).collect() };
    let frames = one.len() / channels;
    if frames == 0 {
        return Ok(Vec::new());
    }
    let wanted = (frames as u64 * RATE as u64 / rate as u64) as usize;
    let mut out = Vec::with_capacity(wanted * 2);
    for i in 0..wanted {
        // Between the two nearest samples of the file.
        let at = i as u64 * rate as u64;
        let (k, part) = ((at / RATE as u64) as usize, (at % RATE as u64) as i64);
        for side in 0..2 {
            let c = side.min(channels - 1);
            let a = one[k.min(frames - 1) * channels + c] as i64;
            let b = one[(k + 1).min(frames - 1) * channels + c] as i64;
            out.push((a + (b - a) * part / RATE as i64) as i16);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{load, parse, save};

    #[test]
    fn what_is_saved_loads_again() {
        let path = std::env::temp_dir().join(format!("wav-{}", std::process::id()));
        let path = path.to_str().unwrap();
        let samples = [1i16, -2, 300, -400];
        save(path, &samples).unwrap();
        assert_eq!(load(path).unwrap(), samples);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn mono_8_khz_becomes_stereo_48_khz() {
        let mut w = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x04\0\0\0".to_vec();
        w.extend_from_slice(&[0, 0, 0x58, 0x02]);
        let s = parse(&w).unwrap();
        assert_eq!(s.len(), 24);
        assert_eq!((s[0], s[1], s[6], s[7], s[12]), (0, 0, 300, 300, 600));
        assert!(parse(b"RIFF").is_err());
    }
}
