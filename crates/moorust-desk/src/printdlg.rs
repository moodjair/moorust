//! The Print dialog: a small window the editor, the document viewer and the image viewer
//! open with Ctrl+P. It lists saved printers and those found on the network, asks for
//! copies, pages, colour and two-sided, prints in the background and says how it went
//! in a desktop notification.

use std::process::Command;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

use moorust_desk::print::{self, client::Info, conf::Conf, job, mdns, Choice};

use crate::app::{App, Press};
use crate::canvas::{glyph_w, Canvas, GLYPH_H};
use crate::ipc;
use crate::keys::bytes_for;
use crate::ui::{self, Rect};

const W: i32 = 500;
const H: i32 = 400;
const ROWS: usize = 5;

/// Open the dialog in its own window for `file`; `temp` files are removed when it closes.
pub fn launch(file: &str, title: &str, temp: bool) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut command = Command::new(exe);
    command.arg("print-dialog");
    if temp {
        command.arg("--temp");
    }
    let mut child = command.args(["--title", title, file]).spawn().map_err(|e| format!("cannot open the print dialog: {}", e))?;
    // Collected when it closes, so that it leaves no zombie behind.
    std::thread::spawn(move || drop(child.wait()));
    Ok(())
}

/// `desk print-dialog [--temp] [--title TITLE] FILE`
pub fn run(args: &[String]) -> Result<(), String> {
    let mut temp = false;
    let mut title = None;
    let mut file = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--temp" => temp = true,
            "--title" => {
                title = args.get(i + 1).cloned();
                i += 1;
            }
            f => file = Some(f.to_string()),
        }
        i += 1;
    }
    let file = file.ok_or("usage: desk print-dialog [--temp] [--title TITLE] FILE")?;
    let title = title.unwrap_or_else(|| file.rsplit('/').next().unwrap_or(&file).to_string());
    crate::app::run(&mut PrintDialog::new(file, title, temp))
}

enum News {
    Found(Result<Vec<mdns::Found>, String>),
    Info(String, Result<Info, String>),
    Done(Result<String, String>),
}

pub struct PrintDialog {
    file: String,
    title: String,
    temp: bool,
    /// Has pages (PDF or text), as opposed to a picture.
    document: bool,
    found: Vec<mdns::Found>,
    choices: Vec<Choice>,
    /// None until a saved printer is there or the person picks one.
    selected: Option<usize>,
    info: Option<(String, Result<Info, String>)>,
    copies: u32,
    pages: String,
    pages_focus: bool,
    color: bool,
    duplex: bool,
    searching: bool,
    printing: bool,
    message: String,
    finished: bool,
    tx: Sender<News>,
    rx: Receiver<News>,
}

impl PrintDialog {
    pub fn new(file: String, title: String, temp: bool) -> PrintDialog {
        let head = std::fs::File::open(&file).and_then(|mut f| {
            let mut b = vec![0u8; 512];
            let n = std::io::Read::read(&mut f, &mut b)?;
            b.truncate(n);
            Ok(b)
        });
        let document = head.as_deref().map(|b| !matches!(job::detect(b), Ok(job::Kind::Jpeg | job::Kind::Png))).unwrap_or(true);
        let (tx, rx) = channel();
        let mut d = PrintDialog {
            file,
            title,
            temp,
            document,
            found: Vec::new(),
            choices: Vec::new(),
            selected: None,
            info: None,
            copies: 1,
            pages: String::new(),
            pages_focus: false,
            color: true,
            duplex: false,
            searching: false,
            printing: false,
            message: String::new(),
            finished: false,
            tx,
            rx,
        };
        d.refresh();
        d.search();
        d
    }

    fn refresh(&mut self) {
        let uri = self.chosen().map(|c| c.uri.clone());
        self.choices = print::choices(&Conf::load(), &self.found);
        self.selected = print::preselect(&self.choices, uri.as_deref());
        self.ask_info();
    }

    fn chosen(&self) -> Option<&Choice> {
        self.choices.get(self.selected?)
    }

    fn search(&mut self) {
        if self.searching {
            return;
        }
        self.searching = true;
        let tx = self.tx.clone();
        std::thread::spawn(move || drop(tx.send(News::Found(mdns::browse(Duration::from_secs(2))))));
    }

