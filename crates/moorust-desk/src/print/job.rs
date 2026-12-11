//! From a file to what the printer takes: PDF and pictures as they are when the printer
//! reads them, plain text set as a PDF, and otherwise pages drawn here (with hayro, the
//! same PDF renderer as the document viewer) and sent as PWG or Apple raster.

use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::Pdf;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{render, PixmapSettings, RenderCache, RenderSettings};
use moorust_picture::Picture;

use super::client::{self, Info, JobOptions};
use super::pdfwrite;
use super::raster::{self, Format, Setup};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Pdf,
    Jpeg,
    Png,
    PostScript,
    PwgRaster,
    Urf,
    Text,
}

impl Kind {
    pub fn mime(self) -> &'static str {
        match self {
            Kind::Pdf => "application/pdf",
            Kind::Jpeg => "image/jpeg",
            Kind::Png => "image/png",
            Kind::PostScript => "application/postscript",
            Kind::PwgRaster => "image/pwg-raster",
            Kind::Urf => "image/urf",
            Kind::Text => "text/plain",
        }
    }
}

/// What a file is, by its first bytes (names lie).
pub fn detect(data: &[u8]) -> Result<Kind, String> {
    let kind = if data.starts_with(b"%PDF") {
        Kind::Pdf
    } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
        Kind::Jpeg
    } else if data.starts_with(&[0x89, b'P', b'N', b'G']) {
        Kind::Png
    } else if data.starts_with(b"%!") {
        Kind::PostScript
    } else if data.starts_with(b"RaS2") {
        Kind::PwgRaster
    } else if data.starts_with(b"UNIRAST") {
        Kind::Urf
    } else if !data.contains(&0) && std::str::from_utf8(data).is_ok() {
        Kind::Text
    } else {
        return Err("not a file that can be printed (PDF, JPEG, PNG or plain text)".into());
    };
    Ok(kind)
}

/// What the person chose.
#[derive(Clone, Debug, PartialEq)]
pub struct Choices {
    pub copies: u32,
    pub duplex: bool,
    /// None: the printer's default.
    pub color: Option<bool>,
    /// Page ranges, first page 1; empty means all.
    pub pages: Vec<(u32, u32)>,
    /// Paper by name ("a4", "letter", or a PWG name); None: the printer's default.
    pub media: Option<String>,
}

impl Default for Choices {
    fn default() -> Choices {
        Choices { copies: 1, duplex: false, color: None, pages: Vec::new(), media: None }
    }
}

