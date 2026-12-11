//! `sound`: the volume, and playing WAV files.

use moorust_sound::{controls, enable_mic, play, record, set, volume, wav, RATE};

const USAGE: &str = "usage:
  sound volume            show it
  sound volume N|+N|-N    set it, in percent
  sound mute | unmute
  sound controls          every switch and level of the sound card
  sound mic               turn the microphone input on
  sound play FILE.wav
  sound record FILE.wav [SECONDS]
                          from the headset's microphone, else the card's (5 s)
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
            let (level, muted) = volume()?;
            println!("{}%{}", level, if muted { " muted" } else { "" });
            Ok(())
        }
        ["volume", value] => {
            let number: i64 = value.parse().map_err(|_| USAGE)?;
            let level = if value.starts_with(['+', '-']) { volume()?.0.saturating_add(number) } else { number };
            set(Some(level.clamp(0, 100)), Some(true))
        }
        ["mute"] => set(None, Some(false)),
        ["unmute"] => set(None, Some(true)),
        ["controls"] => {
            controls().iter().for_each(|line| println!("{}", line));
            Ok(())
        }
        ["mic"] => enable_mic(),
        ["play", file] => play(&wav::load(file)?),
        ["record", file, rest @ ..] if rest.len() <= 1 => {
            let seconds: u32 = rest.first().map_or(Ok(5), |s| s.parse()).map_err(|_| USAGE)?;
            // The card's input may be shut; without the right to change it, as it is.
            let _ = enable_mic();
            wav::save(file, &record(seconds.clamp(1, 600))?)
        }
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
