//! `lsblk` and `blkid`: the disks the kernel sees (from /sys/block) and what is on them.
//!
//! There is no udev database here, so the filesystem type, label and UUID are read from each
//! filesystem's own superblock, and PARTUUID from the partition table on the parent disk.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use super::Opts;

type Res = Result<i32, String>;

pub fn run(name: &str, args: &[String]) -> Option<Res> {
    Some(match name {
        "lsblk" => lsblk(args),
        "blkid" => blkid(args),
        _ => return None,
    })
}

// ───────────── reading superblocks ─────────────

fn le16(b: &[u8], at: usize) -> u64 {
    b.get(at..at + 2).map_or(0, |s| u16::from_le_bytes([s[0], s[1]]) as u64)
}

fn le32(b: &[u8], at: usize) -> u64 {
    b.get(at..at + 4).map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]) as u64)
}

fn le64(b: &[u8], at: usize) -> u64 {
    b.get(at..at + 8).map_or(0, |s| u64::from_le_bytes(s.try_into().unwrap_or([0; 8])))
}

fn bytes(b: &[u8], at: usize, len: usize) -> &[u8] {
    b.get(at..at + len).unwrap_or(&[])
}

/// A fixed-size text field: up to the first NUL, trailing spaces removed.
fn text(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).trim_end().to_string()
}

fn utf16(b: &[u8], big_endian: bool) -> String {
    let units: Vec<u16> = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| if big_endian { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) })
        .take_while(|&u| u != 0)
        .collect();
    String::from_utf16_lossy(&units).trim_end().to_string()
}

