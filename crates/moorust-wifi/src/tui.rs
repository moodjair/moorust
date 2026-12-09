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

/// Columns and rows of the screen. A serial console often reports no size.
fn screen_size() -> (usize, usize) {
    // SAFETY: TIOCGWINSZ fills a winsize.
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::ioctl(1, libc::TIOCGWINSZ as _, &mut size) } == 0;
    if ok && size.ws_col >= 40 && size.ws_row >= 12 {
        (size.ws_col as usize, size.ws_row as usize)
    } else {
        (80, 25)
    }
}

/// Width of the big window.
fn width() -> usize {
    screen_size().0.saturating_sub(6).clamp(40, 76)
}

fn fit(text: &str, width: usize) -> String {
    let mut out: String = text.chars().take(width).collect();
    let used = out.chars().count();
    out.extend(std::iter::repeat(' ').take(width - used));
    out
}

fn draw(text: &str) {
    print!("{}", text);
    let _ = io::stdout().flush();
}

/// Visible length: escape sequences do not take room.
fn visible(text: &str) -> usize {
    let (mut n, mut escape) = (0, false);
    for c in text.chars() {
        if escape {
            escape = !c.is_ascii_alphabetic();
        } else if c == '\x1b' {
            escape = true;
        } else {
            n += 1;
        }
    }
    n
}

/// The window colours: black on light grey, like nmtui.
const WIN: &str = "\x1b[0;30;47m";

/// A key shown as a small blue button.
fn cap(key: &str, label: &str) -> String {
    format!("\x1b[1;37;44m {} \x1b[0m {}", key, label)
}

/// A whole screen in the style of nmtui: blue background, a grey window with a shadow in the
/// middle, a title bar above and the keys below. `wide` uses the full window width.
fn screen(title: &str, lines: &[String], hint: &str, wide: bool) -> String {
    let (cols, rows) = screen_size();
    let longest = lines.iter().map(|l| visible(l)).max().unwrap_or(0).max(title.chars().count() + 4);
    let w = if wide { width() } else { (longest + 4).clamp(36, width()) };
    let h = lines.len() + 2;
    let col = cols.saturating_sub(w) / 2 + 1;
    let row = (rows.saturating_sub(h + 1) / 2).max(3);
    let mut o = String::from("\x1b[0;37;44m\x1b[2J");
    o.push_str(&format!("\x1b[1;1H\x1b[1;37;44m{}", fit(" MooRust WiFi", cols)));
    o.push_str(&format!("\x1b[{};1H\x1b[0;30;46m{}\x1b[0m", rows, fit(&format!(" {}", hint), cols)));
    let label = format!(" {} ", title);
    let room = w - 2;
    let left = room.saturating_sub(label.chars().count()) / 2;
    let right = room.saturating_sub(label.chars().count() + left);
    let at = |r: usize, c: usize| format!("\x1b[{};{}H", r, c);
    o.push_str(&format!("{}{}┌{}\x1b[1m{}\x1b[0m{}{}┐", at(row, col), WIN, "─".repeat(left), label, WIN, "─".repeat(right)));
    for (i, l) in lines.iter().enumerate() {
        let l = l.replace("\x1b[0m", WIN);
        let pad = (w - 4).saturating_sub(visible(&l));
        o.push_str(&format!("{}{}│ {}{} │", at(row + 1 + i, col), WIN, l, " ".repeat(pad)));
    }
    o.push_str(&format!("{}{}└{}┘", at(row + h - 1, col), WIN, "─".repeat(w - 2)));
    // The shadow: two columns to the right, one row below, in black.
    for i in 1..h {
        o.push_str(&format!("{}\x1b[0;40m  ", at(row + i, col + w)));
    }
    o.push_str(&format!("{}\x1b[0;40m{}\x1b[0m", at(row + h, col + 2), " ".repeat(w)));
    o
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
    let inner = width() - 4;
    let status = crate::status_text();
    let good = status.starts_with("connected") && !status.contains("no IP");
    let color = if good { "1;32" } else { "1;31" };
    let mut lines = vec![
        format!("Status: \x1b[{}m{}\x1b[0m", color, fit(&status, inner - 8).trim_end()),
        "─".repeat(inner),
        format!("\x1b[1mSinyal  {}  {}\x1b[0m", fit("Nama jaringan", 32), "Keamanan"),
    ];
    let top = selected.saturating_sub(9);
    for (i, n) in networks.iter().enumerate().skip(top).take(10) {
        let mark = if saved.profiles.iter().any(|p| p.ssid == n.ssid) { "*" } else { " " };
        let line = format!("{}   {} {}  {}", bars(n.signal), mark, fit(&n.ssid, 30), n.security.label());
        if i == selected {
            lines.push(format!("\x1b[7m{}\x1b[0m", fit(&line, inner)));
        } else if n.security == Security::Unsupported {
            lines.push(format!("\x1b[2m{}\x1b[0m", line));
        } else {
            lines.push(line);
        }
    }
    if networks.is_empty() {
        lines.push("(tidak ada jaringan terlihat; tekan r untuk mencari lagi, h untuk jaringan tersembunyi)".chars().take(inner).collect());
    }
    lines.push(String::new());
    lines.push("* = tersimpan".to_string());
    lines.push("─".repeat(inner));
    lines.push(format!("{}  {}  {}  {}  {}", cap("Enter", "Sambung"), cap("h", "Tersembunyi"), cap("r", "Cari"), cap("f", "Lupakan"), cap("q", "Keluar")));
    draw(&screen(&format!("Jaringan WiFi ({})", adapter), &lines, "Panah atas/bawah pilih jaringan", true));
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
        let mut lines: Vec<String> = note.split('\n').map(str::to_string).collect();
        lines.push(String::new());
        for (i, f) in fields.iter().enumerate() {
            let value = if f.secret && !show { "*".repeat(f.value.chars().count()) } else { f.value.clone() };
            let shown: String = value.chars().rev().take(36).collect::<Vec<_>>().into_iter().rev().collect();
            // The field being typed in is black; the others are blue.
            let (mark, colour) = if i == at { ("\x1b[1;31m>\x1b[0m", "\x1b[1;37;40m") } else { (" ", "\x1b[1;37;44m") };
            lines.push(format!("{} {:<22} {} {} \x1b[0m", mark, f.label, colour, fit(&shown, 36)));
        }
        lines.push(String::new());
        lines.push(format!("{}  {}  {}  {}", cap("Enter", "Lanjut"), cap("Tab", "Pindah"), cap("^R", "Tampilkan sandi"), cap("Esc", "Batal")));
        let out = screen(title, &lines, "Ketik isian di baris yang bertanda >", false);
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
    let lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    let mut lines = lines;
    lines.push(String::new());
    lines.push(cap("Enter", "OK"));
    draw(&screen(title, &lines, "tekan tombol apa saja", false));
    key();
}

