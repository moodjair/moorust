//! `fbview`: show a PNG or JPEG on the console screen (the Linux framebuffer), until a key is
//! pressed. Used by `mc` (F3 on a picture) and from the shell.

use std::fs::{File, OpenOptions};

use moorust_picture::{decode, fit, Picture};
pub use moorust_picture::is_image;
use std::io;
use std::os::fd::AsRawFd;

const FB: &str = "/dev/fb0";
const FBIOGET_VSCREENINFO: u64 = 0x4600;
const FBIOGET_FSCREENINFO: u64 = 0x4602;
const KDGETMODE: u64 = 0x4B3B;
const KDSETMODE: u64 = 0x4B3A;
const KD_TEXT: usize = 0;
const KD_GRAPHICS: usize = 1;

struct Screen {
    width: usize,
    height: usize,
    bits: usize,
    line: usize,
    shifts: [(u32, u32); 3],
    map: *mut u8,
    size: usize,
}

impl Drop for Screen {
    fn drop(&mut self) {
        // SAFETY: the mapping made in `open_screen`, released once.
        unsafe { libc::munmap(self.map.cast(), self.size) };
    }
}

fn word(b: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn open_screen(file: &File) -> Result<Screen, String> {
    let (mut var, mut fix) = ([0u8; 160], [0u8; 80]);
    // SAFETY: the buffers are at least as large as the kernel's structures.
    unsafe {
        if libc::ioctl(file.as_raw_fd(), FBIOGET_VSCREENINFO as _, var.as_mut_ptr()) != 0
            || libc::ioctl(file.as_raw_fd(), FBIOGET_FSCREENINFO as _, fix.as_mut_ptr()) != 0
        {
            return Err(format!("{}: {}", FB, io::Error::last_os_error()));
        }
    }
    let (width, height, bits) = (word(&var, 0) as usize, word(&var, 4) as usize, word(&var, 24) as usize);
    let line = word(&fix, 48) as usize;
    if !(bits == 16 || bits == 24 || bits == 32) || width == 0 || line == 0 {
        return Err(format!("a {}-bit screen is not supported", bits));
    }
    // (offset, length) of red, green, blue.
    let shifts = [32, 44, 56].map(|at| (word(&var, at), word(&var, at + 4)));
    let size = line * height;
    // SAFETY: maps the device for writing; failure is checked.
    let map = unsafe { libc::mmap(std::ptr::null_mut(), size, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, file.as_raw_fd(), 0) };
    if map == libc::MAP_FAILED {
        return Err(format!("{}: {}", FB, io::Error::last_os_error()));
    }
    Ok(Screen { width, height, bits, line, shifts, map: map.cast(), size })
}

fn draw(screen: &Screen, picture: &Picture) {
    // SAFETY: every write below stays inside the `size` bytes that were mapped.
    unsafe {
        std::ptr::write_bytes(screen.map, 0, screen.size);
        let (left, top) = ((screen.width - picture.width) / 2, (screen.height - picture.height) / 2);
        let bytes = screen.bits / 8;
        for y in 0..picture.height {
            let row = screen.map.add((top + y) * screen.line + left * bytes);
            for x in 0..picture.width {
                let p = &picture.rgb[(y * picture.width + x) * 3..][..3];
                let mut value = 0u32;
                for (c, (offset, length)) in screen.shifts.iter().enumerate() {
                    value |= ((p[c] as u32) >> 8u32.saturating_sub(*length)) << offset;
                }
                let at = row.add(x * bytes);
                match bytes {
                    4 => (at as *mut u32).write_unaligned(value),
                    3 => std::ptr::copy_nonoverlapping(value.to_le_bytes().as_ptr(), at, 3),
                    _ => (at as *mut u16).write_unaligned(value as u16),
                }
            }
        }
    }
}

fn set_mode(mode: usize) {
    // SAFETY: a plain integer argument on the controlling terminal.
    unsafe { libc::ioctl(0, KDSETMODE as _, mode) };
}

/// Show the picture and wait for a key. The terminal must be raw (mc and `fbview` make it so).
pub fn show(path: &str) -> Result<(), String> {
    let picture = decode(path)?;
    // Only the real console has a screen of its own; over SSH there is nothing to show on.
    let mut mode = 0i32;
    // SAFETY: KDGETMODE writes one int.
    if unsafe { libc::ioctl(0, KDGETMODE as _, &mut mode) } != 0 {
        return Err("pictures can only be shown on the console (not over SSH)".into());
    }
    let file = OpenOptions::new().read(true).write(true).open(FB).map_err(|e| format!("{}: {} (no framebuffer)", FB, e))?;
    let screen = open_screen(&file)?;
    let fitted = fit(&picture, screen.width, screen.height);
    // Stop the console from drawing its cursor and text over the picture.
    set_mode(KD_GRAPHICS);
    draw(&screen, &fitted);
    let _ = crate::term::wait_key();
    set_mode(KD_TEXT);
    Ok(())
}

pub fn run(args: &[String]) -> Result<i32, String> {
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        return Err("usage: fbview PICTURE.png|PICTURE.jpg...   (console only; any key moves on)".into());
    }
    let _raw = crate::term::RawModeGuard::acquire().map_err(|e| e.to_string())?;
    for path in args {
        show(path).map_err(|e| format!("{}: {}", path, e))?;
    }
    crate::term::write_out("\x1b[0m\x1b[2J\x1b[H");
    Ok(0)
}
