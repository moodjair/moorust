//! Bookmarks and history (kept in the profile), and handing downloads to the desktop.

use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;

use url::Url;

const HISTORY: usize = 500;
const FILES: [&str; 22] = ["zip", "gz", "tgz", "xz", "bz2", "zst", "7z", "rar", "tar", "iso", "img", "bin", "exe", "msi", "deb", "rpm", "apk", "pdf", "doc", "docx", "xlsx", "mp4"];

thread_local! {
    static MARKS: RefCell<Option<Vec<(String, String)>>> = const { RefCell::new(None) };
}

fn path(name: &str) -> Option<PathBuf> {
    PathBuf::from("/profile").is_dir().then(|| PathBuf::from("/profile").join(name))
}

/// One `address<TAB>title` per line.
fn read(name: &str) -> Vec<(String, String)> {
    let text = path(name).and_then(|p| fs::read_to_string(p).ok()).unwrap_or_default();
    text.lines().filter_map(|l| l.split_once('\t')).map(|(a, b)| (a.to_string(), b.to_string())).collect()
}

fn write(name: &str, list: &[(String, String)]) {
    if let Some(p) = path(name) {
        let _ = fs::write(p, list.iter().map(|(a, b)| format!("{}\t{}\n", a, b)).collect::<String>());
    }
}

fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(200).collect()
}

fn web(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

pub fn visited(url: &str, title: &str) {
    if !web(url) {
        return;
    }
    let mut list = read("history");
    list.retain(|e| e.0 != url);
    list.push((clean(url), clean(title)));
    let drop = list.len().saturating_sub(HISTORY);
    write("history", &list[drop..]);
}

fn with_marks<T>(f: impl FnOnce(&mut Vec<(String, String)>) -> T) -> T {
    MARKS.with(|m| f(m.borrow_mut().get_or_insert_with(|| read("bookmarks"))))
}

pub fn is_bookmarked(url: &str) -> bool {
    with_marks(|m| m.iter().any(|e| e.0 == url))
}

pub fn toggle_bookmark(url: &str, title: &str) {
    if !web(url) {
        return;
    }
    with_marks(|m| {
        match m.iter().position(|e| e.0 == url) {
            Some(i) => drop(m.remove(i)),
            None => m.push((clean(url), clean(title))),
        }
        write("bookmarks", m);
    });
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// A page listing addresses, as a `data:` URL.
fn page(title: &str, list: impl Iterator<Item = (String, String)>) -> Option<Url> {
    let mut html = format!("<meta charset=utf-8><body style='font-family:sans-serif;margin:30px'><h2>{}</h2>", title);
    let mut empty = true;
    for (url, name) in list {
        let name = if name.is_empty() { &url } else { &name };
        html += &format!("<p><a href=\"{}\">{}</a><br><small>{}</small></p>", escape(&url), escape(name), escape(&url));
        empty = false;
    }
    if empty {
        html += "<p>Nothing here yet.</p>";
    }
    let encoded: String = html.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{:02X}", b) }).collect();
    Url::parse(&format!("data:text/html;charset=utf-8,{}", encoded)).ok()
}

pub fn bookmarks_page() -> Option<Url> {
    page("Bookmarks (Ctrl+D adds or removes one)", with_marks(|m| m.clone()).into_iter())
}

pub fn history_page() -> Option<Url> {
    page("History", read("history").into_iter().rev())
}

pub fn is_download(url: &Url) -> bool {
    let name = url.path().rsplit('/').next().unwrap_or("").to_ascii_lowercase();
    web(url.as_str()) && name.rsplit_once('.').is_some_and(|(_, e)| FILES.contains(&e))
}

/// Send the address to the helper the desktop started for us.
pub fn download(url: &str) -> bool {
    let Some(fd) = std::env::var("DESK_DOWNLOAD_FD").ok().and_then(|v| v.parse::<i32>().ok()) else { return false };
    // SAFETY: sending bytes on the inherited socket.
    web(url) && url.len() < 4096 && unsafe { libc::send(fd, url.as_ptr().cast(), url.len(), libc::MSG_NOSIGNAL) } == url.len() as isize
}
