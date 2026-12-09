//! The file explorer: places at the side, icons or a list, selecting several, a menu on the
//! right button, a trash that can be undone, and properties.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::app::{App, Press};
use crate::canvas::{glyph_w, Canvas, GLYPH_H};
use crate::keys::bytes_for;
use crate::ui::{self, Rect};
use crate::{clip, ipc};

const SIDE: i32 = 140;
const TOP: i32 = 72;
const BOTTOM: i32 = 24;
const CELL: (i32, i32) = (104, 86);
const ROW_H: i32 = 22;
const MENU_W: i32 = 190;
const TOOLS: [&str; 5] = ["Back", "Up", "New folder", "Icons/List", "Hidden"];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Folder,
    Picture,
    Text,
    Archive,
    Other,
}

struct Entry {
    name: String,
    kind: Kind,
    size: u64,
}

#[derive(Clone, Copy, PartialEq)]
enum Do {
    Open,
    Cut,
    Copy,
    Paste,
    Rename,
    Extract,
    Trash,
    Restore,
    Delete,
    EmptyTrash,
    NewFolder,
    SelectAll,
    Properties,
}

impl Do {
    fn label(self) -> &'static str {
        match self {
            Do::Open => "Open",
            Do::Cut => "Cut",
            Do::Copy => "Copy",
            Do::Paste => "Paste",
            Do::Rename => "Rename",
            Do::Extract => "Extract here",
            Do::Trash => "Move to trash",
            Do::Restore => "Restore",
            Do::Delete => "Delete forever",
            Do::EmptyTrash => "Empty trash",
            Do::NewFolder => "New folder",
            Do::SelectAll => "Select all",
            Do::Properties => "Properties",
        }
    }
}

enum Typing {
    None,
    NewFolder(String),
    Rename(usize, String),
}

pub struct Files {
    home: PathBuf,
    dir: PathBuf,
    past: Vec<PathBuf>,
    entries: Vec<Entry>,
    chosen: BTreeSet<usize>,
    cursor: usize,
    /// First row shown (a row of icons, or a line of the list).
    top: usize,
    list: bool,
    hidden: bool,
    size: (i32, i32),
    mods: u32,
    typing: Typing,
    message: String,
    popup: Option<(i32, i32, Vec<Do>)>,
    properties: Option<Vec<String>>,
    /// Paths waiting for a second press before they are destroyed.
    deleting: Vec<PathBuf>,
    shown_sticks: Vec<String>,
}

fn human(n: u64) -> String {
    match n {
        0..=1023 => format!("{} B", n),
        1024..=1_048_575 => format!("{} KB", n / 1024),
        _ => format!("{:.1} MB", n as f64 / 1_048_576.0),
    }
}

fn kind_of(name: &str, dir: bool) -> Kind {
    let lower = name.to_ascii_lowercase();
    let ends = |e: &[&str]| e.iter().any(|x| lower.ends_with(x));
    if dir {
        Kind::Folder
    } else if moorust_picture::is_image(&lower) {
        Kind::Picture
    } else if ends(&[".tar", ".tar.gz", ".tgz"]) {
        Kind::Archive
    } else if ends(&[".txt", ".md", ".conf", ".sh", ".log", ".rs", ".py", ".json", ".toml", ".yml", ".yaml", ".csv", ".html", ".htm", ".xml", ".c", ".h", ".js", ".css", ".ini"]) || !lower.contains('.') {
        Kind::Text
    } else {
        Kind::Other
    }
}

/// Copy a file, link or directory tree. Nothing that exists is replaced.
fn copy(from: &Path, to: &Path) -> io::Result<()> {
    if fs::symlink_metadata(to).is_ok() {
        return Err(io::Error::other("a file of that name is already there"));
    }
    let meta = fs::symlink_metadata(from)?;
    if meta.is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(from)?, to)
    } else if meta.is_dir() {
        fs::create_dir(to)?;
        for e in fs::read_dir(from)? {
            let e = e?;
            copy(&e.path(), &to.join(e.file_name()))?;
        }
        Ok(())
    } else if meta.is_file() {
        fs::copy(from, to).map(drop)
    } else {
        Err(io::Error::other("devices and pipes are not copied"))
    }
}

