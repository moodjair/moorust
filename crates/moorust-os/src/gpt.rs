//! Writing a GUID partition table for the MooRust layout.

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};

pub const SECTOR: u64 = 512;
const ENTRIES: usize = 128;
const ENTRY: usize = 128;
const TABLE_SECTORS: u64 = (ENTRIES * ENTRY) as u64 / SECTOR;

pub const BIOS_BOOT: &str = "21686148-6449-6E6F-744E-656564454649";
pub const ESP: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
pub const LINUX: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";

pub struct Part {
    pub kind: &'static str,
    pub first: u64,
    pub last: u64,
    pub name: &'static str,
}

/// Mixed-endian binary form of a textual GUID.
fn guid(text: &str) -> [u8; 16] {
    let hex: Vec<u8> = text.bytes().filter(u8::is_ascii_hexdigit).collect();
    let mut b = [0u8; 16];
    for (i, pair) in hex.chunks(2).enumerate() {
        b[i] = u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap();
    }
    b[..4].reverse();
    b[4..6].reverse();
    b[6..8].reverse();
    b
}

fn random_guid() -> Result<[u8; 16], String> {
    let mut b = [0u8; 16];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .map_err(|e| format!("/dev/urandom: {}", e))?;
    b[7] = (b[7] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    Ok(b)
}

/// 1 MiB BIOS boot, the ESP, and the rest for data.
pub fn layout(total_sectors: u64, esp_mib: u64) -> Result<[Part; 3], String> {
    let mib = 1024 * 1024 / SECTOR;
    let esp_first = 2 * mib;
    let data_first = esp_first + esp_mib * mib;
    let usable_last = total_sectors.saturating_sub(TABLE_SECTORS + 2);
    // Align the end to 4 KiB.
    let data_last = (usable_last + 1) / 8 * 8 - 1;
    if data_last < data_first + 128 * mib {
        return Err(format!("the disk is too small; it needs at least {} MiB", esp_mib + 134));
    }
    Ok([
        Part { kind: BIOS_BOOT, first: mib, last: esp_first - 1, name: "bios" },
        Part { kind: ESP, first: esp_first, last: data_first - 1, name: "moorust-boot" },
        Part { kind: LINUX, first: data_first, last: data_last, name: "moorust-data" },
    ])
}

fn header(own: u64, other: u64, table: u64, total: u64, disk: &[u8; 16], entries_crc: u32) -> Vec<u8> {
    let mut h = vec![0u8; SECTOR as usize];
    h[..8].copy_from_slice(b"EFI PART");
    h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    h[12..16].copy_from_slice(&92u32.to_le_bytes());
    h[24..32].copy_from_slice(&own.to_le_bytes());
    h[32..40].copy_from_slice(&other.to_le_bytes());
    h[40..48].copy_from_slice(&(2 + TABLE_SECTORS).to_le_bytes());
    h[48..56].copy_from_slice(&(total - TABLE_SECTORS - 2).to_le_bytes());
    h[56..72].copy_from_slice(disk);
    h[72..80].copy_from_slice(&table.to_le_bytes());
    h[80..84].copy_from_slice(&(ENTRIES as u32).to_le_bytes());
    h[84..88].copy_from_slice(&(ENTRY as u32).to_le_bytes());
    h[88..92].copy_from_slice(&entries_crc.to_le_bytes());
    let crc = crc32fast::hash(&h[..92]);
    h[16..20].copy_from_slice(&crc.to_le_bytes());
    h
}

/// The protective MBR, keeping whatever boot code `code` brings.
fn mbr(total: u64, code: &[u8]) -> [u8; 512] {
    let mut m = [0u8; 512];
    let n = code.len().min(440);
    m[..n].copy_from_slice(&code[..n]);
    let e = &mut m[446..462];
    e[1..4].copy_from_slice(&[0, 2, 0]);
    e[4] = 0xee;
    e[5..8].copy_from_slice(&[0xff, 0xff, 0xff]);
    e[8..12].copy_from_slice(&1u32.to_le_bytes());
    e[12..16].copy_from_slice(&((total - 1).min(u32::MAX as u64) as u32).to_le_bytes());
    m[510] = 0x55;
    m[511] = 0xaa;
    m
}

pub fn write(disk: &mut fs::File, total: u64, parts: &[Part], boot_code: &[u8]) -> Result<(), String> {
    let mut table = vec![0u8; ENTRIES * ENTRY];
    for (i, p) in parts.iter().enumerate() {
        let e = &mut table[i * ENTRY..(i + 1) * ENTRY];
        e[..16].copy_from_slice(&guid(p.kind));
        e[16..32].copy_from_slice(&random_guid()?);
        e[32..40].copy_from_slice(&p.first.to_le_bytes());
        e[40..48].copy_from_slice(&p.last.to_le_bytes());
        for (j, unit) in p.name.encode_utf16().take(36).enumerate() {
            e[56 + 2 * j..58 + 2 * j].copy_from_slice(&unit.to_le_bytes());
        }
    }
    let crc = crc32fast::hash(&table);
    let disk_guid = random_guid()?;
    let backup = total - 1;
    let backup_table = backup - TABLE_SECTORS;
    let mut put = |sector: u64, data: &[u8]| {
        disk.seek(SeekFrom::Start(sector * SECTOR))
            .and_then(|_| disk.write_all(data))
            .map_err(|e| format!("writing the partition table: {}", e))
    };
    put(0, &mbr(total, boot_code))?;
    put(1, &header(1, backup, 2, total, &disk_guid, crc))?;
    put(2, &table)?;
    put(backup_table, &table)?;
    put(backup, &header(backup, 1, backup_table, total, &disk_guid, crc))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guid_and_layout() {
        assert_eq!(&guid(ESP)[..8], &[0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11]);
        let total = 4 * 1024 * 1024 * 2; // 4 GiB
        let p = layout(total, 512).unwrap();
        assert!(p[0].last < p[1].first && p[1].last < p[2].first);
        assert!(p[2].last < total - TABLE_SECTORS - 1);
        assert_eq!((p[2].last + 1) % 8, 0);
        assert!(layout(200_000, 512).is_err());
    }
}
