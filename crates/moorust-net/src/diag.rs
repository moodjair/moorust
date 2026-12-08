use std::sync::atomic::{AtomicBool, Ordering};
use std::fs;
use std::io::{Read, Write};
use std::mem::MaybeUninit;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream, UdpSocket};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use socket2::{Domain, Protocol, Socket, Type};

pub fn read_nameserver() -> Ipv4Addr {
    if let Ok(contents) = fs::read_to_string("/etc/resolv.conf") {
        for line in contents.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("nameserver") {
                if let Ok(ip) = rest.trim().parse::<Ipv4Addr>() {
                    return ip;
                }
            }
        }
    }
    Ipv4Addr::new(1, 1, 1, 1)
}

fn encode_dns_name(domain: &str, out: &mut Vec<u8>) -> Result<(), String> {
    let trimmed = domain.trim_end_matches('.');
    if trimmed.is_empty() {
        return Err("empty domain name".to_string());
    }
    for label in trimmed.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(format!("invalid DNS label '{}'", label));
        }
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    Ok(())
}

fn skip_dns_name(buf: &[u8], mut pos: usize) -> Option<usize> {
    let mut steps = 0;
    while pos < buf.len() && steps < 128 {
        let len = buf[pos];
        if len == 0 {
            return Some(pos + 1);
        }
        if (len & 0xC0) == 0xC0 {
            if pos + 1 >= buf.len() {
                return None;
            }
            return Some(pos + 2);
        }
        pos += 1 + (len as usize);
        steps += 1;
    }
    None
}

pub fn query_dns_a(
    domain: &str,
    nameserver: Ipv4Addr,
) -> Result<(Vec<(Ipv4Addr, u32)>, Duration), String> {
    let txid: u16 = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| (d.subsec_nanos() & 0xFFFF) as u16)
        .unwrap_or(0x4242)
        ^ 0x5A5A;

    let mut pkt = Vec::with_capacity(64);
    pkt.extend_from_slice(&txid.to_be_bytes());
    pkt.extend_from_slice(&0x0100u16.to_be_bytes()); // Standard query, RD=1
    pkt.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT = 1
    pkt.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT
    pkt.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
    pkt.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT
    encode_dns_name(domain, &mut pkt)?;
    pkt.extend_from_slice(&1u16.to_be_bytes()); // QTYPE = A (1)
    pkt.extend_from_slice(&1u16.to_be_bytes()); // QCLASS = IN (1)

    let sock = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("udp bind: {}", e))?;
    sock.set_read_timeout(Some(Duration::from_secs(3)))
        .map_err(|e| format!("timeout: {}", e))?;

    let start = Instant::now();
    sock.send_to(&pkt, SocketAddrV4::new(nameserver, 53))
        .map_err(|e| format!("send to {}:53: {}", nameserver, e))?;

    let mut buf = [0u8; 512];
    let (n, _) = sock
        .recv_from(&mut buf)
        .map_err(|e| format!("no DNS reply from {}:53: {}", nameserver, e))?;
    let elapsed = start.elapsed();

    let msg = &buf[..n];
    if msg.len() < 12 {
        return Err("truncated DNS header".to_string());
    }
    let rx_id = u16::from_be_bytes([msg[0], msg[1]]);
    if rx_id != txid {
        return Err("DNS transaction ID mismatch".to_string());
    }
    let flags = u16::from_be_bytes([msg[2], msg[3]]);
    let rcode = flags & 0x000F;
    if rcode != 0 {
        return Err(format!("DNS server returned RCODE={}", rcode));
    }

    let qdcount = u16::from_be_bytes([msg[4], msg[5]]) as usize;
    let ancount = u16::from_be_bytes([msg[6], msg[7]]) as usize;

    let mut pos = 12;
    for _ in 0..qdcount {
        pos = skip_dns_name(msg, pos).ok_or_else(|| "malformed DNS question".to_string())?;
        if pos + 4 > msg.len() {
            return Err("truncated DNS question".to_string());
        }
        pos += 4;
    }

    let mut records = Vec::new();
    for _ in 0..ancount {
        pos = skip_dns_name(msg, pos).ok_or_else(|| "malformed DNS answer name".to_string())?;
        if pos + 10 > msg.len() {
            return Err("truncated DNS resource record".to_string());
        }
        let rtype = u16::from_be_bytes([msg[pos], msg[pos + 1]]);
        let rclass = u16::from_be_bytes([msg[pos + 2], msg[pos + 3]]);
        let ttl = u32::from_be_bytes([msg[pos + 4], msg[pos + 5], msg[pos + 6], msg[pos + 7]]);
        let rdlen = u16::from_be_bytes([msg[pos + 8], msg[pos + 9]]) as usize;
        pos += 10;
        if pos + rdlen > msg.len() {
            return Err("truncated DNS rdata".to_string());
        }
        if rtype == 1 && rclass == 1 && rdlen == 4 {
            let ip = Ipv4Addr::new(msg[pos], msg[pos + 1], msg[pos + 2], msg[pos + 3]);
            records.push((ip, ttl));
        }
        pos += rdlen;
    }

    Ok((records, elapsed))
}

