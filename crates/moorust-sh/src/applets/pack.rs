//! More archive formats: `zip`/`unzip`, and `xz`, `bzip2` and `zstd` with their `un*` and `*cat`
//! forms. [`Codec`] is also what `tar` uses to pick a compressor, by magic bytes when reading.
//!
//! Everything is pure Rust: deflate is miniz_oxide (through flate2), xz is lzma-rust2, bzip2 is
//! libbz2-rs-sys and zstd is ruzstd (whose encoder only has its fastest level).

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, IsTerminal, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

use flate2::read::MultiGzDecoder;
use flate2::write::{DeflateEncoder, GzEncoder};
use zip::read::ZipFile;
use zip::write::FullFileOptions;
use zip::{CompressionMethod, ExtraField, ZipArchive, ZipWriter};

use crate::regex::glob_match;

type Res = Result<i32, String>;

pub fn run(name: &str, args: &[String]) -> Option<Res> {
    Some(match name {
        "zip" => zip(args),
        "unzip" => unzip(args),
        "xz" | "unxz" | "xzcat" | "bzip2" | "bunzip2" | "bzcat" | "zstd" | "unzstd" | "zstdcat" => squeeze(name, args),
        _ => return None,
    })
}

// ───────────── codecs ─────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Codec {
    Plain,
    Gzip,
    Xz,
    Bzip2,
    Zstd,
}

impl Codec {
    /// Recognise compressed data by its first bytes.
    pub fn sniff(head: &[u8]) -> Codec {
        if head.starts_with(&[0x1f, 0x8b]) {
            Codec::Gzip
        } else if head.starts_with(b"\xfd7zXZ\0") {
            Codec::Xz
        } else if head.len() >= 4 && head.starts_with(b"BZh") && (b'1'..=b'9').contains(&head[3]) {
            Codec::Bzip2
        } else if head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
            Codec::Zstd
        } else {
            Codec::Plain
        }
    }

    /// Guess from a file name: `x.tar.xz`, `x.tbz2`, `x.tgz`...
    pub fn by_name(name: &str) -> Codec {
        let lower = name.to_ascii_lowercase();
        [Codec::Gzip, Codec::Xz, Codec::Bzip2, Codec::Zstd]
            .into_iter()
            .find(|c| c.suffixes().iter().any(|(s, _)| lower.ends_with(s)))
            .unwrap_or(Codec::Plain)
    }

    /// Compressed suffixes and what each becomes when decompressed; the first is the one added.
    fn suffixes(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Codec::Plain => &[],
            Codec::Gzip => &[(".gz", ""), (".tgz", ".tar"), (".taz", ".tar")],
            Codec::Xz => &[(".xz", ""), (".txz", ".tar")],
            Codec::Bzip2 => &[(".bz2", ""), (".bz", ""), (".tbz2", ".tar"), (".tbz", ".tar"), (".tb2", ".tar")],
            Codec::Zstd => &[(".zst", ""), (".tzst", ".tar")],
        }
    }

    pub fn reader(self, r: Box<dyn BufRead>) -> io::Result<Box<dyn Read>> {
        Ok(match self {
            Codec::Plain => Box::new(r),
            Codec::Gzip => Box::new(MultiGzDecoder::new(r)),
            Codec::Xz => Box::new(lzma_rust2::XzReader::new(r, true)),
            Codec::Bzip2 => Box::new(bzip2::read::MultiBzDecoder::new(r)),
            Codec::Zstd => Box::new(ZstdFrames::new(r)?),
        })
    }

    /// A compressor writing to `w`; `level` is 0..=9 (zstd only has its fastest level).
    pub fn writer(self, w: Box<dyn Write + Send>, level: u32) -> io::Result<Box<dyn Finish>> {
        let level = level.min(9);
        Ok(match self {
            Codec::Plain => Box::new(Plain(w)),
            Codec::Gzip => Box::new(GzEncoder::new(w, flate2::Compression::new(level))),
            Codec::Xz => Box::new(lzma_rust2::XzWriter::new(w, lzma_rust2::XzOptions::with_preset(level))?),
            Codec::Bzip2 => Box::new(bzip2::write::BzEncoder::new(w, bzip2::Compression::new(level.max(1)))),
            Codec::Zstd => Box::new(ZstdWriter::new(w)?),
        })
    }
}

/// Read the first bytes to tell how `r` is compressed, without losing them.
pub fn sniff_reader(mut r: Box<dyn Read>) -> io::Result<(Codec, Box<dyn BufRead>)> {
    let mut head = Vec::with_capacity(6);
    r.by_ref().take(6).read_to_end(&mut head)?;
    Ok((Codec::sniff(&head), Box::new(BufReader::new(io::Cursor::new(head).chain(r)))))
}

/// A compressor that must be told where the data ends.
pub trait Finish: Write {
    fn done(self: Box<Self>) -> io::Result<()>;
}

struct Plain(Box<dyn Write + Send>);

impl Write for Plain {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Finish for Plain {
    fn done(mut self: Box<Self>) -> io::Result<()> {
        self.0.flush()
    }
}

impl<W: Write> Finish for GzEncoder<W> {
    fn done(self: Box<Self>) -> io::Result<()> {
        (*self).finish()?.flush()
    }
}

impl<W: Write> Finish for lzma_rust2::XzWriter<W> {
    fn done(self: Box<Self>) -> io::Result<()> {
        (*self).finish()?.flush()
    }
}

impl<W: Write> Finish for bzip2::write::BzEncoder<W> {
    fn done(self: Box<Self>) -> io::Result<()> {
        (*self).finish()?.flush()
    }
}

/// ruzstd's encoder pulls from a reader, so it runs on a thread fed through a pipe.
struct ZstdWriter {
    pipe: Option<io::PipeWriter>,
    worker: Option<thread::JoinHandle<io::Result<()>>>,
}

/// The encoder unwraps I/O results; keep the first write error instead and report it at the end.
struct KeepError {
    inner: Box<dyn Write + Send>,
    err: Option<io::Error>,
}

impl Write for KeepError {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.err.is_none() {
            if let Err(e) = self.inner.write_all(buf) {
                self.err = Some(e);
            }
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct PipeSource(io::PipeReader);

impl Read for PipeSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.0.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Ok(0),
                r => return r,
            }
        }
    }
}

impl ZstdWriter {
    fn new(sink: Box<dyn Write + Send>) -> io::Result<ZstdWriter> {
        let (r, w) = io::pipe()?;
        let worker = thread::spawn(move || {
            let mut out = KeepError { inner: sink, err: None };
            ruzstd::encoding::compress(PipeSource(r), &mut out, ruzstd::encoding::CompressionLevel::Fastest);
            match out.err {
                Some(e) => Err(e),
                None => out.inner.flush(),
            }
        });
        Ok(ZstdWriter { pipe: Some(w), worker: Some(worker) })
    }
}

impl Write for ZstdWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.pipe.as_mut().ok_or_else(|| io::Error::other("closed"))?.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Finish for ZstdWriter {
    fn done(mut self: Box<Self>) -> io::Result<()> {
        drop(self.pipe.take());
        match self.worker.take().map(|w| w.join()) {
            Some(Ok(r)) => r,
            _ => Err(io::Error::other("the zstd compressor failed")),
        }
    }
}

/// Every zstd frame in the input, one after the other (like `zstd -d` does).
struct ZstdFrames {
    dec: Option<ruzstd::decoding::StreamingDecoder<Box<dyn BufRead>, ruzstd::decoding::FrameDecoder>>,
}

impl ZstdFrames {
    fn new(r: Box<dyn BufRead>) -> io::Result<ZstdFrames> {
        let dec = ruzstd::decoding::StreamingDecoder::new(r).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        Ok(ZstdFrames { dec: Some(dec) })
    }
}

