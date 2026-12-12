//! Programs added from Software that run on a Debian of their own: VS Code, ArtCraft,
//! Remmina, VLC, OnlyOffice. That Debian is an overlay over the Chromium add-on (so nothing
//! of it is copied again), kept in /data/apps; its packages are fetched on this machine by
//! its own `apt`, which checks the publisher's signature, only when somebody asks for them.
//! A program runs as the logged-in user, in a view of the file system with that user's
//! home, and keeps whatever sandbox it has.

use std::ffi::CString;
use std::fs;
use std::io::Read;
use std::os::fd::IntoRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::browser::{mount, own};
use crate::chromium::{Browser, ROOT as BASE};

const DATA: &str = "/data/apps";
const MERGED: &str = "/data/apps/root";

/// Where a program's package comes from.
enum Source {
    Debian,
    /// The publisher's own apt repository: its line, and the key it must be signed with.
    Repository { line: &'static str, key: &'static str },
    /// ArtCraft Launcher's signed release on GitHub.
    ArtCraft,
}

pub struct App {
    pub id: &'static str,
    pub name: &'static str,
    pub about: &'static str,
    /// The group of the start menu.
    pub group: &'static str,
    /// Free space asked for before installing, in MB.
    need: u64,
    /// What is installed; the first is the program itself.
    packages: &'static [&'static str],
    source: Source,
    program: &'static str,
    args: &'static [&'static str],
    env: &'static [(&'static str, &'static str)],
    /// A command of the same program for the MooRust terminal.
    command: Option<&'static str>,
}

pub const APPS: [App; 5] = [
    App {
        id: "artcraft",
        name: "ArtCraft Launcher",
        about: "ArtCraft's installer for PdfCraft, WordCraft and the others (from GitHub)",
        group: "Office",
        need: 600,
        packages: &["artcraft-launcher", "libegl1", "libegl-mesa0", "libgl1", "libgl1-mesa-dri", "libwayland-egl1", "libwayland-cursor0", "libxkbcommon-x11-0"],
        source: Source::ArtCraft,
        program: "/usr/bin/artcraft-launcher",
        args: &[],
        env: &[],
        command: None,
    },
    App {
        id: "vscode",
        name: "VS Code",
        about: "Microsoft's editor and terms, from packages.microsoft.com. About 1.5 GB",
        group: "Programming",
        need: 2200,
        packages: &["code", "git"],
        // Microsoft (Release signing), BC52 8686 B50D 79E3 39D3 721C EB3E 94AD BE12 29CF.
        source: Source::Repository { line: "https://packages.microsoft.com/repos/code stable main", key: include_str!("../../../scripts/keys/microsoft.asc") },
        program: "/usr/share/code/code",
        args: &["--ozone-platform=wayland", "--disable-gpu", "--password-store=basic"],
        env: &[],
        command: Some("code"),
    },
    App {
        id: "remmina",
        name: "Remmina",
        about: "Remote desktop (RDP and VNC), from Debian. About 350 MB",
        group: "Internet",
        need: 600,
        packages: &["remmina", "remmina-plugin-rdp", "remmina-plugin-vnc"],
        source: Source::Debian,
        program: "/usr/bin/remmina",
        args: &[],
        // GTK 3 draws its own title bar unless told the desktop does.
        env: &[("GDK_BACKEND", "wayland"), ("GTK_CSD", "0")],
        command: Some("remmina"),
    },
    App {
        id: "vlc",
        name: "VLC",
        about: "Media player, from Debian. About 750 MB",
        group: "Media",
        need: 1200,
        // VLC 3's interface only starts on X11, so it gets an X server of its own like OnlyOffice.
        packages: &["vlc", "vlc-plugin-qt", "vlc-plugin-video-output", "libgl1-mesa-dri", "xwayland", "openbox"],
        source: Source::Debian,
        program: "/usr/local/bin/moorust-x11",
        args: &["vlc"],
        env: &[],
        command: Some("vlc"),
    },
    App {
        id: "onlyoffice",
        name: "OnlyOffice",
        about: "Office documents, from onlyoffice.com (AGPL). About 1.8 GB",
        group: "Office",
        need: 2800,
        packages: &["onlyoffice-desktopeditors", "xwayland", "openbox", "libcups2"],
        // Ascensio System, E09C A29F 6E17 8040 EF22 B409 8320 CA65 CB2D E8E5.
        source: Source::Repository { line: "https://download.onlyoffice.com/repo/debian squeeze main", key: include_str!("../../../scripts/keys/onlyoffice.asc") },
        program: "/usr/local/bin/moorust-x11",
        args: &["onlyoffice-desktopeditors"],
        env: &[],
        command: None,
    },
];

