//! The document viewer: PDF pages, drawn by hayro (pure Rust), with zoom and search.

use std::path::Path;

use hayro::hayro_interpret::font::GlyphRun;
use hayro::hayro_interpret::{
    interpret_page, BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps, InterpreterCache, InterpreterSettings, SoftMask,
};
use hayro::hayro_syntax::Pdf;
use hayro::kurbo::{Affine, BezPath, Rect as Area};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{render, PixmapSettings, RenderCache, RenderSettings};

use crate::app::{App, Press};
use crate::canvas::{glyph_w, Canvas, GLYPH_H};
use crate::ui::{self, Rect};

const BAR: i32 = 40;
/// Grey around the page.
const DESK: u32 = 0x262626;
/// Largest side of a drawn page, in pixels: memory stays bounded at any zoom.
const MOST: f32 = 5000.0;
const LABELS: [&str; 7] = ["<", ">", "-", "+", "Fit width", "Find", "Print"];

pub fn is_pdf(name: &str) -> bool {
    name.to_lowercase().ends_with(".pdf")
}

/// Collects the text of a page, in the order the page shows it.
#[derive(Default)]
struct Text(String);

impl<'a> Device<'a> for Text {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'a>>, _: BlendMode, _: bool, _: bool) {}
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, _: DrawProps<'a>, _: &DrawMode) {
        for g in run.glyphs() {
            match g.as_unicode() {
                Some(hayro::hayro_interpret::hayro_cmap::BfString::Char(ch)) => self.0.push(ch),
                Some(hayro::hayro_interpret::hayro_cmap::BfString::String(s)) => self.0.push_str(&s),
                None => {}
            }
        }
        self.0.push(' ');
    }
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

/// The text of one page, lower case, for searching.
fn page_text(pdf: &Pdf, page: usize) -> String {
    let Some(p) = pdf.pages().get(page) else { return String::new() };
    let (w, h) = p.render_dimensions();
    let cache = InterpreterCache::new();
    let mut ctx = Context::new(Affine::IDENTITY, Area::new(0.0, 0.0, w as f64, h as f64), &cache, p.xref(), InterpreterSettings::default());
    let mut text = Text::default();
    interpret_page(p, &mut ctx, &mut text);
    text.0.to_lowercase()
}

/// A page drawn at `scale` (pixels per point), as XRGB with its size.
fn draw_page(pdf: &Pdf, page: usize, scale: f32) -> Option<(Vec<u32>, i32, i32)> {
    let p = pdf.pages().get(page)?;
    let (w, h) = p.render_dimensions();
    let scale = scale.min(MOST / w.max(h).max(1.0)).max(0.05);
    let settings = PixmapSettings { x_scale: scale, y_scale: scale, bg_color: WHITE };
    let pixmap = render(p, &RenderCache::new(), &InterpreterSettings::default(), &RenderSettings::default(), &settings);
    let (pw, ph) = (pixmap.width() as i32, pixmap.height() as i32);
    // The background is white, so every pixel is opaque.
    let px = pixmap.data().iter().map(|c| (c.r as u32) << 16 | (c.g as u32) << 8 | c.b as u32).collect();
    Some((px, pw, ph))
}

pub struct PdfViewer {
    name: String,
    /// The file, for printing.
    path: String,
    pdf: Option<Pdf>,
    page: usize,
    count: usize,
    /// Percent of real size (72 points = 96 pixels at 100%); 0 fits the width.
    zoom: u32,
    scroll: i32,
    size: (i32, i32),
    /// The drawn page: which page and scale it is, then the pixels.
    shown: Option<((usize, u32), Vec<u32>, i32, i32)>,
    message: String,
    /// Typing a search; the last thing sought.
    finding: Option<String>,
    sought: String,
    texts: Vec<Option<String>>,
}

fn buttons() -> Vec<Rect> {
    ui::row(8, 7, &LABELS)
}

impl PdfViewer {
    pub fn new(path: Option<&str>) -> PdfViewer {
        let mut v = PdfViewer { name: String::new(), path: path.unwrap_or("").to_string(), pdf: None, page: 0, count: 0, zoom: 0, scroll: 0, size: (760, 640), shown: None, message: String::new(), finding: None, sought: String::new(), texts: Vec::new() };
        match path {
            Some(p) => v.open(Path::new(p)),
            None => v.message = "Open a PDF from the file explorer.".into(),
        }
        v
    }