impl Read for ZstdFrames {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let Some(dec) = self.dec.as_mut() else { return Ok(0) };
            let n = dec.read(buf)?;
            if n > 0 || buf.is_empty() {
                return Ok(n);
            }
            let Some((mut src, frame)) = self.dec.take().map(|d| d.into_parts()) else { return Ok(0) };
            // The frame is over and all of it is out: its content checksum, if it has one.
            if frame.get_checksum_from_data().is_some_and(|sum| frame.get_calculated_checksum() != Some(sum)) {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "zstd: content checksum does not match"));
            }
            if src.fill_buf()?.is_empty() {
                return Ok(0);
            }
            *self = ZstdFrames::new(src)?;
        }
    }
}

// ───────────── xz, bzip2, zstd ─────────────

struct Squeeze {
    decompress: bool,
    stdout: bool,
    keep: bool,
    force: bool,
    test: bool,
    verbose: bool,
    level: u32,
    files: Vec<String>,
}

fn parse_squeeze(prog: &str, name: &str, args: &[String]) -> Result<Squeeze, String> {
    let mut s = Squeeze {
        decompress: matches!(name, "unxz" | "bunzip2" | "unzstd") || name.ends_with("cat"),
        stdout: name.ends_with("cat"),
        keep: false,
        force: false,
        test: false,
        verbose: false,
        level: match prog {
            "xz" => 6,
            "bzip2" => 9,
            _ => 3,
        },
        files: Vec::new(),
    };
    // zstd keeps its input unless told `--rm`.
    let mut remove = prog != "zstd";
    let mut it = args.iter();
    let mut only_files = false;
    while let Some(a) = it.next() {
        if only_files || a == "-" || !a.starts_with('-') {
            s.files.push(a.clone());
            continue;
        }
        if let Some(long) = a.strip_prefix("--") {
            match long.split_once('=').map_or(long, |kv| kv.0) {
                "" => only_files = true,
                "decompress" | "uncompress" => s.decompress = true,
                "compress" => s.decompress = false,
                "stdout" | "to-stdout" => s.stdout = true,
                "keep" => s.keep = true,
                "force" => s.force = true,
                "test" => s.test = true,
                "verbose" => s.verbose = true,
                "quiet" | "silent" | "no-progress" => {}
                "best" => s.level = 9,
                "fast" => s.level = 1,
                "rm" => remove = true,
                // Accepted for scripts' sake; they change nothing here.
                "threads" | "memlimit" | "memory" | "extreme" | "small" | "ultra" | "long" | "format" | "check" => {}
                _ => return Err(format!("{}: unrecognized option '{}'", prog, a)),
            }
            continue;
        }
        let body = &a[1..];
        let mut digits: Option<u32> = None;
        for (i, c) in body.char_indices() {
            match c {
                'd' => s.decompress = true,
                'z' => s.decompress = false,
                'c' => s.stdout = true,
                'k' => s.keep = true,
                'f' => s.force = true,
                't' => s.test = true,
                'v' => s.verbose = true,
                'q' | 'e' | 's' => {}
                '0'..='9' => {
                    let d = c.to_digit(10).unwrap_or(0);
                    let v = digits.map_or(d, |p| p * 10 + d);
                    digits = Some(v);
                    s.level = v;
                    continue;
                }
                'T' | 'M' | 'F' | 'C' => {
                    if body[i + 1..].is_empty() {
                        it.next().ok_or_else(|| format!("{}: option requires an argument -- '{}'", prog, c))?;
                    }
                    break;
                }
                _ => return Err(format!("{}: invalid option -- '{}'", prog, c)),
            }
            digits = None;
        }
    }
    if s.keep {
        remove = false;
    }
    s.keep = !remove;
    Ok(s)
}

/// Compress or decompress `src` into `dst`.
fn pump(codec: Codec, s: &Squeeze, src: Box<dyn Read>, dst: Box<dyn Write + Send>) -> io::Result<()> {
    if s.decompress || s.test {
        let mut r = codec.reader(Box::new(BufReader::new(src)))?;
        let mut dst = dst;
        io::copy(&mut r, &mut dst)?;
        dst.flush()
    } else {
        let mut src = src;
        let mut w = codec.writer(dst, s.level)?;
        io::copy(&mut src, &mut w)?;
        w.done()
    }
}

fn squeeze(name: &str, args: &[String]) -> Res {
    let (prog, codec) = match name {
        "xz" | "unxz" | "xzcat" => ("xz", Codec::Xz),
        "bzip2" | "bunzip2" | "bzcat" => ("bzip2", Codec::Bzip2),
        _ => ("zstd", Codec::Zstd),
    };
    let s = parse_squeeze(prog, name, args)?;
    let stdout = || -> Box<dyn Write + Send> { Box::new(BufWriter::new(io::stdout())) };
    let sink = || -> Box<dyn Write + Send> { Box::new(io::sink()) };
    let files = if s.files.is_empty() { vec!["-".to_string()] } else { s.files.clone() };
    let mut rc = 0;
    for p in &files {
        let result = (|| -> Result<(), String> {
            if p == "-" {
                if s.decompress && io::stdin().is_terminal() && !s.force {
                    return Err("compressed data cannot be read from a terminal".into());
                }
                if !s.decompress && !s.test && io::stdout().is_terminal() && !s.force {
                    return Err("compressed data cannot be written to a terminal (use -f to force)".into());
                }
                let out = if s.test { sink() } else { stdout() };
                return pump(codec, &s, Box::new(io::stdin()), out).map_err(|e| e.to_string());
            }
            let meta = fs::symlink_metadata(p).map_err(|e| e.to_string())?;
            if meta.is_dir() {
                return Err("is a directory, skipping".into());
            }
            if meta.file_type().is_symlink() && !(s.force || s.stdout || s.test) {
                return Err("is a symbolic link, skipping".into());
            }
            let src = || -> Result<Box<dyn Read>, String> { Ok(Box::new(File::open(p).map_err(|e| e.to_string())?)) };
            if s.test || s.stdout {
                if !s.decompress && !s.test && io::stdout().is_terminal() && !s.force {
                    return Err("compressed data cannot be written to a terminal (use -f to force)".into());
                }
                let out = if s.test { sink() } else { stdout() };
                return pump(codec, &s, src()?, out).map_err(|e| e.to_string());
            }
            let lower = p.to_ascii_lowercase();
            let known = codec.suffixes().iter().find(|(c, _)| lower.ends_with(c) && lower.len() > c.len());
            let target = if s.decompress {
                match known {
                    Some((c, plain)) => format!("{}{}", &p[..p.len() - c.len()], plain),
                    None if prog == "bzip2" => format!("{}.out", p),
                    None => return Err("unknown suffix, skipping".into()),
                }
            } else {
                if let Some((c, _)) = known {
                    if !s.force {
                        return Err(format!("already has '{}' suffix, skipping", c));
                    }
                }
                format!("{}{}", p, codec.suffixes()[0].0)
            };
            if fs::symlink_metadata(&target).is_ok() {
                if !s.force {
                    return Err(format!("{}: file exists (use -f to overwrite)", target));
                }
                fs::remove_file(&target).map_err(|e| format!("{}: {}", target, e))?;
            }
            let out = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&target).map_err(|e| format!("{}: {}", target, e))?;
            let keep = out.try_clone().map_err(|e| e.to_string())?;
            if let Err(e) = pump(codec, &s, src()?, Box::new(BufWriter::new(out))) {
                let _ = fs::remove_file(&target);
                return Err(e.to_string());
            }
            // The result has the permissions and time of the original (a link's target), but
            // not its setuid or setgid bit: this is a new file, perhaps with another owner.
            let mode = fs::metadata(p).map_or(0o600, |m| m.mode() & 0o777);
            let _ = keep.set_permissions(fs::Permissions::from_mode(mode));
            if let Ok(t) = meta.modified() {
                let _ = keep.set_modified(t);
            }
            if s.verbose {
                eprintln!("{}: {} -> {}", prog, p, target);
            }
            if !s.keep {
                fs::remove_file(p).map_err(|e| e.to_string())?;
            }
            Ok(())
        })();
        if let Err(e) = result {
            eprintln!("{}: {}: {}", prog, p, e);
            rc = 1;
        }
    }
    Ok(rc)
}

