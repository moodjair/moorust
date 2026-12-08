//! Pure-Rust SNTPv4 client (RFC 4330) over UDP/123.

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::diag::resolve_host_v4;

/// Seconds between NTP epoch (1900-01-01) and Unix epoch (1970-01-01).
const NTP_UNIX_EPOCH_DIFF: u64 = 2_208_988_800;
const DEFAULT_SERVERS: &[&str] = &["pool.ntp.org", "time.cloudflare.com"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NtpReply {
    pub stratum: u8,
    pub server_ip: Ipv4Addr,
    pub unix_secs: u64,
    pub unix_nanos: u32,
    pub offset_ms: i64,
    pub delay_ms: i64,
}

pub fn unix_to_ntp_ts(unix_ns: i128) -> (u32, u32) {
    let total_ns = unix_ns + (NTP_UNIX_EPOCH_DIFF as i128) * 1_000_000_000;
    if total_ns <= 0 {
        return (0, 0);
    }
    let secs = (total_ns / 1_000_000_000) as u32;
    let sub_ns = (total_ns % 1_000_000_000) as u128;
    let frac = ((sub_ns << 32) / 1_000_000_000) as u32;
    (secs, frac)
}

pub fn ntp_ts_to_unix_ns(secs: u32, frac: u32) -> i128 {
    let unix_secs = (secs as i128) - (NTP_UNIX_EPOCH_DIFF as i128);
    let sub_ns = ((frac as i128) * 1_000_000_000) >> 32;
    unix_secs * 1_000_000_000 + sub_ns
}

fn now_unix_ns() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

pub fn build_request(tx_secs: u32, tx_frac: u32) -> [u8; 48] {
    let mut pkt = [0u8; 48];
    pkt[0] = 0x23; // LI=0, VN=4, Mode=3 (client)
    pkt[40..44].copy_from_slice(&tx_secs.to_be_bytes());
    pkt[44..48].copy_from_slice(&tx_frac.to_be_bytes());
    pkt
}

pub fn parse_response(buf: &[u8], t1_ns: i128, t4_ns: i128, server_ip: Ipv4Addr) -> Result<NtpReply, String> {
    if buf.len() < 48 {
        return Err("truncated NTP packet".into());
    }
    let li = (buf[0] >> 6) & 0x03;
    let mode = buf[0] & 0x07;
    let stratum = buf[1];
    if li == 3 {
        return Err("NTP server clock unsynchronized (LI=3)".into());
    }
    if mode != 4 && mode != 5 {
        return Err(format!("unexpected NTP mode {}", mode));
    }
    if stratum == 0 || stratum > 15 {
        return Err(format!("unusable NTP stratum {}", stratum));
    }

    let rx_s = u32::from_be_bytes([buf[32], buf[33], buf[34], buf[35]]);
    let rx_f = u32::from_be_bytes([buf[36], buf[37], buf[38], buf[39]]);
    let tx_s = u32::from_be_bytes([buf[40], buf[41], buf[42], buf[43]]);
    let tx_f = u32::from_be_bytes([buf[44], buf[45], buf[46], buf[47]]);
    if tx_s == 0 && tx_f == 0 {
        return Err("NTP server returned zero transmit timestamp".into());
    }

    let t2_ns = ntp_ts_to_unix_ns(rx_s, rx_f);
    let t3_ns = ntp_ts_to_unix_ns(tx_s, tx_f);

    let offset_ns = ((t2_ns - t1_ns) + (t3_ns - t4_ns)) / 2;
    let delay_ns = (t4_ns - t1_ns) - (t3_ns - t2_ns);
    let adjusted_ns = t4_ns + offset_ns;
    if adjusted_ns < 0 {
        return Err("computed negative Unix time".into());
    }

    Ok(NtpReply {
        stratum,
        server_ip,
        unix_secs: (adjusted_ns / 1_000_000_000) as u64,
        unix_nanos: (adjusted_ns % 1_000_000_000) as u32,
        offset_ms: (offset_ns / 1_000_000) as i64,
        delay_ms: (delay_ns / 1_000_000) as i64,
    })
}

pub fn query(server: &str) -> Result<NtpReply, String> {
    let ip = resolve_host_v4(server)?;
    let sock = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("udp bind: {}", e))?;
    sock.set_read_timeout(Some(Duration::from_secs(3)))
        .map_err(|e| format!("set_read_timeout: {}", e))?;

    let t1_ns = now_unix_ns();
    let (tx_s, tx_f) = unix_to_ntp_ts(t1_ns);
    let req = build_request(tx_s, tx_f);

    sock.send_to(&req, SocketAddrV4::new(ip, 123))
        .map_err(|e| format!("send to {}:123: {}", ip, e))?;

    let mut buf = [0u8; 64];
    let (n, _) = sock
        .recv_from(&mut buf)
        .map_err(|e| format!("no NTP reply from {}:123: {}", ip, e))?;
    let t4_ns = now_unix_ns();

    parse_response(&buf[..n], t1_ns, t4_ns, ip)
}

