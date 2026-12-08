//! `netstat`, `ss` and `arp` built on /proc/net/*.

use std::collections::HashMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::ip::read_arp;

#[derive(Clone, Debug)]
pub struct Sock {
    pub proto: &'static str,
    pub local: (IpAddr, u16),
    pub remote: (IpAddr, u16),
    pub state: u8,
    pub txq: u32,
    pub rxq: u32,
    pub inode: u64,
}

const TCP_LISTEN: u8 = 0x0a;

fn parse_addr(s: &str) -> Option<(IpAddr, u16)> {
    let (a, p) = s.split_once(':')?;
    let port = u16::from_str_radix(p, 16).ok()?;
    let ip = match a.len() {
        8 => {
            let v = u32::from_str_radix(a, 16).ok()?;
            IpAddr::V4(Ipv4Addr::from(v.swap_bytes()))
        }
        32 => {
            let mut b = [0u8; 16];
            for w in 0..4 {
                let v = u32::from_str_radix(&a[w * 8..w * 8 + 8], 16).ok()?;
                b[w * 4..w * 4 + 4].copy_from_slice(&v.swap_bytes().to_be_bytes());
            }
            IpAddr::V6(Ipv6Addr::from(b))
        }
        _ => return None,
    };
    Some((ip, port))
}

fn parse_proc(path: &str, proto: &'static str) -> Vec<Sock> {
    let txt = fs::read_to_string(path).unwrap_or_default();
    txt.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() < 10 {
                return None;
            }
            let (tx, rx) = f[4].split_once(':')?;
            Some(Sock {
                proto,
                local: parse_addr(f[1])?,
                remote: parse_addr(f[2])?,
                state: u8::from_str_radix(f[3], 16).ok()?,
                txq: u32::from_str_radix(tx, 16).ok()?,
                rxq: u32::from_str_radix(rx, 16).ok()?,
                inode: f[9].parse().ok()?,
            })
        })
        .collect()
}

/// inode -> (pid, program, fd)
fn inode_owners() -> HashMap<u64, (u32, String, u32)> {
    let mut m = HashMap::new();
    let Ok(rd) = fs::read_dir("/proc") else { return m };
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(fds) = fs::read_dir(format!("/proc/{}/fd", pid)) else { continue };
        let comm = fs::read_to_string(format!("/proc/{}/comm", pid))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "?".into());
        for fd in fds.flatten() {
            if let Ok(t) = fs::read_link(fd.path()) {
                let t = t.to_string_lossy().to_string();
                if let Some(i) = t.strip_prefix("socket:[").and_then(|s| s.strip_suffix(']')) {
                    if let (Ok(i), Some(fdn)) = (i.parse::<u64>(), fd.file_name().to_str().and_then(|s| s.parse::<u32>().ok())) {
                        m.entry(i).or_insert((pid, comm.clone(), fdn));
                    }
                }
            }
        }
    }
    m
}

struct Filter {
    tcp: bool,
    udp: bool,
    listen: bool,
    all: bool,
    pids: bool,
    v4: bool,
    v6: bool,
}

fn collect(f: &Filter) -> Vec<Sock> {
    let mut v = Vec::new();
    if f.tcp {
        if f.v4 { v.extend(parse_proc("/proc/net/tcp", "tcp")); }
        if f.v6 { v.extend(parse_proc("/proc/net/tcp6", "tcp6")); }
    }
    if f.udp {
        if f.v4 { v.extend(parse_proc("/proc/net/udp", "udp")); }
        if f.v6 { v.extend(parse_proc("/proc/net/udp6", "udp6")); }
    }
    v.retain(|s| {
        let is_listen = if s.proto.starts_with("tcp") { s.state == TCP_LISTEN } else { s.state == 7 };
        f.all || (f.listen == is_listen)
    });
    v
}

fn parse_flags(args: &[String], is_ss: bool) -> Result<Filter, String> {
    let mut f = Filter { tcp: false, udp: false, listen: false, all: false, pids: false, v4: false, v6: false };
    for a in args {
        if a == "--listening" { f.listen = true; continue; }
        if a == "--all" { f.all = true; continue; }
        if a == "--tcp" { f.tcp = true; continue; }
        if a == "--udp" { f.udp = true; continue; }
        if a == "--numeric" || a == "--processes" && { f.pids = true; true } { continue; }
        let Some(letters) = a.strip_prefix('-') else {
            return Err(format!("{}: unexpected argument '{}'", if is_ss { "ss" } else { "netstat" }, a));
        };
        for c in letters.chars() {
            match c {
                't' => f.tcp = true,
                'u' => f.udp = true,
                'l' => f.listen = true,
                'a' => f.all = true,
                'p' => f.pids = true,
                '4' => f.v4 = true,
                '6' => f.v6 = true,
                'n' | 'e' | 'o' | 'W' | 'w' | 'x' | 'r' | 's' | 'H' | 'O' => {}
                _ => return Err(format!("{}: invalid option -- '{}'", if is_ss { "ss" } else { "netstat" }, c)),
            }
        }
    }
    if !f.tcp && !f.udp {
        f.tcp = true;
        if !is_ss { f.udp = true; } else { f.udp = f.all || f.listen; }
    }
    if !f.v4 && !f.v6 {
        f.v4 = true;
        f.v6 = true;
    }
    Ok(f)
}

fn netstat_addr(a: &(IpAddr, u16), remote_wild: bool) -> String {
    if remote_wild && a.1 == 0 {
        format!("{}:*", a.0)
    } else {
        format!("{}:{}", a.0, a.1)
    }
}