/// ArtCraft Linux Release Signing Key, 2B76 741B 414A AD6C D33E 6312 13A0 05C0 B9D7 C3ED.
const ARTCRAFT_KEY: &str = include_str!("../../../scripts/keys/artcraft.asc");
const ARTCRAFT: &str = "https://github.com/storytold/craft-launcher/releases/latest/download";

/// OnlyOffice and VLC have no Wayland support: each gets an X server of its own, shown as
/// one window. The window manager inside draws nothing around the program and gives it all
/// of the screen (so the desktop's title bar is the only one, and no black frame is left);
/// MOORUST_TITLE is what the desktop names the window after (Xwayland says "Xwayland on :10").
const X11: &str = r#"#!/bin/sh
n=10
while [ -e /tmp/.X11-unix/X$n ]; do n=$((n+1)); done
case "$1" in
    vlc) export MOORUST_TITLE="VLC media player" ;;
    onlyoffice-desktopeditors) export MOORUST_TITLE="ONLYOFFICE" ;;
    *) export MOORUST_TITLE="$1" ;;
esac
cat > /tmp/openbox-rc.xml <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<openbox_config xmlns="http://openbox.org/3.4/rc">
  <applications>
    <application class="*" type="normal"><decor>no</decor><maximized>yes</maximized></application>
  </applications>
</openbox_config>
EOF
Xwayland :$n -nolisten tcp -geometry 1200x700 &
x=$!
export DISPLAY=:$n QT_QPA_PLATFORM=xcb
i=0
while [ ! -S /tmp/.X11-unix/X$n ] && [ $i -lt 100 ]; do sleep 0.2; i=$((i+1)); done
openbox --config-file /tmp/openbox-rc.xml &
"$@"
kill $x
"#;

pub fn find(id: &str) -> Option<&'static App> {
    APPS.iter().find(|a| a.id == id)
}

fn marker(id: &str) -> String {
    format!("{}/installed/{}", DATA, id)
}

/// The version installed, if it is (and the add-on it runs on is there).
pub fn version(id: &str) -> Option<String> {
    let v = fs::read_to_string(marker(id)).ok()?;
    Browser::Chromium.installed().then(|| v.trim().to_string())
}

fn mounted() -> bool {
    fs::read_to_string("/proc/mounts").unwrap_or_default().lines().any(|l| l.split_whitespace().nth(1) == Some(MERGED))
}

/// Take the overlay away: before the add-on below it is replaced or removed.
pub fn unmount() {
    if mounted() {
        // SAFETY: plain syscall with a constant path.
        unsafe { libc::umount2(c"/data/apps/root".as_ptr(), libc::MNT_DETACH) };
    }
}

/// Show the programs' Debian at /data/apps/root; it stays until a reboot.
fn mount_root() -> Result<(), String> {
    if mounted() {
        return Ok(());
    }
    for d in ["upper", "work", "root", "installed"] {
        fs::create_dir_all(format!("{}/{}", DATA, d)).map_err(|e| format!("{}/{}: {}", DATA, d, e))?;
    }
    let _ = Command::new("/bin/modprobe").arg("overlay").stderr(Stdio::null()).status();
    let options = CString::new(format!("lowerdir={},upperdir={}/upper,workdir={}/work", BASE, DATA, DATA)).map_err(|e| e.to_string())?;
    // SAFETY: valid strings.
    let r = unsafe { libc::mount(c"overlay".as_ptr(), c"/data/apps/root".as_ptr(), c"overlay".as_ptr(), 0, options.as_ptr().cast()) };
    if r != 0 {
        return Err(format!("cannot mount {}: {}", MERGED, std::io::Error::last_os_error()));
    }
    Ok(())
}