    fn open(&mut self, path: &Path) {
        self.name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let data = match std::fs::read(path) {
            Ok(d) => d,
            Err(e) => return self.message = format!("{}: {}", path.display(), e),
        };
        match Pdf::new(data) {
            Ok(pdf) => {
                self.count = pdf.pages().len();
                self.texts = vec![None; self.count];
                self.pdf = Some(pdf);
                if self.count == 0 {
                    self.message = "this PDF has no pages".into();
                }
            }
            Err(e) => self.message = format!("not a PDF this viewer can read ({:?})", e),
        }
    }

    /// Pixels per point at the current zoom and window.
    fn scale(&self) -> f32 {
        let Some(p) = self.pdf.as_ref().and_then(|d| d.pages().get(self.page)) else { return 1.0 };
        if self.zoom == 0 {
            ((self.size.0 - 40) as f32 / p.render_dimensions().0.max(1.0)).max(0.1)
        } else {
            self.zoom as f32 / 100.0 * 96.0 / 72.0
        }
    }

    fn go(&mut self, page: usize) {
        if self.count > 0 {
            self.page = page.min(self.count - 1);
            self.scroll = 0;
        }
    }

    fn zoom_by(&mut self, up: bool) {
        let now = if self.zoom == 0 { (self.scale() * 72.0 / 96.0 * 100.0) as u32 } else { self.zoom };
        self.zoom = if up { (now * 5 / 4).clamp(20, 400) } else { (now * 4 / 5).clamp(20, 400) };
    }

    fn action(&mut self, i: usize) {
        match i {
            0 => self.go(self.page.saturating_sub(1)),
            1 => self.go(self.page + 1),
            2 => self.zoom_by(false),
            3 => self.zoom_by(true),
            4 => (self.zoom, self.scroll) = (0, 0),
            5 => self.finding = Some(String::new()),
            _ => self.print(),
        }
    }

    /// The next page from the current one (wrapping) whose text holds what was sought.
    fn find_next(&mut self, from_next: bool) {
        let wanted = self.sought.to_lowercase();
        if wanted.is_empty() || self.count == 0 {
            return;
        }
        let Some(pdf) = &self.pdf else { return };
        let start = if from_next { 1 } else { 0 };
        for k in start..self.count + start {
            let page = (self.page + k) % self.count;
            if self.texts[page].is_none() {
                self.texts[page] = Some(page_text(pdf, page));
            }
            if self.texts[page].as_ref().is_some_and(|t| t.contains(&wanted)) {
                self.message = format!("\"{}\" on page {}", self.sought, page + 1);
                if page != self.page {
                    self.go(page);
                }
                return;
            }
        }
        self.message = format!("\"{}\" is not in this document", self.sought);
    }

    fn print(&mut self) {
        if self.pdf.is_none() {
            self.message = "nothing to print".into();
        } else if let Err(e) = crate::printdlg::launch(&self.path, &self.name, false) {
            self.message = e;
        }
    }

    fn area_h(&self) -> i32 {
        self.size.1 - BAR
    }

    fn scroll_by(&mut self, by: i32) {
        let page_h = self.shown.as_ref().map_or(0, |s| s.3) + 40;
        let most = (page_h - self.area_h()).max(0);
        let to = self.scroll + by;
        // Past the end of a page comes the next one, and before the top the last one's end.
        if to > most && by > 0 && self.scroll >= most && self.page + 1 < self.count {
            self.go(self.page + 1);
        } else if to < 0 && by < 0 && self.scroll == 0 && self.page > 0 {
            self.go(self.page - 1);
            self.scroll = i32::MAX / 2;
        } else {
            self.scroll = to.clamp(0, most);
        }
    }
}

impl App for PdfViewer {
    fn size(&self) -> (i32, i32) {
        (760, 640)
    }

    fn resizable(&self) -> bool {
        true
    }

    fn resize(&mut self, w: i32, h: i32) {
        self.size = (w.max(400), h.max(240));
    }

    fn title(&self) -> String {
        if self.name.is_empty() {
            "Document viewer".into()
        } else {
            format!("{} - Document viewer", self.name)
        }
    }

