//! `cmp`, `comm` and `file`: comparing files and telling what a file is.

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;

use super::awk::errmsg;
use super::open_input;

type Res = Result<i32, String>;

pub fn run(name: &str, args: &[String]) -> Option<Res> {
    Some(match name {
        "cmp" => Ok(cmp(args)),
        "comm" => Ok(comm(args)),
        "file" => Ok(file(args)),
        _ => return None,
    })
}

// --- cmp -----------------------------------------------------------------------------

/// A byte count with an optional suffix: 10, 4k, 1M, 2KiB.
fn size_arg(s: &str) -> Option<u64> {
    let digits = s.len() - s.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let n: u64 = s[..digits].parse().ok()?;
    let mult: u64 = match &s[digits..] {
        "" => 1,
        "k" | "K" | "KiB" => 1 << 10,
        "kB" | "KB" => 1000,
        "M" | "MiB" => 1 << 20,
        "MB" => 1_000_000,
        "G" | "GiB" => 1 << 30,
        "GB" => 1_000_000_000,
        _ => return None,
    };
    n.checked_mul(mult)
}

fn cmp(args: &[String]) -> i32 {
    let (mut silent, mut verbose, mut print_bytes) = (false, false, false);
    let mut limit: Option<u64> = None;
    let mut skips = [0u64; 2];
    let mut files = Vec::new();
    let mut i = 0;
    let bad = |m: String| {
        eprintln!("cmp: {}", m);
        2
    };
    while i < args.len() {
        let a = args[i].as_str();
        let next = |i: &mut usize| -> Option<String> {
            *i += 1;
            args.get(*i).cloned()
        };
        match a {
            "-s" | "--silent" | "--quiet" => silent = true,
            "-l" | "--verbose" => verbose = true,
            "-b" | "--print-bytes" => print_bytes = true,
            "-n" | "--bytes" => match next(&mut i).as_deref().and_then(size_arg) {
                Some(n) => limit = Some(n),
                None => return bad("invalid --bytes value".into()),
            },
            "-i" | "--ignore-initial" => {
                let Some(v) = next(&mut i) else { return bad("-i needs a value".into()) };
                let (a, b) = v.split_once(':').unwrap_or((&v, &v));
                match (size_arg(a), size_arg(b)) {
                    (Some(x), Some(y)) => skips = [x, y],
                    _ => return bad(format!("invalid --ignore-initial value '{}'", v)),
                }
            }
            "--" => {
                files.extend(args[i + 1..].iter().cloned());
                break;
            }
            s if s.starts_with("--bytes=") => match size_arg(&s[8..]) {
                Some(n) => limit = Some(n),
                None => return bad("invalid --bytes value".into()),
            },
            s if s.starts_with('-') && s.len() > 1 && s[1..].chars().all(|c| "slb".contains(c)) => {
                silent |= s.contains('s');
                verbose |= s.contains('l');
                print_bytes |= s.contains('b');
            }
            s if s.starts_with('-') && s.len() > 1 => return bad(format!("invalid option '{}'", s)),
            _ => files.push(a.to_string()),
        }
        i += 1;
    }
    if files.is_empty() || files.len() > 4 {
        return bad("usage: cmp [-l|-s] [-n LIMIT] [-i SKIP] FILE1 [FILE2 [SKIP1 [SKIP2]]]".into());
    }
    if files.len() == 1 {
        files.push("-".into());
    }
    for (k, extra) in files[2..].iter().enumerate() {
        match size_arg(extra) {
            Some(n) => skips[k] = n,
            None => return bad(format!("invalid skip '{}'", extra)),
        }
    }
    if files[0] == files[1] && files[0] != "-" {
        return 0;
    }
    let mut readers = Vec::new();
    for (k, f) in files[..2].iter().enumerate() {
        match open_input(f) {
            Ok(mut r) => {
                if skips[k] > 0 {
                    let _ = io::copy(&mut (&mut r).take(skips[k]), &mut io::sink());
                }
                readers.push(r);
            }
            Err(e) => {
                if !silent {
                    eprintln!("cmp: {}: {}", f, errmsg(&e));
                }
                return 2;
            }
        }
    }
    let (mut a, mut b) = (readers.remove(0), readers.remove(0));
    let mut out = io::stdout().lock();
    let (mut byte, mut line) = (0u64, 1u64);
    let mut differ = false;
    let mut last_nl = false;
    let shown = |c: u8| -> String {
        if c >= 128 {
            format!("M-{}", shown_ascii(c - 128))
        } else {
            shown_ascii(c)
        }
    };
    loop {
        if limit.is_some_and(|l| byte >= l) {
            break;
        }
        let x = next_byte(&mut *a);
        let y = next_byte(&mut *b);
        let first_ended = matches!(x, Ok(None));
        match (x, y) {
            (Err(e), _) | (_, Err(e)) => {
                eprintln!("cmp: {}", errmsg(&e));
                return 2;
            }
            (Ok(None), Ok(None)) => break,
            (Ok(None), Ok(Some(_))) | (Ok(Some(_)), Ok(None)) => {
                let short = if first_ended { &files[0] } else { &files[1] };
                if !silent {
                    let _ = out.flush();
                    if byte == 0 {
                        eprintln!("cmp: EOF on {} which is empty", short);
                    } else if verbose {
                        eprintln!("cmp: EOF on {} after byte {}", short, byte);
                    } else {
                        // A final newline ends the line it is on rather than starting a new one.
                        eprintln!("cmp: EOF on {} after byte {}, line {}", short, byte, line - last_nl as u64);
                    }
                }
                return 1;
            }
            (Ok(Some(p)), Ok(Some(q))) => {
                byte += 1;
                if p != q {
                    differ = true;
                    if silent {
                        return 1;
                    }
                    if verbose {
                        if print_bytes {
                            let _ = writeln!(out, "{} {:3o} {:<4} {:3o} {}", byte, p, shown(p), q, shown(q));
                        } else {
                            let _ = writeln!(out, "{} {:3o} {:3o}", byte, p, q);
                        }
                    } else {
                        if print_bytes {
                            let _ = writeln!(out, "{} {} differ: byte {}, line {} is {:3o} {} {:3o} {}", files[0], files[1], byte, line, p, shown(p), q, shown(q));
                        } else {
                            let _ = writeln!(out, "{} {} differ: byte {}, line {}", files[0], files[1], byte, line);
                        }
                        return 1;
                    }
                }
                last_nl = p == b'\n';
                if last_nl {
                    line += 1;
                }
            }
        }
    }
    differ as i32
}

