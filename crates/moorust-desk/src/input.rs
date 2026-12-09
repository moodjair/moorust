//! Keyboards, mice and tablets, read straight from /dev/input/event*.

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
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
}

/// Add the devices that are not open yet: drivers can take a while, and things get plugged in.
pub fn scan(found: &mut Vec<Device>) {
    for n in 0..32 {
        if found.iter().any(|d| d.number == n) {
            continue;
        }
        let Ok(file) = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(format!("/dev/input/event{}", n)) else {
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
        found.push(Device { number: n, file, abs });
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

    fn translate(&self, kind: u16, code: u16, value: i32, out: &mut Vec<Event>) {
        match kind {
            // 0x110.. are mouse buttons, 0x14a is a touch.
            EV_KEY if (0x110..0x120).contains(&code) => out.push(Event::Button { code: code as u32, down: value != 0 }),
            EV_KEY if code == 0x14a => out.push(Event::Button { code: 0x110, down: value != 0 }),
            EV_KEY if code < 0x100 => out.push(Event::Key { code: code as u32, down: value != 0, repeat: value == 2 }),
            EV_REL if code == 0 => out.push(Event::Move { dx: value, dy: 0 }),
            EV_REL if code == 1 => out.push(Event::Move { dx: 0, dy: value }),
            EV_REL if code == 8 => out.push(Event::Wheel(-value)),
            EV_ABS if code < 2 => {
                let (min, max) = self.abs[code as usize];
                if max > min {
                    let f = Some((value - min) as f64 / (max - min) as f64);
                    out.push(if code == 0 { Event::Place { x: f, y: None } } else { Event::Place { x: None, y: f } });
                }
            }
            EV_SYN => {}
            _ => {}
        }
    }
}
