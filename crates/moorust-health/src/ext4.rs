//! What the ext4 superblock says about a filesystem's health, read without changing it.
//!
//! After a power cut the kernel replays the journal when the filesystem is mounted, which
//! repairs what a cut can do in practice. Real damage (bad blocks, bugs, a disk dying) is
//! something the kernel notices while running and records in the superblock: an error
//! count, and where and when the first and last errors happened. Those are reported here.
//! A full check of every inode and block (e2fsck) is not attempted.

use std::fs;
use std::io::{Read, Seek, SeekFrom};

/// Where the superblock lives on the device, and how long it is.
pub const OFFSET: u64 = 1024;
pub const LEN: usize = 1024;

const MAGIC: u16 = 0xEF53;
// s_state bits.
const VALID_FS: u16 = 0x1;
const ERROR_FS: u16 = 0x2;
const ORPHAN_FS: u16 = 0x4;
// Features that matter for what is reported.
const INCOMPAT_RECOVER: u32 = 0x4;
const INCOMPAT_64BIT: u32 = 0x80;
const COMPAT_HAS_JOURNAL: u32 = 0x4;
const RO_COMPAT_METADATA_CSUM: u32 = 0x400;

const COMPAT_NAMES: [(u32, &str); 10] = [
    (0x1, "dir_prealloc"),
    (0x2, "imagic_inodes"),
    (0x4, "has_journal"),
    (0x8, "ext_attr"),
    (0x10, "resize_inode"),
    (0x20, "dir_index"),
    (0x200, "sparse_super2"),
    (0x400, "fast_commit"),
    (0x800, "stable_inodes"),
    (0x1000, "orphan_file"),
];
const INCOMPAT_NAMES: [(u32, &str); 16] = [
    (0x1, "compression"),
    (0x2, "filetype"),
    (0x4, "needs_recovery"),
    (0x8, "journal_dev"),
    (0x10, "meta_bg"),
    (0x40, "extent"),
    (0x80, "64bit"),
    (0x100, "mmp"),
    (0x200, "flex_bg"),
    (0x400, "ea_inode"),
    (0x1000, "dirdata"),
    (0x2000, "metadata_csum_seed"),
    (0x4000, "large_dir"),
    (0x8000, "inline_data"),
    (0x10000, "encrypt"),
    (0x20000, "casefold"),
];
const RO_COMPAT_NAMES: [(u32, &str); 14] = [
    (0x1, "sparse_super"),
    (0x2, "large_file"),
    (0x4, "btree_dir"),
    (0x8, "huge_file"),
    (0x10, "uninit_bg"),
    (0x20, "dir_nlink"),
    (0x40, "extra_isize"),
    (0x100, "quota"),
    (0x200, "bigalloc"),
    (0x400, "metadata_csum"),
    (0x1000, "read-only"),
    (0x2000, "project"),
    (0x8000, "verity"),
    (0x10000, "orphan_present"),
];

#[derive(Debug, Default, Clone)]
pub struct ErrorPlace {
    pub time: i64,
    pub function: String,
    pub line: u32,
}

#[derive(Debug, Default, Clone)]
pub struct Superblock {
    pub label: String,
    pub uuid: [u8; 16],
    pub block_size: u64,
    pub blocks: u64,
    pub free_blocks: u64,
    pub state: u16,
    /// What the kernel does on an error: 1 continue, 2 remount read-only, 3 panic.
    pub on_error: u16,
    pub mount_count: u16,
    pub max_mount_count: i16,
    pub last_check: i64,
    pub last_write: i64,
    pub last_mounted: String,
    pub compat: u32,
    pub incompat: u32,
    pub ro_compat: u32,
    pub error_count: u32,
    pub first_error: Option<ErrorPlace>,
    pub last_error: Option<ErrorPlace>,
    /// None when the filesystem has no superblock checksum (older ext4, ext2/3).
    pub checksum_ok: Option<bool>,
}

