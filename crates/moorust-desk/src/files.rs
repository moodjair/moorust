//! The file explorer, after Nemo: a toolbar with back, forward, up, home and a path of
//! folder buttons, places, bookmarks and devices at the side, icons, a list with columns or a
//! compact view, tabs, a search by name through the folder and all below it, and a menu on
//! the right button.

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
use crate::{clip, find, ipc};

mod drag;

const TOOL_H: i32 = 44;
const TAB_H: i32 = 28;
const SIDE: i32 = 176;
const STATUS_H: i32 = 26;
const HEADER_H: i32 = 24;
const LIST_H: i32 = 24;
const COMPACT: (i32, i32) = (220, 24);
const SIDE_ROW: i32 = 24;
const MENU_W: i32 = 214;
const MENU_ROW: i32 = 22;
const MAX_TABS: usize = 8;
/// The folders Nemo lists under "My Computer", made in the home folder if missing.
const FOLDERS: [&str; 6] = ["Desktop", "Documents", "Downloads", "Music", "Pictures", "Videos"];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Folder,
    Picture,
    Text,
    Archive,
    Other,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum View {
    Icons,
    List,
    Compact,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Sort {
    Name,
    Size,
    Type,
    Modified,
}

#[derive(Clone, Debug)]
struct Entry {
    name: String,
    kind: Kind,
    size: u64,
    modified: i64,
}

#[derive(Clone, PartialEq, Debug)]
enum Do {
    Open,
    OpenWithEditor,
    OpenTab(PathBuf),
    Go(PathBuf),
    Cut,
    Copy,
    Paste,
    Rename,
    Extract,
    Compress,
    CompressZip,
    Trash,
    Restore,
    Delete,
    EmptyTrash,
    NewFolder,
    NewDocument,
    SelectAll,
    Properties,
    Terminal,
    AddBookmark(PathBuf),
    RemoveBookmark(PathBuf),
    SortBy(Sort),
    Hidden,
    Eject(PathBuf),
}

impl Do {
    fn label(&self, f: &Files) -> String {
        let mark = |on: bool| if on { "* " } else { "  " };
        match self {
            Do::Open => "Open".into(),
            Do::OpenWithEditor => "Open With Text Editor".into(),
            Do::OpenTab(_) => "Open in New Tab".into(),
            Do::Go(_) => "Open".into(),
            Do::Cut => "Cut".into(),
            Do::Copy => "Copy".into(),
            Do::Paste => "Paste".into(),
            Do::Rename => "Rename...".into(),
            Do::Extract => "Extract Here".into(),
            Do::Compress => "Compress...".into(),
            Do::CompressZip => "Compress as .zip".into(),
            Do::Trash => "Move to Trash".into(),
            Do::Restore => "Restore".into(),
            Do::Delete => "Delete Permanently".into(),
            Do::EmptyTrash => "Empty Trash".into(),
            Do::NewFolder => "Create New Folder".into(),
            Do::NewDocument => "Create New Document".into(),
            Do::SelectAll => "Select All".into(),
            Do::Properties => "Properties".into(),
            Do::Terminal => "Open in Terminal".into(),
            Do::AddBookmark(_) => "Add to Bookmarks".into(),
            Do::RemoveBookmark(_) => "Remove Bookmark".into(),
            Do::SortBy(s) => format!("{}Sort by {}", mark(f.sort == *s), sort_name(*s)),
            Do::Hidden => format!("{}Show Hidden Files", mark(f.hidden)),
            Do::Eject(_) => "Eject".into(),
        }
    }
}

fn sort_name(s: Sort) -> &'static str {
    match s {
        Sort::Name => "Name",
        Sort::Size => "Size",
        Sort::Type => "Type",
        Sort::Modified => "Date Modified",
    }
}

/// Text being typed somewhere in the window.
enum Typing {
    None,
    Rename(usize, String),
    Location(String),
    Search,
}

/// One tab: a folder and the way there.
#[derive(Clone)]
struct Tab {
    dir: PathBuf,
    past: Vec<PathBuf>,
    future: Vec<PathBuf>,
    cursor: usize,
    top: usize,
    search: String,
}

impl Tab {
    fn at(dir: PathBuf) -> Tab {
        Tab { dir, past: Vec::new(), future: Vec::new(), cursor: 0, top: 0, search: String::new() }
    }
}

