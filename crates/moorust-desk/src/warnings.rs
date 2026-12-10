//! System warnings shown on the desktop: a persistent disk with recorded errors (found by
//! init at boot) and disks filling up (found by svcd every minute). Each is shown once per
//! login, and a disk warning again when it gets worse.

use std::fs;

const FS_WARNING: &str = "/run/moorust/fs-warning";
const DISK_WARNING: &str = "/run/moorust/disk-warning";

#[derive(Default)]
pub struct Warnings {
    fs_shown: bool,
    /// The disk level last shown (90 or 97); 0 when none.
    disk_level: u32,
}

impl Warnings {
    /// What to show now. Nothing while nobody is logged in (or the screen is locked);
    /// a new login gets the warnings again.
    pub fn news(&mut self, logged_in: bool) -> Vec<String> {
        if !logged_in {
            *self = Warnings::default();
            return Vec::new();
        }
        let mut out = Vec::new();
        if !self.fs_shown {
            if let Ok(text) = fs::read_to_string(FS_WARNING) {
                self.fs_shown = true;
                out.push(format!("Disk problem: {}", text.trim()));
            }
        }
        match fs::read_to_string(DISK_WARNING) {
            Ok(text) => {
                let mut lines = text.lines();
                let level = lines.next().and_then(|l| l.trim().parse().ok()).unwrap_or(0);
                if level > self.disk_level {
                    self.disk_level = level;
                    for line in lines {
                        out.push(format!("Disk almost full: {}", line));
                    }
                }
            }
            // Space was freed: a later shortage is news again.
            Err(_) => self.disk_level = 0,
        }
        out
    }
}
