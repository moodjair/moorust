//! Keeping a small machine healthy, shared by init (at boot) and `moorust` (on demand):
//! swap, so that running low on memory slows the machine down instead of killing programs,
//! and a look at the ext4 superblock, so that damage after a power cut gets noticed.

pub mod ext4;
pub mod monitor;
pub mod size;
pub mod swap;

/// Seconds since 1970 as "YYYY-MM-DD HH:MM UTC" (the time zone may not be known yet).
pub fn utc(secs: i64) -> String {
    let (days, rest) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // Days to a civil date (Howard Hinnant's algorithm).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{}-{:02}-{:02} {:02}:{:02} UTC", y, m, d, rest / 3600, rest / 60 % 60)
}

#[cfg(test)]
mod tests {
    #[test]
    fn dates() {
        assert_eq!(super::utc(0), "1970-01-01 00:00 UTC");
        assert_eq!(super::utc(1_781_000_000), "2026-06-09 10:13 UTC");
    }
}
