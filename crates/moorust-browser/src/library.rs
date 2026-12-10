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
    // How often each site was opened, for the new tab page.
    let mut visits = read("visits");
    let count = visits.iter().position(|e| e.0 == url).map_or(0, |i| visits.remove(i).1.split('\t').next().and_then(|n| n.parse::<u32>().ok()).unwrap_or(0));
    visits.push((clean(url), format!("{}\t{}", count + 1, clean(title))));
    let drop = visits.len().saturating_sub(HISTORY);
    write("visits", &visits[drop..]);
}

/// The most visited addresses with their titles, most first.
pub fn top_sites(most: usize) -> Vec<(String, String)> {
    let mut list: Vec<(u32, String, String)> = read("visits")
        .into_iter()
        .map(|(url, rest)| {
            let (n, title) = rest.split_once('\t').unwrap_or((&rest, ""));
            (n.parse().unwrap_or(0), url, title.to_string())
        })
        .collect();
    list.sort_by(|a, b| b.0.cmp(&a.0));
    list.into_iter().take(most).map(|(_, u, t)| (u, t)).collect()
}

pub fn history() -> Vec<(String, String)> {
    read("history")
}

pub fn bookmarks() -> Vec<(String, String)> {
    with_marks(|m| m.clone())
}

pub fn remove_bookmark(url: &str) {
    with_marks(|m| {
        m.retain(|e| e.0 != url);
        write("bookmarks", m);
    });
}

pub fn clear_history() {
    write("history", &[]);
    write("visits", &[]);
}

/// A setting kept in the profile, or `default`.
pub fn setting(key: &str, default: &str) -> String {
    read("settings").into_iter().find(|e| e.0 == key).map_or(default.to_string(), |e| e.1)
}

pub fn set_setting(key: &str, value: &str) {
    let mut list = read("settings");
    list.retain(|e| e.0 != key);
    list.push((key.to_string(), clean(value)));
    write("settings", &list);
}

/// The files in the downloads folder, newest first: name and size.
pub fn downloaded() -> Vec<(String, u64)> {
    let mut list: Vec<(std::time::SystemTime, String, u64)> = fs::read_dir("/downloads")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            m.is_file().then(|| (m.modified().unwrap_or(std::time::UNIX_EPOCH), e.file_name().to_string_lossy().into_owned(), m.len()))
        })
        .collect();
    list.sort_by(|a, b| b.0.cmp(&a.0));
    list.into_iter().map(|(_, n, s)| (n, s)).collect()
}

/// What the download helper reported since the last look: (finished, file name) for each.
pub fn download_news() -> Vec<(bool, String)> {
    let Some(fd) = std::env::var("DESK_DOWNLOAD_FD").ok().and_then(|v| v.parse::<i32>().ok()) else { return Vec::new() };
    let mut out = Vec::new();
    let mut buffer = [0u8; 600];
    loop {
        // SAFETY: receiving into the buffer, without waiting.
        let n = unsafe { libc::recv(fd, buffer.as_mut_ptr().cast(), buffer.len(), libc::MSG_DONTWAIT) };
        if n <= 0 {
            return out;
        }
        let text = String::from_utf8_lossy(&buffer[..n as usize]).into_owned();
        match text.split_once('\t') {
            Some(("done", name)) => out.push((true, name.to_string())),
            Some(("failed", name)) => out.push((false, name.to_string())),
            _ => {}
        }
    }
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