fn tcp_state_netstat(s: u8) -> &'static str {
    match s {
        1 => "ESTABLISHED", 2 => "SYN_SENT", 3 => "SYN_RECV", 4 => "FIN_WAIT1", 5 => "FIN_WAIT2",
        6 => "TIME_WAIT", 7 => "CLOSE", 8 => "CLOSE_WAIT", 9 => "LAST_ACK", 10 => "LISTEN", 11 => "CLOSING",
        _ => "UNKNOWN",
    }
}

fn tcp_state_ss(s: u8) -> &'static str {
    match s {
        1 => "ESTAB", 2 => "SYN-SENT", 3 => "SYN-RECV", 4 => "FIN-WAIT-1", 5 => "FIN-WAIT-2",
        6 => "TIME-WAIT", 7 => "CLOSE", 8 => "CLOSE-WAIT", 9 => "LAST-ACK", 10 => "LISTEN", 11 => "CLOSING",
        _ => "UNKNOWN",
    }
}

pub fn run_netstat(args: &[String]) -> Result<(), String> {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("usage: netstat [-tulnpa46]   (-r: routing table, -i: interfaces, see `route`/`ifconfig`)");
        return Ok(());
    }
    let f = parse_flags(args, false)?;
    let socks = collect(&f);
    let owners = if f.pids { inode_owners() } else { HashMap::new() };
    let title = if f.all {
        "servers and established"
    } else if f.listen {
        "only servers"
    } else {
        "w/o servers"
    };
    println!("Active Internet connections ({})", title);
    print!("Proto Recv-Q Send-Q Local Address           Foreign Address         State      ");
    println!("{}", if f.pids { " PID/Program name" } else { "" });
    for s in &socks {
        let st = if s.proto.starts_with("tcp") {
            tcp_state_netstat(s.state)
        } else if s.state == 1 {
            "ESTABLISHED"
        } else {
            ""
        };
        let who = if f.pids {
            owners.get(&s.inode).map(|(p, n, _)| format!("{}/{}", p, n)).unwrap_or_else(|| "-".into())
        } else {
            String::new()
        };
        println!(
            "{:<5} {:>6} {:>6} {:<23} {:<23} {:<11} {}",
            s.proto, s.rxq, s.txq, netstat_addr(&s.local, false), netstat_addr(&s.remote, true), st, who
        );
    }
    Ok(())
}

pub fn run_ss(args: &[String]) -> Result<(), String> {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("Usage: ss [-tulnpa46]");
        return Ok(());
    }
    let f = parse_flags(args, true)?;
    let socks = collect(&f);
    let owners = if f.pids { inode_owners() } else { HashMap::new() };
    println!(
        "{:<5} {:<10} {:<6} {:<6} {:<24} {:<24} {}",
        "Netid", "State", "Recv-Q", "Send-Q", "Local Address:Port", "Peer Address:Port",
        if f.pids { "Process" } else { "" }
    );
    let fmt = |a: &(IpAddr, u16)| {
        let p = if a.1 == 0 { "*".to_string() } else { a.1.to_string() };
        match a.0 {
            IpAddr::V4(v) => format!("{}:{}", v, p),
            IpAddr::V6(v) => format!("[{}]:{}", v, p),
        }
    };
    for s in &socks {
        let st = if s.proto.starts_with("tcp") {
            tcp_state_ss(s.state)
        } else if s.state == 1 {
            "ESTAB"
        } else {
            "UNCONN"
        };
        let who = if f.pids {
            owners
                .get(&s.inode)
                .map(|(p, n, fd)| format!("users:((\"{}\",pid={},fd={}))", n, p, fd))
                .unwrap_or_default()
        } else {
            String::new()
        };
        println!(
            "{:<5} {:<10} {:<6} {:<6} {:<24} {:<24} {}",
            &s.proto[..3], st, s.rxq, s.txq, fmt(&s.local), fmt(&s.remote), who
        );
    }
    Ok(())
}

pub fn run_arp(args: &[String]) -> Result<(), String> {
    let mut bsd = false;
    for a in args {
        match a.as_str() {
            "-n" | "-v" => {}
            "-a" => bsd = true,
            "-h" | "--help" => {
                println!("Usage: arp [-n] [-a]");
                return Ok(());
            }
            x => return Err(format!("arp: invalid option '{}'", x)),
        }
    }
    let entries = read_arp();
    if entries.is_empty() {
        if bsd {
            return Ok(());
        }
        return Ok(());
    }
    if !bsd {
        println!("{:<25}{:<8}{:<20}{:<6}{:<16}{}", "Address", "HWtype", "HWaddress", "Flags", "Mask", "Iface");
    }
    for e in entries {
        let complete = e.flags & 2 != 0;
        if bsd {
            if complete {
                println!("? ({}) at {} [ether] on {}", e.ip, e.mac, e.dev);
            } else {
                println!("? ({}) at <incomplete> on {}", e.ip, e.dev);
            }
        } else {
            let mut fl = String::new();
            if complete { fl.push('C'); }
            if e.flags & 4 != 0 { fl.push('M'); }
            let hw = if complete { e.mac.clone() } else { "(incomplete)".to_string() };
            println!("{:<25}{:<8}{:<20}{:<6}{:<16}{}", e.ip, "ether", hw, fl, "", e.dev);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addr_v4() {
        let (ip, p) = parse_addr("0100007F:0016").unwrap();
        assert_eq!(ip, IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)));
        assert_eq!(p, 22);
    }

    #[test]
    fn addr_v6_loopback() {
        let (ip, _) = parse_addr("00000000000000000000000001000000:0050").unwrap();
        assert_eq!(ip, IpAddr::V6(Ipv6Addr::LOCALHOST));
    }
}
