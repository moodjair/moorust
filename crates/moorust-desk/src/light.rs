//! Screen brightness (the backlight the kernel offers in /sys) and the night light, a warm
//! colour filter the compositor lays over the finished picture.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Where the kernel lists the backlights.
pub const BACKLIGHTS: &str = "/sys/class/backlight";
/// The dimmest the keys and the slider go: many panels are black at zero, and nobody could
/// see to turn them up again.
pub const LOWEST: u32 = 5;
/// The keys and the slider move in steps of this many percent.
pub const STEP: u32 = 5;

/// One backlight: its directory and the value that means full brightness.
#[derive(Clone, Debug, PartialEq)]
pub struct Backlight {
    pub dir: PathBuf,
    pub max: u32,
}

fn read_number(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

impl Backlight {
    /// The backlight to use under `root` (normally [`BACKLIGHTS`]). The firmware's own
    /// interface is the one that works best, then the platform's, then a raw register.
    pub fn find(root: &Path) -> Option<Backlight> {
        let mut found: Vec<(u8, Backlight)> = fs::read_dir(root)
            .ok()?
            .flatten()
            .filter_map(|e| {
                let dir = e.path();
                let max = read_number(&dir.join("max_brightness")).filter(|&m| m > 0)?;
                let rank = match fs::read_to_string(dir.join("type")).unwrap_or_default().trim() {
                    "firmware" => 0,
                    "platform" => 1,
                    _ => 2,
                };
                Some((rank, Backlight { dir, max }))
            })
            .collect();
        // The same choice every time, whatever order the directory lists them in.
        found.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.dir.cmp(&b.1.dir)));
        found.into_iter().next().map(|f| f.1)
    }

    /// The brightness now, in percent.
    pub fn percent(&self) -> Option<u32> {
        read_number(&self.dir.join("brightness")).map(|raw| percent_of(raw, self.max))
    }

    /// Set the brightness in percent (kept between [`LOWEST`] and 100); writing needs root.
    pub fn set_percent(&self, percent: u32) -> io::Result<u32> {
        let percent = percent.clamp(LOWEST, 100);
        fs::write(self.dir.join("brightness"), raw_of(percent, self.max).to_string())?;
        Ok(percent)
    }
}

/// A raw backlight value as a percentage of the most, rounded.
pub fn percent_of(raw: u32, max: u32) -> u32 {
    if max == 0 {
        return 100;
    }
    ((raw.min(max) as u64 * 100 + max as u64 / 2) / max as u64) as u32
}

/// The raw value for a percentage, rounded; never 0 for a percentage above 0, since on a
/// backlight with few levels rounding down could switch the screen off.
pub fn raw_of(percent: u32, max: u32) -> u32 {
    let raw = ((percent.min(100) as u64 * max as u64 + 50) / 100) as u32;
    if percent > 0 { raw.max(1) } else { 0 }
}

/// One step up or down from `percent`, landing on a multiple of [`STEP`] (so that 47 goes to
/// 50 or 45, not 52 or 42), kept between [`LOWEST`] and 100.
pub fn step(percent: u32, up: bool) -> u32 {
    let next = if up { (percent / STEP + 1) * STEP } else { percent.div_ceil(STEP).saturating_sub(1) * STEP };
    next.clamp(LOWEST, 100)
}

/// When the night light is on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Schedule {
    Off,
    Always,
    /// From [`EVENING`] in the evening to its end in the morning.
    Evening,
}

/// The evening schedule, in minutes of the day: 19:00 to 07:00.
pub const EVENING: (u32, u32) = (19 * 60, 7 * 60);
/// How strong the filter is when nothing was chosen, in percent.
pub const STRENGTH: u32 = 50;

impl Schedule {
    /// As saved in the settings: `off`, `always` or `evening`; anything else is off.
    pub fn parse(text: &str) -> Schedule {
        match text.trim() {
            "always" => Schedule::Always,
            "evening" => Schedule::Evening,
            _ => Schedule::Off,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Schedule::Off => "off",
            Schedule::Always => "always",
            Schedule::Evening => "evening",
        }
    }

    /// Whether the filter is on at `minute` of the day (0 to 1439).
    pub fn active(self, minute: u32) -> bool {
        match self {
            Schedule::Off => false,
            Schedule::Always => true,
            Schedule::Evening => within(minute, EVENING.0, EVENING.1),
        }
    }
}

/// Whether `minute` lies in the span from `from` to `to`, which may run over midnight
/// (19:00 to 07:00 holds 23:00 and 03:00, not 12:00). The start is in, the end is not.
pub fn within(minute: u32, from: u32, to: u32) -> bool {
    if from <= to {
        minute >= from && minute < to
    } else {
        minute >= from || minute < to
    }
}

/// "HH:MM" as minutes of the day.
pub fn minute_of(clock: &str) -> Option<u32> {
    let (h, m) = clock.trim().split_once(':')?;
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

/// The night light's colour change: red stays, green and blue are scaled down, blue the
/// most, which is what makes the picture warmer. Factors are out of 256.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Warm {
    green: u32,
    blue: u32,
}

impl Warm {
    /// A filter of `strength` percent: at 100, green keeps about 70 % and blue 30 %.
    pub fn new(strength: u32) -> Warm {
        let s = strength.min(100);
        Warm { green: 256 - s * 80 / 100, blue: 256 - s * 180 / 100 }
    }

    /// One XRGB pixel through the filter.
    #[inline]
    pub fn apply(self, px: u32) -> u32 {
        let g = (((px >> 8) & 0xff) * self.green) >> 8;
        let b = ((px & 0xff) * self.blue) >> 8;
        (px & 0xffff_0000) | (g << 8) | b
    }
}

