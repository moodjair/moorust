//! Sound on the kernel's ALSA interface: the volume and the playback device, for the
//! `sound` command and the desktop's media player. While Bluetooth earbuds are connected
//! both go to them instead (see `bluetooth`).

pub mod alsa;
pub mod bluetooth;
mod input;
mod output;
pub mod wav;

use std::fs;

pub use input::{record, Input};
pub use output::Output;

use alsa::{Mixer, Pcm};

pub use alsa::RATE;

/// The controls that make up "the volume", by name; the first present one is shown.
const OUTPUTS: [&str; 5] = ["Master", "PCM", "Speaker", "Headphone", "Front"];

/// The card of the kernel's loopback driver (snd-aloop), which carries the browser's sound
/// to `bt daemon` and is no sound card to play on or record from.
pub fn loopback() -> Option<u32> {
    all_cards().into_iter().find(|c| fs::read_to_string(format!("/proc/asound/card{}/id", c)).is_ok_and(|id| id.trim() == "Loopback"))
}

/// The sound cards, without the loopback.
pub fn cards() -> Vec<u32> {
    let skip = loopback();
    all_cards().into_iter().filter(|&c| Some(c) != skip).collect()
}

fn all_cards() -> Vec<u32> {
    let mut found: Vec<u32> = fs::read_dir("/dev/snd").into_iter().flatten().flatten().filter_map(|e| e.file_name().to_string_lossy().strip_prefix("controlC")?.parse().ok()).collect();
    found.sort_unstable();
    found
}

/// The mixers that have a volume of their own.
pub fn mixers() -> Vec<Mixer> {
    cards().into_iter().filter_map(|c| Mixer::open(c).ok()).filter(|m| m.controls.iter().any(|c| is_output(&c.name))).collect()
}

fn is_output(name: &str) -> bool {
    OUTPUTS.iter().any(|o| name.strip_prefix(o).is_some_and(|rest| rest == " Playback Volume" || rest == " Playback Switch"))
}

pub fn percent(mixer: &Mixer) -> Option<(i64, bool)> {
    let control = |suffix: &str| OUTPUTS.iter().find_map(|o| mixer.controls.iter().find(|c| c.name == format!("{} {}", o, suffix)));
    let volume = control("Playback Volume")?;
    let value = mixer.read(volume).ok()?;
    let muted = control("Playback Switch").is_some_and(|s| mixer.read(s).is_ok_and(|v| v == 0));
    Some((((value - volume.low) * 100 + (volume.high - volume.low) / 2) / (volume.high - volume.low).max(1), muted))
}

/// The volume of what sound goes to now, in percent, and whether it is muted.
pub fn volume() -> Result<(i64, bool), String> {
    if bluetooth::routed() {
        if let Ok(answer) = bluetooth::ask(bluetooth::SOCKET, "volume") {
            if let Some((level, rest)) = answer.split_once('%') {
                if let Ok(level) = level.parse() {
                    return Ok((level, rest.contains("muted")));
                }
            }
        }
    }
    speaker_volume().ok_or_else(|| "no volume control".into())
}

/// The volume of the sound card.
pub fn speaker_volume() -> Option<(i64, bool)> {
    mixers().iter().find_map(percent)
}

/// Set the volume of what sound goes to now: to a level, and on or off.
pub fn set(level: Option<i64>, on: Option<bool>) -> Result<(), String> {
    if bluetooth::routed() {
        let done = level.map(|l| bluetooth::ask(bluetooth::SOCKET, &format!("volume {}", l.clamp(0, 100)))).transpose().and_then(|_| {
            on.map(|on| bluetooth::ask(bluetooth::SOCKET, if on { "unmute" } else { "mute" })).transpose()
        });
        // Gone just now: the speakers take it.
        if done.is_ok() {
            return Ok(());
        }
    }
    set_speakers(level, on)
}

