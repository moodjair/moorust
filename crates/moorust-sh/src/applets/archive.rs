//! Archives and differences: `tar`, `gzip`/`gunzip`/`zcat`, `cksum`, `diff`, `patch`.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;

use super::pack::{sniff_reader, Codec};
use super::Opts;

type Res = Result<i32, String>;

pub fn run(name: &str, args: &[String]) -> Option<Res> {
    Some(match name {
        "tar" => tar(args),
        "gzip" => gzip(args, false, false),
        "gunzip" => gzip(args, true, false),
        "zcat" => gzip(args, true, true),
        "cksum" => cksum(args),
        "diff" => diff(args),
        "patch" => patch(args),
        _ => return None,
    })
}

fn input(path: &str) -> io::Result<Box<dyn Read>> {
    Ok(if path == "-" { Box::new(io::stdin()) } else { Box::new(fs::File::open(path)?) })
}

// ───────────── cksum ─────────────

/// The POSIX CRC: the polynomial 0x04C11DB7, then the length, then complemented.
pub fn posix_crc(data: &[u8]) -> u32 {
    fn feed(crc: u32, byte: u8) -> u32 {
        let mut c = crc ^ ((byte as u32) << 24);
        for _ in 0..8 {
            c = if c & 0x8000_0000 != 0 { (c << 1) ^ 0x04C1_1DB7 } else { c << 1 };
        }
        c
    }
    let mut crc = data.iter().fold(0u32, |c, &b| feed(c, b));
    let mut len = data.len() as u64;
    while len > 0 {
        crc = feed(crc, (len & 0xff) as u8);
        len >>= 8;
    }
    !crc
}

fn cksum(args: &[String]) -> Res {
    let paths = if args.is_empty() { vec!["-".to_string()] } else { args.to_vec() };
    let mut rc = 0;
    for p in &paths {
        let mut data = Vec::new();
        match input(p).and_then(|mut r| r.read_to_end(&mut data)) {
            Ok(_) if p == "-" => println!("{} {}", posix_crc(&data), data.len()),
            Ok(_) => println!("{} {} {}", posix_crc(&data), data.len(), p),
            Err(e) => {
                eprintln!("cksum: {}: {}", p, e);
                rc = 1;
            }
        }
    }
    Ok(rc)
}

// ───────────── gzip ─────────────

fn gzip(args: &[String], decompress: bool, to_stdout: bool) -> Res {
    let o = Opts::parse(args, "dcfk123456789qv", "").map_err(|e| format!("gzip: {}", e))?;
    let decompress = decompress || o.has('d');
    let to_stdout = to_stdout || o.has('c');
    let level = "123456789".chars().rev().find(|c| o.has(*c)).and_then(|c| c.to_digit(10)).unwrap_or(6);
    let process = |r: &mut dyn Read, w: &mut dyn Write| -> io::Result<()> {
        if decompress {
            io::copy(&mut MultiGzDecoder::new(r), w)?;
        } else {
            let mut enc = GzEncoder::new(w, Compression::new(level));
            io::copy(r, &mut enc)?;
            enc.finish()?;
        }
        Ok(())
    };
    if o.args.is_empty() {
        let (mut i, mut out) = (io::stdin().lock(), io::stdout().lock());
        return process(&mut i, &mut out).map(|()| 0).map_err(|e| format!("gzip: {}", e));
    }
    let mut rc = 0;
    for p in &o.args {
        let result = (|| -> io::Result<()> {
            let mut src = fs::File::open(p)?;
            if to_stdout {
                return process(&mut src, &mut io::stdout().lock());
            }
            let target = if decompress {
                match p.strip_suffix(".gz") {
                    Some(t) => t.to_string(),
                    None => match p.strip_suffix(".tgz") {
                        Some(t) => format!("{}.tar", t),
                        None => return Err(io::Error::other("unknown suffix: ignored")),
                    },
                }
            } else {
                format!("{}.gz", p)
            };
            let mode = src.metadata()?.permissions().mode() & 0o777;
            // A link counts as being there even when it points nowhere.
            if fs::symlink_metadata(&target).is_ok() {
                if !o.has('f') {
                    return Err(io::Error::other(format!("{} already exists (use -f)", target)));
                }
                fs::remove_file(&target)?;
            }
            // Private until the data is in; `create_new` never writes through a link.
            let mut dst = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&target)?;
            let done = process(&mut src, &mut dst)
                .and_then(|()| dst.flush())
                .and_then(|()| dst.set_permissions(fs::Permissions::from_mode(mode)));
            if let Err(e) = done {
                let _ = fs::remove_file(&target);
                return Err(e);
            }
            if !o.has('k') {
                fs::remove_file(p)?;
            }
            Ok(())
        })();
        if let Err(e) = result {
            eprintln!("gzip: {}: {}", p, e);
            rc = 1;
        }
    }
    Ok(rc)
}

// ───────────── tar ─────────────

struct TarArgs {
    create: bool,
    extract: bool,
    list: bool,
    /// Chosen with -z/-J/-j/--zstd; otherwise by the archive name when creating.
    codec: Option<Codec>,
    verbose: bool,
    /// -p: keep the setuid and setgid bits.
    preserve: bool,
    /// --same-owner: give files the archive's owners (only root can).
    same_owner: bool,
    file: Option<String>,
    dir: Option<String>,
    paths: Vec<String>,
}

