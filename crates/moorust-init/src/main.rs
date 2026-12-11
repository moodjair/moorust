mod bootlog;
mod storage;
mod tune;

use std::ffi::CStr;
use std::fs;
use std::time::Instant;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread;
use std::time::Duration;

use rustix::mount::{mount, MountFlags};
use rustix::process::{waitpid, Pid, WaitOptions};
use rustix::system::{reboot, sethostname, uname, RebootCommand};

struct MountSpec {
    source: &'static str,
    target: &'static str,
    fstype: &'static str,
    flags: MountFlags,
    data: &'static str,
}

fn mount_filesystems() {
    let mounts = [
        MountSpec {
            source: "devtmpfs",
            target: "/dev",
            fstype: "devtmpfs",
            flags: MountFlags::NOSUID,
            data: "mode=0755",
        },
        MountSpec {
            source: "devpts",
            target: "/dev/pts",
            fstype: "devpts",
            flags: MountFlags::NOSUID | MountFlags::NOEXEC,
            data: "mode=0620",
        },
        MountSpec {
            source: "proc",
            target: "/proc",
            fstype: "proc",
            flags: MountFlags::NODEV | MountFlags::NOEXEC | MountFlags::NOSUID,
            data: "",
        },
        MountSpec {
            source: "sysfs",
            target: "/sys",
            fstype: "sysfs",
            flags: MountFlags::NODEV | MountFlags::NOEXEC | MountFlags::NOSUID,
            data: "",
        },
        MountSpec {
            source: "cgroup2",
            target: "/sys/fs/cgroup",
            fstype: "cgroup2",
            flags: MountFlags::NODEV | MountFlags::NOEXEC | MountFlags::NOSUID,
            data: "",
        },
        MountSpec {
            source: "tmpfs",
            target: "/dev/shm",
            fstype: "tmpfs",
            flags: MountFlags::NODEV | MountFlags::NOSUID,
            data: "mode=1777",
        },
        MountSpec {
            source: "tmpfs",
            target: "/run",
            fstype: "tmpfs",
            flags: MountFlags::NODEV | MountFlags::NOSUID,
            data: "mode=0755",
        },
        MountSpec {
            source: "tmpfs",
            target: "/tmp",
            fstype: "tmpfs",
            flags: MountFlags::NODEV | MountFlags::NOSUID,
            data: "mode=1777",
        },
    ];

    for spec in &mounts {
        if let Err(err) = fs::create_dir_all(spec.target) {
            eprintln!("[init] failed to create {}: {}", spec.target, err);
            continue;
        }
        if let Err(err) = mount(
            spec.source,
            spec.target,
            spec.fstype,
            spec.flags,
            spec.data,
        ) {
            if err != rustix::io::Errno::BUSY {
                eprintln!("[init] mount {} -> {} failed: {}", spec.source, spec.target, err);
            }
        }
    }
}

fn print_banner() {
    let info = uname();
    let release = info.release().to_string_lossy();
    let machine = info.machine().to_string_lossy();

    println!();
    println!("================================================");
    let desktop = std::path::Path::new("/bin/desk").exists();
    let name = if desktop { "MooRust" } else { "MooRust CLI" };
    println!("  {} v{} (Pure Rust Userspace)", name, include_str!("../../../VERSION").trim());
    if desktop {
        println!("  Desktop: type 'desk' to start it");
    }
    println!("  Kernel : Linux {} ({})", release, machine);
    println!("  Apps   : sh, nano, mc, top, ifconfig, ip, ssh");
    println!("================================================");
    println!("Type 'help' for commands. Run 'passwd' to protect the console and allow SSH passwords.");
    println!();
}

/// How readily the kernel may kill a program when memory runs out: -1000 never, 0 as usual.
/// A browser eating all memory must not take SSH or the service manager with it, so those
/// are protected. Children inherit the value of whoever starts them, so every program init
/// starts gets its value set explicitly (otherwise all would inherit init's -1000).
const OOM_NORMAL: &CStr = c"0";
/// Remote access and the service manager: what you need to fix a machine in trouble.
const OOM_ESSENTIAL: &CStr = c"-900";
/// Helpers the network and new hardware depend on; small, so rarely chosen anyway.
const OOM_HELPER: &CStr = c"-500";

fn set_oom_score(score: &CStr) {
    // SAFETY: async-signal-safe calls with a constant path and a valid buffer.
    unsafe {
        let fd = libc::open(c"/proc/self/oom_score_adj".as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        if fd >= 0 {
            libc::write(fd, score.as_ptr().cast(), score.to_bytes().len());
            libc::close(fd);
        }
    }
}

/// Run the child with this OOM score (set between fork and exec).
fn oom_score<'a>(cmd: &'a mut Command, score: &'static CStr) -> &'a mut Command {
    // SAFETY: only open/write/close run between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            set_oom_score(score);
            Ok(())
        })
    }
}

