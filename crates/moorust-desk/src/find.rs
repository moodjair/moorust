//! Finding files by name below a folder, for the search of the file explorer. The walk
//! runs in a thread of its own so that the window keeps answering while a big tree is read.

use std::collections::VecDeque;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// At most this many are found: more could not be looked through anyway.
pub const LIMIT: usize = 2000;
/// Not files at all but the kernel's views: endless, and reading some of them has effects.
const SKIP: [&str; 3] = ["/proc", "/sys", "/dev"];

/// One thing found: its path from the folder searched ('/' between the parts), whether it
/// is a folder, its size and when it was changed.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub path: String,
    pub dir: bool,
    pub size: u64,
    pub modified: i64,
}

impl Hit {
    /// The name alone, without the folders it is in.
    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }
}

/// The folder a hit's path is in, from the folder searched; empty when it is right there.
pub fn folder_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |p| p.0)
}

/// Look below `root` for names holding `query`, whatever the case, nearest first (folder
/// by folder, each in name order), handing each to `found`, until `limit` are found or
/// `stop` is set. Hidden files and folders are left out unless `hidden`; links are not
/// followed, so that a link to a parent cannot make the walk go round for ever.
/// Returns how many were found.
pub fn walk(root: &Path, query: &str, hidden: bool, limit: usize, stop: &AtomicBool, mut found: impl FnMut(Hit)) -> usize {
    let query = query.to_lowercase();
    if query.is_empty() {
        return 0;
    }
    let mut count = 0;
    let mut todo: VecDeque<(PathBuf, String)> = VecDeque::from([(root.to_path_buf(), String::new())]);
    while let Some((dir, rel)) = todo.pop_front() {
        let Ok(list) = fs::read_dir(&dir) else { continue };
        let mut entries: Vec<fs::DirEntry> = list.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            if stop.load(Ordering::Relaxed) || count >= limit {
                return count;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            if !hidden && name.starts_with('.') {
                continue;
            }
            // The entry's own type: a link to a folder is not a folder here.
            let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
            let path = if rel.is_empty() { name.clone() } else { format!("{}/{}", rel, name) };
            if name.to_lowercase().contains(&query) {
                let meta = e.metadata().ok();
                found(Hit { path: path.clone(), dir: is_dir, size: meta.as_ref().map_or(0, |m| m.len()), modified: meta.map_or(0, |m| m.mtime()) });
                count += 1;
            }
            if is_dir && !SKIP.iter().any(|s| e.path() == Path::new(s)) {
                todo.push_back((e.path(), path));
            }
        }
    }
    count
}

#[derive(Default)]
struct Shared {
    hits: Vec<Hit>,
    done: bool,
}

/// A search running in the background. Dropping it stops the walk.
pub struct Search {
    stop: Arc<AtomicBool>,
    shared: Arc<Mutex<Shared>>,
    /// How many hits were already handed out by `take`.
    taken: usize,
}

impl Search {
    pub fn start(root: PathBuf, query: &str, hidden: bool) -> Search {
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (thread_stop, thread_shared, query) = (stop.clone(), shared.clone(), query.to_string());
        std::thread::spawn(move || {
            walk(&root, &query, hidden, LIMIT, &thread_stop, |hit| {
                if let Ok(mut s) = thread_shared.lock() {
                    s.hits.push(hit);
                }
            });
            if let Ok(mut s) = thread_shared.lock() {
                s.done = true;
            }
        });
        Search { stop, shared, taken: 0 }
    }

    /// What was found since the last call.
    pub fn take(&mut self) -> Vec<Hit> {
        let Ok(s) = self.shared.lock() else { return Vec::new() };
        let new = s.hits[self.taken..].to_vec();
        self.taken = s.hits.len();
        new
    }

    /// Still looking: neither finished nor stopped.
    pub fn running(&self) -> bool {
        !self.stop.load(Ordering::Relaxed) && self.shared.lock().is_ok_and(|s| !s.done)
    }

    /// Stop looking; what was found so far stays.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// Stopped at the limit: there may be more.
    pub fn full(&self) -> bool {
        self.shared.lock().is_ok_and(|s| s.hits.len() >= LIMIT)
    }
}

impl Drop for Search {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("moorust-find-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for dir in ["Docs/Work", "Music", ".cache/report"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        for file in ["Report.txt", "Docs/report-2026.odt", "Docs/Work/final REPORT.pdf", "Music/song.ogg", ".cache/report/x", ".hidden-report"] {
            fs::write(root.join(file), "1234").unwrap();
        }
        root
    }

    fn names(root: &Path, query: &str, hidden: bool, limit: usize) -> Vec<String> {
        let mut out = Vec::new();
        walk(root, query, hidden, limit, &AtomicBool::new(false), |h| out.push(h.path));
        out
    }

    #[test]
    fn finds_by_name_nearest_first() {
        let root = tree("names");
        assert_eq!(names(&root, "report", false, LIMIT), ["Report.txt", "Docs/report-2026.odt", "Docs/Work/final REPORT.pdf"]);
        assert_eq!(names(&root, "REPORT", true, LIMIT), [".hidden-report", "Report.txt", ".cache/report", "Docs/report-2026.odt", "Docs/Work/final REPORT.pdf"]);
        assert_eq!(names(&root, "work", false, LIMIT), ["Docs/Work"]);
        assert!(names(&root, "nothing like it", false, LIMIT).is_empty());
        assert!(names(&root, "", false, LIMIT).is_empty());
        // The limit.
        assert_eq!(names(&root, "o", false, 2).len(), 2);
        // Stopped before it began.
        assert_eq!(walk(&root, "report", false, LIMIT, &AtomicBool::new(true), |_| panic!("stopped")), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hits_know_their_folder() {
        let root = tree("hits");
        let mut hits = Vec::new();
        walk(&root, "final", false, LIMIT, &AtomicBool::new(false), |h| hits.push(h));
        assert_eq!(hits.len(), 1);
        assert_eq!((hits[0].name(), folder_of(&hits[0].path), hits[0].dir, hits[0].size), ("final REPORT.pdf", "Docs/Work", false, 4));
        let top = Hit { path: "Report.txt".into(), dir: false, size: 0, modified: 0 };
        assert_eq!((top.name(), folder_of(&top.path)), ("Report.txt", ""));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn links_are_not_followed() {
        let root = tree("links");
        std::os::unix::fs::symlink(&root, root.join("Docs/loop")).unwrap();
        // Found by its name, but not walked into: the tree is not found again below it.
        assert_eq!(names(&root, "song", false, LIMIT), ["Music/song.ogg"]);
        assert_eq!(names(&root, "loop", false, LIMIT), ["Docs/loop"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn in_the_background() {
        let root = tree("thread");
        let mut s = Search::start(root.clone(), "report", false);
        let mut got = Vec::new();
        for _ in 0..500 {
            got.extend(s.take());
            if !s.running() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        got.extend(s.take());
        assert!(!s.running() && !s.full());
        assert_eq!(got.len(), 3);
        assert!(s.take().is_empty());
        s.stop();
        assert!(!s.running());
        let _ = fs::remove_dir_all(&root);
    }
}
