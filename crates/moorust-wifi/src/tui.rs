//! The interactive screen.

use std::io::{self, BufRead, Write};

use crate::config::{self, Config, Login, Profile};
use crate::eap::Trust;
use crate::ie::Security;
use crate::nl80211::{Network, Wireless};

struct Raw(libc::termios);

impl Raw {
    fn enter() -> Result<Raw, String> {
        // SAFETY: termios calls on standard input with a properly initialised struct.
        unsafe {
            let mut original: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut original) != 0 {
                return Err("this needs a terminal".into());
            }
            let mut raw = original;
            raw.c_lflag &= !(libc::ECHO | libc::ICANON | libc::ISIG);
            raw.c_iflag &= !(libc::IXON | libc::ICRNL);
            raw.c_cc[libc::VMIN] = 1;
            raw.c_cc[libc::VTIME] = 0;
            libc::tcsetattr(0, libc::TCSANOW, &raw);
            Ok(Raw(original))
        }
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        // SAFETY: restoring the settings read at the start.
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &self.0) };
        print!("\x1b[0m\x1b[?25h\x1b[?1049l");
        let _ = io::stdout().flush();
    }
}

/// Ask for a password without showing it (for the command line form).
pub fn read_password(prompt: &str) -> Result<String, String> {
    let raw = Raw::enter();
    if let Ok(r) = &raw {
        let mut quiet = r.0;
        quiet.c_lflag &= !libc::ECHO;
        // SAFETY: a valid termios derived from the current one.
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &quiet) };
    }
    print!("{}", prompt);
    io::stdout().flush().map_err(|e| e.to_string())?;
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line).map_err(|e| e.to_string())?;
    if let Ok(r) = &raw {
        // SAFETY: restoring the settings read at the start.
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &r.0) };
        println!();
    }
    std::mem::forget(raw);
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

#[derive(PartialEq)]
enum Key {
    Up,
    Down,
    Enter,
    Escape,
    Backspace,
    Tab,
    Reveal,
    Char(char),
    Other,
}

fn byte() -> Option<u8> {
    let mut b = 0u8;
    // SAFETY: reads one byte into a live variable.
    (unsafe { libc::read(0, (&mut b as *mut u8).cast(), 1) } == 1).then_some(b)
}

fn pending(milliseconds: i32) -> bool {
    let mut p = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
    // SAFETY: one valid pollfd.
    unsafe { libc::poll(&mut p, 1, milliseconds) > 0 }
}

fn key() -> Key {
    let Some(b) = byte() else { return Key::Escape };
    match b {
        b'\r' | b'\n' => Key::Enter,
        b'\t' => Key::Tab,
        3 => Key::Escape,
        8 | 127 => Key::Backspace,
        18 => Key::Reveal,
        27 => {
            if !pending(60) {
                return Key::Escape;
            }
            let (first, second) = (byte(), byte());
            match (first, second) {
                (Some(b'[' | b'O'), Some(b'A')) => Key::Up,
                (Some(b'[' | b'O'), Some(b'B')) => Key::Down,
                _ => {
                    while pending(10) {
                        byte();
                    }
                    Key::Other
                }
            }
        }
        32..=126 => Key::Char(b as char),
        0xc2..=0xf4 => {
            // A multi-byte UTF-8 character.
            let more = if b >= 0xf0 { 3 } else if b >= 0xe0 { 2 } else { 1 };
            let mut bytes = vec![b];
            bytes.extend((0..more).filter_map(|_| byte()));
            String::from_utf8(bytes).ok().and_then(|s| s.chars().next()).map_or(Key::Other, Key::Char)
        }
        _ => Key::Other,
    }
}

fn width() -> usize {
    // SAFETY: TIOCGWINSZ fills a winsize.
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::ioctl(1, libc::TIOCGWINSZ as _, &mut size) } == 0;
    // A serial console often reports no size.
    if ok && size.ws_col >= 40 {
        (size.ws_col as usize).min(78)
    } else {
        78
    }
}

fn fit(text: &str, width: usize) -> String {
    let mut out: String = text.chars().take(width).collect();
    let used = out.chars().count();
    out.extend(std::iter::repeat(' ').take(width - used));
    out
}

fn header(title: &str) -> String {
    format!("\x1b[H\x1b[2J\x1b[1;44;37m{}\x1b[0m\r\n\r\n", fit(&format!("  MooRust WiFi  -  {}", title), width()))
}

fn footer(text: &str) -> String {
    format!("\r\n\x1b[7m{}\x1b[0m", fit(&format!("  {}", text), width()))
}

fn draw(text: &str) {
    print!("{}", text);
    let _ = io::stdout().flush();
}

fn bars(signal: i32) -> &'static str {
    match signal {
        -55.. => "||||",
        -66..=-56 => "||| ",
        -77..=-67 => "||  ",
        _ => "|   ",
    }
}

