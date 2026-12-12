//! System warnings shown on the desktop: a persistent disk with recorded errors (found by
//! init at boot) and disks filling up (found by svcd every minute). Each is shown once per
//! login, and a disk warning again when it gets worse. The rest (memory, heat, disk errors,
//! WiFi down for long) come from `moorust_health::monitor`, whose thresholds are in
//! /etc/health.conf; those are kept for the next login when nobody is there to read them.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::Instant;

use moorust_health::monitor::{Change, Monitor, Sample, Thresholds};

const LOG: &str = "/var/log/health.log";

const FS_WARNING: &str = "/run/moorust/fs-warning";
const DISK_WARNING: &str = "/run/moorust/disk-warning";
/// Written by `moorust autobackup` when the last run failed (or went to the same disk).
const BACKUP_WARNING: &str = "/run/moorust/backup-warning";

pub struct Warnings {
    fs_shown: bool,
    /// The disk level last shown (90 or 97); 0 when none.
    disk_level: u32,
    /// The backup warning last shown, so that the same one is not shown again.
    backup_shown: String,
    monitor: Monitor,
    started: Instant,
    /// Raised while nobody was logged in.
    pending: Vec<String>,
}

impl Default for Warnings {
    fn default() -> Warnings {
        Warnings { fs_shown: false, disk_level: 0, backup_shown: String::new(), monitor: Monitor::new(Thresholds::load()), started: Instant::now(), pending: Vec::new() }
    }
}

impl Warnings {
    /// Log every change; keep the raised ones until someone can read them.
    fn judge(&mut self, changes: Vec<Change>) {
        for c in changes {
            if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(LOG) {
                let _ = writeln!(f, "{} {}", if c.raised { "warning:" } else { "cleared:" }, c.text);
            }
            if c.raised {
                self.pending.push(c.text);
            }
        }
    }

    /// What to show now. Nothing while nobody is logged in (or the screen is locked);
    /// a new login gets the warnings again.
    pub fn news(&mut self, logged_in: bool, online: bool) -> Vec<String> {
        let sample = Sample::read(Path::new("/"), online);
        let changes = self.monitor.update(self.started.elapsed().as_secs(), &sample);
        self.judge(changes);
        if !logged_in {
            // The next login gets the disk and backup notices again; the monitor goes on.
            (self.fs_shown, self.disk_level, self.backup_shown) = (false, 0, String::new());
            return Vec::new();
        }
        let mut out = std::mem::take(&mut self.pending);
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
        match fs::read_to_string(BACKUP_WARNING) {
            Ok(text) if text.trim() != self.backup_shown => {
                self.backup_shown = text.trim().to_string();
                out.push(self.backup_shown.clone());
            }
            Ok(_) => {}
            Err(_) => self.backup_shown.clear(),
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raised_warnings_wait_for_a_login_and_cleared_ones_are_not_shown() {
        let mut w = Warnings::default();
        w.judge(vec![Change { text: "hot".into(), raised: true }, Change { text: "cool again".into(), raised: false }]);
        assert_eq!(w.pending, ["hot"]);
    }
}
