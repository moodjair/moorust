//! Where recorded samples come from: the Bluetooth headset's microphone while one is
//! connected (`bt daemon` then switches it to its voice link), else the sound card's.

use std::io::{self, Read};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use crate::alsa::Pcm;
use crate::{bluetooth, RATE};

/// Frames read from the card between two looks for a headset (half a second).
const LOOK_EVERY: usize = 24000;

enum Way {
    /// The card's microphone and how many channels it has.
    Card(Pcm, usize),
    /// The connection, and the bytes of a frame not yet complete.
    Headset(UnixStream, Vec<u8>),
}

pub struct Input {
    way: Way,
    since_look: usize,
}

/// The first capture device that opens, stereo or else mono.
fn card() -> Result<Way, String> {
    let mut devices: Vec<String> = std::fs::read_dir("/dev/snd").into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("pcm") && n.ends_with('c')).collect();
    if let Some(l) = crate::loopback() {
        devices.retain(|d| !d.starts_with(&format!("pcmC{}D", l)));
    }
    devices.sort();
    let mut last = "no microphone".to_string();
    for d in devices {
        for channels in [2, 1] {
            match Pcm::capture(&format!("/dev/snd/{}", d), channels) {
                Ok(p) => return Ok(Way::Card(p, channels as usize)),
                Err(e) => last = format!("{}: {}", d, e),
            }
        }
    }
    Err(last)
}

fn headset() -> Option<Way> {
    bluetooth::routed().then(|| bluetooth::record(bluetooth::SOCKET)).flatten().map(|s| Way::Headset(s, Vec::new()))
}

impl Input {
    /// 48 kHz, 16 bit; read as stereo.
    pub fn open() -> Result<Input, String> {
        Ok(Input { way: match headset() { Some(h) => h, None => card()? }, since_look: 0 })
    }

    /// Fill `out` with stereo frames as far as they have come; the number of frames, none
    /// when nothing arrived for a moment.
    pub fn read(&mut self, out: &mut [i16]) -> io::Result<usize> {
        let frames = out.len() / 2;
        match &mut self.way {
            Way::Card(pcm, channels) => {
                let n = pcm.read(&mut out[..frames * *channels], *channels)?;
                if *channels == 1 {
                    for i in (0..n).rev() {
                        (out[2 * i], out[2 * i + 1]) = (out[i], out[i]);
                    }
                }
                self.since_look += n;
                if self.since_look >= LOOK_EVERY {
                    self.since_look = 0;
                    if let Some(h) = headset() {
                        self.way = h;
                    }
                }
                Ok(n)
            }
            Way::Headset(stream, part) => {
                let mut bytes = vec![0u8; frames * 4];
                bytes[..part.len()].copy_from_slice(part);
                match stream.read(&mut bytes[part.len()..]) {
                    // The headset is gone (or its voice link): on with the card.
                    Ok(0) => {
                        self.way = card().map_err(io::Error::other)?;
                        Ok(0)
                    }
                    Ok(n) => {
                        let have = part.len() + n;
                        for (o, b) in out.iter_mut().zip(bytes[..have & !3].as_chunks::<2>().0) {
                            *o = i16::from_le_bytes(*b);
                        }
                        *part = bytes[have & !3..have].to_vec();
                        Ok(have / 4)
                    }
                    Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => Ok(0),
                    Err(e) => Err(e),
                }
            }
        }
    }
}

/// Record so many seconds of stereo samples.
pub fn record(seconds: u32) -> Result<Vec<i16>, String> {
    let mut input = Input::open()?;
    let wanted = (seconds * RATE) as usize * 2;
    let end = Instant::now() + Duration::from_secs(seconds as u64 + 5);
    let mut all = Vec::with_capacity(wanted);
    let mut buf = [0i16; 2048];
    while all.len() < wanted && Instant::now() < end {
        let n = input.read(&mut buf).map_err(|e| format!("recording: {}", e))?;
        all.extend_from_slice(&buf[..n * 2]);
    }
    all.truncate(wanted);
    if all.is_empty() {
        return Err("the microphone gave no sound".into());
    }
    Ok(all)
}
