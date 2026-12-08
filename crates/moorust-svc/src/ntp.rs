//! A small SNTP client that sets the system clock.

use std::fs;
use std::net::{ToSocketAddrs, UdpSocket};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const CONF: &str = "/etc/ntp.conf";
const STATUS: &str = "/run/ntp.status";
const DEFAULT_SERVER: &str = "pool.ntp.org";
/// Seconds between the NTP epoch (1900) and the Unix epoch.
const EPOCH_GAP: u64 = 2_208_988_800;

fn servers() -> Vec<String> {
    let text = fs::read_to_string(CONF).unwrap_or_default();
    let listed: Vec<String> = text
        .lines()
        .filter_map(|l| l.trim().strip_prefix("server "))
        .map(|s| s.trim().to_string())
        .collect();
    match listed.as_slice() {
        [] => vec![DEFAULT_SERVER.into()],
        [one] if one == "none" => Vec::new(),
        _ => listed,
    }
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

fn to_ntp(unix: f64) -> [u8; 8] {
    let seconds = unix.floor();
    let fraction = ((unix - seconds) * 4_294_967_296.0) as u32;
    let mut out = [0u8; 8];
    out[..4].copy_from_slice(&((seconds as u64 + EPOCH_GAP) as u32).to_be_bytes());
    out[4..].copy_from_slice(&fraction.to_be_bytes());
    out
}

fn from_ntp(bytes: &[u8]) -> f64 {
    let seconds = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as u64;
    let fraction = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
    // Values before the Unix epoch belong to the era that starts in 2036.
    let seconds = if seconds < EPOCH_GAP {
        seconds + (1 << 32)
    } else {
        seconds
    };
    (seconds - EPOCH_GAP) as f64 + fraction as f64 / 4_294_967_296.0
}

/// How far the local clock is behind, from a reply to the request stamped `sent`.
fn offset(reply: &[u8], sent: &[u8; 8], t1: f64, t4: f64) -> Option<f64> {
    // A server reply (mode 4) to our own request, from a synchronised clock.
    let valid = reply.len() >= 48
        && reply[0] & 7 == 4
        && reply[0] >> 6 != 3
        && (1..16).contains(&reply[1])
        && reply[24..32] == sent[..]
        && reply[40..48] != [0; 8];
    if !valid {
        return None;
    }
    let (t2, t3) = (from_ntp(&reply[32..40]), from_ntp(&reply[40..48]));
    Some(((t2 - t1) + (t3 - t4)) / 2.0)
}

fn query(server: &str) -> Result<f64, String> {
    let with_port = if server.contains(':') {
        server.to_string()
    } else {
        format!("{}:123", server)
    };
    let address = with_port
        .to_socket_addrs()
        .map_err(|e| format!("{}: {}", server, e))?
        .find(|a| a.is_ipv4())
        .ok_or_else(|| format!("{}: no IPv4 address", server))?;
    let socket = UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
    socket.connect(address).map_err(|e| e.to_string())?;
    socket
        .set_read_timeout(Some(Duration::from_secs(3)))
        .map_err(|e| e.to_string())?;
    let mut request = [0u8; 48];
    request[0] = 0x23; // version 4, client
    let t1 = now();
    let sent = to_ntp(t1);
    request[40..48].copy_from_slice(&sent);
    socket.send(&request).map_err(|e| e.to_string())?;
    let mut reply = [0u8; 128];
    let n = socket
        .recv(&mut reply)
        .map_err(|e| format!("{}: {}", server, e))?;
    offset(&reply[..n], &sent, t1, now()).ok_or_else(|| format!("{}: unusable reply", server))
}

fn set_clock(unix: f64) -> Result<(), String> {
    let time = libc::timespec {
        tv_sec: unix.floor() as _,
        tv_nsec: ((unix - unix.floor()) * 1e9) as _,
    };
    // SAFETY: passes a pointer to a live timespec.
    if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &time) } != 0 {
        return Err(format!("cannot set the clock: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

fn sync(servers: &[String]) -> Result<String, String> {
    let mut last = "no NTP server configured".to_string();
    for server in servers {
        match query(server).and_then(|off| {
            set_clock(now() + off)?;
            Ok(off)
        }) {
            Ok(off) => {
                let message = format!("synchronised with {} (offset {:+.3} s)", server, off);
                let _ = fs::write(STATUS, format!("{}\n", message));
                return Ok(message);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Background task of the supervisor: retry until it works, then once an hour.
pub fn keep_synchronised() {
    loop {
        let wait = match sync(&servers()) {
            Ok(_) => 3600,
            Err(e) => {
                let _ = fs::write(STATUS, format!("not synchronised: {}\n", e));
                30
            }
        };
        thread::sleep(Duration::from_secs(wait));
    }
}

pub fn command(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        None | Some("status") => {
            print!(
                "{}",
                fs::read_to_string(STATUS).unwrap_or_else(|_| "not synchronised yet\n".into())
            );
            Ok(())
        }
        Some("sync") => {
            let chosen = match args.get(1) {
                Some(s) => vec![s.clone()],
                None => servers(),
            };
            println!("ntp: {}", sync(&chosen)?);
            Ok(())
        }
        _ => Err("usage: ntp [status] | ntp sync [server[:port]]".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_and_offset() {
        let t = 1_800_000_000.25;
        assert!((from_ntp(&to_ntp(t)) - t).abs() < 1e-6);
        let sent = to_ntp(100.0);
        let mut reply = [0u8; 48];
        reply[0] = 0x24;
        reply[1] = 2;
        reply[24..32].copy_from_slice(&sent);
        reply[32..40].copy_from_slice(&to_ntp(1000.0));
        reply[40..48].copy_from_slice(&to_ntp(1000.0));
        let off = offset(&reply, &sent, 100.0, 102.0).unwrap();
        assert!((off - 899.0).abs() < 1e-6, "{}", off);
        reply[24] ^= 1;
        assert!(offset(&reply, &sent, 100.0, 102.0).is_none());
    }
}
