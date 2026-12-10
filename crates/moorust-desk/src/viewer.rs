//! The image viewer: PNG and JPEG, and the other pictures of the same folder.

use std::path::{Path, PathBuf};

use moorust_picture::{decode, fit, is_image, Picture};

use crate::app::{App, Press};
use crate::canvas::{glyph_w, Canvas};
use crate::dialog::{Dialog, Outcome};
use crate::keys::bytes_for;
use crate::ui::{self, Rect};

const BAR: i32 = 36;

pub struct Viewer {
    files: Vec<PathBuf>,
    at: usize,
    picture: Option<Picture>,
    /// The picture scaled for the window, with the size it was made for.
    shown: Option<(Picture, (i32, i32, u32))>,
    /// Percent of real size; 0 fits the window.
    zoom: u32,
    size: (i32, i32),
    pan: (i32, i32),
    grab: Option<(i32, i32)>,
    message: String,
    dialog: Option<Dialog>,
}

/// The pictures next to `path` (or in it, if it is a folder), by name.
fn around(path: &Path) -> (Vec<PathBuf>, usize) {
    let (folder, wanted) = if path.is_dir() { (path.to_path_buf(), None) } else { (path.parent().unwrap_or(Path::new("/")).to_path_buf(), Some(path.to_path_buf())) };
    let mut files: Vec<PathBuf> = std::fs::read_dir(&folder)
        .map(|l| l.flatten().map(|e| e.path()).filter(|p| p.is_file() && is_image(&p.to_string_lossy())).collect())
        .unwrap_or_default();
    files.sort();
    let at = wanted.and_then(|w| files.iter().position(|f| f.file_name() == w.file_name())).unwrap_or(0);
    (files, at)
}

const BUTTONS: [&str; 8] = ["<", ">", "Fit", "100%", "-", "+", "Open", "Print"];

fn buttons() -> Vec<Rect> {
    ui::row(8, 6, &BUTTONS)
}

impl Viewer {
    pub fn new(path: Option<&str>) -> Viewer {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
        let (files, at) = around(Path::new(path.unwrap_or(&home)));
        let mut v = Viewer { files, at, picture: None, shown: None, zoom: 0, size: (720, 500), pan: (0, 0), grab: None, message: String::new(), dialog: None };
        v.load();
        v
    }

    fn load(&mut self) {
        (self.picture, self.shown, self.pan, self.zoom) = (None, None, (0, 0), 0);
        let Some(path) = self.files.get(self.at) else {
            self.message = "no pictures here (PNG or JPEG)".into();
            return;
        };
        match decode(&path.to_string_lossy()) {
            Ok(p) => (self.message, self.picture) = (format!("{} x {}", p.width, p.height), Some(p)),
            Err(e) => self.message = e,
        }
    }

    fn finished(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Stay => {}
            Outcome::Cancel => self.dialog = None,
            Outcome::Pick(path) => {
                let size = self.size;
                *self = Viewer::new(Some(&path.to_string_lossy()));
                self.size = size;
            }
        }
    }

    fn step(&mut self, by: isize) {
        if !self.files.is_empty() {
            self.at = (self.at as isize + by).rem_euclid(self.files.len() as isize) as usize;
            self.load();
        }
    }

    fn action(&mut self, i: usize) {
        let now = if self.zoom == 0 { 100 } else { self.zoom };
        match i {
            0 => self.step(-1),
            1 => self.step(1),
            2 => (self.zoom, self.pan) = (0, (0, 0)),
            3 => (self.zoom, self.pan) = (100, (0, 0)),
            4 => self.zoom = (now * 4 / 5).max(10),
            5 => self.zoom = (now * 5 / 4).min(400),
            7 => match self.files.get(self.at) {
                Some(path) if self.picture.is_some() => {
                    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    if let Err(e) = crate::printdlg::launch(&path.to_string_lossy(), &name, false) {
                        self.message = e;
                    }
                }
                _ => self.message = "nothing to print".into(),
            },
            _ => {
                let here = self.files.get(self.at).cloned().unwrap_or_else(|| std::path::PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".into())));
                self.dialog = Some(Dialog::open(&here, &["png", "jpg", "jpeg"]));
            }
        }
    }

    /// The scaled picture for the window as it is now.
    fn scaled(&mut self) {
        let area = (self.size.0, self.size.1 - BAR, self.zoom);
        if self.shown.as_ref().is_some_and(|s| s.1 == area) {
            return;
        }
        let Some(p) = &self.picture else { return };
        let (w, h) = if self.zoom == 0 {
            (area.0 as usize, area.1 as usize)
        } else {
            // A box of exactly the zoomed size, limited so that memory stays bounded.
            ((p.width * self.zoom as usize / 100).clamp(1, 6000), (p.height * self.zoom as usize / 100).clamp(1, 6000))
        };
        self.shown = Some((fit(p, w, h), area));
    }
}

