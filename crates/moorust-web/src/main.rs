//! MooRust Web: the admin panel in a browser.
//!
//! `moorust-web on|off|status` switches it (and remembers, as a service), `moorust-web serve`
//! is what the service runs. It listens on 127.0.0.1 only: reach it with an SSH tunnel.
//!
//! Two processes: the front (no rights, in an empty jail, speaks HTTP) and the helper (root,
//! speaks only the fixed list in `proto` over a Unix socket and writes /var/log/web.log).
//!
//! TLS later: `server::serve_connection` works on any `Read + Write`, and `Front::secure`
//! turns on the cookies' `Secure` flag. A TLS acceptor wraps the TcpStream in `front_main`.

mod helper;
mod http;
mod limiter;
mod pages;
mod proto;
mod server;
mod session;

use std::net::{IpAddr, Ipv4Addr, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

const SERVICE: &str = "moorust-web";
const CONF: &str = "/etc/moorust/web.conf";
const DEFAULT_PORT: u16 = 8080;
/// The front's own user and group number: nobody else uses them.
const WEB_ID: u32 = 65100;
const RUN: &str = "/run/web";
const JAIL: &str = "/run/web/jail";
const MAX_CONNECTIONS: usize = 16;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["serve"] => serve(),
        ["on"] => switch(true),
        ["off"] => switch(false),
        ["status"] | [] => {
            print!("{}", status_text());
            Ok(())
        }
        _ => Err("usage: moorust-web on | off | status\n  on and off need an administrator; the setting is kept across reboots.\n  The panel listens on 127.0.0.1 only; reach it with: ssh -L 8080:127.0.0.1:8080 USER@ADDRESS".to_string()),
    };
    if let Err(e) = result {
        eprintln!("moorust-web: {}", e);
        std::process::exit(1);
    }
}

fn port() -> u16 {
    std::fs::read_to_string(CONF)
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.trim().strip_prefix("port="))
        .and_then(|p| p.trim().parse::<u16>().ok())
        .filter(|p| *p >= 1024)
        .unwrap_or(DEFAULT_PORT)
}

fn am_root() -> bool {
    // SAFETY: plain getter.
    unsafe { libc::getuid() == 0 }
}

fn service(args: &[&str]) -> Result<String, String> {
    let out = Command::new("/bin/service").args(args).output().map_err(|e| format!("/bin/service: {}", e))?;
    let text = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).trim().to_string();
    if out.status.success() {
        Ok(text)
    } else {
        Err(text)
    }
}

fn configured() -> bool {
    std::fs::metadata(format!("/etc/services/{}.conf", SERVICE)).is_ok()
}

fn disabled() -> bool {
    std::fs::metadata(format!("/etc/services/{}.disabled", SERVICE)).is_ok()
}

fn running() -> bool {
    std::fs::read_to_string(format!("/run/services/{}.status", SERVICE)).is_ok_and(|s| s.starts_with("running"))
}

fn switch(on: bool) -> Result<(), String> {
    if !am_root() {
        return Err(format!("this needs an administrator: sudo moorust-web {}", if on { "on" } else { "off" }));
    }
    if on {
        if !configured() {
            service(&["add", SERVICE, "--restart", "always", "--", "/bin/moorust-web", "serve"])?;
        } else if disabled() || !running() {
            service(&["enable", SERVICE])?;
        }
    } else if configured() {
        let _ = service(&["stop", SERVICE]);
        service(&["remove", SERVICE])?;
    }
    print!("{}", status_text());
    Ok(())
}

/// The first non-loopback IPv4 address of this machine, for the tunnel command.
fn own_address() -> Option<Ipv4Addr> {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills a linked list that freeifaddrs releases.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return None;
    }
    let mut found = None;
    let mut p = list;
    while !p.is_null() {
        // SAFETY: p is a node of the list returned above.
        let a = unsafe { &*p };
        if !a.ifa_addr.is_null() && unsafe { (*a.ifa_addr).sa_family } as i32 == libc::AF_INET && a.ifa_flags & libc::IFF_UP as u32 != 0 && a.ifa_flags & libc::IFF_LOOPBACK as u32 == 0 {
            // SAFETY: an AF_INET address is a sockaddr_in.
            let sin = unsafe { &*(a.ifa_addr as *const libc::sockaddr_in) };
            found = Some(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)));
            break;
        }
        p = a.ifa_next;
    }
    // SAFETY: the list came from getifaddrs.
    unsafe { libc::freeifaddrs(list) };
    found
}

pub fn status_text() -> String {
    let port = port();
    let state = if !configured() {
        "off".to_string()
    } else if running() {
        "on (running)".to_string()
    } else if disabled() {
        "off (disabled)".to_string()
    } else {
        "on (starting or stopped: see `service status moorust-web`)".to_string()
    };
    let mut out = format!("MooRust Web: {}\n", state);
    let user = std::env::var("SUDO_USER").or_else(|_| std::env::var("USER")).ok().filter(|u| !u.is_empty()).unwrap_or_else(|| "USER".into());
    let host = own_address().map_or("ADDRESS".to_string(), |a| a.to_string());
    out.push_str(&format!("Address : http://127.0.0.1:{} (this machine only)\n", port));
    out.push_str("From your computer, open a tunnel:\n");
    out.push_str(&format!("  ssh -L {}:127.0.0.1:{} {}@{}\n", port, port, user, host));
    out.push_str(&format!("then browse to http://127.0.0.1:{}\n", port));
    out.push_str("Log     : /var/log/web.log\n");
    out
}

