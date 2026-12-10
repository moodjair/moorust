//! File and directory applets.

use std::fs;
use std::io::{self, IsTerminal, Write};
use std::os::unix::fs::{symlink, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::system::{fmt_time, user_name};
use super::{path, Opts};
use crate::unicode;
use crate::cmds::{copy_recursive, format_bytes, move_path, remove_path};
use crate::regex::glob_match;

type Res = Result<i32, String>;

pub fn run(name: &str, args: &[String]) -> Option<Res> {
    Some(match name {
        "ls" => ls(args),
        "cp" => cp(args),
        "mv" => mv(args),
        "rm" => rm(args),
        "mkdir" => mkdir(args),
        "rmdir" => each(name, args, |p| fs::remove_dir(p)),
        "touch" => each(name, args, touch),
        "ln" => ln(args),
        "chmod" => chmod(args),
        "chown" => chown(args),
        "readlink" => readlink(args, false),
        "realpath" => readlink(args, true),
        "basename" => basename(args),
        "dirname" => dirname(args),
        "stat" => each(name, args, stat),
        "du" => du(args),
        "find" => find(args),
        _ => return None,
    })
}

/// Apply `f` to every operand, reporting failures individually.
fn each(prog: &str, args: &[String], f: impl Fn(&Path) -> io::Result<()>) -> Res {
    if args.is_empty() {
        return Err("missing operand".into());
    }
    let mut rc = 0;
    for a in args {
        if let Err(e) = f(&path(a)) {
            eprintln!("{}: {}: {}", prog, unicode::shown(a), e);
            rc = 1;
        }
    }
    Ok(rc)
}

fn mode_string(m: &fs::Metadata) -> String {
    let t = m.file_type();
    let kind = if t.is_symlink() {
        'l'
    } else if t.is_dir() {
        'd'
    } else if t.is_char_device() {
        'c'
    } else if t.is_block_device() {
        'b'
    } else if t.is_fifo() {
        'p'
    } else if t.is_socket() {
        's'
    } else {
        '-'
    };
    let mode = m.mode();
    let mut s = String::from(kind);
    for (shift, special, mark) in [(6, 0o4000, 's'), (3, 0o2000, 's'), (0, 0o1000, 't')] {
        s.push(if mode >> shift & 4 != 0 { 'r' } else { '-' });
        s.push(if mode >> shift & 2 != 0 { 'w' } else { '-' });
        let x = mode >> shift & 1 != 0;
        s.push(match (mode & special != 0, x) {
            (true, true) => mark,
            (true, false) => mark.to_ascii_uppercase(),
            (false, true) => 'x',
            (false, false) => '-',
        });
    }
    s
}

struct LsOpts {
    long: bool,
    all: bool,
    almost_all: bool,
    human: bool,
    one: bool,
    recursive: bool,
    by_time: bool,
    by_size: bool,
    reverse: bool,
    dir_itself: bool,
    numeric: bool,
    color: bool,
}

fn ls(args: &[String]) -> Res {
    let o = Opts::parse(args, "laAh1RtSrdFn", "")?;
    let tty = io::stdout().is_terminal();
    let l = LsOpts {
        long: o.has('l') || o.has('n'),
        numeric: o.has('n'),
        all: o.has('a'),
        almost_all: o.has('A'),
        human: o.has('h'),
        one: o.has('1') || !tty,
        recursive: o.has('R'),
        by_time: o.has('t'),
        by_size: o.has('S'),
        reverse: o.has('r'),
        dir_itself: o.has('d'),
        color: tty,
    };
    let targets = if o.args.is_empty() {
        vec![".".to_string()]
    } else {
        o.args.clone()
    };
    let (mut files, mut dirs, mut rc) = (Vec::new(), Vec::new(), 0);
    for t in &targets {
        match fs::symlink_metadata(path(t)) {
            Ok(m) => {
                let is_dir = m.is_dir()
                    || (m.file_type().is_symlink() && !l.long && path(t).is_dir());
                if is_dir && !l.dir_itself {
                    dirs.push(path(t));
                } else {
                    files.push((t.clone(), path(t), m));
                }
            }
            Err(e) => {
                eprintln!("ls: cannot access '{}': {}", unicode::shown(t), e);
                rc = 2;
            }
        }
    }
    let mut printed = !files.is_empty();
    ls_print(&mut files, &l);
    let header = l.recursive || targets.len() > 1;
    dirs.sort();
    // Depth-first: pushed in reverse so listing order stays alphabetical.
    dirs.reverse();
    while let Some(dir) = dirs.pop() {
        let rd = match fs::read_dir(&dir) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("ls: cannot open '{}': {}", dir.display(), e);
                rc = 2;
                continue;
            }
        };
        let mut entries = Vec::new();
        if l.all {
            for dot in [".", ".."] {
                if let Ok(m) = fs::symlink_metadata(dir.join(dot)) {
                    entries.push((dot.to_string(), dir.join(dot), m));
                }
            }
        }
        for e in rd.flatten() {
            let name = unicode::from_os(&e.file_name());
            if name.starts_with('.') && !l.all && !l.almost_all {
                continue;
            }
            if let Ok(m) = fs::symlink_metadata(e.path()) {
                entries.push((name, e.path(), m));
            }
        }
        if header {
            if printed {
                println!();
            }
            println!("{}:", unicode::shown(&unicode::from_os(dir.as_os_str())));
        }
        printed = true;
        if l.long {
            let blocks: u64 = entries.iter().map(|e| e.2.blocks()).sum::<u64>() / 2;
            println!("total {}", blocks);
        }
        ls_print(&mut entries, &l);
        if l.recursive {
            for (name, path, m) in entries.iter().rev() {
                if m.is_dir() && name != "." && name != ".." {
                    dirs.push(path.clone());
                }
            }
        }
    }
    Ok(rc)
}