fn parse_tar(args: &[String]) -> Result<TarArgs, String> {
    let mut t = TarArgs { create: false, extract: false, list: false, codec: None, verbose: false, preserve: false, same_owner: false, file: None, dir: None, paths: Vec::new() };
    let mut it = args.iter().peekable();
    let mut first = true;
    while let Some(a) = it.next() {
        // The old style `tar xzf a.tgz` has no dash on the first word.
        let letters = if a.starts_with('-') && a.len() > 1 && !a.starts_with("--") {
            Some(&a[1..])
        } else if first && !a.starts_with('-') && a.chars().all(|c| "cxtzvfCjJkpOa".contains(c)) {
            Some(a.as_str())
        } else {
            None
        };
        first = false;
        match (letters, a.as_str()) {
            (Some(l), _) => {
                for c in l.chars() {
                    match c {
                        'c' => t.create = true,
                        'x' => t.extract = true,
                        't' => t.list = true,
                        'z' => t.codec = Some(Codec::Gzip),
                        'J' => t.codec = Some(Codec::Xz),
                        'j' => t.codec = Some(Codec::Bzip2),
                        // Compression follows the archive's name anyway.
                        'a' => {}
                        'v' => t.verbose = true,
                        'p' => t.preserve = true,
                        'k' => {}
                        'f' => t.file = Some(it.next().ok_or("tar: option -f needs a file name")?.clone()),
                        'C' => t.dir = Some(it.next().ok_or("tar: option -C needs a directory")?.clone()),
                        _ => return Err(format!("tar: unknown option -{}", c)),
                    }
                }
            }
            (None, "--create") => t.create = true,
            (None, "--extract" | "--get") => t.extract = true,
            (None, "--list") => t.list = true,
            (None, "--gzip" | "--gunzip") => t.codec = Some(Codec::Gzip),
            (None, "--xz") => t.codec = Some(Codec::Xz),
            (None, "--bzip2") => t.codec = Some(Codec::Bzip2),
            (None, "--zstd") => t.codec = Some(Codec::Zstd),
            (None, "--auto-compress") => {}
            (None, "--preserve-permissions" | "--same-permissions") => t.preserve = true,
            (None, "--no-same-permissions") => t.preserve = false,
            (None, "--same-owner") => t.same_owner = true,
            (None, "--no-same-owner") => t.same_owner = false,
            (None, "--verbose") => t.verbose = true,
            (None, "--file") => t.file = Some(it.next().ok_or("tar: --file needs a name")?.clone()),
            (None, "--directory") => t.dir = Some(it.next().ok_or("tar: --directory needs a name")?.clone()),
            (None, s) if s.starts_with('-') => return Err(format!("tar: unknown option {}", s)),
            (None, s) => t.paths.push(s.to_string()),
        }
    }
    if [t.create, t.extract, t.list].iter().filter(|b| **b).count() != 1 {
        return Err("usage: tar -c|-x|-t [-z|-J|-j|--zstd] [-v] [-f ARCHIVE] [-C DIR] [FILE...]".into());
    }
    Ok(t)
}

fn tar(args: &[String]) -> Res {
    let t = parse_tar(args)?;
    let name = t.file.clone().unwrap_or_else(|| "-".into());
    if t.create {
        let codec = t.codec.unwrap_or_else(|| Codec::by_name(&name));
        if t.paths.is_empty() {
            return Err("tar: refusing to create an empty archive".into());
        }
        // Which file the archive is, so that it is never packed into itself.
        let (sink, own): (Box<dyn Write + Send>, Option<fs::Metadata>) = if name == "-" {
            (Box::new(io::stdout()), fs::metadata("/proc/self/fd/1").ok())
        } else {
            let file = fs::File::create(&name).map_err(|e| format!("tar: {}: {}", name, e))?;
            let meta = file.metadata().map_err(|e| format!("tar: {}: {}", name, e))?;
            (Box::new(io::BufWriter::new(file)), Some(meta))
        };
        let own = own.filter(|m| m.is_file()).map(|m| (m.dev(), m.ino()));
        let sink = codec.writer(sink, if codec == Codec::Bzip2 { 9 } else { 6 }).map_err(|e| format!("tar: {}", e))?;
        let mut b = ::tar::Builder::new(sink);
        b.follow_symlinks(false);
        if let Some(d) = &t.dir {
            std::env::set_current_dir(d).map_err(|e| format!("tar: {}: {}", d, e))?;
        }
        for p in &t.paths {
            // Stored without a leading slash, so extracting never writes to an absolute path.
            let stored = p.trim_start_matches('/');
            let stored = if stored.is_empty() { "." } else { stored };
            fs::symlink_metadata(p).map_err(|e| format!("tar: {}: {}", p, e))?;
            if t.verbose {
                eprintln!("{}", stored);
            }
            add_tree(&mut b, Path::new(p), Path::new(stored), own).map_err(|e| format!("tar: {}: {}", p, e))?;
        }
        let inner = b.into_inner().map_err(|e| format!("tar: {}", e))?;
        inner.done().map_err(|e| format!("tar: {}", e))?;
        return Ok(0);
    }
    // The compression is told by the first bytes, whatever the name or the options say.
    let raw = input(&name).map_err(|e| format!("tar: {}: {}", name, e))?;
    let (codec, raw) = sniff_reader(raw).map_err(|e| format!("tar: {}", e))?;
    let reader = codec.reader(raw).map_err(|e| format!("tar: {}", e))?;
    let mut archive = ::tar::Archive::new(reader);
    if t.list {
        for e in archive.entries().map_err(|e| format!("tar: {}", e))? {
            let e = e.map_err(|e| format!("tar: {}", e))?;
            let path = e.path().map_err(|e| e.to_string())?.display().to_string();
            if t.verbose {
                println!("{:o} {:>10} {}", e.header().mode().unwrap_or(0) & 0o7777, e.header().size().unwrap_or(0), path);
            } else {
                println!("{}", path);
            }
        }
        drain(archive)?;
        return Ok(0);
    }
    let dest = PathBuf::from(t.dir.clone().unwrap_or_else(|| ".".into()));
    fs::create_dir_all(&dest).map_err(|e| format!("tar: {}: {}", dest.display(), e))?;
    archive.set_preserve_permissions(true);
    archive.set_mask(if t.preserve { 0 } else { 0o6000 });
    // SAFETY: plain getter.
    archive.set_preserve_ownerships(t.same_owner && unsafe { libc::geteuid() } == 0);
    let mut rc = 0;
    for e in archive.entries().map_err(|e| format!("tar: {}", e))? {
        let mut e = e.map_err(|e| format!("tar: {}", e))?;
        let path = e.path().map_err(|e| e.to_string())?.display().to_string();
        if !t.paths.is_empty() && !t.paths.iter().any(|p| path == *p || path.starts_with(&format!("{}/", p.trim_end_matches('/')))) {
            continue;
        }
        if t.verbose {
            println!("{}", path);
        }
        // `unpack_in` refuses names that would land outside the destination.
        match e.unpack_in(&dest) {
            Ok(true) => {}
            Ok(false) => {
                eprintln!("tar: {}: refused (it would leave the target directory)", path);
                rc = 1;
            }
            Err(err) => return Err(format!("tar: {}: {}", path, err)),
        }
    }
    drain(archive)?;
    Ok(rc)
}