fn remove(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// Move, also from one file system to another.
fn move_to(from: &Path, to: &Path) -> io::Result<()> {
    if fs::symlink_metadata(to).is_ok() {
        return Err(io::Error::other("a file of that name is already there"));
    }
    if fs::rename(from, to).is_ok() {
        return Ok(());
    }
    copy(from, to)?;
    remove(from)
}

/// A name in `folder` that is free: "name", "name (2)", ...
fn free_name(folder: &Path, name: &str) -> PathBuf {
    let mut to = folder.join(name);
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => name.split_at(i),
        _ => (name, ""),
    };
    let mut n = 2;
    while fs::symlink_metadata(&to).is_ok() {
        to = folder.join(format!("{} ({}){}", stem, n, ext));
        n += 1;
    }
    to
}

fn paste(from: &Path, into: &Path, cut: bool) -> io::Result<()> {
    let name = from.file_name().ok_or_else(|| io::Error::other("nothing to paste"))?.to_string_lossy().into_owned();
    // Into itself would never end.
    if into.starts_with(from) {
        return Err(io::Error::other("a folder cannot go into itself"));
    }
    if cut {
        if from.parent() == Some(into) {
            return Ok(());
        }
        move_to(from, &into.join(name))
    } else {
        copy(from, &free_name(into, &name))
    }
}

/// The trash remembers where each thing came from, one `name<TAB>path` line each.
fn trash(home: &Path, path: &Path) -> io::Result<()> {
    let bin = home.join(".Trash");
    fs::create_dir_all(&bin)?;
    if bin.starts_with(path) {
        return Err(io::Error::other("the trash cannot go into itself"));
    }
    let name = path.file_name().ok_or_else(|| io::Error::other("no name"))?.to_string_lossy().into_owned();
    let to = free_name(&bin, &name);
    move_to(path, &to)?;
    let mut origins = fs::read_to_string(bin.join(".origins")).unwrap_or_default();
    origins += &format!("{}\t{}\n", to.file_name().unwrap_or_default().to_string_lossy(), path.display());
    fs::write(bin.join(".origins"), origins)
}

fn restore(home: &Path, name: &str) -> io::Result<()> {
    let bin = home.join(".Trash");
    let origins = fs::read_to_string(bin.join(".origins")).unwrap_or_default();
    let from = origins.lines().rev().find_map(|l| l.split_once('\t').filter(|p| p.0 == name).map(|p| PathBuf::from(p.1)));
    let to = from.unwrap_or_else(|| home.join(name));
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    move_to(&bin.join(name), &to)?;
    let rest: String = origins.lines().filter(|l| l.split_once('\t').is_none_or(|p| p.0 != name)).map(|l| format!("{}\n", l)).collect();
    fs::write(bin.join(".origins"), rest)
}

/// Size of a tree, stopping early so that `/` does not take forever.
fn tree_size(path: &Path, left: &mut u32) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else { return 0 };
    if !meta.is_dir() {
        return meta.len();
    }
    let mut total = 0;
    for e in fs::read_dir(path).into_iter().flatten().flatten() {
        if *left == 0 {
            break;
        }
        *left -= 1;
        total += tree_size(&e.path(), left);
    }
    total
}

