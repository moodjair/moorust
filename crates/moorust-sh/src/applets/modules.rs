//! `modprobe`: load a driver with what it depends on, by module name or device alias.
//!
//! The kernel runs it itself when it needs a filesystem, a firewall expression and so on.
//! `modprobe --watch` loads the drivers for the hardware present and plugged in later.

use std::collections::HashSet;
use std::ffi::CString;
use std::fs;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::time::{Duration, Instant};

use rustix::system::init_module;

const DIR: &str = "/lib/modules";
/// Parameters some drivers need on this system. Intel laptops and mini PCs: the plain HDA
/// driver rather than the sound DSP one, and no waiting for the Intel graphics driver,
/// which is not included (so there is no sound over HDMI).
const DEFAULTS: [(&str, &std::ffi::CStr); 3] = [
    ("snd_intel_dspcfg", c"dsp_driver=1"),
    ("snd_hda_core", c"gpu_bind=0"),
    // The browser's way to Bluetooth earbuds: never the first card, one stream each way.
    ("snd_aloop", c"index=-2 pcm_substreams=1"),
];
/// Machines whose firmware describes their sound jack wrongly, by DMI board name.
const BOARDS: [(&str, &str, &std::ffi::CStr); 1] = [
    // Intel NUC7i7BN: the front combo jack is listed as headphones only, with no microphone.
    ("NUC7i7BNB", "snd_hda_intel", c"model=dell-headset-multi"),
];

/// The options a module is loaded with on this board.
fn options(name: &str, board: &str) -> &'static std::ffi::CStr {
    let name = normalize(name);
    BOARDS.iter().find(|b| b.0 == board.trim() && b.1 == name).map(|b| b.2).or_else(|| DEFAULTS.iter().find(|d| d.0 == name).map(|d| d.1)).unwrap_or(c"")
}

/// Written once the drivers for the hardware present at boot are in.
const SETTLED: &str = "/run/modules.settled";

/// Module names and alias patterns treat '-' and '_' alike, except inside [..].
fn normalize(text: &str) -> String {
    let mut bracket = false;
    text.chars()
        .map(|c| match c {
            '[' => {
                bracket = true;
                c
            }
            ']' => {
                bracket = false;
                c
            }
            '-' if !bracket => '_',
            c => c,
        })
        .collect()
}

/// Shell-style match with `*`, `?` and `[a-z]`.
fn matches(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0, 0);
    // Where to resume if the part after the last '*' fails.
    let mut retry: Option<(usize, usize)> = None;
    while t < text.len() {
        let step = match pattern.get(p) {
            Some(b'*') => {
                retry = Some((p + 1, t));
                p += 1;
                continue;
            }
            Some(b'?') => Some(p + 1),
            Some(b'[') => class(pattern, p, text[t]),
            Some(&c) if c == text[t] => Some(p + 1),
            _ => None,
        };
        match (step, retry) {
            (Some(next), _) => {
                p = next;
                t += 1;
            }
            (None, Some((rp, rt))) => {
                p = rp;
                t = rt + 1;
                retry = Some((rp, t));
            }
            (None, None) => return false,
        }
    }
    pattern[p..].iter().all(|&c| c == b'*')
}

/// If `c` is in the set starting at `pattern[start]`, the position after the set.
fn class(pattern: &[u8], start: usize, c: u8) -> Option<usize> {
    let end = start + 1 + pattern.get(start + 1..)?.iter().position(|&b| b == b']')?;
    let set = &pattern[start + 1..end];
    let mut found = false;
    let mut i = 0;
    while i < set.len() {
        if i + 2 < set.len() && set[i + 1] == b'-' {
            found |= (set[i]..=set[i + 2]).contains(&c);
            i += 3;
        } else {
            found |= set[i] == c;
            i += 1;
        }
    }
    found.then_some(end + 1)
}

struct Index {
    /// (name, dependencies)
    modules: Vec<(String, Vec<String>)>,
    /// (pattern, name)
    aliases: Vec<(String, String)>,
}

impl Index {
    fn parse(dep: &str, alias: &str) -> Index {
        let modules = dep
            .lines()
            .filter_map(|l| l.split_once(':'))
            .map(|(name, deps)| (name.to_string(), deps.split_whitespace().map(str::to_string).collect()))
            .collect();
        let aliases = alias
            .lines()
            .filter_map(|l| {
                let mut f = l.split_whitespace();
                (f.next() == Some("alias")).then_some(())?;
                Some((normalize(f.next()?), f.next()?.to_string()))
            })
            .collect();
        Index { modules, aliases }
    }

    fn load_index() -> Index {
        let read = |name| fs::read_to_string(Path::new(DIR).join(name)).unwrap_or_default();
        Index::parse(&read("modules.dep"), &read("modules.alias"))
    }

    fn dependencies(&self, name: &str) -> Option<&[String]> {
        self.modules.iter().find(|(m, _)| m == name).map(|(_, d)| d.as_slice())
    }