/// The usual 8-4-4-4-12 form, bytes in the order stored (ext4, btrfs, xfs, swap).
fn uuid(b: &[u8]) -> String {
    let h: String = b.iter().map(|x| format!("{:02x}", x)).collect();
    if h.len() != 32 {
        return h;
    }
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// GPT stores the first three groups little-endian.
fn guid(b: &[u8]) -> String {
    if b.len() != 16 {
        return uuid(b);
    }
    let mut s = b.to_vec();
    s[..4].reverse();
    s[4..6].reverse();
    s[6..8].reverse();
    uuid(&s)
}

/// The 32-bit volume serial of FAT and exFAT, written like Windows does.
fn serial(v: u64) -> String {
    format!("{:04X}-{:04X}", v >> 16, v & 0xffff)
}

fn read_at<R: Read + Seek>(r: &mut R, at: u64, len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    if r.seek(SeekFrom::Start(at)).is_err() {
        return Vec::new();
    }
    let mut got = 0;
    while got < len {
        match r.read(&mut buf[got..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => got += n,
        }
    }
    buf.truncate(got);
    buf
}

/// What `blkid` prints, in its order: (TAG, value).
pub type Tags = Vec<(&'static str, String)>;

fn push(tags: &mut Tags, tag: &'static str, value: String) {
    if !value.is_empty() {
        tags.push((tag, value));
    }
}

/// Enough of the start of a device to find every superblock looked for here (btrfs's is
/// the furthest, at 64 KiB).
const HEAD: usize = 65536 + 4096;

/// The filesystem (and partition table) on a device or image.
pub fn probe<R: Read + Seek>(r: &mut R) -> Tags {
    let b = read_at(r, 0, HEAD);
    let mut tags = Tags::new();
    if let Some(fs) = filesystem(r, &b) {
        tags = fs;
    }
    // A whole disk: its partition table. Checked after the filesystems because a FAT boot
    // sector has the same 0x55AA mark as an MBR.
    if let Some(table) = table(r, &b) {
        let fat = tags.iter().any(|(t, v)| *t == "TYPE" && v == "vfat");
        if !fat {
            push(&mut tags, "PTUUID", table.id);
            push(&mut tags, "PTTYPE", table.kind.into());
        }
    }
    tags
}

fn filesystem<R: Read + Seek>(r: &mut R, b: &[u8]) -> Option<Tags> {
    let mut t = Tags::new();
    let sb = bytes(b, 1024, 1024);
    if le16(sb, 56) == 0xEF53 {
        // ext2/3/4 share the superblock; the features in use tell them apart, as in libblkid.
        let (compat, incompat, ro_compat) = (le32(sb, 92), le32(sb, 96), le32(sb, 100));
        const EXT3_INCOMPAT: u64 = 0x2 | 0x4 | 0x10; // filetype, recover, meta_bg
        const EXT3_RO_COMPAT: u64 = 0x1 | 0x2 | 0x4; // sparse_super, large_file, btree_dir
        let kind = if incompat & !EXT3_INCOMPAT != 0 || ro_compat & !EXT3_RO_COMPAT != 0 {
            "ext4"
        } else if compat & 0x4 != 0 {
            "ext3"
        } else {
            "ext2"
        };
        push(&mut t, "LABEL", text(bytes(sb, 120, 16)));
        push(&mut t, "UUID", uuid(bytes(sb, 104, 16)));
        push(&mut t, "BLOCK_SIZE", (1024u64 << le32(sb, 24).min(16)).to_string());
        push(&mut t, "TYPE", kind.into());
        return Some(t);
    }
    if bytes(b, 4086, 10) == b"SWAPSPACE2" {
        push(&mut t, "LABEL", text(bytes(b, 1024 + 28, 16)));
        push(&mut t, "UUID", uuid(bytes(b, 1024 + 12, 16)));
        push(&mut t, "TYPE", "swap".into());
        return Some(t);
    }
    if bytes(b, 0, 4) == b"hsqs" {
        push(&mut t, "BLOCK_SIZE", le32(b, 12).to_string());
        push(&mut t, "TYPE", "squashfs".into());
        return Some(t);
    }
    if bytes(b, 0, 4) == b"XFSB" {
        push(&mut t, "LABEL", text(bytes(b, 108, 12)));
        push(&mut t, "UUID", uuid(bytes(b, 32, 16)));
        push(&mut t, "BLOCK_SIZE", u32::from_be_bytes(bytes(b, 4, 4).try_into().unwrap_or([0; 4])).to_string());
        push(&mut t, "TYPE", "xfs".into());
        return Some(t);
    }
    if bytes(b, 65536 + 64, 8) == b"_BHRfS_M" {
        push(&mut t, "LABEL", text(bytes(b, 65536 + 0x12b, 256)));
        push(&mut t, "UUID", uuid(bytes(b, 65536 + 32, 16)));
        push(&mut t, "TYPE", "btrfs".into());
        return Some(t);
    }
    if let Some(iso) = iso9660(b) {
        return Some(iso);
    }
    match bytes(b, 3, 8) {
        b"EXFAT   " => {
            push(&mut t, "LABEL", exfat_label(r, b));
            push(&mut t, "UUID", serial(le32(b, 100)));
            push(&mut t, "TYPE", "exfat".into());
            return Some(t);
        }
        b"NTFS    " => {
            push(&mut t, "LABEL", ntfs_label(r, b));
            push(&mut t, "UUID", format!("{:016X}", le64(b, 72)));
            push(&mut t, "TYPE", "ntfs".into());
            return Some(t);
        }
        _ => {}
    }
    // FAT: the type name sits at 82 on FAT32 and at 54 on FAT12/16, the serial and label
    // just before it.
    let sector = le16(b, 11);
    let sane = matches!(sector, 512 | 1024 | 2048 | 4096) && b.get(13).is_some_and(|&c| c != 0);
    let (serial_at, label_at) = if bytes(b, 82, 5) == b"FAT32" {
        (67, 71)
    } else if bytes(b, 54, 3) == b"FAT" {
        (39, 43)
    } else {
        return None;
    };
    if !sane {
        return None;
    }
    let label = text(bytes(b, label_at, 11));
    if label != "NO NAME" {
        push(&mut t, "LABEL", label);
    }
    push(&mut t, "UUID", serial(le32(b, serial_at)));
    push(&mut t, "BLOCK_SIZE", sector.to_string());
    push(&mut t, "TYPE", "vfat".into());
    Some(t)
}

/// ISO 9660 (CDs, DVDs and the MooRust ISO). The Joliet name is preferred, like blkid.
fn iso9660(b: &[u8]) -> Option<Tags> {
    let pvd = bytes(b, 16 * 2048, 2048);
    if bytes(pvd, 1, 5) != b"CD001" || pvd[0] != 1 {
        return None;
    }
    let mut label = text(bytes(pvd, 40, 32));
    for n in 17..32 {
        let d = bytes(b, n * 2048, 2048);
        if bytes(d, 1, 5) != b"CD001" || d[0] == 255 {
            break;
        }
        // A supplementary descriptor with a UCS-2 escape sequence is Joliet.
        if d[0] == 2 && matches!(bytes(d, 88, 3), b"%/@" | b"%/C" | b"%/E") {
            let joliet = utf16(bytes(d, 40, 32), true);
            if !joliet.is_empty() {
                label = joliet;
            }
        }
    }
    let mut t = Tags::new();
    push(&mut t, "LABEL", label);
    // blkid makes a UUID from the creation time: YYYY-MM-DD-HH-MM-SS-CC.
    let date = bytes(pvd, 813, 16);
    if date.iter().all(u8::is_ascii_digit) && date.iter().any(|&c| c != b'0') {
        let d = String::from_utf8_lossy(date);
        push(&mut t, "UUID", format!("{}-{}-{}-{}-{}-{}-{}", &d[..4], &d[4..6], &d[6..8], &d[8..10], &d[10..12], &d[12..14], &d[14..16]));
    }
    push(&mut t, "BLOCK_SIZE", le16(pvd, 128).to_string());
    push(&mut t, "TYPE", "iso9660".into());
    Some(t)
}

/// The exFAT label is an entry (type 0x83) in the root directory.
fn exfat_label<R: Read + Seek>(r: &mut R, b: &[u8]) -> String {
    let (sector_shift, cluster_shift) = (b[108] as u64, b[109] as u64);
    if sector_shift > 12 || cluster_shift > 25 {
        return String::new();
    }
    let heap = le32(b, 88) << sector_shift;
    let root = le32(b, 96).max(2) - 2;
    let size = (1usize << (sector_shift + cluster_shift)).min(65536);
    let dir = read_at(r, heap + (root << (sector_shift + cluster_shift)), size);
    for e in dir.as_chunks::<32>().0 {
        match e[0] {
            0 => break,
            0x83 => return utf16(&e[2..2 + 2 * (e[1] as usize).min(11)], false),
            _ => {}
        }
    }
    String::new()
}

/// The NTFS label is attribute 0x60 of MFT record 3 ($Volume).
fn ntfs_label<R: Read + Seek>(r: &mut R, b: &[u8]) -> String {
    let sector = le16(b, 11);
    let cluster = sector * match b[13] {
        n @ 0..=0x80 => n as u64,
        n => 1 << (256 - n as u64).min(31),
    };
    let record = match b[64] as i8 {
        n if n > 0 => n as u64 * cluster,
        n => 1u64 << (-(n as i64)).clamp(0, 20),
    };
    if sector == 0 || cluster == 0 || !(256..=65536).contains(&record) {
        return String::new();
    }
    let mut rec = read_at(r, le64(b, 48) * cluster + 3 * record, record as usize);
    if bytes(&rec, 0, 4) != b"FILE" {
        return String::new();
    }
    // The last two bytes of every sector were swapped for a check value when written
    // ("update sequence"); put the real ones back before reading the attributes.
    let (usa, count) = (le16(&rec, 4) as usize, le16(&rec, 6) as usize);
    for i in 1..count {
        let end = i * sector as usize;
        if end > rec.len() || usa + 2 * i + 2 > rec.len() {
            break;
        }
        let fix = [rec[usa + 2 * i], rec[usa + 2 * i + 1]];
        rec[end - 2..end].copy_from_slice(&fix);
    }
    let mut at = le16(&rec, 20) as usize;
    while at + 24 <= rec.len() {
        let (kind, len) = (le32(&rec, at), le32(&rec, at + 4) as usize);
        if kind == 0xffff_ffff || len == 0 {
            break;
        }
        if kind == 0x60 && rec[at + 8] == 0 {
            let (vlen, voff) = (le32(&rec, at + 16) as usize, le16(&rec, at + 20) as usize);
            return utf16(bytes(&rec, at + voff, vlen), false);
        }
        at += len;
    }
    String::new()
}

struct Table {
    kind: &'static str,
    id: String,
    /// (first byte, PARTUUID, PARTLABEL) of each partition, in slot order.
    parts: Vec<(u64, String, String)>,
}

/// A GPT (at LBA 1, for 512 or 4096 byte sectors) or an MBR partition table.
fn table<R: Read + Seek>(r: &mut R, b: &[u8]) -> Option<Table> {
    for lbs in [512u64, 4096] {
        let h = bytes(b, lbs as usize, 92);
        if bytes(h, 0, 8) != b"EFI PART" {
            continue;
        }
        let (start, count, size) = (le64(h, 72), le32(h, 80).min(256), le32(h, 84));
        if !(128..=1024).contains(&size) {
            return None;
        }
        let entries = read_at(r, start * lbs, (count * size) as usize);
        let parts = entries
            .chunks_exact(size as usize)
            .map(|e| (le64(e, 32) * lbs, if e[..16].iter().all(|&x| x == 0) { String::new() } else { guid(&e[16..32]) }, utf16(&e[56..128], false)))
            .collect();
        return Some(Table { kind: "gpt", id: guid(bytes(h, 56, 16)), parts });
    }
    if bytes(b, 510, 2) != [0x55, 0xAA] {
        return None;
    }
    // A real MBR has sane status bytes in its four entries.
    let entries = bytes(b, 446, 64);
    if entries.as_chunks::<16>().0.iter().any(|e| e[0] != 0 && e[0] != 0x80) {
        return None;
    }
    let sig = le32(b, 440);
    let parts = entries.as_chunks::<16>().0.iter().enumerate().map(|(i, e)| (le32(e, 8) * 512, format!("{:08x}-{:02x}", sig, i + 1), String::new())).collect();
    Some(Table { kind: "dos", id: format!("{:08x}", sig), parts })
}

/// PARTLABEL and PARTUUID of partition `name`, from the table on the disk it belongs to.
fn partition_tags(sys: &Path, name: &str) -> Tags {
    let mut tags = Tags::new();
    let dir = sys.join("class/block").join(name);
    let number: usize = read(&dir.join("partition")).parse().unwrap_or(0);
    let Some(disk) = fs::canonicalize(&dir).ok().and_then(|p| p.parent().and_then(|d| d.file_name()).map(|n| n.to_string_lossy().into_owned())) else {
        return tags;
    };
    if number == 0 {
        return tags;
    }
    let start: u64 = read(&dir.join("start")).parse().unwrap_or(0) * 512;
    let Ok(mut f) = File::open(format!("/dev/{}", disk)) else { return tags };
    let head = read_at(&mut f, 0, 8192);
    if let Some(t) = table(&mut f, &head) {
        // Linux numbers GPT partitions by slot; MBR logical ones (5+) are not in the table.
        let found = if t.kind == "gpt" { t.parts.get(number - 1) } else { t.parts.iter().find(|p| p.0 == start) };
        if let Some((_, id, label)) = found {
            push(&mut tags, "PARTLABEL", label.clone());
            push(&mut tags, "PARTUUID", id.clone());
        }
    }
    tags
}

/// Everything blkid shows for `/dev/NAME` (or a file).
fn describe(sys: &Path, path: &str) -> io::Result<Tags> {
    let mut f = File::open(path)?;
    let mut tags = probe(&mut f);
    if let Some(name) = path.strip_prefix("/dev/") {
        tags.extend(partition_tags(sys, name));
    }
    Ok(tags)
}

// ───────────── the device tree ─────────────

fn read(p: &Path) -> String {
    fs::read_to_string(p).map(|s| s.trim().to_string()).unwrap_or_default()
}

#[derive(Clone, Debug, Default)]
struct Dev {
    /// The kernel name (sda1, dm-0); `name` is what is shown (the mapper name for dm).
    kname: String,
    name: String,
    majmin: String,
    removable: bool,
    size: u64,
    ro: bool,
    kind: String,
    model: String,
    children: Vec<Dev>,
}

fn load(dir: &Path, kname: &str) -> Dev {
    let mut d = Dev {
        kname: kname.into(),
        name: kname.into(),
        majmin: read(&dir.join("dev")),
        removable: read(&dir.join("removable")) == "1",
        size: read(&dir.join("size")).parse::<u64>().unwrap_or(0) * 512,
        ro: read(&dir.join("ro")) == "1",
        model: read(&dir.join("device/model")),
        ..Dev::default()
    };
    d.kind = if dir.join("partition").exists() {
        "part".into()
    } else if kname.starts_with("sr") {
        "rom".into()
    } else if kname.starts_with("loop") {
        "loop".into()
    } else if kname.starts_with("dm-") {
        let name = read(&dir.join("dm/name"));
        if !name.is_empty() {
            d.name = name;
        }
        match read(&dir.join("dm/uuid")) {
            u if u.starts_with("LVM-") => "lvm".into(),
            u if u.starts_with("CRYPT-") => "crypt".into(),
            _ => "dm".into(),
        }
    } else if kname.starts_with("md") {
        let level = read(&dir.join("md/level"));
        if level.is_empty() { "md".into() } else { level }
    } else {
        "disk".into()
    };
    d
}

fn sorted_names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir).map(|r| r.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
    // sda2 before sda10.
    v.sort_by_key(|n| {
        let digits = n.len() - n.trim_end_matches(|c: char| c.is_ascii_digit()).len();
        (n[..n.len() - digits].to_string(), n[n.len() - digits..].parse::<u64>().unwrap_or(0))
    });
    v
}

/// Devices that sit on top of `dir` (a partition used by LVM or LUKS, for example).
fn holders(sys: &Path, dir: &Path, depth: usize) -> Vec<Dev> {
    if depth > 4 {
        return Vec::new();
    }
    sorted_names(&dir.join("holders")).iter().map(|h| node(sys, &sys.join("block").join(h), h, depth + 1)).collect()
}

fn node(sys: &Path, dir: &Path, kname: &str, depth: usize) -> Dev {
    let mut d = load(dir, kname);
    for p in sorted_names(dir) {
        let pdir = dir.join(&p);
        if pdir.join("partition").exists() {
            let mut part = load(&pdir, &p);
            part.children = holders(sys, &pdir, depth);
            d.children.push(part);
        }
    }
    d.children.extend(holders(sys, dir, depth));
    d
}

/// The block devices under `sys` (normally /sys) as lsblk shows them: disks at the top,
/// their partitions and whatever is built on those below. Empty loop devices and RAM
/// disks are left out unless `all`.
fn devices(sys: &Path, all: bool) -> Vec<Dev> {
    let block = sys.join("block");
    sorted_names(&block)
        .into_iter()
        .filter(|n| {
            let dir = block.join(n);
            // A device built on others appears under them instead.
            let stacked = fs::read_dir(dir.join("slaves")).is_ok_and(|mut r| r.next().is_some());
            let empty = read(&dir.join("size")) == "0";
            !stacked && (all || !(n.starts_with("ram") || (n.starts_with("loop") && empty)))
        })
        .map(|n| node(sys, &block.join(&n), &n, 0))
        .collect()
}

/// Mount points by device, from /proc/self/mountinfo (matched by number, or by the source
/// name, which btrfs needs) and /proc/swaps.
fn mount_points(mountinfo: &str, swaps: &str) -> HashMap<String, Vec<String>> {
    let mut m: HashMap<String, Vec<String>> = HashMap::new();
    for l in mountinfo.lines() {
        let f: Vec<&str> = l.split_whitespace().collect();
        let Some(sep) = f.iter().position(|x| *x == "-") else { continue };
        let (Some(majmin), Some(point)) = (f.get(2), f.get(4)) else { continue };
        let point = point.replace("\\040", " ").replace("\\011", "\t").replace("\\134", "\\");
        m.entry(majmin.to_string()).or_default().push(point.clone());
        if let Some(src) = f.get(sep + 2).and_then(|s| s.strip_prefix("/dev/")) {
            m.entry(format!("name:{}", src)).or_default().push(point);
        }
    }
    for l in swaps.lines().skip(1) {
        if let Some(dev) = l.split_whitespace().next().and_then(|s| s.strip_prefix("/dev/")) {
            m.entry(format!("name:{}", dev)).or_default().push("[SWAP]".into());
        }
    }
    m
}

/// Sizes as lsblk prints them: 953.9G, 512M, 1K.
fn human(bytes: u64) -> String {
    let units = ["B", "K", "M", "G", "T", "P", "E"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < units.len() {
        v /= 1024.0;
        i += 1;
    }
    let s = format!("{:.1}", v);
    format!("{}{}", s.strip_suffix(".0").unwrap_or(&s), units[i])
}

const COLUMNS: [&str; 15] = ["NAME", "KNAME", "PATH", "MAJ:MIN", "RM", "SIZE", "RO", "TYPE", "MOUNTPOINT", "MOUNTPOINTS", "FSTYPE", "LABEL", "UUID", "PARTUUID", "MODEL"];

fn right_aligned(col: &str) -> bool {
    matches!(col, "MAJ:MIN" | "RM" | "SIZE" | "RO")
}

fn lsblk(args: &[String]) -> Res {
    // `-o NAME,SIZE` and `--output=...` as well as the short forms.
    let mut short = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--fs" => short.push("-f".to_string()),
            "--all" => short.push("-a".to_string()),
            "--bytes" => short.push("-b".to_string()),
            "--nodeps" => short.push("-d".to_string()),
            "--list" => short.push("-l".to_string()),
            "--noheadings" => short.push("-n".to_string()),
            "--paths" => short.push("-p".to_string()),
            "--output" => {
                short.push("-o".into());
                short.push(it.next().ok_or("--output needs a list of columns")?.clone());
            }
            s if s.starts_with("--output=") => short.push(format!("-o{}", &s[9..])),
            _ => short.push(a.clone()),
        }
    }
    let o = Opts::parse(&short, "fabdlnp", "o")?;
    let mut cols: Vec<String> = if o.has('f') {
        ["NAME", "FSTYPE", "LABEL", "UUID", "MOUNTPOINTS"].map(String::from).to_vec()
    } else {
        ["NAME", "MAJ:MIN", "RM", "SIZE", "RO", "TYPE", "MOUNTPOINTS"].map(String::from).to_vec()
    };
    if let Some(list) = o.value('o') {
        // `-o +UUID` adds to the usual columns.
        let (add, list) = match list.strip_prefix('+') {
            Some(rest) => (true, rest),
            None => (false, list),
        };
        let wanted: Vec<String> = list.split(',').filter(|c| !c.is_empty()).map(|c| c.trim().to_uppercase()).collect();
        if let Some(bad) = wanted.iter().find(|c| !COLUMNS.contains(&c.as_str())) {
            return Err(format!("unknown column: {} (known: {})", bad, COLUMNS.join(",")));
        }
        if add { cols.extend(wanted) } else { cols = wanted }
    }
    let sys = Path::new("/sys");
    let mut devs = devices(sys, o.has('a'));
    let wanted: Vec<String> = o.args.iter().map(|a| a.trim_start_matches("/dev/").to_string()).collect();
    if !wanted.is_empty() {
        let mut found = Vec::new();
        for w in &wanted {
            match find(&devs, w) {
                Some(d) => found.push(d.clone()),
                None => return Err(format!("{}: not a block device", w)),
            }
        }
        devs = found;
    }
    let mounts = mount_points(&fs::read_to_string("/proc/self/mountinfo").unwrap_or_default(), &fs::read_to_string("/proc/swaps").unwrap_or_default());
    let probing = cols.iter().any(|c| matches!(c.as_str(), "FSTYPE" | "LABEL" | "UUID" | "PARTUUID"));
    let opts = Show { cols: &cols, mounts: &mounts, bytes: o.has('b'), paths: o.has('p'), probing, tree: !o.has('l'), nodeps: o.has('d') };
    let mut rows: Vec<Vec<String>> = Vec::new();
    if !o.has('n') {
        rows.push(cols.clone());
    }
    for d in &devs {
        rows_for(sys, d, "", "", &opts, &mut rows);
    }
    print_table(&cols, &rows);
    Ok(0)
}

fn find<'a>(devs: &'a [Dev], kname: &str) -> Option<&'a Dev> {
    devs.iter().find_map(|d| if d.kname == kname || d.name == kname { Some(d) } else { find(&d.children, kname) })
}

