//! What the panel opens and knows by itself: the calendar, the volume, the battery, the
//! network, and finding an entry of the menu by typing.

use std::fs;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::network::{self, Found};

pub const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
pub const DAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];

fn leap(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

pub fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        2 if leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Day of the week, 0 for Monday (Sakamoto's method).
pub fn weekday(year: i32, month: u32, day: u32) -> u32 {
    const T: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let y = if month < 3 { year - 1 } else { year };
    let sunday_first = (y + y / 4 - y / 100 + y / 400 + T[month as usize - 1] + day as i32).rem_euclid(7);
    ((sunday_first + 6) % 7) as u32
}

/// Six weeks of a month, Monday first; `None` for the days of the months around it.
pub fn month_grid(year: i32, month: u32) -> [Option<u32>; 42] {
    let mut grid = [None; 42];
    let first = weekday(year, month, 1) as usize;
    for d in 1..=days_in_month(year, month) {
        grid[first + d as usize - 1] = Some(d);
    }
    grid
}

/// One month on: `step` is +1 or -1.
pub fn next_month(year: i32, month: u32, step: i32) -> (i32, u32) {
    let index = year * 12 + month as i32 - 1 + step;
    (index.div_euclid(12), (index.rem_euclid(12) + 1) as u32)
}

/// Today in local time: year, month, day.
pub fn today() -> (i32, u32, u32) {
    // SAFETY: time and localtime_r only fill what they are given.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return (1970, 1, 1);
        }
        (tm.tm_year + 1900, tm.tm_mon as u32 + 1, tm.tm_mday as u32)
    }
}

/// "Thursday, 10 December 2026".
pub fn long_date(year: i32, month: u32, day: u32) -> String {
    format!("{}, {} {} {}", DAYS[weekday(year, month, day) as usize], day, MONTHS[month as usize - 1], year)
}

/// The entries whose label holds every word typed, in their order; all of them for nothing typed.
pub fn filter(labels: &[&str], query: &str) -> Vec<usize> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    labels.iter().enumerate().filter(|(_, l)| { let l = l.to_lowercase(); words.iter().all(|w| l.contains(w.as_str())) }).map(|(i, _)| i).collect()
}

/// Other words people look for a menu entry by, by its label: English names it is also
/// known by, and Indonesian ones, so that "konsol" finds the terminal and "berkas" the files.
pub const MENU_WORDS: [(&str, &str); 25] = [
    ("Web browser", "internet peramban web"),
    ("Chromium", "internet peramban web browser"),
    ("Google Chrome", "internet peramban web browser"),
    ("ArtCraft Launcher", "pdf word craft dokumen"),
    ("VS Code", "visual studio code editor program"),
    ("Remmina", "rdp vnc remote desktop jarak jauh"),
    ("VLC", "video music media pemutar"),
    ("OnlyOffice", "word excel powerpoint office dokumen"),
    ("File explorer", "files folders berkas folder map"),
    ("Text editor", "notepad teks catatan penyunting"),
    ("Image viewer", "pictures photos gambar foto"),
    ("Media player", "music video audio musik pemutar"),
    ("Document viewer", "pdf dokumen"),
    ("Terminal", "console shell command konsol perintah"),
    ("Calculator", "kalkulator hitung"),
    ("Network", "wifi internet jaringan"),
    ("Software", "apps store install aplikasi toko"),
    ("Task manager", "processes tugas proses"),
    ("Disks", "storage usb format penyimpanan"),
    ("System logs", "journal log catatan sistem"),
    ("Settings", "preferences control panel pengaturan setelan"),
    ("System monitor", "top processes cpu memory pemantau"),
    ("Install MooRust", "installer erase disk pasang instal"),
    ("Lock screen", "kunci layar"),
    ("Log out", "sign out keluar"),
];

