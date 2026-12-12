//! `desk chromium` and `desk chrome`: optional add-ons. Debian's Chromium and the libraries
//! it needs are in /data/chromium (scripts/build-chromium.sh); Google Chrome, fetched from
//! Google by `addons`, is in /data/google-chrome and runs on the same libraries. Both run in
//! their own view of the file system.
//!
//! Unlike the Servo browser it keeps its own sandbox, which makes user namespaces. The
//! kernel refuses those to a chrooted process, so the bundle is moved over `/` of a private
//! mount namespace (the initramfs cannot be pivoted away from), as `box` does.

use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::os::fd::IntoRawFd;
use std::path::Path;
use std::process::Command;

use crate::browser::{mount, own};

pub const ROOT: &str = "/data/chromium";
pub const CHROME: &str = "/data/google-chrome";
/// The user's home inside; made anew at every start.
const HOME: &str = "/home/user";
/// The group the sound devices are lent to, for a browser started from a root session.
pub(crate) const AUDIO_GROUP: u32 = 29;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Browser {
    Chromium,
    Chrome,
}

impl Browser {
    /// The `desk` command, which is also the name of the profiles' folder.
    pub fn command(self) -> &'static str {
        match self {
            Browser::Chromium => "chromium",
            Browser::Chrome => "chrome",
        }
    }

    /// Its program, as seen inside.
    fn program(self) -> &'static str {
        match self {
            Browser::Chromium => "/usr/lib/chromium/chromium",
            Browser::Chrome => "/opt/google/chrome/chrome",
        }
    }

    /// Ready to start (Chrome needs the Chromium add-on for its libraries).
    pub fn installed(self) -> bool {
        let chromium = Path::new(ROOT).join("usr/lib/chromium/chromium").exists();
        match self {
            Browser::Chromium => chromium,
            Browser::Chrome => chromium && Path::new(CHROME).join("chrome/chrome").exists(),
        }
    }
}

/// A new profile uses the desktop's title bar instead of drawing a second set of buttons, and
/// saves into Downloads without asking: the rest of the home inside is gone at the end.
fn first_settings() {
    let settings = "/profile/Default/Preferences";
    if !Path::new(settings).exists() {
        let _ = std::fs::create_dir_all("/profile/Default");
        let _ = std::fs::write(settings, r#"{"browser":{"custom_chrome_frame":false},"download":{"default_directory":"/home/user/Downloads","prompt_for_download":false},"savefile":{"default_directory":"/home/user/Downloads"},"selectfile":{"last_directory":"/home/user/Downloads"}}"#);
    }
}

/// Written by `bt daemon` while it carries browser sound on to Bluetooth earbuds.
const BRIDGE: &str = "/run/bluetooth.bridge";

/// ALSA settings that point the browser's sound and microphone at the loopback card, whose
/// other end the daemon serves.
const TO_BRIDGE: &str = r#"pcm.moorust_play {
    type dmix
    ipc_key 1297626704
    ipc_key_add_uid true
    slave { pcm "hw:Loopback,0,0" rate 48000 channels 2 format S16_LE period_size 1024 buffer_size 8192 }
}
pcm.moorust_record {
    type dsnoop
    ipc_key 1297626705
    ipc_key_add_uid true
    slave { pcm "hw:Loopback,0,0" rate 48000 channels 2 format S16_LE period_size 1024 buffer_size 8192 }
}
pcm.moorust_play_any { type plug slave.pcm "moorust_play" }
pcm.moorust_record_any { type plug slave.pcm "moorust_record" }
pcm.!default {
    type asym
    playback.pcm "moorust_play_any"
    capture.pcm "moorust_record_any"
}
"#;

/// Run `f` with the user's rights on files, so that nothing they put in their own folders
/// makes root create or change something elsewhere.
pub(crate) fn as_user<T>(uid: u32, gid: u32, f: impl FnOnce() -> T) -> T {
    // SAFETY: only changes which account file system calls are checked against.
    unsafe {
        libc::setfsgid(gid);
        libc::setfsuid(uid);
    }
    let result = f();
    // SAFETY: back to root.
    unsafe {
        libc::setfsuid(0);
        libc::setfsgid(0);
    }
    result
}

/// The user's own folder (Downloads): made if it is missing, and theirs even when something
/// else made it first (a root shell, an installer). The browser asks where to save instead of
/// saving when it cannot write to its folder, and what it was told to open is lost.
pub(crate) fn user_folder(path: &str, uid: u32, gid: u32) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    as_user(uid, gid, || dir(path))?;
    // Not following a link: the user could point it anywhere.
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("{}: {}", path, e))?;
    if meta.is_dir() && (meta.uid() != uid || meta.mode() & 0o700 != 0o700) {
        own(path, uid, gid)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(meta.mode() & 0o7777 | 0o700)).map_err(|e| format!("{}: {}", path, e))?;
    }
    Ok(())
}

