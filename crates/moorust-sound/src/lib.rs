//! Sound on the kernel's ALSA interface: the volume and the playback device, for the
//! `sound` command and the desktop's media player.

pub mod alsa;
pub mod wav;

use std::fs;

use alsa::{Mixer, Pcm};

pub use alsa::RATE;

/// The controls that make up "the volume", by name; the first present one is shown.
const OUTPUTS: [&str; 5] = ["Master", "PCM", "Speaker", "Headphone", "Front"];

pub fn cards() -> Vec<u32> {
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

/// Set every output control: to a level, and on or off.
pub fn set(level: Option<i64>, on: Option<bool>) -> Result<(), String> {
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

/// The playback devices to try, speakers before a monitor's HDMI.
fn devices() -> Vec<String> {
    let mut devices: Vec<String> = fs::read_dir("/dev/snd").into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("pcm") && n.ends_with('p')).collect();
    // Cards with a mixer (speakers) before those without (often a monitor's HDMI).
    let preferred: Vec<u32> = cards().into_iter().filter(|&c| Mixer::open(c).is_ok_and(|m| m.controls.iter().any(|x| is_output(&x.name)))).collect();
    devices.sort_by_key(|d| (!preferred.iter().any(|c| d.starts_with(&format!("pcmC{}D", c))), d.clone()));
    devices
}

/// The first playback device that opens, set to 48 kHz, 16 bit, stereo.
pub fn output() -> Result<Pcm, String> {
    let mut last = "no sound card".to_string();
    for d in devices() {
        match Pcm::open(&format!("/dev/snd/{}", d)) {
            Ok(p) => return Ok(p),
            Err(e) => last = format!("{}: {}", d, e),
        }
    }
    Err(last)
}

/// Play interleaved stereo samples to the end, on the first device that takes them.
pub fn play(samples: &[i16]) -> Result<(), String> {
    let mut last = "no sound card".to_string();
    for d in devices() {
        match Pcm::open(&format!("/dev/snd/{}", d)).and_then(|p| p.play(samples)) {
            Ok(()) => return Ok(()),
            Err(e) => last = format!("{}: {}", d, e),
        }
    }
    Err(last)
}