fn shown_ascii(c: u8) -> String {
    match c {
        0..=31 => format!("^{}", (c + 64) as char),
        127 => "^?".into(),
        _ => (c as char).to_string(),
    }
}

fn next_byte(r: &mut dyn BufRead) -> io::Result<Option<u8>> {
    let buf = r.fill_buf()?;
    let Some(&b) = buf.first() else { return Ok(None) };
    r.consume(1);
    Ok(Some(b))
}

// --- comm ----------------------------------------------------------------------------

fn comm(args: &[String]) -> i32 {
    let mut show = [true; 3];
    let mut delim = "\t".to_string();
    let mut total = false;
    let mut files = Vec::new();
    for a in args {
        if let Some(d) = a.strip_prefix("--output-delimiter=") {
            delim = d.to_string();
        } else if a == "--total" {
            total = true;
        } else if a == "--nocheck-order" || a == "--check-order" {
        } else if a.starts_with('-') && a.len() > 1 && a[1..].chars().all(|c| "123".contains(c)) {
            for c in a[1..].chars() {
                show[(c as u8 - b'1') as usize] = false;
            }
        } else if a.starts_with('-') && a.len() > 1 {
            eprintln!("comm: invalid option '{}'", a);
            return 2;
        } else {
            files.push(a.clone());
        }
    }
    let [f1, f2] = files.as_slice() else {
        eprintln!("usage: comm [-123] FILE1 FILE2");
        return 2;
    };
    let open = |f: &str| match open_input(f) {
        Ok(r) => Some(r),
        Err(e) => {
            eprintln!("comm: {}: {}", f, errmsg(&e));
            None
        }
    };
    let (Some(mut a), Some(mut b)) = (open(f1), open(f2)) else { return 1 };
    let read = |r: &mut dyn BufRead| -> Option<Vec<u8>> {
        let mut l = Vec::new();
        match r.read_until(b'\n', &mut l) {
            Ok(0) | Err(_) => None,
            Ok(_) => {
                if l.last() == Some(&b'\n') {
                    l.pop();
                }
                Some(l)
            }
        }
    };
    // Column N is indented by one delimiter per shown column before it.
    let prefix = |col: usize| -> String { delim.repeat(show[..col].iter().filter(|s| **s).count()) };
    let mut out = io::BufWriter::new(io::stdout().lock());
    let mut counts = [0usize; 3];
    let (mut x, mut y) = (read(&mut *a), read(&mut *b));
    let mut emit = |col: usize, l: &[u8], out: &mut dyn Write| {
        counts[col] += 1;
        if show[col] {
            let _ = out.write_all(prefix(col).as_bytes());
            let _ = out.write_all(l);
            let _ = out.write_all(b"\n");
        }
    };
    loop {
        match (&x, &y) {
            (None, None) => break,
            (Some(l), None) => {
                emit(0, l, &mut out);
                x = read(&mut *a);
            }
            (None, Some(l)) => {
                emit(1, l, &mut out);
                y = read(&mut *b);
            }
            (Some(p), Some(q)) => match p.cmp(q) {
                std::cmp::Ordering::Less => {
                    emit(0, p, &mut out);
                    x = read(&mut *a);
                }
                std::cmp::Ordering::Greater => {
                    emit(1, q, &mut out);
                    y = read(&mut *b);
                }
                std::cmp::Ordering::Equal => {
                    emit(2, p, &mut out);
                    x = read(&mut *a);
                    y = read(&mut *b);
                }
            },
        }
    }
    if total {
        let _ = writeln!(out, "{}{d}{}{d}{}{d}total", counts[0], counts[1], counts[2], d = delim);
    }
    0
}