pub(crate) fn dir(path: &str) -> Result<(), String> {
    std::fs::create_dir_all(path).map_err(|e| format!("{}: {}", path, e))
}

pub fn run(browser: Browser, url: Option<&str>) -> Result<(), String> {
    let command = browser.command();
    if !browser.installed() {
        return Err(format!("{} is not installed: see Software in the menu", command));
    }
    // SAFETY: plain getter.
    if unsafe { libc::getuid() } != 0 || std::env::var_os("DESK_UID").is_none() {
        // Only the desktop starts it properly (also for root at a terminal): ask it to.
        let mut args = vec![command];
        args.extend(url);
        return crate::ipc::open(&args);
    }
    let number = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<u32>().ok()).ok_or(format!("bad {}", name));
    let (session_uid, session_gid) = (number("DESK_UID")?, number("DESK_GID")?);
    // Web pages never run as root: a root session's browser runs as nobody.
    let (uid, gid) = if session_uid == 0 { (65534, 65534) } else { (session_uid, session_gid) };
    let name = std::env::var("USER").unwrap_or_else(|_| "root".into());
    let downloads = if session_uid == 0 {
        // Root's home is closed to nobody.
        dir("/data/downloads")?;
        own("/data/downloads", uid, gid)?;
        "/data/downloads".to_string()
    } else {
        let downloads = format!("{}/Downloads", std::env::var("HOME").map_err(|_| "no HOME".to_string())?);
        user_folder(&downloads, uid, gid)?;
        downloads
    };
    // Settings, cookies and the cache stay outside the bundle, so that an update keeps them.
    // The parent is root's, so a user cannot put a link in their folder's place.
    let profile = format!("/data/{}-profile/{}", command, name);
    dir(&profile)?;
    own(&profile, uid, gid)?;
    std::fs::set_permissions(&profile, std::os::unix::fs::PermissionsExt::from_mode(0o700)).map_err(|e| e.to_string())?;
    // /tmp is kept per account until the next boot: a second start finds the running
    // Chromium through a socket there and hands it the address.
    let tmp = format!("/run/chromium/{}", uid);
    dir(&tmp)?;
    own(&tmp, uid, gid)?;
    std::fs::set_permissions(&tmp, std::os::unix::fs::PermissionsExt::from_mode(0o700)).map_err(|e| e.to_string())?;

    // A mount namespace of its own: nothing is left behind when the browser ends.
    // SAFETY: plain unshare of the mount namespace.
    if unsafe { libc::unshare(libc::CLONE_NEWNS) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    mount("none", "/", "none", libc::MS_REC | libc::MS_PRIVATE)?;
    mount(ROOT, ROOT, "none", libc::MS_BIND)?;
    let at = |p: &str| format!("{}{}", ROOT, p);
    for d in ["/dev", "/proc", "/sys"] {
        mount(d, &at(d), "none", libc::MS_BIND | libc::MS_REC)?;
    }
    for d in ["/dev/shm", "/run", "/home"] {
        mount("tmpfs", &at(d), "tmpfs", libc::MS_NOSUID | libc::MS_NODEV)?;
    }
    std::fs::set_permissions(at("/dev/shm"), std::os::unix::fs::PermissionsExt::from_mode(0o1777)).map_err(|e| e.to_string())?;
    mount(&tmp, &at("/tmp"), "none", libc::MS_BIND)?;
    // Mount points in the new, still root-only home; then it is handed to the user.
    let home = at(HOME);
    let inside_downloads = format!("{}/Downloads", home);
    dir(&inside_downloads)?;
    mount(&downloads, &inside_downloads, "none", libc::MS_BIND)?;
    own(&home, uid, gid)?;
    mount(&profile, &at("/profile"), "none", libc::MS_BIND)?;
    // The machine's names, accounts and time zone (the bundle has empty files for them).
    for file in ["/etc/resolv.conf", "/etc/hosts", "/etc/passwd", "/etc/localtime"] {
        if Path::new(file).exists() {
            mount(file, &at(file), "none", libc::MS_BIND)?;
        }
    }

    // A root session's browser is nobody, who cannot open the sound devices: lend them to
    // a group of the browser's own, for the speakers and the microphone.
    let audio = if session_uid == 0 { AUDIO_GROUP } else { gid };
    if session_uid == 0 {
        for device in std::fs::read_dir("/dev/snd").into_iter().flatten().flatten() {
            let path = device.path();
            std::os::unix::fs::chown(&path, None, Some(AUDIO_GROUP)).and_then(|_| std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o660))).map_err(|e| format!("{}: {}", path.display(), e))?;
        }
    }
    let _ = moorust_sound::enable_mic();
    if Path::new(BRIDGE).exists() {
        // The loopback card may have come after the login that handed the devices out.
        if session_uid != 0 {
            if let Some(card) = moorust_sound::loopback() {
                let ours = [format!("controlC{}", card), format!("pcmC{}D", card)];
                for device in std::fs::read_dir("/dev/snd").into_iter().flatten().flatten() {
                    if ours.iter().any(|o| device.file_name().to_string_lossy().starts_with(o.as_str())) {
                        std::os::unix::fs::chown(device.path(), Some(uid), Some(gid)).map_err(|e| e.to_string())?;
                    }
                }
            }
        }
        std::fs::write(at("/run/asound.conf"), TO_BRIDGE).map_err(|e| e.to_string())?;
        // The bundle has no such file; an empty one changes nothing.
        let target = at("/etc/asound.conf");
        if !Path::new(&target).exists() {
            std::fs::File::create(&target).map_err(|e| format!("{}: {}", target, e))?;
        }
        mount(&at("/run/asound.conf"), &target, "none", libc::MS_BIND)?;
    }

    // The sound library wants a group called "audio" for what programs playing at the same
    // time share: the group the sound devices belong to.
    let groups = std::fs::read_to_string("/etc/group").unwrap_or_default();
    let mut groups: String = groups.lines().filter(|l| !l.starts_with("audio:")).map(|l| format!("{}\n", l)).collect();
    groups.push_str(&format!("audio:x:{}:\n", audio));
    std::fs::write(at("/run/group"), groups).map_err(|e| e.to_string())?;
    mount(&at("/run/group"), &at("/etc/group"), "none", libc::MS_BIND)?;

    // Printing: libcups finds a server at this socket, kept by a helper that ends with the
    // browser. Without it the browser can still save a page as PDF itself.
    if let Err(e) = moorust_desk::print::cups::start(&at(moorust_desk::print::cups::SOCKET_IN), uid, gid, &downloads) {
        eprintln!("desk: {}: no printing: {}", command, e);
    }

    // A root session's socket is closed to nobody: connect now and pass the connection on.
    let socket = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| crate::session::SOCKET.into());
    let mut passed = None;
    if session_uid == 0 {
        let fd = UnixStream::connect(&socket).map_err(|e| format!("{}: {}", socket, e))?.into_raw_fd();
        // SAFETY: let the browser inherit this one descriptor.
        unsafe { libc::fcntl(fd, libc::F_SETFD, 0) };
        passed = Some(fd);
    } else {
        std::fs::File::create(at("/run/wayland-0")).map_err(|e| e.to_string())?;
        mount(&socket, &at("/run/wayland-0"), "none", libc::MS_BIND)?;
    }
    if browser == Browser::Chrome {
        dir(&at("/opt/google/chrome"))?;
        mount(&format!("{}/chrome", CHROME), &at("/opt/google/chrome"), "none", libc::MS_BIND)?;
    }
    mount("none", ROOT, "none", libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY)?;

    std::env::set_current_dir(ROOT).map_err(|e| e.to_string())?;
    mount(".", "/", "none", libc::MS_MOVE)?;
    std::os::unix::fs::chroot(".").map_err(|e| format!("chroot: {}", e))?;
    std::env::set_current_dir(HOME).map_err(|e| e.to_string())?;
    // SAFETY: dropping privileges for good, groups first.
    if unsafe { libc::setgroups(1, &audio) != 0 || libc::setgid(gid) != 0 || libc::setuid(uid) != 0 } {
        return Err(format!("cannot drop privileges: {}", std::io::Error::last_os_error()));
    }
    first_settings();
    let mut c = Command::new(browser.program());
    c.env_clear().env("HOME", HOME).env("USER", &name).env("LOGNAME", &name).env("PATH", "/usr/bin:/bin").env("LANG", "C.UTF-8").env("XDG_RUNTIME_DIR", "/tmp").env("CUPS_SERVER", moorust_desk::print::cups::SOCKET_IN);
    match passed {
        Some(fd) => c.env("WAYLAND_SOCKET", fd.to_string()),
        None => c.env("WAYLAND_DISPLAY", "/run/wayland-0"),
    };
    // Software drawing over wl_shm; there is no keyring to keep the password key in.
    c.args(["--ozone-platform=wayland", "--disable-gpu", "--no-first-run", "--no-default-browser-check", "--password-store=basic", "--user-data-dir=/profile", "--disk-cache-size=268435456"]);
    if let Some(u) = url {
        // After "--" an address is never read as an option.
        c.args(["--", u]);
    }
    Err(format!("{}: {}", command, c.exec()))
}
