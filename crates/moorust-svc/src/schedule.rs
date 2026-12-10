//! When a timed service runs: `every 90m`, `at 02:00,14:30` or a crontab line.
//!
//! Times are local (the zone in /etc/TZ). Crontab fields are minute, hour, day of month,
//! month and day of week, with `*`, `*/n`, `a-b`, `a-b/n`, lists, and names (`mon`, `jan`).
//! As in cron, when both day fields are restricted a day matching either one counts.

use std::fs;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// Where the last start of each timed service is kept (persistent, so that a run missed
/// while the machine was off can be made up once it is back).
pub const STATE_DIR: &str = "/var/log/timers";

#[derive(Clone, Debug, PartialEq)]
pub enum Schedule {
    Every(u64),
    /// Any of these crontab lines (`at 02:00,14:30` is two).
    Cron(Vec<Cron>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Cron {
    minute: u64,
    hour: u32,
    day: u32,
    month: u16,
    weekday: u8,
    /// Day of month or day of week was given (the cron "either" rule needs to know).
    day_set: bool,
    weekday_set: bool,
}

/// A broken-down local time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Local {
    pub minute: u32,
    pub hour: u32,
    pub day: u32,
    pub month: u32,
    pub weekday: u32,
}

const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

/// `90`, `90s`, `15m`, `2h`, `1d`, `1w`, also combined: `1h30m`.
pub fn duration(text: &str) -> Result<u64, String> {
    let bad = || format!("bad interval '{}' (examples: 30s, 15m, 1h30m, 1d)", text);
    let (mut total, mut number) = (0u64, String::new());
    for c in text.chars() {
        if c.is_ascii_digit() {
            number.push(c);
            continue;
        }
        let n: u64 = number.parse().map_err(|_| bad())?;
        number.clear();
        total += n * match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86400,
            'w' => 604800,
            _ => return Err(bad()),
        };
    }
    if !number.is_empty() {
        total += number.parse::<u64>().map_err(|_| bad())?;
    }
    if total < 10 {
        return Err(format!("interval '{}' is too short (10 seconds at least)", text));
    }
    Ok(total)
}

fn field(text: &str, low: u32, high: u32, names: &[&str]) -> Result<u64, String> {
    let bad = || format!("bad crontab field '{}'", text);
    let value = |s: &str| -> Result<u32, String> {
        let lower = s.to_ascii_lowercase();
        if let Some(i) = names.iter().position(|n| *n == lower) {
            return Ok(i as u32 + low);
        }
        let v: u32 = s.parse().map_err(|_| bad())?;
        // Sunday is 0 or 7.
        let v = if high == 6 && v == 7 { 0 } else { v };
        if v < low || v > high {
            return Err(bad());
        }
        Ok(v)
    };
    let mut bits = 0u64;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => (r, s.parse::<u32>().ok().filter(|s| *s > 0).ok_or_else(bad)?),
            None => (part, 1),
        };
        let (a, b) = match range {
            "*" => (low, high),
            r => match r.split_once('-') {
                Some((a, b)) => (value(a)?, value(b)?),
                // `5/15` means from 5 to the end, every 15.
                None if step > 1 => (value(r)?, high),
                None => (value(r)?, value(r)?),
            },
        };
        if a > b {
            return Err(bad());
        }
        let mut v = a;
        while v <= b {
            bits |= 1 << v;
            v += step;
        }
    }
    Ok(bits)
}