/// A program started the ordinary way: normal OOM score.
fn command(path: &str) -> Command {
    let mut cmd = Command::new(path);
    oom_score(&mut cmd, OOM_NORMAL);
    cmd
}

/// Start the program that loads drivers for the hardware present and plugged in later,
/// and wait until those present now are in (disks must exist before they are mounted).
fn load_kernel_modules() -> Option<Child> {
    // The kernel runs this when it needs a filesystem, a firewall expression and so on.
    let _ = fs::write("/proc/sys/kernel/modprobe", "/bin/modprobe");
    if fs::metadata("/lib/modules/modules.dep").is_err() {
        return None;
    }
    let mut child = spawn_watcher()?;
    let end = Instant::now() + Duration::from_secs(25);
    while fs::metadata("/run/modules.settled").is_err() && Instant::now() < end {
        if !matches!(child.try_wait(), Ok(None)) {
            return None;
        }
        thread::sleep(Duration::from_millis(100));
    }
    Some(child)
}

fn spawn_watcher() -> Option<Child> {
    quiet(oom_score(&mut command("/bin/modprobe"), OOM_HELPER).arg("--watch").env("PATH", "/bin"), "modprobe")
        .spawn()
        .map_err(|e| eprintln!("[init] failed to start modprobe: {}", e))
        .ok()
}

/// Modules named in /etc/modules are loaded even without matching hardware.
fn load_listed_modules() {
    let list = fs::read_to_string("/etc/modules").unwrap_or_default();
    for name in list.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        if let Err(e) = command("/bin/modprobe").arg(name).status() {
            eprintln!("[init] modprobe {}: {}", name, e);
        }
    }
}

fn init_network() {
    match command("/bin/netctl").arg("init").status() {
        Ok(status) if status.success() => {}
        Ok(status) => eprintln!("[init] netctl exited with {}", status),
        Err(err) => eprintln!("[init] failed to run /bin/netctl: {}", err),
    }
}

/// Background programs write to /var/log/NAME.log, not over what is on the screen.
fn quiet<'a>(cmd: &'a mut Command, name: &str) -> &'a mut Command {
    let _ = fs::create_dir_all("/var/log");
    match fs::OpenOptions::new().create(true).append(true).open(format!("/var/log/{}.log", name)) {
        Ok(log) => match log.try_clone() {
            Ok(copy) => cmd.stdout(log).stderr(copy),
            Err(_) => cmd,
        },
        Err(_) => cmd,
    }
}

fn spawn_service(path: &str) -> Option<Child> {
    let name = path.rsplit('/').next().unwrap_or("service");
    let mut cmd = command(path);
    if matches!(name, "sshd" | "svcd") {
        oom_score(&mut cmd, OOM_ESSENTIAL);
    }
    match quiet(cmd.env("PATH", "/bin"), name).spawn() {
        Ok(child) => Some(child),
        Err(err) => {
            eprintln!("[init] failed to spawn {}: {}", path, err);
            None
        }
    }
}

/// Turn NumLock on for the text consoles, as most people expect on a PC keyboard.
fn numlock_on() {
    const KDGKBLED: libc::c_ulong = 0x4B64;
    const KDSKBLED: libc::c_ulong = 0x4B65;
    for vt in 1..=6 {
        let Ok(tty) = fs::OpenOptions::new().read(true).open(format!("/dev/tty{}", vt)) else {
            continue;
        };
        let fd = std::os::fd::AsRawFd::as_raw_fd(&tty);
        let mut flags: u8 = 0;
        // SAFETY: KDGKBLED writes one byte; KDSKBLED takes the flags by value.
        unsafe {
            if libc::ioctl(fd, KDGKBLED as _, &mut flags as *mut u8) == 0 {
                // Low nibble: the lock state now; high nibble: the default for this console.
                let on = (flags & 0x07) | 0x02;
                let default = ((flags >> 4) & 0x07) | 0x02;
                libc::ioctl(fd, KDSKBLED as _, ((default << 4) | on) as libc::c_ulong);
            }
        }
    }
}

/// The serial console cannot be a controlling terminal, so Ctrl+C would never arrive.
/// Run the shell on the real tty behind it, in its own session.
/// The desktop edition starts its desktop once, unless asked not to (`moorust.text`).
/// When it ends, the console login takes over as on the text edition.
fn desktop_wanted() -> bool {
    static TRIED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    !TRIED.swap(true, Ordering::SeqCst)
        && std::path::Path::new("/bin/desk").exists()
        && !fs::read_to_string("/proc/cmdline").unwrap_or_default().split_whitespace().any(|w| w == "moorust.text")
}

