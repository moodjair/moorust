//! `desk browser`: the browser is a separate bundle (Servo and the libraries it needs) in
//! /data/browser, run in its own view of the file system.

use std::ffi::CString;
use std::os::unix::process::CommandExt;
use std::process::Command;

const ROOT: &str = "/data/browser";

fn mount(source: &str, target: &str, kind: &str, flags: libc::c_ulong) -> Result<(), String> {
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
        if let Err(e) = install(line.trim()) {
            println!("Not installed: {}", e);
        }
        println!("\nPress Enter to close.");
        let _ = std::io::stdin().read_line(&mut line);
    }
    Ok(())
}

pub fn run(url: Option<&str>, from: Option<&str>) -> Result<(), String> {
    match (url, from) {
        (Some("install"), Some(from)) => return install(from),
        (Some("install"), None) => return Err("usage: desk browser install URL|FILE".into()),
        (Some("setup"), _) => return setup(),
        _ => {}
    }
    if !std::path::Path::new(ROOT).join("usr/bin/moo-browser").exists() {
        return crate::term::run(Some("/bin/desk browser setup"));
    }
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
    let _ = std::fs::create_dir_all("/data/browser-profile");
    let _ = std::fs::create_dir_all(at("/profile"));
    mount("/data/browser-profile", &at("/profile"), "none", libc::MS_BIND)?;
    let _ = std::fs::create_dir_all("/dev/shm");
    mount("tmpfs", &at("/dev/shm"), "tmpfs", 0)?;
    let _ = std::fs::copy("/etc/resolv.conf", at("/etc/resolv.conf"));
    std::os::unix::fs::chroot(ROOT).map_err(|e| e.to_string())?;
    std::env::set_current_dir("/tmp").map_err(|e| e.to_string())?;
    let mut c = Command::new("/usr/bin/moo-browser");
    c.env("HOME", "/tmp").env("PATH", "/usr/bin:/bin").env("LIBGL_ALWAYS_SOFTWARE", "1");
    if let Some(u) = url {
        c.arg(u);
    }
    Err(format!("moo-browser: {}", c.exec()))
}