fn files_clipboard() -> PathBuf {
    PathBuf::from(std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/run".into())).join("desk-files")
}

impl Files {
    pub fn new(dir: Option<&str>) -> Files {
        let home = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".into()));
        for folder in ["Documents", "Downloads", "Pictures"] {
            let _ = fs::create_dir(home.join(folder));
        }
        let dir = match dir {
            Some("trash") => home.join(".Trash"),
            Some(d) => d.into(),
            None => home.clone(),
        };
        let _ = fs::create_dir_all(home.join(".Trash"));
        let mut f = Files { home, dir, past: Vec::new(), entries: Vec::new(), chosen: BTreeSet::new(), cursor: 0, top: 0, list: false, hidden: false, size: (760, 480), mods: 0, typing: Typing::None, message: String::new(), popup: None, properties: None, deleting: Vec::new(), shown_sticks: Self::sticks() };
        f.reload();
        f
    }

    /// The sticks that are mounted now, by device name.
    fn sticks() -> Vec<String> {
        let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
        mounts.lines().filter_map(|l| l.split_whitespace().nth(1)?.strip_prefix("/media/").map(String::from)).collect()
    }

    fn places(&self) -> Vec<(String, PathBuf)> {
        let mut all: Vec<(String, PathBuf)> = [
            ("Home", self.home.clone()),
            ("Documents", self.home.join("Documents")),
            ("Downloads", self.home.join("Downloads")),
            ("Pictures", self.home.join("Pictures")),
            ("Data", "/data".into()),
            ("Computer", "/".into()),
            ("Trash", self.home.join(".Trash")),
        ]
        .into_iter()
        .map(|(n, p): (&str, PathBuf)| (n.to_string(), p))
        .collect();
        all.extend(Self::sticks().into_iter().map(|s| (format!("USB {}", s), Path::new("/media").join(s))));
        all
    }

    fn eject(&mut self, path: &Path) {
        let Some(device) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else { return };
        // Standing inside it would keep it busy.
        if self.dir.starts_with(path) {
            self.go(self.home.clone(), false);
        }
        self.message = ipc::eject(&device).err().unwrap_or_else(|| format!("ejecting {}...", device));
    }

    fn in_trash(&self) -> bool {
        self.dir == self.home.join(".Trash")
    }

    fn reload(&mut self) {
        self.entries = match fs::read_dir(&self.dir) {
            Ok(list) => list
                .flatten()
                .map(|e| {
                    let meta = fs::metadata(e.path()).ok();
                    let name = e.file_name().to_string_lossy().into_owned();
                    let kind = kind_of(&name, meta.as_ref().is_some_and(|m| m.is_dir()));
                    Entry { kind, size: meta.map_or(0, |m| m.len()), name }
                })
                .filter(|e| self.hidden || !e.name.starts_with('.'))
                .collect(),
            Err(e) => {
                self.message = e.to_string();
                Vec::new()
            }
        };
        self.entries.sort_by_key(|e| (e.kind != Kind::Folder, e.name.to_lowercase()));
        self.chosen.clear();
        self.cursor = self.cursor.min(self.entries.len().saturating_sub(1));
        self.follow();
    }

    fn go(&mut self, dir: PathBuf, remember: bool) {
        if remember && dir != self.dir {
            self.past.push(self.dir.clone());
        }
        (self.dir, self.cursor, self.top) = (dir, 0, 0);
        (self.popup, self.properties, self.typing) = (None, None, Typing::None);
        self.message.clear();
        self.reload();
    }

    fn columns(&self) -> usize {
        if self.list {
            1
        } else {
            ((self.size.0 - SIDE) / CELL.0).max(1) as usize
        }
    }

    fn rows_shown(&self) -> usize {
        let h = self.size.1 - TOP - BOTTOM;
        (if self.list { h / ROW_H - 1 } else { h / CELL.1 }).max(1) as usize
    }

    fn follow(&mut self) {
        let row = self.cursor / self.columns();
        self.top = self.top.clamp(row.saturating_sub(self.rows_shown() - 1), row);
    }

    fn cell(&self, i: usize) -> Option<Rect> {
        let row = (i / self.columns()).checked_sub(self.top)?;
        if row >= self.rows_shown() {
            return None;
        }
        Some(if self.list {
            Rect { x: SIDE, y: TOP + ROW_H + row as i32 * ROW_H, w: self.size.0 - SIDE, h: ROW_H }
        } else {
            Rect { x: SIDE + (i % self.columns()) as i32 * CELL.0, y: TOP + row as i32 * CELL.1, w: CELL.0, h: CELL.1 }
        })
    }

    fn at(&self, x: i32, y: i32) -> Option<usize> {
        (0..self.entries.len()).find(|&i| self.cell(i).is_some_and(|r| r.has(x, y)))
    }

    fn paths(&self) -> Vec<PathBuf> {
        self.chosen.iter().filter_map(|&i| self.entries.get(i)).map(|e| self.dir.join(&e.name)).collect()
    }

    fn open(&mut self, i: usize) {
        let Some(e) = self.entries.get(i) else { return };
        let (path, kind) = (self.dir.join(&e.name), e.kind);
        if kind == Kind::Folder {
            self.go(path, true);
            return;
        }
        // Only ordinary files: opening a device or pipe could hang.
        if !fs::metadata(&path).is_ok_and(|m| m.is_file()) {
            self.message = "this is not an ordinary file".into();
            return;
        }
        let name = path.to_string_lossy().into_owned();
        let app = match kind {
            Kind::Picture => "view",
            Kind::Text => "edit",
            Kind::Archive => return self.extract(&path),
            _ => {
                // Unknown names are opened if they look like text.
                let mut head = [0u8; 4096];
                let n = fs::File::open(&path).and_then(|mut f| io::Read::read(&mut f, &mut head)).unwrap_or(0);
                if head[..n].contains(&0) {
                    self.message = "no program for this kind of file".into();
                    return;
                }
                "edit"
            }
        };
        if let Err(e) = ipc::open(&[app, &name]) {
            self.message = e;
        }
    }

    /// Unpack into a new folder, so that nothing existing is overwritten.
    fn extract(&mut self, path: &Path) {
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let stem = name.trim_end_matches(".tar.gz").trim_end_matches(".tgz").trim_end_matches(".tar");
        let to = free_name(&self.dir, stem);
        let flags = if name.ends_with(".tar") { "-xf" } else { "-xzf" };
        let done = fs::create_dir(&to).is_ok()
            && Command::new("/bin/tar").arg(flags).arg(path).arg("-C").arg(&to).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
        self.reload();
        self.message = if done { format!("extracted into {}", to.display()) } else { "could not extract".into() };
    }

    fn act(&mut self, what: Do) {
        if what != Do::Delete {
            self.deleting.clear();
        }
        let paths = self.paths();
        match what {
            Do::Open => {
                if let Some(&i) = self.chosen.iter().next() {
                    self.open(i);
                }
            }
            Do::Copy | Do::Cut => {
                let mut text = String::from(if what == Do::Cut { "cut\n" } else { "copy\n" });
                for p in &paths {
                    text += &format!("{}\n", p.display());
                }
                let _ = fs::write(files_clipboard(), text);
                clip::copy(&paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("\n"));
                self.message = format!("{} item(s) ready to paste", paths.len());
            }
            Do::Paste => {
                let text = fs::read_to_string(files_clipboard()).unwrap_or_default();
                let mut lines = text.lines();
                let cut = lines.next() == Some("cut");
                let mut failed = None;
                let mut n = 0;
                for line in lines {
                    match paste(Path::new(line), &self.dir, cut) {
                        Ok(()) => n += 1,
                        Err(e) => failed = Some(e.to_string()),
                    }
                }
                if cut && failed.is_none() {
                    let _ = fs::remove_file(files_clipboard());
                }
                self.reload();
                self.message = failed.map_or_else(|| format!("{} item(s) pasted", n), |e| format!("paste: {}", e));
            }
            Do::Rename => {
                if let Some(&i) = self.chosen.iter().next() {
                    self.typing = Typing::Rename(i, self.entries[i].name.clone());
                }
            }
            Do::Extract => {
                if let Some(p) = paths.first() {
                    self.extract(p);
                }
            }
            Do::Trash if !self.in_trash() => {
                let failed = paths.iter().filter_map(|p| trash(&self.home, p).err()).last();
                self.reload();
                self.message = failed.map_or_else(|| format!("{} item(s) moved to the trash", paths.len()), |e| e.to_string());
            }
            Do::Restore => {
                let names: Vec<String> = self.chosen.iter().map(|&i| self.entries[i].name.clone()).collect();
                let failed = names.iter().filter_map(|n| restore(&self.home, n).err()).last();
                self.reload();
                self.message = failed.map_or_else(|| "restored".into(), |e| e.to_string());
            }
            Do::Trash | Do::Delete => {
                if !paths.is_empty() && self.deleting == paths {
                    let failed = paths.iter().filter_map(|p| remove(p).err()).last();
                    self.deleting.clear();
                    self.reload();
                    self.message = failed.map_or_else(|| "deleted".into(), |e| e.to_string());
                } else {
                    self.message = format!("once more to delete {} item(s) forever", paths.len());
                    self.deleting = paths;
                }
            }
            Do::EmptyTrash => {
                for e in fs::read_dir(self.home.join(".Trash")).into_iter().flatten().flatten() {
                    let _ = remove(&e.path());
                }
                self.reload();
                self.message = "the trash is empty".into();
            }
            Do::NewFolder => self.typing = Typing::NewFolder(String::new()),
            Do::SelectAll => self.chosen = (0..self.entries.len()).collect(),
            Do::Properties => {
                let path = paths.first().cloned().unwrap_or_else(|| self.dir.clone());
                let meta = fs::symlink_metadata(&path);
                let mut left = 20_000;
                let size = tree_size(&path, &mut left);
                let owner = |uid| moorust_users::all().into_iter().find(|u| u.uid == uid).map_or_else(|| uid.to_string(), |u| u.name);
                self.properties = meta.ok().map(|m| {
                    vec![
                        format!("Name:     {}", path.file_name().map_or("/".into(), |n| n.to_string_lossy().into_owned())),
                        format!("In:       {}", path.parent().map_or("/".into(), |p| p.display().to_string())),
                        format!("Kind:     {}", if m.is_dir() { "folder" } else if m.is_symlink() { "link" } else { "file" }),
                        format!("Size:     {}{}", human(size), if left == 0 { " or more" } else { "" }),
                        format!("Owner:    {}", owner(m.uid())),
                        format!("Rights:   {:o}", m.mode() & 0o7777),
                    ]
                });
            }
        }
    }

    fn actions(&self, on_item: bool) -> Vec<Do> {
        if !on_item {
            let mut v = vec![Do::NewFolder, Do::Paste, Do::SelectAll, Do::Properties];
            if self.in_trash() {
                v.push(Do::EmptyTrash);
            }
            return v;
        }
        if self.in_trash() {
            return vec![Do::Restore, Do::Delete, Do::Properties];
        }
        let mut v = vec![Do::Open, Do::Cut, Do::Copy, Do::Rename, Do::Trash, Do::Delete, Do::Properties];
        if self.chosen.iter().next().is_some_and(|&i| self.entries[i].kind == Kind::Archive) {
            v.insert(1, Do::Extract);
        }
        v
    }

    fn typed(&mut self, bytes: &[u8]) {
        let text = match &mut self.typing {
            Typing::NewFolder(t) | Typing::Rename(_, t) => t,
            Typing::None => return,
        };
        match bytes {
            [b'\r'] => {
                let name = std::mem::take(text);
                let was = std::mem::replace(&mut self.typing, Typing::None);
                if name.is_empty() || name.contains('/') || name == "." || name == ".." {
                    self.message = "not a usable name".into();
                    return;
                }
                let to = self.dir.join(&name);
                let result = match was {
                    Typing::Rename(i, _) if self.entries.get(i).is_some_and(|e| e.name != name) => move_to(&self.dir.join(&self.entries[i].name), &to),
                    Typing::NewFolder(_) => fs::create_dir(&to),
                    _ => Ok(()),
                };
                self.reload();
                self.message = result.err().map(|e| e.to_string()).unwrap_or_default();
                if let Some(i) = self.entries.iter().position(|e| e.name == name) {
                    self.cursor = i;
                    self.chosen = [i].into();
                    self.follow();
                }
            }
            [0x1b] => self.typing = Typing::None,
            [0x7f] => {
                text.pop();
            }
            [b] if (32..127).contains(b) => text.push(*b as char),
            _ => {}
        }
    }

    fn popup_rect(&self) -> Option<Rect> {
        let (x, y, items) = self.popup.as_ref()?;
        let h = items.len() as i32 * 22 + 8;
        Some(Rect { x: (*x).min(self.size.0 - MENU_W), y: (*y).min(self.size.1 - h).max(0), w: MENU_W, h })
    }
}

fn icon(c: &mut Canvas, x: i32, y: i32, kind: Kind, s: i32) {
    // Drawn on a 20 x 18 grid, `s` pixels per square.
    let mut part = |a: i32, b: i32, w: i32, h: i32, colour: u32| c.fill(x + a * s, y + b * s, w * s, h * s, colour);
    match kind {
        Kind::Folder => {
            part(1, 2, 7, 3, 0xc8932f);
            part(1, 4, 18, 12, 0xe2b04a);
        }
        Kind::Picture => {
            part(2, 1, 16, 16, 0xe6e9ef);
            part(4, 3, 12, 12, 0x6aa5e0);
            part(11, 4, 3, 3, 0xf4d35e);
            part(5, 10, 10, 5, 0x4e9a4e);
        }
        Kind::Archive => {
            part(3, 1, 14, 16, 0xa4784e);
            part(9, 1, 2, 10, 0xdfe3ea);
        }
        Kind::Text | Kind::Other => {
            part(4, 1, 12, 16, 0xe6e9ef);
            if kind == Kind::Text {
                for line in [4, 7, 10, 13] {
                    part(6, line, 8, 1, 0x707888);
                }
            }
        }
    }
}

impl App for Files {
    fn size(&self) -> (i32, i32) {
        (760, 480)
    }

    fn resizable(&self) -> bool {
        true
    }

    fn resize(&mut self, w: i32, h: i32) {
        self.size = (w.max(480), h.max(240));
        self.popup = None;
        self.follow();
    }

    fn title(&self) -> String {
        let name = self.dir.file_name().map_or("Computer".into(), |n| n.to_string_lossy().into_owned());
        format!("{} - Files", if self.in_trash() { "Trash".into() } else { name })
    }

    fn tick(&self) -> Option<std::time::Duration> {
        Some(std::time::Duration::from_secs(2))
    }

    fn ready(&mut self) -> bool {
        // Sticks come and go on their own.
        let sticks = Self::sticks();
        let changed = sticks != self.shown_sticks;
        if changed {
            self.shown_sticks = sticks;
            if !self.dir.exists() || (self.dir.starts_with("/media") && !self.shown_sticks.iter().any(|s| self.dir.starts_with(Path::new("/media").join(s)))) {
                self.go(self.home.clone(), false);
            }
        }
        changed
    }

    fn draw(&mut self, c: &mut Canvas) {
        let (w, h) = (c.w, c.h);
        c.fill(0, 0, w, h, ui::FIELD);
        for (i, e) in self.entries.iter().enumerate() {
            let Some(r) = self.cell(i) else { continue };
            if self.chosen.contains(&i) {
                c.fill(r.x + 2, r.y + 1, r.w - 4, r.h - 2, 0x35567f);
            } else if i == self.cursor {
                c.fill(r.x + 2, r.y + r.h - 3, r.w - 4, 2, 0x35567f);
            }
            let name = match &self.typing {
                Typing::Rename(j, t) if *j == i => format!("{}_", t),
                _ => e.name.clone(),
            };
            if self.list {
                icon(c, r.x + 8, r.y + 2, e.kind, 1);
                c.text(r.x + 36, r.y + 3, &ui::clip(&name, ((r.w - 140) / glyph_w()).max(4) as usize), ui::TEXT);
                let size = if e.kind == Kind::Folder { "folder".into() } else { human(e.size) };
                c.text(r.x + r.w - 90, r.y + 3, &size, ui::DIM);
            } else {
                icon(c, r.x + (r.w - 40) / 2, r.y + 8, e.kind, 2);
                let shown = ui::clip(&name, (r.w / glyph_w() - 1) as usize);
                c.text(r.x + (r.w - shown.chars().count() as i32 * glyph_w()) / 2, r.y + 52, &shown, ui::TEXT);
            }
        }
        if self.entries.is_empty() {
            c.text(SIDE + 20, TOP + 20, if self.in_trash() { "The trash is empty" } else { "This folder is empty" }, ui::DIM);
        }
        // Toolbar and path.
        c.fill(0, 0, w, TOP, ui::BAR);
        for (r, label) in ui::row(8, 6, &TOOLS).into_iter().zip(TOOLS) {
            let on = (label == "Hidden" && self.hidden) || (label == "Icons/List" && self.list);
            ui::button(c, r, label, if on { ui::ACCENT } else { ui::BUTTON });
        }
        c.fill(8, 38, w - 16, 26, ui::FIELD);
        c.text(16, 43, &ui::clip(&self.dir.display().to_string(), ((w - 32) / glyph_w()) as usize), ui::TEXT);
        if self.list {
            c.text(SIDE + 36, TOP + 3, "Name", ui::DIM);
            c.text(w - 90, TOP + 3, "Size", ui::DIM);
        }
        // Places.
        c.fill(0, TOP, SIDE, h - TOP, ui::BACK);
        for (i, (name, path)) in self.places().into_iter().enumerate() {
            let y = TOP + 6 + i as i32 * 26;
            if path == self.dir {
                c.fill(4, y, SIDE - 8, 24, ui::ACCENT);
            }
            c.text(14, y + 4, &name, ui::TEXT);
            if name.starts_with("USB ") {
                // Eject.
                c.fill(SIDE - 22, y + 15, 12, 3, ui::TEXT);
                c.glyph(SIDE - 20, y + 1, '^', ui::TEXT, true);
            }
        }
        c.fill(SIDE, h - BOTTOM, w - SIDE, BOTTOM, ui::BAR);
        let status = match &self.typing {
            Typing::NewFolder(t) => format!("New folder: {}_   (Enter, Esc)", t),
            Typing::Rename(..) => "Type the new name, then Enter (Esc cancels)".into(),
            Typing::None if !self.message.is_empty() => self.message.clone(),
            Typing::None if self.chosen.is_empty() => format!("{} items", self.entries.len()),
            Typing::None => format!("{} of {} selected", self.chosen.len(), self.entries.len()),
        };
        c.text(SIDE + 8, h - BOTTOM + 4, &ui::clip(&status, ((w - SIDE - 16) / glyph_w()) as usize), ui::TEXT);
        if let (Some(r), Some((_, _, items))) = (self.popup_rect(), &self.popup) {
            c.fill(r.x - 1, r.y - 1, r.w + 2, r.h + 2, 0x6a7080);
            c.fill(r.x, r.y, r.w, r.h, ui::BACK);
            for (i, d) in items.iter().enumerate() {
                c.text(r.x + 12, r.y + 7 + i as i32 * 22, d.label(), ui::TEXT);
            }
        }
        if let Some(lines) = &self.properties {
            let r = Rect { x: w / 2 - 190, y: h / 2 - 90, w: 380, h: 180 };
            c.fill(r.x - 1, r.y - 1, r.w + 2, r.h + 2, 0x6a7080);
            c.fill(r.x, r.y, r.w, r.h, ui::BACK);
            for (i, line) in lines.iter().enumerate() {
                c.text(r.x + 14, r.y + 14 + i as i32 * (GLYPH_H + 4), &ui::clip(line, ((r.w - 28) / glyph_w()) as usize), ui::TEXT);
            }
            c.text(r.x + 14, r.y + r.h - 24, "click or Esc to close", ui::DIM);
        }
    }

    fn modifiers(&mut self, mods: u32) {
        self.mods = mods;
    }

    fn key(&mut self, p: Press) {
        let bytes = bytes_for(p.code, p.mods, p.locked, false);
        if self.properties.take().is_some() || (self.popup.take().is_some() && bytes == [0x1b]) {
            return;
        }
        if !matches!(self.typing, Typing::None) {
            return self.typed(&bytes);
        }
        self.message.clear();
        let columns = self.columns();
        let last = self.entries.len().saturating_sub(1);
        let to = match p.code {
            103 => Some(self.cursor.saturating_sub(columns)),
            108 => Some((self.cursor + columns).min(last)),
            105 if p.mods & 8 != 0 => return self.tool(0),
            105 => Some(self.cursor.saturating_sub(1)),
            106 => Some((self.cursor + 1).min(last)),
            102 => Some(0),
            107 => Some(last),
            _ => None,
        };
        if let Some(to) = to {
            self.cursor = to;
            if p.mods & 1 == 0 {
                self.chosen.clear();
            }
            if !self.entries.is_empty() {
                self.chosen.insert(to);
            }
            self.follow();
            return;
        }
        match (p.code, bytes.as_slice()) {
            (28, _) => self.act(Do::Open),
            (14, _) => self.tool(1),
            (60, _) => self.act(Do::Rename),
            (111, _) if p.mods & 1 != 0 || self.in_trash() => self.act(Do::Delete),
            (111, _) => self.act(Do::Trash),
            (_, [3]) => self.act(Do::Copy),
            (_, [24]) => self.act(Do::Cut),
            (_, [22]) => self.act(Do::Paste),
            (_, [1]) => self.act(Do::SelectAll),
            (_, [8]) => self.tool(4),
            (_, [b]) if b.is_ascii_graphic() => {
                // Typing a letter jumps to the next name that starts with it.
                let want = (*b as char).to_ascii_lowercase();
                let n = self.entries.len();
                if let Some(i) = (1..=n).map(|k| (self.cursor + k) % n).find(|&i| self.entries[i].name.to_lowercase().starts_with(want)) {
                    (self.cursor, self.chosen) = (i, [i].into());
                    self.follow();
                }
            }
            _ => {}
        }
    }

    fn click(&mut self, x: i32, y: i32, double: bool) {
        if self.properties.take().is_some() {
            return;
        }
        if let Some(r) = self.popup_rect() {
            let chosen = self.popup.take().and_then(|(_, _, items)| r.has(x, y).then(|| items.get(((y - r.y - 4) / 22) as usize).copied()).flatten());
            if let Some(d) = chosen {
                self.act(d);
            }
            return;
        }
        self.typing = Typing::None;
        self.message.clear();
        if let Some(i) = ui::row(8, 6, &TOOLS).iter().position(|r| r.has(x, y)) {
            return self.tool(i);
        }
        if x < SIDE {
            if let Some((_, path)) = self.places().into_iter().nth(((y - TOP - 6) / 26).max(0) as usize).filter(|_| y >= TOP + 6) {
                if path.starts_with("/media") && x >= SIDE - 30 {
                    self.eject(&path);
                } else {
                    self.go(path, true);
                }
            }
            return;
        }
        let Some(i) = self.at(x, y) else {
            self.chosen.clear();
            return;
        };
        if self.mods & 4 != 0 {
            if !self.chosen.remove(&i) {
                self.chosen.insert(i);
            }
        } else if self.mods & 1 != 0 {
            self.chosen.extend(self.cursor.min(i)..=self.cursor.max(i));
        } else {
            self.chosen = [i].into();
        }
        self.cursor = i;
        if double && self.mods & 5 == 0 {
            self.open(i);
        }
    }

    fn menu(&mut self, x: i32, y: i32) {
        (self.properties, self.typing) = (None, Typing::None);
        if x < SIDE || y < TOP {
            self.popup = None;
            return;
        }
        let item = self.at(x, y);
        match item {
            Some(i) if !self.chosen.contains(&i) => (self.chosen, self.cursor) = ([i].into(), i),
            None => self.chosen.clear(),
            _ => {}
        }
        self.popup = Some((x, y, self.actions(item.is_some())));
    }

    fn scroll(&mut self, steps: i32) {
        let rows = self.entries.len().div_ceil(self.columns());
        self.top = (self.top as i64 + steps as i64).clamp(0, rows.saturating_sub(self.rows_shown()) as i64) as usize;
        self.popup = None;
    }
}

impl Files {
    fn tool(&mut self, i: usize) {
        match i {
            0 => {
                if let Some(p) = self.past.pop() {
                    self.go(p, false);
                }
            }
            1 => {
                if let Some(p) = self.dir.parent().map(Path::to_path_buf) {
                    self.go(p, true);
                }
            }
            2 => self.act(Do::NewFolder),
            3 => {
                self.list = !self.list;
                self.top = 0;
                self.follow();
            }
            _ => {
                self.hidden = !self.hidden;
                self.reload();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("desk-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn copies_and_moves_trees_without_replacing() {
        let base = scratch("copy");
        fs::create_dir_all(base.join("a/sub")).unwrap();
        fs::create_dir_all(base.join("b")).unwrap();
        fs::write(base.join("a/sub/x"), "1").unwrap();
        paste(&base.join("a"), &base.join("b"), false).unwrap();
        assert_eq!(fs::read_to_string(base.join("b/a/sub/x")).unwrap(), "1");
        // A copy beside itself gets a new name; a move onto another is refused.
        paste(&base.join("a"), &base.join("b"), false).unwrap();
        assert!(base.join("b/a (2)/sub/x").exists());
        assert!(paste(&base.join("a"), &base.join("b"), true).is_err());
        assert!(base.join("a").exists());
        assert!(paste(&base.join("a"), &base.join("a/sub"), false).is_err());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn trash_and_back() {
        let home = scratch("trash");
        fs::create_dir_all(home.join("d")).unwrap();
        fs::write(home.join("d/n.txt"), "1").unwrap();
        fs::write(home.join("n.txt"), "2").unwrap();
        trash(&home, &home.join("d/n.txt")).unwrap();
        trash(&home, &home.join("n.txt")).unwrap();
        assert!(home.join(".Trash/n (2).txt").exists());
        restore(&home, "n.txt").unwrap();
        assert_eq!(fs::read_to_string(home.join("d/n.txt")).unwrap(), "1");
        assert!(trash(&home, &home).is_err());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn kinds() {
        assert_eq!(kind_of("a.PNG", false), Kind::Picture);
        assert_eq!(kind_of("a.tar.gz", false), Kind::Archive);
        assert_eq!(kind_of("README", false), Kind::Text);
        assert_eq!(kind_of("a.bin", false), Kind::Other);
    }
}