fn spawn_console_shell() -> Option<Child> {
    let active = fs::read_to_string("/sys/class/tty/console/active").unwrap_or_default();
    // tty0 means "whichever VT is in front" and cannot be a controlling terminal.
    let name = active.split_whitespace().last().map(|n| if n == "tty0" { "tty1" } else { n });
    let term = match name {
        Some(n) if n.starts_with("tty") && n.as_bytes().get(3).is_some_and(u8::is_ascii_digit) => {
            "linux"
        }
        _ => "xterm-256color",
    };
    let tty = name.and_then(|name| {
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!("/dev/{}", name))
            .ok()
    });
    let Some(tty) = tty else {
        return spawn_service("/bin/login");
    };
    if term == "linux" {
        // Start from a clean screen: no boot messages above the welcome text.
        let _ = std::io::Write::write_all(&mut &tty, b"\x1b[3J\x1b[H\x1b[2J");
    }
    let (Ok(input), Ok(output)) = (tty.try_clone(), tty.try_clone()) else {
        return spawn_service("/bin/login");
    };
    // Only on a real screen: a serial console has none to draw on.
    let desktop = term == "linux" && desktop_wanted();
    // The desktop raises its own protection; what it starts is normal again.
    let mut cmd = command(if desktop { "/bin/desk" } else { "/bin/login" });
    if desktop {
        cmd.arg("--boot");
    }
    cmd.env("PATH", "/bin")
        .env("HOME", "/root")
        .env("TERM", term)
        // The console login, its shell and the desktop all use UTF-8 text.
        .env("LANG", "C.UTF-8")
        .stdin(input)
        .stdout(output);
    // The screen is the desktop's: what it and its programs complain about goes to a log
    // (somewhere it can still be read after a window went missing).
    match fs::OpenOptions::new().create(true).append(true).open("/var/log/desk.log") {
        Ok(log) if desktop => cmd.stderr(log),
        _ => cmd.stderr(tty),
    };
    // SAFETY: only async-signal-safe syscalls run between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            rustix::process::setsid()?;
            rustix::process::ioctl_tiocsctty(rustix::stdio::stdin())?;
            Ok(())
        });
    }
    cmd.spawn()
        .map_err(|e| eprintln!("[init] failed to spawn console shell: {}", e))
        .ok()
}

fn reap_zombies() {
    while let Ok(Some(_)) = waitpid(None::<Pid>, WaitOptions::NOHANG) {}
}

/// Signal that asked for shutdown: SIGUSR2 powers off, SIGTERM reboots.
static SHUTDOWN: AtomicI32 = AtomicI32::new(0);

extern "C" fn request_shutdown(signal: libc::c_int) {
    SHUTDOWN.store(signal, Ordering::SeqCst);
}

/// True once no process other than init is left (init reaps them all).
fn all_gone() -> bool {
    reap_zombies();
    matches!(waitpid(None::<Pid>, WaitOptions::NOHANG), Err(rustix::io::Errno::CHILD))
}