/// The menu's entries found by what was typed: first those whose label holds every word,
/// then those that need the other words of [`MENU_WORDS`] too, each group in menu order;
/// all of them for nothing typed. Enter starts the first, so a label match wins.
pub fn find_entries(labels: &[&str], query: &str) -> Vec<usize> {
    let mut found = filter(labels, query);
    let wider: Vec<String> = labels
        .iter()
        .map(|l| match MENU_WORDS.iter().find(|w| w.0 == *l) {
            Some((_, words)) => format!("{} {}", l, words),
            None => l.to_string(),
        })
        .collect();
    let wider: Vec<&str> = wider.iter().map(String::as_str).collect();
    for i in filter(&wider, query) {
        if !found.contains(&i) {
            found.push(i);
        }
    }
    found
}

/// The first battery: its charge in percent and whether it is charging.
pub fn battery() -> Option<(u32, bool)> {
    let dir = std::fs::read_dir("/sys/class/power_supply").ok()?.flatten().map(|e| e.path()).find(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("BAT")))?;
    let level = std::fs::read_to_string(dir.join("capacity")).ok()?.trim().parse::<u32>().ok()?;
    let status = std::fs::read_to_string(dir.join("status")).unwrap_or_default();
    Some((level.min(100), matches!(status.trim(), "Charging" | "Full")))
}

/// The volume as `sound volume` tells it: percent and muted.
pub fn volume() -> Option<(u32, bool)> {
    let out = Command::new("/bin/sound").arg("volume").stderr(std::process::Stdio::null()).output().ok()?;
    parse_volume(&String::from_utf8_lossy(&out.stdout))
}

fn parse_volume(text: &str) -> Option<(u32, bool)> {
    let (level, rest) = text.trim().split_once('%')?;
    Some((level.trim().parse().ok()?, rest.contains("muted")))
}

/// Where on a slider track a click or drag lands, as a level 0 to 100.
pub fn slider_level(x: i32, track_x: i32, track_w: i32) -> u32 {
    if track_w <= 0 {
        return 0;
    }
    // Rounded, so that both ends of the track can be reached with a finger.
    (((x - track_x) * 100 + track_w / 2) / track_w).clamp(0, 100) as u32
}

/// Room on the panel for the Bluetooth icon, when there is an adapter.
pub const BT_W: i32 = 26;

/// None without a Bluetooth adapter; otherwise whether it is on (from what `bt daemon`
/// writes; off when the daemon does not run).
pub fn bluetooth() -> Option<bool> {
    let any = fs::read_dir("/sys/class/bluetooth").ok()?.flatten().any(|e| e.file_name().to_string_lossy().starts_with("hci"));
    any.then(|| fs::read_to_string("/run/bluetooth.status").is_ok_and(|s| bluetooth_on(&s)))
}

fn bluetooth_on(status: &str) -> bool {
    status.lines().next().is_some_and(|l| l.starts_with("adapter ") && l.split_whitespace().nth(3) == Some("on"))
}

/// The Bluetooth rune, 10 by 16 pixels, at (x, y): a line with two arrow heads.
pub fn draw_bluetooth(c: &mut crate::canvas::Canvas, x: i32, y: i32, on: bool) {
    let colour = if on { 0xdadada } else { 0x6a6a6a };
    c.fill(x + 4, y, 2, 16, colour);
    for k in 0..4 {
        // The two heads on the right: top and bottom of the line out to (9, 4) and (9, 11).
        c.fill(x + 5 + k, y + k, 2, 1, colour);
        c.fill(x + 5 + k, y + 15 - k, 2, 1, colour);
    }
    for k in 0..8 {
        // From each head back across the line to a tail on the left.
        c.fill(x + 8 - k, y + 4 + k, 2, 1, colour);
        c.fill(x + 8 - k, y + 11 - k, 2, 1, colour);
    }
}

/// What the WiFi daemon writes about itself.
pub const WIFI_STATUS: &str = "/run/wifi.status";
/// Where the background `wifi scan` writes its table (the desktop's own directory in /run).
const SCAN_OUT: &str = "/run/desk/wifi-scan";
/// A scan that takes longer than this is stuck (an adapter gone mid-scan): give up on it.
const SCAN_LIMIT: Duration = Duration::from_secs(30);

