//! Raster formats for printers that take pictures of pages rather than documents:
//! PWG raster (`image/pwg-raster`, PWG 5102.4, required by IPP Everywhere) and Apple
//! raster (`image/urf`, AirPrint). Both store 8-bit grey or sRGB lines with the same
//! run-length compression; only the headers differ.

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Format {
    Pwg,
    Urf,
}

impl Format {
    pub fn mime(self) -> &'static str {
        match self {
            Format::Pwg => "image/pwg-raster",
            Format::Urf => "image/urf",
        }
    }
}

// The paper size and the resolution come from the printer: these bound what is drawn.
/// The most pixels on a page (A3 at 600 dpi is 70 million).
pub const MAX_PIXELS: u64 = 80_000_000;
/// The most pixels along one side (the renderer counts them in 16 bits).
const MAX_SIDE: u32 = 30_000;
pub const MIN_DPI: u32 = 72;
pub const MAX_DPI: u32 = 600;
/// Paper sides in points: a quarter inch to 2000 inches (rolls).
const POINTS: std::ops::RangeInclusive<f32> = 18.0..=144_000.0;

/// How the pages are to be printed.
#[derive(Clone, Debug, PartialEq)]
pub struct Setup {
    pub format: Format,
    pub dpi: u32,
    pub color: bool,
    pub duplex: bool,
    /// Paper size in points and its PWG name ("iso_a4_210x297mm").
    pub size: (f32, f32),
    pub media: String,
    pub pages: u32,
    /// How the printer wants the back of a sheet: "normal", "flipped", "rotated" or
    /// "manual-tumble" (`pwg-raster-document-sheet-back`, or DM1-4 in `urf-supported`).
    pub back: String,
}

impl Setup {
    pub fn width(&self) -> u32 {
        (self.size.0 / 72.0 * self.dpi as f32).round() as u32
    }
    pub fn height(&self) -> u32 {
        (self.size.1 / 72.0 * self.dpi as f32).round() as u32
    }
    pub fn bytes_per_pixel(&self) -> usize {
        if self.color { 3 } else { 1 }
    }
    /// The bytes of one page of pixels; None when there is none or more than can be drawn.
    pub fn page_bytes(&self) -> Option<usize> {
        let (w, h) = (self.width(), self.height());
        let pixels = (w as u64).checked_mul(h as u64)?;
        if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE || pixels > MAX_PIXELS {
            return None;
        }
        usize::try_from(pixels).ok()?.checked_mul(self.bytes_per_pixel())
    }

    /// Mirror the page across (x) and along (y) the paper: what the printer's duplex unit
    /// does to the back side, undone in advance. Long-edge duplex only.
    fn transform(&self, page: u32) -> (bool, bool) {
        let back = self.duplex && page % 2 == 1;
        match self.back.as_str() {
            "flipped" if back => (false, true),
            "rotated" if back => (true, true),
            _ => (false, false),
        }
    }
}

/// The file header, before the first page.
pub fn begin(setup: &Setup) -> Vec<u8> {
    match setup.format {
        Format::Pwg => b"RaS2".to_vec(),
        Format::Urf => [&b"UNIRAST\0"[..], &setup.pages.to_be_bytes()].concat(),
    }
}

fn put_u32(h: &mut [u8], at: usize, v: u32) {
    h[at..at + 4].copy_from_slice(&v.to_be_bytes());
}

fn put_str(h: &mut [u8], at: usize, s: &str) {
    let b = &s.as_bytes()[..s.len().min(63)];
    h[at..at + b.len()].copy_from_slice(b);
}

/// The 1796-byte PWG page header (the CUPS page header layout, PWG 5102.4 section 4.3).
pub fn pwg_header(setup: &Setup, page: u32) -> Vec<u8> {
    let mut h = vec![0u8; 1796];
    let (w, ht) = (setup.width(), setup.height());
    let bpp = setup.bytes_per_pixel() as u32;
    let (cross, feed) = setup.transform(page);
    put_str(&mut h, 0, "PwgRaster");
    put_u32(&mut h, 272, setup.duplex as u32);
    put_u32(&mut h, 276, setup.dpi);
    put_u32(&mut h, 280, setup.dpi);
    put_u32(&mut h, 340, 1);
    put_u32(&mut h, 352, setup.size.0.round() as u32);
    put_u32(&mut h, 356, setup.size.1.round() as u32);
    put_u32(&mut h, 372, w);
    put_u32(&mut h, 376, ht);
    put_u32(&mut h, 384, 8);
    put_u32(&mut h, 388, 8 * bpp);
    put_u32(&mut h, 392, w.saturating_mul(bpp));
    // sRGB is 19 and sGray 18 in the CUPS colour space numbers PWG raster uses.
    put_u32(&mut h, 400, if setup.color { 19 } else { 18 });
    put_u32(&mut h, 420, bpp);
    put_u32(&mut h, 452, setup.pages);
    put_u32(&mut h, 456, if cross { u32::MAX } else { 1 });
    put_u32(&mut h, 460, if feed { u32::MAX } else { 1 });
    put_u32(&mut h, 472, w);
    put_u32(&mut h, 476, ht);
    put_str(&mut h, 1732, &setup.media);
    h
}