// ───────────── time ─────────────

/// Local date and time parts: year, month, day, hour, minute, second.
fn local_parts(secs: i64) -> Option<[u32; 6]> {
    let text = super::fmt_time(secs, "%Y %m %d %H %M %S");
    let v: Vec<u32> = text.split(' ').filter_map(|x| x.parse().ok()).collect();
    v.try_into().ok()
}

/// Zip keeps local time in the MS-DOS format.
fn dos_time(secs: i64) -> Option<zip::DateTime> {
    let [y, mo, d, h, mi, s] = local_parts(secs)?;
    zip::DateTime::from_date_and_time(y as u16, mo as u8, d as u8, h as u8, mi as u8, s as u8).ok()
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The local zone's offset from UTC at `secs`, in seconds.
fn utc_offset(secs: i64) -> i64 {
    let z = super::fmt_time(secs, "%z");
    let (sign, digits) = match z.strip_prefix('-') {
        Some(d) => (-1, d),
        None => (1, z.trim_start_matches('+')),
    };
    let n: i64 = digits.parse().unwrap_or(0);
    sign * ((n / 100) * 3600 + (n % 100) * 60)
}

fn from_dos(t: zip::DateTime) -> i64 {
    let naive = days_from_civil(t.year() as i64, t.month() as i64, t.day() as i64) * 86_400
        + t.hour() as i64 * 3600
        + t.minute() as i64 * 60
        + t.second() as i64;
    naive - utc_offset(naive)
}

/// When an entry was last changed: the Unix time field if there is one, else its MS-DOS time.
fn entry_mtime<R: Read>(f: &ZipFile<'_, R>) -> Option<i64> {
    f.extra_data_fields()
        .find_map(|e| match e {
            ExtraField::ExtendedTimestamp(t) => t.mod_time(),
            _ => None,
        })
        .map(i64::from)
        .or_else(|| f.last_modified().map(from_dos))
}

/// The entry's name; raw UTF-8 is preferred to the old IBM code page when it is valid.
fn entry_name<R: Read>(f: &ZipFile<'_, R>) -> String {
    match std::str::from_utf8(f.name_raw()) {
        Ok(s) if !f.name_raw().is_ascii() && !f.name().is_ok_and(|n| n.contains(|c: char| !c.is_ascii()) && n != s) => s.to_string(),
        _ => f.name().map(|n| n.into_owned()).unwrap_or_else(|_| String::from_utf8_lossy(f.name_raw()).into_owned()),
    }
}

// ───────────── zip ─────────────

#[derive(Default)]
struct ZipOpts {
    recurse: bool,
    quiet: bool,
    junk: bool,
    no_dirs: bool,
    links: bool,
    from_stdin: bool,
    level: u32,
    excludes: Vec<String>,
    archive: Option<String>,
    files: Vec<String>,
}

fn parse_zip(args: &[String]) -> Result<ZipOpts, String> {
    let mut o = ZipOpts { level: 6, ..Default::default() };
    let mut excluding = false;
    for a in args {
        if let Some(body) = a.strip_prefix('-').filter(|b| !b.is_empty()) {
            excluding = false;
            if let Some(long) = body.strip_prefix('-') {
                match long {
                    "recurse-paths" => o.recurse = true,
                    "quiet" => o.quiet = true,
                    "junk-paths" => o.junk = true,
                    "no-dir-entries" => o.no_dirs = true,
                    "symlinks" => o.links = true,
                    "exclude" => excluding = true,
                    _ => return Err(format!("zip error: invalid option ({})", a)),
                }
                continue;
            }
            for c in body.chars() {
                match c {
                    'r' | 'R' => o.recurse = true,
                    'q' => o.quiet = true,
                    'j' => o.junk = true,
                    'D' => o.no_dirs = true,
                    'y' => o.links = true,
                    'x' => excluding = true,
                    '@' => o.from_stdin = true,
                    '0'..='9' => o.level = c.to_digit(10).unwrap_or(6),
                    _ => return Err(format!("zip error: invalid option (-{})", c)),
                }
            }
        } else if excluding {
            o.excludes.push(a.clone());
        } else if o.archive.is_none() {
            o.archive = Some(a.clone());
        } else {
            o.files.push(a.clone());
        }
    }
    Ok(o)
}

#[derive(Debug, PartialEq)]
enum What {
    Dir,
    File(u64),
    Link(String),
}

struct Item {
    disk: PathBuf,
    name: String,
    what: What,
    mode: u32,
    mtime: i64,
}

/// The name stored for a path: relative, without `.` and `..` parts.
fn stored_name(path: &str, junk: bool) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for c in path.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            c => parts.push(c),
        }
    }
    if junk {
        return parts.last().map(|s| s.to_string()).unwrap_or_default();
    }
    parts.join("/")
}

fn excluded(o: &ZipOpts, name: &str) -> bool {
    let bare = name.trim_end_matches('/');
    o.excludes.iter().any(|p| glob_match(p, name) || glob_match(p, bare))
}

/// Gather what `path` adds to the archive; `skip` is the archive itself.
fn collect(o: &ZipOpts, path: &Path, skip: Option<(u64, u64)>, seen: &mut HashSet<String>, out: &mut Vec<Item>) -> Result<(), String> {
    let shown = path.display().to_string();
    let lmeta = fs::symlink_metadata(path).map_err(|_| format!("name not matched: {}", shown))?;
    let is_link = lmeta.file_type().is_symlink();
    let meta = if is_link && !o.links { fs::metadata(path).map_err(|e| format!("could not open for reading: {}: {}", shown, e))? } else { lmeta };
    if skip == Some((meta.dev(), meta.ino())) {
        return Ok(());
    }
    let mut name = stored_name(&path.to_string_lossy(), o.junk);
    let what = if is_link && o.links {
        What::Link(fs::read_link(path).map_err(|e| format!("{}: {}", shown, e))?.to_string_lossy().into_owned())
    } else if meta.is_dir() {
        What::Dir
    } else if meta.is_file() {
        What::File(meta.len())
    } else {
        return Err(format!("{}: not a regular file, skipped", shown));
    };
    let dir = what == What::Dir;
    if dir {
        name.push('/');
    }
    let add = !name.is_empty() && name != "/" && !(dir && (o.no_dirs || o.junk)) && !excluded(o, &name);
    if add && seen.insert(name.clone()) {
        out.push(Item { disk: path.to_path_buf(), name, what, mode: meta.mode(), mtime: meta.mtime() });
    }
    // A linked folder is not walked into, so that a loop cannot run forever.
    if dir && o.recurse && !is_link {
        let mut children: Vec<PathBuf> = fs::read_dir(path).map_err(|e| format!("{}: {}", shown, e))?.filter_map(|e| e.ok().map(|e| e.path())).collect();
        children.sort();
        for c in children {
            if let Err(e) = collect(o, &c, skip, seen, out) {
                eprintln!("zip warning: {}", e);
            }
        }
    }
    Ok(())
}

fn ze<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