fn ls_print(entries: &mut [(String, PathBuf, fs::Metadata)], l: &LsOpts) {
    if entries.is_empty() {
        return;
    }
    entries.sort_by(|a, b| {
        let ord = if l.by_time {
            (b.2.mtime(), b.2.mtime_nsec()).cmp(&(a.2.mtime(), a.2.mtime_nsec()))
        } else if l.by_size {
            b.2.len().cmp(&a.2.len())
        } else {
            std::cmp::Ordering::Equal
        };
        let ord = ord.then_with(|| a.0.cmp(&b.0));
        if l.reverse {
            ord.reverse()
        } else {
            ord
        }
    });
    // On a terminal, names are made safe to show (invalid bytes as U+FFFD, control
    // characters as '?'); into a pipe they go out as their own bytes.
    let paint = |name: &str, m: &fs::Metadata| -> String {
        let name: &str = &if l.color { unicode::shown(name) } else { name.into() };
        let code = if !l.color {
            ""
        } else if m.is_dir() {
            "\x1b[1;34m"
        } else if m.file_type().is_symlink() {
            "\x1b[1;36m"
        } else if m.mode() & 0o111 != 0 {
            "\x1b[1;32m"
        } else {
            ""
        };
        if code.is_empty() {
            name.to_string()
        } else {
            format!("{}{}\x1b[0m", code, name)
        }
    };
    if l.long {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let size = |m: &fs::Metadata| {
            if m.file_type().is_char_device() || m.file_type().is_block_device() {
                let d = m.rdev();
                format!("{}, {}", libc::major(d), libc::minor(d))
            } else if l.human {
                format_bytes(m.len())
            } else {
                m.len().to_string()
            }
        };
        let owner = |id: u32| {
            if l.numeric {
                id.to_string()
            } else {
                user_name(id)
            }
        };
        let w = entries.iter().map(|e| size(&e.2).len()).max().unwrap_or(1);
        for (name, path, m) in entries.iter() {
            let recent = (now - m.mtime()).abs() < 180 * 86400;
            let stamp = fmt_time(m.mtime(), if recent { "%b %e %H:%M" } else { "%b %e  %Y" });
            let mut line = format!(
                "{} {:>2} {:<8} {:<8} {:>w$} {} {}",
                mode_string(m),
                m.nlink(),
                owner(m.uid()),
                owner(m.gid()),
                size(m),
                stamp,
                paint(name, m),
                w = w
            );
            if m.file_type().is_symlink() {
                if let Ok(t) = fs::read_link(path) {
                    let t = unicode::from_os(t.as_os_str());
                    line.push_str(" -> ");
                    line.push_str(&if l.color { unicode::shown(&t) } else { t.as_str().into() });
                }
            }
            out_line(&line);
        }
    } else if l.one {
        for (name, _, m) in entries.iter() {
            out_line(&paint(name, m));
        }
    } else {
        // Column-major layout like coreutils, measured in screen columns so that
        // names with accents or CJK characters still line up.
        let width = crate::term::term_size().0.max(20);
        let widths: Vec<usize> = entries.iter().map(|e| unicode::str_width(&e.0)).collect();
        let (rows, col) = layout(&widths, width);
        for r in 0..rows {
            let mut line = String::new();
            for (i, (name, _, m)) in entries.iter().enumerate().skip(r).step_by(rows) {
                line.push_str(&paint(name, m));
                line.push_str(&" ".repeat(col - widths[i]));
            }
            out_line(line.trim_end());
        }
    }
}