/// Set every output control of the sound cards.
fn set_speakers(level: Option<i64>, on: Option<bool>) -> Result<(), String> {
    let all = mixers();
    if all.is_empty() {
        return Err("this sound card has no volume control".into());
    }
    for mixer in &all {
        for c in mixer.controls.iter().filter(|c| is_output(&c.name)) {
            let value = if c.switch { on.map(i64::from) } else { level.map(|l| c.low + ((c.high - c.low) * l + 50) / 100) };
            if let Some(v) = value {
                mixer.write(c, v).map_err(|e| format!("{}: {}", c.name, e))?;
            }
        }
    }
    Ok(())
}

/// Every switch and level of every card, with its value: `card name = value (range)`.
pub fn controls() -> Vec<String> {
    let mut lines = Vec::new();
    for card in cards() {
        let Ok(mixer) = Mixer::open(card) else { continue };
        for c in &mixer.controls {
            let value = mixer.read(c).map_or_else(|e| e.to_string(), |v| v.to_string());
            let range = if c.switch { String::new() } else { format!(" ({}..{})", c.low, c.high) };
            lines.push(format!("{} {} = {}{}", card, c.name, value, range));
        }
    }
    lines
}

/// Nothing else sets the card up for recording, and many start with the input shut: open
/// the capture switches, and raise a capture level that is at its lowest.
pub fn enable_mic() -> Result<(), String> {
    let mut found = false;
    for mixer in cards().into_iter().filter_map(|c| Mixer::open(c).ok()) {
        for c in &mixer.controls {
            let value = if c.name.ends_with("Capture Switch") {
                1
            } else if c.name.ends_with("Capture Volume") && mixer.read(c).is_ok_and(|v| v <= c.low) {
                c.low + (c.high - c.low) * 3 / 4
            } else {
                continue;
            };
            mixer.write(c, value).map_err(|e| format!("{}: {}", c.name, e))?;
            found = true;
        }
    }
    if found { Ok(()) } else { Err("this sound card has no capture control".into()) }
}

/// The playback devices to try, speakers before a monitor's HDMI.
fn devices() -> Vec<String> {
    let mut devices: Vec<String> = fs::read_dir("/dev/snd").into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("pcm") && n.ends_with('p')).collect();
    if let Some(l) = loopback() {
        devices.retain(|d| !d.starts_with(&format!("pcmC{}D", l)));
    }
    // Cards with a mixer (speakers) before those without (often a monitor's HDMI).
    let preferred: Vec<u32> = cards().into_iter().filter(|&c| Mixer::open(c).is_ok_and(|m| m.controls.iter().any(|x| is_output(&x.name)))).collect();
    devices.sort_by_key(|d| (!preferred.iter().any(|c| d.starts_with(&format!("pcmC{}D", c))), d.clone()));
    devices
}

/// The first playback device that opens, set to 48 kHz, 16 bit, stereo.
fn card() -> Result<Pcm, String> {
    let mut last = "no sound card".to_string();
    for d in devices() {
        match Pcm::open(&format!("/dev/snd/{}", d)) {
            Ok(p) => return Ok(p),
            Err(e) => last = format!("{}: {}", d, e),
        }
    }
    Err(last)
}

/// Play interleaved stereo samples to the end, on the earbuds when they are there, else
/// on the first device that takes them.
pub fn play(samples: &[i16]) -> Result<(), String> {
    if bluetooth::routed() {
        // Moves to the speakers by itself if the earbuds go away.
        let mut out = Output::open()?;
        out.start().and_then(|()| samples.chunks(2048).try_for_each(|c| out.write(c))).map_err(|e| e.to_string())?;
        out.drain();
        return Ok(());
    }
    let mut last = "no sound card".to_string();
    for d in devices() {
        match Pcm::open(&format!("/dev/snd/{}", d)).and_then(|p| p.play(samples)) {
            Ok(()) => return Ok(()),
            Err(e) => last = format!("{}: {}", d, e),
        }
    }
    Err(last)
}
