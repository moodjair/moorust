//! Warnings for the desktop: memory exhausted, too hot, the system disk reporting errors,
//! WiFi down for long. (Disks filling up are found by svcd, which uses the same thresholds.)
//!
//! Every limit is in `Thresholds`, which `/etc/health.conf` can change; the defaults are
//! meant to stay quiet. A warning is given once when its condition has held for its hold time
//! and not again until the condition has cleared (with some margin, so that a value that
//! hovers around its limit does not repeat itself).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

pub const CONF: &str = "/etc/health.conf";

#[derive(Clone, Debug, PartialEq)]
pub struct Thresholds {
    /// A filesystem this full (percent of what programs can use) is "almost full" ...
    pub disk_full: u64,
    /// ... and this full is "nearly out of space".
    pub disk_critical: u64,
    /// Memory is exhausted when what is available (free and cache that can be dropped,
    /// plus unused swap) is under this percent of the RAM ...
    pub memory_free_percent: u64,
    /// ... for this many seconds.
    pub memory_seconds: u64,
    /// Degrees Celsius of the hottest sensor ...
    pub temperature: u64,
    /// ... for this many seconds.
    pub temperature_seconds: u64,
    /// A saved WiFi network and no connection at all for this many minutes.
    pub wifi_minutes: u64,
    /// Master switch: `warnings=off` silences everything here.
    pub enabled: bool,
}

impl Default for Thresholds {
    fn default() -> Thresholds {
        Thresholds { disk_full: 90, disk_critical: 97, memory_free_percent: 5, memory_seconds: 120, temperature: 90, temperature_seconds: 60, wifi_minutes: 10, enabled: true }
    }
}

impl Thresholds {
    /// `key=value` lines; unknown or bad ones are ignored, so a typo cannot break the desktop.
    pub fn parse(text: &str) -> Thresholds {
        let mut t = Thresholds::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else { continue };
            let (key, value) = (key.trim(), value.trim());
            let number = value.parse::<u64>().ok();
            match (key, number) {
                ("disk-full", Some(n)) if (50..=99).contains(&n) => t.disk_full = n,
                ("disk-critical", Some(n)) if (50..=100).contains(&n) => t.disk_critical = n,
                ("memory-free", Some(n)) if (1..=50).contains(&n) => t.memory_free_percent = n,
                ("memory-seconds", Some(n)) if n <= 3600 => t.memory_seconds = n,
                ("temperature", Some(n)) if (40..=120).contains(&n) => t.temperature = n,
                ("temperature-seconds", Some(n)) if n <= 3600 => t.temperature_seconds = n,
                ("wifi-minutes", Some(n)) if (1..=1440).contains(&n) => t.wifi_minutes = n,
                ("warnings", _) => t.enabled = value != "off",
                _ => {}
            }
        }
        if t.disk_critical <= t.disk_full {
            t.disk_critical = (t.disk_full + 1).min(100);
        }
        t
    }

    pub fn load() -> Thresholds {
        Thresholds::parse(&fs::read_to_string(CONF).unwrap_or_default())
    }
}

/// What was measured at one moment.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sample {
    pub mem_total_kb: u64,
    pub mem_available_kb: u64,
    pub swap_total_kb: u64,
    pub swap_free_kb: u64,
    pub hottest: Option<u64>,
    /// Errors the system disk's drivers and filesystem have counted since boot.
    pub disk_errors: u64,
    /// A WiFi network is saved and there is a WiFi adapter.
    pub wifi_expected: bool,
    /// Some link carries traffic (WiFi connected or a cable).
    pub online: bool,
}

pub fn meminfo(text: &str) -> (u64, u64, u64, u64) {
    let get = |key: &str| text.lines().find_map(|l| l.strip_prefix(key)?.split_whitespace().next()?.parse::<u64>().ok()).unwrap_or(0);
    (get("MemTotal:"), get("MemAvailable:"), get("SwapTotal:"), get("SwapFree:"))
}