fn add_item<W: Write + io::Seek>(w: &mut ZipWriter<W>, o: &ZipOpts, it: &Item) -> Result<(), String> {
    let mtime = it.mtime.clamp(0, u32::MAX as i64) as u32;
    let mut opts = FullFileOptions::default().unix_permissions(it.mode & 0o7777).with_extended_timestamp(Some(mtime), None, None).map_err(ze)?;
    if let Some(t) = dos_time(it.mtime) {
        opts = opts.last_modified_time(t);
    }
    match &it.what {
        What::Dir => w.add_directory(it.name.as_str(), opts).map_err(ze),
        What::Link(target) => w.add_symlink(it.name.as_str(), target, opts).map_err(ze),
        What::File(size) => {
            let mut f = File::open(&it.disk).map_err(|e| format!("{}: {}", it.disk.display(), e))?;
            let mut method = if o.level == 0 || *size == 0 { CompressionMethod::Stored } else { CompressionMethod::Deflated };
            // Small files are tried first, and kept as they are when deflating does not help.
            let mut small = None;
            if method == CompressionMethod::Deflated && *size <= 1 << 20 {
                let mut data = Vec::new();
                f.read_to_end(&mut data).map_err(ze)?;
                let mut enc = DeflateEncoder::new(Vec::new(), flate2::Compression::new(o.level));
                enc.write_all(&data).map_err(ze)?;
                if enc.finish().map_err(ze)?.len() >= data.len() {
                    method = CompressionMethod::Stored;
                }
                small = Some(data);
            }
            let mut opts = opts.compression_method(method).large_file(*size >= 0xffff_ffff);
            if method == CompressionMethod::Deflated {
                opts = opts.compression_level(Some(o.level as i64));
            }
            w.start_file(it.name.as_str(), opts).map_err(ze)?;
            match small {
                Some(d) => w.write_all(&d).map_err(ze),
                None => io::copy(&mut f, w).map(drop).map_err(|e| format!("{}: {}", it.disk.display(), e)),
            }
        }
    }
}

/// A new private file next to the archive. The name can be guessed, so whatever is already
/// there (a planted link, say) is left alone and another name is taken.
fn temp_beside(archive: &Path) -> io::Result<(File, PathBuf)> {
    let dir = archive.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let base = archive.file_name().unwrap_or_default().to_string_lossy();
    let pid = std::process::id();
    for n in 0..1000 {
        let tmp = dir.join(if n == 0 { format!(".zi{}-{}", pid, base) } else { format!(".zi{}.{}-{}", pid, n, base) });
        match fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp) {
            Ok(f) => return Ok((f, tmp)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("no free name for a temporary file"))
}

/// The mode an ordinary new file gets. Read from /proc, as `umask()` can only be asked by
/// changing it.
fn new_file_mode() -> u32 {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let umask = status.lines().find_map(|l| l.strip_prefix("Umask:")).and_then(|v| u32::from_str_radix(v.trim(), 8).ok());
    0o666 & !umask.unwrap_or(0o022)
}

/// Write the new archive to `out`: what `old` had that is not replaced, then `items`.
/// Returns the names that replaced old entries.
fn write_zip(o: &ZipOpts, items: &[Item], old: Option<&mut ZipArchive<BufReader<File>>>, out: File) -> Result<HashSet<String>, String> {
    let mut w = ZipWriter::new(BufWriter::new(out));
    let names: HashSet<&str> = items.iter().map(|i| i.name.as_str()).collect();
    let mut replaced = HashSet::new();
    if let Some(old) = old {
        for i in 0..old.len() {
            let f = old.by_index_raw(i).map_err(ze)?;
            let n = f.name().map_err(ze)?.into_owned();
            if names.contains(n.as_str()) {
                replaced.insert(n);
                continue;
            }
            w.raw_copy_file(f).map_err(ze)?;
        }
    }
    for it in items {
        add_item(&mut w, o, it)?;
    }
    w.finish().map_err(ze)?.flush().map_err(ze)?;
    Ok(replaced)
}

fn percent(size: u64, packed: u64) -> i64 {
    if size == 0 {
        return 0;
    }
    ((size as f64 - packed as f64) * 100.0 / size as f64).round() as i64
}

fn zip(args: &[String]) -> Res {
    let o = parse_zip(args)?;
    let Some(mut archive) = o.archive.clone() else {
        return Err("usage: zip [-r] [-q] [-0..-9] [-j] [-D] [-y] ARCHIVE FILE... [-x PATTERN...]".into());
    };
    if archive == "-" {
        return Err("zip error: writing to standard output is not supported".into());
    }
    if !Path::new(&archive).file_name().is_some_and(|n| n.to_string_lossy().contains('.')) {
        archive.push_str(".zip");
    }
    let mut files = o.files.clone();
    if o.from_stdin {
        files.extend(io::stdin().lock().lines().map_while(Result::ok).filter(|l| !l.is_empty()));
    }
    let existing = fs::metadata(&archive).ok();
    let skip = existing.as_ref().map(|m| (m.dev(), m.ino()));
    let mode = existing.as_ref().map_or_else(new_file_mode, |m| m.mode() & 0o777);
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    for f in &files {
        if let Err(e) = collect(&o, Path::new(f), skip, &mut seen, &mut items) {
            eprintln!("zip warning: {}", e);
        }
    }
    if items.is_empty() {
        eprintln!("zip error: Nothing to do! ({})", archive);
        return Ok(12);
    }
    let mut old = match existing {
        Some(_) => Some(File::open(&archive).map_err(ze).and_then(|f| ZipArchive::new(BufReader::new(f)).map_err(ze)).map_err(|e| format!("zip error: {}: {}", archive, e))?),
        None => None,
    };
    let path = Path::new(&archive);
    let (out, tmp) = temp_beside(path).map_err(|e| format!("zip error: {}: {}", archive, e))?;
    // Kept open to set the mode by handle, not by name.
    let keep = out.try_clone().map_err(ze)?;
    let replaced = match write_zip(&o, &items, old.as_mut(), out) {
        Ok(r) => r,
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            return Err(format!("zip error: {}", e));
        }
    };
    if !o.quiet {
        let mut check = File::open(&tmp).map_err(ze).and_then(|f| ZipArchive::new(BufReader::new(f)).map_err(ze))?;
        for it in &items {
            let verb = if replaced.contains(&it.name) { "updating: " } else { "  adding: " };
            match check.by_name(&it.name) {
                Ok(f) if f.compression() == CompressionMethod::Stored => println!("{}{} (stored 0%)", verb, it.name),
                Ok(f) => println!("{}{} (deflated {}%)", verb, it.name, percent(f.size(), f.compressed_size())),
                Err(_) => println!("{}{}", verb, it.name),
            }
        }
    }
    keep.set_permissions(fs::Permissions::from_mode(mode)).and_then(|()| fs::rename(&tmp, &archive)).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("zip error: {}: {}", archive, e)
    })?;
    Ok(0)
}

// ───────────── unzip ─────────────

#[derive(Default)]
struct UnzipOpts {
    list: bool,
    verbose: bool,
    test: bool,
    pipe: bool,
    /// `-o` (always) or `-n` (never) replace existing files; ask when unset.
    replace: Option<bool>,
    quiet: u8,
    junk: bool,
    dir: Option<String>,
    archive: Option<String>,
    names: Vec<String>,
    excludes: Vec<String>,
}

fn parse_unzip(args: &[String]) -> Result<UnzipOpts, String> {
    let mut o = UnzipOpts::default();
    let mut excluding = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if let Some(body) = a.strip_prefix('-').filter(|b| !b.is_empty()) {
            excluding = false;
            for (i, c) in body.char_indices() {
                match c {
                    'l' => o.list = true,
                    'v' => {
                        o.list = true;
                        o.verbose = true;
                    }
                    't' => o.test = true,
                    'p' => o.pipe = true,
                    'o' => o.replace = Some(true),
                    'n' => o.replace = Some(false),
                    'q' => o.quiet += 1,
                    'j' => o.junk = true,
                    'x' => excluding = true,
                    'd' => {
                        let rest = &body[i + 1..];
                        o.dir = Some(if rest.is_empty() { it.next().ok_or("unzip: -d needs a directory")?.clone() } else { rest.to_string() });
                        break;
                    }
                    _ => return Err(format!("unzip: invalid option -- '{}'", c)),
                }
            }
        } else if o.archive.is_none() {
            o.archive = Some(a.clone());
        } else if excluding {
            o.excludes.push(a.clone());
        } else {
            o.names.push(a.clone());
        }
    }
    Ok(o)
}