fn write(path: &str, text: &str, mode: u32) -> Result<(), String> {
    let path = format!("{}{}", MERGED, path);
    if let Some(parent) = Path::new(&path).parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {}", path, e))?;
    }
    fs::write(&path, text).and_then(|()| fs::set_permissions(&path, fs::Permissions::from_mode(mode))).map_err(|e| format!("{}: {}", path, e))
}

/// What `apt` needs that the add-on was packed without.
fn prepare() -> Result<(), String> {
    for d in ["/var/lib/dpkg/info", "/var/lib/dpkg/updates", "/var/lib/dpkg/triggers", "/var/lib/apt/lists/partial", "/var/cache/apt/archives/partial", "/var/log/apt"] {
        fs::create_dir_all(format!("{}{}", MERGED, d)).map_err(|e| e.to_string())?;
    }
    let status = format!("{}/var/lib/dpkg/status", MERGED);
    if !Path::new(&status).exists() {
        // The accounts a new Debian starts with: its packages add their own to these.
        let master = |name: &str| fs::read_to_string(format!("{}/usr/share/base-passwd/{}.master", MERGED, name)).map_err(|e| format!("{}.master: {}", name, e));
        write("/etc/passwd", &(master("passwd")? + "_apt:x:42:65534::/nonexistent:/usr/sbin/nologin\n"), 0o644)?;
        write("/etc/group", &master("group")?, 0o644)?;
        write("/etc/shadow", "", 0o640)?;
        write("/etc/gshadow", "", 0o640)?;
        // Last: its presence says that the rest is done.
        write("/var/lib/dpkg/status", "", 0o644)?;
    }
    write("/etc/apt/apt.conf.d/99moorust", "APT::Sandbox::User \"root\";\nAPT::Install-Recommends \"false\";\nAcquire::Languages \"none\";\n", 0o644)?;
    // Installing must not start services.
    write("/usr/sbin/policy-rc.d", "#!/bin/sh\nexit 101\n", 0o755)?;
    // Programs that try an IPv6 address first should not get stuck on a network without it.
    write("/etc/gai.conf", "precedence ::ffff:0:0/96  100\n", 0o644)?;
    write("/usr/local/bin/moorust-x11", X11, 0o755)
}

/// Run a program of that Debian as root, for installing: its output; the last error it
/// reports when it fails.
fn inside(args: &[&str]) -> Result<String, String> {
    let mut c = Command::new(args[0]);
    c.args(&args[1..]).env_clear().env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin").env("DEBIAN_FRONTEND", "noninteractive").env("HOME", "/root").env("LANG", "C.UTF-8").stdin(Stdio::null());
    // SAFETY: this process has one thread; mounts and a chroot between fork and exec.
    unsafe {
        c.pre_exec(|| {
            let enter = || -> Result<(), String> {
                if libc::unshare(libc::CLONE_NEWNS) != 0 {
                    return Err("unshare".into());
                }
                mount("none", "/", "none", libc::MS_REC | libc::MS_PRIVATE)?;
                for d in ["/dev", "/proc", "/sys"] {
                    mount(d, &format!("{}{}", MERGED, d), "none", libc::MS_BIND | libc::MS_REC)?;
                }
                for d in ["/run", "/tmp"] {
                    mount("tmpfs", &format!("{}{}", MERGED, d), "tmpfs", 0)?;
                }
                mount("/etc/resolv.conf", &format!("{}/etc/resolv.conf", MERGED), "none", libc::MS_BIND)?;
                std::os::unix::fs::chroot(MERGED).map_err(|e| e.to_string())?;
                std::env::set_current_dir("/").map_err(|e| e.to_string())
            };
            enter().map_err(std::io::Error::other)
        });
    }
    let out = c.output().map_err(|e| format!("{}: {}", args[0], e))?;
    let (said, errors) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let log = format!("$ {}\n{}{}", args.join(" "), said, errors);
    let _ = fs::OpenOptions::new().create(true).append(true).open(format!("{}/install.log", DATA)).and_then(|mut f| std::io::Write::write_all(&mut f, log.as_bytes()));
    if out.status.success() {
        return Ok(said.into_owned());
    }
    let why = errors.lines().find(|l| l.starts_with("E:")).or_else(|| errors.lines().rev().find(|l| !l.trim().is_empty())).unwrap_or("failed");
    Err(format!("{} (see {}/install.log)", why, DATA))
}

