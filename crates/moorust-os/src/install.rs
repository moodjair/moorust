//! `moorust install`: GPT, bootloader, boot partition and data partition.

use std::fs;
use std::io::{self, BufRead, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::path::Path;

use flate2::read::GzDecoder;

use crate::disk::{self, Mounted};
use crate::gpt::{self, SECTOR};
use crate::slots::{self, Payload};
use crate::usb::is_data;

/// Bootloader images and the empty data filesystem, put there by the build.
const PARTS: &str = "/usr/lib/moorust";
const ESP_MIB: u64 = 512;

pub fn part_file(name: &str) -> Result<Vec<u8>, String> {
    let path = format!("{}/{}", PARTS, name);
    fs::read(&path).map_err(|_| {
        format!("{} is missing: this image was built without installer support", path)
    })
}

/// Point GRUB's two BIOS stages at the BIOS boot partition, as grub-install does.
fn patch_bios(boot: &mut [u8], core: &mut [u8], core_lba: u64) -> Result<(), String> {
    if boot.len() != 512 || core.len() < 512 {
        return Err("the BIOS boot images are damaged".into());
    }
    boot[0x5c..0x64].copy_from_slice(&core_lba.to_le_bytes());
    // Trust the drive number the BIOS passes.
    boot[0x66..0x68].copy_from_slice(&[0x90, 0x90]);
    core[500..508].copy_from_slice(&(core_lba + 1).to_le_bytes());
    Ok(())
}

pub fn check_unused(device: &str) -> Result<(), String> {
    let name = device.strip_prefix("/dev/").unwrap_or(device);
    if !Path::new("/sys/block").join(name).is_dir() {
        return Err(format!("{} is not a whole disk", device));
    }
    let sector = fs::read_to_string(format!("/sys/block/{}/queue/logical_block_size", name));
    if sector.is_ok_and(|s| s.trim() != "512") {
        return Err("only disks with 512-byte sectors are supported".into());
    }
    let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
    let busy = mounts.lines().filter_map(|l| l.split_whitespace().next()).any(|source| {
        source.strip_prefix(device).is_some_and(|rest| {
            rest.trim_start_matches('p').chars().all(|c| c.is_ascii_digit())
        })
    });
    if busy {
        return Err(format!(
            "{} is in use (mounted). Boot with the \"ignore the persistent disk\" entry first",
            device
        ));
    }
    Ok(())
}

/// Grow the freshly written ext4 filesystem to fill its partition.
pub fn grow(mounted: &str, partition: &str) -> Result<(), String> {
    const EXT4_IOC_RESIZE_FS: u64 = 0x4008_6610;
    let size = disk::size_in_bytes(&fs::File::open(partition).map_err(|e| e.to_string())?)?;
    let blocks = size / 4096;
    let dir = fs::File::open(mounted).map_err(|e| e.to_string())?;
    // SAFETY: the ioctl reads one u64.
    if unsafe { libc::ioctl(dir.as_raw_fd(), EXT4_IOC_RESIZE_FS as _, &blocks) } != 0 {
        return Err(format!("cannot grow the data filesystem: {}", io::Error::last_os_error()));
    }
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(from)?;
    if meta.is_dir() {
        fs::create_dir_all(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            copy_tree(&entry.path(), &to.join(entry.file_name()))?;
        }
    } else if meta.is_file() {
        fs::copy(from, to)?;
    }
    Ok(())
}

/// Keys, network settings and services must not depend on what a later update bakes in.
pub fn keep_settings(data: &str, enable_firewall: bool) -> Result<(), String> {
    for path in [
        "etc/ssh",
        "etc/network.conf",
        "etc/wifi.conf",
        "etc/hostname",
        "etc/router.conf",
        "etc/firewall.conf",
        "etc/services",
        "etc/ntp.conf",
        "etc/passwd",
        "etc/sudo.users",
        "etc/uid.last",
        "etc/desk.conf",
        "etc/desk-remote.conf",
        "etc/TZ",
        "root/.ssh",
    ] {
        let from = Path::new("/").join(path);
        if !from.exists() {
            continue;
        }
        let to = Path::new(data).join("overlay").join(path);
        fs::create_dir_all(to.parent().expect("has a parent")).map_err(|e| e.to_string())?;
        copy_tree(&from, &to).map_err(|e| format!("{}: {}", from.display(), e))?;
    }
    // An installed server starts with its firewall on.
    let firewall = Path::new(data).join("overlay/etc/firewall.conf");
    if enable_firewall && !firewall.exists() {
        fs::create_dir_all(firewall.parent().expect("has a parent")).map_err(|e| e.to_string())?;
        fs::write(&firewall, "# MooRust firewall (see: firewall)\nallow 22/tcp\n")
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The partition (or whole disk) of `device` that holds MooRust data, if one does.
fn data_on(device: &str) -> Option<String> {
    disk::block_devices()
        .into_iter()
        .filter(|d| d.strip_prefix(device).is_some_and(|r| r.trim_start_matches('p').chars().all(|c| c.is_ascii_digit())))
        .find(|d| is_data(d, 0))
}

fn confirmed(device: &str, size: u64) -> Result<bool, String> {
    let name = device.strip_prefix("/dev/").unwrap_or(device);
    let model = fs::read_to_string(format!("/sys/block/{}/device/model", name)).unwrap_or_default();
    println!(
        "Everything on {} ({:.1} GB {}) will be ERASED.",
        device,
        size as f64 / 1e9,
        model.trim()
    );
    typed_name(device)
}

/// Ask for the short disk name, so that nothing happens by accident.
pub fn typed_name(device: &str) -> Result<bool, String> {
    let name = device.strip_prefix("/dev/").unwrap_or(device);
    print!("Type {} to continue: ", name);
    io::stdout().flush().map_err(|e| e.to_string())?;
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line).map_err(|e| e.to_string())?;
    Ok(line.trim() == name)
}

pub fn run(args: &[String]) -> Result<(), String> {
    let (mut device, mut from, mut serial, mut yes) = (None, None, false, false);
    let (mut data_disk, mut keep) = (None, false);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--serial" => serial = true,
            "--yes" => yes = true,
            "--keep-data" => keep = true,
            "--data" => data_disk = Some(it.next().filter(|d| d.starts_with("/dev/")).ok_or("--data needs a disk, like /dev/sdb")?.as_str()),
            "--from" => from = Some(it.next().ok_or("--from needs a path")?.as_str()),
            d if d.starts_with("/dev/") => device = Some(d),
            other => return Err(format!("unknown argument '{}'", other)),
        }
    }
    let device = device.ok_or("which disk? for example: moorust install /dev/sda")?;
    check_unused(device)?;
    if let Some(d) = data_disk {
        check_unused(d)?;
        if d == device {
            return Err("--data is for a second disk".into());
        }
    }

    // Gather everything before the disk is touched.
    let payload = Payload::find(from, device)?;
    let mut boot_code = part_file("boot.img")?;
    let mut core = part_file("core.img")?;
    let efi = part_file("BOOTX64.EFI")?;
    let data_image = part_file("data.ext4.gz")?;

    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(device)
        .map_err(|e| format!("{}: {}", device, e))?;
    let size = disk::size_in_bytes(&file)?;
    let total = size / SECTOR;
    let parts = gpt::layout(total, ESP_MIB)?;
    let core_room = (parts[0].last - parts[0].first + 1) * SECTOR;
    if core.len() as u64 > core_room {
        return Err("the BIOS boot image does not fit".into());
    }
    // Everything about the data is checked before anything is written.
    if keep {
        match data_disk {
            Some(d) if data_on(d).is_none() => return Err(format!("there is no MooRust data on {}", d)),
            None if !is_data(device, parts[2].first * SECTOR) => {
                return Err(format!("there is no MooRust data where this installer puts it on {}; nothing was changed", device))
            }
            _ => println!("The data (files, settings, accounts) is kept."),
        }
    } else if let Some(found) = data_on(data_disk.unwrap_or(device)) {
        println!("WARNING: {} holds MooRust data and it will be lost. To keep it, add --keep-data.", found);
    }
    if !yes && !confirmed(device, size)? {
        return Err("cancelled; nothing was changed".into());
    }
    // A second disk gets one partition for the data, and the system disk none.
    let count = if data_disk.is_some() { 2 } else { 3 };
    if let (Some(d), false) = (data_disk, keep) {
        let mut disk2 = fs::OpenOptions::new().read(true).write(true).open(d).map_err(|e| format!("{}: {}", d, e))?;
        let total2 = disk::size_in_bytes(&disk2)? / SECTOR;
        if !yes && !confirmed(d, total2 * SECTOR)? {
            return Err("cancelled; nothing was changed".into());
        }
        let only = [gpt::whole(total2)?];
        println!("[install] partitioning {}", d);
        disk2.seek(SeekFrom::Start(only[0].first * SECTOR)).and_then(|_| disk2.write_all(&[0; 8192])).map_err(|e| e.to_string())?;
        gpt::write(&mut disk2, total2, &only, &[])?;
        disk2.sync_all().map_err(|e| e.to_string())?;
        disk::reread_partitions(&disk2)?;
    }

    println!("[install] partitioning {}", device);
    patch_bios(&mut boot_code, &mut core, parts[0].first)?;
    // Old filesystem signatures must not survive inside the new partitions.
    for part in parts.iter().take(if keep { 2 } else { count }) {
        file.seek(SeekFrom::Start(part.first * SECTOR))
            .and_then(|_| file.write_all(&[0; 8192]))
            .map_err(|e| e.to_string())?;
    }
    gpt::write(&mut file, total, &parts[..count], &boot_code)?;
    file.seek(SeekFrom::Start(parts[0].first * SECTOR))
        .and_then(|_| file.write_all(&core))
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("bootloader: {}", e))?;
    disk::reread_partitions(&file)?;
    drop(file);
    let esp = disk::partition(device, 2);
    let data = match data_disk {
        Some(d) if keep => data_on(d).ok_or("the data disk disappeared")?,
        Some(d) => disk::partition(d, 1),
        None => disk::partition(device, 3),
    };
    for _ in 0..50 {
        if Path::new(&data).exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    println!("[install] boot partition");
    slots::format_esp(&esp)?;
    {
        let esp_mount = slots::mount_esp(&esp)?;
        let root = Path::new(&esp_mount.0);
        for dir in ["EFI/BOOT", "grub", "a", "b"] {
            fs::create_dir_all(root.join(dir)).map_err(|e| e.to_string())?;
        }
        fs::write(root.join("EFI/BOOT/BOOTX64.EFI"), &efi).map_err(|e| e.to_string())?;
        payload.write_slot(root, "a")?;
        slots::write_env(root, "a", None)?;
        slots::write_menu(root, serial)?;
    }

    if keep {
        println!("[install] done. Remove the installation media, then: reboot");
        return Ok(());
    }
    println!("[install] data partition");
    {
        let mut out = fs::OpenOptions::new()
            .write(true)
            .open(&data)
            .map_err(|e| format!("{}: {}", data, e))?;
        io::copy(&mut GzDecoder::new(&data_image[..]), &mut out)
            .and_then(|_| out.sync_all())
            .map_err(|e| format!("{}: {}", data, e))?;
    }
    let mounted = Mounted::new(&data, "/run/moorust/data", "ext4", 0)?;
    grow(&mounted.0, &data)?;
    keep_settings(&mounted.0, true)?;
    drop(mounted);

    println!("[install] done. Remove the installation media, then: reboot");
    println!("[install] The firewall is on (SSH only). Open ports with: firewall allow 80");
    Ok(())
}