/// Print a line, turning stand-ins for invalid UTF-8 back into the original bytes.
fn out_line(s: &str) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(&unicode::to_bytes(s));
    let _ = out.write_all(b"\n");
}

/// Rows and column width (in screen columns) to show names of these widths in a
/// terminal `width` columns wide, filled column by column.
fn layout(widths: &[usize], width: usize) -> (usize, usize) {
    let col = widths.iter().copied().max().unwrap_or(1) + 2;
    let cols = (width / col).max(1);
    (widths.len().div_ceil(cols).max(1), col)
}

/// Destination for `src` when copying/moving onto `dst`.
fn target_for(src: &Path, dst: &Path) -> PathBuf {
    match src.file_name() {
        Some(n) if dst.is_dir() => dst.join(n),
        _ => dst.to_path_buf(),
    }
}

/// True when `dst` is `src` itself or lies inside it (copying would recurse or destroy data).
fn is_within(src: &Path, dst: &Path) -> bool {
    let Ok(s) = fs::canonicalize(src) else {
        return false;
    };
    let d = fs::canonicalize(dst).or_else(|_| {
        let parent = match dst.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        fs::canonicalize(parent).map(|p| p.join(dst.file_name().unwrap_or_default()))
    });
    d.map(|d| d.starts_with(&s)).unwrap_or(false)
}

fn transfer(prog: &str, srcs: &[String], op: impl Fn(&Path, &Path) -> io::Result<()>) -> Res {
    let Some((dst, srcs)) = srcs.split_last().filter(|(_, s)| !s.is_empty()) else {
        return Err("missing destination operand".into());
    };
    let dst = &path(dst);
    if srcs.len() > 1 && !dst.is_dir() {
        return Err(format!("target '{}' is not a directory", dst.display()));
    }
    let mut rc = 0;
    for s in srcs {
        let src = &path(s);
        let target = target_for(src, dst);
        let res = if fs::symlink_metadata(src).is_ok() && is_within(src, &target) {
            Err(io::Error::other("source and destination are the same"))
        } else {
            op(src, &target)
        };
        if let Err(e) = res {
            eprintln!("{}: {} -> {}: {}", prog, s, target.display(), e);
            rc = 1;
        }
    }
    Ok(rc)
}

fn cp(args: &[String]) -> Res {
    let o = Opts::parse(args, "rRafpv", "")?;
    let recursive = o.has('r') || o.has('R') || o.has('a');
    transfer("cp", &o.args, |src, dst| {
        if src.is_dir() && !recursive {
            return Err(io::Error::other("-r not specified; omitting directory"));
        }
        copy_recursive(src, dst)?;
        if o.has('v') {
            println!("'{}' -> '{}'", src.display(), dst.display());
        }
        Ok(())
    })
}

