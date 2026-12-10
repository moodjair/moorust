//! Multi-call applets: every command here is reachable as `/bin/<name>` (symlink to `sh`).

mod archive;
mod devices;
mod disks;
// Script commands: awk, expr, bc, mktemp, timeout, nohup, pgrep, pkill, watch, cmp, comm, file.
mod awk;
mod calc;
mod compare;
mod procs;
mod fetch;
mod files;
mod logins;
mod locale;
mod modules;
mod pack;
mod system;
mod text;

pub use system::{fmt_time, user_name};

use std::io::{self, BufRead, BufReader, Write};

/// Names that get a `/bin` symlink. Keep in sync with `scripts/build-initramfs.sh`.
pub const APPLETS: &[&str] = &[
    "[", "basename", "cat", "cksum", "diff", "gunzip", "gzip", "patch", "tar", "zcat", "chmod", "chown", "clear", "cp", "cut", "date", "df", "dirname",
    "dmesg", "du", "echo", "edit", "fbview", "env", "false", "find", "free", "grep", "halt", "head",
    "htop", "id", "insmod", "kill", "killall", "less", "ln", "ls", "lsmod", "mc", "mkdir",
    "modprobe",
    "locale",
    "more", "mount", "mv", "nano", "neofetch", "poweroff", "printf", "ps", "pwd", "readlink", "realpath",
    "reboot", "rm", "rmdir", "rmmod", "sed", "seq", "sha256sum", "sleep", "sort", "stat",
    "sync", "tail", "tee", "test", "timezone", "top", "touch", "tr", "true", "umount", "uname", "uniq",
    "uptime", "wc", "which", "whoami", "xargs", "yes",
    // Hardware, logins and manual pages.
    "lsblk", "blkid", "lsusb", "lspci", "hwclock", "who", "w", "last", "logger", "man",
    "zip", "unzip", "xz", "unxz", "xzcat", "bzip2", "bunzip2", "bzcat", "zstd", "unzstd", "zstdcat",
    // Script commands (awk.rs, calc.rs, procs.rs, compare.rs)
    "awk",
    "expr", "bc",
    "mktemp", "timeout", "nohup", "pgrep", "pkill", "watch",
    "cmp", "comm", "file",
    "vi", "vim",
];

pub fn is_applet(name: &str) -> bool {
    APPLETS.contains(&name)
}

/// Split `-abc` style flags from operands. `with_value` lists flags that take an argument.
/// Unknown flags are an error so that a typo never silently changes what a command does.
pub struct Opts {
    flags: Vec<(char, Option<String>)>,
    pub args: Vec<String>,
}

impl Opts {
    pub fn parse(argv: &[String], known: &str, with_value: &str) -> Result<Opts, String> {
        let mut o = Opts {
            flags: Vec::new(),
            args: Vec::new(),
        };
        let mut it = argv.iter();
        while let Some(a) = it.next() {
            if a == "--" {
                o.args.extend(it.by_ref().cloned());
            } else if a.len() > 1 && a.starts_with('-') {
                let body = &a[1..];
                for (i, c) in body.char_indices() {
                    if with_value.contains(c) {
                        let rest = &body[i + c.len_utf8()..];
                        let v = if rest.is_empty() {
                            it.next()
                                .cloned()
                                .ok_or_else(|| format!("option requires an argument -- '{}'", c))?
                        } else {
                            rest.to_string()
                        };
                        o.flags.push((c, Some(v)));
                        break;
                    }
                    if !known.contains(c) {
                        return Err(format!("invalid option -- '{}'", c));
                    }
                    o.flags.push((c, None));
                }
            } else {
                o.args.push(a.clone());
            }
        }
        Ok(o)
    }

    pub fn has(&self, c: char) -> bool {
        self.flags.iter().any(|f| f.0 == c)
    }

    pub fn value(&self, c: char) -> Option<&str> {
        self.flags
            .iter()
            .rev()
            .find(|f| f.0 == c)
            .and_then(|f| f.1.as_deref())
    }

    pub fn values(&self, c: char) -> Vec<String> {
        self.flags
            .iter()
            .filter(|f| f.0 == c)
            .filter_map(|f| f.1.clone())
            .collect()
    }
}

/// The file an operand names. Operands keep the bytes of names that are not valid
/// UTF-8 as stand-in characters (see `unicode`); this turns them back.
pub fn path(operand: &str) -> std::path::PathBuf {
    crate::unicode::to_os(operand).into()
}

pub fn open_input(name: &str) -> io::Result<Box<dyn BufRead>> {
    Ok(if name == "-" {
        Box::new(BufReader::new(io::stdin()))
    } else {
        Box::new(BufReader::new(std::fs::File::open(path(name))?))
    })
}

/// Call `f` for each input (`-`/none = stdin); report unreadable ones and return exit status.
pub fn each_input(
    prog: &str,
    paths: &[String],
    mut f: impl FnMut(&str, &mut dyn BufRead) -> io::Result<()>,
) -> i32 {
    let stdin = ["-".to_string()];
    let paths = if paths.is_empty() { &stdin[..] } else { paths };
    let mut rc = 0;
    for p in paths {
        if let Err(e) = open_input(p).and_then(|mut r| f(p, &mut *r)) {
            eprintln!("{}: {}: {}", prog, p, e);
            rc = 1;
        }
    }
    rc
}

/// Read lines as bytes (without the newline) so binary data does not abort a filter.
pub fn lines(r: &mut dyn BufRead) -> impl Iterator<Item = io::Result<String>> + '_ {
    r.split(b'\n')
        .map(|l| l.map(|b| String::from_utf8_lossy(&b).into_owned()))
}

pub fn read_all(r: &mut dyn BufRead) -> io::Result<Vec<u8>> {
    let mut v = Vec::new();
    r.read_to_end(&mut v)?;
    Ok(v)
}

/// Run an applet. `None` if `name` is not one.
pub fn run(name: &str, args: &[String]) -> Option<i32> {
    if !is_applet(name) {
        return None;
    }
    let res = files::run(name, args)
        .or_else(|| text::run(name, args))
        .or_else(|| archive::run(name, args))
        .or_else(|| disks::run(name, args))
        .or_else(|| devices::run(name, args))
        .or_else(|| logins::run(name, args))
        .or_else(|| (name == "man").then(|| Ok(crate::help_pages::man(args))))
        .or_else(|| pack::run(name, args))
        .or_else(|| (name == "neofetch").then(|| fetch::neofetch(args)))
        .or_else(|| (name == "locale").then(|| locale::locale(args)))
        .or_else(|| system::run(name, args))
        .or_else(|| awk::run(name, args))
        .or_else(|| calc::run(name, args))
        .or_else(|| procs::run(name, args))
        .or_else(|| compare::run(name, args))?;
    let _ = io::stdout().flush();
    Some(res.unwrap_or_else(|e| {
        eprintln!("{}: {}", name, e);
        if name == "grep" || name == "test" || name == "[" {
            2
        } else {
            1
        }
    }))
}
