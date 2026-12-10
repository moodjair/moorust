//! `moorust disk`: formatting and partitioning for the Disks application, as root.
//!
//!   moorust disk check DEVICE                 why DEVICE may not be erased, if it may not
//!   moorust disk format DEVICE ext4|fat32 [LABEL] --yes
//!
//! DEVICE is a partition, or a whole disk, which then gets a new partition table with a
//! single partition. The disk the running system came from and the disk with MooRust's
//! persistent data are always refused.

use std::fs;
use std::io;
use std::path::Path;

use flate2::read::GzDecoder;

use crate::disk::{self, Mounted};
use crate::gpt::{self, Part, SECTOR};
use crate::install;
use crate::usb;

/// Partition type for FAT and exFAT: "Microsoft basic data", what every system reads.
const BASIC_DATA: &str = "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7";
const MIB: u64 = 1024 * 1024;

/// What is known about a disk when deciding whether it may be erased.
#[derive(Default, Debug)]
pub struct Facts {
    /// Mount points of the disk and its partitions.
    pub mounted_at: Vec<String>,
    /// Written with the MooRust ISO (the live system started from it).
    pub iso: bool,
    /// Holds an installed MooRust's boot partition.
    pub esp: bool,
    /// Holds MooRust's persistent data.
    pub persist: bool,
}

/// Why this disk may not be erased; `None` if it may.
pub fn refusal(f: &Facts) -> Option<String> {
    if f.iso {
        return Some("it holds the MooRust installation media".into());
    }
    if f.esp {
        return Some("it holds the installed MooRust system".into());
    }
    if f.persist {
        return Some("it holds MooRust's persistent data".into());
    }
    // Sticks under /media are let go of first; anything else mounted is the system's.
    if let Some(at) = f.mounted_at.iter().find(|m| !m.starts_with("/media/")) {
        return Some(format!("it is in use by the system (mounted at {})", at));
    }
    None
}

/// /dev/sdb1 -> sdb, /dev/nvme0n1p2 -> nvme0n1, /dev/sdb -> sdb.
fn disk_of(device: &str) -> Result<String, String> {
    let name = device.strip_prefix("/dev/").unwrap_or(device);
    if Path::new("/sys/block").join(name).is_dir() {
        return Ok(name.to_string());
    }
    for d in fs::read_dir("/sys/block").map_err(|e| e.to_string())?.flatten() {
        let disk = d.file_name().to_string_lossy().into_owned();
        if d.path().join(name).is_dir() {
            return Ok(disk);
        }
    }
    Err(format!("{} is not a disk or partition", device))
}

/// The disk itself and its partitions, as /dev paths.
fn members(disk: &str) -> Vec<String> {
    let mut out = vec![format!("/dev/{}", disk)];
    let mut parts: Vec<String> = fs::read_dir(Path::new("/sys/block").join(disk))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|p| p.starts_with(disk))
        .collect();
    parts.sort();
    out.extend(parts.into_iter().map(|p| format!("/dev/{}", p)));
    out
}

fn mounts() -> Vec<(String, String)> {
    fs::read_to_string("/proc/mounts")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            Some((w.next()?.to_string(), w.next()?.replace("\\040", " ")))
        })
        .collect()
}

fn is_esp(device: &str) -> bool {
    disk::read_at(device, 0, 512).is_some_and(|s| &s[82..87] == b"FAT32" && &s[71..82] == b"MOOBOOT    ")
}

fn facts(disk: &str) -> Facts {
    let all = members(disk);
    let mounted = mounts();
    Facts {
        mounted_at: mounted.iter().filter(|(dev, _)| all.contains(dev)).map(|(_, at)| at.clone()).collect(),
        iso: disk::read_at(&all[0], 32769, 5).as_deref() == Some(b"CD001"),
        esp: all.iter().skip(1).any(|p| is_esp(p)),
        persist: all.iter().any(|p| usb::is_data(p, 0)) || mounted.iter().any(|(dev, at)| at == "/persist" && all.contains(dev)),
    }
}