    /// The modules meant by a name or alias.
    fn resolve(&self, wanted: &str) -> Vec<&str> {
        let wanted = normalize(wanted);
        if let Some((name, _)) = self.modules.iter().find(|(m, _)| *m == wanted) {
            return vec![name];
        }
        let mut found: Vec<&str> = Vec::new();
        for (pattern, name) in &self.aliases {
            if matches(pattern.as_bytes(), wanted.as_bytes()) && !found.contains(&name.as_str()) {
                found.push(name);
            }
        }
        found
    }

    fn load(&self, name: &str, done: &mut HashSet<String>) -> Result<(), String> {
        if !done.insert(name.to_string()) {
            return Ok(());
        }
        for dependency in self.dependencies(name).unwrap_or_default() {
            self.load(dependency, done)?;
        }
        if Path::new("/sys/module").join(name).join("initstate").exists() {
            return Ok(());
        }
        let params = options(name, &fs::read_to_string("/sys/class/dmi/id/board_name").unwrap_or_default());
        insert(&Path::new(DIR).join(format!("{}.ko.gz", name)), params)
    }
}

/// Load a module file, compressed or not.
pub fn insert(path: &Path, params: &std::ffi::CStr) -> Result<(), String> {
    let fail = |e: io::Error| format!("{}: {}", path.display(), e);
    let mut image = fs::read(path).map_err(fail)?;
    if image.starts_with(&[0x1f, 0x8b]) {
        let mut plain = Vec::new();
        flate2::read::GzDecoder::new(&image[..]).read_to_end(&mut plain).map_err(fail)?;
        image = plain;
    }
    match init_module(&image, params) {
        // ENODEV: the module found no hardware it can drive, which is not a fault.
        Ok(()) | Err(rustix::io::Errno::EXIST) | Err(rustix::io::Errno::NODEV) => Ok(()),
        Err(e) => Err(fail(e.into())),
    }
}

/// Every device alias in sysfs.
fn hardware(dir: &Path, found: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        // Symlinks lead elsewhere in the same tree.
        match entry.file_type() {
            Ok(t) if t.is_dir() => hardware(&entry.path(), found),
            Ok(t) if t.is_file() && entry.file_name() == "modalias" => {
                if let Ok(alias) = fs::read_to_string(entry.path()) {
                    found.push(alias.trim().to_string());
                }
            }
            _ => {}
        }
    }
}

/// The kernel's announcements of devices appearing.
struct Events(OwnedFd);

impl Events {
    fn open() -> io::Result<Events> {
        // SAFETY: a new descriptor that OwnedFd then owns; the address and option are valid.
        unsafe {
            let raw = libc::socket(libc::AF_NETLINK, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, libc::NETLINK_KOBJECT_UEVENT);
            if raw < 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = OwnedFd::from_raw_fd(raw);
            // Loading a driver takes a while; do not lose events meanwhile.
            let size: libc::c_int = 4 << 20;
            libc::setsockopt(raw, libc::SOL_SOCKET, libc::SO_RCVBUFFORCE, (&size as *const libc::c_int).cast(), 4);
            let mut address: libc::sockaddr_nl = std::mem::zeroed();
            address.nl_family = libc::AF_NETLINK as u16;
            address.nl_groups = 1;
            let length = std::mem::size_of_val(&address) as libc::socklen_t;
            if libc::bind(raw, (&address as *const libc::sockaddr_nl).cast(), length) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Events(fd))
        }
    }

    /// The next event, or None after `wait` of silence (forever if None).
    fn next(&self, wait: Option<Duration>) -> Option<Vec<u8>> {
        let mut poll = libc::pollfd { fd: self.0.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let wait = wait.map_or(-1, |w| w.as_millis() as libc::c_int);
        let mut buf = vec![0u8; 8192];
        // SAFETY: one valid pollfd; recv writes at most the buffer's length.
        unsafe {
            if libc::poll(&mut poll, 1, wait) <= 0 {
                return None;
            }
            let n = libc::recv(poll.fd, buf.as_mut_ptr().cast(), buf.len(), 0);
            // A negative result means events were dropped; the caller rescans.
            buf.truncate(n.max(0) as usize);
        }
        Some(buf)
    }
}

fn event_alias(event: &[u8]) -> Option<&str> {
    event
        .split(|&b| b == 0)
        .find_map(|field| field.strip_prefix(b"MODALIAS="))
        .and_then(|a| std::str::from_utf8(a).ok())
}

struct Loader {
    index: Index,
    loaded: HashSet<String>,
    seen: HashSet<String>,
}

impl Loader {
    /// Load what drives `alias`. True if the alias was new.
    fn device(&mut self, alias: &str) -> bool {
        if !self.seen.insert(alias.to_string()) {
            return false;
        }
        let names: Vec<String> = self.index.resolve(alias).iter().map(|s| s.to_string()).collect();
        for name in names {
            if let Err(e) = self.index.load(&name, &mut self.loaded) {
                eprintln!("[modprobe] {}", e);
            }
        }
        true
    }

    /// True if there was any device not seen before.
    fn scan(&mut self) -> bool {
        let mut found = Vec::new();
        hardware(Path::new("/sys/devices"), &mut found);
        found.iter().fold(false, |new, alias| self.device(alias) | new)
    }
}