/// MB free on the data disk.
fn free() -> u64 {
    // SAFETY: zeroed is a valid statvfs to be filled.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: valid path and struct.
    if unsafe { libc::statvfs(c"/data".as_ptr(), &mut s) } != 0 {
        return u64::MAX;
    }
    (s.f_bavail as u64 * s.f_frsize as u64) >> 20
}

/// The name of ArtCraft's Debian package in its list of checksums, and its checksum.
fn artcraft_package(sums: &str) -> Option<(&str, &str)> {
    sums.lines().find_map(|l| {
        let (sum, name) = l.split_once(char::is_whitespace)?;
        let name = name.trim().trim_start_matches('*').trim_start_matches("./");
        let plain = name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
        (plain && name.starts_with("artcraft-launcher-") && name.ends_with("-linux-x86_64.deb")).then_some((name, sum))
    })
}

/// The version in the name of ArtCraft's package.
fn artcraft_version(name: &str) -> &str {
    name.trim_start_matches("artcraft-launcher-").trim_end_matches("-linux-x86_64.deb")
}

/// The name and checksum of ArtCraft's newest package, from its signed list.
fn latest_artcraft() -> Result<(String, String), String> {
    let staging = format!("{}/download", DATA);
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
    let (sums, signature) = (format!("{}/SHA256SUMS.txt", staging), format!("{}/SHA256SUMS.txt.asc", staging));
    crate::addons::fetch(&format!("{}/SHA256SUMS.txt", ARTCRAFT), &sums)?;
    crate::addons::fetch(&format!("{}/SHA256SUMS.txt.asc", ARTCRAFT), &signature)?;
    crate::addons::check_signature(&sums, &signature, ARTCRAFT_KEY)?;
    let list = fs::read_to_string(&sums).map_err(|e| e.to_string())?;
    let (name, sum) = artcraft_package(&list).ok_or("ArtCraft's list has no package for this computer")?;
    let _ = fs::remove_dir_all(&staging);
    Ok((name.to_string(), sum.to_string()))
}

/// Download ArtCraft's package into the programs' Debian and check it; its path there.
fn fetch_artcraft() -> Result<&'static str, String> {
    let (name, sum) = latest_artcraft()?;
    let deb = format!("{}/var/cache/artcraft-launcher.deb", MERGED);
    crate::addons::fetch(&format!("{}/{}", ARTCRAFT, name), &deb)?;
    crate::addons::check_sum(&deb, &sum)?;
    Ok("/var/cache/artcraft-launcher.deb")
}

/// The installed and the newest version from `apt-cache policy`.
fn policy(said: &str) -> Option<(&str, &str)> {
    let field = |name: &str| said.lines().find_map(|l| l.trim().strip_prefix(name)).map(str::trim);
    Some((field("Installed:")?, field("Candidate:")?))
}