fn list(adapter: &str, networks: &[Network], selected: usize, saved: &Config) {
    let mut out = header(adapter);
    let status = crate::status_text();
    let good = status.starts_with("connected") && !status.contains("no IP");
    let color = if good { "32" } else { "33" };
    out.push_str(&format!("  Status: \x1b[{}m{}\x1b[0m\r\n\r\n", color, fit(&status, width() - 10).trim_end()));
    out.push_str(&format!("\x1b[1m  Sinyal  {}  {}\x1b[0m\r\n", fit("Nama jaringan", 32), "Keamanan"));
    let top = selected.saturating_sub(11);
    for (i, n) in networks.iter().enumerate().skip(top).take(12) {
        let mark = if saved.profiles.iter().any(|p| p.ssid == n.ssid) { "*" } else { " " };
        let line = format!("  {}    {} {}  {}", bars(n.signal), mark, fit(&n.ssid, 30), n.security.label());
        if i == selected {
            out.push_str(&format!("\x1b[7m{}\x1b[0m\r\n", fit(&line, width())));
        } else if n.security == Security::Unsupported {
            out.push_str(&format!("\x1b[2m{}\x1b[0m\r\n", line));
        } else {
            out.push_str(&format!("{}\r\n", line));
        }
    }
    if networks.is_empty() {
        out.push_str("  (tidak ada jaringan terlihat; tekan r untuk mencari lagi)\r\n");
    }
    out.push_str("\r\n  * = tersimpan\r\n");
    out.push_str(&footer("Panah pilih   Enter sambung   r cari lagi   f lupakan   q keluar"));
    draw(&out);
}

struct Field {
    label: &'static str,
    value: String,
    secret: bool,
}

/// A small form. Returns false when cancelled.
fn form(title: &str, note: &str, fields: &mut [Field]) -> bool {
    let mut at = fields.iter().position(|f| f.value.is_empty()).unwrap_or(0);
    let mut show = false;
    loop {
        let mut out = header(title);
        out.push_str(&format!("  {}\r\n\r\n", note.replace('\n', "\r\n  ")));
        for (i, f) in fields.iter().enumerate() {
            let value = if f.secret && !show { "*".repeat(f.value.chars().count()) } else { f.value.clone() };
            let mark = if i == at { "\x1b[1;32m>\x1b[0m" } else { " " };
            out.push_str(&format!("  {} {:<22} \x1b[4m{}\x1b[0m\r\n", mark, f.label, fit(&value, 40)));
        }
        out.push_str(&footer("Enter lanjut   Tab pindah   Ctrl+R tampilkan sandi   Esc batal"));
        draw(&out);
        match key() {
            Key::Reveal => show = !show,
            Key::Escape => return false,
            Key::Enter if at + 1 == fields.len() => return true,
            Key::Enter | Key::Tab | Key::Down => at = (at + 1) % fields.len(),
            Key::Up => at = (at + fields.len() - 1) % fields.len(),
            Key::Backspace => {
                fields[at].value.pop();
            }
            Key::Char(c) if fields[at].value.len() < 128 => fields[at].value.push(c),
            _ => {}
        }
    }
}

fn message(title: &str, text: &str) {
    let mut out = header(title);
    out.push_str(&format!("  {}\r\n", text.replace('\n', "\r\n  ")));
    out.push_str(&footer("tekan tombol apa saja"));
    draw(&out);
    key();
}

fn working(title: &str, text: &str) {
    draw(&format!("{}  {}\r\n", header(title), text));
}

/// Ask for what this network needs. None when cancelled.
fn ask(network: &Network) -> Option<Login> {
    match network.security {
        Security::Open => {
            let mut none = [Field { label: "Ketik ya", value: String::new(), secret: false }];
            let note = "Jaringan ini TERBUKA: siapa pun di sekitar bisa membaca lalu lintasnya.";
            (form(&network.ssid, note, &mut none) && none[0].value == "ya").then_some(Login::Open)
        }
        Security::Personal => {
            let mut f = [Field { label: "Sandi WiFi", value: String::new(), secret: true }];
            loop {
                if !form(&network.ssid, "WPA2: masukkan sandi jaringan.", &mut f) {
                    return None;
                }
                match crate::personal(&f[0].value, &network.ssid) {
                    Ok(login) => return Some(login),
                    Err(e) => message(&network.ssid, &e),
                }
            }
        }
        Security::Enterprise => {
            let mut f = [
                Field { label: "Nama pengguna", value: String::new(), secret: false },
                Field { label: "Sandi", value: String::new(), secret: true },
                Field { label: "Domain server", value: String::new(), secret: false },
                Field { label: "File CA (boleh kosong)", value: String::new(), secret: false },
            ];
            let note = "WPA2 Enterprise (EAP-TTLS / MSCHAPv2).\nDomain server dipakai untuk memastikan server login-nya asli,\nmisalnya contoh.co.id. Tanyakan ke tim IT bila ragu.";
            loop {
                if !form(&network.ssid, note, &mut f) {
                    return None;
                }
                if f[0].value.is_empty() || f[1].value.is_empty() || f[2].value.is_empty() {
                    message(&network.ssid, "Nama pengguna, sandi, dan domain server wajib diisi.");
                    continue;
                }
                let ca = (!f[3].value.is_empty()).then(|| f[3].value.clone());
                let trust = Trust::Authority { ca, domain: f[2].value.trim().into() };
                return Some(crate::enterprise(&f[0].value, &f[1].value, trust));
            }
        }
        Security::Unsupported => {
            message(&network.ssid, "Jenis keamanan ini (WPA3 atau WEP) belum didukung.");
            None
        }
    }
}