fn mv(args: &[String]) -> Res {
    let o = Opts::parse(args, "fv", "")?;
    transfer("mv", &o.args, |src, dst| {
        move_path(src, dst)?;
        if o.has('v') {
            println!("renamed '{}' -> '{}'", src.display(), dst.display());
        }
        Ok(())
    })
}

fn rm(args: &[String]) -> Res {
    let o = Opts::parse(args, "rRfvd", "")?;
    let (recursive, force) = (o.has('r') || o.has('R'), o.has('f'));
    if o.args.is_empty() && !force {
        return Err("missing operand".into());
    }
    let mut rc = 0;
    for a in &o.args {
        let p = &path(a);
        let last = a.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        if last == "." || last == ".." || fs::canonicalize(p).is_ok_and(|c| c == Path::new("/")) {
            eprintln!("rm: refusing to remove '{}'", a);
            rc = 1;
            continue;
        }
        if p.is_dir() && !p.is_symlink() && !recursive && !o.has('d') {
            eprintln!("rm: cannot remove '{}': Is a directory", a);
            rc = 1;
            continue;
        }
        match remove_path(p, recursive, force) {
            Ok(()) => {
                if o.has('v') {
                    println!("removed '{}'", a);
                }
            }
            Err(e) => {
                eprintln!("rm: {}: {}", a, e);
                rc = 1;
            }
        }
    }
    Ok(rc)
}

fn mkdir(args: &[String]) -> Res {
    let o = Opts::parse(args, "pv", "m")?;
    let mode = o
        .value('m')
        .map(|m| u32::from_str_radix(m, 8).map_err(|_| format!("invalid mode '{}'", m)))
        .transpose()?;
    each("mkdir", &o.args, |p| {
        if o.has('p') {
            fs::create_dir_all(p)?;
        } else {
            fs::create_dir(p)?;
        }
        if let Some(m) = mode {
            fs::set_permissions(p, fs::Permissions::from_mode(m))?;
        }
        Ok(())
    })
}

fn touch(p: &Path) -> io::Result<()> {
    let f = fs::OpenOptions::new().create(true).append(true).open(p);
    match f {
        Ok(f) => f.set_modified(SystemTime::now()),
        // Directories cannot be opened for writing.
        Err(_) if p.is_dir() => fs::File::open(p)?.set_modified(SystemTime::now()),
        Err(e) => Err(e),
    }
}

fn ln(args: &[String]) -> Res {
    let o = Opts::parse(args, "sfnv", "")?;
    let mut ops = o.args.clone();
    if ops.len() == 1 {
        ops.push(".".into());
    }
    let Some((dst, srcs)) = ops.split_last().filter(|(_, s)| !s.is_empty()) else {
        return Err("missing file operand".into());
    };
    let mut rc = 0;
    for s in srcs {
        let target = if o.has('n') && Path::new(dst).is_symlink() {
            PathBuf::from(dst)
        } else {
            target_for(Path::new(s), Path::new(dst))
        };
        if o.has('f') && fs::symlink_metadata(&target).is_ok() {
            // Never delete the source when both names refer to the same entry.
            if fs::canonicalize(s).ok() != fs::canonicalize(&target).ok() || target.is_symlink() {
                let _ = fs::remove_file(&target);
            }
        }
        let res = if o.has('s') {
            symlink(s, &target)
        } else {
            fs::hard_link(s, &target)
        };
        if let Err(e) = res {
            eprintln!("ln: {}: {}", target.display(), e);
            rc = 1;
        }
    }
    Ok(rc)
}

