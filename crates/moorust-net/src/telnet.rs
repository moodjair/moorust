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

pub fn run_nc_cli(args: &[String]) -> Result<(), String> {
    let mut zero_io = false;
    let mut timeout_secs = 5u64;
    let mut pos = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-z" | "-zv" | "-vz" => {
                zero_io = true;
                i += 1;
            }
            "-v" => {
                i += 1;
            }
            "-w" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "nc: -w requires seconds".to_string())?;
                timeout_secs = val
                    .parse::<u64>()
                    .map_err(|_| format!("nc: invalid timeout '{}'", val))?
                    .max(1);
                i += 2;
            }
            other => {
                pos.push(other);
                i += 1;
            }
        }
    }

    if pos.len() < 2 {
        return Err("usage: nc [-z] [-w sec] <host> <port>".to_string());
    }
    let host = pos[0];
    let port: u16 = pos[1]
        .parse()
        .map_err(|_| format!("invalid port '{}'", pos[1]))?;

    let ip = resolve_host_v4(host)?;
    let addr = SocketAddr::V4(SocketAddrV4::new(ip, port));
    let start = Instant::now();
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(timeout_secs))
        .map_err(|e| format!("connect to {} ({}) port {} failed: {}", host, ip, port, e))?;
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;

    if zero_io {
        println!(
            "Connection to {} ({}) {} port [tcp] succeeded! ({:.1} ms)",
            host, ip, port, elapsed_ms
        );
        return Ok(());
    }
    stream_duplex(stream, false)
}