impl App for Viewer {
    fn size(&self) -> (i32, i32) {
        (720, 500)
    }

    fn resizable(&self) -> bool {
        true
    }

    fn resize(&mut self, w: i32, h: i32) {
        self.size = (w, h);
    }

    fn title(&self) -> String {
        match self.files.get(self.at).and_then(|p| p.file_name()) {
            Some(n) => format!("{} - Image viewer", n.to_string_lossy()),
            None => "Image viewer".into(),
        }
    }

    fn draw(&mut self, c: &mut Canvas) {
        c.fill(0, 0, c.w, c.h, ui::FIELD);
        self.scaled();
        if let Some((p, _)) = &self.shown {
            let (pw, ph) = (p.width as i32, p.height as i32);
            let (aw, ah) = (c.w, c.h - BAR);
            // Centred when smaller than the window, otherwise moved within its edges.
            let place = |picture: i32, area: i32, pan: i32| if picture <= area { (area - picture) / 2 } else { pan.clamp(area - picture, 0) };
            let (x0, y0) = (place(pw, aw, self.pan.0), place(ph, ah, self.pan.1));
            self.pan = (x0.min(0), y0.min(0));
            for y in (-y0).max(0)..ph.min(ah - y0) {
                let row = ((y0 + y + BAR) * c.w) as usize;
                for x in (-x0).max(0)..pw.min(aw - x0) {
                    let at = ((y * pw + x) * 3) as usize;
                    c.px[row + (x0 + x) as usize] = (p.rgb[at] as u32) << 16 | (p.rgb[at + 1] as u32) << 8 | p.rgb[at + 2] as u32;
                }
            }
        }
        c.fill(0, 0, c.w, BAR, ui::BAR);
        let all = buttons();
        for (r, label) in all.iter().zip(BUTTONS) {
            ui::button(c, *r, label, ui::BUTTON);
        }
        let x = all[7].x + all[7].w + 14;
        let zoom = if self.zoom == 0 { "fit".into() } else { format!("{}%", self.zoom) };
        let text = format!("{}/{}   {}   {}", (self.at + 1).min(self.files.len()), self.files.len(), self.message, zoom);
        c.text(x, 10, &ui::clip(&text, ((c.w - x) / glyph_w()).max(0) as usize), ui::TEXT);
        if let Some(d) = &mut self.dialog {
            d.draw(c);
        }
    }

    fn key(&mut self, p: Press) {
        if let Some(d) = &mut self.dialog {
            let outcome = d.key(&bytes_for(p.code, p.mods, p.locked, false));
            return self.finished(outcome);
        }
        // Ctrl+O
        if p.code == 24 && p.mods & 4 != 0 {
            return self.action(6);
        }
        // Ctrl+P
        if p.code == 25 && p.mods & 4 != 0 {
            return self.action(7);
        }
        match p.code {
            105 | 14 => self.action(0),
            106 | 57 => self.action(1),
            11 => self.action(2),
            2 => self.action(3),
            12 => self.action(4),
            13 => self.action(5),
            _ => {}
        }
    }

    fn click(&mut self, x: i32, y: i32, double: bool) {
        if let Some(d) = &mut self.dialog {
            let outcome = d.click(x, y, double);
            return self.finished(outcome);
        }
        if let Some(i) = buttons().iter().position(|r| r.has(x, y)) {
            self.action(i);
        } else if y > BAR {
            self.grab = Some((x - self.pan.0, y - self.pan.1));
        }
    }

    fn motion(&mut self, x: i32, y: i32) {
        if let Some((gx, gy)) = self.grab {
            self.pan = (x - gx, y - gy);
        }
    }

    fn release(&mut self, _: i32, _: i32) {
        self.grab = None;
    }

    fn scroll(&mut self, steps: i32) {
        if let Some(d) = &mut self.dialog {
            return d.scroll(steps);
        }
        self.action(if steps < 0 { 5 } else { 4 });
    }
}