/// What the network icon on the panel shows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Link {
    Wifi,
    /// Joined, but the router does not answer or gave no address: the warning colour.
    NoRouter,
    /// The daemon is joining a network.
    Connecting,
    Wired,
    Offline,
}

impl Link {
    pub fn label(self) -> &'static str {
        match self {
            Link::Wifi | Link::NoRouter | Link::Connecting => "WiFi",
            Link::Wired => "LAN",
            Link::Offline => "offline",
        }
    }
}

/// The icon's state from which kinds of interface are up and what `wifi daemon` says.
pub fn link_state(wifi_up: bool, wired_up: bool, status: &str) -> Link {
    let status = status.trim();
    if wifi_up && status.starts_with("connected to ") {
        // The daemon's own words for a link that carries nothing.
        if status.contains("does not answer") || status.contains("no IP address") {
            return Link::NoRouter;
        }
        return Link::Wifi;
    }
    if wired_up {
        return Link::Wired;
    }
    if wifi_up {
        // Up without the daemon saying so: set up by hand.
        return Link::Wifi;
    }
    if status.starts_with("connecting to ") {
        return Link::Connecting;
    }
    Link::Offline
}

/// The network and the interface of "connected to NAME on wlan0[, ...]".
pub fn connected_to(status: &str) -> Option<(&str, &str)> {
    let rest = status.trim().strip_prefix("connected to ")?;
    // A network's name may hold " on " itself; the interface is after the last one.
    let at = rest.rfind(" on ")?;
    let interface = rest[at + 4..].split(',').next()?.trim();
    (!interface.is_empty()).then_some((&rest[..at], interface))
}

/// The signal level in dBm of an interface, from /proc/net/wireless.
pub fn wireless_signal(table: &str, interface: &str) -> Option<i32> {
    let line = table.lines().find_map(|l| l.trim_start().strip_prefix(interface)?.strip_prefix(':'))?;
    // Status, link quality, then the level.
    let level = line.split_whitespace().nth(2)?.trim_end_matches('.');
    level.parse::<f64>().ok().map(|v| v as i32).filter(|&v| v < 0)
}

/// How many of four bars a signal lights.
pub fn bars(signal: i32) -> i32 {
    match signal {
        s if s >= -55 => 4,
        s if s >= -67 => 3,
        s if s >= -75 => 2,
        s if s >= -85 => 1,
        _ => 0,
    }
}

/// "wlan0  192.168.1.5/24" for each interface of `ip -br addr`, loopback left out.
pub fn addresses(ip_br: &str) -> Vec<String> {
    ip_br
        .lines()
        .filter_map(|l| {
            let mut words = l.split_whitespace();
            let name = words.next()?.split('@').next()?;
            let state = words.next()?;
            let all: Vec<&str> = words.collect();
            if name == "lo" {
                return None;
            }
            // IPv4 first: it is the one people look for.
            let shown = all.iter().find(|a| a.contains('.')).or(all.first()).map_or_else(|| state.to_lowercase(), |a| a.to_string());
            Some(format!("{}  {}", name, shown))
        })
        .collect()
}

/// The names of the saved networks in /etc/wifi.conf, written as `  ssid NAME`.
pub fn saved_networks(conf: &str) -> Vec<String> {
    // As `wifi` reads it: everything after the first space is the name, spaces kept.
    conf.lines().filter_map(|l| l.trim_start().strip_prefix("ssid ")).filter(|s| !s.is_empty()).map(String::from).collect()
}

/// The network list of the popup: the one in use, then the saved ones, then the others,
/// each by signal.
pub fn order(found: &mut [Found], saved: &[String], current: Option<&str>) {
    found.sort_by_key(|f| (Some(f.name.as_str()) != current, !saved.contains(&f.name), -f.signal));
}

/// What the network popup shows, and the `wifi` commands it runs in the background so
/// that the desktop never waits for the radio.
#[derive(Default)]
pub struct WifiView {
    /// The daemon's own line.
    pub status: String,
    /// Signal and addresses.
    pub info: Vec<String>,
    pub found: Vec<Found>,
    pub saved: Vec<String>,
    /// The first network shown, when there are more than fit.
    pub top: usize,
    /// The outcome of the last thing asked.
    pub message: String,
    scan: Option<(Child, Instant)>,
    prefer: Option<(Child, String)>,
}