/// Where an entry may go under the target folder: `None` for absolute names or ones that climb out.
fn safe_rel(name: &str) -> Option<PathBuf> {
    if name.starts_with('/') || name.contains('\0') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for c in name.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            c => parts.push(c),
        }
    }
    Some(parts.iter().collect())
}

/// Whether reaching `rel` under `dest` would pass through a symbolic link (one an earlier entry
/// may have made, pointing anywhere).
fn through_link(dest: &Path, rel: &Path, last_too: bool) -> bool {
    let comps: Vec<_> = rel.components().collect();
    let upto = if last_too { comps.len() } else { comps.len().saturating_sub(1) };
    let mut p = dest.to_path_buf();
    comps[..upto].iter().any(|c| {
        p.push(c);
        fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink())
    })
}

/// `create_dir_all`, noting which folders were not there before.
fn make_dirs(path: &Path, made: &mut HashSet<PathBuf>) -> io::Result<()> {
    let new: Vec<PathBuf> = path.ancestors().take_while(|a| !a.as_os_str().is_empty() && fs::symlink_metadata(a).is_err()).map(Path::to_path_buf).collect();
    fs::create_dir_all(path)?;
    made.extend(new);
    Ok(())
}

fn ask_replace(name: &str, policy: &mut Option<bool>) -> bool {
    if let Some(p) = *policy {
        return p;
    }
    print!("replace {}? [y]es, [n]o, [A]ll, [N]one: ", name);
    let _ = io::stdout().flush();
    let mut line = String::new();
    if io::stdin().read_line(&mut line).unwrap_or(0) == 0 {
        println!(" NULL\n(EOF or read error, treating as \"[N]one\" ...)");
        *policy = Some(false);
        return false;
    }
    match line.trim() {
        "A" => {
            *policy = Some(true);
            true
        }
        "N" => {
            *policy = Some(false);
            false
        }
        s => s.starts_with(['y', 'Y']),
    }
}

fn method_name(m: CompressionMethod) -> String {
    match m {
        CompressionMethod::Stored => "Stored".into(),
        CompressionMethod::Deflated => "Defl:N".into(),
        CompressionMethod::Bzip2 => "BZip2".into(),
        other => format!("{:?}", other).chars().take(6).collect(),
    }
}

fn list_zip<R: Read + io::Seek>(z: &mut ZipArchive<R>, o: &UnzipOpts, wanted: &dyn Fn(&str) -> bool, out: &mut dyn Write) -> io::Result<usize> {
    let (mut total, mut packed, mut n) = (0u64, 0u64, 0usize);
    if o.verbose {
        writeln!(out, " Length   Method    Size  Cmpr    Date    Time   CRC-32   Name")?;
        writeln!(out, "--------  ------  ------- ---- ---------- ----- --------  ----")?;
    } else {
        writeln!(out, "  Length      Date    Time    Name")?;
        writeln!(out, "---------  ---------- -----   ----")?;
    }
    for i in 0..z.len() {
        let f = z.by_index_raw(i).map_err(io::Error::other)?;
        let name = entry_name(&f);
        if !wanted(&name) {
            continue;
        }
        let when = entry_mtime(&f).map(|t| super::fmt_time(t, "%Y-%m-%d %H:%M")).unwrap_or_else(|| "1980-01-01 00:00".into());
        if o.verbose {
            writeln!(
                out,
                "{:>8}  {:<6} {:>8} {:>3}% {} {:08x}  {}",
                f.size(),
                method_name(f.compression()),
                f.compressed_size(),
                percent(f.size(), f.compressed_size()),
                when,
                f.crc32(),
                name
            )?;
        } else {
            writeln!(out, "{:>9}  {}   {}", f.size(), when, name)?;
        }
        total += f.size();
        packed += f.compressed_size();
        n += 1;
    }
    let files = format!("{} file{}", n, if n == 1 { "" } else { "s" });
    if o.verbose {
        writeln!(out, "--------          -------  ---                            -------")?;
        writeln!(out, "{:>8}         {:>8} {:>3}%                            {}", total, packed, percent(total, packed), files)?;
    } else {
        writeln!(out, "---------                     -------")?;
        writeln!(out, "{:>9}                     {}", total, files)?;
    }
    Ok(n)
}

