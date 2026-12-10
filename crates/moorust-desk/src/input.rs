//! Keyboards, mice and tablets, read straight from /dev/input/event*.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const EV_LED: u16 = 0x11;
const EVIOCGRAB: u64 = 0x4004_4590;
/// EVIOCGABS(axis): struct input_absinfo, six ints.
const EVIOCGABS: u64 = 0x8018_4540;

#[derive(Debug)]
pub enum Event {
    Key { code: u32, down: bool, repeat: bool },
    Button { code: u32, down: bool },
    Move { dx: i32, dy: i32 },
    /// Absolute position, as fractions of the screen.
    Place { x: Option<f64>, y: Option<f64> },
    Wheel(i32),
}

pub struct Device {
    number: u32,
    pub file: File,
    abs: [(i32, i32); 2],
    /// What arrived since the last report end (EV_SYN): a touch screen sends "touched"
    /// before the place, so buttons wait for the place of the same report.
    place: (Option<f64>, Option<f64>),
    buttons: Vec<Event>,
}

/// Add the devices that are not open yet: drivers can take a while, and things get plugged in.
pub fn scan(found: &mut Vec<Device>) {
    for n in 0..32 {
        if found.iter().any(|d| d.number == n) {
            continue;
        }
        // Writable too, for the keyboard lights; read-only if that is refused.
        let path = format!("/dev/input/event{}", n);
        let open = |write: bool| OpenOptions::new().read(true).write(write).custom_flags(libc::O_NONBLOCK).open(&path);
        let Ok(file) = open(true).or_else(|_| open(false)) else {
            continue;
        };
        let mut abs = [(0, 0); 2];
        for (axis, range) in abs.iter_mut().enumerate() {
            let mut info = [0i32; 6];
            // SAFETY: the kernel writes six ints.
            if unsafe { libc::ioctl(file.as_raw_fd(), (EVIOCGABS + axis as u64) as _, info.as_mut_ptr()) } == 0 {
                *range = (info[1], info[2]);
            }
        }
        // Keep the text console from receiving what is typed on the desktop.
        // SAFETY: a plain integer argument.
        unsafe { libc::ioctl(file.as_raw_fd(), EVIOCGRAB as _, 1) };
        found.push(Device { number: n, file, abs, place: (None, None), buttons: Vec::new() });
    }
}

impl Device {
    pub fn read(&mut self, out: &mut Vec<Event>) {
        const SIZE: usize = std::mem::size_of::<libc::input_event>();
        let mut buf = [0u8; SIZE * 32];
        while let Ok(n) = self.file.read(&mut buf) {
            if n < SIZE {
                break;
            }
            for raw in buf[..n].chunks_exact(SIZE) {
                // SAFETY: the kernel returns whole input_event records.
                let e: libc::input_event = unsafe { std::ptr::read_unaligned(raw.as_ptr().cast()) };
                self.translate(e.type_, e.code, e.value, out);
            }
        }
    }

    fn translate(&mut self, kind: u16, code: u16, value: i32, out: &mut Vec<Event>) {
        match kind {
            // 0x110.. are mouse buttons, 0x14a is a touch.
            EV_KEY if (0x110..0x120).contains(&code) => self.buttons.push(Event::Button { code: code as u32, down: value != 0 }),
            EV_KEY if code == 0x14a => self.buttons.push(Event::Button { code: 0x110, down: value != 0 }),
            EV_KEY if code < 0x100 => out.push(Event::Key { code: code as u32, down: value != 0, repeat: value == 2 }),
            EV_REL if code == 0 => out.push(Event::Move { dx: value, dy: 0 }),
            EV_REL if code == 1 => out.push(Event::Move { dx: 0, dy: value }),
            EV_REL if code == 8 => out.push(Event::Wheel(-value)),
            EV_ABS if code < 2 => {
                let (min, max) = self.abs[code as usize];
                if max > min {
                    let f = Some((value - min) as f64 / (max - min) as f64);
                    if code == 0 {
                        self.place.0 = f;
                    } else {
                        self.place.1 = f;
                    }
                }
            }
            // The report is complete: first where, then what was pressed there.
            EV_SYN if code == 0 => {
                if self.place != (None, None) {
                    let (x, y) = std::mem::take(&mut self.place);
                    out.push(Event::Place { x, y });
                }
                out.append(&mut self.buttons);
            }
            _ => {}
        }
    }

    /// Num Lock (bit 16 of the modifier state) and Caps Lock (bit 2) on the keyboard's lights.
    pub fn show_locks(&mut self, locked: u32) {
        let mut bytes = Vec::new();
        for (led, on) in [(0u16, locked & 16 != 0), (1, locked & 2 != 0)] {
            let e = libc::input_event { time: libc::timeval { tv_sec: 0, tv_usec: 0 }, type_: EV_LED, code: led, value: on as i32 };
            // SAFETY: input_event is plain data.
            bytes.extend_from_slice(unsafe { std::slice::from_raw_parts((&e as *const libc::input_event).cast::<u8>(), std::mem::size_of::<libc::input_event>()) });
        }
        let syn = libc::input_event { time: libc::timeval { tv_sec: 0, tv_usec: 0 }, type_: EV_SYN, code: 0, value: 0 };
        // SAFETY: as above.
        bytes.extend_from_slice(unsafe { std::slice::from_raw_parts((&syn as *const libc::input_event).cast::<u8>(), std::mem::size_of::<libc::input_event>()) });
        let _ = self.file.write_all(&bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_touch_lands_where_it_is_reported() {
        let file = File::open("/dev/null").unwrap();
        let mut d = Device { number: 0, file, abs: [(0, 1000); 2], place: (None, None), buttons: Vec::new() };
        let mut out = Vec::new();
        // A touch screen: "touched" first, then the place, then the end of the report.
        for (kind, code, value) in [(EV_KEY, 0x14a, 1), (EV_ABS, 0, 900), (EV_ABS, 1, 500), (EV_SYN, 0, 0)] {
            d.translate(kind, code, value, &mut out);
        }
        assert_eq!(out.len(), 2, "{:?}", out);
        assert!(matches!(out[0], Event::Place { x: Some(x), y: Some(y) } if x == 0.9 && y == 0.5), "{:?}", out);
        assert!(matches!(out[1], Event::Button { code: 0x110, down: true }), "{:?}", out);
    }
}
