//! `box pull alpine`: fetch a base root filesystem. The file is pinned by its SHA-256, so
//! a plain HTTP download is safe: anything that is not exactly this file is rejected.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::image;

const HOST: &str = "dl-cdn.alpinelinux.org";
const PATH: &str = "/alpine/v3.25/releases/x86_64/alpine-minirootfs-3.25.0-x86_64.tar.gz";
const SHA256: &str = "2ca566adec81d9e0002c2a50366c3a139236bfc9b5763165fd02809613bab568";
const TEMP: &str = "/data/box/.pull.tmp";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

/// Download `PATH` into `TEMP`, returning the SHA-256 of what arrived.
fn download() -> Result<String, String> {
    let mut stream = TcpStream::connect((HOST, 80)).map_err(|e| format!("connect to {}: {}", HOST, e))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    // HTTP/1.0 keeps the answer simple: no chunks, the body ends when the server closes.
    write!(stream, "GET {} HTTP/1.0\r\nHost: {}\r\nUser-Agent: box\r\n\r\n", PATH, HOST)
        .map_err(|e| e.to_string())?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 16384 || stream.read(&mut byte).map_err(|e| e.to_string())? == 0 {
            return Err("the server sent no usable answer".into());
        }
        head.push(byte[0]);
    }
    let status = String::from_utf8_lossy(&head);
    if !status.starts_with("HTTP/1.0 200") && !status.starts_with("HTTP/1.1 200") {
        return Err(format!("download failed: {}", status.lines().next().unwrap_or("")));
    }
    let mut file = fs::File::create(TEMP).map_err(|e| format!("{}: {}", TEMP, e))?;
    let (mut hash, mut total, mut buf) = (Sha256::new(), 0usize, [0u8; 65536]);
    loop {
        let n = stream.read(&mut buf).map_err(|e| format!("download: {}", e))?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        file.write_all(&buf[..n]).map_err(|e| format!("{}: {}", TEMP, e))?;
        if total / (1 << 20) != (total + n) / (1 << 20) {
            eprint!("\rbox: downloaded {} MB", (total + n) >> 20);
        }
        total += n;
    }
    eprintln!("\rbox: downloaded {} bytes", total);
    Ok(hex(&hash.finalize()))
}

pub fn pull(args: &[String]) -> Result<(), String> {
    let (image, name) = match args {
        [i] => (i.as_str(), i.as_str()),
        [i, n] => (i.as_str(), n.as_str()),
        _ => return Err("usage: box pull alpine [NAME]".into()),
    };
    if image != "alpine" {
        return Err(format!("unknown image '{}': only 'alpine' is available", image));
    }
    if !image::valid_name(name) {
        return Err(format!("invalid container name '{}'", name));
    }
    if image::rootfs(name)?.parent().is_some_and(|p| p.exists()) {
        return Err(format!("'{}' already exists (box remove {})", name, name));
    }
    fs::create_dir_all("/data/box").map_err(|e| format!("/data/box: {} (is the data disk mounted?)", e))?;
    let result = download().and_then(|sum| {
        if sum == SHA256 {
            image::import(&[name.to_string(), TEMP.to_string()])
        } else {
            Err(format!("the file does not match the expected checksum ({}): not imported", sum))
        }
    });
    let _ = fs::remove_file(TEMP);
    result?;
    println!("box: run it with: box run {} /bin/sh", name);
    Ok(())
}