/// Octal (`755`) or symbolic (`u+x,go-w`) mode applied to `old`.
pub fn apply_mode(spec: &str, old: u32, is_dir: bool) -> Result<u32, String> {
    let bad = || format!("invalid mode: '{}'", spec);
    if spec.chars().all(|c| c.is_digit(8)) && !spec.is_empty() {
        return u32::from_str_radix(spec, 8)
            .ok()
            .filter(|m| *m <= 0o7777)
            .ok_or_else(bad);
    }
    let mut mode = old & 0o7777;
    for clause in spec.split(',') {
        let who_len = clause.find(['+', '-', '=']).ok_or_else(bad)?;
        let (who, rest) = clause.split_at(who_len);
        let mut mask = 0;
        for c in who.chars() {
            mask |= match c {
                'u' => 0o4700,
                'g' => 0o2070,
                'o' => 0o1007,
                'a' => 0o7777,
                _ => return Err(bad()),
            };
        }
        if mask == 0 {
            mask = 0o7777;
        }
        let mut chars = rest.chars();
        let op = chars.next().ok_or_else(bad)?;
        let mut bits = 0;
        for c in chars {
            bits |= match c {
                'r' => 0o444,
                'w' => 0o222,
                'x' => 0o111,
                'X' if is_dir || old & 0o111 != 0 => 0o111,
                'X' => 0,
                's' => 0o6000,
                't' => 0o1000,
                _ => return Err(bad()),
            };
        }
        match op {
            '+' => mode |= bits & mask,
            '-' => mode &= !(bits & mask),
            _ => mode = (mode & !mask) | (bits & mask),
        }
    }
    Ok(mode)
}

/// Visit `root` and, if requested, everything below it (symlinks are not followed).
fn walk(root: &Path, recursive: bool, f: &mut dyn FnMut(&Path, &fs::Metadata)) -> io::Result<()> {
    let m = fs::symlink_metadata(root)?;
    f(root, &m);
    if recursive && m.is_dir() {
        for e in fs::read_dir(root)?.flatten() {
            if let Err(err) = walk(&e.path(), true, f) {
                eprintln!("{}: {}", e.path().display(), err);
            }
        }
    }
    Ok(())
}

fn chmod(args: &[String]) -> Res {
    let recursive = args.first().is_some_and(|a| a == "-R");
    let args = &args[recursive as usize..];
    let Some((spec, files)) = args.split_first().filter(|(_, f)| !f.is_empty()) else {
        return Err("usage: chmod [-R] MODE FILE...".into());
    };
    apply_mode(spec, 0, false)?;
    let mut rc = 0;
    for file in files {
        // A symlink given directly is followed; links found while recursing are skipped.
        let root = fs::canonicalize(file).unwrap_or_else(|_| PathBuf::from(file));
        let res = walk(&root, recursive, &mut |p, m| {
            if m.file_type().is_symlink() {
                return;
            }
            if let Ok(mode) = apply_mode(spec, m.mode(), m.is_dir()) {
                if let Err(e) = fs::set_permissions(p, fs::Permissions::from_mode(mode)) {
                    eprintln!("chmod: {}: {}", p.display(), e);
                    rc = 1;
                }
            }
        });
        if let Err(e) = res {
            eprintln!("chmod: {}: {}", file, e);
            rc = 1;
        }
    }
    Ok(rc)
}

fn chown(args: &[String]) -> Res {
    let recursive = args.first().is_some_and(|a| a == "-R");
    let args = &args[recursive as usize..];
    let Some((spec, files)) = args.split_first().filter(|(_, f)| !f.is_empty()) else {
        return Err("usage: chown [-R] UID[:GID] FILE...".into());
    };
    let id = |s: &str| -> Result<Option<u32>, String> {
        match s {
            "" => Ok(None),
            "root" => Ok(Some(0)),
            n => n.parse().map(Some).map_err(|_| format!("invalid user: '{}'", n)),
        }
    };
    let (u, g) = spec.split_once(':').unwrap_or((spec, ""));
    let (uid, gid) = (id(u)?, id(g)?);
    let mut rc = 0;
    for file in files {
        let res = walk(Path::new(file), recursive, &mut |p, _| {
            if let Err(e) = std::os::unix::fs::lchown(p, uid, gid) {
                eprintln!("chown: {}: {}", p.display(), e);
                rc = 1;
            }
        });
        if let Err(e) = res {
            eprintln!("chown: {}: {}", file, e);
            rc = 1;
        }
    }
    Ok(rc)
}