/// The 32-byte Apple raster page header.
pub fn urf_header(setup: &Setup) -> Vec<u8> {
    let mut h = vec![0u8; 32];
    h[0] = 8 * setup.bytes_per_pixel() as u8;
    h[1] = if setup.color { 1 } else { 0 };
    // 1 one-sided, 3 two-sided long edge (2 would be short edge).
    h[2] = if setup.duplex { 3 } else { 1 };
    // Print quality "normal".
    h[3] = 4;
    put_u32(&mut h, 12, setup.width());
    put_u32(&mut h, 16, setup.height());
    put_u32(&mut h, 20, setup.dpi);
    h
}

/// One line, compressed: a count byte 0-127 repeats the next pixel 1-128 times; a count
/// byte 129-255 is followed by 257-count (2-128) different pixels as they are.
pub fn pack_line(line: &[u8], bpp: usize, out: &mut Vec<u8>) {
    let n = line.len() / bpp;
    let px = |i: usize| &line[i * bpp..(i + 1) * bpp];
    let mut i = 0;
    while i < n {
        let mut run = 1;
        while i + run < n && run < 128 && px(i + run) == px(i) {
            run += 1;
        }
        if run > 1 {
            out.push((run - 1) as u8);
            out.extend(px(i));
            i += run;
            continue;
        }
        let start = i;
        let mut count = 1;
        i += 1;
        while i < n && count < 128 && !(i + 1 < n && px(i) == px(i + 1)) {
            count += 1;
            i += 1;
        }
        if count == 1 {
            out.push(0);
        } else {
            out.push((257 - count) as u8);
        }
        out.extend(&line[start * bpp..(start + count) * bpp]);
    }
}

/// A page of pixels (`bytes_per_pixel` each, top line first) in the file: header, then
/// each line once with how many times it repeats (up to 256).
pub fn write_page(out: &mut Vec<u8>, setup: &Setup, page: u32, pixels: &[u8]) {
    let (w, h) = (setup.width() as usize, setup.height() as usize);
    let bpp = setup.bytes_per_pixel();
    assert_eq!(Some(pixels.len()), w.checked_mul(h).and_then(|n| n.checked_mul(bpp)), "page pixels do not match the page size");
    match setup.format {
        Format::Pwg => out.extend(pwg_header(setup, page)),
        Format::Urf => out.extend(urf_header(setup)),
    }
    let (cross, feed) = setup.transform(page);
    let stride = w * bpp;
    let line_at = |y: usize| {
        let y = if feed { h - 1 - y } else { y };
        &pixels[y * stride..(y + 1) * stride]
    };
    let mut mirrored = Vec::new();
    let mut y = 0;
    while y < h {
        let line = line_at(y);
        let mut repeat = 1;
        while y + repeat < h && repeat < 256 && line_at(y + repeat) == line {
            repeat += 1;
        }
        out.push((repeat - 1) as u8);
        if cross {
            mirrored.clear();
            for p in line.chunks_exact(bpp).rev() {
                mirrored.extend(p);
            }
            pack_line(&mirrored, bpp, out);
        } else {
            pack_line(line, bpp, out);
        }
        y += repeat;
    }
}