/// Read to the very end, where the compressed stream has its checksum.
fn drain(archive: ::tar::Archive<Box<dyn Read>>) -> Result<(), String> {
    io::copy(&mut archive.into_inner(), &mut io::sink()).map(drop).map_err(|e| format!("tar: {}", e))
}

/// Add `disk` and everything below it as `stored`; links are not followed.
fn add_tree<W: Write>(tar: &mut ::tar::Builder<W>, disk: &Path, stored: &Path, own: Option<(u64, u64)>) -> io::Result<()> {
    let meta = fs::symlink_metadata(disk)?;
    if own == Some((meta.dev(), meta.ino())) {
        eprintln!("tar: {}: is the archive itself, not added", disk.display());
        return Ok(());
    }
    if !meta.is_dir() {
        return tar.append_path_with_name(disk, stored);
    }
    tar.append_dir(stored, disk)?;
    let mut names = fs::read_dir(disk)?.map(|e| e.map(|e| e.file_name())).collect::<io::Result<Vec<_>>>()?;
    names.sort();
    for n in names {
        add_tree(tar, &disk.join(&n), &stored.join(&n), own)?;
    }
    Ok(())
}

// ───────────── diff ─────────────

#[derive(Debug, PartialEq, Clone, Copy)]
enum Op {
    Same,
    Del,
    Add,
}

/// The shortest edit script between two lists of lines.
fn edit_script(a: &[&str], b: &[&str]) -> Vec<(Op, usize)> {
    let (mut pre, mut post) = (0, 0);
    while pre < a.len() && pre < b.len() && a[pre] == b[pre] {
        pre += 1;
    }
    while post < a.len() - pre && post < b.len() - pre && a[a.len() - 1 - post] == b[b.len() - 1 - post] {
        post += 1;
    }
    let (ma, mb) = (&a[pre..a.len() - post], &b[pre..b.len() - post]);
    let mut script: Vec<(Op, usize)> = (0..pre).map(|i| (Op::Same, i)).collect();
    let (n, m) = (ma.len(), mb.len());
    if n * m > 25_000_000 {
        // Too big for the table: show the middle as replaced.
        script.extend((0..n).map(|i| (Op::Del, pre + i)));
        script.extend((0..m).map(|j| (Op::Add, pre + j)));
    } else {
        let w = m + 1;
        let mut t = vec![0u32; (n + 1) * w];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                t[i * w + j] = if ma[i] == mb[j] { t[(i + 1) * w + j + 1] + 1 } else { t[(i + 1) * w + j].max(t[i * w + j + 1]) };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < n || j < m {
            if i < n && j < m && ma[i] == mb[j] {
                script.push((Op::Same, pre + i));
                i += 1;
                j += 1;
            } else if i < n && (j == m || t[(i + 1) * w + j] >= t[i * w + j + 1]) {
                script.push((Op::Del, pre + i));
                i += 1;
            } else {
                script.push((Op::Add, pre + j));
                j += 1;
            }
        }
    }
    script.extend((0..post).map(|k| (Op::Same, a.len() - post + k)));
    script
}