impl Cron {
    pub fn parse(text: &str) -> Result<Cron, String> {
        let text = match text.trim() {
            "@hourly" => "0 * * * *",
            "@daily" | "@midnight" => "0 0 * * *",
            "@weekly" => "0 0 * * 0",
            "@monthly" => "0 0 1 * *",
            "@yearly" | "@annually" => "0 0 1 1 *",
            t => t,
        };
        let f: Vec<&str> = text.split_whitespace().collect();
        if f.len() != 5 {
            return Err(format!("a crontab line has 5 fields (minute hour day month weekday), not '{}'", text));
        }
        Ok(Cron {
            minute: field(f[0], 0, 59, &[])?,
            hour: field(f[1], 0, 23, &[])? as u32,
            day: field(f[2], 1, 31, &[])? as u32,
            month: field(f[3], 1, 12, &MONTHS)? as u16,
            weekday: field(f[4], 0, 6, &DAYS)? as u8,
            day_set: f[2] != "*",
            weekday_set: f[4] != "*",
        })
    }

    pub fn matches(&self, t: &Local) -> bool {
        let day = self.day & (1 << t.day) != 0;
        let weekday = self.weekday & (1 << t.weekday) != 0;
        let day_ok = match (self.day_set, self.weekday_set) {
            (true, true) => day || weekday,
            _ => day && weekday,
        };
        self.minute & (1 << t.minute) != 0 && self.hour & (1 << t.hour) != 0 && self.month & (1 << t.month) != 0 && day_ok
    }
}

/// `at 02:00,14:30`: one crontab line per time.
fn at(text: &str) -> Result<Vec<Cron>, String> {
    text.split(',')
        .map(|t| {
            let bad = || format!("bad time '{}' (use HH:MM)", t.trim());
            let (h, m) = t.trim().split_once(':').ok_or_else(bad)?;
            let (h, m): (u32, u32) = (h.parse().map_err(|_| bad())?, m.parse().map_err(|_| bad())?);
            if h > 23 || m > 59 {
                return Err(bad());
            }
            Cron::parse(&format!("{} {} * * *", m, h))
        })
        .collect()
}

impl Schedule {
    /// The text kept in the service file: `every 1h`, `at 02:00` or `cron */5 * * * *`.
    pub fn parse(text: &str) -> Result<Schedule, String> {
        let (kind, rest) = text.trim().split_once(char::is_whitespace).ok_or_else(|| format!("bad schedule '{}'", text))?;
        match kind {
            "every" => Ok(Schedule::Every(duration(rest.trim())?)),
            "at" => Ok(Schedule::Cron(at(rest)?)),
            "cron" => Ok(Schedule::Cron(vec![Cron::parse(rest)?])),
            _ => Err(format!("bad schedule '{}'", text)),
        }
    }

    /// The first start after `after` (seconds since the epoch), given the zone offset.
    pub fn next(&self, after: i64, offset: i64) -> Option<i64> {
        match self {
            Schedule::Every(n) => Some(after + *n as i64),
            Schedule::Cron(lines) => {
                // Minute by minute for up to a year and a bit; a few hundred thousand checks.
                let mut t = (after.div_euclid(60) + 1) * 60;
                for _ in 0..(60 * 24 * 370) {
                    let here = local(t, offset);
                    if lines.iter().any(|c| c.matches(&here)) {
                        return Some(t);
                    }
                    t += 60;
                }
                None
            }
        }
    }
}

/// Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

pub fn local(t: i64, offset: i64) -> Local {
    let s = t + offset;
    let days = s.div_euclid(86400);
    let secs = s.rem_euclid(86400);
    let (_, month, day) = civil(days);
    Local { minute: (secs / 60 % 60) as u32, hour: (secs / 3600) as u32, day, month, weekday: (days + 4).rem_euclid(7) as u32 }
}

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// The local zone's offset from UTC in seconds, as `date` (which knows /etc/TZ) reports it.
pub fn zone_offset() -> i64 {
    let out = Command::new("/bin/date").arg("+%z").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    parse_offset(&out).unwrap_or(0)
}

fn parse_offset(text: &str) -> Option<i64> {
    let (sign, digits) = match text.as_bytes().first()? {
        b'+' => (1, &text[1..]),
        b'-' => (-1, &text[1..]),
        _ => return None,
    };
    if digits.len() != 4 {
        return None;
    }
    let h: i64 = digits[..2].parse().ok()?;
    let m: i64 = digits[2..].parse().ok()?;
    Some(sign * (h * 3600 + m * 60))
}

