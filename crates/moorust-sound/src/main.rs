//! `sound`: the volume, and playing WAV files.

use moorust_sound::{mixers, percent, play, set, wav, RATE};

const USAGE: &str = "usage:
  sound volume            show it
  sound volume N|+N|-N    set it, in percent
  sound mute | unmute
  sound play FILE.wav
  sound test              a short tone";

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