impl WifiView {
    /// Read what is quick to read: the daemon's line, the addresses, the saved networks.
    pub fn look(&mut self) {
        let status = fs::read_to_string(WIFI_STATUS).unwrap_or_default().trim().to_string();
        self.status = if status.is_empty() { "WiFi is not running (no saved network)".into() } else { status };
        let ip = Command::new("/bin/ip").args(["-br", "addr"]).stdin(Stdio::null()).stderr(Stdio::null()).output();
        let mut info = Vec::new();
        if let Some((name, interface)) = connected_to(&self.status) {
            let table = fs::read_to_string("/proc/net/wireless").unwrap_or_default();
            // Not every driver fills /proc/net/wireless; the last scan knows too.
            let signal = wireless_signal(&table, interface).or_else(|| self.found.iter().find(|f| f.name == name).map(|f| f.signal));
            if let Some(s) = signal {
                let words = ["none", "weak", "fair", "good", "excellent"][bars(s) as usize];
                info.push(format!("Signal: {} dBm ({})", s, words));
            }
        }
        info.extend(ip.map(|o| addresses(&String::from_utf8_lossy(&o.stdout))).unwrap_or_default());
        self.info = info;
        self.saved = saved_networks(&fs::read_to_string("/etc/wifi.conf").unwrap_or_default());
        let current = self.current();
        // The switch asked for has happened: saying it is under way would be stale.
        if current.as_ref().is_some_and(|c| self.message == format!("Switching to {}...", c)) {
            self.message.clear();
        }
        order(&mut self.found, &self.saved, current.as_deref());
    }

    /// The network the daemon is connected to.
    pub fn current(&self) -> Option<String> {
        connected_to(&self.status).map(|(name, _)| name.to_string())
    }

    pub fn scanning(&self) -> bool {
        self.scan.is_some()
    }

    /// Start `wifi scan`; its table goes to a file, read when it ends (see `poll`).
    pub fn start_scan(&mut self) {
        if self.scan.is_some() {
            return;
        }
        let Ok(out) = fs::File::create(SCAN_OUT) else {
            self.message = format!("cannot write {}", SCAN_OUT);
            return;
        };
        let err = out.try_clone().map(Stdio::from).unwrap_or_else(|_| Stdio::null());
        match Command::new("/bin/wifi").arg("scan").stdin(Stdio::null()).stdout(out).stderr(err).spawn() {
            Ok(child) => self.scan = Some((child, Instant::now())),
            Err(e) => self.message = format!("cannot run wifi: {}", e),
        }
    }

    /// Make a saved network the one the daemon joins: it tries them in the file's order.
    pub fn prefer(&mut self, ssid: &str) {
        if self.prefer.is_some() {
            return;
        }
        match Command::new("/bin/wifi").args(["prefer", ssid]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
            Ok(child) => {
                self.message = format!("Switching to {}...", ssid);
                self.prefer = Some((child, ssid.to_string()));
            }
            Err(e) => self.message = format!("cannot run wifi: {}", e),
        }
    }

    /// Look whether the background commands are done, without waiting; true when
    /// something to show changed.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        if let Some((child, started)) = &mut self.scan {
            match child.try_wait() {
                Ok(Some(done)) => {
                    let text = fs::read_to_string(SCAN_OUT).unwrap_or_default();
                    if done.success() {
                        self.found = network::parse(&text);
                        self.message = if self.found.is_empty() { "No networks found".into() } else { String::new() };
                        self.top = 0;
                    } else {
                        let why = text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("scan failed");
                        self.message = why.trim_start_matches("wifi: ").to_string();
                    }
                    self.scan = None;
                    changed = true;
                }
                Ok(None) if started.elapsed() > SCAN_LIMIT => {
                    let _ = child.kill();
                    let _ = child.wait();
                    self.scan = None;
                    self.message = "The scan took too long".into();
                    changed = true;
                }
                Ok(None) => {}
                Err(_) => {
                    self.scan = None;
                    changed = true;
                }
            }
        }
        if let Some((child, ssid)) = &mut self.prefer {
            if let Ok(Some(done)) = child.try_wait() {
                if !done.success() {
                    self.message = format!("Could not switch to {}", ssid);
                }
                self.prefer = None;
                changed = true;
            }
        }
        if changed {
            self.look();
        }
        changed
    }
}

