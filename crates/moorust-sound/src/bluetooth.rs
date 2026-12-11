//! The way to Bluetooth earbuds: while `bt daemon` has them connected it says so with
//! /run/bluetooth.route and takes samples and volume requests on /run/bluetooth.audio.

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

pub const SOCKET: &str = "/run/bluetooth.audio";
pub const ROUTE: &str = "/run/bluetooth.route";

/// What waits between a program and the daemon: small, so that pause and stop are heard
/// soon (about a tenth of a second).
const BUFFERED: libc::c_int = 8192;

/// The device sound goes to, when it does.
pub fn device() -> Option<String> {
    Some(std::fs::read_to_string(ROUTE).ok()?.trim().to_string())
}

pub(crate) fn routed() -> bool {
    Path::new(ROUTE).exists()
}

fn connect(path: &str, line: &str) -> io::Result<UnixStream> {
    let mut s = UnixStream::connect(path)?;
    s.set_read_timeout(Some(Duration::from_secs(2)))?;
    s.set_write_timeout(Some(Duration::from_secs(2)))?;
    s.write_all(format!("{}\n", line).as_bytes())?;
    Ok(s)
}

/// A connection that takes samples; None when there is no device.
pub(crate) fn open(path: &str) -> Option<UnixStream> {
    let mut s = connect(path, "play").ok()?;
    let mut ok = [0u8; 3];
    s.read_exact(&mut ok).ok()?;
    // SAFETY: SO_SNDBUF takes an int.
    unsafe { libc::setsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_SNDBUF, (&BUFFERED as *const libc::c_int).cast(), 4) };
    (&ok == b"ok\n").then_some(s)
}

/// A connection that gives the headset's microphone; None when there is none.
pub(crate) fn record(path: &str) -> Option<UnixStream> {
    let mut s = connect(path, "record").ok()?;
    let mut ok = [0u8; 3];
    s.read_exact(&mut ok).ok()?;
    // Not for long: no samples come while the voice link is being set up.
    s.set_read_timeout(Some(Duration::from_millis(200))).ok()?;
    (&ok == b"ok\n").then_some(s)
}

/// Write the samples. A stream that is held up (the earbuds paused it) loses them after
/// a while; an error means the device is gone.
pub(crate) fn write(s: &mut UnixStream, samples: &[i16]) -> io::Result<()> {
    let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    match s.write_all(&bytes) {
        Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => Ok(()),
        r => r,
    }
}

/// Wait until everything written has gone to the device.
pub(crate) fn drain(mut s: UnixStream) {
    let _ = s.shutdown(Shutdown::Write);
    let _ = s.read(&mut [0; 1]);
}

/// One request and the answer to it.
pub(crate) fn ask(path: &str, line: &str) -> Result<String, String> {
    let mut answer = String::new();
    connect(path, line).and_then(|s| s.take(200).read_to_string(&mut answer)).map_err(|e| format!("bluetooth sound: {}", e))?;
    let answer = answer.trim();
    match answer.strip_prefix("error ") {
        Some(e) => Err(format!("bluetooth sound: {}", e)),
        None => Ok(answer.to_string()),
    }
}
