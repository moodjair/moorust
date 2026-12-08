use std::fs;
use std::process::{Child, Command};
use std::thread;
use std::time::Duration;

use rustix::mount::{mount, MountFlags};
use rustix::process::{waitpid, Pid, WaitOptions};
use rustix::system::{finit_module, sethostname, uname};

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
    println!("  MooRust OS v0.4.0 (Pure Rust Userspace)");
    println!("  Kernel : Linux {} ({})", release, machine);
    println!("  Apps   : sh, nano, mc, top, ping, telnet, ssh");
    println!("================================================");
    println!("Type 'help' for commands. SSH: pubkey or root / moorust");
    println!();
}

fn load_kernel_modules() {
    let Ok(entries) = fs::read_dir("/lib/modules") else {
        return;
    };
    let mut paths: Vec<_> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("ko"))
        .collect();
    paths.sort();

    for path in paths {
        if let Ok(file) = fs::File::open(&path) {
            if let Err(err) = finit_module(&file, c"", 0) {
                if err != rustix::io::Errno::EXIST && err != rustix::io::Errno::NODEV {
                    eprintln!("[init] module {} failed: {}", path.display(), err);
                }
            }
        }
    }
}

fn init_network() {
    match Command::new("/bin/netctl").arg("init").status() {
        Ok(status) if status.success() => {}
        Ok(status) => eprintln!("[init] netctl exited with {}", status),
        Err(err) => eprintln!("[init] failed to run /bin/netctl: {}", err),
    }
}

fn spawn_service(path: &str) -> Option<Child> {
    match Command::new(path).env("PATH", "/bin").spawn() {
        Ok(child) => Some(child),
        Err(err) => {
            eprintln!("[init] failed to spawn {}: {}", path, err);
            None
        }
    }
}

fn reap_zombies() {
    while let Ok(Some(_)) = waitpid(None::<Pid>, WaitOptions::NOHANG) {}
}

fn supervise_forever() -> ! {
    let mut sshd: Option<Child> = spawn_service("/bin/sshd");
    let mut shell: Option<Child> = spawn_service("/bin/sh");

    loop {
        if let Some(child) = sshd.as_mut() {
            if let Ok(Some(_status)) = child.try_wait() {
                eprintln!("[init] sshd exited, restarting...");
                sshd = None;
            }
        }
        if let Some(child) = shell.as_mut() {
            if let Ok(Some(_status)) = child.try_wait() {
                shell = None;
            }
        }

        reap_zombies();

        if sshd.is_none() {
            thread::sleep(Duration::from_millis(500));
            sshd = spawn_service("/bin/sshd");
        }
        if shell.is_none() {
            shell = spawn_service("/bin/sh");
        }

        thread::sleep(Duration::from_millis(100));
    }
}

fn main() {
    mount_filesystems();
    let _ = sethostname(b"moorust");
    load_kernel_modules();
    init_network();
    print_banner();
    supervise_forever();
}
