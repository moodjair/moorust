//! `neofetch`: the system at a glance, next to a cow.

use std::fs;
use std::io::IsTerminal;

const VERSION: &str = include_str!("../../../../VERSION");

const COW: [&str; 12] = [
    r"                        ",
    r"         (__)           ",
    r"         (oo)    Moo!   ",
    r"   /------\/            ",
    r"  / |    ||             ",
    r" *  /\---/\             ",
    r"    ~~   ~~             ",
    r"                        ",
    r"   M o o R u s t        ",
    r"   100% Rust userspace  ",
    r"                        ",
    r"                        ",
];

fn read(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

fn first_line(path: &str) -> String {
    read(path).lines().next().unwrap_or("").trim().to_string()
}

fn cpu() -> String {
    let info = read("/proc/cpuinfo");
    let model = info.lines().find_map(|l| l.strip_prefix("model name")).and_then(|l| l.split_once(':')).map(|(_, m)| m.split_whitespace().collect::<Vec<_>>().join(" "));
    let count = info.lines().filter(|l| l.starts_with("processor")).count();
    format!("{} ({})", model.unwrap_or_else(|| "unknown".into()), count)
}

fn gpu() -> String {
    let mut found = Vec::new();
    for dev in fs::read_dir("/sys/bus/pci/devices").into_iter().flatten().flatten() {
        let p = dev.path();
        let class = first_line(&p.join("class").to_string_lossy());
        if !class.starts_with("0x03") {
            continue;
        }
        let vendor = match first_line(&p.join("vendor").to_string_lossy()).as_str() {
            "0x8086" => "Intel",
            "0x10de" => "NVIDIA",
            "0x1002" => "AMD",
            "0x1af4" => "Virtio",
            "0x1234" => "QEMU",
            "0x15ad" => "VMware",
            other => other,
        }
        .to_string();
        let device = first_line(&p.join("device").to_string_lossy());
        found.push(format!("{} {}", vendor, device.trim_start_matches("0x")));
    }
    if found.is_empty() { "none".into() } else { found.join(", ") }
}

fn memory() -> String {
    let info = read("/proc/meminfo");
    let kb = |key: &str| info.lines().find_map(|l| l.strip_prefix(key)).and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok()).unwrap_or(0);
    let total = kb("MemTotal:");
    format!("{}MiB / {}MiB", (total - kb("MemAvailable:")) / 1024, total / 1024)
}

fn uptime() -> String {
    let secs: u64 = read("/proc/uptime").split('.').next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let (d, h, m) = (secs / 86400, secs / 3600 % 24, secs / 60 % 60);
    let mut out = Vec::new();
    if d > 0 {
        out.push(format!("{} day{}", d, if d == 1 { "" } else { "s" }));
    }
    if h > 0 {
        out.push(format!("{} hour{}", h, if h == 1 { "" } else { "s" }));
    }
    out.push(format!("{} min{}", m, if m == 1 { "" } else { "s" }));
    out.join(", ")
}

fn resolution() -> Option<String> {
    let mut modes = Vec::new();
    for dev in fs::read_dir("/sys/class/drm").into_iter().flatten().flatten() {
        let p = dev.path();
        if first_line(&p.join("status").to_string_lossy()) == "connected" {
            let m = first_line(&p.join("modes").to_string_lossy());
            if !m.is_empty() {
                modes.push(m);
            }
        }
    }
    (!modes.is_empty()).then(|| modes.join(", "))
}

fn disk() -> Option<String> {
    for path in ["/data", "/"] {
        if let Ok(s) = rustix::fs::statvfs(path) {
            let (total, free) = (s.f_blocks * s.f_frsize, s.f_bavail * s.f_frsize);
            if total > 0 {
                let g = |b: u64| b as f64 / 1073741824.0;
                return Some(format!("{:.1}G / {:.1}G ({}%) {}", g(total - free), g(total), (total - free) * 100 / total, path));
            }
        }
    }
    None
}

fn addresses() -> String {
    // /proc/net/fib_trie lists local addresses under "/32 host LOCAL".
    let trie = read("/proc/net/fib_trie");
    let mut last = "";
    let mut found: Vec<String> = Vec::new();
    for line in trie.lines() {
        let t = line.trim();
        if t.contains("/32 host LOCAL") {
            if !last.starts_with("127.") && !found.iter().any(|f| f == last) {
                found.push(last.to_string());
            }
        } else if let Some(a) = t.strip_prefix("|-- ") {
            last = a;
        }
    }
    let more = found.len().saturating_sub(3);
    found.truncate(3);
    match (found.is_empty(), more) {
        (true, _) => "offline".into(),
        (false, 0) => found.join(", "),
        _ => format!("{} (+{} more)", found.join(", "), more),
    }
}

fn host() -> String {
    let name = first_line("/proc/sys/kernel/hostname");
    if name.is_empty() { "moorust".into() } else { name }
}

pub fn neofetch(args: &[String]) -> Result<i32, String> {
    let colour = std::io::stdout().is_terminal() && !args.iter().any(|a| a == "--stdout");
    let paint = |code: &str, s: &str| if colour { format!("\x1b[{}m{}\x1b[0m", code, s) } else { s.to_string() };
    let user = super::user_name(rustix::process::getuid().as_raw());
    let title = format!("{}@{}", user, host());
    let product = [first_line("/sys/class/dmi/id/sys_vendor"), first_line("/sys/class/dmi/id/product_name")].join(" ").trim().to_string();
    let edition = if std::path::Path::new("/bin/desk").exists() { "MooRust" } else { "MooRust CLI" };
    let mut lines: Vec<(String, String)> = vec![
        ("OS".into(), format!("{} {} x86_64", edition, VERSION.trim())),
        ("Host".into(), if product.is_empty() { "unknown".into() } else { product }),
        ("Kernel".into(), first_line("/proc/sys/kernel/osrelease")),
        ("Uptime".into(), uptime()),
        ("Shell".into(), "moorust-sh".into()),
    ];
    if let Some(r) = resolution() {
        lines.push(("Resolution".into(), r));
    }
    if edition == "MooRust" {
        lines.push(("DE".into(), "desk (Wayland)".into()));
        lines.push(("Theme".into(), "Mint-Y-Darker".into()));
    }
    lines.push(("CPU".into(), cpu()));
    lines.push(("GPU".into(), gpu()));
    lines.push(("Memory".into(), memory()));
    if let Some(d) = disk() {
        lines.push(("Disk".into(), d));
    }
    lines.push(("Local IP".into(), addresses()));
    let mut text: Vec<String> = vec![paint("1;32", &title), "-".repeat(title.len())];
    text.extend(lines.iter().map(|(k, v)| format!("{}: {}", paint("1;32", k), v)));
    text.push(String::new());
    if colour {
        text.push((40..48).map(|c| format!("\x1b[{}m   ", c)).collect::<String>() + "\x1b[0m");
        text.push((100..108).map(|c| format!("\x1b[{}m   ", c)).collect::<String>() + "\x1b[0m");
    }
    let art = !args.iter().any(|a| a == "--off");
    for i in 0..text.len().max(if art { COW.len() } else { 0 }) {
        let left = if art { paint("32", COW.get(i).copied().unwrap_or(&" ".repeat(COW[0].len()))) } else { String::new() };
        println!("{}{}", left, text.get(i).map_or("", |s| s.as_str()));
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn cow_lines_line_up() {
        assert!(super::COW.iter().all(|l| l.len() == super::COW[0].len()));
    }
}
