//! PNG and JPEG pictures, for `fbview` on the console and the desktop's image viewer.

use std::fs::File;
use std::io::Read;

/// An RGB picture as a PNG file.
pub fn encode_png(out: impl std::io::Write, width: u32, height: u32, rgb: &[u8]) -> Result<(), String> {
    let mut encoder = png::Encoder::new(out, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header().and_then(|mut w| w.write_image_data(rgb)).map_err(|e| e.to_string())
}

/// Nothing larger is decoded (in pixels), so that a small file cannot eat the memory.
const MAX_PIXELS: usize = 40_000_000;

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
    decode_bytes(&bytes)
}

/// The same, from the file's bytes already read (printing has them in memory).
pub fn decode_bytes(bytes: &[u8]) -> Result<Picture, String> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        let mut decoder = png::Decoder::new(bytes);
        decoder.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
        if reader.info().width as usize * reader.info().height as usize > MAX_PIXELS {
            return Err("the picture is too large".into());
        }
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
        let mut decoder = zune_jpeg::JpegDecoder::new(bytes);
        decoder.decode_headers().map_err(|e| format!("{:?}", e))?;
        if decoder.info().is_some_and(|i| i.width as usize * i.height as usize > MAX_PIXELS) {
            return Err("the picture is too large".into());
        }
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