fn set_system_clock(secs: u64, nanos: u32) -> Result<(), String> {
    let ts = libc::timespec {
        tv_sec: secs as _,
        tv_nsec: nanos as _,
    };
    let rc = unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) };
    if rc != 0 {
        return Err(format!(
            "clock_settime failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

fn format_utc(secs: u64) -> String {
    let days_total = (secs / 86400) as i64;
    let rem = secs % 86400;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;

    // Howard Hinnant civil_from_days algorithm
    let z = days_total + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };

    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC", y, m, d, hh, mm, ss)
}

pub fn run_ntp(args: &[String]) -> Result<(), String> {
    let mut dry_run = false;
    let mut servers = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-q" | "--query" => dry_run = true,
            "-h" | "--help" => {
                println!("usage: ntpdate [-q] [server...]");
                return Ok(());
            }
            s if s.starts_with('-') => {
                return Err(format!("unknown option {}\nusage: ntpdate [-q] [server...]", s));
            }
            s => servers.push(s.to_string()),
        }
    }

    let targets: Vec<&str> = if servers.is_empty() {
        DEFAULT_SERVERS.to_vec()
    } else {
        servers.iter().map(String::as_str).collect()
    };

    let mut last_err = String::from("no NTP servers");
    for srv in targets {
        match query(srv) {
            Ok(rep) => {
                if !dry_run {
                    set_system_clock(rep.unix_secs, rep.unix_nanos)?;
                }
                println!(
                    "[ntp] {} ({}) stratum={} offset={}ms delay={}ms -> {}{}",
                    srv,
                    rep.server_ip,
                    rep.stratum,
                    rep.offset_ms,
                    rep.delay_ms,
                    format_utc(rep.unix_secs),
                    if dry_run { " (dry-run)" } else { "" }
                );
                return Ok(());
            }
            Err(e) => last_err = format!("{}: {}", srv, e),
        }
    }
    Err(last_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_roundtrip() {
        let sample_ns: i128 = 1_796_715_843_500_000_000; // ~2026-12-08
        let (secs, frac) = unix_to_ntp_ts(sample_ns);
        let back = ntp_ts_to_unix_ns(secs, frac);
        assert!((back - sample_ns).abs() < 5);
    }

    #[test]
    fn parse_valid_sntp_reply() {
        let t1 = 1_700_000_000_000_000_000i128;
        let t4 = 1_700_000_000_040_000_000i128; // 40ms RTT
        let (s2, f2) = unix_to_ntp_ts(1_700_000_005_015_000_000i128);
        let (s3, f3) = unix_to_ntp_ts(1_700_000_005_025_000_000i128);
        let mut pkt = [0u8; 48];
        pkt[0] = 0x24; // LI=0, VN=4, Mode=4 (server)
        pkt[1] = 2; // stratum 2
        pkt[32..36].copy_from_slice(&s2.to_be_bytes());
        pkt[36..40].copy_from_slice(&f2.to_be_bytes());
        pkt[40..44].copy_from_slice(&s3.to_be_bytes());
        pkt[44..48].copy_from_slice(&f3.to_be_bytes());

        let rep = parse_response(&pkt, t1, t4, Ipv4Addr::new(1, 2, 3, 4)).unwrap();
        assert_eq!(rep.stratum, 2);
        assert!((rep.offset_ms - 5000).abs() <= 1);
        assert!((rep.delay_ms - 30).abs() <= 1);
    }

    #[test]
    fn format_utc_known_date() {
        assert_eq!(format_utc(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(format_utc(1_700_000_000), "2023-11-14 22:13:20 UTC");
    }
}