/// Unified diff text; empty when the inputs are equal.
pub fn unified(old_name: &str, new_name: &str, old: &str, new: &str, context: usize) -> String {
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let script = edit_script(&a, &b);
    if script.iter().all(|s| s.0 == Op::Same) {
        return String::new();
    }
    // Where each script step sits in the old and the new file.
    let (mut ai, mut bi) = (0usize, 0usize);
    let pos: Vec<(usize, usize)> = script
        .iter()
        .map(|s| {
            let p = (ai, bi);
            match s.0 {
                Op::Same => (ai, bi) = (ai + 1, bi + 1),
                Op::Del => ai += 1,
                Op::Add => bi += 1,
            }
            p
        })
        .collect();
    let changes: Vec<usize> = (0..script.len()).filter(|&i| script[i].0 != Op::Same).collect();
    let mut out = format!("--- {}\n+++ {}\n", old_name, new_name);
    let mut k = 0;
    while k < changes.len() {
        let start = changes[k].saturating_sub(context);
        let mut end = changes[k];
        // Changes closer than twice the context share one hunk.
        while k + 1 < changes.len() && changes[k + 1] <= end + 2 * context + 1 {
            k += 1;
            end = changes[k];
        }
        let stop = (end + context + 1).min(script.len());
        let (mut old_len, mut new_len) = (0, 0);
        let mut body = String::new();
        for (op, idx) in &script[start..stop] {
            match op {
                Op::Same => {
                    old_len += 1;
                    new_len += 1;
                    body.push_str(&format!(" {}\n", a[*idx]));
                }
                Op::Del => {
                    old_len += 1;
                    body.push_str(&format!("-{}\n", a[*idx]));
                }
                Op::Add => {
                    new_len += 1;
                    body.push_str(&format!("+{}\n", b[*idx]));
                }
            }
        }
        let range = |from: usize, len: usize| match len {
            0 => format!("{},0", from),
            1 => format!("{}", from + 1),
            _ => format!("{},{}", from + 1, len),
        };
        let (os, ns) = pos[start];
        out.push_str(&format!("@@ -{} +{} @@\n{}", range(os, old_len), range(ns, new_len), body));
        k += 1;
    }
    out
}

fn diff(args: &[String]) -> Res {
    let mut options = Diff { context: 3, brief: false, recursive: false };
    let mut files = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-u" | "--unified" => {}
            "-q" | "--brief" => options.brief = true,
            "-r" | "--recursive" => options.recursive = true,
            "-ru" | "-ur" => options.recursive = true,
            "-rq" | "-qr" => (options.recursive, options.brief) = (true, true),
            "-U" => options.context = it.next().and_then(|v| v.parse().ok()).ok_or("diff: -U needs a number")?,
            s if s.starts_with("-U") => options.context = s[2..].parse().map_err(|_| "diff: -U needs a number")?,
            s if s.starts_with('-') && s != "-" => return Err(format!("diff: unknown option {} (only unified output is available)", s)),
            s => files.push(s.to_string()),
        }
    }
    let [old, new] = files.as_slice() else {
        return Err("usage: diff [-r] [-q] [-U N] FILE1 FILE2".into());
    };
    if std::path::Path::new(old).is_dir() && std::path::Path::new(new).is_dir() {
        return options.directories(old, new);
    }
    options.files(old, new)
}

struct Diff {
    context: usize,
    brief: bool,
    recursive: bool,
}

impl Diff {
    /// Compare two files: 0 when they are the same, 1 when they differ.
    fn files(&self, old: &str, new: &str) -> Res {
        let bytes = |path: &str| {
            let mut data = Vec::new();
            input(path).and_then(|mut r| r.read_to_end(&mut data)).map_err(|e| format!("diff: {}: {}", path, e))?;
            Ok::<_, String>(data)
        };
        let (a, b) = (bytes(old)?, bytes(new)?);
        if a == b {
            return Ok(0);
        }
        let binary = |d: &[u8]| d.contains(&0) || std::str::from_utf8(d).is_err();
        if self.brief {
            println!("Files {} and {} differ", old, new);
        } else if binary(&a) || binary(&b) {
            println!("Binary files {} and {} differ", old, new);
        } else {
            print!("{}", unified(old, new, &String::from_utf8_lossy(&a), &String::from_utf8_lossy(&b), self.context));
        }
        Ok(1)
    }

    /// Compare what two directories hold; below them too with -r. Links to directories
    /// are not followed, so a loop cannot trap the walk.
    fn directories(&self, old: &str, new: &str) -> Res {
        let names = |dir: &str| {
            let mut out = std::collections::BTreeSet::new();
            for entry in std::fs::read_dir(dir).map_err(|e| format!("diff: {}: {}", dir, e))? {
                out.insert(entry.map_err(|e| format!("diff: {}: {}", dir, e))?.file_name().to_string_lossy().into_owned());
            }
            Ok::<_, String>(out)
        };
        let (a, b) = (names(old)?, names(new)?);
        let mut status = 0;
        for name in a.union(&b) {
            if !b.contains(name) || !a.contains(name) {
                println!("Only in {}: {}", if a.contains(name) { old } else { new }, name);
                status = 1;
                continue;
            }
            let (x, y) = (format!("{}/{}", old.trim_end_matches('/'), name), format!("{}/{}", new.trim_end_matches('/'), name));
            let real_dir = |p: &str| std::fs::symlink_metadata(p).map(|m| m.is_dir()).unwrap_or(false);
            let found = match (real_dir(&x), real_dir(&y)) {
                (true, true) if self.recursive => self.directories(&x, &y)?,
                (true, true) => {
                    println!("Common subdirectories: {} and {}", x, y);
                    0
                }
                (false, false) => self.files(&x, &y)?,
                _ => {
                    println!("File {} and {} are of different types", x, y);
                    1
                }
            };
            status = status.max(found);
        }
        Ok(status)
    }
}