    /// Ask the chosen printer what it can do, unless that is known already.
    fn ask_info(&mut self) {
        let Some(uri) = self.chosen().map(|c| c.uri.clone()) else { return };
        if self.info.as_ref().is_some_and(|(u, _)| *u == uri) {
            return;
        }
        self.info = None;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let info = print::client::printer_info(&uri, &print::user());
            let _ = tx.send(News::Info(uri, info));
        });
    }

    fn info(&self) -> Option<&Info> {
        let c = self.chosen()?;
        match &self.info {
            Some((u, Ok(i))) if *u == c.uri => Some(i),
            _ => None,
        }
    }

    fn can_color(&self) -> bool {
        self.info().map_or_else(|| self.chosen().and_then(|c| c.color).unwrap_or(true), Info::color)
    }

    fn can_duplex(&self) -> bool {
        self.info().map_or_else(|| self.chosen().and_then(|c| c.duplex).unwrap_or(false), Info::duplex)
    }

    fn print(&mut self) {
        if self.printing {
            return;
        }
        let Some(c) = self.chosen().cloned() else {
            self.message = if self.choices.is_empty() { "no printer: is it on, and on this network?" } else { "pick a printer first" }.into();
            return;
        };
        let pages = if self.document {
            match job::parse_pages(&self.pages) {
                Ok(p) => p,
                Err(e) => return self.message = e,
            }
        } else {
            Vec::new()
        };
        let choices = job::Choices { copies: self.copies, duplex: self.duplex && self.can_duplex(), color: Some(self.color && self.can_color()), pages, media: None };
        let data = match std::fs::read(&self.file) {
            Ok(d) => d,
            Err(e) => return self.message = format!("{}: {}", self.file, e),
        };
        (self.printing, self.message) = (true, format!("Sending to {} ({})...", c.name, print::short_address(&c.uri)));
        let (tx, title) = (self.tx.clone(), self.title.clone());
        std::thread::spawn(move || {
            let result = job::submit(&c.uri, &print::user(), &title, data, &choices).map(|(jobs, notes)| {
                let ids: Vec<String> = jobs.iter().map(i32::to_string).collect();
                let mut said = format!("Printing {} on {} (job {})", title, c.name, ids.join(", "));
                if let Some(n) = notes.first() {
                    said += &format!("; {}", n);
                }
                said
            });
            let _ = tx.send(News::Done(result));
        });
    }

    fn rows(&self) -> Vec<Rect> {
        (0..self.choices.len().min(ROWS)).map(|i| Rect { x: 16, y: 58 + i as i32 * 26, w: W - 32, h: 24 }).collect()
    }

    fn controls(&self) -> Controls {
        let y = 58 + ROWS as i32 * 26 + 10;
        Controls {
            search: Rect { x: W - 136, y: 30, w: 120, h: 22 },
            minus: Rect { x: 120, y, w: 28, h: 24 },
            plus: Rect { x: 196, y, w: 28, h: 24 },
            pages: Rect { x: 120, y: y + 32, w: 200, h: 24 },
            color: Rect { x: 120, y: y + 64, w: 100, h: 24 },
            mono: Rect { x: 226, y: y + 64, w: 140, h: 24 },
            duplex: Rect { x: 120, y: y + 96, w: 200, h: 24 },
            print: Rect { x: W - 216, y: H - 40, w: 96, h: 28 },
            cancel: Rect { x: W - 112, y: H - 40, w: 96, h: 28 },
        }
    }
}

struct Controls {
    search: Rect,
    minus: Rect,
    plus: Rect,
    pages: Rect,
    color: Rect,
    mono: Rect,
    duplex: Rect,
    print: Rect,
    cancel: Rect,
}

impl Drop for PrintDialog {
    fn drop(&mut self) {
        if self.temp {
            let _ = std::fs::remove_file(&self.file);
        }
    }
}

impl App for PrintDialog {
    fn size(&self) -> (i32, i32) {
        (W, H)
    }

    fn title(&self) -> String {
        format!("Print {}", self.title)
    }

