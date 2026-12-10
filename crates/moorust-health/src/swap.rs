//! Swap: compressed swap in RAM (zram) by default, and optionally a swap file on the
//! persistent disk.
//!
//! Without any swap, a program that grows too big (a browser with many tabs) makes the
//! kernel kill something at once. With zram, rarely used memory is compressed instead
//! (typically to a third), so the machine slows down a little and keeps going. A swap file
//! on disk adds room for memory that is hardly ever used again; it gets a lower priority so
//! the fast zram is filled first.
//!
//! Settings: /etc/moorust/swap.conf
//!   zram 50%                     share of the memory (capped at 8 GB), a size such as 2G, or off
//!   file /data/swapfile 2G       a swap file on the persistent disk (none by default)

use std::ffi::CString;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use crate::size::{exact, human, parse_amount, parse_bytes, Amount};

pub const CONF: &str = "/etc/moorust/swap.conf";
pub const DEFAULT_FILE: &str = "/data/swapfile";
/// Higher is used first: zram before the disk.
pub const ZRAM_PRIORITY: i32 = 100;
pub const FILE_PRIORITY: i32 = 10;
/// zram beyond this rarely pays off and makes the system hold on too long when it is in trouble.
pub const ZRAM_CAP: u64 = 8 << 30;
const ZRAM: &str = "/dev/zram0";
const ZRAM_SYS: &str = "/sys/block/zram0";
const DEFAULT_ZRAM: Amount = Amount::Percent(50);
/// The kernel wants at least ten pages; below a few megabytes a swap file is pointless.
const MIN_FILE: u64 = 16 << 20;
/// A swap file must not push the disk into the "almost full" warning (90 %).
const DISK_LIMIT_PERCENT: u64 = 90;

// From <linux/swap.h>.
const SWAP_FLAG_PREFER: libc::c_int = 0x8000;
const SWAP_FLAG_PRIO_MASK: libc::c_int = 0x7fff;
const SWAP_SIGNATURE: &[u8; 10] = b"SWAPSPACE2";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// None: zram is off.
    pub zram: Option<Amount>,
    /// (path, size)
    pub file: Option<(String, u64)>,
}

impl Default for Config {
    fn default() -> Config {
        Config { zram: Some(DEFAULT_ZRAM), file: None }
    }
}

/// The settings file; what is not mentioned keeps its default (zram 50 %, no file).
pub fn parse_config(text: &str) -> Result<Config, String> {
    let mut config = Config::default();
    for (n, line) in text.lines().enumerate() {
        let words: Vec<&str> = line.split('#').next().unwrap_or("").split_whitespace().collect();
        let bad = |what: &str| format!("{} line {}: {}", CONF, n + 1, what);
        match words.as_slice() {
            [] => {}
            ["zram", "off"] => config.zram = None,
            ["zram", amount] => config.zram = Some(parse_amount(amount).ok_or_else(|| bad("expected zram 50%, zram 2G or zram off"))?),
            ["file", "off"] => config.file = None,
            ["file", path, size] => {
                let size = parse_bytes(size).ok_or_else(|| bad("expected file PATH SIZE (such as file /data/swapfile 2G)"))?;
                if !path.starts_with('/') {
                    return Err(bad("the swap file needs a full path"));
                }
                config.file = Some((path.to_string(), size));
            }
            _ => return Err(bad("expected 'zram AMOUNT|off' or 'file PATH SIZE|off'")),
        }
    }
    Ok(config)
}

