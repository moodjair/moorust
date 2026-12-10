//! Sizes as people type them: "2G", "512M", "1.5G", "50%".

/// An amount of swap: a share of the memory or a fixed size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Amount {
    Percent(u32),
    Bytes(u64),
}

/// "2G", "512M", "1.5g", "64MiB", "4096" -> bytes. K, M, G and T are powers of 1024, as in
/// `free -h` and `df -h`, so that what was asked for is what those then show.
pub fn parse_bytes(text: &str) -> Option<u64> {
    let text = text.trim();
    let split = text.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    if number.is_empty() || number.matches('.').count() > 1 {
        return None;
    }
    let unit = unit.trim().to_ascii_uppercase();
    let unit = unit.trim_end_matches("IB").trim_end_matches('B');
    let shift = match unit {
        "" => 0,
        "K" => 10,
        "M" => 20,
        "G" => 30,
        "T" => 40,
        _ => return None,
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    let whole: u64 = if whole.is_empty() { 0 } else { whole.parse().ok()? };
    let mut bytes = whole.checked_shl(shift).filter(|b| b >> shift == whole)?;
    // Fractions in whole units only make sense for K and up; "1.5" bytes is refused.
    if !fraction.is_empty() {
        if shift == 0 || fraction.len() > 6 {
            return None;
        }
        let digits: u64 = fraction.parse().ok()?;
        let scale = 10u64.pow(fraction.len() as u32);
        bytes = bytes.checked_add((digits << shift) / scale)?;
    }
    Some(bytes)
}

/// "50%" or a size.
pub fn parse_amount(text: &str) -> Option<Amount> {
    match text.trim().strip_suffix('%') {
        Some(p) => p.trim().parse().ok().filter(|p| (1..=200).contains(p)).map(Amount::Percent),
        None => parse_bytes(text).filter(|&b| b > 0).map(Amount::Bytes),
    }
}

/// Bytes the way `free -h` shows them: "1.5G", "512M", "0B".
pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 || value >= 10.0 || value.fract() < 0.05 {
        format!("{:.0}{}", value, UNITS[unit])
    } else {
        format!("{:.1}{}", value, UNITS[unit])
    }
}

/// Bytes in the largest unit that holds them exactly, for settings files: "2G", "1536M".
pub fn exact(bytes: u64) -> String {
    for (shift, unit) in [(40, "T"), (30, "G"), (20, "M"), (10, "K")] {
        if bytes != 0 && bytes.is_multiple_of(1 << shift) {
            return format!("{}{}", bytes >> shift, unit);
        }
    }
    bytes.to_string()
}

/// As written in the settings, read back to the same amount.
impl std::fmt::Display for Amount {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Amount::Percent(p) => write!(f, "{}%", p),
            Amount::Bytes(b) => f.write_str(&exact(*b)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes() {
        assert_eq!(parse_bytes("4096"), Some(4096));
        assert_eq!(parse_bytes("2G"), Some(2 << 30));
        assert_eq!(parse_bytes("2g"), Some(2 << 30));
        assert_eq!(parse_bytes("512M"), Some(512 << 20));
        assert_eq!(parse_bytes("64MiB"), Some(64 << 20));
        assert_eq!(parse_bytes("64MB"), Some(64 << 20));
        assert_eq!(parse_bytes("1.5G"), Some(3 << 29));
        assert_eq!(parse_bytes(".5K"), Some(512));
        assert_eq!(parse_bytes(" 8 G "), Some(8 << 30));
        for bad in ["", "G", "1.5", "1.2.3G", "2X", "-1G", "99999999999T", "1.0000001G"] {
            assert_eq!(parse_bytes(bad), None, "{}", bad);
        }
    }

    #[test]
    fn amounts() {
        assert_eq!(parse_amount("50%"), Some(Amount::Percent(50)));
        assert_eq!(parse_amount("25 %"), Some(Amount::Percent(25)));
        assert_eq!(parse_amount("1G"), Some(Amount::Bytes(1 << 30)));
        assert_eq!(parse_amount("0%"), None);
        assert_eq!(parse_amount("300%"), None);
        assert_eq!(parse_amount("0"), None);
        assert_eq!(Amount::Percent(50).to_string(), "50%");
    }

    #[test]
    fn shown() {
        assert_eq!(human(0), "0B");
        assert_eq!(human(1000), "1000B");
        assert_eq!(human(2 << 30), "2G");
        assert_eq!(human(3 << 29), "1.5G");
        assert_eq!(human(128 << 20), "128M");
        assert_eq!(human(8 << 30), "8G");
        assert_eq!(exact(3 << 29), "1536M");
        assert_eq!(exact(2 << 30), "2G");
        assert_eq!(exact(1000), "1000");
        assert_eq!(parse_bytes(&exact(12345 << 10)), Some(12345 << 10));
    }
}