/// The filter to draw with, from the saved schedule and strength and the time of day;
/// `None` when the night light is off now.
pub fn night_filter(schedule: &str, strength: &str, minute: Option<u32>) -> Option<Warm> {
    let schedule = Schedule::parse(schedule);
    // Without a clock, "evening" cannot be decided: better off than on all day.
    let on = match minute {
        Some(m) => schedule.active(m),
        None => schedule == Schedule::Always,
    };
    on.then(|| Warm::new(strength.trim().parse().unwrap_or(STRENGTH)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_land_on_fives() {
        assert_eq!(step(47, true), 50);
        assert_eq!(step(47, false), 45);
        assert_eq!(step(45, true), 50);
        assert_eq!(step(45, false), 40);
        assert_eq!(step(100, true), 100);
        assert_eq!(step(5, false), LOWEST);
        assert_eq!(step(0, false), LOWEST);
        assert_eq!(step(3, true), 5);
        assert_eq!(step(98, true), 100);
    }

    #[test]
    fn percent_and_raw() {
        assert_eq!(percent_of(0, 255), 0);
        assert_eq!(percent_of(255, 255), 100);
        assert_eq!(percent_of(128, 255), 50);
        assert_eq!(percent_of(900, 255), 100);
        assert_eq!(percent_of(3, 0), 100);
        assert_eq!(raw_of(50, 255), 128);
        assert_eq!(raw_of(100, 96000), 96000);
        // Few levels: 5 % of 7 rounds to 0, which would be black.
        assert_eq!(raw_of(5, 7), 1);
        assert_eq!(raw_of(0, 7), 0);
        for p in (5..=100).step_by(5) {
            assert_eq!(percent_of(raw_of(p, 1000), 1000), p);
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("moorust-light-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn light(root: &Path, name: &str, kind: &str, max: &str, now: &str) {
        let d = root.join(name);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("type"), kind).unwrap();
        fs::write(d.join("max_brightness"), max).unwrap();
        fs::write(d.join("brightness"), now).unwrap();
    }

    #[test]
    fn sysfs_backlights() {
        let root = scratch("sysfs");
        assert_eq!(Backlight::find(&root), None);
        assert_eq!(Backlight::find(&root.join("missing")), None);
        light(&root, "acpi_video0", "firmware\n", "0\n", "0\n"); // a broken one is skipped
        light(&root, "intel_backlight", "raw\n", "96000\n", "48000\n");
        let b = Backlight::find(&root).unwrap();
        assert_eq!((b.dir.file_name().unwrap().to_str().unwrap(), b.max), ("intel_backlight", 96000));
        assert_eq!(b.percent(), Some(50));
        light(&root, "acpi_video1", "firmware\n", "15\n", "15\n");
        let b = Backlight::find(&root).unwrap();
        assert_eq!(b.dir.file_name().unwrap(), "acpi_video1");
        assert_eq!(b.percent(), Some(100));
        assert_eq!(b.set_percent(40).unwrap(), 40);
        assert_eq!(fs::read_to_string(b.dir.join("brightness")).unwrap(), "6");
        assert_eq!(b.set_percent(0).unwrap(), LOWEST);
        assert_eq!(fs::read_to_string(b.dir.join("brightness")).unwrap(), "1");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn warm_colours() {
        let w = Warm::new(100);
        // White turns orange-white, black stays black, red stays red.
        assert_eq!(w.apply(0xffffff), 0xffaf4b);
        assert_eq!(w.apply(0x000000), 0);
        assert_eq!(w.apply(0xff0000), 0xff0000);
        // Nothing at strength 0.
        assert_eq!(Warm::new(0).apply(0x123456), 0x123456);
        // Stronger is warmer: less blue, never more green than blue is lost.
        let half = Warm::new(50).apply(0x808080);
        assert!(half & 0xff < 0x80 && half & 0xff > w.apply(0x808080) & 0xff);
        assert!((half >> 8) & 0xff > half & 0xff);
        // Over 100 is 100.
        assert_eq!(Warm::new(250), w);
    }

    #[test]
    fn schedule_over_midnight() {
        let m = |t: &str| minute_of(t).unwrap();
        let evening = Schedule::parse("evening");
        assert!(evening.active(m("19:00")));
        assert!(evening.active(m("23:59")));
        assert!(evening.active(m("00:00")));
        assert!(evening.active(m("06:59")));
        assert!(!evening.active(m("07:00")));
        assert!(!evening.active(m("12:00")));
        assert!(!evening.active(m("18:59")));
        assert!(Schedule::parse("always").active(m("12:00")));
        assert!(!Schedule::parse("off").active(m("23:00")));
        assert_eq!(Schedule::parse("nonsense"), Schedule::Off);
        // A span within one day.
        assert!(within(600, 540, 1020) && !within(1020, 540, 1020) && !within(100, 540, 1020));
        assert_eq!(minute_of("07:05\n"), Some(425));
        assert_eq!(minute_of("24:00"), None);
        assert_eq!(minute_of(""), None);
        assert_eq!(night_filter("evening", "", Some(m("22:00"))), Some(Warm::new(STRENGTH)));
        assert_eq!(night_filter("evening", "75", Some(m("10:00"))), None);
        assert_eq!(night_filter("always", "75", None), Some(Warm::new(75)));
        assert_eq!(night_filter("evening", "75", None), None);
        for s in [Schedule::Off, Schedule::Always, Schedule::Evening] {
            assert_eq!(Schedule::parse(s.name()), s);
        }
    }
}