/// "1-3,5,8-" as ranges; "8-" runs to the end.
pub fn parse_pages(text: &str) -> Result<Vec<(u32, u32)>, String> {
    let text = text.trim();
    if text.is_empty() || text.eq_ignore_ascii_case("all") {
        return Ok(Vec::new());
    }
    let bad = || format!("pages: write them like 1-3,5 (not '{}')", text);
    let mut out: Vec<(u32, u32)> = Vec::new();
    for part in text.split(',') {
        let part = part.trim();
        let (a, b) = match part.split_once('-') {
            Some((a, "")) => (a.trim().parse().map_err(|_| bad())?, i32::MAX as u32),
            Some((a, b)) => (a.trim().parse().map_err(|_| bad())?, b.trim().parse().map_err(|_| bad())?),
            None => {
                let n = part.parse().map_err(|_| bad())?;
                (n, n)
            }
        };
        if a == 0 || b < a {
            return Err(bad());
        }
        out.push((a, b));
    }
    out.sort();
    // IPP wants them in order and not overlapping.
    let mut merged: Vec<(u32, u32)> = Vec::new();
    for (a, b) in out {
        match merged.last_mut() {
            Some(last) if a <= last.1.saturating_add(1) => last.1 = last.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    Ok(merged)
}

fn wanted(pages: &[(u32, u32)], page: u32) -> bool {
    pages.is_empty() || pages.iter().any(|&(a, b)| page >= a && page <= b)
}

/// The document ready to send.
#[derive(Debug)]
pub struct Prepared {
    pub format: String,
    pub data: Vec<u8>,
    pub options: JobOptions,
    /// How many times to send it, for printers that make no copies themselves.
    pub repeat: u32,
    /// Things the person should know (an option the printer lacks, a conversion).
    pub notes: Vec<String>,
}

/// The paper to use: chosen, else the printer's default, else A4.
fn paper(info: &Info, c: &Choices) -> (String, (f32, f32)) {
    let name = c.media.as_deref().map(raster::media_name).or_else(|| info.media_default()).unwrap_or_else(|| "iso_a4_210x297mm".into());
    let size = raster::media_size(&name).unwrap_or((595.28, 841.89));
    (name, size)
}

const TOO_LARGE: &str = "the paper the printer asks for is too large to draw (choose another with --media)";

/// Lower the resolution until a page of `setup` can be drawn.
fn bounded(mut setup: Setup) -> Result<Setup, String> {
    while setup.page_bytes().is_none() && setup.dpi > raster::MIN_DPI {
        setup.dpi = (setup.dpi * 3 / 4).max(raster::MIN_DPI);
    }
    setup.page_bytes().map(|_| setup).ok_or_else(|| TOO_LARGE.into())
}

/// How to draw pages for this printer, if it takes any raster format.
fn raster_setup(info: &Info, c: &Choices, color: bool) -> Result<Setup, String> {
    let (media, size) = paper(info, c);
    let pick_dpi = |list: Vec<u32>| if list.contains(&300) { 300 } else { list.iter().copied().filter(|&d| d >= 150).min().or(list.first().copied()).unwrap_or(300).clamp(raster::MIN_DPI, raster::MAX_DPI) };
    if info.accepts("image/pwg-raster") {
        let types = info.list("pwg-raster-document-type-supported");
        let dpis: Vec<u32> = info.0.get("pwg-raster-document-resolution-supported").map(|a| a.values.iter().filter_map(|v| if let super::ipp::Value::Resolution(x, _, 3) = v { u32::try_from(*x).ok() } else { None }).collect()).unwrap_or_default();
        let has = |t: &str| types.iter().any(|x| x == t);
        let color = (color && has("srgb_8")) || !has("sgray_8");
        let back = info.0.text("pwg-raster-document-sheet-back").unwrap_or("normal").to_string();
        return bounded(Setup { format: Format::Pwg, dpi: pick_dpi(dpis), color, duplex: c.duplex, size, media, pages: 0, back });
    }
    if info.accepts("image/urf") {
        let urf = info.list("urf-supported");
        let has = |t: &str| urf.iter().any(|x| x.eq_ignore_ascii_case(t));
        let dpis: Vec<u32> = urf.iter().filter_map(|v| v.strip_prefix("RS")).flat_map(|v| v.split('-').filter_map(|d| d.parse().ok()).collect::<Vec<u32>>()).collect();
        let color = (color && has("SRGB24")) || !has("W8");
        let back = match urf.iter().find(|v| v.starts_with("DM")).map(String::as_str) {
            Some("DM2") => "flipped",
            Some("DM3") => "rotated",
            Some("DM4") => "manual-tumble",
            _ => "normal",
        };
        return bounded(Setup { format: Format::Urf, dpi: pick_dpi(dpis), color, duplex: c.duplex, size, media, pages: 0, back: back.into() });
    }
    Err(format!("the printer takes none of the formats this computer can make (PDF, PWG raster, Apple raster); it takes: {}", info.formats().join(", ")))
}

/// Paste `src` (w x h, RGB) into the middle of a white page and convert it for `setup`.
fn compose(setup: &Setup, bytes: usize, src: &[u8], w: usize, h: usize) -> Vec<u8> {
    let (pw, ph) = (setup.width() as usize, setup.height() as usize);
    let bpp = setup.bytes_per_pixel();
    let mut page = vec![255u8; bytes];
    let (x0, y0) = (pw.saturating_sub(w) / 2, ph.saturating_sub(h) / 2);
    for y in 0..h.min(ph) {
        for x in 0..w.min(pw) {
            let s = &src[(y * w + x) * 3..(y * w + x) * 3 + 3];
            let d = ((y0 + y) * pw + x0 + x) * bpp;
            if bpp == 3 {
                page[d..d + 3].copy_from_slice(s);
            } else {
                page[d] = ((s[0] as u32 * 299 + s[1] as u32 * 587 + s[2] as u32 * 114) / 1000) as u8;
            }
        }
    }
    page
}

/// Turn a picture a quarter turn anticlockwise (landscape onto portrait paper).
fn rotate(src: &[u8], w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![0u8; w * h * 3];
    for y in 0..h {
        for x in 0..w {
            let (nx, ny) = (y, w - 1 - x);
            let d = (ny * h + nx) * 3;
            out[d..d + 3].copy_from_slice(&src[(y * w + x) * 3..(y * w + x) * 3 + 3]);
        }
    }
    out
}

/// The chosen pages of a PDF, drawn for `setup` and encoded.
pub fn raster_pdf(data: Vec<u8>, pages: &[(u32, u32)], setup: &mut Setup) -> Result<Vec<u8>, String> {
    let pdf = Pdf::new(data).map_err(|e| format!("cannot read the PDF ({:?})", e))?;
    let chosen: Vec<usize> = (0..pdf.pages().len()).filter(|&i| wanted(pages, i as u32 + 1)).collect();
    if chosen.is_empty() {
        return Err(format!("the document has {} pages: none of those chosen", pdf.pages().len()));
    }
    setup.pages = chosen.len() as u32;
    let bytes = setup.page_bytes().ok_or(TOO_LARGE)?;
    let (pw, ph) = (setup.width() as f32, setup.height() as f32);
    let mut out = raster::begin(setup);
    for (n, &i) in chosen.iter().enumerate() {
        let page = &pdf.pages()[i];
        let (w, h) = page.render_dimensions();
        // A landscape page on portrait paper is turned, then fitted.
        let turn = (w > h) != (pw > ph);
        let (bw, bh) = if turn { (ph, pw) } else { (pw, ph) };
        let scale = (bw / w.max(1.0)).min(bh / h.max(1.0));
        let settings = PixmapSettings { x_scale: scale, y_scale: scale, bg_color: WHITE };
        let pixmap = render(page, &RenderCache::new(), &InterpreterSettings::default(), &RenderSettings::default(), &settings);
        let (rw, rh) = (pixmap.width() as usize, pixmap.height() as usize);
        let mut rgb: Vec<u8> = pixmap.data().iter().flat_map(|c| [c.r, c.g, c.b]).collect();
        let (mut iw, mut ih) = (rw, rh);
        if turn {
            rgb = rotate(&rgb, rw, rh);
            (iw, ih) = (rh, rw);
        }
        raster::write_page(&mut out, setup, n as u32, &compose(setup, bytes, &rgb, iw, ih));
    }
    Ok(out)
}

/// A picture on one page: turned to match the paper, fitted inside a quarter inch margin.
pub fn raster_picture(p: &Picture, setup: &mut Setup) -> Result<Vec<u8>, String> {
    setup.pages = 1;
    let bytes = setup.page_bytes().ok_or(TOO_LARGE)?;
    let (pw, ph) = (setup.width() as usize, setup.height() as usize);
    let turned;
    let p = if (p.width > p.height) != (pw > ph) {
        turned = Picture { width: p.height, height: p.width, rgb: rotate(&p.rgb, p.width, p.height) };
        &turned
    } else {
        p
    };
    let margin = setup.dpi as usize / 4;
    let fitted = moorust_picture::fit(p, pw.saturating_sub(2 * margin).max(1), ph.saturating_sub(2 * margin).max(1));
    let mut out = raster::begin(setup);
    raster::write_page(&mut out, setup, 0, &compose(setup, bytes, &fitted.rgb, fitted.width, fitted.height));
    Ok(out)
}

/// Choose the format and options for this printer, converting the document if needed.
pub fn prepare(data: Vec<u8>, title: &str, info: &Info, c: &Choices) -> Result<Prepared, String> {
    let mut kind = detect(&data)?;
    let mut data = data;
    let mut notes = Vec::new();
    if !info.accepting() {
        return Err("the printer is not accepting jobs right now".into());
    }
    let color = c.color.unwrap_or_else(|| info.0.text("print-color-mode-default").map_or(info.color(), |m| m != "monochrome")) && info.color();
    if c.color == Some(true) && !info.color() {
        notes.push("this printer prints in black and white only".into());
    }
    let mut options = JobOptions::default();
    if c.duplex {
        if info.duplex() {
            options.sides = Some("two-sided-long-edge".into());
        } else {
            notes.push("this printer cannot print on both sides: printing one-sided".into());
        }
    }
    let mode = if color { "color" } else { "monochrome" };
    if c.color.is_some() && info.has("print-color-mode-supported", mode) {
        options.color_mode = Some(mode.into());
    }
    if let Some(m) = &c.media {
        let name = raster::media_name(m);
        if info.has("media-supported", &name) {
            options.media = Some(name);
        } else {
            notes.push(format!("the printer does not list paper {}: using its default", name));
        }
    }
    let mut repeat = 1;
    if c.copies > 1 {
        if info.max_copies() >= c.copies as i32 {
            options.copies = Some(c.copies as i32);
        } else {
            repeat = c.copies;
        }
    }
    if kind == Kind::Text {
        let text = String::from_utf8(data).unwrap_or_default();
        data = pdfwrite::text(title, &text, paper(info, c).1);
        kind = Kind::Pdf;
    }
    let format = match kind {
        Kind::Pdf if info.accepts("application/pdf") && (c.pages.is_empty() || info.page_ranges()) => {
            options.page_ranges = c.pages.iter().map(|&(a, b)| (a as i32, b.min(i32::MAX as u32) as i32)).collect();
            "application/pdf".to_string()
        }
        Kind::Pdf => {
            let mut setup = raster_setup(info, c, color)?;
            data = raster_pdf(data, &c.pages, &mut setup)?;
            options.sides = options.sides.filter(|_| setup.duplex);
            setup.format.mime().to_string()
        }
        Kind::Jpeg | Kind::Png if info.accepts(kind.mime()) => kind.mime().to_string(),
        Kind::Jpeg | Kind::Png => {
            let picture = moorust_picture::decode_bytes(&data)?;
            let mut setup = raster_setup(info, c, color)?;
            data = raster_picture(&picture, &mut setup)?;
            setup.format.mime().to_string()
        }
        other if info.accepts(other.mime()) => other.mime().to_string(),
        other => return Err(format!("the printer does not accept {} (it takes: {})", other.mime(), info.formats().join(", "))),
    };
    if !c.pages.is_empty() && matches!(kind, Kind::Jpeg | Kind::Png | Kind::PostScript | Kind::PwgRaster | Kind::Urf) {
        notes.push("pages apply to documents only: printing it all".into());
    }
    Ok(Prepared { format, data, options, repeat, notes })
}

/// Everything about one print: ask the printer what it takes, convert, send.
/// Returns the job numbers and the notes.
pub fn submit(uri: &str, user: &str, title: &str, data: Vec<u8>, c: &Choices) -> Result<(Vec<i32>, Vec<String>), String> {
    let info = client::printer_info(uri, user)?;
    let p = prepare(data, title, &info, c)?;
    let mut jobs = Vec::new();
    for _ in 0..p.repeat {
        jobs.push(client::print_job(uri, user, title, &p.format, &p.data, &p.options)?);
    }
    Ok((jobs, p.notes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_ranges() {
        assert_eq!(parse_pages("").unwrap(), []);
        assert_eq!(parse_pages("all").unwrap(), []);
        assert_eq!(parse_pages("5, 1-3,2-4").unwrap(), [(1, 5)]);
        assert_eq!(parse_pages("1-2,4").unwrap(), [(1, 2), (4, 4)]);
        assert_eq!(parse_pages("7-").unwrap(), [(7, i32::MAX as u32)]);
        for bad in ["0", "3-1", "a", "1-x"] {
            assert!(parse_pages(bad).is_err(), "{}", bad);
        }
        assert!(wanted(&[(2, 3)], 3) && !wanted(&[(2, 3)], 4) && wanted(&[], 9));
    }

    /// A printer that takes PWG raster only, with this paper and resolution.
    fn odd_printer(media: &str, dpi: i32) -> Info {
        use super::super::ipp::{self, Attribute, Message, Value};
        let mut m = Message { version: (2, 0), code: 0, request_id: 1, groups: Vec::new(), data: Vec::new() };
        m.add(ipp::PRINTER, Attribute::new("document-format-supported", Value::mime("image/pwg-raster")));
        m.add(ipp::PRINTER, Attribute::new("media-default", Value::keyword(media)));
        m.add(ipp::PRINTER, Attribute::new("pwg-raster-document-resolution-supported", Value::Resolution(dpi, dpi, 3)));
        m.add(ipp::PRINTER, Attribute::new("pwg-raster-document-type-supported", Value::keyword("srgb_8")));
        Info(m)
    }

    #[test]
    fn the_printers_paper_and_resolution_are_bounded() {
        let c = Choices::default();
        for dpi in [i32::MIN, -1, 0, 1, 100_000, i32::MAX] {
            let s = raster_setup(&odd_printer("iso_a4_210x297mm", dpi), &c, true).unwrap();
            assert!((raster::MIN_DPI..=raster::MAX_DPI).contains(&s.dpi) && s.page_bytes().is_some(), "{}", dpi);
        }
        // Nonsense sizes fall back to A4; very large ones lose resolution, or are refused.
        let s = raster_setup(&odd_printer("x_infxinfin", 300), &c, true).unwrap();
        assert!((s.size.0 - 595.28).abs() < 0.1);
        let s = raster_setup(&odd_printer("x_33x47in", 600), &c, true).unwrap();
        assert!(s.dpi < 600 && s.page_bytes().is_some(), "{}", s.dpi);
        assert!(raster_setup(&odd_printer("x_2000x2000in", 600), &c, true).unwrap_err().contains("too large"));
    }

    #[test]
    fn kinds() {
        assert_eq!(detect(b"%PDF-1.7").unwrap(), Kind::Pdf);
        assert_eq!(detect(b"hello\n").unwrap(), Kind::Text);
        assert_eq!(detect(&[0xff, 0xd8, 0xff, 0xe0]).unwrap(), Kind::Jpeg);
        assert!(detect(&[0, 1, 2]).is_err());
    }

    #[test]
    fn rotation_is_a_quarter_turn() {
        // 2 x 1: red, blue -> 1 x 2: blue on top, red below (anticlockwise).
        let r = rotate(&[255, 0, 0, 0, 0, 255], 2, 1);
        assert_eq!(r, [0, 0, 255, 255, 0, 0]);
    }
}