pub fn resolve_host_v4(host: &str) -> Result<Ipv4Addr, String> {
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        return Ok(ip);
    }
    let ns = read_nameserver();
    let (records, _) = query_dns_a(host, ns)?;
    records
        .first()
        .map(|(ip, _)| *ip)
        .ok_or_else(|| format!("no IPv4 (A) record found for '{}'", host))
}

pub fn cmd_dns(host: &str) -> Result<(), String> {
    let ns = read_nameserver();
    println!("Server:   {}:53", ns);
    let (records, elapsed) = query_dns_a(host, ns)?;
    if records.is_empty() {
        println!("No IPv4 (A) records for {}", host);
    } else {
        for (ip, ttl) in records {
            println!("Address:  {}  (TTL {}s)", ip, ttl);
        }
    }
    println!("Latency:  {:.2} ms", elapsed.as_secs_f64() * 1000.0);
    Ok(())
}

fn icmp_checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut chunks = data.chunks_exact(2);
    for c in &mut chunks {
        sum += u16::from_be_bytes([c[0], c[1]]) as u32;
    }
    if let Some(&rem) = chunks.remainder().first() {
        sum += ((rem as u16) << 8) as u32;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

pub struct PingOpts {
    /// `None` keeps going until Ctrl+C.
    pub count: Option<u64>,
    pub interval: Duration,
    pub timeout: Duration,
    pub size: usize,
    pub ttl: Option<u32>,
    pub quiet: bool,
    pub deadline: Option<Duration>,
}

impl Default for PingOpts {
    fn default() -> Self {
        PingOpts {
            count: None,
            interval: Duration::from_secs(1),
            timeout: Duration::from_secs(2),
            size: 56,
            ttl: None,
            quiet: false,
            deadline: None,
        }
    }
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

pub fn cmd_ping(host: &str, o: &PingOpts) -> Result<(), String> {
    let target_ip = resolve_host_v4(host)?;
    let sock = Socket::new(Domain::IPV4, Type::RAW, Some(Protocol::ICMPV4))
        .map_err(|e| format!("icmp raw socket: {}", e))?;
    if let Some(ttl) = o.ttl {
        sock.set_ttl_v4(ttl)
            .map_err(|e| format!("set ttl {}: {}", ttl, e))?;
    }

    let ident = (std::process::id() & 0xFFFF) as u16;
    let dst = SocketAddrV4::new(target_ip, 0).into();
    // SAFETY: the handler only stores to an atomic.
    unsafe { libc::signal(libc::SIGINT, stop as extern "C" fn(libc::c_int) as libc::sighandler_t) };

    println!(
        "PING {} ({}) {}({}) bytes of data.",
        host,
        target_ip,
        o.size,
        o.size + 28
    );

    let begin = Instant::now();
    let expired = || o.deadline.is_some_and(|d| begin.elapsed() >= d);
    let mut transmitted = 0u64;
    let mut rtts: Vec<f64> = Vec::new();
    let mut rx_buf = vec![MaybeUninit::<u8>::uninit(); 65535];
    let mut pkt = vec![0u8; 8 + o.size];
    for (i, b) in pkt[8..].iter_mut().enumerate() {
        *b = (0x20 + (i % 64)) as u8;
    }

    while !STOP.load(Ordering::SeqCst) && !expired() && o.count != Some(transmitted) {
        let seq = (transmitted + 1) as u16;
        pkt[0] = 8; // ICMP Echo Request
        pkt[2..4].fill(0);
        pkt[4..6].copy_from_slice(&ident.to_be_bytes());
        pkt[6..8].copy_from_slice(&seq.to_be_bytes());
        let csum = icmp_checksum(&pkt);
        pkt[2..4].copy_from_slice(&csum.to_be_bytes());

        let start = Instant::now();
        sock.send_to(&pkt, &dst)
            .map_err(|e| format!("send_to {}: {}", target_ip, e))?;
        transmitted += 1;

        let mut got_reply = false;
        while !STOP.load(Ordering::SeqCst) {
            let left = o.timeout.saturating_sub(start.elapsed());
            if left.is_zero() {
                break;
            }
            sock.set_read_timeout(Some(left))
                .map_err(|e| format!("set_read_timeout: {}", e))?;
            let Ok((n, addr)) = sock.recv_from(&mut rx_buf) else {
                break;
            };
            let rtt = start.elapsed().as_secs_f64() * 1000.0;
            // SAFETY: recv_from initialised the first `n` bytes.
            let raw = unsafe { std::slice::from_raw_parts(rx_buf.as_ptr() as *const u8, n) };
            if raw.len() < 28 {
                continue;
            }
            let ihl = ((raw[0] & 0x0F) as usize) * 4;
            if raw.len() < ihl + 8 {
                continue;
            }
            let icmp = &raw[ihl..];
            let rx_id = u16::from_be_bytes([icmp[4], icmp[5]]);
            let rx_seq = u16::from_be_bytes([icmp[6], icmp[7]]);
            let from = addr
                .as_socket_ipv4()
                .map(|s| *s.ip())
                .unwrap_or(target_ip);
            // A router reporting that the TTL ran out on the way.
            if icmp[0] == 11 {
                if !o.quiet {
                    println!("From {} icmp_seq={} Time to live exceeded", from, seq);
                }
                got_reply = true;
                break;
            }
            if icmp[0] == 0 && rx_id == ident && rx_seq == seq {
                if !o.quiet {
                    println!(
                        "{} bytes from {}: icmp_seq={} ttl={} time={:.2} ms",
                        raw.len() - ihl,
                        from,
                        seq,
                        raw[8],
                        rtt
                    );
                }
                rtts.push(rtt);
                got_reply = true;
                break;
            }
        }
        if !got_reply && !o.quiet && !STOP.load(Ordering::SeqCst) {
            println!("Request timeout for icmp_seq {}", seq);
        }

        // Sleep in slices so that Ctrl+C is noticed at once.
        while o.count != Some(transmitted)
            && start.elapsed() < o.interval
            && !STOP.load(Ordering::SeqCst)
            && !expired()
        {
            let left = o.interval.saturating_sub(start.elapsed());
            thread::sleep(left.min(Duration::from_millis(50)));
        }
    }

    let received = rtts.len() as u64;
    let loss = ((transmitted - received) * 100)
        .checked_div(transmitted)
        .unwrap_or(0);
    println!(
        "\n--- {} ping statistics ---\n{} packets transmitted, {} received, {}% packet loss, time {}ms",
        host,
        transmitted,
        received,
        loss,
        begin.elapsed().as_millis()
    );
    if !rtts.is_empty() {
        let min = rtts.iter().copied().fold(f64::INFINITY, f64::min);
        let max = rtts.iter().copied().fold(0.0, f64::max);
        let avg = rtts.iter().sum::<f64>() / (rtts.len() as f64);
        println!("rtt min/avg/max = {:.2}/{:.2}/{:.2} ms", min, avg, max);
    }
    if received == 0 {
        return Err(format!("no reply from {}", target_ip));
    }
    Ok(())
}

pub fn cmd_http(target: &str) -> Result<(), String> {
    if target.starts_with("https://") {
        return Err("plain HTTP only (use http://<host>[:port][/path])".to_string());
    }
    let rest = target.strip_prefix("http://").unwrap_or(target);
    let (host_port, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = match host_port.split_once(':') {
        Some((h, p)) => (
            h,
            p.parse::<u16>()
                .map_err(|_| format!("invalid port '{}'", p))?,
        ),
        None => (host_port, 80u16),
    };

    let ip = resolve_host_v4(host)?;
    let addr = SocketAddr::V4(SocketAddrV4::new(ip, port));
    let start = Instant::now();
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("connect {}: {}", addr, e))?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();

    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: MooRust/0.3\r\nConnection: close\r\n\r\n",
        path, host
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write: {}", e))?;

    let mut resp = Vec::new();
    let mut buf = [0u8; 2048];
    while resp.len() < 4096 {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => resp.extend_from_slice(&buf[..n]),
            Err(_) => break,
        }
    }
    let elapsed = start.elapsed();

    let text = String::from_utf8_lossy(&resp);
    println!("[http] connected to {} ({:.1} ms)", addr, elapsed.as_secs_f64() * 1000.0);
    for line in text.lines().take(20) {
        println!("{}", line);
    }
    Ok(())
}