/// Millidegrees from the sensors, as the hottest whole degrees.
fn hottest(base: &Path) -> Option<u64> {
    let mut best: Option<u64> = None;
    let mut look = |path: std::path::PathBuf| {
        if let Some(milli) = fs::read_to_string(path).ok().and_then(|t| t.trim().parse::<i64>().ok()) {
            // Sensors that are missing report nonsense such as -274000 or 0.
            if milli > 1000 && milli < 200_000 {
                best = Some(best.map_or(milli as u64 / 1000, |b| b.max(milli as u64 / 1000)));
            }
        }
    };
    for entry in fs::read_dir(base.join("sys/class/thermal")).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with("thermal_zone") {
            look(entry.path().join("temp"));
        }
    }
    for hwmon in fs::read_dir(base.join("sys/class/hwmon")).into_iter().flatten().flatten() {
        for f in fs::read_dir(hwmon.path()).into_iter().flatten().flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            if name.starts_with("temp") && name.ends_with("_input") {
                look(f.path());
            }
        }
    }
    best
}

/// ext4's own error count plus the I/O errors that SCSI/SATA/USB disks count.
fn disk_errors(base: &Path) -> u64 {
    let mut total = 0;
    for e in fs::read_dir(base.join("sys/fs/ext4")).into_iter().flatten().flatten() {
        total += fs::read_to_string(e.path().join("errors_count")).ok().and_then(|t| t.trim().parse::<u64>().ok()).unwrap_or(0);
    }
    for e in fs::read_dir(base.join("sys/block")).into_iter().flatten().flatten() {
        let text = fs::read_to_string(e.path().join("device/ioerr_cnt")).unwrap_or_default();
        total += u64::from_str_radix(text.trim().trim_start_matches("0x"), 16).unwrap_or(0);
    }
    total
}

impl Sample {
    /// Read from `base` (`/` on the machine); `online` is what the panel knows of the link.
    pub fn read(base: &Path, online: bool) -> Sample {
        let (mem_total_kb, mem_available_kb, swap_total_kb, swap_free_kb) = meminfo(&fs::read_to_string(base.join("proc/meminfo")).unwrap_or_default());
        let has_wifi = fs::read_dir(base.join("sys/class/net")).into_iter().flatten().flatten().any(|e| e.path().join("wireless").exists() || e.path().join("phy80211").exists());
        let saved = fs::read_to_string(base.join("etc/wifi.conf")).is_ok_and(|t| t.lines().any(|l| !l.trim().is_empty() && !l.starts_with('#')));
        Sample { mem_total_kb, mem_available_kb, swap_total_kb, swap_free_kb, hottest: hottest(base), disk_errors: disk_errors(base), wifi_expected: has_wifi && saved, online }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Memory,
    Temperature,
    Wifi,
}

#[derive(Default)]
struct Condition {
    /// Since when it has been bad (seconds on the caller's clock).
    since: Option<u64>,
    active: bool,
}

/// A warning that was raised, or the end of one (for the log; only raised ones are shown).
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub text: String,
    pub raised: bool,
}

pub struct Monitor {
    pub limits: Thresholds,
    conditions: BTreeMap<Kind, Condition>,
    /// Disk errors counted when we first looked, and what was already reported.
    baseline: Option<u64>,
    reported_errors: u64,
}

impl Monitor {
    pub fn new(limits: Thresholds) -> Monitor {
        Monitor { limits, conditions: BTreeMap::new(), baseline: None, reported_errors: 0 }
    }

    /// Judge one condition. `bad` starts the clock; `good` (clearly fine) clears it; between
    /// the two nothing changes, which is what stops a hovering value from repeating itself.
    fn judge(&mut self, kind: Kind, now: u64, bad: bool, good: bool, hold: u64, text: impl FnOnce() -> String, clear: &str) -> Option<Change> {
        let c = self.conditions.entry(kind).or_default();
        if bad {
            let since = *c.since.get_or_insert(now);
            if !c.active && now.saturating_sub(since) >= hold {
                c.active = true;
                return Some(Change { text: text(), raised: true });
            }
        } else if good {
            c.since = None;
            if c.active {
                c.active = false;
                return Some(Change { text: clear.to_string(), raised: false });
            }
        }
        None
    }

