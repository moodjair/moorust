//! `desk browser`: the browser is a separate bundle (Servo and the libraries it needs) in
//! /data/browser, run in its own view of the file system.

use std::ffi::CString;
use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::Command;

const ROOT: &str = "/data/browser";

pub(crate) fn mount(source: &str, target: &str, kind: &str, flags: libc::c_ulong) -> Result<(), String> {
    let c = |s: &str| CString::new(s).map_err(|e| e.to_string());
    let (s, t, k) = (c(source)?, c(target)?, c(kind)?);
    // SAFETY: valid strings; no data argument.
    if unsafe { libc::mount(s.as_ptr(), t.as_ptr(), k.as_ptr(), flags, std::ptr::null()) } != 0 {
        return Err(format!("mount {}: {}", target, std::io::Error::last_os_error()));
    }
    Ok(())
}

/// Download (if it is an address) and unpack the bundle into /data/browser.
fn install(from: &str) -> Result<(), String> {
    // SAFETY: plain getter.
    if unsafe { libc::getuid() } != 0 {
        return Err("installing needs an administrator: sudo desk browser install URL".into());
    }
    let step = |program: &str, args: &[&str]| match Command::new(program).args(args).status() {
        Ok(s) if s.success() => Ok(()),
        Ok(_) => Err(format!("{} failed", program)),
        Err(e) => Err(format!("{}: {}", program, e)),
    };
    let fetched = "/data/.browser.tar.gz";
    let staging = "/data/.browser-new";
    let result = (|| {
        let file = if from.starts_with("http://") || from.starts_with("https://") {
            println!("Downloading {} ...", from);
            step("/bin/wget", &["-O", fetched, from])?;
            fetched
        } else {
            from
        };
        println!("Unpacking (this takes a while) ...");
        let _ = std::fs::remove_dir_all(staging);
        std::fs::create_dir_all(staging).map_err(|e| e.to_string())?;
        step("/bin/tar", &["-xzf", file, "-C", staging])?;
        let new = format!("{}/browser", staging);
        if !std::path::Path::new(&new).join("usr/bin/moo-browser").exists() {
            return Err("this is not a browser bundle".into());
        }
        if std::path::Path::new(ROOT).exists() {
            std::fs::remove_dir_all(ROOT).map_err(|e| e.to_string())?;
        }
        std::fs::rename(new, ROOT).map_err(|e| e.to_string())
    })();
    let _ = std::fs::remove_file(fetched);
    let _ = std::fs::remove_dir_all(staging);
    result.map(|()| println!("The browser is installed. Open it from the menu."))
}

/// Ask for the address, in the terminal window the menu opened.
fn setup() -> Result<(), String> {
    println!("The web browser is not installed yet (about 150 MB to download).\n");
    println!("Address or file of moorust-browser.tar.gz (empty to cancel):");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).map_err(|e| e.to_string())?;
    if !line.trim().is_empty() {
        // SAFETY: plain getter.
        let result = if unsafe { libc::getuid() } == 0 {
            install(line.trim())
        } else {
            match Command::new("/bin/sudo").args(["/bin/desk", "browser", "install", line.trim()]).status() {
                Ok(s) if s.success() => Ok(()),
                _ => Err("an administrator has to do this".into()),
            }
        };
        if let Err(e) = result {
            println!("Not installed: {}", e);
        }
        println!("\nPress Enter to close.");
        let _ = std::io::stdin().read_line(&mut line);
    }
    Ok(())
}

/// Two ends of a packet socket; the other end notices when one is closed.
fn socket_pair() -> Result<(OwnedFd, OwnedFd), String> {
    let mut fds = [0; 2];
    // SAFETY: socketpair fills two descriptors that are then owned here.
    unsafe {
        if libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, fds.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])))
    }
}

/// Open the installation question in a terminal belonging to the user.
fn ipc_setup() -> Result<(), String> {
    crate::ipc::open(&["term", "/bin/desk browser setup"])
}

/// Hand a directory to the browser's account, without following a link someone put there.
pub(crate) fn own(dir: &str, uid: u32, gid: u32) -> Result<(), String> {
    if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return Err(format!("{} is not a directory", dir));
    }
    std::os::unix::fs::lchown(dir, Some(uid), Some(gid)).map_err(|e| format!("{}: {}", dir, e))
}