pub fn read_config() -> Result<Config, String> {
    match fs::read_to_string(CONF) {
        Ok(text) => parse_config(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(format!("{}: {}", CONF, e)),
    }
}

/// `text` with the setting `key` replaced by `line` (or left out), comments kept.
pub fn set_line(text: &str, key: &str, line: Option<&str>) -> String {
    let mut out = String::new();
    let mut placed = false;
    for l in text.lines() {
        if l.split_whitespace().next() == Some(key) {
            if let (Some(new), false) = (line, placed) {
                out.push_str(new);
                out.push('\n');
                placed = true;
            }
            continue;
        }
        out.push_str(l);
        out.push('\n');
    }
    if let (Some(new), false) = (line, placed) {
        out.push_str(new);
        out.push('\n');
    }
    out
}

fn save_setting(key: &str, line: Option<&str>) -> Result<(), String> {
    let old = fs::read_to_string(CONF).unwrap_or_else(|_| {
        "# Swap settings (see `moorust swap`), read at boot.\n# zram 50%  |  zram 2G  |  zram off\n# file /data/swapfile 2G\n".into()
    });
    let new = set_line(&old, key, line);
    parse_config(&new)?;
    fs::create_dir_all("/etc/moorust").map_err(|e| format!("/etc/moorust: {}", e))?;
    let temporary = format!("{}.new", CONF);
    fs::write(&temporary, new).and_then(|()| fs::rename(&temporary, CONF)).map_err(|e| format!("{}: {}", CONF, e))
}

/// The first page of a swap area as `mkswap` writes it (version 1): a 1 KiB gap for a boot
/// loader, the header, and the "SWAPSPACE2" signature in the last ten bytes of the page.
pub fn header(size: u64, page: usize, uuid: [u8; 16], label: &str) -> Vec<u8> {
    let mut first = vec![0u8; page];
    let last_page = (size / page as u64).saturating_sub(1).min(u64::from(u32::MAX)) as u32;
    first[1024..1028].copy_from_slice(&1u32.to_le_bytes()); // version
    first[1028..1032].copy_from_slice(&last_page.to_le_bytes());
    // nr_badpages (1032..1036) stays 0.
    first[1036..1052].copy_from_slice(&uuid);
    let label = label.as_bytes();
    let n = label.len().min(15);
    first[1052..1052 + n].copy_from_slice(&label[..n]);
    first[page - 10..].copy_from_slice(SWAP_SIGNATURE);
    first
}

fn page_size() -> usize {
    // SAFETY: plain query.
    let n = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if n > 0 { n as usize } else { 4096 }
}

/// A random (version 4) UUID.
fn new_uuid() -> [u8; 16] {
    let mut u = [0u8; 16];
    // SAFETY: fills the given buffer.
    let got = unsafe { libc::getrandom(u.as_mut_ptr().cast(), u.len(), 0) };
    if got != 16 {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        u = (t ^ (u128::from(std::process::id()) << 64)).to_le_bytes();
    }
    u[6] = (u[6] & 0x0f) | 0x40;
    u[8] = (u[8] & 0x3f) | 0x80;
    u
}

/// Write the swap header over the start of `path` (our own `mkswap`).
pub fn mkswap(path: &str, size: u64, label: &str) -> Result<(), String> {
    let page = header(size, page_size(), new_uuid(), label);
    let mut f = fs::OpenOptions::new().write(true).open(path).map_err(|e| format!("{}: {}", path, e))?;
    f.write_all(&page).and_then(|()| f.sync_all()).map_err(|e| format!("{}: {}", path, e))
}

fn has_signature(path: &str) -> bool {
    let page = page_size();
    let mut sig = [0u8; 10];
    fs::File::open(path)
        .and_then(|mut f| {
            f.seek(SeekFrom::Start(page as u64 - 10))?;
            f.read_exact(&mut sig)
        })
        .is_ok_and(|()| &sig == SWAP_SIGNATURE)
}

pub fn swapon(path: &str, priority: i32) -> Result<(), String> {
    let c = CString::new(path).map_err(|e| e.to_string())?;
    let flags = SWAP_FLAG_PREFER | (priority & SWAP_FLAG_PRIO_MASK);
    // SAFETY: a valid C string and plain flags.
    if unsafe { libc::swapon(c.as_ptr(), flags) } != 0 {
        return Err(format!("swapon {}: {}", path, std::io::Error::last_os_error()));
    }
    Ok(())
}

/// Stop swapping to `path`; its pages come back into memory first, which can take a while.
pub fn swapoff(path: &str) -> Result<(), String> {
    let c = CString::new(path).map_err(|e| e.to_string())?;
    // SAFETY: a valid C string.
    if unsafe { libc::swapoff(c.as_ptr()) } != 0 {
        return Err(format!("swapoff {}: {}", path, std::io::Error::last_os_error()));
    }
    Ok(())
}

/// A line of /proc/swaps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Area {
    pub path: String,
    pub kind: String,
    pub size: u64,
    pub used: u64,
    pub priority: i32,
}