// ───────────── patch ─────────────

struct Hunk {
    old_start: usize,
    old: Vec<String>,
    new: Vec<String>,
}

struct FilePatch {
    old_name: String,
    new_name: String,
    hunks: Vec<Hunk>,
}

fn parse_patch(text: &str) -> Result<Vec<FilePatch>, String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut files = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if !(lines[i].starts_with("--- ") && i + 1 < lines.len() && lines[i + 1].starts_with("+++ ")) {
            i += 1;
            continue;
        }
        let name = |l: &str| l[4..].split('\t').next().unwrap_or("").trim().to_string();
        let mut fp = FilePatch { old_name: name(lines[i]), new_name: name(lines[i + 1]), hunks: Vec::new() };
        i += 2;
        while i < lines.len() && lines[i].starts_with("@@ ") {
            let head = lines[i];
            let old_part = head.split_whitespace().nth(1).ok_or("patch: bad hunk header")?;
            let (start, len) = parse_range(old_part.trim_start_matches('-'))?;
            let new_len = parse_range(head.split_whitespace().nth(2).ok_or("patch: bad hunk header")?.trim_start_matches('+'))?.1;
            let mut h = Hunk { old_start: if len == 0 { start + 1 } else { start }, old: Vec::new(), new: Vec::new() };
            i += 1;
            while i < lines.len() && (h.old.len() < len || h.new.len() < new_len) {
                let l = lines[i];
                match l.chars().next() {
                    Some('\\') => {}
                    Some('+') => h.new.push(l[1..].to_string()),
                    Some('-') => h.old.push(l[1..].to_string()),
                    Some(' ') | None => {
                        let s = l.get(1..).unwrap_or("").to_string();
                        h.old.push(s.clone());
                        h.new.push(s);
                    }
                    _ => return Err(format!("patch: unexpected line in a hunk: {}", l)),
                }
                i += 1;
            }
            while i < lines.len() && lines[i].starts_with('\\') {
                i += 1;
            }
            fp.hunks.push(h);
        }
        files.push(fp);
    }
    if files.is_empty() {
        return Err("patch: no unified diff found".into());
    }
    Ok(files)
}

fn parse_range(s: &str) -> Result<(usize, usize), String> {
    let bad = || format!("patch: bad range '{}'", s);
    match s.split_once(',') {
        Some((a, b)) => Ok((a.parse().map_err(|_| bad())?, b.parse().map_err(|_| bad())?)),
        None => Ok((s.parse().map_err(|_| bad())?, 1)),
    }
}

/// Apply the hunks to `lines`, looking near where each says it belongs.
fn apply(lines: &mut Vec<String>, hunks: &[Hunk], reverse: bool) -> Vec<usize> {
    let mut failed = Vec::new();
    let mut shift: isize = 0;
    for (n, h) in hunks.iter().enumerate() {
        let (from, to) = if reverse { (&h.new, &h.old) } else { (&h.old, &h.new) };
        let expect = (h.old_start as isize - 1 + shift).max(0) as usize;
        let fits = |at: usize| at + from.len() <= lines.len() && lines[at..at + from.len()] == from[..];
        let found = (0..=lines.len()).find_map(|d| {
            [expect.checked_sub(d), Some(expect + d)].into_iter().flatten().find(|&at| fits(at))
        });
        match found {
            Some(at) => {
                lines.splice(at..at + from.len(), to.iter().cloned());
                shift = at as isize - (h.old_start as isize - 1) + (to.len() as isize - from.len() as isize);
            }
            None => failed.push(n + 1),
        }
    }
    failed
}

/// A file name taken from a patch, which is not to be trusted: it must stay below `root`,
/// by its spelling and without passing through (or being) a symbolic link.
fn patch_path(root: &Path, name: &str) -> Result<PathBuf, &'static str> {
    let mut path = root.to_path_buf();
    let mut named = false;
    for c in Path::new(name).components() {
        match c {
            Component::CurDir => {}
            Component::Normal(part) => {
                path.push(part);
                named = true;
                if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
                    return Err("it goes through a symbolic link");
                }
            }
            Component::ParentDir => return Err("'..' is not allowed"),
            Component::RootDir | Component::Prefix(_) => return Err("it is an absolute path"),
        }
    }
    if named {
        Ok(path)
    } else {
        Err("it names no file")
    }
}

struct PatchOpts {
    strip: usize,
    reverse: bool,
    dry: bool,
    /// The FILE argument: the user's own choice, so taken as it is.
    file: Option<String>,
}