/// Read back a page's pixels (for tests, and to check what was made).
pub fn unpack_page(data: &[u8], w: usize, h: usize, bpp: usize) -> Result<(Vec<u8>, usize), String> {
    let size = w.checked_mul(h).and_then(|n| n.checked_mul(bpp)).ok_or("raster page too large")?;
    let mut out = Vec::with_capacity(size.min(data.len()));
    let mut at = 0;
    let mut next = || -> Result<u8, String> {
        let b = *data.get(at).ok_or("raster data cut short")?;
        at += 1;
        Ok(b)
    };
    let mut y = 0;
    while y < h {
        let repeat = next()? as usize + 1;
        let mut line = Vec::with_capacity(w * bpp);
        while line.len() < w * bpp {
            let count = next()?;
            if count < 128 {
                let mut p = Vec::new();
                for _ in 0..bpp {
                    p.push(next()?);
                }
                for _ in 0..=count {
                    line.extend(&p);
                }
            } else {
                for _ in 0..(257 - count as usize) * bpp {
                    line.push(next()?);
                }
            }
        }
        if line.len() != w * bpp {
            return Err("a line runs past the page width".into());
        }
        for _ in 0..repeat.min(h - y) {
            out.extend(&line);
        }
        y += repeat;
    }
    Ok((out, at))
}

/// Paper size in points from a PWG self-describing media name ("iso_a4_210x297mm",
/// "na_letter_8.5x11in"), or from a short name people type ("a4", "letter").
pub fn media_size(name: &str) -> Option<(f32, f32)> {
    let known = match name.to_ascii_lowercase().as_str() {
        "a4" => Some("iso_a4_210x297mm"),
        "a5" => Some("iso_a5_148x210mm"),
        "a3" => Some("iso_a3_297x420mm"),
        "letter" => Some("na_letter_8.5x11in"),
        "legal" => Some("na_legal_8.5x14in"),
        _ => None,
    };
    let name = known.unwrap_or(name);
    let dims = name.rsplit('_').next()?;
    let (unit, scale) = if let Some(d) = dims.strip_suffix("mm") { (d, 72.0 / 25.4) } else { (dims.strip_suffix("in")?, 72.0) };
    let (w, h) = unit.split_once('x')?;
    let (w, h): (f32, f32) = (w.parse().ok()?, h.parse().ok()?);
    let (w, h) = (w * scale, h * scale);
    (POINTS.contains(&w) && POINTS.contains(&h)).then_some((w, h))
}