pub fn parse_swaps(text: &str) -> Vec<Area> {
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let [path, kind, size, used, priority] = f.as_slice() else { return None };
            Some(Area {
                // Spaces in names appear as \040.
                path: path.replace("\\040", " "),
                kind: kind.to_string(),
                size: size.parse::<u64>().ok()? * 1024,
                used: used.parse::<u64>().ok()? * 1024,
                priority: priority.parse().ok()?,
            })
        })
        .collect()
}

pub fn areas() -> Vec<Area> {
    parse_swaps(&fs::read_to_string("/proc/swaps").unwrap_or_default())
}

fn active(path: &str) -> bool {
    areas().iter().any(|a| a.path == path)
}

fn mem_total() -> u64 {
    fs::read_to_string("/proc/meminfo")
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
        .map_or(0, |kb| kb * 1024)
}

/// How big the zram device is made: a share of the memory is capped, a size is taken as given.
pub fn zram_size(amount: Amount, memory: u64, page: u64) -> u64 {
    let bytes = match amount {
        Amount::Percent(p) => ((u128::from(memory) * u128::from(p) / 100) as u64).min(ZRAM_CAP),
        Amount::Bytes(b) => b,
    };
    bytes / page * page
}

/// The best compression the kernel offers: zstd packs most, lz4 is fastest, lzo-rle is
/// the kernel's own default and always there. The list looks like "lzo [lzo-rle] lz4 zstd".
pub fn pick_algorithm(list: &str) -> Option<String> {
    let offered: Vec<&str> = list.split_whitespace().map(|w| w.trim_matches(['[', ']'])).collect();
    ["zstd", "lz4", "lzo-rle", "lzo"].into_iter().find(|a| offered.contains(a)).map(str::to_string)
}

fn sys(name: &str) -> String {
    fs::read_to_string(format!("{}/{}", ZRAM_SYS, name)).unwrap_or_default().trim().to_string()
}

fn set_sys(name: &str, value: &str) -> Result<(), String> {
    fs::write(format!("{}/{}", ZRAM_SYS, name), value).map_err(|e| format!("{}/{}: {}", ZRAM_SYS, name, e))
}

