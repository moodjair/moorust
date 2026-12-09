//! `wget`, `traceroute` and `hostname`.

use std::fs::{self, File};
use std::io::{self, Write};
use std::mem::MaybeUninit;
use std::net::{Ipv4Addr, UdpSocket};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};

use crate::diag::resolve_host_v4;

pub fn run_wget(args: &[String]) -> Result<(), String> {
    const USAGE: &str = "usage: wget [-q] [--no-check-certificate] [-O file|-] http(s)://host[:port]/path";
    let (mut quiet, mut out, mut url, mut verify) = (false, None, None, true);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-q" => quiet = true,
            "-O" => out = Some(it.next().ok_or(USAGE)?.clone()),
            "-qO-" => (quiet, out) = (true, Some("-".to_string())),
            "-O-" => out = Some("-".to_string()),
            "--no-check-certificate" => verify = false,
            s if s.starts_with('-') => return Err(USAGE.into()),
            s => url = Some(s.to_string()),
        }
    }
    let url = url.ok_or(USAGE)?;
    let url = if url.contains("://") { url } else { format!("http://{}", url) };
    let mut options = moorust_fetch::Options::new();
    options.verify = verify;
    options.user_agent = "moorust-wget".into();
    let mut response = moorust_fetch::request(&url, &options)?;
    if response.status != 200 {
        return Err(format!("server returned error: {}", response.status));
    }
    // A name from the address that was finally fetched, after redirects.
    let out = out.unwrap_or_else(|| {
        let name = response.url.path.split(['?', '#']).next().unwrap_or("").rsplit('/').next().unwrap_or("");
        match name {
            n if !n.is_empty() && n != "." && n != ".." => n.to_string(),
            _ => "index.html".to_string(),
        }
    });
    // Open the destination only after a good response so errors do not clobber files.
    let mut sink: Box<dyn Write> = if out == "-" {
        Box::new(io::stdout())
    } else {
        Box::new(File::create(&out).map_err(|e| format!("{}: {}", out, e))?)
    };
    let size = io::copy(&mut response, &mut sink).map_err(|e| e.to_string())?;
    sink.flush().map_err(|e| e.to_string())?;
    if !quiet && out != "-" {
        eprintln!("'{}' saved [{} bytes]", out, size);
    }
    Ok(())
}

/// Returns (icmp type, icmp code, probed UDP port) for an ICMP error carrying our probe.
fn parse_icmp_error(p: &[u8]) -> Option<(u8, u8, u16)> {
    let ihl = (p.first()? & 0x0f) as usize * 4;
    let icmp = p.get(ihl..)?;
    let inner = icmp.get(8..)?;
    let inner_ihl = (inner.first()? & 0x0f) as usize * 4;
    let udp = inner.get(inner_ihl..inner_ihl + 4)?;
    Some((icmp[0], icmp[1], u16::from_be_bytes([udp[2], udp[3]])))
}

pub fn run_traceroute(args: &[String]) -> Result<(), String> {
    const USAGE: &str = "usage: traceroute [-n] [-m max_hops] <host>";
    let (mut max, mut host) = (30u32, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            // Addresses are always printed numerically.
            "-n" => {}
            "-m" => max = it.next().and_then(|v| v.parse().ok()).ok_or(USAGE)?,
            s if s.starts_with('-') => return Err(USAGE.into()),
            s => host = Some(s.to_string()),
        }
    }
    let host = host.ok_or(USAGE)?;
    let dst = resolve_host_v4(&host)?;
    println!(
        "traceroute to {} ({}), {} hops max, 60 byte packets",
        host, dst, max
    );

    let icmp = Socket::new(Domain::IPV4, Type::RAW, Some(Protocol::ICMPV4))
        .map_err(|e| format!("raw socket: {}", e))?;
    let udp = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|e| e.to_string())?;
    let mut port = 33434u16;
    for ttl in 1..=max.min(255) {
        udp.set_ttl(ttl).map_err(|e| e.to_string())?;
        print!("{:2} ", ttl);
        let (mut last, mut reached) = (None, false);
        for _ in 0..3 {
            let start = Instant::now();
            udp.send_to(&[0u8; 32], (dst, port))
                .map_err(|e| e.to_string())?;
            let mut answer = None;
            while let Some(left) = Duration::from_secs(1).checked_sub(start.elapsed()) {
                if left.is_zero() {
                    break;
                }
                icmp.set_read_timeout(Some(left)).map_err(|e| e.to_string())?;
                let mut buf = [MaybeUninit::<u8>::uninit(); 512];
                let Ok((n, from)) = icmp.recv_from(&mut buf) else {
                    break;
                };
                // SAFETY: recv_from initialised the first `n` bytes.
                let data = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, n) };
                match parse_icmp_error(data) {
                    Some((kind @ (3 | 11), _, p)) if p == port => {
                        answer = from.as_socket_ipv4().map(|s| (*s.ip(), kind));
                        break;
                    }
                    _ => {}
                }
            }
            match answer {
                Some((ip, kind)) => {
                    if last != Some(ip) {
                        print!(" {}", ip);
                        last = Some(ip);
                    }
                    print!("  {:.3} ms", start.elapsed().as_secs_f64() * 1000.0);
                    reached |= kind == 3;
                }
                None => print!(" *"),
            }
            let _ = io::stdout().flush();
            port = port.wrapping_add(1);
        }
        println!();
        if reached {
            break;
        }
    }
    Ok(())
}

pub fn run_hostname(args: &[String]) -> Result<(), String> {
    let current = fs::read_to_string("/proc/sys/kernel/hostname")
        .map_err(|e| e.to_string())?
        .trim()
        .to_string();
    match args.first().map(String::as_str) {
        None => println!("{}", current),
        Some("-s") => println!("{}", current.split('.').next().unwrap_or("")),
        Some("-i") => println!(
            "{}",
            resolve_host_v4(&current).unwrap_or(Ipv4Addr::new(127, 0, 1, 1))
        ),
        Some(s) if s.starts_with('-') => return Err("usage: hostname [-s|-i|NAME]".into()),
        Some(name) => {
            fs::write("/proc/sys/kernel/hostname", name).map_err(|e| e.to_string())?
        }
    }
    Ok(())
}