/// The full PWG name for a short one ("a4" → "iso_a4_210x297mm").
pub fn media_name(name: &str) -> String {
    match name.to_ascii_lowercase().as_str() {
        "a4" => "iso_a4_210x297mm".into(),
        "a5" => "iso_a5_148x210mm".into(),
        "a3" => "iso_a3_297x420mm".into(),
        "letter" => "na_letter_8.5x11in".into(),
        "legal" => "na_legal_8.5x14in".into(),
        _ => name.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(format: Format, color: bool) -> Setup {
        Setup { format, dpi: 10, color, duplex: false, size: (72.0, 36.0), media: "custom_1x0.5in".into(), pages: 1, back: "normal".into() }
    }

    #[test]
    fn packbits_cases() {
        let mut out = Vec::new();
        // Three equal grey pixels, then 1 2 3 different, then one alone.
        pack_line(&[9, 9, 9, 1, 2, 3, 7, 7], 1, &mut out);
        assert_eq!(out, [2, 9, 254, 1, 2, 3, 1, 7]);
        out.clear();
        pack_line(&[5], 1, &mut out);
        assert_eq!(out, [0, 5]);
        // RGB pixels compare whole.
        out.clear();
        pack_line(&[1, 2, 3, 1, 2, 3, 1, 2, 4], 3, &mut out);
        assert_eq!(out, [1, 1, 2, 3, 0, 1, 2, 4]);
        // Long runs split at 128 and long literals at 128.
        out.clear();
        pack_line(&[0; 300], 1, &mut out);
        assert_eq!(out, [127, 0, 127, 0, 43, 0]);
        let ramp: Vec<u8> = (0..200).map(|i| i as u8).collect();
        out.clear();
        pack_line(&ramp, 1, &mut out);
        assert_eq!(out[0], 129);
        assert_eq!(out[129], 257u16.wrapping_sub(72) as u8);
        let (back, used) = unpack_page(&[[0u8].as_slice(), &out].concat(), 200, 1, 1).unwrap();
        assert_eq!((back, used), (ramp, out.len() + 1));
    }

    #[test]
    fn pwg_header_fields() {
        let mut s = setup(Format::Pwg, true);
        s.pages = 3;
        let h = pwg_header(&s, 0);
        assert_eq!(h.len(), 1796);
        assert_eq!(&h[..10], b"PwgRaster\0");
        let at = |o: usize| u32::from_be_bytes([h[o], h[o + 1], h[o + 2], h[o + 3]]);
        assert_eq!((at(276), at(280)), (10, 10));
        assert_eq!((at(352), at(356)), (72, 36));
        assert_eq!((at(372), at(376)), (10, 5));
        assert_eq!((at(384), at(388), at(392)), (8, 24, 30));
        assert_eq!((at(400), at(420), at(452)), (19, 3, 3));
        assert_eq!((at(456), at(460)), (1, 1));
        assert_eq!(&h[1732..1746], b"custom_1x0.5in");
        // The back of a sheet on a "rotated" printer is turned round.
        s.duplex = true;
        s.back = "rotated".into();
        let back = pwg_header(&s, 1);
        let at = |o: usize| u32::from_be_bytes([back[o], back[o + 1], back[o + 2], back[o + 3]]);
        assert_eq!((at(272), at(456), at(460)), (1, u32::MAX, u32::MAX));
    }

    #[test]
    fn pages_round_trip_with_line_repeats() {
        for format in [Format::Pwg, Format::Urf] {
            for color in [false, true] {
                let s = setup(format, color);
                let bpp = s.bytes_per_pixel();
                let (w, h) = (s.width() as usize, s.height() as usize);
                // White page with one dark line in the middle.
                let mut px = vec![255u8; w * h * bpp];
                for x in 0..w * bpp {
                    px[2 * w * bpp + x] = (x * 7 % 256) as u8;
                }
                let mut out = begin(&s);
                write_page(&mut out, &s, 0, &px);
                let header = match format {
                    Format::Pwg => {
                        assert_eq!(&out[..4], b"RaS2");
                        4 + 1796
                    }
                    Format::Urf => {
                        assert_eq!(&out[..12], b"UNIRAST\0\0\0\0\x01");
                        assert_eq!(out[12], 8 * bpp as u8);
                        12 + 32
                    }
                };
                let (back, used) = unpack_page(&out[header..], w, h, bpp).unwrap();
                assert_eq!(back, px);
                assert_eq!(header + used, out.len());
                // Two white lines are one entry with a repeat count of 1.
                assert_eq!(out[header], 1);
            }
        }
    }

    #[test]
    fn back_side_transforms() {
        let mut s = setup(Format::Pwg, false);
        (s.duplex, s.back, s.size) = (true, "rotated".into(), (7.2, 14.4));
        let (w, h) = (s.width() as usize, s.height() as usize);
        assert_eq!((w, h), (1, 2));
        let mut out = Vec::new();
        write_page(&mut out, &s, 1, &[10, 20]);
        let (back, _) = unpack_page(&out[1796..], w, h, 1).unwrap();
        assert_eq!(back, [20, 10]);
        // Front sides are left alone.
        out.clear();
        write_page(&mut out, &s, 0, &[10, 20]);
        assert_eq!(unpack_page(&out[1796..], w, h, 1).unwrap().0, [10, 20]);
    }

    #[test]
    fn page_sizes_are_bounded() {
        let mut s = setup(Format::Pwg, true);
        assert_eq!(s.page_bytes(), Some(10 * 5 * 3));
        (s.dpi, s.size) = (600, (842.0, 1191.0));
        assert!(s.page_bytes().is_some());
        for (dpi, size) in [(u32::MAX, (595.0, 842.0)), (600, (144_000.0, 144_000.0)), (0, (595.0, 842.0)), (600, (f32::INFINITY, 842.0)), (72, (40_000.0, 18.0))] {
            (s.dpi, s.size) = (dpi, size);
            assert_eq!(s.page_bytes(), None, "{} {:?}", dpi, size);
        }
    }

    #[test]
    fn media_names() {
        let (w, h) = media_size("iso_a4_210x297mm").unwrap();
        assert!((w - 595.28).abs() < 0.1 && (h - 841.89).abs() < 0.1);
        assert_eq!(media_size("na_letter_8.5x11in"), Some((612.0, 792.0)));
        assert_eq!(media_size("letter"), Some((612.0, 792.0)));
        assert_eq!(media_size("roll_max_36x1000in").map(|s| s.0), Some(2592.0));
        assert_eq!(media_size("nonsense"), None);
        for bad in ["x_infxinfin", "x_nanx1in", "x_1e30x1e30mm", "x_0x5in", "x_-1x5in", "x_0.001x5in", "x_99999999x5in"] {
            assert_eq!(media_size(bad), None, "{}", bad);
        }
        assert_eq!(media_name("A4"), "iso_a4_210x297mm");
    }
}
