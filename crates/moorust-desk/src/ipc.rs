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

/// Ask the desktop to mount a stick again, by device name.
pub fn mount(device: &str) -> Result<(), String> {
    send(&["mount", device])
}

/// Ask the desktop to unmount a stick, by device name.
pub fn eject(device: &str) -> Result<(), String> {
    send(&["eject", device])
}

/// Ask the desktop running now to save a screenshot into its user's Pictures. Run as
/// root (over SSH, for example), it finds the session by itself.
pub fn screenshot() -> Result<(), String> {
    any_session(b"shot")
}

/// Ask the running desktop, from outside it (over SSH, for example), to open an application.
pub fn open_remote(args: &[String]) -> Result<(), String> {
    if args.is_empty() {
        return Err("usage: desk open APP [ARGUMENT]".into());
    }
    let mut message = String::from("open");
    for a in args {
        message.push('\0');
        message.push_str(a);
    }
    any_session(message.as_bytes())
}

fn any_session(message: &[u8]) -> Result<(), String> {
    let mut sockets: Vec<std::path::PathBuf> = std::fs::read_dir("/run/user").into_iter().flatten().flatten().map(|e| e.path().join("desk.sock")).filter(|p| p.exists()).collect();
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        sockets.insert(0, std::path::Path::new(&dir).join("desk.sock"));
    }
    for path in sockets {
        if UnixDatagram::unbound().and_then(|s| s.send_to(message, &path)).is_ok() {
            return Ok(());
        }
    }
    Err("no desktop session is running".into())
}

/// Show a short message in the corner of the screen.
pub fn notify(text: &str) {
    let _ = send(&["notify", text]);
}

/// Ask the desktop to set the screen's brightness, in percent (it runs as root and may
/// write the backlight; applications may not).
pub fn brightness(percent: u32) -> Result<(), String> {
    send(&["brightness", &percent.to_string()])
}

/// Tell the desktop the night light settings changed, so that it reads them at once.
pub fn night_light_changed() -> Result<(), String> {
    send(&["light"])
}