/// The installed programs whose publisher has a newer version: id and version.
pub fn updates() -> Result<Vec<(&'static str, String)>, String> {
    let mine: Vec<&App> = APPS.iter().filter(|a| version(a.id).is_some()).collect();
    let mut found = Vec::new();
    if mine.is_empty() {
        return Ok(found);
    }
    mount_root()?;
    prepare()?;
    inside(&["/usr/bin/apt-get", "update"])?;
    for app in mine {
        if let Source::ArtCraft = app.source {
            let (name, _) = latest_artcraft()?;
            let (new, old) = (artcraft_version(&name), version(app.id).unwrap_or_default());
            if old.split('-').next() != Some(new) {
                found.push((app.id, new.to_string()));
            }
        } else if let Some((old, new)) = policy(&inside(&["/usr/bin/apt-cache", "policy", app.packages[0]])?) {
            if old != new {
                found.push((app.id, new.to_string()));
            }
        }
    }
    Ok(found)
}

pub fn install(app: &App) -> Result<(), String> {
    if !Browser::Chromium.installed() {
        return Err("install Chromium first: this runs on its libraries".into());
    }
    let have = free();
    if version(app.id).is_none() && have < app.need {
        return Err(format!("not enough space: {} MB free on /data, {} needs {} MB", have, app.name, app.need));
    }
    mount_root()?;
    prepare()?;
    let list = format!("/etc/apt/sources.list.d/{}.list", app.id);
    if let Source::Repository { line, key } = app.source {
        let keyring = format!("/usr/share/keyrings/{}.asc", app.id);
        write(&keyring, key, 0o644)?;
        write(&list, &format!("deb [arch=amd64 signed-by={}] {}\n", keyring, line), 0o644)?;
    }
    inside(&["/usr/bin/apt-get", "update"])?;
    // Other packages ask it questions while they are unpacked, so it goes first.
    inside(&["/usr/bin/apt-get", "install", "-y", "debconf"])?;
    let mut args = vec!["/usr/bin/apt-get", "install", "-y"];
    let mut packages = app.packages.to_vec();
    if let Source::ArtCraft = app.source {
        packages[0] = fetch_artcraft()?;
    }
    args.extend(&packages);
    inside(&args)?;
    let _ = inside(&["/usr/bin/apt-get", "clean"]);
    let _ = fs::remove_file(format!("{}/var/cache/artcraft-launcher.deb", MERGED));
    // The repository's own package may add a second line for the same repository.
    if matches!(app.source, Source::Repository { .. }) {
        for extra in ["/etc/apt/sources.list.d/vscode.sources", "/etc/apt/sources.list.d/onlyoffice.sources"] {
            if extra.contains(app.id) {
                let _ = fs::remove_file(format!("{}{}", MERGED, extra));
            }
        }
    }
    let version = inside(&["/usr/bin/dpkg-query", "-W", "-f", "${Version}", app.packages[0]])?;
    fs::write(marker(app.id), version.trim()).map_err(|e| e.to_string())?;
    if let Some(command) = app.command {
        fs::create_dir_all("/data/bin").map_err(|e| e.to_string())?;
        let path = format!("/data/bin/{}", command);
        let script = format!("#!/bin/sh\nexec /bin/desk app {} \"$@\"\n", app.id);
        fs::write(&path, script).and_then(|()| fs::set_permissions(&path, fs::Permissions::from_mode(0o755))).map_err(|e| format!("{}: {}", path, e))?;
    }
    Ok(())
}

pub fn remove(app: &App) -> Result<(), String> {
    let others: Vec<&App> = APPS.iter().filter(|a| a.id != app.id && Path::new(&marker(a.id)).exists()).collect();
    if let Some(command) = app.command {
        let _ = fs::remove_file(format!("/data/bin/{}", command));
    }
    let _ = fs::remove_file(marker(app.id));
    // With the last one the whole Debian goes, which frees all of it.
    if others.is_empty() {
        unmount();
        return fs::remove_dir_all(DATA).map_err(|e| format!("{}: {}", DATA, e));
    }
    mount_root()?;
    let mine: Vec<&str> = app.packages.iter().copied().filter(|p| !others.iter().any(|o| o.packages.contains(p))).collect();
    let _ = fs::remove_file(format!("{}/etc/apt/sources.list.d/{}.list", MERGED, app.id));
    let mut args = vec!["/usr/bin/apt-get", "remove", "--purge", "--autoremove", "-y"];
    args.extend(mine);
    inside(&args).map(|_| ())
}