/// Apply each file's hunks; names from the patch are looked up under `root`.
fn patch_files(root: &Path, files: &[FilePatch], o: &PatchOpts) -> Res {
    let mut status = 0;
    for fp in files {
        let pick = |n: &str| -> String { n.split('/').skip(o.strip).collect::<Vec<_>>().join("/") };
        // Reversed, the patch goes from the "new" side to the "old" one.
        let (before, after) = if o.reverse { (&fp.new_name, &fp.old_name) } else { (&fp.old_name, &fp.new_name) };
        let creating = before == "/dev/null";
        let deleting = after == "/dev/null";
        let name = match &o.file {
            Some(f) => f.clone(),
            None if deleting => pick(before),
            None if creating => pick(after),
            None => pick(&fp.new_name),
        };
        if name.is_empty() {
            return Err(format!("patch: cannot work out the file name from '{}' (try -p1)", fp.new_name));
        }
        if fp.hunks.is_empty() {
            eprintln!("patch: {}: no hunks, skipped", name);
            status = 1;
            continue;
        }
        let path = match &o.file {
            Some(f) => root.join(f),
            None => match patch_path(root, &name) {
                Ok(p) => p,
                Err(why) => {
                    eprintln!("patch: {}: refused ({})", name, why);
                    status = 1;
                    continue;
                }
            },
        };
        if creating && fs::symlink_metadata(&path).is_ok() {
            eprintln!("patch: {}: already exists, not created over", name);
            status = 1;
            continue;
        }
        let original = if creating { String::new() } else { fs::read_to_string(&path).map_err(|e| format!("patch: {}: {}", name, e))? };
        let mut lines: Vec<String> = original.lines().map(String::from).collect();
        let failed = apply(&mut lines, &fp.hunks, o.reverse);
        if failed.is_empty() {
            println!("patching file {}", name);
        } else {
            status = 1;
            for h in &failed {
                eprintln!("patch: Hunk #{} FAILED for {}", h, name);
            }
            continue;
        }
        if deleting && !lines.is_empty() {
            eprintln!("patch: {}: not deleted, it holds more than the patch removes", name);
            status = 1;
        }
        if o.dry {
            continue;
        }
        if deleting && lines.is_empty() {
            fs::remove_file(&path).map_err(|e| format!("patch: {}: {}", name, e))?;
            continue;
        }
        let mut out = lines.join("\n");
        if !lines.is_empty() && (original.ends_with('\n') || original.is_empty()) {
            out.push('\n');
        }
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            fs::create_dir_all(dir).map_err(|e| format!("patch: {}: {}", dir.display(), e))?;
        }
        let written = if creating {
            fs::OpenOptions::new().write(true).create_new(true).open(&path).and_then(|mut f| f.write_all(out.as_bytes()))
        } else {
            fs::write(&path, out)
        };
        written.map_err(|e| format!("patch: {}: {}", name, e))?;
    }
    Ok(status)
}