fn wait_for(path: &str, seconds: u64) -> bool {
    let end = Instant::now() + Duration::from_secs(seconds);
    while !Path::new(path).exists() {
        if Instant::now() >= end {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
    true
}

/// Load the zram driver if needed.
fn zram_device() -> Result<(), String> {
    if !Path::new(ZRAM_SYS).exists() {
        let _ = Command::new("/bin/modprobe").arg("zram").env("PATH", "/bin").status();
        if !wait_for(ZRAM_SYS, 2) {
            return Err("zram is not available (the zram module is missing)".into());
        }
    }
    if !wait_for(ZRAM, 2) {
        return Err(format!("{} did not appear", ZRAM));
    }
    Ok(())
}

/// Switch zram swap off and give its memory back.
pub fn stop_zram() -> Result<(), String> {
    if !Path::new(ZRAM_SYS).exists() {
        return Ok(());
    }
    if active(ZRAM) {
        swapoff(ZRAM)?;
    }
    if sys("disksize") != "0" {
        set_sys("reset", "1")?;
    }
    Ok(())
}

/// Set up /dev/zram0 as swap of the given amount. Returns what was done, for the screen.
pub fn start_zram(amount: Amount) -> Result<String, String> {
    zram_device()?;
    stop_zram()?;
    let page = page_size() as u64;
    let size = zram_size(amount, mem_total(), page);
    if size < MIN_FILE {
        return Err(format!("zram {} is too small", human(size)));
    }
    // The algorithm can only be chosen while the device is empty, before its size.
    let algorithm = pick_algorithm(&sys("comp_algorithm"));
    if let Some(a) = &algorithm {
        let _ = set_sys("comp_algorithm", a);
    }
    set_sys("disksize", &size.to_string())?;
    mkswap(ZRAM, size, "zram")?;
    swapon(ZRAM, ZRAM_PRIORITY)?;
    let shown = pick_algorithm(&sys("comp_algorithm")).or(algorithm).unwrap_or_else(|| "default".into());
    Ok(format!("zram {} ({})", human(size), shown))
}

fn statvfs(path: &str) -> Option<libc::statvfs> {
    let c = CString::new(path).ok()?;
    // SAFETY: zeroed is a valid statvfs; the call fills it.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: valid string and buffer.
    (unsafe { libc::statvfs(c.as_ptr(), &mut s) } == 0).then_some(s)
}

/// Refuse places where a swap file makes no sense or harm: memory-backed filesystems (it
/// would swap RAM into RAM) and a disk that it would fill.
fn check_place(path: &str, size: u64, existing: u64) -> Result<(), String> {
    let dir = Path::new(path).parent().and_then(Path::to_str).filter(|d| !d.is_empty()).unwrap_or("/");
    let c = CString::new(dir).map_err(|e| e.to_string())?;
    // SAFETY: zeroed is a valid statfs; the call fills it.
    let mut fsinfo: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: valid string and buffer.
    if unsafe { libc::statfs(c.as_ptr(), &mut fsinfo) } != 0 {
        return Err(format!("{}: {}", dir, std::io::Error::last_os_error()));
    }
    const TMPFS: i64 = 0x0102_1994;
    const RAMFS: i64 = 0x8584_58f6;
    const OVERLAY: i64 = 0x794c_7630;
    if [TMPFS, RAMFS, OVERLAY].contains(&(fsinfo.f_type as i64)) {
        return Err(format!("{} is not on a real disk (use /data on the persistent disk)", dir));
    }
    let s = statvfs(dir).ok_or_else(|| format!("{}: cannot read its size", dir))?;
    let unit = s.f_frsize;
    let (total, free, avail) = (s.f_blocks * unit, s.f_bfree * unit, s.f_bavail * unit + existing);
    let used = total.saturating_sub(free).saturating_sub(existing);
    if size > avail || (used + size) * 100 > (used + avail) * DISK_LIMIT_PERCENT {
        return Err(format!(
            "not enough room on {} for {}: {} free, and a swap file may fill it to at most {}%",
            dir, human(size), human(avail), DISK_LIMIT_PERCENT
        ));
    }
    Ok(())
}

/// Create (or resize) the file, root-only, with every block really allocated: the kernel
/// refuses swap files with holes.
fn create_file(path: &str, size: u64) -> Result<(), String> {
    let fail = |e: std::io::Error| format!("{}: {}", path, e);
    if let Some(dir) = Path::new(path).parent() {
        fs::create_dir_all(dir).map_err(fail)?;
    }
    let f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path).map_err(fail)?;
    // Also when the file already existed with looser rights: swap holds other programs' memory.
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(fail)?;
    let fd = std::os::fd::AsRawFd::as_raw_fd(&f);
    // SAFETY: a valid descriptor and range.
    let allocated = unsafe { libc::fallocate(fd, 0, 0, size as libc::off_t) } == 0;
    if !allocated {
        zero_fill(f, size).map_err(fail)?;
    } else {
        f.sync_all().map_err(fail)?;
    }
    Ok(())
}

fn zero_fill(mut f: fs::File, size: u64) -> std::io::Result<()> {
    let block = vec![0u8; 1 << 20];
    f.set_len(0)?;
    let mut left = size;
    while left > 0 {
        let n = left.min(block.len() as u64) as usize;
        f.write_all(&block[..n])?;
        left -= n as u64;
    }
    f.sync_all()
}

/// Make `path` a swap file of `size` and use it. A file that is already right is reused.
pub fn start_file(path: &str, size: u64) -> Result<String, String> {
    let page = page_size() as u64;
    let size = size / page * page;
    if size < MIN_FILE {
        return Err(format!("a swap file needs at least {}", human(MIN_FILE)));
    }
    let current = fs::metadata(path).ok();
    if current.as_ref().is_some_and(|m| !m.is_file()) {
        return Err(format!("{} exists and is not a file", path));
    }
    let existing = current.as_ref().map_or(0, |m| m.len());
    let in_use = active(path);
    if in_use && existing == size {
        return Ok(format!("swap file {} {} (already in use)", path, human(size)));
    }
    let remake = existing != size || !has_signature(path);
    // Refuse before touching the file that is in use now.
    if remake {
        check_place(path, size, existing)?;
    }
    if in_use {
        swapoff(path)?;
    }
    if remake {
        create_file(path, size)?;
        mkswap(path, size, "swapfile")?;
    }
    if let Err(first) = swapon(path, FILE_PRIORITY) {
        // Some filesystems report preallocated blocks as holes: write real zeros instead.
        let f = fs::OpenOptions::new().write(true).open(path).map_err(|e| format!("{}: {}", path, e))?;
        zero_fill(f, size).map_err(|e| format!("{}: {}", path, e))?;
        mkswap(path, size, "swapfile")?;
        swapon(path, FILE_PRIORITY).map_err(|e| format!("{} (first try: {})", e, first))?;
    }
    Ok(format!("swap file {} {}", path, human(size)))
}

/// Stop using the swap file and delete it.
pub fn stop_file(path: &str) -> Result<(), String> {
    if active(path) {
        swapoff(path)?;
    }
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("{}: {}", path, e)),
        _ => Ok(()),
    }
}

