//! The small part of the kernel's ALSA interface that is needed, with no C library.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

const READ_WRITE: u64 = 3;

const fn ioc(direction: u64, kind: u8, number: u8, size: usize) -> u64 {
    direction << 30 | (size as u64) << 16 | (kind as u64) << 8 | number as u64
}

fn ioctl<T>(file: &File, request: u64, value: &mut T) -> io::Result<()> {
    // SAFETY: every request is built with the size of the structure that is passed.
    if unsafe { libc::ioctl(file.as_raw_fd(), request as _, value as *mut T) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Id {
    number: u32,
    interface: i32,
    device: u32,
    subdevice: u32,
    name: [u8; 44],
    index: u32,
}

#[repr(C)]
struct List {
    offset: u32,
    space: u32,
    used: u32,
    count: u32,
    ids: *mut Id,
    reserved: [u8; 50],
}

#[repr(C)]
struct Info {
    id: Id,
    kind: i32,
    access: u32,
    count: u32,
    owner: i32,
    /// For integers: lowest, highest, step.
    range: [i64; 16],
    reserved: [u8; 64],
}

#[repr(C)]
struct Value {
    id: Id,
    indirect: u32,
    values: [i64; 128],
    reserved: [u8; 128],
}

const MIXER: i32 = 2;
const BOOLEAN: i32 = 1;
const INTEGER: i32 = 2;

pub struct Control {
    id: Id,
    pub name: String,
    pub switch: bool,
    pub low: i64,
    pub high: i64,
    pub count: usize,
}

pub struct Mixer {
    file: File,
    pub controls: Vec<Control>,
}

impl Mixer {
    pub fn open(card: u32) -> io::Result<Mixer> {
        let file = OpenOptions::new().read(true).write(true).open(format!("/dev/snd/controlC{}", card))?;
        // SAFETY: all fields are plain numbers.
        let mut list: List = unsafe { std::mem::zeroed() };
        let list_request = ioc(READ_WRITE, b'U', 0x10, size_of::<List>());
        ioctl(&file, list_request, &mut list)?;
        // SAFETY: plain numbers again.
        let mut ids = vec![unsafe { std::mem::zeroed::<Id>() }; list.count.min(512) as usize];
        (list.space, list.ids) = (ids.len() as u32, ids.as_mut_ptr());
        ioctl(&file, list_request, &mut list)?;
        ids.truncate(list.used as usize);
        let mut controls = Vec::new();
        for id in ids.into_iter().filter(|i| i.interface == MIXER) {
            // SAFETY: plain numbers.
            let mut info: Info = unsafe { std::mem::zeroed() };
            info.id = id;
            if ioctl(&file, ioc(READ_WRITE, b'U', 0x11, size_of::<Info>()), &mut info).is_err() {
                continue;
            }
            if info.kind != BOOLEAN && info.kind != INTEGER {
                continue;
            }
            let name = String::from_utf8_lossy(&id.name).trim_end_matches('\0').to_string();
            let switch = info.kind == BOOLEAN;
            controls.push(Control { id, name, switch, low: info.range[0], high: info.range[1], count: (info.count as usize).min(128) });
        }
        Ok(Mixer { file, controls })
    }

    pub fn read(&self, c: &Control) -> io::Result<i64> {
        // SAFETY: plain numbers.
        let mut value: Value = unsafe { std::mem::zeroed() };
        value.id = c.id;
        ioctl(&self.file, ioc(READ_WRITE, b'U', 0x12, size_of::<Value>()), &mut value)?;
        Ok(value.values[0])
    }

    pub fn write(&self, c: &Control, to: i64) -> io::Result<()> {
        // SAFETY: plain numbers.
        let mut value: Value = unsafe { std::mem::zeroed() };
        value.id = c.id;
        value.values[..c.count].fill(to);
        ioctl(&self.file, ioc(READ_WRITE, b'U', 0x13, size_of::<Value>()), &mut value)
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Interval {
    min: u32,
    max: u32,
    flags: u32,
}

#[repr(C)]
struct HwParams {
    flags: u32,
    masks: [[u32; 8]; 8],
    intervals: [Interval; 21],
    requested: u32,
    changed: u32,
    info: u32,
    msbits: u32,
    rate_num: u32,
    rate_den: u32,
    fifo: u64,
    reserved: [u8; 64],
}

#[repr(C)]
struct Transfer {
    result: i64,
    buffer: *const i16,
    frames: u64,
}

pub const RATE: u32 = 48000;

/// A device set to 48 kHz, 16 bit: for playing, always stereo.
pub struct Pcm(File);

fn parameters(file: &File, channels: u32, periods: Option<u32>) -> io::Result<()> {
    // SAFETY: plain numbers.
    let mut p: HwParams = unsafe { std::mem::zeroed() };
    p.masks = [[u32::MAX; 8]; 8];
    p.intervals = [Interval { min: 0, max: u32::MAX, flags: 0 }; 21];
    p.requested = u32::MAX;
    let mut mask = |which: usize, bit: u32| {
        p.masks[which] = [0; 8];
        p.masks[which][0] = 1 << bit;
    };
    mask(0, 3); // read/write, interleaved
    mask(1, 2); // signed 16 bit little endian
    // Counted from the first interval parameter: channels, rate, period size, periods.
    let mut exact = |which: usize, value: u32| p.intervals[which] = Interval { min: value, max: value, flags: 4 };
    exact(2, channels);
    exact(3, RATE);
    if let Some(count) = periods {
        exact(5, 1024);
        exact(7, count);
    }
    ioctl(file, ioc(READ_WRITE, b'A', 0x11, size_of::<HwParams>()), &mut p)
}

impl Pcm {
    pub fn open(path: &str) -> io::Result<Pcm> {
        let file = OpenOptions::new().write(true).open(path)?;
        parameters(&file, 2, Some(4)).or_else(|_| parameters(&file, 2, None))?;
        Ok(Pcm(file))
    }

    /// A capture device with so many channels, with room for a late reader.
    pub fn capture(path: &str, channels: u32) -> io::Result<Pcm> {
        // Not waiting for a device that is in use.
        let file = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path)?;
        // SAFETY: fcntl on a valid descriptor; from now on reads wait for samples.
        unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, libc::fcntl(file.as_raw_fd(), libc::F_GETFL) & !libc::O_NONBLOCK) };
        parameters(&file, channels, Some(8)).or_else(|_| parameters(&file, channels, None))?;
        Ok(Pcm(file))
    }

    /// Read interleaved frames of `channels` samples, waiting for them; the number of
    /// frames. Samples that were not fetched in time are lost, not an error.
    pub fn read(&self, samples: &mut [i16], channels: usize) -> io::Result<usize> {
        let mut t = Transfer { result: 0, buffer: samples.as_mut_ptr(), frames: (samples.len() / channels) as u64 };
        match ioctl(&self.0, ioc(2, b'A', 0x51, size_of::<Transfer>()), &mut t) {
            Ok(()) => Ok(t.result.max(0) as usize),
            Err(e) if e.raw_os_error() == Some(libc::EPIPE) => self.start().map(|()| 0),
            Err(e) => Err(e),
        }
    }

    fn command(&self, number: u8) -> io::Result<()> {
        // SAFETY: a request without argument.
        if unsafe { libc::ioctl(self.0.as_raw_fd(), ioc(0, b'A', number, 0) as _) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Get ready to take samples (again, after `stop`).
    pub fn start(&self) -> io::Result<()> {
        self.command(0x40)
    }

    /// Write interleaved stereo samples, waiting while the card's buffer is full.
    pub fn write(&self, samples: &[i16]) -> io::Result<()> {
        let mut done = 0;
        while done < samples.len() {
            let mut t = Transfer { result: 0, buffer: samples[done..].as_ptr(), frames: ((samples.len() - done) / 2) as u64 };
            match ioctl(&self.0, ioc(1, b'A', 0x50, size_of::<Transfer>()), &mut t) {
                Ok(()) if t.result > 0 => done += t.result as usize * 2,
                Ok(()) => return Ok(()),
                Err(e) if e.raw_os_error() == Some(libc::EPIPE) => self.command(0x40)?,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Stop at once, dropping what is still in the buffer (pause, seek, next file).
    pub fn stop(&self) -> io::Result<()> {
        self.command(0x43)
    }

    /// Wait until the buffer has played out.
    pub fn drain(&self) -> io::Result<()> {
        self.command(0x44)
    }

    /// Play interleaved stereo samples to the end.
    pub fn play(&self, samples: &[i16]) -> io::Result<()> {
        self.command(0x40)?; // prepare
        for chunk in samples.chunks(2048) {
            let mut done = 0;
            while done < chunk.len() {
                let mut t = Transfer { result: 0, buffer: chunk[done..].as_ptr(), frames: ((chunk.len() - done) / 2) as u64 };
                match ioctl(&self.0, ioc(1, b'A', 0x50, size_of::<Transfer>()), &mut t) {
                    Ok(()) if t.result > 0 => done += t.result as usize * 2,
                    Ok(()) => return Ok(()),
                    // The buffer ran empty: start again.
                    Err(e) if e.raw_os_error() == Some(libc::EPIPE) => self.command(0x40)?,
                    Err(e) => return Err(e),
                }
            }
        }
        self.command(0x44) // drain
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_the_kernel_expects() {
        assert_eq!(size_of::<Id>(), 64);
        assert_eq!(size_of::<List>(), 80);
        assert_eq!(size_of::<Info>(), 272);
        assert_eq!(size_of::<Value>(), 1224);
        assert_eq!(size_of::<HwParams>(), 608);
        assert_eq!(size_of::<Transfer>(), 24);
    }
}