// --- file ----------------------------------------------------------------------------

fn u16le(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 2).map_or(0, |s| u16::from_le_bytes([s[0], s[1]]) as u64)
}

fn u32le(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 4).map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]) as u64)
}

fn u32be(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 4).map_or(0, |s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]) as u64)
}

/// Read an unsigned field of `size` bytes from an ELF file of either endianness.
fn elf_word(b: &[u8], o: usize, size: usize, big: bool) -> u64 {
    let Some(s) = b.get(o..o + size) else { return 0 };
    let mut v = 0u64;
    for k in 0..size {
        let byte = if big { s[k] } else { s[size - 1 - k] };
        v = (v << 8) | byte as u64;
    }
    v
}

fn elf(path: &Path, head: &[u8]) -> String {
    let is64 = head[4] == 2;
    let big = head[5] == 2;
    // The section headers sit at the end, so read the whole file for anything but a peek.
    let data = fs::read(path).unwrap_or_else(|_| head.to_vec());
    let w = |o: usize, n: usize| elf_word(&data, o, n, big);
    let etype = w(16, 2);
    let machine = match w(18, 2) {
        3 => "Intel 80386",
        8 => "MIPS",
        20 => "PowerPC",
        21 => "64-bit PowerPC",
        22 => "IBM S/390",
        40 => "ARM",
        62 => "x86-64",
        183 => "ARM aarch64",
        243 => "UCB RISC-V",
        258 => "LoongArch",
        _ => "unknown arch",
    };
    let (phoff, shoff, phentsize, phnum, shentsize, shnum) = if is64 {
        (w(32, 8), w(40, 8), w(54, 2), w(56, 2), w(58, 2), w(60, 2))
    } else {
        (w(28, 4), w(32, 4), w(42, 2), w(44, 2), w(46, 2), w(48, 2))
    };
    let mut interp: Option<String> = None;
    let mut dynamic: Option<(u64, u64)> = None;
    for k in 0..phnum {
        let p = (phoff + k * phentsize) as usize;
        let (ptype, off, filesz) = if is64 { (w(p, 4), w(p + 8, 8), w(p + 32, 8)) } else { (w(p, 4), w(p + 4, 4), w(p + 16, 4)) };
        match ptype {
            3 => {
                let s = data.get(off as usize..(off + filesz) as usize).unwrap_or(&[]);
                interp = Some(String::from_utf8_lossy(s).trim_end_matches('\0').to_string());
            }
            2 => dynamic = Some((off, filesz)),
            _ => {}
        }
    }
    // DF_1_PIE in the dynamic section tells a PIE program from a shared library.
    let mut pie = false;
    let mut needs_libs = false;
    if let Some((off, size)) = dynamic {
        let ent = if is64 { 16 } else { 8 };
        let wsz = ent / 2;
        let mut o = off as usize;
        while (o as u64) < off + size {
            let tag = w(o, wsz);
            let val = w(o + wsz, wsz);
            if tag == 0 {
                break;
            }
            if tag == 1 {
                needs_libs = true;
            }
            if tag == 0x6fff_fffb && val & 0x0800_0000 != 0 {
                pie = true;
            }
            o += ent;
        }
    }
    let mut symtab = false;
    let mut debug = false;
    for k in 0..shnum {
        let s = (shoff + k * shentsize) as usize;
        if w(s + 4, 4) == 2 {
            symtab = true;
        }
        let _ = &mut debug;
    }
    if symtab && shnum > 0 {
        // A .debug_info section name in the section string table means debug info.
        debug = data.windows(11).any(|x| x == b".debug_info");
    }
    let kind = match etype {
        1 => "relocatable",
        2 => "executable",
        3 if pie || interp.is_some() && !needs_libs => "pie executable",
        3 if interp.is_some() && pie => "pie executable",
        3 => "shared object",
        4 => "core file",
        _ => "unknown type",
    };
    let mut s = format!(
        "ELF {}-bit {} {}, {}, version 1 (SYSV)",
        if is64 { 64 } else { 32 },
        if big { "MSB" } else { "LSB" },
        kind,
        machine
    );
    if etype == 2 || etype == 3 {
        match (&interp, dynamic.is_some()) {
            (Some(i), _) => s.push_str(&format!(", dynamically linked, interpreter {}", i)),
            (None, true) if pie => s.push_str(", static-pie linked"),
            (None, true) => s.push_str(", dynamically linked"),
            (None, false) => s.push_str(", statically linked"),
        }
    }
    if debug {
        s.push_str(", with debug_info");
    }
    s.push_str(if symtab { ", not stripped" } else { ", stripped" });
    s
}