/// Local time as text, for `service timers` and statuses.
pub fn show(t: i64, offset: i64) -> String {
    let s = t + offset;
    let (y, mo, d) = civil(s.div_euclid(86400));
    let secs = s.rem_euclid(86400);
    format!("{}-{:02}-{:02} {:02}:{:02}", y, mo, d, secs / 3600, secs / 60 % 60)
}

pub fn last_path(name: &str) -> String {
    format!("{}/{}.last", STATE_DIR, name)
}

/// Last start and its result: "START RESULT…".
pub fn last(name: &str) -> Option<(i64, String)> {
    let text = fs::read_to_string(last_path(name)).ok()?;
    let (t, rest) = text.trim().split_once(' ').unwrap_or((text.trim(), ""));
    Some((t.parse().ok()?, rest.to_string()))
}

pub fn record(name: &str, start: i64, result: &str) {
    let _ = fs::create_dir_all(STATE_DIR);
    let _ = fs::write(last_path(name), format!("{} {}\n", start, result));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(y: i64, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
        // Inverse of civil, enough for tests.
        let mut days = 0;
        while civil(days).0 < y || (civil(days).0 == y && (civil(days).1, civil(days).2) < (mo, d)) {
            days += 1;
        }
        days * 86400 + i64::from(h) * 3600 + i64::from(mi) * 60
    }

    #[test]
    fn intervals() {
        assert_eq!(duration("90").unwrap(), 90);
        assert_eq!(duration("15m").unwrap(), 900);
        assert_eq!(duration("1h30m").unwrap(), 5400);
        assert_eq!(duration("1d").unwrap(), 86400);
        assert!(duration("5s").is_err());
        assert!(duration("1x").is_err());
    }

    #[test]
    fn calendar() {
        let x = t(2026, 12, 10, 15, 41);
        assert_eq!(local(x, 0), Local { minute: 41, hour: 15, day: 10, month: 12, weekday: 4 });
        assert_eq!(show(x, 7 * 3600), "2026-12-10 22:41");
        assert_eq!(parse_offset("+0700"), Some(25200));
        assert_eq!(parse_offset("-0130"), Some(-5400));
    }

    #[test]
    fn crontab() {
        let s = Schedule::parse("cron */5 * * * *").unwrap();
        let x = t(2026, 12, 10, 15, 41);
        assert_eq!(s.next(x, 0), Some(t(2026, 12, 10, 15, 45)));
        // Daily at 02:00 local time in UTC+7 is 19:00 UTC the day before.
        let s = Schedule::parse("at 02:00").unwrap();
        assert_eq!(s.next(x, 7 * 3600), Some(t(2026, 12, 10, 19, 0)));
        // Mondays and the 1st: either one (cron rule).
        let s = Schedule::parse("cron 0 9 1 * mon").unwrap();
        assert_eq!(s.next(x, 0), Some(t(2026, 12, 14, 9, 0)));
        let s = Schedule::parse("cron 30 8 * jan-mar mon-fri").unwrap();
        assert_eq!(s.next(x, 0), Some(t(2027, 1, 1, 8, 30)));
        assert_eq!(Schedule::parse("cron @hourly").unwrap().next(x, 0), Some(t(2026, 12, 10, 16, 0)));
        assert!(Schedule::parse("cron 61 * * * *").is_err());
        assert!(Schedule::parse("cron * * *").is_err());
        let s = Schedule::parse("at 14:30,02:00").unwrap();
        assert_eq!(s.next(x, 0), Some(t(2026, 12, 11, 2, 0)));
        assert!(Schedule::parse("at 25:00").is_err());
        assert_eq!(Schedule::parse("every 1h").unwrap().next(x, 0), Some(x + 3600));
    }
}