// ---- serve ----

static CHILD: AtomicI32 = AtomicI32::new(0);
static STOPPING: AtomicBool = AtomicBool::new(false);

extern "C" fn stop(_: libc::c_int) {
    STOPPING.store(true, Ordering::SeqCst);
    let child = CHILD.load(Ordering::SeqCst);
    if child > 0 {
        // SAFETY: kill is async-signal-safe.
        unsafe { libc::kill(child, libc::SIGTERM) };
    }
}

fn check(r: libc::c_int, what: &str) -> Result<(), String> {
    if r < 0 {
        Err(format!("{}: {}", what, std::io::Error::last_os_error()))
    } else {
        Ok(())
    }
}

fn serve() -> Result<(), String> {
    if !am_root() {
        return Err("serve runs as root (the helper); start it with: moorust-web on".into());
    }
    let port = port();
    for dir in [RUN, JAIL] {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {}", dir, e))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    let socket = format!("{}/helper.sock", JAIL);
    let _ = std::fs::remove_file(&socket);
    let unix = std::os::unix::net::UnixListener::bind(&socket).map_err(|e| format!("{}: {}", socket, e))?;
    // Only the front's user may connect (the helper checks who is calling too).
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    let csocket = std::ffi::CString::new(socket).map_err(|e| e.to_string())?;
    // SAFETY: a valid C string.
    check(unsafe { libc::chown(csocket.as_ptr(), WEB_ID, WEB_ID) }, "chown")?;
    // Loopback only: there is no setting to change that.
    let tcp = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).map_err(|e| format!("cannot listen on 127.0.0.1:{}: {}", port, e))?;

    // SAFETY: no other threads exist yet.
    match unsafe { libc::fork() } {
        -1 => Err(format!("fork: {}", std::io::Error::last_os_error())),
        0 => {
            drop(unix);
            let e = front_main(tcp);
            eprintln!("moorust-web: front: {}", e);
            std::process::exit(1);
        }
        child => {
            drop(tcp);
            CHILD.store(child, Ordering::SeqCst);
            // SAFETY: installing handlers that only call async-signal-safe functions.
            unsafe {
                libc::signal(libc::SIGTERM, stop as *const () as usize);
                libc::signal(libc::SIGINT, stop as *const () as usize);
            }
            let helper = Arc::new(helper::Helper::new(helper::Paths::system(), Arc::new(helper::System), Box::new(helper::Real)));
            std::thread::spawn(move || helper::serve(unix, helper, WEB_ID));
            println!("moorust-web: listening on 127.0.0.1:{} (front pid {})", port, child);
            loop {
                let mut status = 0;
                // SAFETY: waiting for our own child.
                let r = unsafe { libc::waitpid(child, &mut status, 0) };
                if r == child {
                    std::process::exit(if STOPPING.load(Ordering::SeqCst) { 0 } else { 1 });
                }
                if r < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                    std::process::exit(1);
                }
            }
        }
    }
}

/// The front: gives up every right, then serves.
fn front_main(tcp: TcpListener) -> String {
    let dropped = (|| -> Result<(), String> {
        // SAFETY: plain system calls with valid arguments.
        unsafe {
            // Dies with the helper.
            check(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL), "prctl")?;
            let limit = libc::rlimit { rlim_cur: 256, rlim_max: 256 };
            check(libc::setrlimit(libc::RLIMIT_NOFILE, &limit), "setrlimit")?;
            let none = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            check(libc::setrlimit(libc::RLIMIT_CORE, &none), "setrlimit")?;
            check(libc::chdir(c"/run/web/jail".as_ptr()), "chdir")?;
            check(libc::chroot(c"/run/web/jail".as_ptr()), "chroot")?;
            check(libc::chdir(c"/".as_ptr()), "chdir")?;
            check(libc::setgroups(0, std::ptr::null()), "setgroups")?;
            check(libc::setgid(WEB_ID), "setgid")?;
            check(libc::setuid(WEB_ID), "setuid")?;
            check(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), "no_new_privs")?;
            if libc::setuid(0) == 0 {
                return Err("could still become root".into());
            }
        }
        Ok(())
    })();
    if let Err(e) = dropped {
        return format!("cannot drop rights: {}", e);
    }
    let front = Arc::new(server::Front::new(Box::new(server::SocketBackend { path: "/helper.sock".into() }), false));
    let active = Arc::new(AtomicUsize::new(0));
    for stream in tcp.incoming() {
        let Ok(mut stream) = stream else { continue };
        if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            active.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let (front, active) = (front.clone(), active.clone());
        std::thread::spawn(move || {
            let peer = stream.peer_addr().map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |a| a.ip());
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
            server::serve_connection(&front, &mut stream, peer);
            let _ = stream.shutdown(std::net::Shutdown::Both);
            active.fetch_sub(1, Ordering::SeqCst);
        });
    }
    "the listener ended".into()
}