pub fn run(url: Option<&str>, from: Option<&str>) -> Result<(), String> {
    match (url, from) {
        (Some("install"), Some(from)) => return install(from),
        (Some("install"), None) => return Err("usage: desk browser install URL|FILE".into()),
        (Some("setup"), _) => return setup(),
        _ => {}
    }
    if !std::path::Path::new(ROOT).join("usr/bin/moo-browser").exists() {
        // Under the desktop's launcher we are still root; the question is asked as the user.
        return match std::env::var("DESK_UID") {
            Ok(_) => ipc_setup(),
            Err(_) => crate::term::run(Some("/bin/desk browser setup")),
        };
    }
    // SAFETY: plain getter.
    if unsafe { libc::getuid() } != 0 || std::env::var_os("DESK_UID").is_none() {
        // Only the desktop starts it properly (also for root at a terminal): ask it to.
        let mut args = vec!["browser"];
        args.extend(url);
        return crate::ipc::open(&args);
    }
    let session_uid: u32 = std::env::var("DESK_UID").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let session_gid: u32 = std::env::var("DESK_GID").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    // Web pages never run as root: a root session's browser runs as nobody.
    let (uid, gid) = if session_uid == 0 { (65534, 65534) } else { (session_uid, session_gid) };
    let name = std::env::var("USER").unwrap_or_else(|_| "root".into());
    let home = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
    // Downloads go to the user's own folder; root's home is closed to nobody.
    let downloads = if session_uid == 0 { "/data/downloads".to_string() } else { format!("{}/Downloads", home) };
    // A mount namespace of its own: nothing is left behind when the browser ends.
    // SAFETY: plain unshare of the mount namespace.
    if unsafe { libc::unshare(libc::CLONE_NEWNS) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    mount("none", "/", "none", libc::MS_REC | libc::MS_PRIVATE)?;
    let at = |p: &str| format!("{}{}", ROOT, p);
    for dir in ["/dev", "/proc", "/run"] {
        mount(dir, &at(dir), "none", libc::MS_BIND | libc::MS_REC)?;
    }
    mount("tmpfs", &at("/tmp"), "tmpfs", 0)?;
    // Cookies and site data stay outside the bundle, so that an update keeps them.
    let profile = format!("/data/browser-profile/{}", name);
    for dir in [&profile, &downloads] {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {}", dir, e))?;
        own(dir, uid, gid)?;
    }
    for (from, to) in [(&profile, "/profile"), (&downloads, "/downloads")] {
        let _ = std::fs::create_dir_all(at(to));
        mount(from, &at(to), "none", libc::MS_BIND)?;
    }
    // A helper outside, running as the user, does the downloading.
    let (ours, theirs) = socket_pair()?;
    let mut helper = Command::new("/proc/self/exe");
    helper.args(["download-helper", &downloads]).stdin(theirs);
    if session_uid != 0 {
        use std::os::unix::process::CommandExt as _;
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            helper.pre_exec(move || {
                if libc::setgroups(0, std::ptr::null()) != 0 || libc::setgid(session_gid) != 0 || libc::setuid(session_uid) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    // Started through a middle process that leaves at once, so that init and not the
    // browser (which never waits for children) collects the helper when it ends.
    // SAFETY: fork and _exit are async-signal-safe.
    unsafe {
        helper.pre_exec(|| {
            match libc::fork() {
                -1 => Err(std::io::Error::last_os_error()),
                0 => Ok(()),
                _ => libc::_exit(0),
            }
        });
    }
    let _ = helper.spawn().map_err(|e| format!("downloads: {}", e))?.wait();
    let ours = ours.into_raw_fd();
    // SAFETY: let the browser inherit this end.
    unsafe { libc::fcntl(ours, libc::F_SETFD, 0) };
    // The desktop's socket belongs to the user; connect while still root and pass it on.
    let socket = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| crate::session::SOCKET.into());
    let socket = UnixStream::connect(&socket).map_err(|e| format!("{}: {}", socket, e))?.into_raw_fd();
    // SAFETY: let the browser inherit this one descriptor.
    unsafe { libc::fcntl(socket, libc::F_SETFD, 0) };
    let _ = std::fs::create_dir_all("/dev/shm");
    mount("tmpfs", &at("/dev/shm"), "tmpfs", 0)?;
    let _ = std::fs::copy("/etc/resolv.conf", at("/etc/resolv.conf"));
    std::os::unix::fs::chroot(ROOT).map_err(|e| e.to_string())?;
    std::env::set_current_dir("/tmp").map_err(|e| e.to_string())?;
    // SAFETY: dropping privileges for good, groups first.
    if unsafe { libc::setgroups(0, std::ptr::null()) != 0 || libc::setgid(gid) != 0 || libc::setuid(uid) != 0 } {
        return Err(format!("cannot drop privileges: {}", std::io::Error::last_os_error()));
    }
    let mut c = Command::new("/usr/bin/moo-browser");
    c.env("WAYLAND_SOCKET", socket.to_string()).env("DESK_DOWNLOAD_FD", ours.to_string()).env("HOME", "/tmp").env("PATH", "/usr/bin:/bin").env("LIBGL_ALWAYS_SOFTWARE", "1");
    if let Some(u) = url {
        c.arg(u);
    }
    Err(format!("moo-browser: {}", c.exec()))
}