/// The first `Name=` and `Exec=` of a .desktop file's main section. Read with care: the
/// user can put anything in that folder, and the desktop reads it as root.
pub fn desktop_file(path: &Path) -> Option<(String, String)> {
    let file = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(16 * 1024).read_to_string(&mut text).ok()?;
    parse_desktop(&text)
}

fn parse_desktop(text: &str) -> Option<(String, String)> {
    let mut main = false;
    let (mut name, mut exec) = (None, None);
    for line in text.lines() {
        if line.starts_with('[') {
            main = line.trim() == "[Desktop Entry]";
        } else if main {
            if line.trim() == "NoDisplay=true" {
                return None;
            }
            if let Some(v) = line.strip_prefix("Name=") {
                name.get_or_insert_with(|| v.chars().filter(|c| !c.is_control()).take(24).collect::<String>());
            }
            if let Some(v) = line.strip_prefix("Exec=") {
                exec.get_or_insert_with(|| v.to_string());
            }
        }
    }
    Some((name?, exec?))
}

/// An `Exec=` line as arguments: quotes taken off, the %f-like places left out.
fn words(exec: &str) -> Vec<String> {
    let (mut all, mut word, mut quoted, mut escaped, mut any) = (Vec::new(), String::new(), false, false, false);
    for c in exec.chars() {
        match c {
            c if escaped => {
                word.push(c);
                escaped = false;
            }
            '\\' => escaped = true,
            '"' => (quoted, any) = (!quoted, true),
            ' ' if !quoted => {
                if any || !word.is_empty() {
                    all.push(std::mem::take(&mut word));
                }
                any = false;
            }
            c => word.push(c),
        }
    }
    if any || !word.is_empty() {
        all.push(word);
    }
    all.retain(|w| !(w.len() == 2 && w.starts_with('%')));
    all
}

/// What the installed ArtCraft Launcher has put in the user's menu: names and files.
pub fn user_entries(home: &str) -> Vec<(String, PathBuf)> {
    if version("artcraft").is_none() {
        return Vec::new();
    }
    let mut found: Vec<(String, PathBuf)> = fs::read_dir(format!("{}/.local/share/applications", home))
        .into_iter()
        .flatten()
        .flatten()
        .take(64)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "desktop"))
        .filter_map(|p| desktop_file(&p).filter(|(_, exec)| !exec.contains("artcraft-launcher ") && !exec.ends_with("artcraft-launcher")).map(|(name, _)| (name, p)))
        .collect();
    found.sort();
    found
}

