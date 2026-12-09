use std::io::{self, Read, Write};
use std::net::{SocketAddr, SocketAddrV4, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::diag::resolve_host_v4;

const IAC: u8 = 255;
const DONT: u8 = 254;
const DO: u8 = 253;
const WONT: u8 = 252;
const WILL: u8 = 251;

fn filter_telnet_iac(input: &[u8], reply_out: &mut Vec<u8>) -> Vec<u8> {
    let mut clean = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == IAC {
            if i + 1 >= input.len() {
                break;
            }
            let cmd = input[i + 1];
            if cmd == IAC {
                clean.push(IAC);
                i += 2;
            } else if matches!(cmd, DO | DONT | WILL | WONT) {
                if i + 2 < input.len() {
                    let opt = input[i + 2];
                    match cmd {
                        DO => reply_out.extend_from_slice(&[IAC, WONT, opt]),
                        WILL => reply_out.extend_from_slice(&[IAC, DONT, opt]),
                        _ => {}
                    }
                    i += 3;
                } else {
                    break;
                }
            } else {
                i += 2;
            }
        } else {
            clean.push(input[i]);
            i += 1;
        }
    }
    clean
}

fn stream_duplex(stream: TcpStream, is_telnet: bool) -> Result<(), String> {
    let mut reader = stream
        .try_clone()
        .map_err(|e| format!("clone socket: {}", e))?;
    let mut writer = stream;
    let mut reply_writer = writer
        .try_clone()
        .map_err(|e| format!("clone writer: {}", e))?;

    let done = Arc::new(AtomicBool::new(false));
    let done_tx = Arc::clone(&done);

    thread::spawn(move || {
        let mut stdin = io::stdin();
        let mut buf = [0u8; 1024];
        while !done_tx.load(Ordering::Relaxed) {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => {
                    let _ = writer.shutdown(std::net::Shutdown::Write);
                    break;
                }
                Ok(n) => {
                    if is_telnet && buf[..n].contains(&0x1d) {
                        // Ctrl+] escape
                        println!("\nConnection closed by escape (^]).");
                        let _ = writer.shutdown(std::net::Shutdown::Both);
                        done_tx.store(true, Ordering::Relaxed);
                        break;
                    }
                    if writer.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut stdout = io::stdout();
    let mut buf = [0u8; 2048];
    let mut iac_replies = Vec::new();
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if is_telnet {
                    iac_replies.clear();
                    let clean = filter_telnet_iac(&buf[..n], &mut iac_replies);
                    if !iac_replies.is_empty() {
                        let _ = reply_writer.write_all(&iac_replies);
                    }
                    if !clean.is_empty() {
                        let _ = stdout.write_all(&clean);
                        let _ = stdout.flush();
                    }
                } else {
                    let _ = stdout.write_all(&buf[..n]);
                    let _ = stdout.flush();
                }
            }
            Err(_) => break,
        }
    }
    done.store(true, Ordering::Relaxed);
    if is_telnet {
        println!("\nConnection closed by foreign host.");
    }
    Ok(())
}

pub fn run_telnet_cli(args: &[String]) -> Result<(), String> {
    let host = args
        .first()
        .ok_or_else(|| "usage: telnet <host> [port]".to_string())?;
    let port: u16 = match args.get(1) {
        Some(p) => p
            .parse()
            .map_err(|_| format!("invalid port '{}'", p))?,
        None => 23,
    };

    let ip = resolve_host_v4(host)?;
    let addr = SocketAddr::V4(SocketAddrV4::new(ip, port));
    println!("Trying {}:{}...", ip, port);
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("connect {}: {}", addr, e))?;
    println!("Connected to {} ({}). Escape character is '^]'.", host, ip);
    stream_duplex(stream, true)
}

const NC_USAGE: &str = "usage: nc [-uklzv] [-w sec] [-p port] host port      connect
       nc -l [-uk] [-p] port                         listen
       nc -z host 20-80                              scan TCP ports (open ones are printed)";

fn nc_port_range(text: &str) -> Result<(u16, u16), String> {
    let bad = || format!("invalid port '{}'", text);
    match text.split_once('-') {
        Some((a, b)) => {
            let (a, b): (u16, u16) = (a.parse().map_err(|_| bad())?, b.parse().map_err(|_| bad())?);
            Ok((a.min(b), a.max(b)))
        }
        None => {
            let p: u16 = text.parse().map_err(|_| bad())?;
            Ok((p, p))
        }
    }
}

/// Send what is typed to the peer and print what comes back, over UDP.
fn udp_duplex(sock: std::net::UdpSocket, wait: Option<u64>) -> Result<(), String> {
    let sender = sock.try_clone().map_err(|e| format!("clone socket: {}", e))?;
    let eof = Arc::new(AtomicBool::new(false));
    let eof_tx = Arc::clone(&eof);
    thread::spawn(move || {
        let mut stdin = io::stdin();
        let mut buf = [0u8; 1400];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if sender.send(&buf[..n]).is_err() {
                        break;
                    }
                }
            }
        }
        eof_tx.store(true, Ordering::Relaxed);
    });
    sock.set_read_timeout(Some(Duration::from_millis(500))).map_err(|e| e.to_string())?;
    let (mut buf, mut out) = ([0u8; 65536], io::stdout());
    let mut quiet_since: Option<Instant> = None;
    loop {
        match sock.recv(&mut buf) {
            Ok(n) => {
                let _ = out.write_all(&buf[..n]);
                let _ = out.flush();
                quiet_since = None;
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                if eof.load(Ordering::Relaxed) {
                    // Input is finished: give the reply a moment, then stop.
                    let since = *quiet_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= Duration::from_secs(wait.unwrap_or(1)) {
                        return Ok(());
                    }
                }
            }
            Err(e) => return Err(format!("receive: {}", e)),
        }
    }
}