fn watch() -> Result<(), String> {
    // Listen before looking, so that nothing falls between the two.
    let events = Events::open().map_err(|e| format!("device events: {}", e))?;
    let mut loader = Loader { index: Index::load_index(), loaded: HashSet::new(), seen: HashSet::new() };
    // Disks and USB devices appear in stages: wait until it has been quiet for a while.
    let end = Instant::now() + Duration::from_secs(20);
    loader.scan();
    while Instant::now() < end {
        match events.next(Some(Duration::from_millis(1500))) {
            Some(event) => {
                if let Some(alias) = event_alias(&event) {
                    loader.device(alias);
                }
            }
            None if loader.scan() => {}
            None => break,
        }
    }
    let _ = fs::write(SETTLED, "");
    loop {
        let Some(event) = events.next(None) else {
            continue;
        };
        if event.is_empty() {
            loader.seen.clear();
            loader.scan();
        } else if let Some(alias) = event_alias(&event) {
            // Replugged hardware must be considered again.
            loader.seen.remove(alias);
            loader.loaded.clear();
            loader.device(alias);
        }
    }
}

/// For `lspci -k`: the modules that could drive a device, by its modalias. On MooRust the
/// index is in /lib/modules itself; elsewhere (a test on another Linux) in /lib/modules/RELEASE.
pub fn alias_index() -> impl Fn(&str) -> Vec<String> {
    let mut index = Index::load_index();
    if index.aliases.is_empty() {
        let release = rustix::system::uname().release().to_string_lossy().into_owned();
        let read = |name: &str| fs::read_to_string(Path::new(DIR).join(&release).join(name)).unwrap_or_default();
        index = Index::parse(&read("modules.dep"), &read("modules.alias"));
    }
    move |alias: &str| if alias.is_empty() { Vec::new() } else { index.resolve(alias).into_iter().map(str::to_string).collect() }
}

pub fn modprobe(args: &[String]) -> Result<i32, String> {
    if args.first().is_some_and(|a| a == "--watch") {
        watch()?;
        return Ok(0);
    }
    let quiet = args.iter().any(|a| a == "-q" || a == "--quiet");
    let names: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    if names.is_empty() {
        return Err("usage: modprobe [-q] NAME...".into());
    }
    let index = Index::load_index();
    let mut status = 0;
    for wanted in names {
        let found = index.resolve(wanted);
        if found.is_empty() {
            if !quiet {
                eprintln!("modprobe: no module for {}", wanted);
            }
            status = 1;
        }
        for name in found {
            if let Err(e) = index.load(name, &mut HashSet::new()) {
                eprintln!("modprobe: {}", e);
                status = 1;
            }
        }
    }
    Ok(status)
}

pub fn params(args: &[String]) -> Result<CString, String> {
    CString::new(args.join(" ")).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        let m = |p: &str, t: &str| matches(normalize(p).as_bytes(), normalize(t).as_bytes());
        assert!(m("usb:v2001p3321d*dc*dsc*dp*icFFiscFFipFFin*", "usb:v2001p3321d0000dc00dsc00dp00icFFiscFFipFFin00"));
        assert!(!m("usb:v2001p3321d*dc*dsc*dp*icFFiscFFipFFin*", "usb:v0BDAp1A2Bd0200dc00dsc00dp00ic08isc06ip50in00"));
        assert!(m("pci:v00008086d000024FDsv*sd*bc*sc*i*", "pci:v00008086d000024FDsv00008086sd00000010bc02sc80i00"));
        assert!(m("scsi:t-0x00*", "scsi:t-0x00"));
        assert!(m("fs-ext4", "fs_ext4"));
        assert!(m("input:b*v*p*e*-e*1,*k*110,*", "input:b0003v046DpC077e0111-e0,1,2,4,k110,111,r0,"));
        assert!(m("a[0-9]?c", "a7bc"));
        assert!(!m("a[0-9]?c", "axbc"));
        assert!(m("*ab", "aaab"));
        assert!(!m("ab*", "a"));
    }

    #[test]
    fn board_options() {
        assert_eq!(options("snd-hda-intel", "NUC7i7BNB\n"), c"model=dell-headset-multi");
        assert_eq!(options("snd_hda_intel", "other"), c"");
        assert_eq!(options("snd_hda_core", "NUC7i7BNB"), c"gpu_bind=0");
    }

    #[test]
    fn index_lookup() {
        let index = Index::parse(
            "mac80211: cfg80211\ncfg80211:\niwlwifi: cfg80211\n",
            "alias net-pf-17 af_packet\nalias pci:v00008086d*bc02sc80* iwlwifi\n",
        );
        assert_eq!(index.resolve("mac80211"), ["mac80211"]);
        assert_eq!(index.resolve("net-pf-17"), ["af_packet"]);
        assert_eq!(index.resolve("pci:v00008086d000024FDsv0sd0bc02sc80i00"), ["iwlwifi"]);
        assert!(index.resolve("nothing").is_empty());
        assert_eq!(index.dependencies("mac80211").unwrap(), ["cfg80211"]);
    }
}