/// At boot: set up what the settings ask for. Returns a line for the screen, or None when
/// swap is switched off; problems are printed and do not stop the boot.
pub fn boot() -> Option<String> {
    let config = read_config().unwrap_or_else(|e| {
        eprintln!("[init] {}; using the defaults", e);
        Config::default()
    });
    let mut done = Vec::new();
    if let Some(amount) = config.zram {
        match start_zram(amount) {
            Ok(s) => done.push(s),
            Err(e) => eprintln!("[init] swap: {}", e),
        }
    }
    if let Some((path, size)) = &config.file {
        match start_file(path, *size) {
            Ok(s) => done.push(s),
            Err(e) => eprintln!("[init] swap: {}", e),
        }
    }
    (!done.is_empty()).then(|| done.join(" + "))
}

/// Before power off: stop swapping to files so their filesystem can be unmounted.
pub fn stop_files() {
    for area in areas().into_iter().filter(|a| a.kind == "file") {
        let _ = swapoff(&area.path);
    }
}

/// zram's own figures: (data stored, memory it takes), from mm_stat.
pub fn zram_usage() -> Option<(u64, u64)> {
    let stat = sys("mm_stat");
    let f: Vec<u64> = stat.split_whitespace().filter_map(|w| w.parse().ok()).collect();
    Some((*f.first()?, *f.get(2)?))
}

/// `moorust swap`: what is in use, and how well zram compresses.
pub fn status() -> String {
    let mut out = format!("{:<24}{:<11}{:>8}{:>8}{:>6}\n", "NAME", "TYPE", "SIZE", "USED", "PRIO");
    let all = areas();
    for a in &all {
        out += &format!("{:<24}{:<11}{:>8}{:>8}{:>6}\n", a.path, a.kind, human(a.size), human(a.used), a.priority);
    }
    if all.is_empty() {
        out += "(no swap in use)\n";
    }
    if all.iter().any(|a| a.path == ZRAM) {
        if let Some((data, memory)) = zram_usage() {
            let algorithm = pick_algorithm(&sys("comp_algorithm")).unwrap_or_default();
            out += &format!("zram: {} of memory compressed with {} into {}", human(data), algorithm, human(memory));
            if memory > 0 && data > 0 {
                out += &format!(", ratio {:.1}", data as f64 / memory as f64);
            }
            out.push('\n');
        }
    }
    let wanted = match read_config() {
        Ok(c) => {
            let zram = c.zram.map_or("zram off".to_string(), |a| format!("zram {}", a));
            let file = c.file.map_or("no swap file".to_string(), |(p, s)| format!("file {} {}", p, human(s)));
            format!("settings: {}, {} ({})", zram, file, CONF)
        }
        Err(e) => e,
    };
    out + &wanted + "\n"
}