/// Let go of the disk's sticks under /media.
fn release(disk: &str) -> Result<(), String> {
    let all = members(disk);
    for (dev, at) in mounts().into_iter().filter(|(dev, at)| all.contains(dev) && at.starts_with("/media/")) {
        let target = std::ffi::CString::new(at.clone()).map_err(|e| e.to_string())?;
        // SAFETY: syncing, then unmounting a path.
        unsafe {
            libc::sync();
            if libc::umount2(target.as_ptr(), 0) != 0 {
                return Err(format!("{} is still in use ({}): close what uses it", dev, io::Error::last_os_error()));
            }
        }
        let _ = fs::remove_dir(&at);
    }
    Ok(())
}

/// The ext4 superblock checksum: CRC32C over everything before it, as the kernel keeps it.
fn crc32c(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0x82f6_3b78 } else { crc >> 1 };
        }
    }
    crc
}

/// Set an ext4 superblock's volume name and fix its checksum.
pub fn label_superblock(sb: &mut [u8], label: &str) {
    let mut name = [0u8; 16];
    for (d, s) in name.iter_mut().zip(label.bytes().take(16)) {
        *d = s;
    }
    sb[120..136].copy_from_slice(&name);
    let sum = crc32c(&sb[..0x3fc]);
    sb[0x3fc..0x400].copy_from_slice(&sum.to_le_bytes());
}

fn write_ext4(device: &str, label: &str) -> Result<(), String> {
    let image = install::part_file("data.ext4.gz")?;
    let mut out = fs::OpenOptions::new().read(true).write(true).open(device).map_err(|e| format!("{}: {}", device, e))?;
    if disk::size_in_bytes(&out)? < 64 * MIB {
        return Err("ext4 needs a partition of 64 MiB or more".into());
    }
    io::copy(&mut GzDecoder::new(&image[..]), &mut out).map_err(|e| format!("{}: {}", device, e))?;
    // The image is the persistent data disk's: give it the user's name instead, so that
    // it is never taken for MooRust's own data.
    let mut sb = disk::read_at(device, 1024, 1024).ok_or("cannot read the new filesystem")?;
    label_superblock(&mut sb, if label.is_empty() { "data" } else { label });
    use std::io::{Seek, SeekFrom, Write};
    out.seek(SeekFrom::Start(1024)).and_then(|_| out.write_all(&sb)).and_then(|_| out.sync_all()).map_err(|e| format!("{}: {}", device, e))?;
    drop(out);
    let _ = fs::create_dir_all("/run/moorust/format");
    let mounted = Mounted::new(device, "/run/moorust/format", "ext4", 0)?;
    install::grow(&mounted.0, device)?;
    // Anyone may write at the top; the files keep their owners.
    let _ = fs::set_permissions(&mounted.0, std::os::unix::fs::PermissionsExt::from_mode(0o1777));
    Ok(())
}

