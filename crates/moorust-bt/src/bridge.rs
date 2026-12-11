//! The browser's way to the earbuds. Browsers only know ALSA, so while a headset is paired
//! `desk` points theirs at the kernel's loopback card (snd-aloop) and we carry what comes
//! out of it on to where `moorust-sound` programs go: the earbuds while they are connected,
//! else the sound card.
//!
//! What is played into device 0 of the loopback is captured from device 1. We hold our end
//! open all along, which fixes the format the browser's end must use (48 kHz, 16 bit,
//! stereo), and move samples only while the browser's end is open.
//!
//! The other way round, what we play into device 1 is what the browser records from
//! device 0: the headset's microphone while one is connected, else the card's. Opening it
//! for the headset is what switches the headset to its voice link.

use std::fs;
use std::io;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use moorust_sound::alsa::Pcm;
use moorust_sound::{loopback, Input, Output, RATE};

use crate::log;

/// There while the loopback is ready: `desk` looks for it.
pub const READY: &str = "/run/bluetooth.bridge";
/// Silence after which the output is let go of, so that the card is free and the earbuds'
/// stream stops.
const QUIET: u64 = RATE as u64;
const FRAMES: usize = 1024;

/// The loopback's two cables: what is played into device 0 and read from device 1, and
/// the other way round.
const FROM_BROWSER: u8 = 0;
const TO_BROWSER: u8 = 1;

/// Whether the browser's end of a cable is open. (The usual per-stream status files are
/// not there in every kernel; the loopback's own are.)
fn in_use(card: u32, cable: u8) -> bool {
    let end = if cable == FROM_BROWSER { "Playback" } else { "Capture" };
    fs::read_to_string(format!("/proc/asound/card{}/cable#{}", card, cable)).is_ok_and(|s| end_open(&s, end))
}

/// A cable's file: for each substream "Cable N substream M:", then "inactive", or its
/// state followed by "Playback" and "Capture", each with "inactive" below it when closed.
/// Only the first substream is ever used.
fn end_open(text: &str, end: &str) -> bool {
    let mut lines = text.lines().map(str::trim).skip(1).take_while(|l| !l.starts_with("Cable "));
    lines.any(|l| l == end) && lines.next().is_some_and(|l| l != "inactive")
}

/// Load the driver and give its card.
fn card() -> Option<u32> {
    if loopback().is_none() && !Command::new("/bin/modprobe").args(["-q", "snd-aloop"]).status().is_ok_and(|s| s.success()) {
        return None;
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
        if !in_use(card, FROM_BROWSER) {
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

/// How long the browser must have the microphone open before we open the real one: a
/// page that only looks at what there is must not switch the headset over.
const MEANT: Duration = Duration::from_millis(300);

/// From the microphone to the browser.
fn capture(card: u32, to: Pcm) {
    let mut since: Option<Instant> = None;
    let mut input: Option<Input> = None;
    let mut buf = vec![0i16; FRAMES * 2];
    loop {
        if !in_use(card, TO_BROWSER) {
            since = None;
            if input.take().is_some() {
                let _ = to.stop();
            }
            thread::sleep(Duration::from_millis(100));
            continue;
        }
        if since.get_or_insert_with(Instant::now).elapsed() < MEANT {
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        let from = match &mut input {
            Some(i) => i,
            None => match Input::open() {
                Ok(i) => {
                    let _ = to.start();
                    input.insert(i)
                }
                Err(e) => {
                    log(&format!("browser microphone: {}", e));
                    thread::sleep(Duration::from_secs(1));
                    continue;
                }
            },
        };
        match from.read(&mut buf) {
            Ok(n) => {
                if let Err(e) = to.write(&buf[..n * 2]) {
                    log(&format!("browser microphone: {}", e));
                    thread::sleep(Duration::from_secs(1));
                }
            }
            Err(e) => {
                log(&format!("browser microphone: {}", e));
                input = None;
                thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

/// Set the loopback up and serve it until we end. Returns once it is ready.
pub fn start() -> Result<(), String> {
    let _ = fs::remove_file(READY);
    let card = card().ok_or("no loopback sound card (snd-aloop)")?;
    let open = |e: io::Error| format!("loopback: {}", e);
    let from = Pcm::capture(&format!("/dev/snd/pcmC{}D1c", card), 2).map_err(open)?;
    let to = Pcm::open(&format!("/dev/snd/pcmC{}D1p", card)).map_err(open)?;
    thread::spawn(move || playback(card, from));
    thread::spawn(move || capture(card, to));
    fs::write(READY, format!("{}\n", card)).map_err(|e| format!("{}: {}", READY, e))?;
    log("browser sound goes through the loopback card");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cable_files_and_silence() {
        // As the kernel writes it: the browser plays, nothing records.
        let playing = "Cable 0 substream 0:\n  valid: 1\n  running: 1\n  pause: 0\n  Playback\n    buffer_size:\t32768\n  Capture\n    inactive\nCable 0 substream 1:\n  inactive\n";
        assert!(end_open(playing, "Playback") && !end_open(playing, "Capture"));
        assert!(!end_open("Cable 1 substream 0:\n  inactive\nCable 1 substream 1:\n  valid: 1\n  Capture\n    buffer_size: 1\n", "Capture"));
        assert!(!end_open("", "Playback"));
        assert!(silent(&[0, 1, -2]) && !silent(&[0, 40]));
    }
}