/// `desk app ID [FILE...]`, or `desk app artcraft --entry FILE.desktop` for what the
/// launcher installed.
pub fn run(args: &[String]) -> Result<(), String> {
    let app = args.first().and_then(|a| find(a)).ok_or("usage: desk app artcraft|vscode|remmina|vlc|onlyoffice [FILE...]")?;
    if version(app.id).is_none() {
        return Err(format!("{} is not installed: see Software in the menu", app.name));
    }
    // SAFETY: plain getter.
    if unsafe { libc::getuid() } != 0 || std::env::var_os("DESK_UID").is_none() {
        // The desktop starts it; names of files are made whole first.
        let here = std::env::current_dir().unwrap_or_else(|_| "/".into());
        let whole: Vec<String> = args[1..].iter().map(|a| if !a.starts_with('-') && !a.contains("://") && here.join(a).exists() { here.join(a).to_string_lossy().into_owned() } else { a.clone() }).collect();
        let mut send = vec!["app", app.id];
        send.extend(whole.iter().map(String::as_str));
        return crate::ipc::open(&send);
    }
    let number = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<u32>().ok()).ok_or(format!("bad {}", name));
    let (session_uid, session_gid) = (number("DESK_UID")?, number("DESK_GID")?);
    // As with the browsers, a root session's programs are nobody's.
    let (uid, gid) = if session_uid == 0 { (65534, 65534) } else { (session_uid, session_gid) };
    let name = std::env::var("USER").unwrap_or_else(|_| "root".into());
    let home = if session_uid == 0 {
        fs::create_dir_all("/data/downloads").map_err(|e| e.to_string())?;
        own("/data/downloads", uid, gid)?;
        "/data/downloads".to_string()
    } else {
        std::env::var("HOME").map_err(|_| "no HOME".to_string())?
    };
    let tmp = format!("/run/chromium/{}", uid);
    fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    own(&tmp, uid, gid)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    mount_root()?;

    // SAFETY: plain unshare of the mount namespace.
    if unsafe { libc::unshare(libc::CLONE_NEWNS) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    mount("none", "/", "none", libc::MS_REC | libc::MS_PRIVATE)?;
    mount(MERGED, MERGED, "none", libc::MS_BIND)?;
    let at = |p: &str| format!("{}{}", MERGED, p);
    for d in ["/dev", "/proc", "/sys"] {
        mount(d, &at(d), "none", libc::MS_BIND | libc::MS_REC)?;
    }
    for d in ["/dev/shm", "/run"] {
        mount("tmpfs", &at(d), "tmpfs", libc::MS_NOSUID | libc::MS_NODEV)?;
    }
    fs::set_permissions(at("/dev/shm"), fs::Permissions::from_mode(0o1777)).map_err(|e| e.to_string())?;
    mount(&tmp, &at("/tmp"), "none", libc::MS_BIND)?;
    // The user's own files at their own place, and the USB sticks.
    for d in [home.as_str(), "/media"] {
        if Path::new(d).is_dir() {
            fs::create_dir_all(at(d)).map_err(|e| e.to_string())?;
            mount(d, &at(d), "none", libc::MS_BIND | libc::MS_REC)?;
        }
    }
    for file in ["/etc/resolv.conf", "/etc/hosts", "/etc/passwd", "/etc/localtime"] {
        if Path::new(file).exists() {
            mount(file, &at(file), "none", libc::MS_BIND)?;
        }
    }
    // The group of the sound devices, as in chromium.rs.
    let audio = if session_uid == 0 { crate::chromium::AUDIO_GROUP } else { gid };
    if session_uid == 0 {
        for device in fs::read_dir("/dev/snd").into_iter().flatten().flatten() {
            let path = device.path();
            std::os::unix::fs::chown(&path, None, Some(audio)).and_then(|()| fs::set_permissions(&path, fs::Permissions::from_mode(0o660))).map_err(|e| format!("{}: {}", path.display(), e))?;
        }
    }
    let groups = fs::read_to_string("/etc/group").unwrap_or_default();
    let mut groups: String = groups.lines().filter(|l| !l.starts_with("audio:")).map(|l| format!("{}\n", l)).collect();
    groups.push_str(&format!("audio:x:{}:\n", audio));
    fs::write(at("/run/group"), groups).map_err(|e| e.to_string())?;
    mount(&at("/run/group"), &at("/etc/group"), "none", libc::MS_BIND)?;
    // Printing: the programs' libcups finds a server at this socket (see print/cups.rs).
    let downloads = if session_uid == 0 { home.clone() } else { format!("{}/Downloads", home) };
    if session_uid != 0 {
        if let Err(e) = crate::chromium::user_folder(&downloads, uid, gid) {
            eprintln!("desk: {}: {}", app.name, e);
        }
    }
    if let Err(e) = moorust_desk::print::cups::start(&at(moorust_desk::print::cups::SOCKET_IN), uid, gid, &downloads) {
        eprintln!("desk: {}: no printing: {}", app.name, e);
    }
    let socket = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| crate::session::SOCKET.into());
    let mut passed = None;
    if session_uid == 0 {
        let fd = UnixStream::connect(&socket).map_err(|e| format!("{}: {}", socket, e))?.into_raw_fd();
        // SAFETY: let the program inherit this one descriptor.
        unsafe { libc::fcntl(fd, libc::F_SETFD, 0) };
        passed = Some(fd);
    } else {
        fs::File::create(at("/run/wayland-0")).map_err(|e| e.to_string())?;
        mount(&socket, &at("/run/wayland-0"), "none", libc::MS_BIND)?;
    }
    mount("none", MERGED, "none", libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY)?;
    std::env::set_current_dir(MERGED).map_err(|e| e.to_string())?;
    mount(".", "/", "none", libc::MS_MOVE)?;
    std::os::unix::fs::chroot(".").map_err(|e| format!("chroot: {}", e))?;
    std::env::set_current_dir(&home).map_err(|e| e.to_string())?;
    // SAFETY: dropping privileges for good, groups first.
    if unsafe { libc::setgroups(1, &audio) != 0 || libc::setgid(gid) != 0 || libc::setuid(uid) != 0 } {
        return Err(format!("cannot drop privileges: {}", std::io::Error::last_os_error()));
    }

    let mut line: Vec<String> = std::iter::once(app.program).chain(app.args.iter().copied()).map(String::from).collect();
    match args.get(1).map(String::as_str) {
        // Read only now, with the user's rights.
        Some("--entry") => {
            let file = args.get(2).ok_or("which entry?")?;
            let (_, exec) = desktop_file(Path::new(file)).ok_or_else(|| format!("{}: no program in it", file))?;
            line = words(&exec);
        }
        _ => line.extend(args[1..].iter().cloned()),
    }
    let mut c = Command::new(line.first().ok_or("nothing to start")?);
    c.args(&line[1..]);
    c.env_clear().env("HOME", &home).env("USER", &name).env("LOGNAME", &name).env("PATH", "/usr/local/bin:/usr/bin:/bin").env("LANG", "C.UTF-8").env("XDG_RUNTIME_DIR", "/tmp").env("XDG_SESSION_TYPE", "wayland").env("CUPS_SERVER", moorust_desk::print::cups::SOCKET_IN);
    // There is no FUSE: AppImages unpack themselves instead.
    c.env("APPIMAGE_EXTRACT_AND_RUN", "1");
    c.envs(app.env.iter().copied());
    match passed {
        Some(fd) => c.env("WAYLAND_SOCKET", fd.to_string()),
        None => c.env("WAYLAND_DISPLAY", "/run/wayland-0"),
    };
    Err(format!("{}: {}", app.name, c.exec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_entries() {
        let text = "[Desktop Entry]\nName=PdfCraft\nExec=\"/home/a b/pdfcraft\" --x %F\n[Desktop Action new]\nName=Other\n";
        let (name, exec) = parse_desktop(text).unwrap();
        assert_eq!((name.as_str(), words(&exec)), ("PdfCraft", vec!["/home/a b/pdfcraft".to_string(), "--x".to_string()]));
        assert_eq!(parse_desktop("[Desktop Entry]\nName=x\nExec=y\nNoDisplay=true\n"), None);
    }

    #[test]
    fn versions() {
        assert_eq!(policy("code:\n  Installed: 1.0-1\n  Candidate: 1.1-1\n  Version table:\n"), Some(("1.0-1", "1.1-1")));
        assert_eq!(artcraft_version("artcraft-launcher-0.20.9-linux-x86_64.deb"), "0.20.9");
    }

    #[test]
    fn artcraft_list() {
        let sums = "aa  artcraft-launcher-1.0-linux-aarch64.deb\nbb  artcraft-launcher-1.0-linux-x86_64.deb\ncc  artcraft-launcher-1.0-linux-x86_64.deb.asc\n";
        assert_eq!(artcraft_package(sums), Some(("artcraft-launcher-1.0-linux-x86_64.deb", "bb")));
    }

    #[test]
    fn every_app_has_a_group_and_a_package() {
        for app in &APPS {
            assert!(["Internet", "Office", "Programming", "Media", "System"].contains(&app.group) && !app.packages.is_empty());
        }
    }
}