fn write_fat(device: &str, label: &str) -> Result<(), String> {
    let mut file = fs::OpenOptions::new().read(true).write(true).open(device).map_err(|e| format!("{}: {}", device, e))?;
    let size = disk::size_in_bytes(&file)?;
    let mut name = [b' '; 11];
    for (d, s) in name.iter_mut().zip(label.to_ascii_uppercase().bytes().filter(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-').take(11)) {
        *d = s;
    }
    if label.is_empty() {
        name.copy_from_slice(b"USB        ");
    }
    let mut options = fatfs::FormatVolumeOptions::new().volume_label(name);
    // FAT32 from 512 MiB; smaller ones get the FAT size that suits them.
    if size >= 512 * MIB {
        options = options.fat_type(fatfs::FatType::Fat32);
    }
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    fatfs::format_volume(&mut file, options).map_err(|e| format!("format {}: {}", device, e))?;
    file.sync_all().map_err(|e| e.to_string())
}

/// One partition from 1 MiB to the end, less the backup table (33 sectors), on 4 KiB bounds.
pub fn single(total: u64, kind: &'static str) -> Result<Part, String> {
    let first = MIB / SECTOR;
    let last = (total.saturating_sub(34) + 1) / 8 * 8;
    if last < first + 8 * MIB / SECTOR {
        return Err("the disk is too small (it needs 9 MiB)".into());
    }
    Ok(Part { kind, first, last: last - 1, name: "data" })
}

/// A new partition table with one partition over the whole disk; returns the partition.
fn repartition(disk: &str, kind: &'static str) -> Result<String, String> {
    let device = format!("/dev/{}", disk);
    let mut file = fs::OpenOptions::new().read(true).write(true).open(&device).map_err(|e| format!("{}: {}", device, e))?;
    let total = disk::size_in_bytes(&file)? / SECTOR;
    let parts = [single(total, kind)?];
    gpt::write(&mut file, total, &parts, &[])?;
    file.sync_all().map_err(|e| e.to_string())?;
    disk::reread_partitions(&file)?;
    let partition = disk::partition(&device, 1);
    // The kernel makes the device node a moment later.
    for _ in 0..50 {
        if Path::new(&partition).exists() {
            return Ok(partition);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err(format!("{} did not appear", partition))
}

pub fn run(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("check") => {
            let device = args.get(1).ok_or("usage: moorust disk check DEVICE")?;
            match refusal(&facts(&disk_of(device)?)) {
                Some(why) => Err(format!("{} cannot be erased: {}", device, why)),
                None => Ok(println!("{} can be erased", device)),
            }
        }
        Some("format") => {
            let device = args.get(1).ok_or("usage: moorust disk format DEVICE ext4|fat32 [LABEL] --yes")?;
            let kind = args.get(2).map(String::as_str).ok_or("say ext4 or fat32")?;
            let label = args.get(3).filter(|a| !a.starts_with("--")).map_or("", String::as_str);
            if !args.iter().any(|a| a == "--yes") {
                return Err("formatting erases everything on it: add --yes".into());
            }
            if !matches!(kind, "ext4" | "fat32") {
                return Err(format!("{}: only ext4 and fat32 can be made (exFAT is not available)", kind));
            }
            // SAFETY: plain getter.
            if unsafe { libc::getuid() } != 0 {
                return Err("formatting needs root".into());
            }
            let disk = disk_of(device)?;
            if let Some(why) = refusal(&facts(&disk)) {
                return Err(format!("{} cannot be erased: {}", device, why));
            }
            release(&disk)?;
            let whole = device.trim_start_matches("/dev/") == disk;
            let target = if whole { repartition(&disk, if kind == "ext4" { gpt::LINUX } else { BASIC_DATA })? } else { device.clone() };
            if kind == "ext4" { write_ext4(&target, label) } else { write_fat(&target, label) }?;
            println!("{} is formatted as {}", target, if kind == "fat32" { "FAT" } else { "ext4" });
            Ok(())
        }
        _ => Err("usage: moorust disk check DEVICE | format DEVICE ext4|fat32 [LABEL] --yes".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusals() {
        assert!(refusal(&Facts::default()).is_none());
        assert!(refusal(&Facts { mounted_at: vec!["/media/sdb1".into()], ..Default::default() }).is_none());
        assert!(refusal(&Facts { mounted_at: vec!["/persist".into()], ..Default::default() }).unwrap().contains("/persist"));
        assert!(refusal(&Facts { iso: true, ..Default::default() }).unwrap().contains("installation media"));
        assert!(refusal(&Facts { esp: true, ..Default::default() }).is_some());
        assert!(refusal(&Facts { persist: true, ..Default::default() }).unwrap().contains("persistent"));
    }

    #[test]
    fn one_partition() {
        let p = single(131072, gpt::LINUX).unwrap();
        assert_eq!((p.first, p.last), (2048, 131031));
        assert!(single(4096, gpt::LINUX).is_err());
    }

    #[test]
    fn crc32c_known_value() {
        // The standard check value of CRC-32C is 0xE3069283; the kernel keeps it uninverted.
        assert_eq!(!crc32c(b"123456789"), 0xe306_9283);
    }
}
