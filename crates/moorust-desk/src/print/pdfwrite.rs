//! A very small PDF writer: plain text set in Courier, and the test page. The fonts are
//! two of the 14 standard PDF fonts, which every PDF reader and printer carries, so
//! nothing has to be embedded and the files stay a few kilobytes.

/// Margins and type sizes, in points (1/72 inch).
const MARGIN: f32 = 36.0;
const SIZE: f32 = 10.0;
const LEADING: f32 = 11.5;
/// Courier is monospaced: every character is 0.6 em wide.
const ADVANCE: f32 = SIZE * 0.6;
const HEADER: f32 = 8.0;

/// The page objects' content streams joined into a whole PDF file of `size` points.
pub fn document(pages: &[String], size: (f32, f32)) -> Vec<u8> {
    let mut objects: Vec<String> = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        format!("<< /Type /Pages /Kids [{}] /Count {} >>", (0..pages.len()).map(|i| format!("{} 0 R", 5 + 2 * i)).collect::<Vec<_>>().join(" "), pages.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Courier /Encoding /WinAnsiEncoding >>".into(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".into(),
    ];
    for (i, content) in pages.iter().enumerate() {
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {} {}] /Contents {} 0 R /Resources << /Font << /F1 3 0 R /F2 4 0 R >> >> >>",
            num(size.0),
            num(size.1),
            6 + 2 * i
        ));
        objects.push(format!("<< /Length {} >>\nstream\n{}\nendstream", content.len(), content));
    }
    // A binary comment on the second line tells transfer programs this is not text.
    let mut out = b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n".to_vec();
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

