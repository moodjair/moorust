//! What the panel opens and knows by itself: the calendar, the volume, the battery, and
//! finding an entry of the menu by typing.

use std::process::Command;

pub const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
pub const DAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];

fn leap(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

pub fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        2 if leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Day of the week, 0 for Monday (Sakamoto's method).
pub fn weekday(year: i32, month: u32, day: u32) -> u32 {
    const T: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let y = if month < 3 { year - 1 } else { year };
    let sunday_first = (y + y / 4 - y / 100 + y / 400 + T[month as usize - 1] + day as i32).rem_euclid(7);
    ((sunday_first + 6) % 7) as u32
}

/// Six weeks of a month, Monday first; `None` for the days of the months around it.
pub fn month_grid(year: i32, month: u32) -> [Option<u32>; 42] {
    let mut grid = [None; 42];
    let first = weekday(year, month, 1) as usize;
    for d in 1..=days_in_month(year, month) {
        grid[first + d as usize - 1] = Some(d);
    }
    grid
}

/// One month on: `step` is +1 or -1.
pub fn next_month(year: i32, month: u32, step: i32) -> (i32, u32) {
    let index = year * 12 + month as i32 - 1 + step;
    (index.div_euclid(12), (index.rem_euclid(12) + 1) as u32)
}

/// Today in local time: year, month, day.
pub fn today() -> (i32, u32, u32) {
    // SAFETY: time and localtime_r only fill what they are given.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return (1970, 1, 1);
        }
        (tm.tm_year + 1900, tm.tm_mon as u32 + 1, tm.tm_mday as u32)
    }
}

/// "Thursday, 10 December 2026".
pub fn long_date(year: i32, month: u32, day: u32) -> String {
    format!("{}, {} {} {}", DAYS[weekday(year, month, day) as usize], day, MONTHS[month as usize - 1], year)
}

/// The entries whose label holds every word typed, in their order; all of them for nothing typed.
pub fn filter(labels: &[&str], query: &str) -> Vec<usize> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    labels.iter().enumerate().filter(|(_, l)| { let l = l.to_lowercase(); words.iter().all(|w| l.contains(w.as_str())) }).map(|(i, _)| i).collect()
}

/// The first battery: its charge in percent and whether it is charging.
pub fn battery() -> Option<(u32, bool)> {
    let dir = std::fs::read_dir("/sys/class/power_supply").ok()?.flatten().map(|e| e.path()).find(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("BAT")))?;
    let level = std::fs::read_to_string(dir.join("capacity")).ok()?.trim().parse::<u32>().ok()?;
    let status = std::fs::read_to_string(dir.join("status")).unwrap_or_default();
    Some((level.min(100), matches!(status.trim(), "Charging" | "Full")))
}

/// The volume as `sound volume` tells it: percent and muted.
pub fn volume() -> Option<(u32, bool)> {
    let out = Command::new("/bin/sound").arg("volume").stderr(std::process::Stdio::null()).output().ok()?;
    parse_volume(&String::from_utf8_lossy(&out.stdout))
}

fn parse_volume(text: &str) -> Option<(u32, bool)> {
    let (level, rest) = text.trim().split_once('%')?;
    Some((level.trim().parse().ok()?, rest.contains("muted")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar() {
        assert_eq!(weekday(2026, 12, 10), 3); // a Thursday
        assert_eq!(weekday(2000, 1, 1), 5); // a Saturday
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(1900, 2), 28);
        assert_eq!(days_in_month(2000, 2), 29);
        let g = month_grid(2026, 12);
        assert_eq!(g[0], None); // December 2026 begins on a Tuesday
        assert_eq!(g[1], Some(1));
        assert_eq!(g[31], Some(31));
        assert_eq!(g[32], None);
        assert_eq!(next_month(2026, 12, 1), (2027, 1));
        assert_eq!(next_month(2027, 1, -1), (2026, 12));
        assert_eq!(long_date(2026, 12, 10), "Thursday, 10 December 2026");
    }

    #[test]
    fn menu_filter() {
        let labels = ["Web browser", "File explorer", "Text editor", "Terminal", "Midnight Commander"];
        assert_eq!(filter(&labels, ""), vec![0, 1, 2, 3, 4]);
        assert_eq!(filter(&labels, "ter"), vec![3]);
        assert_eq!(filter(&labels, "TEXT"), vec![2]);
        assert_eq!(filter(&labels, "e  r"), vec![0, 1, 2, 3, 4]);
        assert!(filter(&labels, "zzz").is_empty());
    }

    #[test]
    fn volume_text() {
        assert_eq!(parse_volume("70%\n"), Some((70, false)));
        assert_eq!(parse_volume("35% muted"), Some((35, true)));
        assert_eq!(parse_volume("no"), None);
    }
}
