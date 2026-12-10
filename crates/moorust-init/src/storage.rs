//! Persistent storage: an ext4 filesystem labelled MOOPERSIST keeps changes to /etc and /root,
//! and holds /data and /var/log.

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::thread;
use std::time::{Duration, Instant};

use rustix::mount::{mount, mount_bind, unmount, MountFlags, UnmountFlags};

const LABEL: &[u8] = b"MOOPERSIST";
const MOUNT_POINT: &str = "/persist";
const KEPT: [&str; 2] = ["etc", "root"];
/// Plain directories on the disk: (name there, where it appears).
const BOUND: [(&str, &str); 2] = [("data", "/data"), ("log", "/var/log")];

/// True if `superblock` (the 1 KiB at offset 1024) is ext2/3/4 with our label.
fn is_ours(superblock: &[u8]) -> bool {
    if superblock.len() < 136 || superblock[56..58] != [0x53, 0xEF] {
        return false;
    }
    let label = &superblock[120..136];
    let end = label.iter().position(|&b| b == 0).unwrap_or(label.len());
    &label[..end] == LABEL
}

fn find_device() -> Option<String> {
    let mut names: Vec<String> = fs::read_dir("/sys/class/block")
        .ok()?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names.into_iter().map(|n| format!("/dev/{}", n)).find(|path| {
        let mut superblock = [0u8; 1024];
        fs::File::open(path)
            .and_then(|mut f| {
                f.seek(SeekFrom::Start(1024))?;
                f.read_exact(&mut superblock)
            })
            .is_ok_and(|()| is_ours(&superblock))
    })
}

/// Seconds to wait for a slow (USB) disk: `moorust.wait=N` on the kernel command line.
fn wait_time(cmdline: &str) -> Duration {
    let seconds = cmdline
        .split_whitespace()
        .find_map(|w| w.strip_prefix("moorust.wait=")?.parse::<u64>().ok())
        .unwrap_or(1);
    Duration::from_secs(seconds.min(60))
}

fn overlay(name: &str) -> Result<(), String> {
    let upper = format!("{}/overlay/{}", MOUNT_POINT, name);
    let work = format!("{}/work/{}", MOUNT_POINT, name);
    for dir in [&upper, &work] {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {}", dir, e))?;
    }
    let target = format!("/{}", name);
    let options = format!("lowerdir={},upperdir={},workdir={}", target, upper, work);
    mount("overlay", &target, "overlay", MountFlags::NODEV, &options)
        .map_err(|e| format!("overlay on {}: {}", target, e))
}

/// Mount the persistent disk if there is one. Returns the device used.
pub fn mount_persistent() -> Option<String> {
    let cmdline = fs::read_to_string("/proc/cmdline").unwrap_or_default();
    if cmdline.split_whitespace().any(|w| w == "moorust.nopersist") {
        return None;
    }
    let deadline = Instant::now() + wait_time(&cmdline);
    let device = loop {
        if let Some(d) = find_device() {
            break d;
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(200));
    };
    let flags = MountFlags::NOSUID | MountFlags::NODEV;
    let result = fs::create_dir_all(MOUNT_POINT)
        .map_err(|e| e.to_string())
        .and_then(|()| {
            mount(&device, MOUNT_POINT, "ext4", flags, "").map_err(|e| e.to_string())
        });
    if let Err(e) = result {
        eprintln!("[init] cannot mount {}: {}", device, e);
        return None;
    }
    for name in KEPT {
        if let Err(e) = overlay(name) {
            eprintln!("[init] {}", e);
        }
    }
    for (name, target) in BOUND {
        let source = format!("{}/{}", MOUNT_POINT, name);
        let bound = fs::create_dir_all(&source)
            .and_then(|()| fs::create_dir_all(target))
            .map_err(|e| e.to_string())
            .and_then(|()| mount_bind(&source, target).map_err(|e| e.to_string()));
        if let Err(e) = bound {
            eprintln!("[init] {}: {}", target, e);
        }
    }
    // `moorust dev` tools: their /usr, shown read-only under the system's own.
    if fs::metadata("/data/dev/usr").is_ok_and(|m| m.is_dir()) {
        if let Err(e) = mount("overlay", "/usr", "overlay", MountFlags::RDONLY | MountFlags::NODEV, "lowerdir=/usr:/data/dev/usr") {
            eprintln!("[init] /usr: {}", e);
        }
    }
    Some(device)
}

/// Detach everything so the disk is clean at power off. Callers have stopped all processes.
pub fn unmount_persistent() {
    // The `moorust dev` overlay holds files on the disk.
    let _ = unmount("/usr", UnmountFlags::DETACH);
    for (_, target) in BOUND {
        let _ = unmount(target, UnmountFlags::empty());
    }
    for name in KEPT {
        let _ = unmount(format!("/{}", name), UnmountFlags::empty());
    }
    if let Err(e) = unmount(MOUNT_POINT, UnmountFlags::empty()) {
        if e != rustix::io::Errno::INVAL && e != rustix::io::Errno::NOENT {
            eprintln!("[init] unmount {}: {}", MOUNT_POINT, e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_detection() {
        let mut sb = [0u8; 1024];
        sb[56] = 0x53;
        sb[57] = 0xEF;
        sb[120..130].copy_from_slice(LABEL);
        assert!(is_ours(&sb));
        sb[130] = b'X';
        assert!(!is_ours(&sb));
        sb[130] = 0;
        sb[56] = 0;
        assert!(!is_ours(&sb));
    }

    #[test]
    fn wait_option() {
        assert_eq!(wait_time("console=ttyS0").as_secs(), 1);
        assert_eq!(wait_time("a moorust.wait=7 b").as_secs(), 7);
        assert_eq!(wait_time("moorust.wait=999").as_secs(), 60);
    }
}