struct Show<'a> {
    cols: &'a [String],
    mounts: &'a HashMap<String, Vec<String>>,
    bytes: bool,
    paths: bool,
    probing: bool,
    tree: bool,
    nodeps: bool,
}

/// One row per device; a device mounted in several places spreads over several lines.
fn rows_for(sys: &Path, d: &Dev, lead: &str, branch: &str, s: &Show, rows: &mut Vec<Vec<String>>) {
    let mut points = s.mounts.get(&d.majmin).cloned().unwrap_or_default();
    for p in s.mounts.get(&format!("name:{}", d.kname)).into_iter().flatten() {
        if !points.contains(p) {
            points.push(p.clone());
        }
    }
    let tags = if s.probing { describe(sys, &format!("/dev/{}", d.kname)).unwrap_or_default() } else { Tags::new() };
    let tag = |t: &str| tags.iter().find(|(k, _)| *k == t).map(|(_, v)| v.clone()).unwrap_or_default();
    let path = if d.kind == "lvm" || d.kind == "crypt" || d.kind == "dm" { format!("/dev/mapper/{}", d.name) } else { format!("/dev/{}", d.kname) };
    let shown = if s.paths { path.clone() } else { d.name.clone() };
    let cells: Vec<String> = s
        .cols
        .iter()
        .map(|c| match c.as_str() {
            "NAME" => format!("{}{}{}", if s.tree { lead } else { "" }, if s.tree { branch } else { "" }, shown),
            "KNAME" => d.kname.clone(),
            "PATH" => path.clone(),
            "MAJ:MIN" => d.majmin.clone(),
            "RM" => (d.removable as u8).to_string(),
            "SIZE" => if s.bytes { d.size.to_string() } else { human(d.size) },
            "RO" => (d.ro as u8).to_string(),
            "TYPE" => d.kind.clone(),
            "MOUNTPOINT" => points.first().cloned().unwrap_or_default(),
            "MOUNTPOINTS" => points.join("\n"),
            "FSTYPE" => tag("TYPE"),
            "MODEL" => d.model.clone(),
            other => tag(other),
        })
        .collect();
    let height = cells.iter().map(|c| c.lines().count()).max().unwrap_or(1).max(1);
    for line in 0..height {
        rows.push(cells.iter().map(|c| c.lines().nth(line).unwrap_or("").to_string()).collect());
    }
    if s.nodeps {
        return;
    }
    // Below a device, `│ ` continues its branch while it has more children.
    let lead = format!("{}{}", lead, match branch { "├─" => "│ ", "└─" => "  ", _ => "" });
    for (i, c) in d.children.iter().enumerate() {
        let b = if i + 1 == d.children.len() { "└─" } else { "├─" };
        rows_for(sys, c, &lead, b, s, rows);
    }
}