    fn draw(&mut self, c: &mut Canvas) {
        c.fill(0, 0, c.w, c.h, DESK);
        let key = (self.page, (self.scale() * 1000.0) as u32);
        if self.pdf.is_some() && self.shown.as_ref().is_none_or(|s| s.0 != key) {
            let drawn = self.pdf.as_ref().and_then(|pdf| draw_page(pdf, self.page, self.scale()));
            self.shown = drawn.map(|(px, w, h)| (key, px, w, h));
        }
        if let Some((_, px, pw, ph)) = &self.shown {
            let (pw, ph) = (*pw, *ph);
            let most = (ph + 40 - self.area_h()).max(0);
            self.scroll = self.scroll.clamp(0, most);
            let x0 = if pw + 40 <= c.w { (c.w - pw) / 2 } else { 20 };
            let y0 = BAR + 20 - self.scroll;
            c.shadow(x0, y0, pw, ph, 10);
            c.blit(x0, y0, px, pw, ph);
        }
        c.fill(0, 0, c.w, BAR, ui::BAR);
        c.fill(0, BAR - 1, c.w, 1, ui::BORDER);
        let all = buttons();
        for (r, label) in all.iter().zip(LABELS) {
            let fit = label == "Fit width" && self.zoom == 0;
            ui::button(c, *r, label, if fit { ui::ACCENT } else { ui::BUTTON });
        }
        let x = all[6].x + all[6].w + 14;
        let zoom = if self.zoom == 0 { "fit".to_string() } else { format!("{}%", self.zoom) };
        let mut info = if self.count > 0 { format!("Page {} of {}   {}", self.page + 1, self.count, zoom) } else { String::new() };
        if let Some(f) = &self.finding {
            info = format!("Find: {}_", f);
        }
        c.text(x, (BAR - GLYPH_H) / 2, &ui::clip(&info, ((c.w - x - 8) / glyph_w()).max(0) as usize), ui::TEXT);
        if !self.message.is_empty() {
            let w = (self.message.chars().count() as i32 * glyph_w() + 24).min(c.w - 16);
            let r = Rect { x: (c.w - w) / 2, y: c.h - 40, w, h: 28 };
            c.round(r.x, r.y, r.w, r.h, 6, ui::BAR);
            c.text(r.x + 12, r.y + 6, &ui::clip(&self.message, ((w - 24) / glyph_w()).max(0) as usize), ui::NOTE);
        }
    }

    fn key(&mut self, p: Press) {
        let ctrl = p.mods & 4 != 0;
        if let Some(text) = &mut self.finding {
            match p.code {
                1 => self.finding = None,
                14 => drop(text.pop()),
                28 => {
                    self.sought = std::mem::take(text);
                    self.finding = None;
                    self.find_next(false);
                }
                _ => {
                    let typed = crate::keys::bytes_for(p.code, p.mods, p.locked, false);
                    if let Ok(t) = String::from_utf8(typed) {
                        text.extend(t.chars().filter(|c| !c.is_control()));
                    }
                }
            }
            return;
        }
        let step = self.area_h() - 60;
        match p.code {
            33 if ctrl => self.finding = Some(String::new()),
            25 if ctrl => self.print(),
            61 => self.find_next(true),
            104 => self.scroll_by(-step),
            109 | 57 => self.scroll_by(step),
            103 => self.scroll_by(-60),
            108 => self.scroll_by(60),
            105 => self.go(self.page.saturating_sub(1)),
            106 => self.go(self.page + 1),
            102 => self.go(0),
            107 => self.go(self.count.saturating_sub(1)),
            12 | 74 => self.zoom_by(false),
            13 | 78 => self.zoom_by(true),
            11 => self.zoom = 0,
            1 => self.message.clear(),
            _ => {}
        }
    }

    fn click(&mut self, x: i32, y: i32, _: bool) {
        if let Some(i) = buttons().iter().position(|r| r.has(x, y)) {
            self.action(i);
        }
    }

    fn modifiers(&mut self, _: u32) {}

    fn scroll(&mut self, steps: i32) {
        self.scroll_by(steps * 60);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one page PDF with "Hello MooRust" in Helvetica, offsets computed.
    pub fn tiny_pdf() -> Vec<u8> {
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_string(),
            {
                let body = "BT /F1 24 Tf 30 100 Td (Hello MooRust) Tj ET";
                format!("<< /Length {} >>\nstream\n{}\nendstream", body.len(), body)
            },
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        ];
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, o) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend(format!("{} 0 obj\n{}\nendobj\n", i + 1, o).bytes());
        }
        let xref = out.len();
        out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).bytes());
        for o in offsets {
            out.extend(format!("{:010} 00000 n \n", o).bytes());
        }
        out.extend(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n", objects.len() + 1, xref).bytes());
        out
    }

    #[test]
    fn opens_draws_and_finds() {
        let pdf = Pdf::new(tiny_pdf()).unwrap();
        assert_eq!(pdf.pages().len(), 1);
        let (px, w, h) = draw_page(&pdf, 0, 1.0).unwrap();
        assert_eq!((w, h), (300, 200));
        // White paper with some dark text on it.
        assert_eq!(px[0], 0xffffff);
        assert!(px.iter().any(|&p| p & 0xff < 100), "no text drawn");
        assert!(page_text(&pdf, 0).contains("hello moorust"), "{:?}", page_text(&pdf, 0));
    }
}
