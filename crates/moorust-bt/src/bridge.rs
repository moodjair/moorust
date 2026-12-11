//! The browser's way to the earbuds. Browsers only know ALSA, so while a headset is paired
//! `desk` points theirs at the kernel's loopback card (snd-aloop) and we carry what comes
//! out of it on to where `moorust-sound` programs go: the earbuds while they are connected,
//! else the sound card.
//!
//! What is played into device 0 of the loopback is captured from device 1. We hold our end
//! open all along, which fixes the format the browser's end must use (48 kHz, 16 bit,
//! stereo), and move samples only while the browser's end is open.

use std::fs;
use std::io;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use moorust_sound::alsa::Pcm;
use moorust_sound::{loopback, Output, RATE};

use crate::log;

/// There while the loopback is ready: `desk` looks for it.
pub const READY: &str = "/run/bluetooth.bridge";
/// Silence after which the output is let go of, so that the card is free and the earbuds'
/// stream stops.
const QUIET: u64 = RATE as u64;
const FRAMES: usize = 1024;

/// Whether a stream of the loopback card is open, e.g. "pcm0p": device 0, playing.
fn in_use(card: u32, stream: &str) -> bool {
    fs::read_to_string(format!("/proc/asound/card{}/{}/sub0/status", card, stream)).is_ok_and(|s| open_status(&s))
}

/// The text of a stream's status file: "closed", or its state and positions.
fn open_status(text: &str) -> bool {
    text.lines().any(|l| matches!(l.trim(), "state: RUNNING" | "state: PREPARED" | "state: DRAINING" | "state: XRUN"))
}

/// Load the driver and give its card.
fn card() -> Option<u32> {
    if loopback().is_none() {
        let _ = Command::new("/bin/modprobe").args(["-q", "snd-aloop"]).status();
    }
    // The device nodes follow at once, but not within the same instant.
    for _ in 0..20 {
        if let Some(c) = loopback() {
            return Some(c);
        }
        thread::sleep(Duration::from_millis(100));
    }
    None
}

/// From the browser to the earbuds or the speakers.
fn playback(card: u32, from: Pcm) {
    let mut buf = vec![0i16; FRAMES * 2];
    let (mut reading, mut quiet) = (false, QUIET);
    let mut out: Option<Output> = None;
    let mut retry = Instant::now();
    loop {
        if !in_use(card, "pcm0p") {
            if std::mem::take(&mut reading) {
                let _ = from.stop();
            }
            out = None;
            thread::sleep(Duration::from_millis(100));
            continue;
        }
        let read = if reading { Ok(()) } else { from.start() }.and_then(|()| from.read(&mut buf, 2));
        let frames = match read {
            Ok(n) => n,
            Err(e) => {
                log(&format!("browser sound: {}", e));
                thread::sleep(Duration::from_secs(1));
                reading = false;
                continue;
            }
        };
        reading = true;
        let samples = &buf[..frames * 2];
        quiet = if silent(samples) { quiet.saturating_add(frames as u64) } else { 0 };
        if quiet >= QUIET {
            out = None;
            continue;
        }
        if out.is_none() && Instant::now() >= retry {
            retry = Instant::now() + Duration::from_millis(500);
            out = Output::open().and_then(|mut o| o.start().map_err(|e| e.to_string()).map(|()| o)).ok();
        }
        if let Some(o) = &mut out {
            if o.write(samples).is_err() {
                out = None;
            }
        }
    }
}

/// Nothing to hear (a stream that is open but plays nothing, give or take dither).
fn silent(samples: &[i16]) -> bool {
    samples.iter().all(|s| s.unsigned_abs() <= 2)
}

/// Set the loopback up and serve it until we end. Returns once it is ready.
pub fn start() -> Result<(), String> {
    let _ = fs::remove_file(READY);
    let card = card().ok_or("no loopback sound card (snd-aloop)")?;
    let open = |e: io::Error| format!("loopback: {}", e);
    let from = Pcm::capture(&format!("/dev/snd/pcmC{}D1c", card), 2).map_err(open)?;
    thread::spawn(move || playback(card, from));
    fs::write(READY, format!("{}\n", card)).map_err(|e| format!("{}: {}", READY, e))?;
    log("browser sound goes through the loopback card");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_files_and_silence() {
        assert!(!open_status("closed\n"));
        assert!(open_status("state: RUNNING\nowner_pid   : 812\ntrigger_time: 61.5\n"));
        assert!(!open_status("state: OPEN\n") && !open_status(""));
        assert!(silent(&[0, 1, -2]) && !silent(&[0, 40]));
    }
}