/// One thing worth saying about a filesystem; `serious` ones deserve a warning on screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub serious: bool,
    pub text: String,
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn text_at(b: &[u8], at: usize, len: usize) -> String {
    let raw = &b[at..at + len];
    let end = raw.iter().position(|&c| c == 0).unwrap_or(len);
    String::from_utf8_lossy(&raw[..end]).into_owned()
}

/// Seconds since 1970 from the low 32 bits and the separate high byte (ext4 dates past 2038).
fn time_at(b: &[u8], low: usize, high: usize) -> i64 {
    i64::from(u32_at(b, low)) | (i64::from(b[high]) << 32)
}

/// CRC32C (Castagnoli) without the final inversion, as ext4 stores it.
pub fn crc32c(mut crc: u32, data: &[u8]) -> u32 {
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0x82F6_3B78 } else { crc >> 1 };
        }
    }
    crc
}

/// Read the 1 KiB superblock at `OFFSET` of `sb`.
pub fn parse(sb: &[u8]) -> Result<Superblock, String> {
    if sb.len() < LEN {
        return Err("the superblock is cut short".into());
    }
    if u16_at(sb, 0x38) != MAGIC {
        return Err("not an ext2/3/4 filesystem".into());
    }
    let incompat = u32_at(sb, 0x60);
    let ro_compat = u32_at(sb, 0x64);
    let wide = incompat & INCOMPAT_64BIT != 0;
    let high = |at: usize| if wide { u64::from(u32_at(sb, at)) << 32 } else { 0 };
    let log_block = u32_at(sb, 0x18);
    if log_block > 6 {
        return Err(format!("impossible block size (2^{} KiB)", log_block));
    }
    let place = |time: i64, function: usize, line: usize| ErrorPlace {
        time,
        function: text_at(sb, function, 32),
        line: u32_at(sb, line),
    };
    let first_time = time_at(sb, 0x198, 0x278);
    let last_time = time_at(sb, 0x1CC, 0x279);
    Ok(Superblock {
        label: text_at(sb, 0x78, 16),
        uuid: sb[0x68..0x78].try_into().unwrap_or_default(),
        block_size: 1024 << log_block,
        blocks: u64::from(u32_at(sb, 0x4)) | high(0x150),
        free_blocks: u64::from(u32_at(sb, 0xC)) | high(0x158),
        state: u16_at(sb, 0x3A),
        on_error: u16_at(sb, 0x3C),
        mount_count: u16_at(sb, 0x34),
        max_mount_count: u16_at(sb, 0x36) as i16,
        last_check: time_at(sb, 0x40, 0x277),
        last_write: time_at(sb, 0x30, 0x274),
        last_mounted: text_at(sb, 0x88, 64),
        compat: u32_at(sb, 0x5C),
        incompat,
        ro_compat,
        error_count: u32_at(sb, 0x194),
        first_error: (first_time != 0).then(|| place(first_time, 0x1A8, 0x1C8)),
        last_error: (last_time != 0).then(|| place(last_time, 0x1E0, 0x1D4)),
        checksum_ok: (ro_compat & RO_COMPAT_METADATA_CSUM != 0)
            .then(|| crc32c(!0, &sb[..0x3FC]) == u32_at(sb, 0x3FC)),
    })
}

/// Read the superblock of a device or image file, without writing anything.
pub fn read(device: &str) -> Result<Superblock, String> {
    let mut buf = [0u8; LEN];
    fs::File::open(device)
        .and_then(|mut f| {
            f.seek(SeekFrom::Start(OFFSET))?;
            f.read_exact(&mut buf)
        })
        .map_err(|e| format!("{}: {}", device, e))?;
    parse(&buf)
}

