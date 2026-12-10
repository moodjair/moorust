//! `moorust fsck [DEVICE]`: what an ext4 superblock says about the filesystem's health.
//!
//! Only reads. It shows whether the filesystem was cleanly unmounted and whether the kernel
//! has recorded errors on it; a full check of every file and block (e2fsck) is not done.

use std::fs;

use moorust_health::ext4;

const PERSIST: &str = "/persist";

/// The device holding the persistent disk, from the mount table.
fn persistent_device(table: &str) -> Option<String> {
    table.lines().find_map(|l| {
        let mut f = l.split_whitespace();
        let (source, target) = (f.next()?, f.next()?);
        (target == PERSIST).then(|| source.to_string())
    })
}

/// Whether `device` is mounted somewhere (names compared after following links).
fn mounted(device: &str, table: &str) -> bool {
    let wanted = fs::canonicalize(device).unwrap_or_else(|_| device.into());
    table.lines().filter_map(|l| l.split_whitespace().next()).filter(|s| s.starts_with("/dev/")).any(|s| {
        fs::canonicalize(s).unwrap_or_else(|_| s.into()) == wanted
    })
}

pub fn run(args: &[String]) -> Result<(), String> {
    let table = fs::read_to_string("/proc/self/mounts").unwrap_or_default();
    let device = match args {
        [] => persistent_device(&table).ok_or("no persistent disk is mounted; usage: moorust fsck DEVICE")?,
        [d] if !d.starts_with('-') => d.clone(),
        _ => return Err("usage: moorust fsck [DEVICE]   read-only check of an ext4 filesystem's superblock".into()),
    };
    let sb = ext4::read(&device)?;
    let in_use = mounted(&device, &table);
    println!("{}: ext4 superblock{}", device, if in_use { " (mounted)" } else { "" });
    for line in sb.describe() {
        println!("  {}", line);
    }
    let findings = sb.findings(in_use);
    println!("findings:");
    for f in &findings {
        println!("  {}{}", if f.serious { "WARNING: " } else { "- " }, f.text);
    }
    println!("This reads the superblock only and changes nothing; a full check of every file needs e2fsck -f from another system.");
    if findings.iter().any(|f| f.serious) {
        std::process::exit(1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_persistent_disk() {
        let table = "proc /proc proc rw 0 0\n/dev/vda /persist ext4 rw 0 0\n/dev/vda /data ext4 rw 0 0\n";
        assert_eq!(persistent_device(table).as_deref(), Some("/dev/vda"));
        assert_eq!(persistent_device("proc /proc proc rw 0 0\n"), None);
        assert!(mounted("/dev/vda", table));
        assert!(!mounted("/dev/vdb", table));
    }
}
