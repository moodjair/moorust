//! What happened during the last boot stays readable after the next one: the kernel's
//! messages are copied to /var/log/kernel.log (the boot before is in kernel.prev.log), and
//! the other logs get a line where each boot begins.

use std::fs;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const KERNEL: &str = "/var/log/kernel.log";
const PREVIOUS: &str = "/var/log/kernel.prev.log";
/// Logs that grow across boots and get a marker.
const MARKED: [&str; 4] = ["/var/log/wifi.log", "/var/log/update.log", "/var/log/svcd.log", "/var/log/bluetooth.log"];

pub struct BootLog {
    started: Instant,
    saved: Option<Instant>,
}

/// UTC, as "YYYY-MM-DD HH:MM:SS" (the time zone is not known this early).
fn stamp() -> String {
    let s = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let (days, secs) = (s.div_euclid(86400), s.rem_euclid(86400));
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{}-{:02}-{:02} {:02}:{:02}:{:02} UTC", y, m, d, secs / 3600, secs / 60 % 60, secs % 60)
}

impl BootLog {
    /// Once /var/log is in place.
    pub fn begin() -> BootLog {
        let _ = fs::create_dir_all("/var/log");
        if fs::metadata(KERNEL).is_ok() {
            let _ = fs::rename(KERNEL, PREVIOUS);
        }
        let line = format!("\n----- boot {} ({}) -----\n", stamp(), fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default().trim());
        for path in MARKED {
            if let Ok(mut f) = fs::OpenOptions::new().append(true).open(path) {
                let _ = std::io::Write::write_all(&mut f, line.as_bytes());
            }
        }
        BootLog { started: Instant::now(), saved: None }
    }

    /// Called often; copies the kernel's messages every 20 seconds at first, then every 5 minutes.
    pub fn tick(&mut self) {
        let every = if self.started.elapsed() < Duration::from_secs(600) { 20 } else { 300 };
        if self.saved.is_some_and(|t| t.elapsed() < Duration::from_secs(every)) {
            return;
        }
        self.saved = Some(Instant::now());
        let mut buf = vec![0u8; 1 << 20];
        // SAFETY: SYSLOG_ACTION_READ_ALL (3) fills at most the given length.
        let n = unsafe { libc::klogctl(3, buf.as_mut_ptr().cast(), buf.len() as i32) };
        if n <= 0 {
            return;
        }
        let temporary = format!("{}.new", KERNEL);
        if fs::write(&temporary, &buf[..n as usize]).is_ok() {
            let _ = fs::rename(temporary, KERNEL);
        }
    }
}
