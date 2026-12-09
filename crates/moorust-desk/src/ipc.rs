//! Requests from applications to the desktop they run on.

use std::os::unix::net::UnixDatagram;

pub fn socket_path() -> String {
    format!("{}/desk.sock", std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/run".into()))
}

fn send(parts: &[&str]) -> Result<(), String> {
    UnixDatagram::unbound()
        .and_then(|s| s.send_to(parts.join("\0").as_bytes(), socket_path()))
        .map(drop)
        .map_err(|e| format!("the desktop does not answer: {}", e))
}

/// Ask the desktop to start one of its applications.
pub fn open(args: &[&str]) -> Result<(), String> {
    let mut parts = vec!["open"];
    parts.extend_from_slice(args);
    send(&parts)
}

/// Ask the desktop to restart ("restart") or switch off ("off") the computer.
pub fn power(how: &str) -> Result<(), String> {
    send(&["power", how])
}

/// Ask the desktop to unmount a stick, by device name.
pub fn eject(device: &str) -> Result<(), String> {
    send(&["eject", device])
}

/// Show a short message in the corner of the screen.
pub fn notify(text: &str) {
    let _ = send(&["notify", text]);
}