fn patch(args: &[String]) -> Res {
    // The one long option, taken out before the letters are read.
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let mut rest = args.to_vec();
    let mut dry = false;
    for i in (0..end).rev() {
        if rest[i] == "--dry-run" {
            rest.remove(i);
            dry = true;
        }
    }
    let o = Opts::parse(&rest, "Rpu", "ipN").map_err(|e| format!("patch: {}", e))?;
    let opts = PatchOpts {
        strip: o.value('p').and_then(|v| v.parse().ok()).unwrap_or(0),
        reverse: o.has('R'),
        dry,
        file: o.args.first().cloned(),
    };
    let mut text = String::new();
    let patch_file = o.value('i').unwrap_or("-");
    input(patch_file)
        .and_then(|mut r| r.read_to_string(&mut text))
        .map_err(|e| format!("patch: {}: {}", patch_file, e))?;
    patch_files(Path::new(""), &parse_patch(&text)?, &opts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc() {
        assert_eq!(posix_crc(b"abc"), 1219131554);
        assert_eq!(posix_crc(b""), 4294967295);
    }

    #[test]
    fn diff_and_patch_roundtrip() {
        let old = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl\n";
        let new = "a\nb\nC\nd\ne\nf\ng\nh\ni\nj\nk\nl\nm\n";
        let d = unified("x", "y", old, new, 3);
        assert!(d.contains("-c\n+C\n"), "{}", d);
        assert!(d.contains("+m\n"));
        assert_eq!(unified("x", "y", old, old, 3), "");
        let files = parse_patch(&d).unwrap();
        let mut lines: Vec<String> = old.lines().map(String::from).collect();
        assert!(apply(&mut lines, &files[0].hunks, false).is_empty());
        assert_eq!(lines.join("\n") + "\n", new);
        // And back again.
        assert!(apply(&mut lines, &files[0].hunks, true).is_empty());
        assert_eq!(lines.join("\n") + "\n", old);
    }

    #[test]
    fn patch_finds_moved_hunks() {
        let old = "1\n2\n3\n4\n5\n6\n7\n8\n";
        let new = "1\n2\n3\nX\n5\n6\n7\n8\n";
        let d = unified("a", "b", old, new, 1);
        let shifted: Vec<String> = ["new0", "new1", "new2"].iter().map(|s| s.to_string()).chain(old.lines().map(String::from)).collect();
        let mut lines = shifted;
        let files = parse_patch(&d).unwrap();
        assert!(apply(&mut lines, &files[0].hunks, false).is_empty());
        assert!(lines.contains(&"X".to_string()) && !lines.contains(&"4".to_string()));
        let mut other: Vec<String> = vec!["completely".into(), "different".into()];
        assert_eq!(apply(&mut other, &files[0].hunks, false), vec![1]);
    }

    #[test]
    fn insertion_into_empty_range() {
        let d = unified("a", "b", "", "one\n", 3);
        assert!(d.contains("@@ -0,0 +1 @@"), "{}", d);
    }

    #[test]
    fn gzip_roundtrip_in_memory() {
        let mut enc = GzEncoder::new(Vec::new(), Compression::new(6));
        enc.write_all(b"hello hello hello").unwrap();
        let z = enc.finish().unwrap();
        let mut back = String::new();
        MultiGzDecoder::new(&z[..]).read_to_string(&mut back).unwrap();
        assert_eq!(back, "hello hello hello");
    }

    fn scratch(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("sh-archive-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    fn patched(root: &Path, text: &str, strip: usize, reverse: bool) -> i32 {
        let o = PatchOpts { strip, reverse, dry: false, file: None };
        patch_files(root, &parse_patch(text).unwrap(), &o).unwrap()
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn patch_keeps_names_inside_the_folder() {
        let base = scratch("patch-escape");
        let (root, outside) = (base.join("root"), base.join("outside"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let victim = outside.join("victim");
        fs::write(&victim, "keep\n").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("dir")).unwrap();
        std::os::unix::fs::symlink(&victim, root.join("file")).unwrap();
        std::os::unix::fs::symlink(outside.join("nothing"), root.join("dangling")).unwrap();
        let absolute = victim.to_string_lossy().into_owned();
        for name in [absolute.as_str(), "../outside/victim", "x/../../outside/victim", "dir/victim", "./dir/victim", "file"] {
            let change = format!("--- {0}\n+++ {0}\n@@ -1 +1 @@\n-keep\n+owned\n", name);
            assert_eq!(patched(&root, &change, 0, false), 1, "{}", name);
            let delete = format!("--- {}\n+++ /dev/null\n@@ -1 +0,0 @@\n-keep\n", name);
            assert_eq!(patched(&root, &delete, 0, false), 1, "{}", name);
            assert_eq!(read(&victim), "keep\n", "{}", name);
        }
        for name in ["dir/new", "dangling", "../outside/new", "a//outside/new"] {
            let create = format!("--- /dev/null\n+++ {}\n@@ -0,0 +1 @@\n+owned\n", name);
            assert_eq!(patched(&root, &create, usize::from(name.starts_with("a//")), false), 1, "{}", name);
        }
        assert!(!outside.join("new").exists() && !outside.join("nothing").exists());
        // A FILE argument is the user's own choice and is not checked.
        let o = PatchOpts { strip: 0, reverse: false, dry: false, file: Some(absolute) };
        let files = parse_patch("--- ../x\n+++ ../x\n@@ -1 +1 @@\n-keep\n+chosen\n").unwrap();
        assert_eq!(patch_files(&root, &files, &o).unwrap(), 0);
        assert_eq!(read(&victim), "chosen\n");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn patch_creates_and_deletes_with_care() {
        let root = scratch("patch-files");
        let f = root.join("sub/new.txt");
        let create = "--- /dev/null\n+++ b/sub/new.txt\n@@ -0,0 +1,2 @@\n+one\n+two\n";
        let delete = "--- a/sub/new.txt\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-one\n-two\n";
        let change = "--- a/sub/new.txt\n+++ b/sub/new.txt\n@@ -2 +2 @@\n-two\n+2\n";
        assert_eq!(patched(&root, create, 1, false), 0);
        assert_eq!(read(&f), "one\ntwo\n");
        assert_eq!(patched(&root, change, 1, false), 0);
        assert_eq!(read(&f), "one\n2\n");
        assert_eq!(patched(&root, change, 1, true), 0);
        // Creating over a file that is there is refused.
        assert_eq!(patched(&root, create, 1, false), 1);
        assert_eq!(read(&f), "one\ntwo\n");
        // Without hunks nothing is removed or made.
        assert_eq!(patched(&root, "--- a/sub/new.txt\n+++ /dev/null\n", 1, false), 1);
        assert_eq!(patched(&root, "--- /dev/null\n+++ b/empty\n", 1, false), 1);
        assert!(f.exists() && !root.join("empty").exists());
        // A deletion that would leave lines behind keeps the file.
        fs::write(&f, "one\ntwo\nthree\n").unwrap();
        assert_eq!(patched(&root, delete, 1, false), 1);
        assert_eq!(read(&f), "three\n");
        fs::write(&f, "one\ntwo\n").unwrap();
        assert_eq!(patched(&root, delete, 1, false), 0);
        assert!(!f.exists());
        // Reversed, a deletion creates and a creation deletes.
        assert_eq!(patched(&root, delete, 1, true), 0);
        assert_eq!(read(&f), "one\ntwo\n");
        assert_eq!(patched(&root, create, 1, true), 0);
        assert!(!f.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn gzip_does_not_write_through_links_and_keeps_the_mode() {
        let base = scratch("gzip-link");
        let path = |n: &str| base.join(n).to_string_lossy().into_owned();
        let run = |flags: &[&str], name: &str, unzip: bool| {
            let mut a: Vec<String> = flags.iter().map(|s| s.to_string()).collect();
            a.push(path(name));
            gzip(&a, unzip, false).unwrap()
        };
        let (data, packed, victim) = (base.join("data"), base.join("data.gz"), base.join("victim"));
        fs::write(&data, "secret\n").unwrap();
        fs::set_permissions(&data, fs::Permissions::from_mode(0o640)).unwrap();
        // A link to nowhere at the output name.
        std::os::unix::fs::symlink(&victim, &packed).unwrap();
        assert_eq!(run(&["-k"], "data", false), 1);
        assert!(!victim.exists() && data.exists());
        // With -f the link is replaced, not followed.
        assert_eq!(run(&["-kf"], "data", false), 0);
        assert!(!victim.exists());
        assert!(fs::symlink_metadata(&packed).unwrap().is_file());
        assert_eq!(mode(&packed), 0o640);
        // The same going back, with a link to a file that is there.
        fs::remove_file(&data).unwrap();
        fs::write(&victim, "keep\n").unwrap();
        std::os::unix::fs::symlink(&victim, &data).unwrap();
        assert_eq!(run(&[], "data.gz", true), 1);
        assert_eq!(run(&["-f"], "data.gz", true), 0);
        assert_eq!(read(&victim), "keep\n");
        assert_eq!(read(&data), "secret\n");
        assert_eq!(mode(&data), 0o640);
        assert!(!packed.exists());
        let _ = fs::remove_dir_all(&base);
    }

    fn run_tar(a: &[&str]) -> Res {
        tar(&a.iter().map(|x| x.to_string()).collect::<Vec<_>>())
    }

    fn special(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn tar_extracts_without_setuid_unless_asked() {
        let base = scratch("tar-suid");
        let file = base.join("a.tar");
        let mut b = ::tar::Builder::new(fs::File::create(&file).unwrap());
        for (name, mode) in [("suid", 0o4755), ("sgid", 0o2750)] {
            let mut h = ::tar::Header::new_gnu();
            h.set_size(1);
            h.set_mode(mode);
            // Somebody else: only wanted with --same-owner.
            h.set_uid(12345);
            h.set_gid(12345);
            b.append_data(&mut h, name, &b"x"[..]).unwrap();
        }
        b.into_inner().unwrap();
        let (file, plain, kept) = (file.to_str().unwrap(), base.join("plain"), base.join("kept"));
        assert_eq!(run_tar(&["-xf", file, "-C", plain.to_str().unwrap()]).unwrap(), 0);
        assert_eq!((special(&plain.join("suid")), special(&plain.join("sgid"))), (0o755, 0o750));
        assert_eq!(fs::metadata(plain.join("suid")).unwrap().uid(), fs::metadata(&base).unwrap().uid());
        assert_eq!(run_tar(&["-xpf", file, "-C", kept.to_str().unwrap()]).unwrap(), 0);
        assert_eq!((special(&kept.join("suid")), special(&kept.join("sgid"))), (0o4755, 0o2750));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn tar_reports_a_refused_entry() {
        let base = scratch("tar-refused");
        let file = base.join("a.tar");
        let mut b = ::tar::Builder::new(fs::File::create(&file).unwrap());
        let mut h = ::tar::Header::new_gnu();
        h.as_gnu_mut().unwrap().name[..7].copy_from_slice(b"../evil");
        h.set_size(1);
        h.set_mode(0o644);
        h.set_cksum();
        b.append(&h, &b"x"[..]).unwrap();
        b.into_inner().unwrap();
        let out = base.join("out");
        assert_eq!(run_tar(&["-xf", file.to_str().unwrap(), "-C", out.to_str().unwrap()]).unwrap(), 1);
        assert!(!base.join("evil").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn tar_does_not_pack_itself() {
        let base = scratch("tar-self");
        fs::write(base.join("data"), "x").unwrap();
        let file = base.join("self.tar");
        // Through another name too: it is the file that counts.
        fs::write(&file, "").unwrap();
        fs::hard_link(&file, base.join("alias")).unwrap();
        assert_eq!(run_tar(&["-cf", file.to_str().unwrap(), base.to_str().unwrap()]).unwrap(), 0);
        let mut a = ::tar::Archive::new(fs::File::open(&file).unwrap());
        let names: Vec<String> = a.entries().unwrap().map(|e| e.unwrap().path().unwrap().file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert!(names.contains(&"data".to_string()), "{:?}", names);
        assert!(!names.contains(&"self.tar".to_string()) && !names.contains(&"alias".to_string()), "{:?}", names);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn patch_dry_run_changes_nothing() {
        let base = scratch("patch-dry");
        let (file, change) = (base.join("f"), base.join("c.diff"));
        fs::write(&file, "a\n").unwrap();
        fs::write(&change, "--- f\n+++ f\n@@ -1 +1 @@\n-a\n+b\n").unwrap();
        let args: Vec<String> = ["--dry-run", "-i", change.to_str().unwrap(), file.to_str().unwrap()].iter().map(|s| s.to_string()).collect();
        assert_eq!(patch(&args).unwrap(), 0);
        assert_eq!(read(&file), "a\n");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn tar_options() {
        let a = |s: &[&str]| parse_tar(&s.iter().map(|x| x.to_string()).collect::<Vec<_>>());
        let t = a(&["czf", "x.tgz", "dir"]).unwrap();
        assert!(t.create && t.codec == Some(Codec::Gzip) && t.file.as_deref() == Some("x.tgz") && t.paths == vec!["dir"]);
        let t = a(&["-xf", "x.tar", "-C", "/tmp"]).unwrap();
        assert!(t.extract && t.dir.as_deref() == Some("/tmp"));
        assert!(a(&["-cx", "f"]).is_err());
        assert_eq!(a(&["cJf", "x.txz", "d"]).unwrap().codec, Some(Codec::Xz));
        assert_eq!(a(&["-cjf", "x.tbz2", "d"]).unwrap().codec, Some(Codec::Bzip2));
        assert_eq!(a(&["-c", "--zstd", "-f", "x", "d"]).unwrap().codec, Some(Codec::Zstd));
        assert_eq!(a(&["-caf", "x.tar.xz", "d"]).unwrap().codec, None);
    }
}
