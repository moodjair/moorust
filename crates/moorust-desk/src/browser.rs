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

pub fn run(url: Option<&str>) -> Result<(), String> {
    if !std::path::Path::new(ROOT).join("usr/bin/moo-browser").exists() {
        let message = "echo 'The browser is not installed.'; echo; echo 'Unpack the bundle into /data:'; echo '  wget -O /tmp/b.tgz URL && tar -xzf /tmp/b.tgz -C /data'; echo; echo 'Press Enter'; read x";
        return crate::term::run(Some(message));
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
