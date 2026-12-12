//! SNTPv4 (RFC 4330) over UDP/123: ask a server, work out how far the clock is off, set it.
//! `svc ntp` (the hourly time service) and `netctl ntpdate` are thin front ends over this.

use std::fs;
use std::net::{ToSocketAddrs, UdpSocket};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const CONF: &str = "/etc/ntp.conf";
pub const DEFAULT_SERVER: &str = "pool.ntp.org";
/// Seconds between the NTP epoch (1900) and the Unix epoch.
const EPOCH_GAP: u64 = 2_208_988_800;

/// What a server said, with the clock offset worked out (seconds to add to the local clock).
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub server: String,
    pub address: std::net::SocketAddr,
    pub stratum: u8,
    pub offset: f64,
    pub delay: f64,
}

/// The servers named by `server NAME` lines; `server none` (alone) means no time sync.
/// With no lines the default pool is used.
pub fn parse_servers(text: &str) -> Vec<String> {
    let listed: Vec<String> = text.lines().filter_map(|l| l.trim().strip_prefix("server ")).map(|s| s.trim().to_string()).collect();
    match listed.as_slice() {
        [] => vec![DEFAULT_SERVER.into()],
        [one] if one == "none" => Vec::new(),
        _ => listed,
    }
}

/// The servers of /etc/ntp.conf (the default pool when there is no file).
pub fn configured_servers() -> Vec<String> {
    parse_servers(&fs::read_to_string(CONF).unwrap_or_default())
}

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

pub fn to_ntp(unix: f64) -> [u8; 8] {
    let seconds = unix.floor();
    let fraction = ((unix - seconds) * 4_294_967_296.0) as u32;
    let mut out = [0u8; 8];
    out[..4].copy_from_slice(&((seconds as u64 + EPOCH_GAP) as u32).to_be_bytes());
    out[4..].copy_from_slice(&fraction.to_be_bytes());
    out
}

pub fn from_ntp(bytes: &[u8]) -> f64 {
    let seconds = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as u64;
    let fraction = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
    // Values before the Unix epoch belong to the era that starts in 2036.
    let seconds = if seconds < EPOCH_GAP { seconds + (1 << 32) } else { seconds };
    (seconds - EPOCH_GAP) as f64 + fraction as f64 / 4_294_967_296.0
}

/// (offset, delay) from a reply to the request stamped `sent` at local time `t1`, received at
/// `t4`; None unless it is a usable answer to that very request.
pub fn analyse(reply: &[u8], sent: &[u8; 8], t1: f64, t4: f64) -> Result<(u8, f64, f64), String> {
    if reply.len() < 48 {
        return Err("truncated reply".into());
    }
    if reply[0] >> 6 == 3 {
        return Err("the server's clock is not synchronised".into());
    }
    if !matches!(reply[0] & 7, 4 | 5) {
        return Err(format!("unexpected mode {}", reply[0] & 7));
    }
    if !(1..16).contains(&reply[1]) {
        return Err(format!("unusable stratum {}", reply[1]));
    }
    if reply[24..32] != sent[..] {
        return Err("the reply is not for our request".into());
    }
    if reply[40..48] == [0; 8] {
        return Err("zero transmit timestamp".into());
    }
    let (t2, t3) = (from_ntp(&reply[32..40]), from_ntp(&reply[40..48]));
    Ok((reply[1], ((t2 - t1) + (t3 - t4)) / 2.0, (t4 - t1) - (t3 - t2)))
}

/// Ask one server (`NAME` or `NAME:PORT`).
pub fn query(server: &str) -> Result<Reply, String> {
    let with_port = if server.contains(':') { server.to_string() } else { format!("{}:123", server) };
    let address = with_port
        .to_socket_addrs()
        .map_err(|e| format!("{}: {}", server, e))?
        .find(|a| a.is_ipv4())
        .ok_or_else(|| format!("{}: no IPv4 address", server))?;
    let socket = UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
    socket.connect(address).map_err(|e| e.to_string())?;
    socket.set_read_timeout(Some(Duration::from_secs(3))).map_err(|e| e.to_string())?;
    let mut request = [0u8; 48];
    request[0] = 0x23; // version 4, client
    let t1 = now();
    let sent = to_ntp(t1);
    request[40..48].copy_from_slice(&sent);
    socket.send(&request).map_err(|e| format!("{}: {}", server, e))?;
    let mut reply = [0u8; 128];
    let n = socket.recv(&mut reply).map_err(|e| format!("{}: no reply: {}", server, e))?;
    let (stratum, offset, delay) = analyse(&reply[..n], &sent, t1, now()).map_err(|e| format!("{}: {}", server, e))?;
    Ok(Reply { server: server.into(), address, stratum, offset, delay })
}