/// `moorust swap ...`
pub fn command(args: &[String]) -> Result<(), String> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let usage = "usage: moorust swap [status]\n       moorust swap zram 50%|2G|off\n       moorust swap file 2G [PATH]|off";
    let root = || {
        // SAFETY: plain getter.
        (unsafe { libc::geteuid() } == 0).then_some(()).ok_or_else(|| "only root can change swap".to_string())
    };
    match words.as_slice() {
        [] | ["status"] => print!("{}", status()),
        ["zram", "off"] => {
            root()?;
            stop_zram()?;
            save_setting("zram", Some("zram off"))?;
            println!("zram swap is off");
        }
        ["zram", amount] => {
            root()?;
            let a = parse_amount(amount).ok_or_else(|| format!("not an amount: {} (such as 50% or 2G)", amount))?;
            let done = start_zram(a)?;
            save_setting("zram", Some(&format!("zram {}", a)))?;
            println!("{}", done);
        }
        ["file", "off"] => {
            root()?;
            if let Ok(Config { file: Some((path, _)), .. }) = read_config() {
                stop_file(&path)?;
            }
            save_setting("file", None)?;
            println!("swap file is off");
        }
        ["file", size] | ["file", size, _] => {
            root()?;
            let bytes = parse_bytes(size).ok_or_else(|| format!("not a size: {} (such as 2G)", size))?;
            let path = words.get(2).copied().unwrap_or(DEFAULT_FILE);
            if !path.starts_with('/') {
                return Err("the swap file needs a full path".into());
            }
            // A different file than before: the old one goes.
            if let Ok(Config { file: Some((old, _)), .. }) = read_config() {
                if old != path {
                    stop_file(&old)?;
                }
            }
            let done = start_file(path, bytes)?;
            save_setting("file", Some(&format!("file {} {}", path, exact(bytes))))?;
            println!("{}", done);
        }
        _ => return Err(usage.into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_layout() {
        let uuid: [u8; 16] = std::array::from_fn(|i| i as u8 + 1);
        let h = header(64 << 20, 4096, uuid, "zram");
        assert_eq!(h.len(), 4096);
        assert!(h[..1024].iter().all(|&b| b == 0));
        assert_eq!(u32::from_le_bytes(h[1024..1028].try_into().unwrap()), 1);
        // 64 MiB of 4 KiB pages: the last is number 16383.
        assert_eq!(u32::from_le_bytes(h[1028..1032].try_into().unwrap()), 16383);
        assert_eq!(&h[1032..1036], &[0; 4]);
        assert_eq!(&h[1036..1052], &uuid);
        assert_eq!(&h[1052..1068], b"zram\0\0\0\0\0\0\0\0\0\0\0\0");
        assert_eq!(&h[4086..], b"SWAPSPACE2");
        assert!(h[1068..4086].iter().all(|&b| b == 0));
        // A long label is cut so it stays terminated.
        let h = header(1 << 20, 4096, uuid, "a-very-long-label-indeed");
        assert_eq!(&h[1052..1068], b"a-very-long-lab\0");
        // Other page sizes keep the signature at the end of the page.
        assert_eq!(&header(1 << 20, 16384, uuid, "x")[16374..], b"SWAPSPACE2");
    }

    #[test]
    fn header_matches_mkswap() {
        // If util-linux is on this machine, compare with what its mkswap writes.
        let Some(mkswap) = ["/usr/sbin/mkswap", "/sbin/mkswap"].into_iter().find(|p| Path::new(p).exists()) else {
            return;
        };
        let file = std::env::temp_dir().join(format!("moorust-swap-test-{}", std::process::id()));
        fs::File::create(&file).unwrap().set_len(8 << 20).unwrap();
        let uuid = "01020304-0506-4708-890a-0b0c0d0e0f10";
        let ran = Command::new(mkswap).args(["-L", "zram", "-U", uuid, "-p", "4096"]).arg(&file).output();
        let theirs = fs::read(&file).unwrap();
        let _ = fs::remove_file(&file);
        if !ran.is_ok_and(|o| o.status.success()) {
            return;
        }
        let ours = header(8 << 20, 4096, [1, 2, 3, 4, 5, 6, 0x47, 8, 0x89, 10, 11, 12, 13, 14, 15, 16], "zram");
        assert_eq!(&ours[1024..], &theirs[1024..4096]);
    }

    #[test]
    fn settings() {
        assert_eq!(parse_config("").unwrap(), Config::default());
        let c = parse_config("# swap\nzram 25%\nfile /data/swapfile 2G  # on disk\n").unwrap();
        assert_eq!(c, Config { zram: Some(Amount::Percent(25)), file: Some(("/data/swapfile".into(), 2 << 30)) });
        let c = parse_config("zram off\nfile off\n").unwrap();
        assert_eq!(c, Config { zram: None, file: None });
        assert_eq!(parse_config("zram 1G").unwrap().zram, Some(Amount::Bytes(1 << 30)));
        assert!(parse_config("zram lots").is_err());
        assert!(parse_config("file swapfile 2G").is_err());
        assert!(parse_config("file /data/swapfile").is_err());
        assert!(parse_config("swap on").unwrap_err().contains("line 1"));
    }

    #[test]
    fn editing_settings() {
        let text = "# comment\nzram 50%\n";
        assert_eq!(set_line(text, "zram", Some("zram off")), "# comment\nzram off\n");
        assert_eq!(set_line(text, "file", Some("file /data/s 1G")), "# comment\nzram 50%\nfile /data/s 1G\n");
        assert_eq!(set_line("zram 1G\nfile /a 1G\nzram 2G\n", "zram", None), "file /a 1G\n");
        assert_eq!(set_line("zram 1G\nzram 2G\n", "zram", Some("zram 3G")), "zram 3G\n");
    }

    #[test]
    fn sizes() {
        let gb = 1u64 << 30;
        assert_eq!(zram_size(Amount::Percent(50), 4 * gb, 4096), 2 * gb);
        // Capped at 8 GB on big machines.
        assert_eq!(zram_size(Amount::Percent(50), 64 * gb, 4096), 8 * gb);
        assert_eq!(zram_size(Amount::Bytes(12 * gb), 64 * gb, 4096), 12 * gb);
        assert_eq!(zram_size(Amount::Bytes(5000), gb, 4096), 4096);
        assert_eq!(zram_size(Amount::Percent(25), 256 << 20, 4096), 64 << 20);
    }

    #[test]
    fn algorithms() {
        assert_eq!(pick_algorithm("lzo [lzo-rle] lz4 lz4hc zstd").as_deref(), Some("zstd"));
        assert_eq!(pick_algorithm("lzo [lzo-rle] lz4").as_deref(), Some("lz4"));
        assert_eq!(pick_algorithm("lzo [lzo-rle]").as_deref(), Some("lzo-rle"));
        assert_eq!(pick_algorithm("[zstd]").as_deref(), Some("zstd"));
        assert_eq!(pick_algorithm("deflate 842"), None);
    }

    #[test]
    fn proc_swaps() {
        let text = "Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n/dev/zram0                              partition\t131068\t\t1024\t\t100\n/data/swap\\040file file 2097148 0 10\n";
        let a = parse_swaps(text);
        assert_eq!(a.len(), 2);
        assert_eq!(a[0], Area { path: "/dev/zram0".into(), kind: "partition".into(), size: 131068 * 1024, used: 1024 * 1024, priority: 100 });
        assert_eq!(a[1].path, "/data/swap file");
        assert_eq!(a[1].priority, 10);
    }
}