fn num(v: f32) -> String {
    let s = format!("{:.2}", v);
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// The byte of the standard fonts' WinAnsi encoding for a character, or `?`.
fn win_ansi(c: char) -> u8 {
    match c as u32 {
        0x20..=0x7e | 0xa0..=0xff => c as u32 as u8,
        _ => match c {
            '€' => 0x80,
            '‚' => 0x82,
            'ƒ' => 0x83,
            '„' => 0x84,
            '…' => 0x85,
            '†' => 0x86,
            '‡' => 0x87,
            'ˆ' => 0x88,
            '‰' => 0x89,
            'Š' => 0x8a,
            '‹' => 0x8b,
            'Œ' => 0x8c,
            'Ž' => 0x8e,
            '‘' => 0x91,
            '’' => 0x92,
            '“' => 0x93,
            '”' => 0x94,
            '•' => 0x95,
            '–' => 0x96,
            '—' => 0x97,
            '˜' => 0x98,
            '™' => 0x99,
            'š' => 0x9a,
            '›' => 0x9b,
            'œ' => 0x9c,
            'ž' => 0x9e,
            'Ÿ' => 0x9f,
            _ => b'?',
        },
    }
}

/// A PDF string literal: brackets and backslashes escaped, other bytes as octal.
pub fn literal(text: &str) -> String {
    let mut out = String::from("(");
    for c in text.chars() {
        match win_ansi(c) {
            b @ (b'(' | b')' | b'\\') => {
                out.push('\\');
                out.push(b as char);
            }
            b @ 0x20..=0x7e => out.push(b as char),
            b => out.push_str(&format!("\\{:03o}", b)),
        }
    }
    out.push(')');
    out
}

/// Lines as they go on paper: tabs to the next multiple of 8, long lines wrapped, and a
/// form feed starting a new page (as `None`).
fn layout(text: &str, columns: usize) -> Vec<Option<String>> {
    let mut out = Vec::new();
    let text = text.strip_suffix('\n').unwrap_or(text);
    for raw in text.split('\n') {
        let mut pieces = raw.split('\x0c').peekable();
        while let Some(piece) = pieces.next() {
            let mut line = String::new();
            let mut width = 0;
            for c in piece.chars() {
                match c {
                    '\r' => {}
                    '\t' => {
                        let to = (width / 8 + 1) * 8;
                        while width < to {
                            if width == columns {
                                out.push(Some(std::mem::take(&mut line)));
                                width = 0;
                                break;
                            }
                            line.push(' ');
                            width += 1;
                        }
                    }
                    c if c.is_control() => {}
                    c => {
                        if width == columns {
                            out.push(Some(std::mem::take(&mut line)));
                            width = 0;
                        }
                        line.push(c);
                        width += 1;
                    }
                }
            }
            if !(line.is_empty() && pieces.peek().is_some() && width == 0 && piece.is_empty()) {
                out.push(Some(line));
            }
            if pieces.peek().is_some() {
                out.push(None);
            }
        }
    }
    out
}

/// Plain text as a PDF of pages of `size` points, with `title` and page numbers on top.
pub fn text(title: &str, body: &str, size: (f32, f32)) -> Vec<u8> {
    let (w, h) = size;
    let columns = (((w - 2.0 * MARGIN) / ADVANCE).floor() as usize).max(10);
    let rows = (((h - 2.0 * MARGIN - 18.0) / LEADING).floor() as usize).max(5);
    // Split into pages first, to number them "1 of N".
    let mut pages: Vec<Vec<String>> = vec![Vec::new()];
    for line in layout(body, columns) {
        match line {
            None => pages.push(Vec::new()),
            Some(l) => {
                if pages.last().is_some_and(|p| p.len() == rows) {
                    pages.push(Vec::new());
                }
                pages.last_mut().unwrap().push(l);
            }
        }
    }
    let count = pages.len();
    let streams: Vec<String> = pages
        .iter()
        .enumerate()
        .map(|(i, lines)| {
            let mut s = format!("BT /F2 {} Tf {} {} Td {} Tj ET\n", HEADER, MARGIN, num(h - MARGIN + 6.0), literal(&format!("{}    page {} of {}", title, i + 1, count)));
            s += &format!("BT /F1 {} Tf {} TL {} {} Td\n", SIZE, LEADING, MARGIN, num(h - MARGIN - 18.0));
            for (k, l) in lines.iter().enumerate() {
                if k > 0 {
                    s += "T* ";
                }
                s += &literal(l);
                s += " Tj\n";
            }
            s + "ET"
        })
        .collect();
    document(&streams, size)
}

/// One page to check a printer: what it is, and colour and grey bars.
pub fn test_page(lines: &[String], size: (f32, f32)) -> Vec<u8> {
    let (w, h) = size;
    let mut s = format!("BT /F2 24 Tf {} {} Td {} Tj ET\n", MARGIN, num(h - MARGIN - 24.0), literal("MooRust test page"));
    s += &format!("BT /F1 {} Tf {} TL {} {} Td\n", SIZE, LEADING + 2.0, MARGIN, num(h - MARGIN - 60.0));
    for (k, l) in lines.iter().enumerate() {
        if k > 0 {
            s += "T* ";
        }
        s += &literal(l);
        s += " Tj\n";
    }
    s += "ET\n";
    // Colour bars: cyan, magenta, yellow, black, red, green, blue.
    let colours = [(0.0, 1.0, 1.0), (1.0, 0.0, 1.0), (1.0, 1.0, 0.0), (0.0, 0.0, 0.0), (1.0, 0.0, 0.0), (0.0, 0.6, 0.0), (0.0, 0.0, 1.0)];
    let bar = (w - 2.0 * MARGIN) / colours.len() as f32;
    let top = h / 2.0 - 40.0;
    for (i, (r, g, b)) in colours.iter().enumerate() {
        s += &format!("{} {} {} rg {} {} {} 60 re f\n", r, g, b, num(MARGIN + i as f32 * bar), num(top), num(bar - 4.0));
    }
    // A grey ramp in ten steps.
    let step = (w - 2.0 * MARGIN) / 10.0;
    for i in 0..10 {
        let grey = i as f32 / 9.0;
        s += &format!("{} g {} {} {} 30 re f\n", num(grey), num(MARGIN + i as f32 * step), num(top - 50.0), num(step));
    }
    // A frame half an inch inside the paper edge: if part of it is missing, the printer
    // cuts off more than that.
    s += &format!("0 g 0.5 w {} {} {} {} re S\n", MARGIN, MARGIN, num(w - 2.0 * MARGIN), num(h - 2.0 * MARGIN));
    document(&[s], size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hayro::hayro_interpret::font::GlyphRun;
    use hayro::hayro_interpret::{interpret_page, BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps, InterpreterCache, InterpreterSettings, SoftMask};
    use hayro::hayro_syntax::Pdf;
    use hayro::kurbo::{Affine, BezPath, Rect};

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
            self.0.push('\n');
        }
        fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
        fn pop_clip(&mut self) {}
        fn pop_transparency_group(&mut self) {}
    }

    pub fn page_text(pdf: &Pdf, page: usize) -> String {
        let p = &pdf.pages()[page];
        let (w, h) = p.render_dimensions();
        let cache = InterpreterCache::new();
        let mut ctx = Context::new(Affine::IDENTITY, Rect::new(0.0, 0.0, w as f64, h as f64), &cache, p.xref(), InterpreterSettings::default());
        let mut text = Text::default();
        interpret_page(p, &mut ctx, &mut text);
        text.0
    }

    /// Every cross-reference entry points at the start of its object.
    fn check_xref(bytes: &[u8]) {
        // Bytes, not text: the binary comment on line two would shift offsets in a lossy decode.
        let at = |i: usize| String::from_utf8_lossy(&bytes[i..]).into_owned();
        let tail = at(bytes.len().saturating_sub(64));
        let start: usize = tail.rsplit("startxref\n").next().unwrap().lines().next().unwrap().parse().unwrap();
        let table = at(start);
        assert!(table.starts_with("xref\n0 "));
        let count: usize = table[7..].lines().next().unwrap().split(' ').next().unwrap().parse().unwrap();
        for (i, line) in table.lines().skip(3).take(count - 1).enumerate() {
            let offset: usize = line[..10].parse().unwrap();
            assert!(bytes[offset..].starts_with(format!("{} 0 obj\n", i + 1).as_bytes()), "object {}", i + 1);
        }
        assert!(bytes.ends_with(b"%%EOF\n"));
    }

    #[test]
    fn text_becomes_pages_that_hayro_reads() {
        let mut body = String::from("Hello (MooRust) \\ printing\ttab\ncafé — “quotes” 漢\n");
        for i in 0..100 {
            body += &format!("line {}\n", i);
        }
        body += "\x0cafter a form feed\n";
        body += &"x".repeat(200);
        let a4 = (595.28, 841.89);
        let bytes = text("notes.txt", &body, a4);
        check_xref(&bytes);
        let pdf = Pdf::new(bytes).unwrap();
        // 102 lines fill a page and a half; the form feed starts a third page.
        assert_eq!(pdf.pages().len(), 3);
        assert_eq!(pdf.pages()[0].render_dimensions(), (595.28, 841.89));
        let first = page_text(&pdf, 0);
        assert!(first.contains("notes.txt    page 1 of 3"), "{}", first);
        assert!(first.contains("Hello (MooRust) \\ printing      tab"), "{}", first);
        assert!(first.contains("café — “quotes” ?"), "{}", first);
        let third = page_text(&pdf, 2);
        assert!(third.contains("after a form feed"));
        // 200 x's wrap at the width of the page: 87 columns on A4.
        assert!(third.contains(&format!("\n{}\n", "x".repeat(87))), "{}", third);
        // Drawn, the page has dark text on white.
        let page = &pdf.pages()[0];
        let settings = hayro::PixmapSettings { x_scale: 1.0, y_scale: 1.0, bg_color: hayro::vello_cpu::color::palette::css::WHITE };
        let pixmap = hayro::render(page, &hayro::RenderCache::new(), &InterpreterSettings::default(), &hayro::RenderSettings::default(), &settings);
        assert!(pixmap.data().iter().any(|c| c.r < 80));
    }

    #[test]
    fn layout_rules() {
        assert_eq!(layout("a\tb", 80), [Some(format!("a{}b", " ".repeat(7)))]);
        assert_eq!(layout("abcdef", 4), [Some("abcd".into()), Some("ef".into())]);
        assert_eq!(layout("a\x0cb\n", 80), [Some("a".into()), None, Some("b".into())]);
        assert_eq!(layout("", 80), [Some(String::new())]);
        assert_eq!(literal("a(b)\\é"), "(a\\(b\\)\\\\\\351)");
    }

    #[test]
    fn test_page_is_one_page() {
        let bytes = test_page(&["Printer: lab".into()], (612.0, 792.0));
        check_xref(&bytes);
        let pdf = Pdf::new(bytes).unwrap();
        assert_eq!(pdf.pages().len(), 1);
        assert!(page_text(&pdf, 0).contains("MooRust test page"));
    }
}