    /// `now` is seconds on any steady clock.
    pub fn update(&mut self, now: u64, s: &Sample) -> Vec<Change> {
        let mut out = Vec::new();
        if !self.limits.enabled {
            return out;
        }
        let l = self.limits.clone();
        if s.mem_total_kb > 0 {
            // Swap that is still unused is room too, so a machine that is merely using its
            // swap is not "exhausted": only when both are nearly gone.
            let room = s.mem_available_kb + s.swap_free_kb;
            let percent = room * 100 / s.mem_total_kb;
            let exhausted = percent < l.memory_free_percent;
            let recovered = percent >= l.memory_free_percent * 2;
            out.extend(self.judge(Kind::Memory, now, exhausted, recovered, l.memory_seconds, || format!("Memory is almost exhausted: {} MB left. Close programs you do not need", s.mem_available_kb / 1024), "Memory is available again"));
        }
        if let Some(t) = s.hottest {
            out.extend(self.judge(Kind::Temperature, now, t >= l.temperature, t + 5 <= l.temperature, l.temperature_seconds, || format!("The computer is very hot ({} C). Check the fans and the air vents", t), "The temperature is back to normal"));
        }
        if s.wifi_expected {
            let hold = l.wifi_minutes * 60;
            out.extend(self.judge(Kind::Wifi, now, !s.online, s.online, hold, || format!("No network for {} minutes (WiFi is not connected)", l.wifi_minutes), "The network is back"));
        } else {
            self.conditions.remove(&Kind::Wifi);
        }
        // Disk errors only ever grow: one warning per boot for the first, and another if
        // there are many more later.
        let base = *self.baseline.get_or_insert(s.disk_errors);
        let new = s.disk_errors.saturating_sub(base);
        if new > 0 && (self.reported_errors == 0 || new >= self.reported_errors.saturating_mul(10)) {
            self.reported_errors = new;
            out.push(Change { text: format!("The system disk reported {} error(s). Back up your files and check the disk", new), raised: true });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Sample {
        Sample { mem_total_kb: 8_000_000, mem_available_kb: 4_000_000, swap_total_kb: 4_000_000, swap_free_kb: 4_000_000, hottest: Some(50), online: true, ..Sample::default() }
    }

    fn texts(c: Vec<Change>) -> Vec<String> {
        c.into_iter().filter(|c| c.raised).map(|c| c.text).collect()
    }

    #[test]
    fn defaults_are_quiet_and_one_place() {
        let t = Thresholds::default();
        assert_eq!((t.disk_full, t.disk_critical, t.temperature, t.wifi_minutes, t.memory_free_percent), (90, 97, 90, 10, 5));
        let mut m = Monitor::new(t);
        // A normal machine says nothing, however long it runs.
        for now in (0..10_000).step_by(5) {
            assert!(m.update(now, &sample()).is_empty());
        }
    }

    #[test]
    fn parse_ignores_nonsense() {
        let t = Thresholds::parse("temperature=80\nwifi-minutes=3\nmemory-free=abc\ndisk-full=5\nwarnings=on\nnoise\n");
        assert_eq!((t.temperature, t.wifi_minutes, t.memory_free_percent, t.disk_full), (80, 3, 5, 90));
        assert!(!Thresholds::parse("warnings=off").enabled);
        let t = Thresholds::parse("disk-full=95\ndisk-critical=90");
        assert!(t.disk_critical > t.disk_full);
    }

    #[test]
    fn a_warning_comes_once_after_its_hold_and_again_only_after_it_cleared() {
        let mut m = Monitor::new(Thresholds::default());
        let hot = Sample { hottest: Some(95), ..sample() };
        // Hot, but not for long enough yet: nothing (a short spike is not news).
        assert!(m.update(0, &hot).is_empty());
        assert!(m.update(30, &hot).is_empty());
        let first = texts(m.update(60, &hot));
        assert_eq!(first.len(), 1);
        assert!(first[0].contains("95 C"));
        // It stays hot for an hour: no repeats.
        for now in (65..3600).step_by(5) {
            assert!(m.update(now, &hot).is_empty());
        }
        // Dropping just under the limit is not "cleared" (hysteresis) ...
        assert!(m.update(3600, &Sample { hottest: Some(88), ..sample() }).is_empty());
        assert!(m.update(3605, &hot).is_empty());
        // ... but cooling down properly is, and the next time it is news again.
        let cleared = m.update(3610, &Sample { hottest: Some(60), ..sample() });
        assert_eq!(cleared.len(), 1);
        assert!(!cleared[0].raised);
        assert!(m.update(3700, &hot).is_empty());
        assert_eq!(texts(m.update(3760, &hot)).len(), 1);
    }

    #[test]
    fn memory_counts_swap_and_wants_a_while() {
        let mut m = Monitor::new(Thresholds::default());
        // Using swap is fine while there is room left in it.
        let swapping = Sample { mem_available_kb: 100_000, swap_free_kb: 3_000_000, ..sample() };
        for now in (0..600).step_by(5) {
            assert!(m.update(now, &swapping).is_empty());
        }
        let out = Sample { mem_available_kb: 100_000, swap_free_kb: 100_000, ..sample() };
        assert!(m.update(1000, &out).is_empty());
        assert!(m.update(1100, &out).is_empty());
        assert_eq!(texts(m.update(1120, &out)).len(), 1);
        assert!(m.update(1130, &out).is_empty());
    }

    #[test]
    fn wifi_must_be_expected_and_down_for_long() {
        let mut m = Monitor::new(Thresholds::default());
        let down = Sample { wifi_expected: true, online: false, ..sample() };
        // No saved network or no adapter: never a warning.
        let unexpected = Sample { online: false, ..sample() };
        for now in (0..2000).step_by(10) {
            assert!(m.update(now, &unexpected).is_empty());
        }
        assert!(m.update(2000, &down).is_empty());
        // A short outage that ends is silent.
        assert!(m.update(2300, &Sample { online: true, ..down.clone() }).is_empty());
        assert!(m.update(2400, &down).is_empty());
        assert!(m.update(2900, &down).is_empty());
        assert_eq!(texts(m.update(3000, &down)).len(), 1);
        assert!(m.update(3100, &down).is_empty());
        let back = m.update(3200, &Sample { online: true, ..down.clone() });
        assert!(!back[0].raised);
    }

    #[test]
    fn disk_errors_are_counted_from_the_first_look() {
        let mut m = Monitor::new(Thresholds::default());
        let old = Sample { disk_errors: 3, ..sample() };
        assert!(m.update(0, &old).is_empty());
        assert!(m.update(5, &old).is_empty());
        let worse = Sample { disk_errors: 4, ..sample() };
        assert_eq!(texts(m.update(10, &worse)).len(), 1);
        assert!(m.update(15, &Sample { disk_errors: 6, ..sample() }).is_empty());
        assert_eq!(texts(m.update(20, &Sample { disk_errors: 40, ..sample() })).len(), 1);
    }

    #[test]
    fn the_switch_silences_everything() {
        let mut m = Monitor::new(Thresholds::parse("warnings=off"));
        let hot = Sample { hottest: Some(110), ..sample() };
        assert!(m.update(0, &hot).is_empty() && m.update(1000, &hot).is_empty());
    }

    #[test]
    fn reads_the_files_it_knows() {
        let base = std::env::temp_dir().join(format!("monitor-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        for d in ["proc", "etc", "sys/class/thermal/thermal_zone0", "sys/class/thermal/thermal_zone1", "sys/class/hwmon/hwmon0", "sys/class/net/wlan0/wireless", "sys/fs/ext4/nvme0n1p5", "sys/block/sda/device"] {
            fs::create_dir_all(base.join(d)).unwrap();
        }
        fs::write(base.join("proc/meminfo"), "MemTotal:  8000000 kB\nMemFree: 1 kB\nMemAvailable: 2000000 kB\nSwapTotal: 100 kB\nSwapFree: 50 kB\n").unwrap();
        fs::write(base.join("sys/class/thermal/thermal_zone0/temp"), "47000\n").unwrap();
        fs::write(base.join("sys/class/thermal/thermal_zone1/temp"), "-274000\n").unwrap();
        fs::write(base.join("sys/class/hwmon/hwmon0/temp1_input"), "71500\n").unwrap();
        fs::write(base.join("etc/wifi.conf"), "# saved\nnetwork Home psk x\n").unwrap();
        fs::write(base.join("sys/fs/ext4/nvme0n1p5/errors_count"), "2\n").unwrap();
        fs::write(base.join("sys/block/sda/device/ioerr_cnt"), "0x3\n").unwrap();
        let s = Sample::read(&base, false);
        assert_eq!((s.mem_total_kb, s.mem_available_kb, s.swap_free_kb), (8_000_000, 2_000_000, 50));
        assert_eq!(s.hottest, Some(71));
        assert!(s.wifi_expected && !s.online);
        assert_eq!(s.disk_errors, 5);
        let _ = fs::remove_dir_all(&base);
    }
}