fn print_table(cols: &[String], rows: &[Vec<String>]) {
    let width: Vec<usize> = (0..cols.len()).map(|i| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0)).collect();
    for r in rows {
        let mut line = String::new();
        for (i, cell) in r.iter().enumerate() {
            let pad = width[i] - cell.chars().count();
            if i > 0 {
                line.push(' ');
            }
            if right_aligned(&cols[i]) {
                line.push_str(&" ".repeat(pad));
                line.push_str(cell);
            } else {
                line.push_str(cell);
                if i + 1 < r.len() {
                    line.push_str(&" ".repeat(pad));
                }
            }
        }
        println!("{}", line.trim_end());
    }
}

// ───────────── blkid ─────────────

fn all_paths(sys: &Path) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(d: &Dev, out: &mut Vec<String>) {
        out.push(format!("/dev/{}", d.kname));
        for c in &d.children {
            walk(c, out);
        }
    }
    for d in devices(sys, false) {
        walk(&d, &mut out);
    }
    out.dedup();
    out
}

fn blkid(args: &[String]) -> Res {
    let o = Opts::parse(args, "pgw", "soLUc")?;
    let sys = Path::new("/sys");
    let only: Vec<String> = o.values('s').iter().map(|s| s.to_uppercase()).collect();
    let format = o.value('o').unwrap_or("full");
    if !["full", "value", "export", "device"].contains(&format) {
        return Err(format!("unsupported output format '{}' (full, value, export, device)", format));
    }
    // `blkid -L NAME` / `-U ID`: which device has that label or UUID.
    let lookup = o.value('L').map(|v| ("LABEL", v)).or_else(|| o.value('U').map(|v| ("UUID", v)));
    if let Some((tag, value)) = lookup {
        for p in all_paths(sys) {
            if describe(sys, &p).is_ok_and(|t| t.iter().any(|(k, v)| *k == tag && v == value)) {
                println!("{}", p);
                return Ok(0);
            }
        }
        return Ok(2);
    }
    let explicit = !o.args.is_empty();
    let paths = if explicit { o.args.clone() } else { all_paths(sys) };
    let mut found = false;
    let mut rc = 2;
    for p in &paths {
        let tags = match describe(sys, p) {
            Ok(t) => t,
            Err(e) => {
                // Listing everything as a user: the devices are root's, nothing to say.
                if explicit {
                    eprintln!("blkid: {}: {}", p, e);
                }
                continue;
            }
        };
        let tags: Tags = tags.into_iter().filter(|(k, _)| only.is_empty() || only.iter().any(|w| w == k)).collect();
        if tags.is_empty() {
            continue;
        }
        found = true;
        rc = 0;
        match format {
            "value" => tags.iter().for_each(|(_, v)| println!("{}", v)),
            "device" => println!("{}", p),
            "export" => {
                println!("DEVNAME={}", p);
                tags.iter().for_each(|(k, v)| println!("{}={}", k, v));
                println!();
            }
            _ => {
                let fields: Vec<String> = tags.iter().map(|(k, v)| format!("{}=\"{}\"", k, v.replace('"', "\\\""))).collect();
                println!("{}: {}", p, fields.join(" "));
            }
        }
    }
    if !found && !explicit && unsafe { libc::geteuid() } != 0 {
        eprintln!("blkid: reading disks needs root (try: sudo blkid)");
    }
    Ok(rc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::path::PathBuf;
    use std::process::Command;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("moorust-disks-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn tag<'a>(t: &'a Tags, k: &str) -> &'a str {
        t.iter().find(|(x, _)| *x == k).map_or("", |(_, v)| v.as_str())
    }

    #[test]
    fn sys_tree() {
        let sys = tmp("sys");
        let b = sys.join("block");
        write(&b.join("vda/dev"), "253:0\n");
        write(&b.join("vda/size"), "2097152\n");
        write(&b.join("vda/removable"), "0\n");
        write(&b.join("vda/ro"), "0\n");
        for (n, size) in [("vda1", "2048"), ("vda2", "4096"), ("vda10", "8")] {
            write(&b.join("vda").join(n).join("partition"), "1\n");
            write(&b.join("vda").join(n).join("size"), size);
            write(&b.join("vda").join(n).join("dev"), "253:1");
        }
        fs::create_dir_all(b.join("vda/vda2/holders/dm-0")).unwrap();
        write(&b.join("dm-0/dev"), "252:0");
        write(&b.join("dm-0/size"), "4000");
        write(&b.join("dm-0/dm/name"), "secret");
        write(&b.join("dm-0/dm/uuid"), "CRYPT-LUKS2-abc");
        fs::create_dir_all(b.join("dm-0/slaves/vda2")).unwrap();
        write(&b.join("sr0/size"), "1000");
        write(&b.join("sr0/removable"), "1");
        write(&b.join("loop0/size"), "0");
        write(&b.join("ram0/size"), "8192");

        let d = devices(&sys, false);
        let names: Vec<&str> = d.iter().map(|x| x.kname.as_str()).collect();
        assert_eq!(names, ["sr0", "vda"]);
        let vda = &d[1];
        assert_eq!((vda.majmin.as_str(), vda.size, vda.kind.as_str()), ("253:0", 1 << 30, "disk"));
        let parts: Vec<&str> = vda.children.iter().map(|x| x.kname.as_str()).collect();
        assert_eq!(parts, ["vda1", "vda2", "vda10"]);
        assert_eq!(vda.children[1].children[0].name, "secret");
        assert_eq!(vda.children[1].children[0].kind, "crypt");
        assert!(d[0].removable && d[0].kind == "rom");
        // With -a the empty loop device and the RAM disk show too (dm-0 stays under vda2).
        assert_eq!(devices(&sys, true).len(), 4);

        let mut rows = Vec::new();
        let cols: Vec<String> = ["NAME", "SIZE", "TYPE"].map(String::from).to_vec();
        let mounts = HashMap::new();
        let s = Show { cols: &cols, mounts: &mounts, bytes: false, paths: false, probing: false, tree: true, nodeps: false };
        rows_for(&sys, vda, "", "", &s, &mut rows);
        let names: Vec<&str> = rows.iter().map(|r| r[0].as_str()).collect();
        assert_eq!(names, ["vda", "├─vda1", "├─vda2", "│ └─secret", "└─vda10"]);
        assert_eq!(rows[0][1], "1G");
        let _ = fs::remove_dir_all(&sys);
    }

    #[test]
    fn mounts_and_sizes() {
        let info = "22 1 253:1 / / rw - ext4 /dev/vda1 rw\n30 22 0:40 / /mnt/my\\040disk rw - btrfs /dev/vdb rw\n";
        let m = mount_points(info, "Filename Type Size Used Priority\n/dev/zram0 partition 100 0 -2\n");
        assert_eq!(m["253:1"], ["/"]);
        assert_eq!(m["name:vdb"], ["/mnt/my disk"]);
        assert_eq!(m["name:zram0"], ["[SWAP]"]);
        assert_eq!(human(1 << 30), "1G");
        assert_eq!(human(1_024_209_543_168), "953.9G");
        assert_eq!(human(512), "512B");
        assert_eq!(human(0), "0B");
    }

    /// A tiny filesystem made by the real mkfs, when this machine has it.
    fn mkfs(cmd: &str, args: &[&str], size: u64) -> Option<Vec<u8>> {
        let dir = tmp(&format!("mkfs-{}", cmd.replace('.', "-")));
        let img = dir.join("img");
        File::create(&img).ok()?.set_len(size).ok()?;
        let found = ["/usr/sbin/", "/sbin/", "/usr/bin/"].iter().map(|p| format!("{}{}", p, cmd)).find(|p| Path::new(p).exists())?;
        let ok = Command::new(found).args(args).arg(&img).output().ok()?.status.success();
        let data = fs::read(&img).ok();
        let _ = fs::remove_dir_all(&dir);
        if ok { data } else { None }
    }

    #[test]
    fn ext4_from_mkfs() {
        let Some(img) = mkfs("mkfs.ext4", &["-q", "-F", "-L", "UJI", "-U", "0f3d6b84-1b2c-4d5e-8f90-123456789abc"], 4 << 20) else { return };
        let t = probe(&mut Cursor::new(img));
        assert_eq!(tag(&t, "TYPE"), "ext4");
        assert_eq!(tag(&t, "LABEL"), "UJI");
        assert_eq!(tag(&t, "UUID"), "0f3d6b84-1b2c-4d5e-8f90-123456789abc");
    }

    #[test]
    fn vfat_from_mkfs() {
        let Some(img) = mkfs("mkfs.vfat", &["-F", "32", "-n", "STICK", "-i", "1234ABCD"], 40 << 20) else { return };
        let t = probe(&mut Cursor::new(img));
        assert_eq!((tag(&t, "TYPE"), tag(&t, "LABEL"), tag(&t, "UUID")), ("vfat", "STICK", "1234-ABCD"));
    }

    #[test]
    fn handmade_superblocks() {
        // ext2: magic only, no features.
        let mut b = vec![0u8; HEAD];
        b[1024 + 56..1024 + 58].copy_from_slice(&[0x53, 0xEF]);
        b[1024 + 120..1024 + 124].copy_from_slice(b"data");
        assert_eq!(tag(&probe(&mut Cursor::new(b.clone())), "TYPE"), "ext2");
        b[1024 + 92] = 4; // has_journal
        assert_eq!(tag(&probe(&mut Cursor::new(b.clone())), "TYPE"), "ext3");
        b[1024 + 96] = 0x40; // extents
        let t = probe(&mut Cursor::new(b));
        assert_eq!((tag(&t, "TYPE"), tag(&t, "LABEL"), tag(&t, "BLOCK_SIZE")), ("ext4", "data", "1024"));

        // swap
        let mut b = vec![0u8; 8192];
        b[4086..4096].copy_from_slice(b"SWAPSPACE2");
        b[1024 + 12..1024 + 28].copy_from_slice(&[0x11; 16]);
        b[1024 + 28..1024 + 32].copy_from_slice(b"swp1");
        let t = probe(&mut Cursor::new(b));
        assert_eq!((tag(&t, "TYPE"), tag(&t, "LABEL"), tag(&t, "UUID")), ("swap", "swp1", "11111111-1111-1111-1111-111111111111"));

        // squashfs, xfs, btrfs
        let mut b = vec![0u8; 4096];
        b[..4].copy_from_slice(b"hsqs");
        assert_eq!(tag(&probe(&mut Cursor::new(b)), "TYPE"), "squashfs");
        let mut b = vec![0u8; 4096];
        b[..4].copy_from_slice(b"XFSB");
        b[4..8].copy_from_slice(&4096u32.to_be_bytes());
        b[108..111].copy_from_slice(b"xfs");
        let t = probe(&mut Cursor::new(b));
        assert_eq!((tag(&t, "TYPE"), tag(&t, "LABEL"), tag(&t, "BLOCK_SIZE")), ("xfs", "xfs", "4096"));
        let mut b = vec![0u8; HEAD];
        b[65536 + 64..65536 + 72].copy_from_slice(b"_BHRfS_M");
        b[65536 + 0x12b..65536 + 0x12b + 5].copy_from_slice(b"pool1");
        let t = probe(&mut Cursor::new(b));
        assert_eq!((tag(&t, "TYPE"), tag(&t, "LABEL")), ("btrfs", "pool1"));

        // FAT16
        let mut b = vec![0u8; 4096];
        b[11..13].copy_from_slice(&512u16.to_le_bytes());
        b[13] = 4;
        b[39..43].copy_from_slice(&0xA1B2C3D4u32.to_le_bytes());
        b[43..54].copy_from_slice(b"NO NAME    ");
        b[54..62].copy_from_slice(b"FAT16   ");
        b[510..512].copy_from_slice(&[0x55, 0xAA]);
        let t = probe(&mut Cursor::new(b));
        assert_eq!((tag(&t, "TYPE"), tag(&t, "LABEL"), tag(&t, "UUID")), ("vfat", "", "A1B2-C3D4"));
        assert_eq!(tag(&t, "PTTYPE"), "", "a FAT boot sector is not an MBR");
    }

    #[test]
    fn exfat_and_ntfs() {
        // exFAT: 512-byte sectors, 1 sector per cluster, heap at sector 8, root in cluster 2.
        let mut b = vec![0u8; 16384];
        b[3..11].copy_from_slice(b"EXFAT   ");
        b[88..92].copy_from_slice(&8u32.to_le_bytes());
        b[96..100].copy_from_slice(&2u32.to_le_bytes());
        b[100..104].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        b[108] = 9;
        b[109] = 0;
        let root = 8 * 512;
        b[root] = 0x81; // bitmap entry, skipped
        b[root + 32] = 0x83;
        b[root + 33] = 3;
        for (i, c) in "USB".encode_utf16().enumerate() {
            b[root + 34 + 2 * i..root + 36 + 2 * i].copy_from_slice(&c.to_le_bytes());
        }
        let t = probe(&mut Cursor::new(b));
        assert_eq!((tag(&t, "TYPE"), tag(&t, "LABEL"), tag(&t, "UUID")), ("exfat", "USB", "1234-5678"));

        // NTFS: 512-byte sectors, 1 sector per cluster, MFT at cluster 16, 1 KiB records.
        let mut b = vec![0u8; 32768];
        b[3..11].copy_from_slice(b"NTFS    ");
        b[11..13].copy_from_slice(&512u16.to_le_bytes());
        b[13] = 1;
        b[48..56].copy_from_slice(&16u64.to_le_bytes());
        b[64] = (-10i8) as u8;
        b[72..80].copy_from_slice(&0x0123_4567_89AB_CDEFu64.to_le_bytes());
        let r = 16 * 512 + 3 * 1024;
        b[r..r + 4].copy_from_slice(b"FILE");
        b[r + 4..r + 6].copy_from_slice(&48u16.to_le_bytes()); // update sequence at 48
        b[r + 6..r + 8].copy_from_slice(&3u16.to_le_bytes()); // check value + 2 sectors
        b[r + 20..r + 22].copy_from_slice(&56u16.to_le_bytes());
        let a = r + 56;
        b[a..a + 4].copy_from_slice(&0x60u32.to_le_bytes());
        b[a + 4..a + 8].copy_from_slice(&40u32.to_le_bytes());
        b[a + 16..a + 20].copy_from_slice(&8u32.to_le_bytes());
        b[a + 20..a + 22].copy_from_slice(&24u16.to_le_bytes());
        for (i, c) in "Data".encode_utf16().enumerate() {
            b[a + 24 + 2 * i..a + 26 + 2 * i].copy_from_slice(&c.to_le_bytes());
        }
        b[a + 40..a + 44].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        let t = probe(&mut Cursor::new(b));
        assert_eq!((tag(&t, "TYPE"), tag(&t, "LABEL"), tag(&t, "UUID")), ("ntfs", "Data", "0123456789ABCDEF"));
    }

    #[test]
    fn iso_and_partition_tables() {
        let mut b = vec![0u8; 20 * 2048];
        let p = 16 * 2048;
        b[p] = 1;
        b[p + 1..p + 6].copy_from_slice(b"CD001");
        b[p + 40..p + 72].copy_from_slice(b"MOORUST                         ");
        b[p + 128..p + 130].copy_from_slice(&2048u16.to_le_bytes());
        b[p + 813..p + 829].copy_from_slice(b"2026121014300500");
        b[17 * 2048] = 255;
        b[17 * 2048 + 1..17 * 2048 + 6].copy_from_slice(b"CD001");
        // An ISO hybrid also carries an MBR for USB sticks.
        b[440..444].copy_from_slice(&0xDEADBEEFu32.to_le_bytes());
        b[446] = 0x80;
        b[446 + 8..446 + 12].copy_from_slice(&64u32.to_le_bytes());
        b[510..512].copy_from_slice(&[0x55, 0xAA]);
        let t = probe(&mut Cursor::new(b.clone()));
        assert_eq!((tag(&t, "TYPE"), tag(&t, "LABEL"), tag(&t, "UUID")), ("iso9660", "MOORUST", "2026-12-10-14-30-05-00"));
        assert_eq!((tag(&t, "PTTYPE"), tag(&t, "PTUUID")), ("dos", "deadbeef"));
        let mbr = table(&mut Cursor::new(b.clone()), &b).unwrap();
        assert_eq!(mbr.parts[0], (64 * 512, "deadbeef-01".to_string(), String::new()));

        // GPT with one partition named "root".
        let mut g = vec![0u8; 34 * 512];
        g[510..512].copy_from_slice(&[0x55, 0xAA]); // protective MBR
        g[450] = 0xEE;
        let h = 512;
        g[h..h + 8].copy_from_slice(b"EFI PART");
        g[h + 56..h + 72].copy_from_slice(&[0x78, 0x56, 0x34, 0x12, 0xbc, 0x9a, 0xf0, 0xde, 1, 2, 3, 4, 5, 6, 7, 8]);
        g[h + 72..h + 80].copy_from_slice(&2u64.to_le_bytes());
        g[h + 80..h + 84].copy_from_slice(&4u32.to_le_bytes());
        g[h + 84..h + 88].copy_from_slice(&128u32.to_le_bytes());
        let e = 1024;
        g[e] = 0xAF; // any type
        g[e + 16..e + 32].copy_from_slice(&[0x44, 0x33, 0x22, 0x11, 0x66, 0x55, 0x88, 0x77, 9, 10, 11, 12, 13, 14, 15, 16]);
        g[e + 32..e + 40].copy_from_slice(&2048u64.to_le_bytes());
        for (i, c) in "root".encode_utf16().enumerate() {
            g[e + 56 + 2 * i..e + 58 + 2 * i].copy_from_slice(&c.to_le_bytes());
        }
        let t = probe(&mut Cursor::new(g.clone()));
        assert_eq!((tag(&t, "PTTYPE"), tag(&t, "PTUUID")), ("gpt", "12345678-9abc-def0-0102-030405060708"));
        let gpt = table(&mut Cursor::new(g.clone()), &g).unwrap();
        assert_eq!(gpt.parts[0], (2048 * 512, "11223344-5566-7788-090a-0b0c0d0e0f10".to_string(), "root".to_string()));
        assert_eq!(gpt.parts[1].1, "", "an unused slot has no PARTUUID");
    }
}