fn names(bits: u32, table: &[(u32, &'static str)]) -> Vec<String> {
    let mut out: Vec<String> = table.iter().filter(|(b, _)| bits & b != 0).map(|(_, n)| n.to_string()).collect();
    let known = table.iter().fold(0, |all, (b, _)| all | b);
    if bits & !known != 0 {
        out.push(format!("unknown:{:#x}", bits & !known));
    }
    out
}

impl Superblock {
    pub fn has_journal(&self) -> bool {
        self.compat & COMPAT_HAS_JOURNAL != 0
    }

    /// True when the kernel has noticed damage at some point.
    pub fn has_errors(&self) -> bool {
        self.state & ERROR_FS != 0 || self.error_count > 0
    }

    pub fn features(&self) -> Vec<String> {
        let mut all = names(self.compat, &COMPAT_NAMES);
        all.extend(names(self.incompat, &INCOMPAT_NAMES));
        all.extend(names(self.ro_compat, &RO_COMPAT_NAMES));
        all
    }

    pub fn uuid_text(&self) -> String {
        let h: Vec<String> = self.uuid.iter().map(|b| format!("{:02x}", b)).collect();
        format!("{}-{}-{}-{}-{}", h[..4].concat(), h[4..6].concat(), h[6..8].concat(), h[8..10].concat(), h[10..].concat())
    }

    /// What is worth knowing. `mounted`: the filesystem is in use right now, so a journal
    /// that "needs recovery" is simply the journal at work, not a sign of a crash.
    pub fn findings(&self, mounted: bool) -> Vec<Finding> {
        let mut out = Vec::new();
        let say = |out: &mut Vec<Finding>, serious, text: String| out.push(Finding { serious, text });
        if self.checksum_ok == Some(false) {
            say(&mut out, true, "the superblock checksum does not match: the superblock may be damaged; back up and run a full check (e2fsck -f) from another system".into());
        }
        if self.has_errors() {
            let mut text = match self.error_count {
                0 => "the filesystem is marked as having errors".to_string(),
                n => format!("the filesystem has recorded errors ({})", n),
            };
            if let Some(first) = &self.first_error {
                text += &format!(" since {}", crate::utc(first.time));
                if !first.function.is_empty() {
                    text += &format!(" (first in {} line {})", first.function, first.line);
                }
            }
            if let Some(last) = &self.last_error {
                text += &format!(", last at {}", crate::utc(last.time));
                if !last.function.is_empty() {
                    text += &format!(" in {}", last.function);
                }
            }
            text += ": back up your files and run a full check (e2fsck -f) from another system";
            say(&mut out, true, text);
        }
        let recover = self.incompat & INCOMPAT_RECOVER != 0;
        if !mounted && recover {
            say(&mut out, false, "not cleanly unmounted (power cut or crash): the kernel replays the journal when it mounts it".into());
        } else if !mounted && self.state & VALID_FS == 0 {
            let text = if self.has_journal() {
                "marked as not cleanly unmounted: the kernel replays the journal when it mounts it"
            } else {
                "not cleanly unmounted and without a journal: a full check (e2fsck -f) is advisable"
            };
            say(&mut out, !self.has_journal(), text.into());
        }
        if mounted && recover {
            say(&mut out, false, "mounted now: its journal is in use".into());
        }
        if self.state & ORPHAN_FS != 0 {
            say(&mut out, false, "files deleted while still open were being cleaned up (orphans)".into());
        }
        if self.max_mount_count > 0 && i32::from(self.mount_count) >= i32::from(self.max_mount_count) {
            say(&mut out, false, format!("mounted {} times since its last full check", self.mount_count));
        }
        if out.iter().all(|f| !f.serious) && !self.has_errors() {
            let clean = if out.is_empty() { "clean, no errors recorded" } else { "no errors recorded" };
            say(&mut out, false, clean.into());
        }
        out
    }

    /// A few lines for `moorust fsck`.
    pub fn describe(&self) -> Vec<String> {
        let used = self.blocks.saturating_sub(self.free_blocks) * self.block_size;
        let total = self.blocks * self.block_size;
        let mut out = vec![
            format!("label      {}", if self.label.is_empty() { "(none)" } else { &self.label }),
            format!("uuid       {}", self.uuid_text()),
            format!("size       {} ({} used, {} blocks of {})", crate::size::human(total), crate::size::human(used), self.blocks, self.block_size),
            format!("state      {}{}{}",
                if self.state & VALID_FS != 0 { "clean" } else { "not clean" },
                if self.state & ERROR_FS != 0 { ", errors" } else { "" },
                if self.state & ORPHAN_FS != 0 { ", orphans" } else { "" }),
            format!("on error   {}", match self.on_error {
                1 => "continue",
                2 => "remount read-only",
                3 => "panic",
                _ => "default",
            }),
            format!("mounts     {} since the last check{}", self.mount_count,
                if self.max_mount_count > 0 { format!(" (check after {})", self.max_mount_count) } else { String::new() }),
        ];
        if self.last_check > 0 {
            out.push(format!("checked    {}", crate::utc(self.last_check)));
        }
        if self.last_write > 0 {
            out.push(format!("written    {}", crate::utc(self.last_write)));
        }
        if !self.last_mounted.is_empty() {
            out.push(format!("mounted on {}", self.last_mounted));
        }
        out.push(format!("errors     {}", self.error_count));
        out.push(format!("checksum   {}", match self.checksum_ok {
            Some(true) => "ok",
            Some(false) => "WRONG",
            None => "none (no metadata_csum)",
        }));
        out.push(format!("features   {}", self.features().join(" ")));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn blank() -> Vec<u8> {
        let mut sb = vec![0u8; LEN];
        sb[0x38..0x3A].copy_from_slice(&MAGIC.to_le_bytes());
        sb[0x3A] = VALID_FS as u8;
        sb[0x78..0x82].copy_from_slice(b"MOOPERSIST");
        sb[0x04..0x08].copy_from_slice(&1000u32.to_le_bytes());
        sb[0x0C..0x10].copy_from_slice(&250u32.to_le_bytes());
        sb[0x18] = 2;
        sb
    }

    fn set_checksum(sb: &mut [u8]) {
        sb[0x64..0x68].copy_from_slice(&RO_COMPAT_METADATA_CSUM.to_le_bytes());
        let sum = crc32c(!0, &sb[..0x3FC]);
        sb[0x3FC..0x400].copy_from_slice(&sum.to_le_bytes());
    }

    #[test]
    fn crc32c_known_value() {
        // The standard check value of CRC-32C is the inverted result for "123456789".
        assert_eq!(!crc32c(!0, b"123456789"), 0xE306_9283);
    }

    #[test]
    fn clean_filesystem() {
        let mut sb = blank();
        set_checksum(&mut sb);
        let s = parse(&sb).unwrap();
        assert_eq!(s.label, "MOOPERSIST");
        assert_eq!(s.block_size, 4096);
        assert_eq!((s.blocks, s.free_blocks), (1000, 250));
        assert_eq!(s.checksum_ok, Some(true));
        assert!(!s.has_errors());
        assert_eq!(s.findings(false), [Finding { serious: false, text: "clean, no errors recorded".into() }]);
        // A changed byte without a new checksum is noticed.
        sb[0x34] = 9;
        assert_eq!(parse(&sb).unwrap().checksum_ok, Some(false));
        assert!(parse(&sb).unwrap().findings(false)[0].serious);
    }

    #[test]
    fn not_ext4() {
        assert!(parse(&[0u8; LEN]).is_err());
        assert!(parse(&[0u8; 10]).is_err());
    }

    #[test]
    fn power_cut_and_errors() {
        let mut sb = blank();
        sb[0x60] = INCOMPAT_RECOVER as u8;
        sb[0x5C] = COMPAT_HAS_JOURNAL as u8;
        let s = parse(&sb).unwrap();
        let f = s.findings(false);
        assert!(f[0].text.contains("not cleanly unmounted") && !f[0].serious, "{:?}", f);
        assert!(f.iter().any(|f| f.text == "no errors recorded"));
        // Mounted, the same flag only means the journal is in use.
        assert!(s.findings(true)[0].text.contains("journal is in use"));

        sb[0x3A] = (VALID_FS | ERROR_FS) as u8;
        sb[0x194..0x198].copy_from_slice(&3u32.to_le_bytes());
        sb[0x198..0x19C].copy_from_slice(&1_781_000_000u32.to_le_bytes());
        sb[0x1A8..0x1B5].copy_from_slice(b"ext4_lookup\0\0");
        sb[0x1C8..0x1CC].copy_from_slice(&1234u32.to_le_bytes());
        let s = parse(&sb).unwrap();
        assert!(s.has_errors());
        let f = s.findings(false);
        assert!(f[0].serious);
        assert_eq!(f[0].text, "the filesystem has recorded errors (3) since 2026-06-09 10:13 UTC (first in ext4_lookup line 1234): back up your files and run a full check (e2fsck -f) from another system");
    }

    #[test]
    fn feature_names() {
        let mut sb = blank();
        sb[0x5C] = 0x24;
        sb[0x60..0x64].copy_from_slice(&(0x2c2u32 | 0x4000_0000).to_le_bytes());
        let f = parse(&sb).unwrap().features();
        assert_eq!(f, ["has_journal", "dir_index", "filetype", "extent", "64bit", "flex_bg", "unknown:0x40000000"]);
    }

    /// A real filesystem made by mke2fs, then marked the way a crash and errors leave it.
    #[test]
    fn real_image() {
        let Some(mkfs) = ["/usr/sbin/mkfs.ext4", "/sbin/mkfs.ext4"].into_iter().find(|p| std::path::Path::new(p).exists()) else {
            eprintln!("mkfs.ext4 not found: skipped");
            return;
        };
        let image = std::env::temp_dir().join(format!("moorust-ext4-test-{}.img", std::process::id()));
        let path = image.to_str().unwrap().to_string();
        let _ = fs::remove_file(&image);
        fs::File::create(&image).unwrap().set_len(16 << 20).unwrap();
        let made = Command::new(mkfs).args(["-q", "-F", "-L", "MOOPERSIST", "-O", "metadata_csum,64bit", &path]).status();
        if !made.is_ok_and(|s| s.success()) {
            let _ = fs::remove_file(&image);
            eprintln!("mkfs.ext4 failed: skipped");
            return;
        }
        let s = read(&path).unwrap();
        assert_eq!(s.label, "MOOPERSIST");
        assert_eq!(s.checksum_ok, Some(true));
        assert!(s.has_journal() && !s.has_errors());
        assert_eq!(s.blocks * s.block_size, 16 << 20);
        assert!(s.features().iter().any(|f| f == "metadata_csum"));
        assert_eq!(s.findings(false).last().unwrap().text, "clean, no errors recorded");

        let debugfs = ["/usr/sbin/debugfs", "/sbin/debugfs"].into_iter().find(|p| std::path::Path::new(p).exists());
        if let Some(debugfs) = debugfs {
            for request in ["ssv state 3", "ssv error_count 5", "ssv first_error_time 20260609101300", "ssv first_error_func ext4_find_entry", "feature needs_recovery"] {
                let done = Command::new(debugfs).args(["-w", "-R", request, &path]).output().unwrap();
                assert!(done.status.success(), "{}: {}", request, String::from_utf8_lossy(&done.stderr));
            }
            let s = read(&path).unwrap();
            // debugfs keeps the checksum right.
            assert_eq!(s.checksum_ok, Some(true));
            assert_eq!(s.error_count, 5);
            let f = s.findings(false);
            assert!(f[0].serious && f[0].text.contains("recorded errors (5)") && f[0].text.contains("ext4_find_entry"), "{:?}", f);
            assert!(f.iter().any(|f| f.text.contains("not cleanly unmounted")), "{:?}", f);
        }
        let _ = fs::remove_file(&image);
    }
}