fn shutdown(signal: i32) -> ! {
    println!("[init] stopping processes...");
    rustix::fs::sync();
    // SAFETY: from PID 1, -1 means every other process.
    unsafe { libc::kill(-1, libc::SIGTERM) };
    // Up to 5 seconds, so services (and svcd, which stops them) can finish writing.
    for _ in 0..100 {
        if all_gone() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    // SAFETY: as above.
    unsafe { libc::kill(-1, libc::SIGKILL) };
    thread::sleep(Duration::from_millis(100));
    reap_zombies();
    rustix::fs::sync();
    storage::unmount_persistent();
    rustix::fs::sync();
    let command = if signal == libc::SIGTERM {
        RebootCommand::Restart
    } else {
        RebootCommand::PowerOff
    };
    if let Err(e) = reboot(command) {
        eprintln!("[init] reboot failed: {}", e);
    }
    loop {
        thread::sleep(Duration::from_secs(60));
    }
}

/// `router setup` only writes this file; init runs the service while it exists.
const ROUTER_CONF: &str = "/etc/router.conf";

fn spawn_router() -> Option<Child> {
    quiet(oom_score(&mut command("/bin/netctl"), OOM_HELPER).args(["router", "daemon"]).env("PATH", "/bin"), "router")
        .spawn()
        .map_err(|e| eprintln!("[init] failed to start router: {}", e))
        .ok()
}

fn supervise_forever(mut bootlog: bootlog::BootLog) -> ! {
    // Firewalls must be in place before anything starts listening.
    match command("/bin/netctl").args(["firewall", "apply"]).status() {
        Ok(s) if s.success() => {}
        _ => eprintln!("[init] WARNING: the firewall is not active"),
    }
    if fs::metadata(ROUTER_CONF).is_ok() {
        match command("/bin/netctl").args(["router", "firewall"]).status() {
            Ok(s) if s.success() => {}
            _ => eprintln!("[init] WARNING: router firewall is not active"),
        }
    }
    let mut router: Option<Child> = None;
    let mut services: Option<Child> = None;
    let mut confirming = false;
    let mut wireless: Option<Child> = None;
    let mut bluetooth: Option<Child> = None;
    let mut sshd: Option<Child> = spawn_service("/bin/sshd");
    numlock_on();
    let mut shell: Option<Child> = spawn_console_shell();

    loop {
        let signal = SHUTDOWN.load(Ordering::SeqCst);
        if signal != 0 {
            shutdown(signal);
        }
        // An error means reap_zombies() already collected the child, so it has exited too.
        if sshd.as_mut().is_some_and(|c| !matches!(c.try_wait(), Ok(None))) {
            eprintln!("[init] sshd exited, restarting...");
            sshd = None;
        }
        if shell.as_mut().is_some_and(|c| !matches!(c.try_wait(), Ok(None))) {
            shell = None;
        }

        if router.as_mut().is_some_and(|c| !matches!(c.try_wait(), Ok(None))) {
            router = None;
        }

        if services.as_mut().is_some_and(|c| !matches!(c.try_wait(), Ok(None))) {
            services = None;
        }

        if wireless.as_mut().is_some_and(|c| !matches!(c.try_wait(), Ok(None))) {
            wireless = None;
        }
        if bluetooth.as_mut().is_some_and(|c| !matches!(c.try_wait(), Ok(None))) {
            bluetooth = None;
        }

        reap_zombies();
        bootlog.tick();

        // `wifi` saves networks here; the daemon connects while the file exists.
        if wireless.is_none() && fs::metadata("/etc/wifi.conf").is_ok() {
            wireless = quiet(oom_score(&mut command("/bin/wifi"), OOM_HELPER).arg("daemon").env("PATH", "/bin"), "wifi")
                .spawn()
                .map_err(|e| eprintln!("[init] failed to start wifi: {}", e))
                .ok();
        }
        // `bt on` makes /etc/bluetooth; the daemon keeps paired devices connected.
        if bluetooth.is_none() && fs::metadata("/etc/bluetooth").is_ok() && fs::metadata("/bin/bt").is_ok() {
            bluetooth = quiet(Command::new("/bin/bt").arg("daemon").env("PATH", "/bin"), "bluetooth")
                .spawn()
                .map_err(|e| eprintln!("[init] failed to start bt: {}", e))
                .ok();
        }
        if services.is_none() {
            services = spawn_service("/bin/svcd");
        }
        // Keep or give up a freshly installed update (does nothing otherwise).
        if !confirming {
            confirming = true;
            if let Err(e) = command("/bin/moorust").arg("confirm").env("PATH", "/bin").spawn() {
                eprintln!("[init] failed to run /bin/moorust: {}", e);
            }
        }
        if router.is_none() && fs::metadata(ROUTER_CONF).is_ok() {
            router = spawn_router();
        }
        if sshd.is_none() {
            thread::sleep(Duration::from_millis(500));
            sshd = spawn_service("/bin/sshd");
        }
        if shell.is_none() {
            shell = spawn_console_shell();
        }

        thread::sleep(Duration::from_millis(100));
    }
}

fn main() {
    mount_filesystems();
    // The kernel never kills PID 1 for memory; say so explicitly all the same (once /proc
    // is mounted, or there is nowhere to say it).
    set_oom_score(c"-1000");
    let _ = sethostname(b"moorust");
    let _ = fs::create_dir_all("/root");
    for signal in [libc::SIGUSR2, libc::SIGTERM] {
        // SAFETY: the handler only stores to an atomic.
        unsafe {
            libc::signal(signal, request_shutdown as extern "C" fn(libc::c_int) as libc::sighandler_t)
        };
    }
    // Kept for as long as init runs; if it dies, hardware plugged in later is ignored.
    let _watcher = load_kernel_modules();
    // Before anything reads /etc.
    let disk = storage::mount_persistent();
    let bootlog = bootlog::BootLog::begin();
    load_listed_modules();
    if let Ok(name) = fs::read_to_string("/etc/hostname") {
        let _ = sethostname(name.trim().as_bytes());
    }
    tune::apply();
    // After the sysctl settings (swappiness) and before services start using memory.
    let swap = moorust_health::swap::boot();
    init_network();
    print_banner();
    match disk {
        Some(device) => println!("Storage: {} keeps /etc, /root, /data and /var/log.", device),
        None => println!("Storage: RAM only, changes are lost at reboot."),
    }
    if let Ok(warning) = fs::read_to_string(storage::FS_WARNING) {
        println!("WARNING: {}", warning.trim());
    }
    match swap {
        Some(s) => println!("Swap   : {} (moorust swap)\n", s),
        None => println!("Swap   : off (moorust swap)\n"),
    }
    supervise_forever(bootlog);
}