/// The network icon's state and the WiFi signal, read from /sys and the daemon's status.
pub fn link() -> (Link, Option<i32>) {
    let (mut wifi, mut wired) = (false, false);
    for e in fs::read_dir("/sys/class/net").into_iter().flatten().flatten() {
        let path = e.path();
        // Real devices only: no loopback, bridges or container links.
        if !path.join("device").exists() || !fs::read_to_string(path.join("operstate")).is_ok_and(|s| s.trim() == "up") {
            continue;
        }
        if path.join("wireless").exists() || path.join("phy80211").exists() {
            wifi = true;
        } else {
            wired = true;
        }
    }
    let status = fs::read_to_string(WIFI_STATUS).unwrap_or_default();
    let signal = connected_to(&status).and_then(|(_, i)| wireless_signal(&fs::read_to_string("/proc/net/wireless").unwrap_or_default(), i));
    (link_state(wifi, wired, &status), signal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bluetooth_status() {
        assert!(bluetooth_on("adapter hci0 00:11:22:33:44:55 on moorust\ndevice AA:BB:CC:DD:EE:FF bredr input\n"));
        assert!(!bluetooth_on("adapter hci0 00:11:22:33:44:55 off moorust\n"));
        assert!(!bluetooth_on("no adapter\n"));
    }

    #[test]
    fn calendar() {
        assert_eq!(weekday(2026, 12, 10), 3); // a Thursday
        assert_eq!(weekday(2000, 1, 1), 5); // a Saturday
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(1900, 2), 28);
        assert_eq!(days_in_month(2000, 2), 29);
        let g = month_grid(2026, 12);
        assert_eq!(g[0], None); // December 2026 begins on a Tuesday
        assert_eq!(g[1], Some(1));
        assert_eq!(g[31], Some(31));
        assert_eq!(g[32], None);
        assert_eq!(next_month(2026, 12, 1), (2027, 1));
        assert_eq!(next_month(2027, 1, -1), (2026, 12));
        assert_eq!(long_date(2026, 12, 10), "Thursday, 10 December 2026");
    }

    #[test]
    fn menu_filter() {
        let labels = ["Web browser", "File explorer", "Text editor", "Terminal", "Midnight Commander"];
        assert_eq!(filter(&labels, ""), vec![0, 1, 2, 3, 4]);
        assert_eq!(filter(&labels, "ter"), vec![3]);
        assert_eq!(filter(&labels, "TEXT"), vec![2]);
        assert_eq!(filter(&labels, "e  r"), vec![0, 1, 2, 3, 4]);
        assert!(filter(&labels, "zzz").is_empty());
    }

    #[test]
    fn menu_synonyms() {
        let labels = ["Web browser", "File explorer", "Terminal", "Settings", "Midnight Commander", "Network"];
        assert_eq!(find_entries(&labels, ""), vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(find_entries(&labels, "terminal"), vec![2]);
        assert_eq!(find_entries(&labels, "Konsol"), vec![2]);
        assert_eq!(find_entries(&labels, "files"), vec![1]);
        assert_eq!(find_entries(&labels, "berkas"), vec![1]);
        assert_eq!(find_entries(&labels, "pengaturan"), vec![3]);
        assert_eq!(find_entries(&labels, "settings"), vec![3]);
        // A label match comes before one through the other words, whatever the menu order.
        assert_eq!(find_entries(&labels, "net"), vec![5, 0]);
        assert!(find_entries(&labels, "zzz").is_empty());
    }

    #[test]
    fn volume_text() {
        assert_eq!(parse_volume("70%\n"), Some((70, false)));
        assert_eq!(parse_volume("35% muted"), Some((35, true)));
        assert_eq!(parse_volume("no"), None);
    }

    #[test]
    fn slider() {
        assert_eq!(slider_level(100, 100, 200), 0);
        assert_eq!(slider_level(300, 100, 200), 100);
        assert_eq!(slider_level(200, 100, 200), 50);
        assert_eq!(slider_level(201, 100, 200), 51);
        // Past either end, as a finger often is.
        assert_eq!(slider_level(20, 100, 200), 0);
        assert_eq!(slider_level(900, 100, 200), 100);
        assert_eq!(slider_level(5, 0, 0), 0);
    }

    #[test]
    fn link_icon() {
        assert_eq!(link_state(true, false, "connected to Rumah on wlan0\n"), Link::Wifi);
        assert_eq!(link_state(true, false, "connected to Rumah on wlan0, but the router does not answer"), Link::NoRouter);
        assert_eq!(link_state(true, false, "connected to Rumah on wlan0, no IP address yet"), Link::NoRouter);
        assert_eq!(link_state(false, true, "no saved network in range"), Link::Wired);
        assert_eq!(link_state(false, false, "no saved network in range"), Link::Offline);
        assert_eq!(link_state(false, false, "connecting to Rumah"), Link::Connecting);
        assert_eq!(link_state(true, false, ""), Link::Wifi);
        assert_eq!(link_state(false, false, ""), Link::Offline);
        assert_eq!(connected_to("connected to Kafe on the corner on wlan0, but the router does not answer"), Some(("Kafe on the corner", "wlan0")));
        assert_eq!(connected_to("connected to Rumah on wlan1\n"), Some(("Rumah", "wlan1")));
        assert_eq!(connected_to("connecting to Rumah"), None);
    }

    #[test]
    fn signal_and_addresses() {
        let table = "Inter-| sta-|   Quality        |   Discarded packets               | Missed | WE\n face | tus | link level noise |  nwid  crypt   frag  retry   misc | beacon | 22\n wlan0: 0000   54.  -56.  -256        0      0      0      0      0        0\n";
        assert_eq!(wireless_signal(table, "wlan0"), Some(-56));
        assert_eq!(wireless_signal(table, "wlan1"), None);
        assert_eq!((bars(-50), bars(-60), bars(-70), bars(-80), bars(-95)), (4, 3, 2, 1, 0));
        let ip = "lo               UNKNOWN        127.0.0.1/8 ::1/128\nwlan0            UP             192.168.1.5/24 fe80::1/64\neth0             DOWN\nveth1@if3        UP             fe80::2/64\n";
        assert_eq!(addresses(ip), vec!["wlan0  192.168.1.5/24", "eth0  down", "veth1  fe80::2/64"]);
    }

    #[test]
    fn scan_and_saved() {
        let t = format!(
            "{:<32} {:>6} {:>5}  SECURITY\n{:<32} {:>6} {:>5}  {}\n{:<32} {:>6} {:>5}  {}\n{:<32} {:>6} {:>5}  {}\n",
            "NAME", "SIGNAL", "MHz", "Tetangga", -40, 2412, "WPA2", "Kantor lt 2", -70, 2412, "WPA2 Enterprise", "Rumah", -60, 5180, "WPA3"
        );
        let conf = "# MooRust WiFi\ncountry ID\nnetwork\n  ssid Kantor lt 2\n  type eap\nnetwork\n  ssid Rumah\n  type wpa3\n";
        let saved = saved_networks(conf);
        assert_eq!(saved, vec!["Kantor lt 2", "Rumah"]);
        let mut found = network::parse(&t);
        order(&mut found, &saved, Some("Kantor lt 2"));
        let names: Vec<&str> = found.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, vec!["Kantor lt 2", "Rumah", "Tetangga"]);
        order(&mut found, &saved, None);
        assert_eq!(found[0].name, "Rumah");
        assert_eq!(found[2].security, "WPA2");
    }
}