/// A line of the side panel.
#[derive(Clone, PartialEq, Debug)]
enum Side {
    Heading(&'static str),
    Place(String, PathBuf, Kind),
    Bookmark(PathBuf),
    Stick(String),
}

struct Popup {
    x: i32,
    y: i32,
    /// `None` is a separator.
    items: Vec<Option<Do>>,
}

pub struct Files {
    home: PathBuf,
    tabs: Vec<Tab>,
    active: usize,
    /// Everything in the folder, and what is shown of it (hidden files and the search
    /// left out, sorted).
    all: Vec<Entry>,
    entries: Vec<Entry>,
    chosen: BTreeSet<usize>,
    view: View,
    /// 1 to 4.
    zoom: i32,
    sort: Sort,
    reverse: bool,
    hidden: bool,
    size: (i32, i32),
    mods: u32,
    typing: Typing,
    message: String,
    popup: Option<Popup>,
    properties: Option<Vec<String>>,
    /// Paths waiting for a second press before they are destroyed.
    deleting: Vec<PathBuf>,
    shown_sticks: Vec<String>,
    bookmarks: Vec<PathBuf>,
    /// The search below the folder while something is typed in the search box; its hits
    /// are the entries then, named by their path from the folder.
    finder: Option<find::Search>,
    /// The search was still looking when last drawn: once it ends, the status says so.
    looking: bool,
    /// The view before a search showed its hits as a list, to go back to after it.
    view_before: Option<View>,
    /// Drag and drop of files, in and out of the window.
    drag: drag::DragState,
}

/// The name alone of an entry, which during a search is a path from the folder.
fn base_name(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

fn human(n: u64) -> String {
    match n {
        1 => "1 byte".into(),
        0..=1023 => format!("{} bytes", n),
        1024..=1_048_575 => format!("{:.1} kB", n as f64 / 1024.0),
        1_048_576..=1_073_741_823 => format!("{:.1} MB", n as f64 / 1_048_576.0),
        _ => format!("{:.1} GB", n as f64 / 1_073_741_824.0),
    }
}

fn extension(name: &str) -> Option<String> {
    name.rsplit_once('.').filter(|(stem, ext)| !stem.is_empty() && !ext.is_empty() && ext.len() <= 6).map(|(_, e)| e.to_ascii_lowercase())
}

fn kind_of(name: &str, dir: bool) -> Kind {
    let lower = name.to_ascii_lowercase();
    let ends = |e: &[&str]| e.iter().any(|x| lower.ends_with(x));
    if dir {
        Kind::Folder
    } else if moorust_picture::is_image(&lower) {
        Kind::Picture
    } else if ARCHIVES.iter().any(|x| lower.ends_with(x)) {
        Kind::Archive
    } else if ends(&[".txt", ".md", ".conf", ".sh", ".log", ".rs", ".py", ".json", ".toml", ".yml", ".yaml", ".csv", ".html", ".htm", ".xml", ".c", ".h", ".js", ".css", ".ini"]) || !lower.contains('.') {
        Kind::Text
    } else {
        Kind::Other
    }
}

/// What the Type column says.
fn type_label(name: &str, kind: Kind) -> String {
    let ext = extension(name);
    match (kind, ext.as_deref()) {
        (Kind::Folder, _) => "Folder".into(),
        (Kind::Picture, Some(e)) => format!("{} image", e.to_ascii_uppercase()),
        (Kind::Archive, _) => "Archive".into(),
        (Kind::Text, None) => "Plain text".into(),
        (Kind::Text, Some(e)) => match e {
            "txt" => "Plain text".into(),
            "md" => "Markdown".into(),
            "sh" => "Shell script".into(),
            "rs" => "Rust source".into(),
            "py" => "Python script".into(),
            "html" | "htm" => "Web page".into(),
            "json" => "JSON".into(),
            "log" => "Log".into(),
            "conf" | "ini" | "toml" | "yml" | "yaml" => "Configuration".into(),
            e => format!("{} text", e.to_ascii_uppercase()),
        },
        (_, Some(e)) => format!("{} file", e.to_ascii_uppercase()),
        _ => "File".into(),
    }
}

/// Folders first, then by the chosen key; reversing keeps the folders first.
fn sort_entries(list: &mut [Entry], sort: Sort, reverse: bool) {
    list.sort_by(|a, b| {
        let folders = (a.kind != Kind::Folder).cmp(&(b.kind != Kind::Folder));
        let by_name = a.name.to_lowercase().cmp(&b.name.to_lowercase());
        let key = match sort {
            Sort::Name => by_name,
            Sort::Size => a.size.cmp(&b.size).then(by_name),
            Sort::Type => type_label(&a.name, a.kind).cmp(&type_label(&b.name, b.kind)).then(by_name),
            Sort::Modified => a.modified.cmp(&b.modified).then(by_name),
        };
        folders.then(if reverse { key.reverse() } else { key })
    });
}

/// The path as buttons: from Home when inside it, else from the top of the file system.
fn crumbs(dir: &Path, home: &Path) -> Vec<(String, PathBuf)> {
    let (mut at, rest, first) = match dir.strip_prefix(home) {
        Ok(rest) if home != Path::new("/") => (home.to_path_buf(), rest, "Home".to_string()),
        _ => (PathBuf::from("/"), dir.strip_prefix("/").unwrap_or(dir), "File System".to_string()),
    };
    let mut out = vec![(first, at.clone())];
    for part in rest.components() {
        at.push(part);
        out.push((part.as_os_str().to_string_lossy().into_owned(), at.clone()));
    }
    out
}

fn bookmarks_file(home: &Path) -> PathBuf {
    home.join(".config/desk-bookmarks")
}

fn load_bookmarks(home: &Path) -> Vec<PathBuf> {
    fs::read_to_string(bookmarks_file(home)).unwrap_or_default().lines().map(str::trim).filter(|l| l.starts_with('/')).map(PathBuf::from).collect()
}

fn save_bookmarks(home: &Path, list: &[PathBuf]) -> io::Result<()> {
    let file = bookmarks_file(home);
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(file, list.iter().map(|p| format!("{}\n", p.display())).collect::<String>())
}

/// For a shell command line.
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn date(secs: i64) -> String {
    // SAFETY: localtime_r fills the structure it is given.
    unsafe {
        let t = secs as _;
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return String::new();
        }
        format!("{:04}-{:02}-{:02} {:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min)
    }
}

fn free_space(path: &Path) -> Option<u64> {
    let path = std::ffi::CString::new(path.to_str()?).ok()?;
    // SAFETY: statvfs fills the structure for a valid path.
    unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        (libc::statvfs(path.as_ptr(), &mut s) == 0).then(|| s.f_bavail as u64 * s.f_frsize as u64)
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
/// `desk new-folder`: an empty folder with a free name in the home folder.
pub fn new_folder_in_home() -> Result<(), String> {
    let home = PathBuf::from(std::env::var("HOME").map_err(|_| "no home folder".to_string())?);
    let to = free_name(&home, "New Folder");
    fs::create_dir(&to).map_err(|e| format!("{}: {}", to.display(), e))
}

/// Names the Files app can unpack (what is inside is then told by its first bytes).
const ARCHIVES: &[&str] = &[".tar", ".tar.gz", ".tgz", ".tar.xz", ".txz", ".tar.bz2", ".tbz2", ".tbz", ".tar.zst", ".tzst", ".zip"];

/// "notes.tar.gz" for one item, "Archive.tar.gz" for several (`ext` is "tar.gz" or "zip").
fn archive_name(count: usize, first: &str, ext: &str) -> String {
    if count == 1 {
        format!("{}.{}", first.trim_end_matches('/'), ext)
    } else {
        format!("Archive.{}", ext)
    }
}

/// The folder an archive unpacks into: its name without the archive suffix.
fn archive_stem(name: &str) -> &str {
    let lower = name.to_ascii_lowercase();
    ARCHIVES.iter().filter(|x| lower.ends_with(*x) && lower.len() > x.len()).map(|x| &name[..name.len() - x.len()]).min_by_key(|s| s.len()).unwrap_or(name)
}

/// Names for `tar` and `zip`: "./" keeps one that starts with "-" from being an option.
fn archive_operands(names: &[String]) -> Vec<String> {
    names.iter().map(|n| format!("./{}", n)).collect()
}

/// A zip archive starts with a local file header (or, when empty, the end record).
fn is_zip(path: &Path) -> bool {
    let mut head = [0u8; 4];
    fs::File::open(path).and_then(|mut f| io::Read::read_exact(&mut f, &mut head)).is_ok() && (head == *b"PK\x03\x04" || head == *b"PK\x05\x06")
}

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


/// Where the parts of the toolbar are.
struct Toolbar {
    nav: [Rect; 4],
    path: Rect,
    search: Option<Rect>,
    views: [Rect; 3],
    find: Rect,
}

impl Files {
    pub fn new(dir: Option<&str>) -> Files {
        let home = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".into()));
        for folder in FOLDERS {
            let _ = fs::create_dir(home.join(folder));
        }
        let _ = fs::create_dir_all(home.join(".Trash"));
        let dir = match dir {
            Some("trash") => home.join(".Trash"),
            Some(d) => d.into(),
            None => home.clone(),
        };
        let mut f = Files {
            bookmarks: load_bookmarks(&home),
            home,
            tabs: vec![Tab::at(dir)],
            active: 0,
            all: Vec::new(),
            entries: Vec::new(),
            chosen: BTreeSet::new(),
            view: View::Icons,
            zoom: 2,
            sort: Sort::Name,
            reverse: false,
            hidden: false,
            size: (900, 560),
            mods: 0,
            typing: Typing::None,
            message: String::new(),
            popup: None,
            properties: None,
            deleting: Vec::new(),
            shown_sticks: Self::sticks(),
            finder: None,
            looking: false,
            view_before: None,
            drag: drag::DragState::default(),
        };
        f.reload();
        f
    }

    fn tab(&self) -> &Tab {
        &self.tabs[self.active]
    }

    fn tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }

    fn dir(&self) -> PathBuf {
        self.tab().dir.clone()
    }

    /// The sticks that are mounted now, by device name.
    fn sticks() -> Vec<String> {
        let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
        mounts.lines().filter_map(|l| l.split_whitespace().nth(1)?.strip_prefix("/media/").map(String::from)).collect()
    }

    fn side_rows(&self) -> Vec<Side> {
        let mut rows = vec![Side::Heading("My Computer"), Side::Place("Home".into(), self.home.clone(), Kind::Folder)];
        for folder in FOLDERS {
            rows.push(Side::Place(folder.into(), self.home.join(folder), Kind::Folder));
        }
        rows.push(Side::Place("File System".into(), "/".into(), Kind::Other));
        rows.push(Side::Place("Trash".into(), self.home.join(".Trash"), Kind::Archive));
        if !self.bookmarks.is_empty() {
            rows.push(Side::Heading("Bookmarks"));
            rows.extend(self.bookmarks.iter().cloned().map(Side::Bookmark));
        }
        if !self.shown_sticks.is_empty() {
            rows.push(Side::Heading("Devices"));
            rows.extend(self.shown_sticks.iter().cloned().map(Side::Stick));
        }
        rows
    }

    fn side_path(row: &Side) -> Option<PathBuf> {
        match row {
            Side::Heading(_) => None,
            Side::Place(_, p, _) | Side::Bookmark(p) => Some(p.clone()),
            Side::Stick(s) => Some(Path::new("/media").join(s)),
        }
    }

    /// The side panel line at a height, if any.
    fn side_at(&self, y: i32) -> Option<Side> {
        let at = y - self.top() - 6;
        (at >= 0).then(|| self.side_rows().into_iter().nth((at / SIDE_ROW) as usize)).flatten()
    }

    fn in_trash(&self) -> bool {
        self.tab().dir == self.home.join(".Trash")
    }

    fn top(&self) -> i32 {
        TOOL_H + if self.tabs.len() > 1 { TAB_H } else { 0 }
    }

    /// The first line of files, below the column headings in the list.
    fn content_top(&self) -> i32 {
        self.top() + if self.view == View::List { HEADER_H } else { 0 }
    }

    fn reload(&mut self) {
        let dir = self.dir();
        let query = self.tab().search.clone();
        if !query.is_empty() {
            // Search the folder and everything below it, in the background: the hits come
            // in through `ready`, listed with the folder each is in.
            self.finder = Some(find::Search::start(dir, &query, self.hidden));
            self.looking = true;
            self.all.clear();
            if self.view_before.is_none() {
                self.view_before = Some(self.view);
                self.view = View::List;
            }
            self.refresh();
            return;
        }
        self.finder = None;
        self.looking = false;
        if let Some(view) = self.view_before.take() {
            self.view = view;
        }
        self.all = match fs::read_dir(&dir) {
            Ok(list) => list
                .flatten()
                .map(|e| {
                    let meta = fs::metadata(e.path()).ok();
                    let name = e.file_name().to_string_lossy().into_owned();
                    let kind = kind_of(&name, meta.as_ref().is_some_and(|m| m.is_dir()));
                    Entry { kind, size: meta.as_ref().map_or(0, |m| m.len()), modified: meta.map_or(0, |m| m.mtime()), name }
                })
                .collect(),
            Err(e) => {
                self.message = e.to_string();
                Vec::new()
            }
        };
        self.refresh();
    }

    /// Filter and sort again, keeping the cursor in range.
    fn refresh(&mut self) {
        let search = self.tab().search.to_lowercase();
        self.entries = self.all.iter().filter(|e| (self.hidden || !e.name.starts_with('.')) && e.name.to_lowercase().contains(&search)).cloned().collect();
        // Hits stay in the order found, nearest first: sorting would move them under the
        // pointer while more come in.
        if self.finder.is_none() {
            sort_entries(&mut self.entries, self.sort, self.reverse);
        }
        self.chosen.clear();
        let last = self.entries.len().saturating_sub(1);
        self.tab_mut().cursor = self.tab().cursor.min(last);
        self.follow();
    }

    fn go(&mut self, dir: PathBuf, remember: bool) {
        let old = self.dir();
        let tab = self.tab_mut();
        if remember && dir != old {
            tab.past.push(old);
            tab.future.clear();
        }
        (tab.dir, tab.cursor, tab.top) = (dir, 0, 0);
        tab.search.clear();
        (self.popup, self.properties, self.typing) = (None, None, Typing::None);
        self.message.clear();
        self.reload();
    }

    fn back(&mut self) {
        if let Some(p) = self.tab_mut().past.pop() {
            let now = self.dir();
            self.tab_mut().future.push(now);
            self.go(p, false);
        }
    }

    fn forward(&mut self) {
        if let Some(p) = self.tab_mut().future.pop() {
            let now = self.dir();
            self.tab_mut().past.push(now);
            self.go(p, false);
        }
    }

    fn up(&mut self) {
        if let Some(p) = self.dir().parent().map(Path::to_path_buf) {
            self.go(p, true);
        }
    }

    fn new_tab(&mut self, dir: PathBuf) {
        if self.tabs.len() >= MAX_TABS {
            self.message = format!("at most {} tabs", MAX_TABS);
            return;
        }
        self.tabs.push(Tab::at(dir));
        self.switch(self.tabs.len() - 1);
    }

    fn switch(&mut self, i: usize) {
        self.active = i.min(self.tabs.len() - 1);
        (self.popup, self.properties, self.typing) = (None, None, Typing::None);
        self.reload();
    }

    fn close_tab(&mut self, i: usize) {
        if self.tabs.len() > 1 {
            self.tabs.remove(i);
            let next = if self.active > i { self.active - 1 } else { self.active };
            self.switch(next);
        }
    }

    fn cell_size(&self) -> (i32, i32) {
        match self.view {
            View::Icons => (20 * self.zoom + 64, 18 * self.zoom + 52),
            View::List => (self.size.0 - SIDE, LIST_H + 4 * (self.zoom - 1)),
            View::Compact => COMPACT,
        }
    }

    fn columns(&self) -> usize {
        ((self.size.0 - SIDE) / self.cell_size().0).max(1) as usize
    }

    fn rows_shown(&self) -> usize {
        ((self.size.1 - STATUS_H - self.content_top()) / self.cell_size().1).max(1) as usize
    }

    fn follow(&mut self) {
        let row = self.tab().cursor / self.columns();
        let shown = self.rows_shown();
        let tab = self.tab_mut();
        tab.top = tab.top.clamp(row.saturating_sub(shown - 1), row);
    }

    fn cell(&self, i: usize) -> Option<Rect> {
        let row = (i / self.columns()).checked_sub(self.tab().top)?;
        if row >= self.rows_shown() {
            return None;
        }
        let (w, h) = self.cell_size();
        Some(Rect { x: SIDE + (i % self.columns()) as i32 * w, y: self.content_top() + row as i32 * h, w, h })
    }

    fn at(&self, x: i32, y: i32) -> Option<usize> {
        (0..self.entries.len()).find(|&i| self.cell(i).is_some_and(|r| r.has(x, y)))
    }

    fn paths(&self) -> Vec<PathBuf> {
        let dir = self.dir();
        self.chosen.iter().filter_map(|&i| self.entries.get(i)).map(|e| dir.join(&e.name)).collect()
    }

    fn select_only(&mut self, i: usize) {
        self.chosen = [i].into();
        self.tab_mut().cursor = i;
        self.follow();
    }

    fn toolbar(&self) -> Toolbar {
        let y = 8;
        let nav = [0, 1, 2, 3].map(|i| Rect { x: 8 + i * 34, y, w: 30, h: 28 });
        let right = self.size.0 - 8;
        let find = Rect { x: right - 30, y, w: 30, h: 28 };
        let views = [2, 1, 0].map(|i| Rect { x: find.x - 10 - (i + 1) * 32, y, w: 30, h: 28 });
        let search = matches!(self.typing, Typing::Search) || !self.tab().search.is_empty();
        let search = search.then(|| Rect { x: views[0].x - 10 - 200, y: y + 2, w: 200, h: 24 });
        let end = search.map_or(views[0].x, |s| s.x) - 10;
        let path = Rect { x: nav[3].x + nav[3].w + 12, y, w: (end - nav[3].x - nav[3].w - 12).max(40), h: 28 };
        Toolbar { nav, path, search, views, find }
    }

    /// The path buttons that fit, from the end.
    fn crumb_rects(&self) -> Vec<(Rect, String, PathBuf)> {
        let area = self.toolbar().path;
        let all = crumbs(&self.dir(), &self.home);
        let widths: Vec<i32> = all.iter().map(|(n, _)| (n.chars().count().min(24) as i32) * glyph_w() + 18).collect();
        let mut first = 0;
        while first + 1 < all.len() && widths[first..].iter().map(|w| w + 2).sum::<i32>() > area.w {
            first += 1;
        }
        let mut x = area.x;
        all.into_iter()
            .zip(widths)
            .skip(first)
            .map(|((name, path), w)| {
                let r = Rect { x, y: area.y, w: w.min(area.x + area.w - x), h: area.h };
                x += w + 2;
                (r, name, path)
            })
            .collect()
    }

    fn tab_rects(&self) -> Vec<Rect> {
        let n = self.tabs.len() as i32;
        let w = 200.min(self.size.0 / n.max(1));
        (0..n).map(|i| Rect { x: i * w, y: TOOL_H, w, h: TAB_H }).collect()
    }

    fn zoom_rects(&self) -> [Rect; 2] {
        let y = self.size.1 - STATUS_H + 4;
        [Rect { x: self.size.0 - 128, y, w: 20, h: 18 }, Rect { x: self.size.0 - 28, y, w: 20, h: 18 }]
    }

    fn set_zoom(&mut self, by: i32) {
        self.zoom = (self.zoom + by).clamp(1, 4);
        self.follow();
    }

    fn open(&mut self, i: usize) {
        let Some(e) = self.entries.get(i) else { return };
        let (path, kind) = (self.dir().join(&e.name), e.kind);
        if kind == Kind::Folder {
            self.go(path, true);
            return;
        }
        // Only ordinary files: opening a device or pipe could hang.
        if !fs::metadata(&path).is_ok_and(|m| m.is_file()) {
            self.message = "this is not an ordinary file".into();
            return;
        }
        let name = e.name.clone();
        let app = match kind {
            Kind::Picture => "view",
            _ if crate::play::is_audio(&name) || crate::play::is_video(&name) => "play",
            _ if crate::pdf::is_pdf(&name) => "pdf",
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
        if let Err(e) = ipc::open(&[app, &path.to_string_lossy()]) {
            self.message = e;
        }
    }

    /// Unpack into a new folder, so that nothing existing is overwritten.
    fn extract(&mut self, path: &Path) {
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let to = free_name(&self.dir(), archive_stem(&name));
        // Chosen by the first bytes: tar itself tells gzip, xz, bzip2 and zstd apart.
        let mut cmd = if is_zip(path) {
            let mut c = Command::new("/bin/unzip");
            c.arg("-q").arg("-n").arg(path).arg("-d").arg(&to);
            c
        } else {
            let mut c = Command::new("/bin/tar");
            c.arg("-xf").arg(path).arg("-C").arg(&to);
            c
        };
        let done = fs::create_dir(&to).is_ok() && cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
        self.reload();
        self.message = if done { format!("extracted into {}", to.display()) } else { "could not extract".into() };
    }

    /// Pack the chosen items into a .tar.gz (or a .zip) beside them, named after the first one.
    fn compress(&mut self, paths: &[PathBuf], zip: bool) {
        let Some(first) = paths.first() else { return };
        let dir = self.dir();
        let name = archive_name(paths.len(), &first.file_name().unwrap_or_default().to_string_lossy(), if zip { "zip" } else { "tar.gz" });
        let to = free_name(&dir, &name);
        let names: Vec<String> = paths.iter().filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())).collect();
        let operands = archive_operands(&names);
        let mut cmd = if zip {
            let mut c = Command::new("/bin/zip");
            c.current_dir(&dir).arg("-r").arg("-q").arg("-y").arg(&to).args(&operands);
            c
        } else {
            let mut c = Command::new("/bin/tar");
            c.arg("-czf").arg(&to).arg("-C").arg(&dir).args(&operands);
            c
        };
        let done = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
        self.reload();
        self.message = if done {
            format!("{} item(s) packed into {}", names.len(), to.file_name().unwrap_or_default().to_string_lossy())
        } else {
            let _ = fs::remove_file(&to);
            "could not compress".into()
        };
    }

    fn eject(&mut self, path: &Path) {
        let Some(device) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else { return };
        // Standing inside it would keep it busy.
        for i in 0..self.tabs.len() {
            if self.tabs[i].dir.starts_with(path) {
                self.tabs[i] = Tab::at(self.home.clone());
            }
        }
        self.reload();
        self.message = ipc::eject(&device).err().unwrap_or_else(|| format!("ejecting {}...", device));
    }

    /// Make something new with a free name and let the user name it.
    fn create(&mut self, folder: bool) {
        let to = free_name(&self.dir(), if folder { "Untitled Folder" } else { "Untitled Document" });
        let made = if folder { fs::create_dir(&to) } else { fs::OpenOptions::new().write(true).create_new(true).open(&to).map(drop) };
        if let Err(e) = made {
            self.message = e.to_string();
            return;
        }
        self.tab_mut().search.clear();
        self.reload();
        let name = to.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if let Some(i) = self.entries.iter().position(|e| e.name == name) {
            self.select_only(i);
            self.typing = Typing::Rename(i, name);
        }
    }

    fn bookmark(&mut self, path: PathBuf, add: bool) {
        self.bookmarks.retain(|b| *b != path);
        if add {
            self.bookmarks.push(path.clone());
        }
        self.message = match save_bookmarks(&self.home, &self.bookmarks) {
            Ok(()) if add => format!("{} added to the bookmarks", path.file_name().map_or("/".into(), |n| n.to_string_lossy().into_owned())),
            Ok(()) => "bookmark removed".into(),
            Err(e) => e.to_string(),
        };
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
            Do::OpenWithEditor => {
                for p in paths.iter().filter(|p| p.is_file()) {
                    if let Err(e) = ipc::open(&["edit", &p.to_string_lossy()]) {
                        self.message = e;
                    }
                }
            }
            Do::OpenTab(path) => self.new_tab(path),
            Do::Go(path) => self.go(path, true),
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
                let (mut failed, mut n) = (None, 0);
                let dir = self.dir();
                for line in lines {
                    match paste(Path::new(line), &dir, cut) {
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
                    self.typing = Typing::Rename(i, base_name(&self.entries[i].name).to_string());
                }
            }
            Do::Extract => {
                if let Some(p) = paths.first() {
                    self.extract(p);
                }
            }
            Do::Compress => self.compress(&paths, false),
            Do::CompressZip => self.compress(&paths, true),
            Do::Trash if !self.in_trash() => {
                let failed = paths.iter().filter_map(|p| trash(&self.home, p).err()).fold(None, |_, e| Some(e));
                self.reload();
                self.message = failed.map_or_else(|| format!("{} item(s) moved to the trash", paths.len()), |e| e.to_string());
            }
            Do::Restore => {
                let names: Vec<String> = self.chosen.iter().map(|&i| self.entries[i].name.clone()).collect();
                let failed = names.iter().filter_map(|n| restore(&self.home, n).err()).fold(None, |_, e| Some(e));
                self.reload();
                self.message = failed.map_or_else(|| "restored".into(), |e| e.to_string());
            }
            Do::Trash | Do::Delete => {
                if !paths.is_empty() && self.deleting == paths {
                    let failed = paths.iter().filter_map(|p| remove(p).err()).fold(None, |_, e| Some(e));
                    self.deleting.clear();
                    self.reload();
                    self.message = failed.map_or_else(|| "deleted".into(), |e| e.to_string());
                } else {
                    self.message = format!("once more to delete {} item(s) permanently", paths.len());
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
            Do::NewFolder => self.create(true),
            Do::NewDocument => self.create(false),
            Do::SelectAll => self.chosen = (0..self.entries.len()).collect(),
            Do::Terminal => {
                let dir = paths.iter().find(|p| p.is_dir()).cloned().unwrap_or_else(|| self.dir());
                let command = format!("cd {} && exec sh -l", quote(&dir.to_string_lossy()));
                if let Err(e) = ipc::open(&["term", &command]) {
                    self.message = e;
                }
            }
            Do::AddBookmark(path) => self.bookmark(path, true),
            Do::RemoveBookmark(path) => self.bookmark(path, false),
            Do::SortBy(s) => self.sort_by(s),
            Do::Hidden => {
                self.hidden = !self.hidden;
                // A search has to look again, through the hidden folders or without them.
                self.reload();
            }
            Do::Eject(path) => self.eject(&path),
            Do::Properties => self.show_properties(paths.first().cloned().unwrap_or_else(|| self.dir())),
        }
    }

    fn sort_by(&mut self, s: Sort) {
        // The same column again turns the order round.
        self.reverse = self.sort == s && !self.reverse;
        self.sort = s;
        self.refresh();
    }

    fn show_properties(&mut self, path: PathBuf) {
        let Ok(m) = fs::symlink_metadata(&path) else { return };
        let mut left = 20_000;
        let size = tree_size(&path, &mut left);
        let owner = |uid| moorust_users::all().into_iter().find(|u| u.uid == uid).map_or_else(|| uid.to_string(), |u| u.name);
        let name = path.file_name().map_or("/".into(), |n| n.to_string_lossy().into_owned());
        let kind = if m.is_symlink() { "Link".into() } else { type_label(&name, kind_of(&name, m.is_dir())) };
        self.properties = Some(vec![
            format!("Name:      {}", name),
            format!("Type:      {}", kind),
            format!("Location:  {}", path.parent().map_or("/".into(), |p| p.display().to_string())),
            format!("Size:      {}{}", human(size), if left == 0 { " or more" } else { "" }),
            format!("Modified:  {}", date(m.mtime())),
            format!("Owner:     {}", owner(m.uid())),
            format!("Rights:    {:o}", m.mode() & 0o7777),
            format!("Free:      {}", free_space(&path).map_or("?".into(), human)),
        ]);
    }

    fn item_menu(&self, i: usize) -> Vec<Option<Do>> {
        if self.in_trash() {
            return vec![Some(Do::Restore), Some(Do::Delete), None, Some(Do::Properties)];
        }
        let e = &self.entries[i];
        let path = self.dir().join(&e.name);
        let mut v = vec![Some(Do::Open)];
        if e.kind == Kind::Folder {
            v.push(Some(Do::OpenTab(path.clone())));
            v.push(Some(Do::Terminal));
        } else {
            v.push(Some(Do::OpenWithEditor));
        }
        if e.kind == Kind::Archive {
            v.push(Some(Do::Extract));
        }
        v.push(Some(Do::Compress));
        v.push(Some(Do::CompressZip));
        v.extend([None, Some(Do::Cut), Some(Do::Copy), None, Some(Do::Rename), Some(Do::Trash), Some(Do::Delete), None]);
        if e.kind == Kind::Folder {
            v.push(Some(Do::AddBookmark(path)));
        }
        v.push(Some(Do::Properties));
        v
    }

    fn background_menu(&self) -> Vec<Option<Do>> {
        let mut v = vec![Some(Do::NewFolder), Some(Do::NewDocument), None, Some(Do::Paste), Some(Do::SelectAll), None, Some(Do::Terminal), Some(Do::AddBookmark(self.dir())), None];
        v.extend([Sort::Name, Sort::Size, Sort::Type, Sort::Modified].map(|s| Some(Do::SortBy(s))));
        v.extend([Some(Do::Hidden), None, Some(Do::Properties)]);
        if self.in_trash() {
            v.push(Some(Do::EmptyTrash));
        }
        v
    }

    fn popup_rect(&self) -> Option<Rect> {
        let p = self.popup.as_ref()?;
        let h = p.items.iter().map(|i| if i.is_some() { MENU_ROW } else { 9 }).sum::<i32>() + 8;
        Some(Rect { x: p.x.min(self.size.0 - MENU_W - 2), y: p.y.min(self.size.1 - h - 2).max(0), w: MENU_W, h })
    }

    /// The menu entry at a point.
    fn popup_hit(&self, x: i32, y: i32) -> Option<Do> {
        let r = self.popup_rect()?;
        if !r.has(x, y) {
            return None;
        }
        let mut at = r.y + 4;
        for item in &self.popup.as_ref()?.items {
            let h = if item.is_some() { MENU_ROW } else { 9 };
            if y >= at && y < at + h {
                return item.clone();
            }
            at += h;
        }
        None
    }

    /// Typing into a line of text. True when Enter was pressed.
    fn edit(text: &mut String, bytes: &[u8], ctrl_v: bool) -> Option<bool> {
        if ctrl_v {
            text.push_str(clip::paste().lines().next().unwrap_or(""));
            return None;
        }
        match bytes {
            [b'\r'] => return Some(true),
            [0x1b] => return Some(false),
            [0x7f] => {
                text.pop();
            }
            [b] if (32..127).contains(b) && text.len() < 255 => text.push(*b as char),
            _ => {}
        }
        None
    }

    fn typed(&mut self, bytes: &[u8], ctrl_v: bool) {
        match std::mem::replace(&mut self.typing, Typing::None) {
            Typing::None => {}
            Typing::Search => {
                let mut text = self.tab().search.clone();
                let done = Self::edit(&mut text, bytes, ctrl_v);
                if done == Some(false) {
                    // Esc stops a search that is still looking, keeping what it found; a
                    // finished one it ends.
                    if let Some(f) = self.finder.as_ref().filter(|f| f.running()) {
                        return f.stop();
                    }
                    text.clear();
                }
                if text != self.tab().search {
                    self.tab_mut().search = text;
                    self.reload();
                }
                match done {
                    None => self.typing = Typing::Search,
                    Some(true) if !self.entries.is_empty() => self.select_only(0),
                    _ => {}
                }
            }
            Typing::Location(mut text) => match Self::edit(&mut text, bytes, ctrl_v) {
                None => self.typing = Typing::Location(text),
                Some(false) => {}
                Some(true) => {
                    let path = match text.strip_prefix('~') {
                        Some(rest) => self.home.join(rest.trim_start_matches('/')),
                        None => PathBuf::from(&text),
                    };
                    if path.is_dir() {
                        self.go(path, true);
                    } else {
                        self.message = format!("{} is not a folder", text);
                    }
                }
            },
            Typing::Rename(i, mut text) => match Self::edit(&mut text, bytes, ctrl_v) {
                None => self.typing = Typing::Rename(i, text),
                Some(false) => {}
                Some(true) => {
                    let name = text;
                    if name.is_empty() || name.contains('/') || name == "." || name == ".." {
                        self.message = "not a usable name".into();
                        return;
                    }
                    let dir = self.dir();
                    // A hit of a search is renamed where it is, in its own folder.
                    let result = match self.entries.get(i) {
                        Some(e) if base_name(&e.name) != name => {
                            let from = dir.join(&e.name);
                            let to = from.with_file_name(&name);
                            move_to(&from, &to)
                        }
                        _ => Ok(()),
                    };
                    self.reload();
                    self.message = result.err().map(|e| e.to_string()).unwrap_or_default();
                    if let Some(i) = self.entries.iter().position(|e| e.name == name) {
                        self.select_only(i);
                    }
                }
            },
        }
    }

    fn status(&self) -> String {
        if !self.message.is_empty() {
            return self.message.clone();
        }
        if let (Some(f), true) = (&self.finder, self.chosen.is_empty()) {
            let n = self.entries.len();
            return if f.running() {
                format!("Searching... {} found so far (Esc stops)", n)
            } else if f.full() {
                format!("The first {} found: type more of the name to find fewer", n)
            } else {
                format!("{} found in this folder and below", n)
            };
        }
        if self.chosen.is_empty() {
            let free = free_space(&self.dir()).map_or_else(String::new, |f| format!(", Free space: {}", human(f)));
            return format!("{} items{}", self.entries.len(), free);
        }
        let files: u64 = self.chosen.iter().filter_map(|&i| self.entries.get(i)).filter(|e| e.kind != Kind::Folder).map(|e| e.size).sum();
        let one = (self.chosen.len() == 1).then(|| self.chosen.iter().next().and_then(|&i| self.entries.get(i))).flatten();
        match one {
            Some(e) if e.kind == Kind::Folder => format!("\"{}\" selected", e.name),
            Some(e) => format!("\"{}\" selected ({})", e.name, human(e.size)),
            None if files > 0 => format!("{} items selected ({})", self.chosen.len(), human(files)),
            None => format!("{} items selected", self.chosen.len()),
        }
    }

    fn click_content(&mut self, x: i32, y: i32, double: bool) {
        if self.view == View::List && y >= self.top() && y < self.top() + HEADER_H {
            let right = self.size.0 - 8;
            let s = if x >= right - 168 {
                Sort::Modified
            } else if x >= right - 308 {
                Sort::Type
            } else if x >= right - 398 {
                Sort::Size
            } else {
                Sort::Name
            };
            return self.sort_by(s);
        }
        let Some(i) = self.at(x, y) else {
            self.chosen.clear();
            return;
        };
        let cursor = self.tab().cursor;
        if self.mods & 4 != 0 {
            if !self.chosen.remove(&i) {
                self.chosen.insert(i);
            }
        } else if self.mods & 1 != 0 {
            self.chosen.extend(cursor.min(i)..=cursor.max(i));
        } else {
            self.chosen = [i].into();
        }
        self.tab_mut().cursor = i;
        self.drag_press(x, y);
        if double && self.mods & 5 == 0 {
            self.open(i);
        }
    }
}

/// Icons on a grid of 20 by 18 squares, `u` pixels each.
fn icon(c: &mut Canvas, x: i32, y: i32, kind: Kind, u: i32) {
    let mut part = |a: i32, b: i32, w: i32, h: i32, colour: u32| c.fill(x + a * u, y + b * u, w * u, h * u, colour);
    match kind {
        Kind::Folder => {
            // Mint-Y: a green folder, its tab at the back and a lighter front.
            part(1, 2, 7, 2, 0x6f8a58);
            part(1, 3, 18, 13, 0x6f8a58);
            part(2, 5, 16, 1, 0xe8ecef);
            part(1, 6, 18, 11, 0x8fa876);
            part(1, 6, 18, 1, 0xa9c08f);
            part(1, 16, 18, 1, 0x7a9363);
        }
        Kind::Picture => {
            part(2, 1, 16, 16, 0xd9dde3);
            part(3, 2, 14, 14, 0x5f93c9);
            part(12, 4, 3, 3, 0xf4d35e);
            part(3, 11, 14, 5, 0x5e9b5a);
            part(6, 9, 4, 2, 0x5e9b5a);
        }
        Kind::Archive => {
            part(3, 1, 14, 16, 0xb08a5a);
            part(3, 1, 14, 1, 0xc9a36f);
            part(9, 1, 2, 9, 0x5c4a35);
            part(8, 9, 4, 3, 0xdfe3ea);
        }
        Kind::Text | Kind::Other => {
            part(4, 1, 10, 16, 0xeeeeec);
            part(14, 4, 2, 13, 0xeeeeec);
            part(14, 1, 2, 3, 0xbfc3c8);
            if kind == Kind::Text {
                for line in [5, 8, 11, 14] {
                    part(6, line, 8, 1, 0x8a919c);
                }
            } else {
                part(6, 7, 8, 6, 0xbfc3c8);
            }
        }
    }
}

/// A disk drive, 20 by 18.
fn drive(c: &mut Canvas, x: i32, y: i32) {
    c.fill(x + 1, y + 5, 18, 10, 0x9aa1ab);
    c.fill(x + 1, y + 5, 18, 2, 0xc3c8cf);
    c.fill(x + 3, y + 10, 10, 2, 0x5d636c);
    c.fill(x + 15, y + 10, 2, 2, 0x8fa876);
}

/// A chevron (`dx` -1 left, 1 right) or, with `dx` 0, one pointing up.
fn arrow(c: &mut Canvas, r: Rect, dx: i32, colour: u32) {
    let (cx, cy) = (r.x + r.w / 2, r.y + r.h / 2);
    for k in -5..=5i32 {
        let d = 5 - k.abs();
        if dx == 0 {
            c.fill(cx + k - 1, cy + 2 - d, 3, 2, colour);
        } else {
            c.fill(cx + dx * (d - 2) - 1, cy + k, 2, 1, colour);
        }
    }
}

fn house(c: &mut Canvas, r: Rect, colour: u32) {
    let (cx, cy) = (r.x + r.w / 2, r.y + r.h / 2);
    for k in 0..6 {
        c.fill(cx - k - 1, cy - 6 + k, 2 * k + 2, 1, colour);
    }
    c.fill(cx - 5, cy, 10, 6, colour);
    c.fill(cx - 1, cy + 2, 3, 4, ui::BAR);
}

impl App for Files {
    fn size(&self) -> (i32, i32) {
        (900, 560)
    }

    fn resizable(&self) -> bool {
        true
    }

    fn resize(&mut self, w: i32, h: i32) {
        self.size = (w.max(640), h.max(320));
        self.popup = None;
        self.follow();
    }

    fn title(&self) -> String {
        let dir = self.dir();
        let name = if self.in_trash() { "Trash".into() } else if dir == self.home { "Home".into() } else { dir.file_name().map_or("File System".into(), |n| n.to_string_lossy().into_owned()) };
        format!("{} - Files", name)
    }

    fn tick(&self) -> Option<std::time::Duration> {
        // Often while a search brings in hits, so that they show as they are found.
        Some(std::time::Duration::from_millis(if self.looking { 100 } else { 2000 }))
    }

    fn ready(&mut self) -> bool {
        let mut changed = false;
        if let Some(f) = self.finder.as_mut() {
            let hits = f.take();
            let running = f.running();
            for h in hits {
                let entry = Entry { kind: kind_of(h.name(), h.dir), size: h.size, modified: h.modified, name: h.path };
                // The search walks hidden folders only when they are shown, so it can go
                // straight to the list, keeping the cursor and what is chosen.
                self.entries.push(entry.clone());
                self.all.push(entry);
                changed = true;
            }
            if self.looking && !running {
                self.looking = false;
                changed = true;
            }
        }
        // Sticks come and go on their own.
        let sticks = Self::sticks();
        if sticks == self.shown_sticks {
            return changed;
        }
        self.shown_sticks = sticks;
        for i in 0..self.tabs.len() {
            let d = &self.tabs[i].dir;
            if !d.exists() || (d.starts_with("/media") && !self.shown_sticks.iter().any(|s| d.starts_with(Path::new("/media").join(s)))) {
                self.tabs[i] = Tab::at(self.home.clone());
            }
        }
        self.reload();
        true
    }

    fn draw(&mut self, c: &mut Canvas) {
        let (w, h) = (c.w, c.h);
        let gw = glyph_w();
        let dir = self.dir();
        c.fill(0, 0, w, h, ui::FIELD);
        let rename = match &self.typing {
            Typing::Rename(i, t) => Some((*i, t.clone())),
            _ => None,
        };
        // The files.
        let list = self.view == View::List;
        let right = w - 8;
        for (i, e) in self.entries.iter().enumerate() {
            let Some(r) = self.cell(i) else { continue };
            let chosen = self.chosen.contains(&i);
            let name = match &rename {
                Some((j, t)) if *j == i => format!("{}_", t),
                _ => base_name(&e.name).to_string(),
            };
            match self.view {
                View::List => {
                    if chosen {
                        c.fill(r.x, r.y, r.w, r.h, ui::ACCENT);
                    } else if i % 2 == 1 {
                        c.fill(r.x, r.y, r.w, r.h, ui::BACK);
                    }
                    let iy = r.y + (r.h - 18) / 2;
                    icon(c, r.x + 8, iy, e.kind, 1);
                    let ty = r.y + (r.h - GLYPH_H) / 2;
                    c.text(r.x + 36, ty, &ui::clip(&name, ((right - 390 - r.x - 44) / gw).max(4) as usize), ui::TEXT);
                    let size = if e.kind == Kind::Folder { String::new() } else { human(e.size) };
                    let dim = if chosen { ui::TEXT } else { ui::DIM };
                    c.text(right - 390, ty, &size, dim);
                    // A hit of a search shows the folder it is in, where the type would be.
                    let third = match (&self.finder, find::folder_of(&e.name)) {
                        (Some(_), "") => "(here)".to_string(),
                        (Some(_), folder) => folder.to_string(),
                        (None, _) => type_label(&e.name, e.kind),
                    };
                    c.text(right - 300, ty, &ui::clip(&third, 18), dim);
                    c.text(right - 160, ty, &date(e.modified), dim);
                }
                View::Compact => {
                    if chosen {
                        c.fill(r.x + 2, r.y + 1, r.w - 4, r.h - 2, ui::ACCENT);
                    }
                    icon(c, r.x + 6, r.y + 3, e.kind, 1);
                    c.text(r.x + 32, r.y + 4, &ui::clip(&name, ((r.w - 38) / gw) as usize), ui::TEXT);
                }
                View::Icons => {
                    let u = self.zoom;
                    let (iw, ih) = (20 * u, 18 * u);
                    let ix = r.x + (r.w - iw) / 2;
                    if chosen {
                        c.fill(ix - 4, r.y + 4, iw + 8, ih + 8, ui::BUTTON);
                    }
                    icon(c, ix, r.y + 8, e.kind, u);
                    // The name in up to two lines under the icon.
                    let room = ((r.w - 6) / gw).max(4) as usize;
                    let chars: Vec<char> = name.chars().collect();
                    let lines: Vec<String> = if chars.len() <= room {
                        vec![name.clone()]
                    } else {
                        let rest: String = chars[room..].iter().collect();
                        vec![chars[..room].iter().collect(), ui::clip(&rest, room)]
                    };
                    let ty = r.y + ih + 16;
                    for (k, line) in lines.iter().enumerate() {
                        let lw = line.chars().count() as i32 * gw;
                        let lx = r.x + (r.w - lw) / 2;
                        let ly = ty + k as i32 * GLYPH_H;
                        if chosen {
                            c.fill(lx - 3, ly - 1, lw + 6, GLYPH_H + 2, ui::ACCENT);
                        }
                        c.text(lx, ly, line, ui::TEXT);
                    }
                }
            }
        }
        if self.entries.is_empty() {
            let text = if self.finder.as_ref().is_some_and(|f| f.running()) {
                "Searching..."
            } else if !self.tab().search.is_empty() {
                "No files match the search"
            } else if self.in_trash() {
                "The trash is empty"
            } else {
                "This folder is empty"
            };
            let x = SIDE + (w - SIDE - text.len() as i32 * gw) / 2;
            c.text(x, self.content_top() + 60, text, ui::DIM);
        }
        if list {
            let y = self.top();
            c.fill(SIDE, y, w - SIDE, HEADER_H, ui::BACK);
            c.fill(SIDE, y + HEADER_H - 1, w - SIDE, 1, ui::BUTTON);
            for (s, x) in [(Sort::Name, SIDE + 36), (Sort::Size, right - 390), (Sort::Type, right - 300), (Sort::Modified, right - 160)] {
                let name = if s == Sort::Type && self.finder.is_some() { "Folder" } else { sort_name(s) };
                let label = format!("{}{}", name, if self.sort == s && self.finder.is_none() { if self.reverse { " v" } else { " ^" } } else { "" });
                c.text(x, y + 4, &label, if self.sort == s { ui::TEXT } else { ui::DIM });
                if s != Sort::Name {
                    c.fill(x - 8, y + 4, 1, HEADER_H - 8, ui::BUTTON);
                }
            }
        }
        // Tabs.
        if self.tabs.len() > 1 {
            c.fill(0, TOOL_H, w, TAB_H, ui::BAR);
            for (i, r) in self.tab_rects().into_iter().enumerate() {
                let on = i == self.active;
                c.fill(r.x + 1, r.y + 2, r.w - 2, r.h - 2, if on { ui::FIELD } else { ui::BACK });
                if on {
                    c.fill(r.x + 1, r.y + 2, r.w - 2, 2, ui::ACCENT);
                }
                let d = &self.tabs[i].dir;
                let name = if *d == self.home { "Home".into() } else { d.file_name().map_or("File System".into(), |n| n.to_string_lossy().into_owned()) };
                c.text(r.x + 10, r.y + 7, &ui::clip(&name, ((r.w - 34) / gw).max(2) as usize), if on { ui::TEXT } else { ui::DIM });
                c.text(r.x + r.w - 18, r.y + 7, "x", ui::DIM);
            }
        }
        // The side panel.
        let top = self.top();
        c.fill(0, top, SIDE, h - top - STATUS_H, ui::BACK);
        c.fill(SIDE - 1, top, 1, h - top - STATUS_H, ui::BAR);
        for (k, row) in self.side_rows().into_iter().enumerate() {
            let y = top + 6 + k as i32 * SIDE_ROW;
            if y + SIDE_ROW > h - STATUS_H {
                break;
            }
            match &row {
                Side::Heading(t) => c.text(10, y + 6, t, ui::DIM),
                _ => {
                    let path = Self::side_path(&row).unwrap_or_default();
                    if path == dir {
                        c.fill(4, y, SIDE - 9, SIDE_ROW, ui::ACCENT);
                    }
                    let (label, kind) = match &row {
                        Side::Place(n, _, k) => (n.clone(), *k),
                        Side::Bookmark(p) => (p.file_name().map_or("/".into(), |n| n.to_string_lossy().into_owned()), Kind::Folder),
                        Side::Stick(s) => (format!("USB {}", s), Kind::Other),
                        Side::Heading(_) => unreachable!(),
                    };
                    if matches!(row, Side::Stick(_)) || (kind == Kind::Other && path == Path::new("/")) {
                        drive(c, 14, y + 3);
                    } else {
                        icon(c, 14, y + 3, kind, 1);
                    }
                    let room = if matches!(row, Side::Stick(_)) { SIDE - 72 } else { SIDE - 50 };
                    c.text(40, y + 4, &ui::clip(&label, (room / gw) as usize), ui::TEXT);
                    if matches!(row, Side::Stick(_)) {
                        // Eject: a triangle on a bar.
                        let ex = SIDE - 24;
                        for k in 0..5 {
                            c.fill(ex + 5 - k, y + 6 + k, 2 * k + 2, 1, ui::TEXT);
                        }
                        c.fill(ex, y + 13, 12, 2, ui::TEXT);
                    }
                }
            }
        }
        // The toolbar.
        c.fill(0, 0, w, TOOL_H, ui::BAR);
        c.fill(0, TOOL_H - 1, w, 1, ui::BACK);
        let t = self.toolbar();
        let can = [!self.tab().past.is_empty(), !self.tab().future.is_empty(), dir.parent().is_some(), true];
        for (k, r) in t.nav.iter().enumerate() {
            ui::button(c, *r, "", ui::BUTTON);
            let colour = if can[k] { ui::TEXT } else { ui::DIM };
            match k {
                0 => arrow(c, *r, -1, colour),
                1 => arrow(c, *r, 1, colour),
                2 => arrow(c, *r, 0, colour),
                _ => house(c, *r, colour),
            }
        }
        match &self.typing {
            Typing::Location(text) => {
                let r = t.path;
                c.fill(r.x, r.y + 2, r.w, r.h - 4, ui::FIELD);
                c.fill(r.x, r.y + r.h - 4, r.w, 2, ui::ACCENT);
                let shown: String = format!("{}_", text);
                let room = ((r.w - 12) / gw).max(4) as usize;
                let tail: String = shown.chars().skip(shown.chars().count().saturating_sub(room)).collect();
                c.text(r.x + 6, r.y + 6, &tail, ui::TEXT);
            }
            _ => {
                let rects = self.crumb_rects();
                let last = rects.len().saturating_sub(1);
                for (k, (r, name, _)) in rects.into_iter().enumerate() {
                    ui::button(c, r, &ui::clip(&name, ((r.w - 12) / gw).max(1) as usize), if k == last { ui::ACCENT } else { ui::BUTTON });
                }
            }
        }
        if let Some(r) = t.search {
            c.fill(r.x, r.y, r.w, r.h, ui::FIELD);
            let focused = matches!(self.typing, Typing::Search);
            if focused {
                c.fill(r.x, r.y + r.h - 2, r.w, 2, ui::ACCENT);
            }
            let text = &self.tab().search;
            let shown = if text.is_empty() && !focused { "Search".to_string() } else { format!("{}{}", text, if focused { "_" } else { "" }) };
            c.text(r.x + 6, r.y + 4, &ui::clip(&shown, ((r.w - 12) / gw) as usize), if text.is_empty() && !focused { ui::DIM } else { ui::TEXT });
        }
        for (k, r) in t.views.iter().enumerate() {
            let on = [View::Icons, View::List, View::Compact][k] == self.view;
            ui::button(c, *r, "", if on { ui::ACCENT } else { ui::BUTTON });
            let (x, y) = (r.x + 8, r.y + 7);
            match k {
                0 => {
                    for (a, b) in [(0, 0), (8, 0), (0, 8), (8, 8)] {
                        c.fill(x + a, y + b, 6, 6, ui::TEXT);
                    }
                }
                1 => {
                    for b in [0, 5, 10] {
                        c.fill(x, y + b, 14, 2, ui::TEXT);
                    }
                }
                _ => {
                    for (a, b) in [(0, 0), (0, 5), (0, 10), (8, 0), (8, 5), (8, 10)] {
                        c.fill(x + a, y + b, 6, 2, ui::TEXT);
                    }
                }
            }
        }
        ui::button(c, t.find, "", if t.search.is_some() { ui::ACCENT } else { ui::BUTTON });
        // A magnifying glass.
        let (gx, gy) = (t.find.x + 8, t.find.y + 6);
        c.fill(gx + 2, gy, 6, 2, ui::TEXT);
        c.fill(gx + 2, gy + 8, 6, 2, ui::TEXT);
        c.fill(gx, gy + 2, 2, 6, ui::TEXT);
        c.fill(gx + 8, gy + 2, 2, 6, ui::TEXT);
        for k in 0..5 {
            c.fill(gx + 9 + k, gy + 9 + k, 2, 2, ui::TEXT);
        }
        // The status bar with the zoom.
        let sy = h - STATUS_H;
        c.fill(0, sy, w, STATUS_H, ui::BAR);
        let status = match &self.typing {
            Typing::Rename(..) => "Type the new name, then Enter (Esc cancels)".to_string(),
            Typing::Location(_) => "Type a folder, then Enter (Esc cancels)".to_string(),
            _ => self.status(),
        };
        c.text(10, sy + 5, &ui::clip(&status, ((w - 160) / gw).max(4) as usize), ui::TEXT);
        let [minus, plus] = self.zoom_rects();
        c.text(minus.x + 7, sy + 5, "-", ui::TEXT);
        c.text(plus.x + 7, sy + 5, "+", ui::TEXT);
        let (tx, tw) = (minus.x + minus.w + 6, plus.x - minus.x - minus.w - 12);
        c.fill(tx, sy + 12, tw, 2, ui::BUTTON);
        let knob = tx + (self.zoom - 1) * (tw - 8) / 3;
        c.fill(knob, sy + 7, 8, 12, ui::TEXT);
        // Menus and dialogs on top.
        if let (Some(r), Some(p)) = (self.popup_rect(), &self.popup) {
            c.fill(r.x - 1, r.y - 1, r.w + 2, r.h + 2, ui::BUTTON);
            c.fill(r.x, r.y, r.w, r.h, ui::BACK);
            let mut y = r.y + 4;
            for item in &p.items {
                match item {
                    Some(d) => {
                        c.text(r.x + 12, y + 3, &d.label(self), ui::TEXT);
                        y += MENU_ROW;
                    }
                    None => {
                        c.fill(r.x + 8, y + 4, r.w - 16, 1, ui::BUTTON);
                        y += 9;
                    }
                }
            }
        }
        if let Some(lines) = &self.properties {
            let r = Rect { x: w / 2 - 210, y: h / 2 - 120, w: 420, h: 240 };
            c.fill(r.x - 1, r.y - 1, r.w + 2, r.h + 2, ui::BUTTON);
            c.fill(r.x, r.y, r.w, r.h, ui::BACK);
            c.fill(r.x, r.y, r.w, 30, ui::BAR);
            c.text(r.x + 14, r.y + 7, "Properties", ui::TEXT);
            for (i, line) in lines.iter().enumerate() {
                c.text(r.x + 14, r.y + 42 + i as i32 * (GLYPH_H + 5), &ui::clip(line, ((r.w - 28) / gw) as usize), ui::TEXT);
            }
            c.text(r.x + 14, r.y + r.h - 24, "click or Esc to close", ui::DIM);
        }
        self.draw_drop(c);
    }

    fn modifiers(&mut self, mods: u32) {
        self.mods = mods;
    }

    fn motion(&mut self, x: i32, y: i32) {
        self.drag_motion(x, y);
    }

    fn release(&mut self, _x: i32, _y: i32) {
        self.drag_release();
    }

    fn take_drag(&mut self) -> Option<Vec<(String, Vec<u8>)>> {
        Files::take_drag(self)
    }

    fn drag_done(&mut self) {
        Files::drag_done(self);
    }

    fn drag_over(&mut self, x: i32, y: i32, mimes: &[String]) -> Option<String> {
        self.drop_over(x, y, mimes)
    }

    fn drag_left(&mut self) {
        self.drop_left();
    }

    fn dropped(&mut self, x: i32, y: i32, _mime: &str, data: &[u8], moving: bool) {
        self.drop_in(x, y, data, moving);
    }

    fn key(&mut self, p: Press) {
        let bytes = bytes_for(p.code, p.mods, p.locked, false);
        let (ctrl, shift, alt) = (p.mods & 4 != 0, p.mods & 1 != 0, p.mods & 8 != 0);
        if self.properties.take().is_some() || (self.popup.take().is_some() && bytes == [0x1b]) {
            return;
        }
        if !matches!(self.typing, Typing::None) {
            // Ctrl+F leaves the search, or moves into it; other Ctrl keys still work.
            if !(ctrl && matches!(p.code, 33 | 38 | 20 | 17)) {
                return self.typed(&bytes, ctrl && p.code == 47);
            }
            if matches!(self.typing, Typing::Search) && p.code == 33 {
                self.typing = Typing::None;
                return;
            }
            self.typing = Typing::None;
        }
        self.message.clear();
        if ctrl {
            match p.code {
                46 => self.act(Do::Copy),
                45 => self.act(Do::Cut),
                47 => self.act(Do::Paste),
                30 => self.act(Do::SelectAll),
                35 => self.act(Do::Hidden),
                38 => self.typing = Typing::Location(self.dir().display().to_string()),
                33 => self.typing = Typing::Search,
                20 => self.new_tab(self.dir()),
                17 => self.close_tab(self.active),
                15 => self.switch((self.active + if shift { self.tabs.len() - 1 } else { 1 }) % self.tabs.len()),
                32 => self.act(Do::AddBookmark(self.dir())),
                49 if shift => self.act(Do::NewFolder),
                2 => self.view = View::Icons,
                3 => self.view = View::List,
                4 => self.view = View::Compact,
                13 | 78 => self.set_zoom(1),
                12 | 74 => self.set_zoom(-1),
                11 => self.zoom = 2,
                _ => {}
            }
            self.follow();
            return;
        }
        if alt {
            match p.code {
                105 => self.back(),
                106 => self.forward(),
                103 => self.up(),
                102 => self.go(self.home.clone(), true),
                _ => {}
            }
            return;
        }
        let columns = self.columns();
        let last = self.entries.len().saturating_sub(1);
        let cursor = self.tab().cursor;
        let to = match p.code {
            103 => Some(cursor.saturating_sub(columns)),
            108 => Some((cursor + columns).min(last)),
            105 => Some(cursor.saturating_sub(1)),
            106 => Some((cursor + 1).min(last)),
            104 => Some(cursor.saturating_sub(columns * self.rows_shown())),
            109 => Some((cursor + columns * self.rows_shown()).min(last)),
            102 => Some(0),
            107 => Some(last),
            _ => None,
        };
        if let Some(to) = to {
            self.tab_mut().cursor = to;
            if !shift {
                self.chosen.clear();
            }
            if !self.entries.is_empty() {
                self.chosen.insert(to);
            }
            self.follow();
            return;
        }
        match (p.code, bytes.as_slice()) {
            (28, _) | (96, _) => self.act(Do::Open),
            (14, _) => self.up(),
            (60, _) => self.act(Do::Rename),
            (63, _) => self.reload(),
            (111, _) if shift || self.in_trash() => self.act(Do::Delete),
            (111, _) => self.act(Do::Trash),
            (1, _) => {
                self.chosen.clear();
                if let Some(f) = self.finder.as_ref().filter(|f| f.running()) {
                    f.stop();
                } else if !self.tab().search.is_empty() {
                    self.tab_mut().search.clear();
                    self.reload();
                }
            }
            (_, [b]) if b.is_ascii_graphic() => {
                // Typing a letter jumps to the next name that starts with it.
                let want = (*b as char).to_ascii_lowercase();
                let n = self.entries.len();
                if let Some(i) = (1..=n).map(|k| (cursor + k) % n).find(|&i| self.entries[i].name.to_lowercase().starts_with(want)) {
                    self.select_only(i);
                }
            }
            _ => {}
        }
    }

    fn click(&mut self, x: i32, y: i32, double: bool) {
        if self.properties.take().is_some() {
            return;
        }
        if self.popup.is_some() {
            let chosen = self.popup_hit(x, y);
            self.popup = None;
            if let Some(d) = chosen {
                self.act(d);
            }
            return;
        }
        let typing_search = matches!(self.typing, Typing::Search);
        if !typing_search {
            self.typing = Typing::None;
        }
        self.message.clear();
        if y < TOOL_H {
            let t = self.toolbar();
            if let Some(k) = t.nav.iter().position(|r| r.has(x, y)) {
                self.typing = Typing::None;
                return match k {
                    0 => self.back(),
                    1 => self.forward(),
                    2 => self.up(),
                    _ => self.go(self.home.clone(), true),
                };
            }
            if let Some(k) = t.views.iter().position(|r| r.has(x, y)) {
                self.view = [View::Icons, View::List, View::Compact][k];
                // Chosen by hand: it stays after a search too.
                self.view_before = None;
                self.tab_mut().top = 0;
                return self.follow();
            }
            if t.find.has(x, y) {
                if t.search.is_some() {
                    self.typing = Typing::None;
                    self.tab_mut().search.clear();
                    self.reload();
                } else {
                    self.typing = Typing::Search;
                }
                return;
            }
            if t.search.is_some_and(|r| r.has(x, y)) {
                self.typing = Typing::Search;
                return;
            }
            self.typing = Typing::None;
            if let Some((_, _, path)) = self.crumb_rects().into_iter().find(|(r, _, _)| r.has(x, y)) {
                return self.go(path, true);
            }
            if t.path.has(x, y) {
                // The empty part of the path bar: type a place.
                self.typing = Typing::Location(self.dir().display().to_string());
            }
            return;
        }
        if typing_search {
            self.typing = Typing::None;
        }
        if self.tabs.len() > 1 && y < TOOL_H + TAB_H {
            if let Some(i) = self.tab_rects().iter().position(|r| r.has(x, y)) {
                let r = self.tab_rects()[i];
                if x >= r.x + r.w - 24 {
                    self.close_tab(i);
                } else {
                    self.switch(i);
                }
            }
            return;
        }
        if y >= self.size.1 - STATUS_H {
            let [minus, plus] = self.zoom_rects();
            if minus.has(x, y) {
                self.set_zoom(-1);
            } else if plus.has(x, y) {
                self.set_zoom(1);
            }
            return;
        }
        if x < SIDE {
            let Some(row) = self.side_at(y) else { return };
            let Some(path) = Self::side_path(&row) else { return };
            if matches!(row, Side::Stick(_)) && x >= SIDE - 30 {
                self.eject(&path);
            } else {
                self.go(path, true);
            }
            return;
        }
        self.click_content(x, y, double);
    }

    fn menu(&mut self, x: i32, y: i32) {
        (self.properties, self.typing) = (None, Typing::None);
        self.popup = None;
        if y < self.top() || y >= self.size.1 - STATUS_H {
            return;
        }
        let items = if x < SIDE {
            match self.side_at(y) {
                Some(Side::Bookmark(p)) => vec![Some(Do::Go(p.clone())), Some(Do::OpenTab(p.clone())), None, Some(Do::RemoveBookmark(p))],
                Some(Side::Stick(s)) => {
                    let p = Path::new("/media").join(s);
                    vec![Some(Do::Go(p.clone())), Some(Do::OpenTab(p.clone())), None, Some(Do::Eject(p))]
                }
                Some(row @ Side::Place(..)) => {
                    let p = Self::side_path(&row).unwrap_or_default();
                    vec![Some(Do::Go(p.clone())), Some(Do::OpenTab(p.clone())), Some(Do::AddBookmark(p))]
                }
                _ => return,
            }
        } else {
            match self.at(x, y) {
                Some(i) => {
                    if !self.chosen.contains(&i) {
                        self.select_only(i);
                    }
                    self.item_menu(i)
                }
                None => {
                    self.chosen.clear();
                    self.background_menu()
                }
            }
        };
        self.popup = Some(Popup { x, y, items });
    }

    fn scroll(&mut self, steps: i32) {
        self.popup = None;
        if self.mods & 4 != 0 {
            return self.set_zoom(-steps.signum());
        }
        let rows = self.entries.len().div_ceil(self.columns());
        let step = if self.view == View::Icons { 1 } else { 3 };
        let most = rows.saturating_sub(self.rows_shown()) as i64;
        let tab = self.tab_mut();
        tab.top = (tab.top as i64 + (steps * step) as i64).clamp(0, most) as usize;
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn names_are_never_options() {
        let names = ["--directory".to_string(), "-x".to_string(), "a".to_string()];
        assert_eq!(super::archive_operands(&names), ["./--directory", "./-x", "./a"]);
    }

    #[test]
    fn archive_names() {
        assert_eq!(super::archive_name(1, "notes", "tar.gz"), "notes.tar.gz");
        assert_eq!(super::archive_name(1, "Pictures/", "tar.gz"), "Pictures.tar.gz");
        assert_eq!(super::archive_name(3, "a.txt", "tar.gz"), "Archive.tar.gz");
        assert_eq!(super::archive_name(1, "notes", "zip"), "notes.zip");
        assert_eq!(super::archive_name(2, "notes", "zip"), "Archive.zip");
        assert_eq!(super::archive_stem("src.tar.xz"), "src");
        assert_eq!(super::archive_stem("a.TBZ2"), "a");
        assert_eq!(super::archive_stem("photos.zip"), "photos");
        assert_eq!(super::archive_stem("x.tar.zst"), "x");
        assert_eq!(super::archive_stem(".zip"), ".zip");
    }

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
        for n in ["a.zip", "a.tar.xz", "a.TAR.BZ2", "a.tar.zst", "a.txz"] {
            assert_eq!(kind_of(n, false), Kind::Archive, "{}", n);
        }
        assert_eq!(kind_of("README", false), Kind::Text);
        assert_eq!(kind_of("a.bin", false), Kind::Other);
    }

    #[test]
    fn sorting_keeps_folders_first() {
        let e = |name: &str, kind, size, modified| Entry { name: name.into(), kind, size, modified };
        let mut v = vec![e("b.txt", Kind::Text, 5, 3), e("Zeta", Kind::Folder, 0, 1), e("a.png", Kind::Picture, 9, 2), e("alpha", Kind::Folder, 0, 2)];
        sort_entries(&mut v, Sort::Name, false);
        assert_eq!(v.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["alpha", "Zeta", "a.png", "b.txt"]);
        sort_entries(&mut v, Sort::Size, true);
        assert_eq!(v.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["Zeta", "alpha", "a.png", "b.txt"]);
        sort_entries(&mut v, Sort::Modified, true);
        assert_eq!(v.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["alpha", "Zeta", "b.txt", "a.png"]);
        sort_entries(&mut v, Sort::Type, false);
        assert_eq!(v[2].name, "a.png");
    }

    #[test]
    fn path_buttons() {
        let home = Path::new("/data/home/budi");
        let names = |d: &str| crumbs(Path::new(d), home).into_iter().map(|c| c.0).collect::<Vec<_>>();
        assert_eq!(names("/data/home/budi/Documents/x"), ["Home", "Documents", "x"]);
        assert_eq!(names("/data/home/budi"), ["Home"]);
        assert_eq!(names("/etc/ssh"), ["File System", "etc", "ssh"]);
        assert_eq!(names("/"), ["File System"]);
        assert_eq!(crumbs(Path::new("/etc/ssh"), home)[1].1, Path::new("/etc"));
    }

    #[test]
    fn bookmarks_file_round_trip() {
        let home = scratch("marks");
        assert!(load_bookmarks(&home).is_empty());
        let list = vec![PathBuf::from("/data"), PathBuf::from("/media/sda")];
        save_bookmarks(&home, &list).unwrap();
        fs::write(bookmarks_file(&home), "/data\nnot a path\n/media/sda\n").unwrap();
        assert_eq!(load_bookmarks(&home), list);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn shell_quoting_and_types() {
        assert_eq!(quote("/a b/it's"), "'/a b/it'\\''s'");
        assert_eq!(type_label("x.PNG", Kind::Picture), "PNG image");
        assert_eq!(type_label("run.sh", Kind::Text), "Shell script");
        assert_eq!(type_label("a.bin", Kind::Other), "BIN file");
        assert_eq!(type_label("docs", Kind::Folder), "Folder");
    }
}
