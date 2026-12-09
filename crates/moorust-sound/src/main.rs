//! `sound`: the volume, and playing WAV files.

mod alsa;
mod wav;

use std::fs;

use alsa::{Mixer, Pcm, RATE};

const USAGE: &str = "usage:
  sound volume            show it
  sound volume N|+N|-N    set it, in percent
  sound mute | unmute
  sound play FILE.wav
  sound test              a short tone";

/// The controls that make up "the volume", by name; the first present one is shown.
const OUTPUTS: [&str; 5] = ["Master", "PCM", "Speaker", "Headphone", "Front"];

fn cards() -> Vec<u32> {
    let mut found: Vec<u32> = fs::read_dir("/dev/snd").into_iter().flatten().flatten().filter_map(|e| e.file_name().to_string_lossy().strip_prefix("controlC")?.parse().ok()).collect();
    found.sort_unstable();
    found
}

/// The mixers that have a volume of their own.
fn mixers() -> Vec<Mixer> {
    cards().into_iter().filter_map(|c| Mixer::open(c).ok()).filter(|m| m.controls.iter().any(|c| is_output(&c.name))).collect()
}

fn is_output(name: &str) -> bool {
    OUTPUTS.iter().any(|o| name.strip_prefix(o).is_some_and(|rest| rest == " Playback Volume" || rest == " Playback Switch"))
}

fn percent(mixer: &Mixer) -> Option<(i64, bool)> {
    let control = |suffix: &str| OUTPUTS.iter().find_map(|o| mixer.controls.iter().find(|c| c.name == format!("{} {}", o, suffix)));
    let volume = control("Playback Volume")?;
    let value = mixer.read(volume).ok()?;
    let muted = control("Playback Switch").is_some_and(|s| mixer.read(s).is_ok_and(|v| v == 0));
    Some((((value - volume.low) * 100 + (volume.high - volume.low) / 2) / (volume.high - volume.low).max(1), muted))
}

/// Set every output control: to a level, and on or off.
fn set(level: Option<i64>, on: Option<bool>) -> Result<(), String> {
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

fn play(samples: &[i16]) -> Result<(), String> {
    let mut devices: Vec<String> = fs::read_dir("/dev/snd").into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("pcm") && n.ends_with('p')).collect();
    // Cards with a mixer (speakers) before those without (often a monitor's HDMI).
    let preferred: Vec<u32> = cards().into_iter().filter(|&c| Mixer::open(c).is_ok_and(|m| m.controls.iter().any(|x| is_output(&x.name)))).collect();
    devices.sort_by_key(|d| (!preferred.iter().any(|c| d.starts_with(&format!("pcmC{}D", c))), d.clone()));
    let mut last = "no sound card".to_string();
    for d in devices {
        match Pcm::open(&format!("/dev/snd/{}", d)).and_then(|p| p.play(samples)) {
            Ok(()) => return Ok(()),
            Err(e) => last = format!("{}: {}", d, e),
        }
    }
    Err(last)
}

/// A soft half second at 440 Hz.
fn tone() -> Vec<i16> {
    (0..RATE / 2)
        .flat_map(|i| {
            let s = ((i as f32 * 440.0 * std::f32::consts::TAU / RATE as f32).sin() * 8000.0) as i16;
            [s, s]
        })
        .collect()
}

fn run(args: &[&str]) -> Result<(), String> {
    match args {
        ["volume"] => {
            let (level, muted) = mixers().iter().find_map(percent).ok_or("no volume control")?;
            println!("{}%{}", level, if muted { " muted" } else { "" });
            Ok(())
        }
        ["volume", value] => {
            let number: i64 = value.parse().map_err(|_| USAGE)?;
            let level = if value.starts_with(['+', '-']) { mixers().iter().find_map(percent).ok_or("no volume control")?.0 + number } else { number };
            set(Some(level.clamp(0, 100)), Some(true))
        }
        ["mute"] => set(None, Some(false)),
        ["unmute"] => set(None, Some(true)),
        ["play", file] => play(&wav::load(file)?),
        ["test"] => play(&tone()),
        _ => Err(USAGE.into()),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if let Err(e) = run(&args) {
        eprintln!("sound: {}", e);
        std::process::exit(1);
    }
}