    fn draw(&mut self, c: &mut Canvas) {
        c.fill(0, 0, W, H, ui::BACK);
        let room = ((W - 32) / glyph_w()) as usize;
        c.text(16, 10, &ui::clip(&format!("Print: {}", self.title), room), ui::TEXT);
        let k = self.controls();
        c.text(16, 34, if self.searching { "Printer (searching the network...)" } else { "Printer" }, ui::DIM);
        ui::button(c, k.search, "Search again", ui::BUTTON);
        if self.choices.is_empty() && !self.searching {
            c.text(24, 64, "No printers found. Add one in Settings > Printers.", ui::NOTE);
        }
        for (i, r) in self.rows().into_iter().enumerate() {
            let p = &self.choices[i];
            c.fill(r.x, r.y, r.w, r.h, if Some(i) == self.selected { ui::SELECT } else { ui::FIELD });
            let room = ((r.w - 16) / glyph_w()) as usize;
            let label = if p.saved {
                format!("{}{}  {}", p.name, if p.default { " (default)" } else { "" }, p.model)
            } else {
                // A found printer's address always shows: the name is cut to make room.
                let at = format!(" (found at {})", print::short_address(&p.uri));
                format!("{}{}  {}", ui::clip(&p.name, room.saturating_sub(at.chars().count()).max(8)), at, p.model)
            };
            c.text(r.x + 8, r.y + 4, &ui::clip(&label, room), ui::TEXT);
        }
        let label = |c: &mut Canvas, r: Rect, t: &str| c.text(16, r.y + 4, t, ui::TEXT);
        label(c, k.minus, "Copies");
        ui::button(c, k.minus, "-", ui::BUTTON);
        c.text(k.minus.x + k.minus.w + 12, k.minus.y + 4, &self.copies.to_string(), ui::TEXT);
        ui::button(c, k.plus, "+", ui::BUTTON);
        if self.document {
            label(c, k.pages, "Pages");
            c.fill(k.pages.x, k.pages.y, k.pages.w, k.pages.h, ui::FIELD);
            if self.pages_focus {
                c.fill(k.pages.x, k.pages.y + k.pages.h - 2, k.pages.w, 2, ui::ACCENT);
            }
            let shown = if self.pages.is_empty() && !self.pages_focus { "all (or 1-3,5)".to_string() } else { format!("{}{}", self.pages, if self.pages_focus { "_" } else { "" }) };
            c.text(k.pages.x + 6, k.pages.y + 4, &shown, if self.pages.is_empty() && !self.pages_focus { ui::DIM } else { ui::TEXT });
        }
        if self.can_color() {
            label(c, k.color, "Colour");
            ui::button(c, k.color, "Colour", if self.color { ui::ACCENT } else { ui::BUTTON });
            ui::button(c, k.mono, "Black & white", if self.color { ui::BUTTON } else { ui::ACCENT });
        }
        if self.can_duplex() {
            ui::button(c, k.duplex, if self.duplex { "[x] Both sides" } else { "[ ] Both sides" }, ui::BUTTON);
        }
        if let Some((_, Err(e))) = &self.info {
            if self.message.is_empty() {
                self.message = e.clone();
            }
        }
        // Long messages take two lines.
        let room = ((W - 32) / glyph_w()) as usize;
        let chars: Vec<char> = self.message.chars().collect();
        for (n, part) in chars.chunks(room.max(1)).take(2).enumerate() {
            c.text(16, H - 84 + n as i32 * GLYPH_H, &part.iter().collect::<String>(), ui::NOTE);
        }
        ui::button(c, k.print, if self.printing { "..." } else { "Print" }, ui::ACCENT);
        ui::button(c, k.cancel, "Cancel", ui::BUTTON);
    }

    fn key(&mut self, p: Press) {
        let bytes = bytes_for(p.code, p.mods, p.locked, false);
        match bytes.as_slice() {
            [0x1b] => self.finished = true,
            [b'\r'] => self.print(),
            b"\x1b[A" if self.selected.is_some_and(|i| i > 0) => {
                self.selected = self.selected.map(|i| i - 1);
                self.message.clear();
                self.ask_info();
            }
            b"\x1b[B" if self.selected.map_or(0, |i| i + 1) < self.choices.len().min(ROWS) => {
                self.selected = Some(self.selected.map_or(0, |i| i + 1));
                self.message.clear();
                self.ask_info();
            }
            [0x7f] if self.pages_focus => drop(self.pages.pop()),
            [b] if self.pages_focus && (b.is_ascii_digit() || *b == b'-' || *b == b',') && self.pages.len() < 40 => self.pages.push(*b as char),
            [b'+'] => self.copies = (self.copies + 1).min(99),
            [b'-'] => self.copies = self.copies.saturating_sub(1).max(1),
            _ => {}
        }
    }

    fn click(&mut self, x: i32, y: i32, double: bool) {
        let k = self.controls();
        self.pages_focus = false;
        if let Some(i) = self.rows().iter().position(|r| r.has(x, y)) {
            self.selected = Some(i);
            self.message.clear();
            self.ask_info();
            if double {
                self.print();
            }
        } else if k.search.has(x, y) {
            self.search();
        } else if k.minus.has(x, y) {
            self.copies = self.copies.saturating_sub(1).max(1);
        } else if k.plus.has(x, y) {
            self.copies = (self.copies + 1).min(99);
        } else if self.document && k.pages.has(x, y) {
            self.pages_focus = true;
        } else if k.color.has(x, y) {
            self.color = true;
        } else if k.mono.has(x, y) {
            self.color = false;
        } else if k.duplex.has(x, y) {
            self.duplex = !self.duplex;
        } else if k.print.has(x, y) {
            self.print();
        } else if k.cancel.has(x, y) {
            self.finished = true;
        }
    }

    fn tick(&self) -> Option<Duration> {
        Some(Duration::from_millis(150))
    }

    fn ready(&mut self) -> bool {
        let mut changed = false;
        while let Ok(news) = self.rx.try_recv() {
            changed = true;
            match news {
                News::Found(found) => {
                    self.searching = false;
                    match found {
                        Ok(f) => self.found = f,
                        Err(e) => self.message = e,
                    }
                    self.refresh();
                }
                News::Info(uri, info) => {
                    if let Ok(i) = &info {
                        // Start from what the printer does by default.
                        self.color = i.color() && i.0.text("print-color-mode-default") != Some("monochrome");
                    }
                    self.info = Some((uri, info));
                }
                News::Done(Ok(said)) => {
                    ipc::notify(&said);
                    self.finished = true;
                }
                News::Done(Err(e)) => (self.printing, self.message) = (false, e),
            }
        }
        changed
    }

    fn done(&self) -> bool {
        self.finished
    }
}