pub fn run_nc_cli(args: &[String]) -> Result<(), String> {
    let (mut listen, mut udp, mut keep, mut zero_io, mut verbose) = (false, false, false, false, false);
    let (mut timeout, mut local_port) = (None::<u64>, None::<u16>);
    let mut pos: Vec<&str> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if matches!(a, "-h" | "--help" | "help") {
            println!("{}", NC_USAGE);
            return Ok(());
        }
        if a.len() > 1 && a.starts_with('-') {
            for (n, c) in a[1..].char_indices() {
                match c {
                    'l' => listen = true,
                    'u' => udp = true,
                    'k' => keep = true,
                    'z' => zero_io = true,
                    'v' => verbose = true,
                    'w' | 'p' => {
                        // The value is the rest of this word, or the next word.
                        let rest = &a[1 + n + 1..];
                        let value = if rest.is_empty() {
                            i += 1;
                            args.get(i).map(String::as_str).ok_or_else(|| format!("nc: -{} needs a value", c))?
                        } else {
                            rest
                        };
                        if c == 'w' {
                            timeout = Some(value.parse::<u64>().map_err(|_| format!("nc: invalid timeout '{}'", value))?.max(1));
                        } else {
                            local_port = Some(value.parse().map_err(|_| format!("nc: invalid port '{}'", value))?);
                        }
                        break;
                    }
                    _ => return Err(format!("nc: invalid option -- '{}'\n{}", c, NC_USAGE)),
                }
            }
        } else {
            pos.push(a);
        }
        i += 1;
    }

    if listen {
        // nc -l [-p] port, or nc -l address port
        let (bind, port) = match (pos.as_slice(), local_port) {
            ([], Some(p)) => ("0.0.0.0", p),
            ([p], None) => ("0.0.0.0", p.parse().map_err(|_| format!("invalid port '{}'", p))?),
            ([b, p], _) => (*b, p.parse().map_err(|_| format!("invalid port '{}'", p))?),
            _ => return Err(NC_USAGE.to_string()),
        };
        if udp {
            let sock = std::net::UdpSocket::bind((bind, port)).map_err(|e| format!("listen on {}:{}: {}", bind, port, e))?;
            if verbose {
                eprintln!("Listening on {} port {} [udp]", bind, port);
            }
            // The first datagram says who the peer is.
            let mut buf = [0u8; 65536];
            let (n, peer) = sock.recv_from(&mut buf).map_err(|e| e.to_string())?;
            let _ = io::stdout().write_all(&buf[..n]);
            let _ = io::stdout().flush();
            sock.connect(peer).map_err(|e| e.to_string())?;
            return udp_duplex(sock, timeout);
        }
        let listener = std::net::TcpListener::bind((bind, port)).map_err(|e| format!("listen on {}:{}: {}", bind, port, e))?;
        if verbose {
            eprintln!("Listening on {} port {} [tcp]", bind, port);
        }
        loop {
            let (stream, peer) = listener.accept().map_err(|e| e.to_string())?;
            if verbose {
                eprintln!("Connection from {}", peer);
            }
            let result = stream_duplex(stream, false);
            if !keep {
                return result;
            }
        }
    }

    if pos.len() < 2 {
        return Err(NC_USAGE.to_string());
    }
    let host = pos[0];
    let (first, last) = nc_port_range(pos[1])?;
    let ip = resolve_host_v4(host)?;
    let wait = Duration::from_secs(timeout.unwrap_or(5));

    if zero_io {
        let mut open = 0;
        for port in first..=last {
            let addr = SocketAddr::V4(SocketAddrV4::new(ip, port));
            let start = Instant::now();
            if udp {
                // UDP has no handshake: report only that the packet could be sent.
                let sock = std::net::UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
                if sock.connect(addr).and_then(|()| sock.send(&[]).map(|_| ())).is_ok() {
                    open += 1;
                    println!("Connection to {} ({}) {} port [udp] sent", host, ip, port);
                }
            } else if TcpStream::connect_timeout(&addr, wait).is_ok() {
                open += 1;
                println!(
                    "Connection to {} ({}) {} port [tcp] succeeded! ({:.1} ms)",
                    host, ip, port, start.elapsed().as_secs_f64() * 1000.0
                );
            } else if verbose {
                eprintln!("nc: connect to {} port {} (tcp) failed", host, port);
            }
        }
        return if open > 0 { Ok(()) } else { Err(format!("no open port found on {} ({})", host, ip)) };
    }
    if first != last {
        return Err("a port range only works with -z".to_string());
    }
    if udp {
        let sock = std::net::UdpSocket::bind(("0.0.0.0", local_port.unwrap_or(0))).map_err(|e| e.to_string())?;
        sock.connect((ip, first)).map_err(|e| e.to_string())?;
        return udp_duplex(sock, timeout);
    }
    let addr = SocketAddr::V4(SocketAddrV4::new(ip, first));
    let stream = TcpStream::connect_timeout(&addr, wait)
        .map_err(|e| format!("connect to {} ({}) port {} failed: {}", host, ip, first, e))?;
    stream_duplex(stream, false)
}
