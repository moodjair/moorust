//! `fbview`: show a PNG or JPEG on the console screen (the Linux framebuffer), until a key is
//! pressed. Used by `mc` (F3 on a picture) and from the shell.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;

const FB: &str = "/dev/fb0";
const FBIOGET_VSCREENINFO: u64 = 0x4600;
const FBIOGET_FSCREENINFO: u64 = 0x4602;
const KDGETMODE: u64 = 0x4B3B;
const KDSETMODE: u64 = 0x4B3A;
const KD_TEXT: usize = 0;
const KD_GRAPHICS: usize = 1;

pub fn is_image(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [".png", ".jpg", ".jpeg"].iter().any(|e| lower.ends_with(e))
}

/// Pixels as 8-bit RGB.
pub struct Picture {
    pub width: usize,
    pub height: usize,
    pub rgb: Vec<u8>,
}

pub fn decode(path: &str) -> Result<Picture, String> {
    let mut bytes = Vec::new();
    File::open(path).and_then(|mut f| f.read_to_end(&mut bytes)).map_err(|e| e.to_string())?;
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        let mut decoder = png::Decoder::new(&bytes[..]);
        decoder.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
        let mut buffer = vec![0u8; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buffer).map_err(|e| e.to_string())?;
        let (width, height) = (info.width as usize, info.height as usize);
        let data = &buffer[..info.buffer_size()];
        let rgb: Vec<u8> = match info.color_type {
            png::ColorType::Rgb => data.to_vec(),
            // Transparent areas are shown over black.
            png::ColorType::Rgba => data
                .chunks_exact(4)
                .flat_map(|p| [0, 1, 2].map(|i| (p[i] as u32 * p[3] as u32 / 255) as u8))
                .collect(),
            png::ColorType::Grayscale => data.iter().flat_map(|&g| [g, g, g]).collect(),
            png::ColorType::GrayscaleAlpha => data
                .chunks_exact(2)
                .flat_map(|p| {
                    let g = (p[0] as u32 * p[1] as u32 / 255) as u8;
                    [g, g, g]
                })
                .collect(),
            png::ColorType::Indexed => return Err("a palette picture that was not expanded".into()),
        };
        return Ok(Picture { width, height, rgb });
    }
    if bytes.starts_with(&[0xff, 0xd8]) {
        let mut decoder = zune_jpeg::JpegDecoder::new(&bytes[..]);
        let rgb = decoder.decode().map_err(|e| format!("{:?}", e))?;
        let info = decoder.info().ok_or("no picture size")?;
        let (width, height) = (info.width as usize, info.height as usize);
        if rgb.len() != width * height * 3 {
            return Err("an unsupported kind of JPEG".into());
        }
        return Ok(Picture { width, height, rgb });
    }
    Err("not a PNG or JPEG picture".into())
}

/// The picture fitted into `width` x `height` (never enlarged beyond 4x), bilinear.
pub fn fit(p: &Picture, width: usize, height: usize) -> Picture {
    let scale = (width as f64 / p.width as f64).min(height as f64 / p.height as f64).min(4.0);
    let (w, h) = (((p.width as f64 * scale) as usize).max(1), ((p.height as f64 * scale) as usize).max(1));
    let mut rgb = vec![0u8; w * h * 3];
    for y in 0..h {
        let fy = ((y as f64 + 0.5) / scale - 0.5).clamp(0.0, (p.height - 1) as f64);
        let (y0, wy) = (fy as usize, fy.fract());
        let y1 = (y0 + 1).min(p.height - 1);
        for x in 0..w {
            let fx = ((x as f64 + 0.5) / scale - 0.5).clamp(0.0, (p.width - 1) as f64);
            let (x0, wx) = (fx as usize, fx.fract());
            let x1 = (x0 + 1).min(p.width - 1);
            for c in 0..3 {
                let at = |xx: usize, yy: usize| p.rgb[(yy * p.width + xx) * 3 + c] as f64;
                let top = at(x0, y0) * (1.0 - wx) + at(x1, y0) * wx;
                let bottom = at(x0, y1) * (1.0 - wx) + at(x1, y1) * wx;
                rgb[(y * w + x) * 3 + c] = (top * (1.0 - wy) + bottom * wy).round() as u8;
            }
        }
    }
    Picture { width: w, height: h, rgb }
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaling_keeps_the_shape() {
        let p = Picture { width: 4, height: 2, rgb: vec![255; 4 * 2 * 3] };
        let f = fit(&p, 8, 8);
        assert_eq!((f.width, f.height), (8, 4));
        assert!(f.rgb.iter().all(|&b| b == 255));
        let small = fit(&p, 2, 2);
        assert_eq!((small.width, small.height), (2, 1));
    }

    #[test]
    fn names() {
        assert!(is_image("/a/B.PNG") && is_image("x.jpeg") && !is_image("x.txt"));
    }

    #[test]
    fn decodes_a_png() {
        let mut bytes = Vec::new();
        {
            let mut e = png::Encoder::new(&mut bytes, 2, 1);
            e.set_color(png::ColorType::Rgb);
            e.set_depth(png::BitDepth::Eight);
            let mut w = e.write_header().unwrap();
            w.write_image_data(&[255, 0, 0, 0, 255, 0]).unwrap();
        }
        let path = std::env::temp_dir().join(format!("fbview-test-{}.png", std::process::id()));
        std::fs::write(&path, &bytes).unwrap();
        let p = decode(path.to_str().unwrap()).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!((p.width, p.height), (2, 1));
        assert_eq!(p.rgb, vec![255, 0, 0, 0, 255, 0]);
    }
}
