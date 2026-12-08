//! `wget`, `traceroute` and `hostname`.

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::mem::MaybeUninit;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};

use crate::diag::resolve_host_v4;

fn parse_url(url: &str) -> Result<(String, u16, String), String> {
    if url.starts_with("https://") {
        return Err("HTTPS is not supported (plain http:// only)".into());
    }
    let rest = url.strip_prefix("http://").unwrap_or(url);
    let (auth, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match auth.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().map_err(|_| format!("bad port in '{}'", url))?),
        None => (auth, 80),
    };
    if host.is_empty() {
        return Err(format!("invalid URL '{}'", url));
    }
    Ok((host.to_string(), port, path.to_string()))
}

fn read_line(r: &mut impl BufRead) -> Result<String, String> {
    let mut s = String::new();
    if r.read_line(&mut s).map_err(|e| e.to_string())? == 0 {
        return Err("connection closed unexpectedly".into());
    }
    Ok(s.trim_end().to_string())
}

fn copy_exact(r: &mut impl Read, w: &mut dyn Write, len: u64) -> Result<(), String> {
    let n = io::copy(&mut r.take(len), w).map_err(|e| e.to_string())?;
    if n != len {
        return Err(format!("short read: got {} of {} bytes", n, len));
    }
    Ok(())
}

fn copy_chunked(r: &mut impl BufRead, w: &mut dyn Write) -> Result<u64, String> {
    let mut total = 0;
    loop {
        let line = read_line(r)?;
        let hex = line.split(';').next().unwrap_or("").trim();
        let len = u64::from_str_radix(hex, 16).map_err(|_| "bad chunk size".to_string())?;
        if len == 0 {
            return Ok(total);
        }
        copy_exact(r, w, len)?;
        total += len;
        read_line(r)?;
    }
}

pub fn run_wget(args: &[String]) -> Result<(), String> {
    const USAGE: &str = "usage: wget [-q] [-O file|-] http://host[:port]/path";
    let (mut quiet, mut out, mut url) = (false, None, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-q" => quiet = true,
            "-O" => out = Some(it.next().ok_or(USAGE)?.clone()),
            "-qO-" => (quiet, out) = (true, Some("-".to_string())),
            s if s.starts_with('-') => return Err(USAGE.into()),
            s => url = Some(s.to_string()),
        }
    }
    let mut url = url.ok_or(USAGE)?;
    let out = out.unwrap_or_else(|| {
        let path = parse_url(&url).map(|u| u.2).unwrap_or_default();
        let name = path.split('?').next().unwrap_or("").rsplit('/').next();
        match name {
            Some(n) if !n.is_empty() && n != "." && n != ".." => n.to_string(),
            _ => "index.html".to_string(),
        }
    });

    for _ in 0..6 {
        let (host, port, path) = parse_url(&url)?;
        let addr = SocketAddr::V4(SocketAddrV4::new(resolve_host_v4(&host)?, port));
        let timeout = Duration::from_secs(15);
        let mut stream = TcpStream::connect_timeout(&addr, timeout).map_err(|e| e.to_string())?;
        let _ = stream.set_read_timeout(Some(timeout));
        write!(
            stream,
            "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: moorust-wget\r\nConnection: close\r\n\r\n",
            path, host
        )
        .map_err(|e| e.to_string())?;

        let mut r = BufReader::new(stream);
        let status = read_line(&mut r)?;
        let code: u16 = status
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .ok_or_else(|| format!("bad response: {}", status))?;
        let (mut length, mut chunked, mut location) = (None, false, None);
        loop {
            let line = read_line(&mut r)?;
            if line.is_empty() {
                break;
            }
            let Some((k, v)) = line.split_once(':') else {
                continue;
            };
            let v = v.trim();
            match k.to_ascii_lowercase().as_str() {
                "content-length" => length = v.parse::<u64>().ok(),
                "transfer-encoding" => chunked = v.eq_ignore_ascii_case("chunked"),
                "location" => location = Some(v.to_string()),
                _ => {}
            }
        }
        if matches!(code, 301 | 302 | 303 | 307 | 308) {
            let loc = location.ok_or("redirect without Location")?;
            url = if loc.starts_with('/') {
                format!("http://{}:{}{}", host, port, loc)
            } else {
                loc
            };
            if !quiet {
                eprintln!("Location: {}", url);
            }
            continue;
        }
        if code != 200 {
            return Err(format!("server returned error: {}", status));
        }

        // Open the destination only after a good response so errors do not clobber files.
        let mut sink: Box<dyn Write> = if out == "-" {
            Box::new(io::stdout())
        } else {
            Box::new(File::create(&out).map_err(|e| format!("{}: {}", out, e))?)
        };
        let size = if chunked {
            copy_chunked(&mut r, &mut *sink)?
        } else if let Some(len) = length {
            copy_exact(&mut r, &mut *sink, len)?;
            len
        } else {
            io::copy(&mut r, &mut sink).map_err(|e| e.to_string())?
        };
        sink.flush().map_err(|e| e.to_string())?;
        if !quiet && out != "-" {
            eprintln!("'{}' saved [{} bytes]", out, size);
        }
        return Ok(());
    }
    Err("too many redirects".into())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        assert_eq!(
            parse_url("http://a:8080/x/y").unwrap(),
            ("a".into(), 8080, "/x/y".into())
        );
        assert_eq!(parse_url("a").unwrap(), ("a".into(), 80, "/".into()));
        assert!(parse_url("https://a").is_err());
    }

    #[test]
    fn chunked() {
        let mut src = BufReader::new(&b"4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n"[..]);
        let mut out = Vec::new();
        assert_eq!(copy_chunked(&mut src, &mut out).unwrap(), 9);
        assert_eq!(out, b"Wikipedia");
    }
}