pub fn set_clock(unix: f64) -> Result<(), String> {
    let time = libc::timespec { tv_sec: unix.floor() as _, tv_nsec: ((unix - unix.floor()) * 1e9) as _ };
    // SAFETY: passes a pointer to a live timespec.
    if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &time) } != 0 {
        return Err(format!("cannot set the clock: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

/// Try the servers in order; with `set` the clock is stepped to the first good answer.
pub fn sync(servers: &[String], set: bool) -> Result<Reply, String> {
    let mut last = "no NTP server configured".to_string();
    for server in servers {
        match query(server) {
            Ok(reply) => {
                if set {
                    set_clock(now() + reply.offset)?;
                }
                return Ok(reply);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// "2023-11-14 22:13:20 UTC"
pub fn format_utc(secs: u64) -> String {
    let (days, rem) = ((secs / 86400) as i64, secs % 86400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe as i64 + era * 400 + i64::from(m <= 2);
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC", y, m, d, rem / 3600, rem % 3600 / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(sent: &[u8; 8], t2: f64, t3: f64) -> [u8; 48] {
        let mut reply = [0u8; 48];
        reply[0] = 0x24;
        reply[1] = 2;
        reply[24..32].copy_from_slice(sent);
        reply[32..40].copy_from_slice(&to_ntp(t2));
        reply[40..48].copy_from_slice(&to_ntp(t3));
        reply
    }

    #[test]
    fn timestamps_offset_and_delay() {
        let t = 1_800_000_000.25;
        assert!((from_ntp(&to_ntp(t)) - t).abs() < 1e-6);
        let sent = to_ntp(100.0);
        // Server clock is 899 s ahead, the round trip took 2 s with 0.5 s spent at the server.
        let reply = answer(&sent, 1000.0, 1000.5);
        let (stratum, offset, delay) = analyse(&reply, &sent, 100.0, 102.0).unwrap();
        assert_eq!(stratum, 2);
        assert!((offset - 899.25).abs() < 1e-6, "{}", offset);
        assert!((delay - 1.5).abs() < 1e-6, "{}", delay);
    }

    #[test]
    fn bad_answers_are_refused() {
        let sent = to_ntp(100.0);
        let good = answer(&sent, 1000.0, 1000.0);
        let mut other = good;
        other[24] ^= 1;
        assert!(analyse(&other, &sent, 100.0, 102.0).unwrap_err().contains("not for our request"));
        let mut unsynchronised = good;
        unsynchronised[0] |= 0xc0;
        assert!(analyse(&unsynchronised, &sent, 100.0, 102.0).is_err());
        let mut stratum0 = good;
        stratum0[1] = 0;
        assert!(analyse(&stratum0, &sent, 100.0, 102.0).is_err());
        let mut client_mode = good;
        client_mode[0] = 0x23;
        assert!(analyse(&client_mode, &sent, 100.0, 102.0).is_err());
        let mut no_transmit = good;
        no_transmit[40..48].fill(0);
        assert!(analyse(&no_transmit, &sent, 100.0, 102.0).is_err());
        assert!(analyse(&good[..40], &sent, 100.0, 102.0).is_err());
    }

    #[test]
    fn server_lines() {
        assert_eq!(parse_servers(""), [DEFAULT_SERVER]);
        assert_eq!(parse_servers("# x\nserver a.example\n  server b.example:1234 \n"), ["a.example", "b.example:1234"]);
        assert!(parse_servers("server none\n").is_empty());
    }

    #[test]
    fn utc_dates() {
        assert_eq!(format_utc(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(format_utc(1_700_000_000), "2023-11-14 22:13:20 UTC");
        assert_eq!(format_utc(1_796_715_843), "2026-12-08 07:44:03 UTC");
    }

    /// A server on a local port answers with a clock 10 s ahead; the client finds the offset.
    #[test]
    fn query_against_a_local_server() {
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let mut request = [0u8; 48];
            let (_, from) = server.recv_from(&mut request).unwrap();
            let mut sent = [0u8; 8];
            sent.copy_from_slice(&request[40..48]);
            let reply = answer(&sent, now() + 10.0, now() + 10.0);
            server.send_to(&reply, from).unwrap();
        });
        let reply = query(&format!("127.0.0.1:{}", port)).unwrap();
        handle.join().unwrap();
        assert!((reply.offset - 10.0).abs() < 0.5, "{}", reply.offset);
        assert_eq!(reply.stratum, 2);
        // A dead port gives an error, not a hang (the read times out after 3 s).
        assert!(sync(&[], false).is_err());
    }
}