fn text_kind(b: &[u8]) -> Option<String> {
    let t = std::str::from_utf8(b).ok().or_else(|| {
        // The sample may end in the middle of a UTF-8 character.
        let cut = b.len().saturating_sub(3);
        (0..=3).rev().find_map(|k| std::str::from_utf8(&b[..cut + k.min(b.len() - cut)]).ok())
    })?;
    if t.chars().any(|c| (c < ' ' && !"\t\n\r\x0c\x1b\x08".contains(c)) || c == '\x7f') {
        return None;
    }
    let mut s = if t.is_ascii() { "ASCII text".to_string() } else { "Unicode text, UTF-8 text".to_string() };
    if t.contains("\r\n") {
        s.push_str(", with CRLF line terminators");
    } else if t.contains('\r') && !t.contains('\n') {
        s.push_str(", with CR line terminators");
    }
    if t.split('\n').any(|l| l.len() > 300) {
        s.push_str(", with very long lines");
    }
    if t.contains('\x1b') {
        s.push_str(", with escape sequences");
    }
    Some(s)
}

fn script_name(head: &[u8]) -> Option<String> {
    let line = head.strip_prefix(b"#!")?;
    let line = String::from_utf8_lossy(&line[..line.iter().position(|&c| c == b'\n').unwrap_or(line.len())]).into_owned();
    let mut words = line.split_whitespace();
    let mut interp = words.next()?.rsplit('/').next()?.to_string();
    if interp == "env" {
        interp = words.find(|w| !w.starts_with('-'))?.to_string();
    }
    let base = interp.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    Some(match base {
        "sh" | "dash" | "ash" => "POSIX shell script".into(),
        "bash" => "Bourne-Again shell script".into(),
        "zsh" => "Paul Falstad's zsh script".into(),
        "python" => "Python script".into(),
        "perl" => "Perl script".into(),
        "ruby" => "Ruby script".into(),
        "node" | "nodejs" => "Node.js script".into(),
        "awk" | "gawk" | "mawk" => "awk script".into(),
        "php" => "PHP script".into(),
        _ => format!("a {} script", interp),
    })
}

