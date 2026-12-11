//! Where a program's samples go: the sound card, or the Bluetooth earbuds while they are
//! connected. A playing program moves over when they come, and back when they go.

use std::io;
use std::os::unix::net::UnixStream;

use crate::alsa::Pcm;
use crate::bluetooth;

/// Frames written to the card between two looks for earbuds (half a second).
const LOOK_EVERY: usize = 24000;

enum Way {
    /// Stopped.
    None,
    Card(Pcm),
    Bluetooth(UnixStream),
}

pub struct Output {
    way: Way,
    since_look: usize,
}

/// The earbuds if they are there, else the card, ready to take samples.
fn open_way() -> Result<Way, String> {
    if bluetooth::routed() {
        if let Some(s) = bluetooth::open(bluetooth::SOCKET) {
            return Ok(Way::Bluetooth(s));
        }
    }
    crate::card().map(Way::Card)
}

impl Output {
    /// 48 kHz, 16 bit, stereo.
    pub fn open() -> Result<Output, String> {
        Ok(Output { way: open_way()?, since_look: 0 })
    }

    fn begin(&mut self) -> io::Result<()> {
        if let Way::None = self.way {
            self.way = open_way().map_err(io::Error::other)?;
        }
        match &self.way {
            Way::Card(p) => p.start(),
            _ => Ok(()),
        }
    }

    /// Get ready to take samples (again, after `stop`).
    pub fn start(&mut self) -> io::Result<()> {
        // Stopped while the card was open, the earbuds may have come since.
        if matches!(self.way, Way::Card(_)) && bluetooth::routed() {
            self.way = Way::None;
        }
        self.begin()
    }

    /// Write interleaved stereo samples, waiting while there is no room.
    pub fn write(&mut self, samples: &[i16]) -> io::Result<()> {
        if let Way::Card(_) = self.way {
            self.since_look += samples.len() / 2;
            if self.since_look >= LOOK_EVERY {
                self.since_look = 0;
                if let Some(s) = bluetooth::routed().then(|| bluetooth::open(bluetooth::SOCKET)).flatten() {
                    self.way = Way::Bluetooth(s);
                }
            }
        }
        match &mut self.way {
            Way::Card(p) => p.write(samples),
            Way::Bluetooth(s) => {
                if bluetooth::write(s, samples).is_ok() {
                    return Ok(());
                }
                // The earbuds are gone: on with the speakers.
                self.way = Way::None;
                self.begin()?;
                self.write(samples)
            }
            Way::None => {
                self.begin()?;
                self.write(samples)
            }
        }
    }

    /// Stop at once, dropping what has not been heard (pause, seek, next file).
    pub fn stop(&mut self) {
        match &self.way {
            Way::Card(p) => {
                let _ = p.stop();
            }
            // Closing drops what the daemon has not sent yet.
            _ => self.way = Way::None,
        }
    }

    /// Wait until everything has been heard.
    pub fn drain(self) {
        match self.way {
            Way::Card(p) => {
                let _ = p.drain();
            }
            Way::Bluetooth(s) => bluetooth::drain(s),
            Way::None => {}
        }
    }
}