fn readlink(args: &[String], always_canonical: bool) -> Res {
    let o = Opts::parse(args, "fn", "")?;
    if o.args.is_empty() {
        return Err("missing operand".into());
    }
    let mut rc = 0;
    for a in &o.args {
        let res = if o.has('f') || always_canonical {
            fs::canonicalize(a)
        } else {
            fs::read_link(a)
        };
        match res {
            Ok(p) if o.has('n') => print!("{}", p.display()),
            Ok(p) => println!("{}", p.display()),
            Err(_) => rc = 1,
        }
    }
    Ok(rc)
}

fn basename(args: &[String]) -> Res {
    let path = args.first().ok_or("missing operand")?;
    let trimmed = path.trim_end_matches('/');
    let mut base = if trimmed.is_empty() {
        "/"
    } else {
        trimmed.rsplit('/').next().unwrap_or(trimmed)
    };
    if let Some(suffix) = args.get(1) {
        base = base
            .strip_suffix(suffix.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(base);
    }
    println!("{}", base);
    Ok(0)
}

fn dirname(args: &[String]) -> Res {
    if args.is_empty() {
        return Err("missing operand".into());
    }
    for path in args {
        let t = path.trim_end_matches('/');
        let dir = match t.rfind('/') {
            Some(i) => t[..i].trim_end_matches('/'),
            None if t.is_empty() => "",
            None => ".",
        };
        println!("{}", if dir.is_empty() { "/" } else { dir });
    }
    Ok(0)
}

fn stat(p: &Path) -> io::Result<()> {
    let m = fs::symlink_metadata(p)?;
    let kind = match mode_string(&m).chars().next() {
        Some('d') => "directory",
        Some('l') => "symbolic link",
        Some('c') => "character special file",
        Some('b') => "block special file",
        Some('p') => "fifo",
        Some('s') => "socket",
        _ => "regular file",
    };
    println!("  File: {}", p.display());
    println!(
        "  Size: {:<10} Blocks: {:<7} IO Block: {:<6} {}",
        m.len(),
        m.blocks(),
        m.blksize(),
        kind
    );
    println!(
        "Device: {:<12} Inode: {:<11} Links: {}",
        m.dev(),
        m.ino(),
        m.nlink()
    );
    println!(
        "Access: ({:04o}/{})  Uid: ({}/{})  Gid: ({}/{})",
        m.mode() & 0o7777,
        mode_string(&m),
        m.uid(),
        user_name(m.uid()),
        m.gid(),
        user_name(m.gid())
    );
    for (label, t) in [("Access", m.atime()), ("Modify", m.mtime()), ("Change", m.ctime())] {
        println!("{}: {}", label, fmt_time(t, "%Y-%m-%d %H:%M:%S"));
    }
    Ok(())
}

fn du(args: &[String]) -> Res {
    let o = Opts::parse(args, "shak", "d")?;
    let depth: usize = match o.value('d') {
        Some(v) => v.parse().map_err(|_| "invalid depth")?,
        None if o.has('s') => 0,
        None => usize::MAX,
    };
    fn go(p: &Path, level: usize, depth: usize, o: &Opts, rc: &mut i32) -> u64 {
        let m = match fs::symlink_metadata(p) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("du: {}: {}", p.display(), e);
                *rc = 1;
                return 0;
            }
        };
        let mut total = m.blocks() * 512;
        if m.is_dir() {
            match fs::read_dir(p) {
                Ok(rd) => {
                    for e in rd.flatten() {
                        total += go(&e.path(), level + 1, depth, o, rc);
                    }
                }
                Err(e) => {
                    eprintln!("du: {}: {}", p.display(), e);
                    *rc = 1;
                }
            }
        }
        if level == 0 || (level <= depth && (m.is_dir() || o.has('a'))) {
            if o.has('h') {
                println!("{}\t{}", format_bytes(total), p.display());
            } else {
                println!("{}\t{}", total.div_ceil(1024), p.display());
            }
        }
        total
    }
    let mut rc = 0;
    let targets = if o.args.is_empty() {
        vec![".".to_string()]
    } else {
        o.args.clone()
    };
    for t in &targets {
        go(Path::new(t), 0, depth, &o, &mut rc);
    }
    Ok(rc)
}