fn join(wifi: &mut Wireless, network: &Network) {
    let saved = Config::load().ok().and_then(|c| {
        c.profiles.into_iter().find(|p| p.ssid == network.ssid && crate::station::suits(p, network.security))
    });
    let mut login = match saved {
        Some(p) => p.login,
        None => match ask(network) {
            Some(l) => l,
            None => return,
        },
    };
    loop {
        working(&network.ssid, "Menyambung... (bisa sampai 40 detik)");
        let profile = Profile { ssid: network.ssid.clone(), login: login.clone() };
        let failure = match crate::attempt(wifi, network, profile) {
            Ok(()) => {
                working(&network.ssid, "Login berhasil. Mengambil alamat IP...");
                let status = crate::wait_for_daemon(&network.ssid);
                let color = if status.contains("no IP") { "33" } else { "32" };
                message(&network.ssid, &format!("\x1b[{}m{}\x1b[0m", color, status));
                return;
            }
            Err(f) => f,
        };
        // An untrusted certificate can be accepted knowingly, by fingerprint.
        let certificate = failure.message.contains("certificate");
        match (&mut login, failure.seen.fingerprint) {
            (Login::Enterprise(c), Some(fp)) if certificate && !matches!(c.trust, Trust::Pinned(_)) => {
                let hex = config::hex(&fp);
                let note = format!(
                    "\x1b[31mSertifikat server TIDAK bisa diverifikasi.\x1b[0m\n{}\n\nNama di sertifikat : {}\nSidik jari SHA-256 :\n  {}\n  {}\n\nAccess point palsu bisa mencuri sandi Anda. Percayai HANYA bila sidik\njari ini sama dengan yang diberikan tim IT.",
                    failure.message,
                    failure.seen.names.join(", "),
                    &hex[..32],
                    &hex[32..]
                );
                let mut f = [Field { label: "Ketik percaya", value: String::new(), secret: false }];
                if !form(&network.ssid, &note, &mut f) || f[0].value != "percaya" {
                    return;
                }
                c.trust = Trust::Pinned(fp);
            }
            _ => {
                message(&network.ssid, &format!("\x1b[31mGagal tersambung:\x1b[0m {}", failure.message));
                return;
            }
        }
    }
}

fn scan(wifi: &mut Wireless) -> Vec<Network> {
    working(&wifi.name.clone(), "Mencari jaringan...");
    match wifi.scan(None) {
        Ok(n) => n,
        Err(e) => {
            message("pencarian", &e);
            Vec::new()
        }
    }
}

pub fn run() -> Result<(), String> {
    let mut wifi = crate::open_adapter()?;
    let _raw = Raw::enter()?;
    draw("\x1b[?1049h\x1b[?25l");
    let mut networks = scan(&mut wifi);
    let mut selected = 0usize;
    loop {
        selected = selected.min(networks.len().saturating_sub(1));
        let saved = Config::load().unwrap_or_default();
        list(&wifi.name, &networks, selected, &saved);
        // Refresh the status line while nothing is pressed.
        if !pending(2000) {
            continue;
        }
        match key() {
            Key::Up | Key::Char('k') => selected = selected.saturating_sub(1),
            Key::Down | Key::Char('j') => selected += 1,
            Key::Enter => {
                if let Some(n) = networks.get(selected).cloned() {
                    join(&mut wifi, &n);
                }
            }
            Key::Char('r') => networks = scan(&mut wifi),
            Key::Char('f') => {
                if let Some(n) = networks.get(selected) {
                    match crate::forget(&n.ssid) {
                        Ok(true) => message(&n.ssid, "Jaringan dilupakan."),
                        Ok(false) => message(&n.ssid, "Jaringan ini belum tersimpan."),
                        Err(e) => message(&n.ssid, &e),
                    }
                }
            }
            Key::Char('q') | Key::Escape => return Ok(()),
            _ => {}
        }
    }
}