fn unzip(args: &[String]) -> Res {
    let o = parse_unzip(args)?;
    let Some(name) = o.archive.clone() else {
        return Err("usage: unzip [-l|-v|-t|-p] [-o|-n] [-q] [-j] [-d DIR] ARCHIVE [FILE...] [-x FILE...]".into());
    };
    let path = if !Path::new(&name).exists() && Path::new(&format!("{}.zip", name)).exists() { format!("{}.zip", name) } else { name.clone() };
    let file = match File::open(&path) {
        Ok(f) => f,
        Err(_) => {
            eprintln!("unzip:  cannot find or open {}, {}.zip or {}.ZIP.", name, name, name);
            return Ok(9);
        }
    };
    let mut z = match ZipArchive::new(BufReader::new(file)) {
        Ok(z) => z,
        Err(e) => {
            eprintln!("unzip: {}: not a zip archive ({})", path, e);
            return Ok(9);
        }
    };
    let matched = std::cell::RefCell::new(HashSet::new());
    let wanted = |n: &str| -> bool {
        if o.excludes.iter().any(|p| glob_match(p, n)) {
            return false;
        }
        if o.names.is_empty() {
            return true;
        }
        match o.names.iter().find(|p| glob_match(p, n) || p.as_str() == n) {
            Some(p) => {
                matched.borrow_mut().insert(p.clone());
                true
            }
            None => false,
        }
    };
    let loud = o.quiet == 0 && !o.pipe;
    if loud {
        println!("Archive:  {}", path);
    }
    let mut rc = 0;
    if o.list {
        list_zip(&mut z, &o, &wanted, &mut io::stdout().lock()).map_err(|e| format!("unzip: {}", e))?;
    } else {
        let dest = PathBuf::from(o.dir.clone().unwrap_or_else(|| ".".into()));
        if !o.test && !o.pipe {
            fs::create_dir_all(&dest).map_err(|e| format!("unzip: {}: {}", dest.display(), e))?;
        }
        let mut policy = o.replace;
        let mut dirs: Vec<(PathBuf, Option<u32>, Option<i64>)> = Vec::new();
        let mut out = BufWriter::new(io::stdout());
        // Only folders made here get the archive's mode and time.
        let mut made = HashSet::new();
        for i in 0..z.len() {
            let name = match z.by_index_raw(i) {
                Ok(f) => entry_name(&f),
                Err(e) => {
                    eprintln!("unzip: entry {}: {}", i, e);
                    rc = 1;
                    continue;
                }
            };
            if !wanted(&name) {
                continue;
            }
            let mut f = match z.by_index(i) {
                Ok(f) => f,
                Err(e) => {
                    eprintln!("unzip: skipping: {}  {}", name, e);
                    rc = 1;
                    continue;
                }
            };
            if o.test {
                match io::copy(&mut f, &mut io::sink()) {
                    Ok(_) if o.quiet == 0 => println!("    testing: {:<24} OK", name),
                    Ok(_) => {}
                    Err(e) => {
                        println!("    testing: {:<24} {}", name, e);
                        rc = 2;
                    }
                }
                continue;
            }
            if o.pipe {
                if f.is_file() {
                    io::copy(&mut f, &mut out).map_err(|e| format!("unzip: {}", e))?;
                }
                continue;
            }
            let Some(mut rel) = safe_rel(&name) else {
                eprintln!("unzip: {}: refused (absolute name, or it would leave the target directory)", name);
                rc = 1;
                continue;
            };
            if o.junk {
                if f.is_dir() {
                    continue;
                }
                rel = rel.file_name().map(PathBuf::from).unwrap_or_default();
            }
            if rel.as_os_str().is_empty() {
                continue;
            }
            let target = dest.join(&rel);
            if through_link(&dest, &rel, f.is_dir()) {
                eprintln!("unzip: {}: refused (it would be written through a symbolic link)", name);
                rc = 1;
                continue;
            }
            let (mode, mtime) = (f.unix_mode(), entry_mtime(&f));
            let res = (|| -> io::Result<Option<&'static str>> {
                if f.is_dir() {
                    make_dirs(&target, &mut made)?;
                    if made.contains(&target) {
                        dirs.push((target.clone(), mode, mtime));
                    }
                    return Ok(Some("   creating"));
                }
                if let Some(parent) = target.parent() {
                    make_dirs(parent, &mut made)?;
                }
                if let Ok(m) = fs::symlink_metadata(&target) {
                    if !ask_replace(&name, &mut policy) {
                        return Ok(None);
                    }
                    if m.is_dir() {
                        return Err(io::Error::other("a folder of that name is in the way"));
                    }
                    // Removed first, so that a link in its place is never written through.
                    fs::remove_file(&target)?;
                }
                if f.is_symlink() {
                    let mut to = String::new();
                    f.read_to_string(&mut to)?;
                    std::os::unix::fs::symlink(&to, &target)?;
                    return Ok(Some("    linking"));
                }
                let mut w = fs::OpenOptions::new().write(true).create_new(true).mode(0o666).open(&target)?;
                io::copy(&mut f, &mut w)?;
                if let Some(m) = mode.filter(|m| m & 0o777 != 0) {
                    w.set_permissions(fs::Permissions::from_mode(m & 0o777))?;
                }
                if let Some(t) = mtime {
                    let _ = w.set_modified(UNIX_EPOCH + Duration::from_secs(t.max(0) as u64));
                }
                Ok(Some(if f.compression() == CompressionMethod::Stored { " extracting" } else { "  inflating" }))
            })();
            match res {
                Ok(Some(verb)) if o.quiet == 0 => println!("{}: {}", verb, name),
                Ok(_) => {}
                Err(e) => {
                    eprintln!("unzip: {}: {}", name, e);
                    rc = 1;
                }
            }
        }
        out.flush().map_err(|e| format!("unzip: {}", e))?;
        // Folders last, since writing into them changed their times.
        for (d, mode, mtime) in dirs.iter().rev() {
            if let Some(m) = mode.filter(|m| m & 0o700 != 0) {
                let _ = fs::set_permissions(d, fs::Permissions::from_mode(m & 0o777));
            }
            if let (Some(t), Ok(h)) = (mtime, File::open(d)) {
                let _ = h.set_modified(UNIX_EPOCH + Duration::from_secs((*t).max(0) as u64));
            }
        }
        if o.test && o.quiet < 2 {
            if rc == 0 {
                println!("No errors detected in compressed data of {}.", path);
            } else {
                println!("At least one error was detected in {}.", path);
            }
        }
    }
    let missing: Vec<&String> = o.names.iter().filter(|p| !matched.borrow().contains(*p)).collect();
    for p in &missing {
        eprintln!("caution: filename not matched:  {}", p);
    }
    if !missing.is_empty() && rc == 0 {
        rc = 11;
    }
    Ok(rc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn scratch(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("sh-pack-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn p(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    fn host(tool: &str) -> bool {
        Path::new("/usr/bin").join(tool).exists()
    }

    fn sample() -> Vec<u8> {
        (0..20_000).flat_map(|i| format!("line {} of the sample\n", i % 997).into_bytes()).collect()
    }

    fn compress_to(codec: Codec, data: &[u8], file: &Path) {
        let mut w = codec.writer(Box::new(File::create(file).unwrap()), 6).unwrap();
        w.write_all(data).unwrap();
        w.done().unwrap();
    }

    fn decompress(file: &Path) -> (Codec, Vec<u8>) {
        let (codec, r) = sniff_reader(Box::new(File::open(file).unwrap())).unwrap();
        let mut out = Vec::new();
        codec.reader(r).unwrap().read_to_end(&mut out).unwrap();
        (codec, out)
    }

    #[test]
    fn codecs_round_trip_and_are_sniffed() {
        let base = scratch("codecs");
        let data = sample();
        for codec in [Codec::Plain, Codec::Gzip, Codec::Xz, Codec::Bzip2, Codec::Zstd] {
            let f = base.join(format!("{:?}", codec));
            compress_to(codec, &data, &f);
            let (seen, back) = decompress(&f);
            assert_eq!(seen, codec);
            assert!(back == data, "{:?} did not round-trip", codec);
            if codec != Codec::Plain {
                assert!(fs::metadata(&f).unwrap().len() < data.len() as u64 / 2, "{:?} did not compress", codec);
            }
        }
        // Two streams one after the other read as one, as `cat a.xz b.xz | xz -d` does.
        for codec in [Codec::Xz, Codec::Bzip2, Codec::Zstd] {
            let f = base.join("twice");
            let mut both = Vec::new();
            for _ in 0..2 {
                compress_to(codec, b"half\n", &f);
                both.extend(fs::read(&f).unwrap());
            }
            fs::write(&f, &both).unwrap();
            assert_eq!(decompress(&f).1, b"half\nhalf\n", "{:?}", codec);
        }
        assert_eq!(Codec::by_name("a.tar.XZ"), Codec::Xz);
        assert_eq!(Codec::by_name("a.tbz2"), Codec::Bzip2);
        assert_eq!(Codec::by_name("a.tzst"), Codec::Zstd);
        assert_eq!(Codec::by_name("a.tgz"), Codec::Gzip);
        assert_eq!(Codec::by_name("a.tar"), Codec::Plain);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn squeeze_options_and_files() {
        let s = parse_squeeze("xz", "xz", &args(&["-dkT0", "-9", "a"])).unwrap();
        assert!(s.decompress && s.keep && s.level == 9 && s.files == ["a"]);
        let s = parse_squeeze("zstd", "zstd", &args(&["-19", "a"])).unwrap();
        assert!(s.keep && s.level == 19 && !s.decompress);
        assert!(!parse_squeeze("zstd", "zstd", &args(&["--rm", "a"])).unwrap().keep);
        assert!(parse_squeeze("bzip2", "bunzip2", &args(&[])).unwrap().decompress);
        let c = parse_squeeze("bzip2", "bzcat", &args(&[])).unwrap();
        assert!(c.decompress && c.stdout);
        assert!(parse_squeeze("xz", "xz", &args(&["-Q"])).is_err());

        let base = scratch("squeeze");
        let data = sample();
        for (prog, un, suffix) in [("xz", "unxz", ".xz"), ("bzip2", "bunzip2", ".bz2"), ("zstd", "unzstd", ".zst")] {
            let f = base.join(format!("data-{}", prog));
            fs::write(&f, &data).unwrap();
            fs::set_permissions(&f, fs::Permissions::from_mode(0o640)).unwrap();
            assert_eq!(squeeze(prog, &args(&[&p(&f)])).unwrap(), 0);
            let packed = PathBuf::from(format!("{}{}", p(&f), suffix));
            assert!(packed.exists());
            assert_eq!(f.exists(), prog == "zstd", "{} removes its input, zstd keeps it", prog);
            assert_eq!(fs::metadata(&packed).unwrap().mode() & 0o777, 0o640);
            // Without -f an existing result is not overwritten.
            if prog == "zstd" {
                assert_eq!(squeeze(un, &args(&[&p(&packed)])).unwrap(), 1);
                fs::remove_file(&f).unwrap();
            }
            assert_eq!(squeeze(un, &args(&["-k", &p(&packed)])).unwrap(), 0);
            assert_eq!(fs::read(&f).unwrap(), data);
            assert!(packed.exists());
            // Read by the real tool.
            if host(prog) {
                let out = Command::new(prog).arg("-dc").arg(&packed).output().unwrap();
                assert!(out.status.success() && out.stdout == data, "host {} could not read ours", prog);
            }
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn reads_what_host_tools_made() {
        let base = scratch("hostmade");
        let data = sample();
        let plain = base.join("plain");
        fs::write(&plain, &data).unwrap();
        for (tool, codec) in [("gzip", Codec::Gzip), ("xz", Codec::Xz), ("bzip2", Codec::Bzip2), ("zstd", Codec::Zstd)] {
            if !host(tool) {
                continue;
            }
            let out = Command::new(tool).arg("-c").arg(&plain).output().unwrap();
            assert!(out.status.success());
            let f = base.join(format!("host.{}", tool));
            fs::write(&f, &out.stdout).unwrap();
            let (seen, back) = decompress(&f);
            assert_eq!(seen, codec);
            assert!(back == data, "could not read {}'s output", tool);
        }
        let _ = fs::remove_dir_all(&base);
    }

    fn tree(base: &Path) -> PathBuf {
        let d = base.join("tree");
        fs::create_dir_all(d.join("sub/deeper")).unwrap();
        fs::write(d.join("a.txt"), "hello\n").unwrap();
        fs::write(d.join("sub/big.txt"), sample()).unwrap();
        fs::write(d.join("sub/deeper/ünï.txt"), "utf-8 name\n").unwrap();
        fs::write(d.join("skip.o"), "object").unwrap();
        fs::set_permissions(d.join("sub/big.txt"), fs::Permissions::from_mode(0o750)).unwrap();
        let old = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        File::options().write(true).open(d.join("a.txt")).unwrap().set_modified(old).unwrap();
        std::os::unix::fs::symlink("a.txt", d.join("link")).unwrap();
        d
    }

    fn same_file(a: &Path, b: &Path) {
        assert_eq!(fs::read(a).unwrap(), fs::read(b).unwrap(), "{}", b.display());
        let (ma, mb) = (fs::metadata(a).unwrap(), fs::metadata(b).unwrap());
        assert_eq!(ma.mode() & 0o777, mb.mode() & 0o777, "{}", b.display());
        assert_eq!(ma.mtime(), mb.mtime(), "{}", b.display());
    }

    #[test]
    fn zip_and_unzip_round_trip() {
        let base = scratch("zip");
        let src = tree(&base);
        let archive = base.join("t.zip");
        assert_eq!(zip(&args(&["-r", "-q", "-y", &p(&archive), &p(&src), "-x", "*.o"])).unwrap(), 0);
        let out = base.join("out");
        assert_eq!(unzip(&args(&["-q", &p(&archive), "-d", &p(&out)])).unwrap(), 0);
        let got = out.join(stored_name(&p(&src), false));
        for f in ["a.txt", "sub/big.txt", "sub/deeper/ünï.txt"] {
            same_file(&src.join(f), &got.join(f));
        }
        assert!(!got.join("skip.o").exists(), "-x pattern ignored");
        assert_eq!(fs::read_link(got.join("link")).unwrap(), Path::new("a.txt"));

        // Adding to an existing archive replaces entries of the same name.
        let one = base.join("one.zip");
        fs::write(base.join("n.txt"), "first").unwrap();
        zip(&args(&["-q", "-j", &p(&one), &p(&base.join("n.txt"))])).unwrap();
        fs::write(base.join("n.txt"), "second").unwrap();
        fs::write(base.join("m.txt"), "other").unwrap();
        zip(&args(&["-q", "-j", &p(&one), &p(&base.join("n.txt")), &p(&base.join("m.txt"))])).unwrap();
        let mut z = ZipArchive::new(File::open(&one).unwrap()).unwrap();
        assert_eq!(z.len(), 2);
        let mut text = String::new();
        z.by_name("n.txt").unwrap().read_to_string(&mut text).unwrap();
        assert_eq!(text, "second");
        // The name gets ".zip" when it has no suffix.
        zip(&args(&["-q", "-j", &p(&base.join("noext")), &p(&base.join("m.txt"))])).unwrap();
        assert!(base.join("noext.zip").exists());

        // Existing files are kept with -n, replaced with -o.
        let small = base.join("small");
        fs::create_dir_all(&small).unwrap();
        fs::write(small.join("n.txt"), "mine").unwrap();
        unzip(&args(&["-q", "-n", &p(&one), "-d", &p(&small)])).unwrap();
        assert_eq!(fs::read_to_string(small.join("n.txt")).unwrap(), "mine");
        assert_eq!(fs::read_to_string(small.join("m.txt")).unwrap(), "other");
        unzip(&args(&["-qo", &p(&one), "n.txt", "-d", &p(&small)])).unwrap();
        assert_eq!(fs::read_to_string(small.join("n.txt")).unwrap(), "second");
        // A name that matches nothing is reported.
        assert_eq!(unzip(&args(&["-qo", &p(&one), "absent", "-d", &p(&small)])).unwrap(), 11);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn zip_temporary_file_does_not_follow_links() {
        let base = scratch("ziptmp");
        let (data, victim, archive) = (base.join("data"), base.join("victim"), base.join("a.zip"));
        fs::write(&data, "x").unwrap();
        fs::write(&victim, "keep").unwrap();
        let mode = |f: &Path| fs::metadata(f).unwrap().permissions().mode() & 0o777;
        let first = base.join(format!(".zi{}-a.zip", std::process::id()));
        let second = base.join(format!(".zi{}.1-a.zip", std::process::id()));
        std::os::unix::fs::symlink(&victim, &first).unwrap();
        std::os::unix::fs::symlink(base.join("nothing"), &second).unwrap();
        // A new archive gets the mode any new file would.
        assert_eq!(zip(&args(&["-qj", &p(&archive), &p(&data)])).unwrap(), 0);
        let plain = base.join("plain");
        File::create(&plain).unwrap();
        assert_eq!(mode(&archive), mode(&plain));
        assert!(fs::symlink_metadata(&archive).unwrap().is_file());
        // An updated one keeps the mode it had.
        for m in [0o600, 0o640] {
            fs::set_permissions(&archive, fs::Permissions::from_mode(m)).unwrap();
            assert_eq!(zip(&args(&["-qj", &p(&archive), &p(&data)])).unwrap(), 0);
            assert_eq!(mode(&archive), m);
        }
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
        assert!(!base.join("nothing").exists());
        assert_eq!(fs::read_link(&first).unwrap(), victim);
        assert!(fs::symlink_metadata(&second).unwrap().file_type().is_symlink());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn unzip_refuses_to_leave_the_folder() {
        let base = scratch("slip");
        let archive = base.join("evil.zip");
        let outside = base.join("outside");
        fs::create_dir_all(&outside).unwrap();
        {
            let mut w = ZipWriter::new(File::create(&archive).unwrap());
            let o = FullFileOptions::default();
            for name in ["../escaped.txt", "a/../../escaped2.txt", "/tmp/sh-pack-absolute.txt", "fine/../ok.txt"] {
                w.start_file(name, o.clone()).unwrap();
                w.write_all(b"x").unwrap();
            }
            w.add_symlink("hop", p(&outside), o.clone()).unwrap();
            w.start_file("hop/through.txt", o.clone()).unwrap();
            w.write_all(b"x").unwrap();
            w.finish().unwrap();
        }
        let out = base.join("out");
        assert_eq!(unzip(&args(&["-q", &p(&archive), "-d", &p(&out)])).unwrap(), 1);
        assert!(!base.join("escaped.txt").exists());
        assert!(!base.join("escaped2.txt").exists());
        assert!(!Path::new("/tmp/sh-pack-absolute.txt").exists());
        assert!(!outside.join("through.txt").exists());
        assert!(out.join("ok.txt").exists());
        assert_eq!(safe_rel("a/./b//c"), Some(PathBuf::from("a/b/c")));
        assert_eq!(safe_rel("../x"), None);
        assert_eq!(safe_rel("/x"), None);
        assert_eq!(stored_name("/abs/../x/./y", false), "x/y");
        assert_eq!(stored_name("../x/y", true), "y");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn listing_matches_info_zip() {
        let base = scratch("list");
        let src = tree(&base);
        let archive = base.join("l.zip");
        zip(&args(&["-rq", &p(&archive), &p(&src)])).unwrap();
        let opts = UnzipOpts::default();
        let mut z = ZipArchive::new(File::open(&archive).unwrap()).unwrap();
        let mut out = Vec::new();
        let n = list_zip(&mut z, &opts, &|_| true, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "  Length      Date    Time    Name");
        assert_eq!(lines[1], "---------  ---------- -----   ----");
        assert_eq!(lines[lines.len() - 2], "---------                     -------");
        assert!(lines[lines.len() - 1].ends_with(&format!("                     {} files", n)));
        if host("unzip") {
            let real = Command::new("unzip").arg("-l").arg(&archive).output().unwrap();
            let real = String::from_utf8_lossy(&real.stdout);
            let real: Vec<&str> = real.lines().skip(1).collect();
            assert_eq!(real, lines, "unzip -l differs from Info-ZIP's");
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn host_zip_archives_and_ours_agree() {
        if !host("zip") || !host("unzip") {
            return;
        }
        let base = scratch("hostzip");
        let src = tree(&base);
        // Made by Info-ZIP, unpacked by us.
        let theirs = base.join("theirs.zip");
        let ok = Command::new("zip").current_dir(&base).args(["-r", "-q", "-y"]).arg(&theirs).arg("tree").status().unwrap();
        assert!(ok.success());
        let out = base.join("out1");
        assert_eq!(unzip(&args(&["-q", &p(&theirs), "-d", &p(&out)])).unwrap(), 0);
        for f in ["a.txt", "sub/big.txt", "sub/deeper/ünï.txt"] {
            same_file(&src.join(f), &out.join("tree").join(f));
        }
        assert_eq!(fs::read_link(out.join("tree/link")).unwrap(), Path::new("a.txt"));
        // Made by us, unpacked by Info-ZIP.
        let ours = base.join("ours.zip");
        zip(&args(&["-r", "-q", "-y", &p(&ours), &p(&src)])).unwrap();
        let test = Command::new("unzip").arg("-tq").arg(&ours).output().unwrap();
        assert!(test.status.success(), "{}", String::from_utf8_lossy(&test.stdout));
        let out = base.join("out2");
        assert!(Command::new("unzip").arg("-q").arg(&ours).arg("-d").arg(&out).status().unwrap().success());
        let got = out.join(stored_name(&p(&src), false));
        for f in ["a.txt", "sub/big.txt", "sub/deeper/ünï.txt"] {
            same_file(&src.join(f), &got.join(f));
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn tar_xz_and_friends_round_trip() {
        let base = scratch("tarxz");
        let src = tree(&base);
        for (ext, codec) in [("tar.xz", Codec::Xz), ("tar.bz2", Codec::Bzip2), ("tar.zst", Codec::Zstd), ("tgz", Codec::Gzip)] {
            let archive = base.join(format!("t.{}", ext));
            assert_eq!(super::super::archive::run("tar", &args(&["-cf", &p(&archive), &p(&src)])).unwrap().unwrap(), 0);
            let mut head = [0u8; 6];
            File::open(&archive).unwrap().read_exact(&mut head).unwrap();
            assert_eq!(Codec::sniff(&head), codec, "{}", ext);
            // Named wrongly on purpose: extraction goes by the bytes.
            let renamed = base.join("misnamed.tar");
            fs::rename(&archive, &renamed).unwrap();
            let out = base.join(format!("out-{}", ext));
            assert_eq!(super::super::archive::run("tar", &args(&["-xf", &p(&renamed), "-C", &p(&out)])).unwrap().unwrap(), 0);
            let got = out.join(stored_name(&p(&src), false));
            for f in ["a.txt", "sub/big.txt", "sub/deeper/ünï.txt"] {
                same_file(&src.join(f), &got.join(f));
            }
            if host("tar") && (codec != Codec::Zstd || host("zstd")) {
                let st = Command::new("/usr/bin/tar").arg("-tf").arg(&renamed).output().unwrap();
                assert!(st.status.success(), "host tar could not read our {}", ext);
            }
        }
        // A tar.xz made by the host's tar.
        if host("tar") && host("xz") {
            let theirs = base.join("theirs.tar.xz");
            assert!(Command::new("/usr/bin/tar").arg("-cJf").arg(&theirs).arg("-C").arg(&base).arg("tree").status().unwrap().success());
            let out = base.join("out-host");
            assert_eq!(super::super::archive::run("tar", &args(&["-xf", &p(&theirs), "-C", &p(&out)])).unwrap().unwrap(), 0);
            same_file(&src.join("sub/big.txt"), &out.join("tree/sub/big.txt"));
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn zstd_content_checksum_is_checked() {
        let base = scratch("zstdsum");
        let f = base.join("data.zst");
        compress_to(Codec::Zstd, b"checked data\n", &f);
        let mut bytes = fs::read(&f).unwrap();
        // Bit 2 of the frame header descriptor: a content checksum follows the last block.
        assert!(bytes[4] & 4 != 0, "our frames carry a checksum");
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&f, &bytes).unwrap();
        let (codec, r) = sniff_reader(Box::new(File::open(&f).unwrap())).unwrap();
        assert!(codec.reader(r).unwrap().read_to_end(&mut Vec::new()).is_err());
        assert_eq!(squeeze("unzstd", &args(&[&p(&f)])).unwrap(), 1);
        assert!(!base.join("data").exists());
        // tar stops at its end marker, but still reads on to the checksum.
        let tar = base.join("t.tar.zst");
        fs::write(base.join("x"), "x").unwrap();
        let run = |a: &[&str]| super::super::archive::run("tar", &args(a)).unwrap();
        run(&["-cf", &p(&tar), &p(&base.join("x"))]).unwrap();
        let mut bytes = fs::read(&tar).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&tar, &bytes).unwrap();
        assert!(run(&["-tf", &p(&tar)]).is_err());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn compressed_copies_drop_setuid() {
        let base = scratch("suid");
        for (prog, suffix) in [("xz", "xz"), ("bzip2", "bz2"), ("zstd", "zst")] {
            let f = base.join(prog);
            fs::write(&f, "x").unwrap();
            fs::set_permissions(&f, fs::Permissions::from_mode(0o6755)).unwrap();
            assert_eq!(squeeze(prog, &args(&["-k", &p(&f)])).unwrap(), 0);
            assert_eq!(fs::metadata(base.join(format!("{}.{}", prog, suffix))).unwrap().mode() & 0o7777, 0o755);
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn unzip_leaves_existing_folders_alone() {
        let base = scratch("dirmode");
        let archive = base.join("d.zip");
        {
            let mut w = ZipWriter::new(File::create(&archive).unwrap());
            let o = FullFileOptions::default().unix_permissions(0o777);
            w.add_directory("old/", o.clone()).unwrap();
            w.start_file("new/f", o.clone()).unwrap();
            w.add_directory("new/", FullFileOptions::default().unix_permissions(0o750)).unwrap();
            w.finish().unwrap();
        }
        let out = base.join("out");
        fs::create_dir_all(out.join("old")).unwrap();
        fs::set_permissions(out.join("old"), fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(unzip(&args(&["-qn", &p(&archive), "-d", &p(&out)])).unwrap(), 0);
        let mode = |d: &str| fs::metadata(out.join(d)).unwrap().mode() & 0o777;
        assert_eq!((mode("old"), mode("new")), (0o700, 0o750));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn dos_times_round_trip() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        let t = 1_600_000_000;
        assert_eq!(from_dos(dos_time(t).unwrap()), t);
    }
}