enum Test {
    Name(String, bool),
    Type(char),
    Size(char, u64),
    Mtime(char, i64),
    Empty,
}

fn signed(v: &str) -> (char, &str) {
    match v.chars().next() {
        Some(c @ ('+' | '-')) => (c, &v[1..]),
        _ => ('=', v),
    }
}

fn compare(sign: char, actual: i64, wanted: i64) -> bool {
    match sign {
        '+' => actual > wanted,
        '-' => actual < wanted,
        _ => actual == wanted,
    }
}

fn find(args: &[String]) -> Res {
    let split = args
        .iter()
        .position(|a| a.starts_with('-') || a == "!")
        .unwrap_or(args.len());
    let roots = if split == 0 {
        vec![".".to_string()]
    } else {
        args[..split].to_vec()
    };
    let mut tests: Vec<(bool, Test)> = Vec::new();
    let (mut maxdepth, mut mindepth) = (usize::MAX, 0);
    let (mut delete, mut print0, mut exec) = (false, false, None);
    let mut negate = false;
    let mut it = args[split..].iter();
    while let Some(a) = it.next() {
        let mut value = || {
            it.next()
                .cloned()
                .ok_or_else(|| format!("missing argument to '{}'", a))
        };
        let test = match a.as_str() {
            "!" | "-not" => {
                negate = !negate;
                continue;
            }
            "-name" => Test::Name(value()?, false),
            "-iname" => Test::Name(value()?.to_lowercase(), true),
            "-type" => Test::Type(value()?.chars().next().unwrap_or('f')),
            "-size" => {
                let v = value()?;
                let (sign, rest) = signed(&v);
                let (num, unit) = match rest.chars().last() {
                    Some('c') => (&rest[..rest.len() - 1], 1),
                    Some('k') => (&rest[..rest.len() - 1], 1 << 10),
                    Some('M') => (&rest[..rest.len() - 1], 1 << 20),
                    Some('G') => (&rest[..rest.len() - 1], 1 << 30),
                    _ => (rest, 512),
                };
                let n: u64 = num.parse().map_err(|_| format!("invalid size '{}'", v))?;
                Test::Size(sign, n * unit)
            }
            "-mtime" => {
                let v = value()?;
                let (sign, rest) = signed(&v);
                Test::Mtime(sign, rest.parse().map_err(|_| format!("invalid time '{}'", v))?)
            }
            "-empty" => Test::Empty,
            "-maxdepth" => {
                maxdepth = value()?.parse().map_err(|_| "invalid depth")?;
                continue;
            }
            "-mindepth" => {
                mindepth = value()?.parse().map_err(|_| "invalid depth")?;
                continue;
            }
            "-print" => continue,
            "-print0" => {
                print0 = true;
                continue;
            }
            "-delete" => {
                delete = true;
                continue;
            }
            "-exec" => {
                let mut cmd = Vec::new();
                loop {
                    match it.next() {
                        Some(x) if x == ";" => break,
                        Some(x) => cmd.push(x.clone()),
                        None => return Err("-exec: missing terminating ';'".into()),
                    }
                }
                if cmd.is_empty() {
                    return Err("-exec: missing command".into());
                }
                exec = Some(cmd);
                continue;
            }
            // Rejecting unknown predicates matters: ignoring one could widen a -delete.
            other => return Err(format!("unknown predicate '{}'", other)),
        };
        tests.push((negate, test));
        negate = false;
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let matches = |p: &Path, m: &fs::Metadata| {
        tests.iter().all(|(neg, t)| {
            let hit = match t {
                Test::Name(pat, icase) => {
                    let n = unicode::from_os(p.file_name().unwrap_or(p.as_os_str()));
                    if *icase {
                        glob_match(pat, &n.to_lowercase())
                    } else {
                        glob_match(pat, &n)
                    }
                }
                Test::Type(c) => {
                    let k = mode_string(m).chars().next().unwrap_or('-');
                    k == *c || (*c == 'f' && k == '-')
                }
                Test::Size(s, bytes) => compare(*s, m.len() as i64, *bytes as i64),
                Test::Mtime(s, days) => compare(*s, (now - m.mtime()) / 86400, *days),
                Test::Empty => {
                    if m.is_dir() {
                        fs::read_dir(p).is_ok_and(|mut d| d.next().is_none())
                    } else {
                        m.is_file() && m.len() == 0
                    }
                }
            };
            hit != *neg
        })
    };

    let mut rc = 0;
    let mut stack: Vec<(PathBuf, usize)> = roots.iter().rev().map(|r| (path(r), 0)).collect();
    let mut doomed: Vec<(PathBuf, bool)> = Vec::new();
    while let Some((p, depth)) = stack.pop() {
        let m = match fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("find: '{}': {}", p.display(), e);
                rc = 1;
                continue;
            }
        };
        if m.is_dir() && depth < maxdepth {
            match fs::read_dir(&p) {
                Ok(rd) => {
                    let mut kids: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
                    kids.sort();
                    stack.extend(kids.into_iter().rev().map(|k| (k, depth + 1)));
                }
                Err(e) => {
                    eprintln!("find: '{}': {}", p.display(), e);
                    rc = 1;
                }
            }
        }
        if depth < mindepth || !matches(&p, &m) {
            continue;
        }
        if let Some(cmd) = &exec {
            let argv: Vec<String> = cmd
                .iter()
                .map(|c| c.replace("{}", &unicode::from_os(p.as_os_str())))
                .collect();
            let _ = io::stdout().flush();
            let os: Vec<_> = argv.iter().map(|a| unicode::to_os(a)).collect();
            if let Err(e) = std::process::Command::new(&os[0]).args(&os[1..]).status() {
                eprintln!("find: {}: {}", argv[0], e);
                rc = 1;
            }
        } else if delete {
            doomed.push((p, m.is_dir()));
        } else {
            // The name's own bytes, so `find | xargs rm` reaches names that are not UTF-8.
            let mut out = io::stdout().lock();
            let _ = out.write_all(p.as_os_str().as_bytes());
            let _ = out.write_all(if print0 { b"\0" } else { b"\n" });
        }
    }
    // Children were discovered after their parents, so delete in reverse.
    for (p, is_dir) in doomed.into_iter().rev() {
        let res = if is_dir {
            fs::remove_dir(&p)
        } else {
            fs::remove_file(&p)
        };
        if let Err(e) = res {
            eprintln!("find: cannot delete '{}': {}", p.display(), e);
            rc = 1;
        }
    }
    Ok(rc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ls_columns_count_screen_columns() {
        let names = ["a", "café-日本.txt", "b"];
        let widths: Vec<usize> = names.iter().map(|n| unicode::str_width(n)).collect();
        // The CJK name is 13 columns (11 characters): columns of 15 fit 5 in 80.
        assert_eq!(layout(&widths, 80), (1, 15));
        assert_eq!(layout(&widths, 30), (2, 15));
        assert_eq!(layout(&widths, 10), (3, 15));
        assert_eq!(layout(&[], 80), (1, 3));
    }

    #[test]
    fn modes() {
        assert_eq!(apply_mode("755", 0, false).unwrap(), 0o755);
        assert_eq!(apply_mode("u+x", 0o644, false).unwrap(), 0o744);
        assert_eq!(apply_mode("go-r,u=rwx", 0o644, false).unwrap(), 0o700);
        assert_eq!(apply_mode("a+X", 0o644, false).unwrap(), 0o644);
        assert!(apply_mode("zz", 0, false).is_err());
    }
}