fn working(title: &str, text: &str) {
    draw(&screen(title, &[text.to_string()], "mohon tunggu", false));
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
        Security::Sae => {
            let mut f = [Field { label: "Sandi WiFi", value: String::new(), secret: true }];
            loop {
                if !form(&network.ssid, "WPA3: masukkan sandi jaringan.", &mut f) {
                    return None;
                }
                match crate::sae_password(&f[0].value) {
                    Ok(password) => return Some(Login::Sae(password)),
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
            message(&network.ssid, "Keamanan jaringan ini tidak didukung (WEP, WPA lama, atau WPA3-Enterprise). Pakai jaringan WPA2 atau WPA3-Personal.");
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

/// A network that does not announce its name: ask for the name, look for it by name, join.
fn hidden(wifi: &mut Wireless) {
    let mut name = [Field { label: "Nama jaringan (SSID)", value: String::new(), secret: false }];
    let note = "Jaringan tersembunyi tidak menyiarkan namanya.\nKetik nama persis seperti aslinya (huruf besar/kecil berpengaruh).";
    if !form("Jaringan tersembunyi", note, &mut name) || name[0].value.is_empty() {
        return;
    }
    let ssid = name[0].value.clone();
    working(&ssid, "Mencari jaringan itu...");
    match wifi.scan(Some(&ssid)) {
        Ok(found) => match found.into_iter().find(|n| n.ssid == ssid) {
            Some(network) => join(wifi, &network),
            None => message(&ssid, "Tidak ditemukan. Periksa namanya dan dekatkan perangkat ke access point."),
        },
        Err(e) => message(&ssid, &e),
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
            Key::Char('h') => hidden(&mut wifi),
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