fn magic(path: &Path, head: &[u8], meta: &fs::Metadata) -> (String, &'static str) {
    let b = head;
    let has = |o: usize, m: &[u8]| b.get(o..o + m.len()) == Some(m);
    if b.is_empty() {
        return ("empty".into(), "inode/x-empty");
    }
    if has(0, b"\x7fELF") && b.len() >= 20 {
        let mime = if u16le(b, 16) == 1 { "application/x-object" } else { "application/x-executable" };
        return (elf(path, head), mime);
    }
    if has(0, b"\x1f\x8b") {
        return ("gzip compressed data".into(), "application/gzip");
    }
    if has(0, b"\xfd7zXZ\0") {
        return ("XZ compressed data".into(), "application/x-xz");
    }
    if has(0, b"BZh") && b.get(3).is_some_and(|c| (b'1'..=b'9').contains(c)) {
        return (format!("bzip2 compressed data, block size = {}00k", b[3] as char), "application/x-bzip2");
    }
    if has(0, b"\x28\xb5\x2f\xfd") {
        return ("Zstandard compressed data".into(), "application/zstd");
    }
    if has(0, b"PK\x03\x04") || has(0, b"PK\x05\x06") {
        return ("Zip archive data".into(), "application/zip");
    }
    if has(257, b"ustar") {
        return ("POSIX tar archive".into(), "application/x-tar");
    }
    if has(0, b"070701") || has(0, b"070702") {
        return ("ASCII cpio archive (SVR4 with no CRC)".into(), "application/x-cpio");
    }
    if has(0, b"\x89PNG\r\n\x1a\n") {
        let depth = b.get(24).copied().unwrap_or(8);
        let color = match b.get(25) {
            Some(0) => "grayscale",
            Some(2) => "RGB",
            Some(3) => "colormap",
            Some(4) => "gray+alpha",
            Some(6) => "RGBA",
            _ => "unknown",
        };
        let interlace = if b.get(28) == Some(&1) { "interlaced" } else { "non-interlaced" };
        return (
            format!("PNG image data, {} x {}, {}-bit/color {}, {}", u32be(b, 16), u32be(b, 20), depth, color, interlace),
            "image/png",
        );
    }
    if has(0, b"\xff\xd8\xff") {
        return ("JPEG image data".into(), "image/jpeg");
    }
    if has(0, b"GIF87a") || has(0, b"GIF89a") {
        let v = String::from_utf8_lossy(&b[3..6]).into_owned();
        return (format!("GIF image data, version {}, {} x {}", v, u16le(b, 6), u16le(b, 8)), "image/gif");
    }
    if has(0, b"RIFF") && has(8, b"WEBP") {
        return ("RIFF (little-endian) data, Web/P image".into(), "image/webp");
    }
    if has(0, b"RIFF") && has(8, b"WAVE") {
        return ("RIFF (little-endian) data, WAVE audio".into(), "audio/x-wav");
    }
    if has(0, b"BM") && b.len() > 26 && u32le(b, 14) >= 12 && u32le(b, 2) == meta.len() {
        return (format!("PC bitmap, {} x {}", u32le(b, 18), u32le(b, 22)), "image/bmp");
    }
    if has(0, b"%PDF-") {
        let v: String = b[5..].iter().take_while(|c| c.is_ascii_digit() || **c == b'.').map(|&c| c as char).collect();
        return (format!("PDF document, version {}", v), "application/pdf");
    }
    if has(0x8001, b"CD001") {
        let label = String::from_utf8_lossy(&b[0x8028..0x8048]).trim().to_string();
        return (format!("ISO 9660 CD-ROM filesystem data '{}'", label), "application/x-iso9660-image");
    }
    if has(0, b"hsqs") {
        return ("Squashfs filesystem, little endian".into(), "application/octet-stream");
    }
    if u16le(b, 1024 + 56) == 0xEF53 && b.len() > 1024 + 136 {
        let sb = &b[1024..];
        let (compat, incompat) = (u32le(sb, 92), u32le(sb, 96));
        // ext4 uses extents or 64-bit/flex_bg; ext3 has a journal; ext2 has neither.
        let kind = if incompat & (0x40 | 0x80 | 0x200) != 0 {
            "ext4"
        } else if compat & 0x4 != 0 {
            "ext3"
        } else {
            "ext2"
        };
        let u = &sb[104..120];
        let uuid = format!(
            "{}-{}-{}-{}-{}",
            hex(&u[0..4]),
            hex(&u[4..6]),
            hex(&u[6..8]),
            hex(&u[8..10]),
            hex(&u[10..16])
        );
        let mut s = format!("Linux rev 1.0 {} filesystem data, UUID={}", kind, uuid);
        let name = String::from_utf8_lossy(&sb[120..136]).trim_end_matches('\0').to_string();
        if !name.is_empty() {
            s.push_str(&format!(", volume name \"{}\"", name));
        }
        if incompat & 0x40 != 0 {
            s.push_str(" (extents)");
        }
        return (s, "application/octet-stream");
    }
    if has(0x202, b"HdrS") {
        return ("Linux kernel x86 boot executable bzImage".into(), "application/octet-stream");
    }
    if has(510, b"\x55\xaa") {
        let label = |o: usize| String::from_utf8_lossy(&b[o..o + 11]).trim().to_string();
        if has(82, b"FAT32") {
            return (format!("DOS/MBR boot sector, FAT (32 bit), label: \"{}\"", label(71)), "application/octet-stream");
        }
        if has(54, b"FAT1") {
            let bits = if has(54, b"FAT12") { "12" } else { "16" };
            return (format!("DOS/MBR boot sector, FAT ({} bit), label: \"{}\"", bits, label(43)), "application/octet-stream");
        }
        if has(3, b"NTFS    ") {
            return ("DOS/MBR boot sector, NTFS".into(), "application/octet-stream");
        }
        if has(3, b"EXFAT   ") {
            return ("DOS/MBR boot sector, exFAT".into(), "application/octet-stream");
        }
        let gpt = has(512, b"EFI PART");
        return (
            if gpt { "DOS/MBR boot sector; GPT partition table".into() } else { "DOS/MBR boot sector".into() },
            "application/octet-stream",
        );
    }
    let exec = meta.mode() & 0o111 != 0;
    if let Some(kind) = text_kind(b) {
        if let Some(script) = script_name(b) {
            return (format!("{}, {} executable", script, kind), "text/x-shellscript");
        }
        let lower = String::from_utf8_lossy(&b[..b.len().min(512)]).to_ascii_lowercase();
        let t = lower.trim_start();
        if t.starts_with("<!doctype html") || t.starts_with("<html") {
            return (format!("HTML document, {}", kind), "text/html");
        }
        if t.starts_with("<?xml") {
            return (format!("XML 1.0 document, {}", kind), "text/xml");
        }
        if (t.starts_with('{') || t.starts_with('[')) && path.extension().is_some_and(|e| e == "json") {
            return ("JSON text data".into(), "application/json");
        }
        return (kind, "text/plain");
    }
    let _ = exec;
    ("data".into(), "application/octet-stream")
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

fn describe(name: &str, follow: bool, mime: bool) -> (String, bool) {
    let path = Path::new(name);
    let meta = if follow { fs::metadata(path) } else { fs::symlink_metadata(path) };
    let meta = match meta {
        Ok(m) => m,
        Err(e) => {
            if follow && fs::symlink_metadata(path).is_ok() {
                let target = fs::read_link(path).map(|t| t.display().to_string()).unwrap_or_default();
                return (format!("broken symbolic link to {}", target), false);
            }
            return (format!("cannot open `{}' ({})", name, errmsg(&e)), false);
        }
    };
    let ft = meta.file_type();
    let special = |desc: String, m: &str| (if mime { m.to_string() } else { desc }, true);
    if ft.is_symlink() {
        let target = fs::read_link(path).map(|t| t.display().to_string()).unwrap_or_default();
        return special(format!("symbolic link to {}", target), "inode/symlink");
    }
    if ft.is_dir() {
        return special("directory".into(), "inode/directory");
    }
    let dev = || {
        let r = meta.rdev();
        (libc::major(r), libc::minor(r))
    };
    if ft.is_char_device() {
        let (a, b) = dev();
        return special(format!("character special ({}/{})", a, b), "inode/chardevice");
    }
    if ft.is_block_device() {
        let (a, b) = dev();
        return special(format!("block special ({}/{})", a, b), "inode/blockdevice");
    }
    if ft.is_fifo() {
        return special("fifo (named pipe)".into(), "inode/fifo");
    }
    if ft.is_socket() {
        return special("socket".into(), "inode/socket");
    }
    let mut head = Vec::new();
    match fs::File::open(path) {
        Ok(f) => {
            if let Err(e) = BufReader::new(f).take(64 * 1024).read_to_end(&mut head) {
                return (format!("cannot read `{}' ({})", name, errmsg(&e)), false);
            }
        }
        Err(e) => return (format!("cannot open `{}' ({})", name, errmsg(&e)), false),
    }
    let (desc, m) = magic(path, &head, &meta);
    (if mime { m.to_string() } else { desc }, true)
}

fn file(args: &[String]) -> i32 {
    let (mut brief, mut follow, mut mime) = (false, false, false);
    let mut names = Vec::new();
    let mut opts_done = false;
    for a in args {
        if opts_done || !a.starts_with('-') || a.len() == 1 {
            names.push(a.clone());
            continue;
        }
        match a.as_str() {
            "--" => opts_done = true,
            "--brief" => brief = true,
            "--dereference" => follow = true,
            "--no-dereference" => follow = false,
            "--mime-type" | "--mime" => mime = true,
            s if s[1..].chars().all(|c| "bLhiz".contains(c)) => {
                for c in s[1..].chars() {
                    match c {
                        'b' => brief = true,
                        'L' => follow = true,
                        'h' => follow = false,
                        'i' => mime = true,
                        _ => {}
                    }
                }
            }
            s => {
                eprintln!("file: invalid option '{}'\nusage: file [-bLhi] FILE...", s);
                return 1;
            }
        }
    }
    if names.is_empty() {
        eprintln!("usage: file [-bLhi] FILE...");
        return 1;
    }
    let width = names.iter().map(|n| n.chars().count()).max().unwrap_or(0) + 1;
    let mut out = io::stdout().lock();
    for n in &names {
        let (desc, _) = describe(n, follow, mime);
        let _ = if brief {
            writeln!(out, "{}", desc)
        } else {
            writeln!(out, "{:<w$} {}", format!("{}:", n), desc, w = width)
        };
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str, data: &[u8]) -> String {
        let p = std::env::temp_dir().join(format!("moorust-cmp-{}-{}", std::process::id(), name));
        fs::write(&p, data).unwrap();
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn cmp_exit_codes() {
        let a = tmp("a", b"hello\nworld\n");
        let b = tmp("b", b"hello\nwurld\n");
        let c = tmp("c", b"hello\n");
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(cmp(&s(&["-s", &a, &a])), 0);
        assert_eq!(cmp(&s(&["-s", &a, &b])), 1);
        assert_eq!(cmp(&s(&["-s", &a, &c])), 1);
        assert_eq!(cmp(&s(&["-s", &a, "/nonexistent"])), 2);
        assert_eq!(cmp(&s(&["-n", "7", &a, &b])), 0);
        for f in [a, b, c] {
            let _ = fs::remove_file(f);
        }
    }

    #[test]
    fn file_magic() {
        let m = fs::metadata("/").unwrap();
        let d = |b: &[u8]| magic(Path::new("x"), b, &m).0;
        assert_eq!(d(b""), "empty");
        assert_eq!(d(b"hello\n"), "ASCII text");
        assert_eq!(d("héllo\n".as_bytes()), "Unicode text, UTF-8 text");
        assert_eq!(d(b"a\r\nb\r\n"), "ASCII text, with CRLF line terminators");
        assert_eq!(d(b"#!/bin/sh\necho\n"), "POSIX shell script, ASCII text executable");
        assert_eq!(d(b"#!/usr/bin/env python3\n"), "Python script, ASCII text executable");
        assert_eq!(d(b"\x1f\x8b\x08\0"), "gzip compressed data");
        assert_eq!(d(b"\xfd7zXZ\0\0"), "XZ compressed data");
        assert_eq!(d(b"BZh91AY"), "bzip2 compressed data, block size = 900k");
        assert_eq!(d(b"PK\x03\x04rest"), "Zip archive data");
        assert_eq!(d(b"%PDF-1.7\n"), "PDF document, version 1.7");
        assert_eq!(d(b"GIF89a\x02\0\x03\0"), "GIF image data, version 89a, 2 x 3");
        assert_eq!(d(b"RIFF\0\0\0\0WEBPVP8 "), "RIFF (little-endian) data, Web/P image");
        assert_eq!(d(b"\xff\xd8\xff\xe0"), "JPEG image data");
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend_from_slice(&[0, 0, 1, 0, 0, 0, 0, 32, 8, 6, 0, 0, 0]);
        assert_eq!(d(&png), "PNG image data, 256 x 32, 8-bit/color RGBA, non-interlaced");
        let mut tar = vec![0u8; 512];
        tar[257..262].copy_from_slice(b"ustar");
        assert_eq!(d(&tar), "POSIX tar archive");
        let mut iso = vec![b' '; 0x8100];
        iso[0x8001..0x8006].copy_from_slice(b"CD001");
        iso[0x8028..0x802f].copy_from_slice(b"MOORUST");
        assert_eq!(d(&iso), "ISO 9660 CD-ROM filesystem data 'MOORUST'");
        let mut ext = vec![0u8; 2048];
        ext[1024 + 56] = 0x53;
        ext[1024 + 57] = 0xEF;
        ext[1024 + 96] = 0x40;
        assert!(d(&ext).starts_with("Linux rev 1.0 ext4 filesystem data"));
        let mut fat = vec![0u8; 512];
        fat[510] = 0x55;
        fat[511] = 0xaa;
        fat[82..87].copy_from_slice(b"FAT32");
        assert!(d(&fat).starts_with("DOS/MBR boot sector, FAT (32 bit)"));
        assert_eq!(d(&[0u8, 1, 2, 3]), "data");
    }

    #[test]
    fn file_on_this_binary() {
        let exe = std::env::current_exe().unwrap();
        let (desc, ok) = describe(&exe.to_string_lossy(), false, false);
        assert!(ok);
        assert!(desc.starts_with("ELF 64-bit LSB"), "{}", desc);
        assert_eq!(describe("/", false, false).0, "directory");
        assert!(describe("/nonexistent", false, false).0.starts_with("cannot open"));
    }
}
