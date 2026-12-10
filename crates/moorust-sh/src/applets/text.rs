//! Text filters plus `echo`, `printf` and `test`.

use std::collections::VecDeque;
use std::fs;
use std::io::{self, BufRead, IsTerminal, Read, Seek, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use sha2::{Digest, Sha256};

use super::{each_input, lines, read_all, Opts};
use crate::regex::Regex;

type Res = Result<i32, String>;

pub fn run(name: &str, args: &[String]) -> Option<Res> {
    Some(match name {
        "echo" => echo(args),
        "printf" => printf(args),
        "test" => test(args),
        "[" => match args.split_last() {
            Some((last, rest)) if last == "]" => test(rest),
            _ => Err("missing ']'".into()),
        },
        "true" => Ok(0),
        "false" => Ok(1),
        "cat" => cat(args),
        "grep" => grep(args),
        "sed" => sed(args),
        "head" => head(args),
        "tail" => tail(args),
        "wc" => wc(args),
        "sort" => sort(args),
        "uniq" => uniq(args),
        "cut" => cut(args),
        "tr" => tr(args),
        "tee" => tee(args),
        "seq" => seq(args),
        "yes" => yes(args),
        "sha256sum" => sha256sum(args),
        _ => return None,
    })
}

/// Interpret backslash escapes. The flag is true when `\c` asked to stop output.
/// `\0NNN` (and `\NNN` in a printf format or `tr` set, see `unescape_octal`) and
/// `\xHH` give bytes, not characters, so `printf 'caf\303\251'` prints "café" as
/// in other shells. Bytes that are not valid UTF-8 become stand-ins (see `unicode`)
/// and go out unchanged.
fn unescape(s: &str) -> (String, bool) {
    unescape_with(s, false)
}

/// As `unescape`, also taking `\NNN` without the leading zero (printf formats, `tr`).
fn unescape_octal(s: &str) -> (String, bool) {
    unescape_with(s, true)
}

fn unescape_with(s: &str, bare_octal: bool) -> (String, bool) {
    let mut out: Vec<u8> = Vec::new();
    let mut it = s.chars().peekable();
    let push = |out: &mut Vec<u8>, c: char| out.extend_from_slice(&crate::unicode::to_bytes(c.encode_utf8(&mut [0; 4])));
    let number = |radix: u32, max: usize, first: u32, it: &mut std::iter::Peekable<std::str::Chars>| {
        let mut v = first;
        for _ in 0..max {
            match it.peek().and_then(|d| d.to_digit(radix)) {
                Some(d) => {
                    v = v * radix + d;
                    it.next();
                }
                None => break,
            }
        }
        v
    };
    while let Some(c) = it.next() {
        if c != '\\' {
            push(&mut out, c);
            continue;
        }
        match it.next() {
            Some('0') if !bare_octal => out.push(number(8, 3, 0, &mut it) as u8),
            Some(d @ '0'..='7') if bare_octal => out.push(number(8, 2, d as u32 - '0' as u32, &mut it) as u8),
            Some('x') => out.push(number(16, 2, 0, &mut it) as u8),
            Some(u @ ('u' | 'U')) => {
                let v = number(16, if u == 'u' { 4 } else { 8 }, 0, &mut it);
                push(&mut out, char::from_u32(v).unwrap_or('\u{fffd}'));
            }
            Some('c') => return (crate::unicode::from_bytes(&out), true),
            Some(e) => match e {
                'n' => out.push(b'\n'),
                't' => out.push(b'\t'),
                'r' => out.push(b'\r'),
                'e' => out.push(0x1b),
                'a' => out.push(7),
                'b' => out.push(8),
                'f' => out.push(0x0c),
                'v' => out.push(0x0b),
                '\\' => out.push(b'\\'),
                o => {
                    out.push(b'\\');
                    push(&mut out, o);
                }
            },
            None => out.push(b'\\'),
        }
    }
    (crate::unicode::from_bytes(&out), false)
}

/// Write text from the shell, turning stand-ins for invalid UTF-8 back into bytes.
fn write_text(text: &str) -> io::Result<()> {
    io::stdout().write_all(&crate::unicode::to_bytes(text))
}

fn echo(args: &[String]) -> Res {
    let (mut newline, mut escapes, mut i) = (true, false, 0);
    while let Some(a) = args.get(i) {
        let is_flag = a.len() > 1 && a.starts_with('-') && a[1..].chars().all(|c| "neE".contains(c));
        if !is_flag {
            break;
        }
        for c in a[1..].chars() {
            match c {
                'n' => newline = false,
                'e' => escapes = true,
                _ => escapes = false,
            }
        }
        i += 1;
    }
    let mut text = args[i..].join(" ");
    if escapes {
        let (t, stop) = unescape(&text);
        text = t;
        newline &= !stop;
    }
    write_text(&text)
        .and_then(|_| if newline { io::stdout().write_all(b"\n") } else { Ok(()) })
        .map_err(|e| e.to_string())?;
    Ok(0)
}

fn printf(args: &[String]) -> Res {
    let (fmt, mut rest) = args.split_first().ok_or("usage: printf FORMAT [ARG...]")?;
    let fmt: Vec<char> = fmt.chars().collect();
    let mut out = String::new();
    loop {
        let before = rest.len();
        let mut next = || match rest.split_first() {
            Some((a, r)) => {
                rest = r;
                a.clone()
            }
            None => String::new(),
        };
        let mut i = 0;
        let mut literal = String::new();
        while i < fmt.len() {
            if fmt[i] != '%' {
                literal.push(fmt[i]);
                i += 1;
                continue;
            }
            out.push_str(&unescape_octal(&literal).0);
            literal.clear();
            i += 1;
            if fmt.get(i) == Some(&'%') {
                out.push('%');
                i += 1;
                continue;
            }
            let (mut left, mut zero) = (false, false);
            while let Some(&f) = fmt.get(i).filter(|c| "-0+ #".contains(**c)) {
                left |= f == '-';
                zero |= f == '0';
                i += 1;
            }
            let number = |i: &mut usize| {
                let mut n = None;
                while let Some(d) = fmt.get(*i).and_then(|c| c.to_digit(10)) {
                    n = Some(n.unwrap_or(0) * 10 + d as usize);
                    *i += 1;
                }
                n
            };
            let width = number(&mut i).unwrap_or(0).min(10_000);
            let mut precision = None;
            if fmt.get(i) == Some(&'.') {
                i += 1;
                precision = Some(number(&mut i).unwrap_or(0).min(100));
            }
            let Some(&conv) = fmt.get(i) else {
                return Err("missing conversion character".into());
            };
            i += 1;
            let int = |s: String| -> i64 {
                let s = s.trim();
                match s.strip_prefix("0x") {
                    Some(h) => i64::from_str_radix(h, 16).unwrap_or(0),
                    None => s.parse().unwrap_or(0),
                }
            };
            let body = match conv {
                's' => {
                    let v = next();
                    match precision {
                        Some(p) => v.chars().take(p).collect(),
                        None => v,
                    }
                }
                'b' => unescape(&next()).0,
                'c' => next().chars().take(1).collect(),
                'd' | 'i' => int(next()).to_string(),
                'u' => (int(next()) as u64).to_string(),
                'x' => format!("{:x}", int(next())),
                'X' => format!("{:X}", int(next())),
                'o' => format!("{:o}", int(next())),
                'f' | 'e' | 'g' => {
                    let v: f64 = next().trim().parse().unwrap_or(0.0);
                    format!("{:.*}", precision.unwrap_or(6), v)
                }
                other => return Err(format!("%{}: invalid conversion", other)),
            };
            // Widths count screen columns, so tables with accents and CJK line up.
            let pad = width.saturating_sub(crate::unicode::str_width(&body));
            if left {
                out.push_str(&body);
                out.push_str(&" ".repeat(pad));
            } else if zero && !matches!(conv, 's' | 'c' | 'b') {
                let (sign, digits) = body.split_at(body.starts_with('-') as usize);
                out.push_str(sign);
                out.push_str(&"0".repeat(pad));
                out.push_str(digits);
            } else {
                out.push_str(&" ".repeat(pad));
                out.push_str(&body);
            }
        }
        out.push_str(&unescape_octal(&literal).0);
        // The format is reused while it keeps consuming arguments.
        if rest.is_empty() || rest.len() == before {
            break;
        }
    }
    write_text(&out).map_err(|e| e.to_string())?;
    Ok(0)
}

fn test(args: &[String]) -> Res {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut i = 0;
    let v = test_or(&a, &mut i)?;
    if i < a.len() {
        return Err(format!("unexpected argument '{}'", a[i]));
    }
    Ok(!v as i32)
}

fn test_or(a: &[&str], i: &mut usize) -> Result<bool, String> {
    let mut v = test_and(a, i)?;
    while a.get(*i) == Some(&"-o") {
        *i += 1;
        v |= test_and(a, i)?;
    }
    Ok(v)
}

fn test_and(a: &[&str], i: &mut usize) -> Result<bool, String> {
    let mut v = test_primary(a, i)?;
    while a.get(*i) == Some(&"-a") {
        *i += 1;
        v &= test_primary(a, i)?;
    }
    Ok(v)
}

fn test_primary(a: &[&str], i: &mut usize) -> Result<bool, String> {
    let Some(&first) = a.get(*i) else {
        return Ok(false);
    };
    // A binary operator in second position wins, so `[ "!" = "$x" ]` works.
    const BINARY: &[&str] = &[
        "=", "==", "!=", "-eq", "-ne", "-lt", "-le", "-gt", "-ge", "-nt", "-ot", "-ef", "<", ">",
    ];
    if let (Some(&op), Some(&rhs)) = (a.get(*i + 1), a.get(*i + 2)) {
        if BINARY.contains(&op) {
            *i += 3;
            let int = |s: &str| {
                s.trim()
                    .parse::<i64>()
                    .map_err(|_| format!("integer expression expected: '{}'", s))
            };
            let meta = |p: &str| fs::metadata(p).ok();
            let mtime = |p: &str| meta(p).map(|m| (m.mtime(), m.mtime_nsec()));
            return Ok(match op {
                "=" | "==" => first == rhs,
                "!=" => first != rhs,
                "<" => first < rhs,
                ">" => first > rhs,
                "-nt" => mtime(first) > mtime(rhs),
                "-ot" => mtime(first) < mtime(rhs),
                "-ef" => meta(first)
                    .zip(meta(rhs))
                    .is_some_and(|(x, y)| x.ino() == y.ino() && x.dev() == y.dev()),
                _ => {
                    let (l, r) = (int(first)?, int(rhs)?);
                    match op {
                        "-eq" => l == r,
                        "-ne" => l != r,
                        "-lt" => l < r,
                        "-le" => l <= r,
                        "-gt" => l > r,
                        _ => l >= r,
                    }
                }
            });
        }
    }
    *i += 1;
    if first == "!" && *i < a.len() {
        return Ok(!test_primary(a, i)?);
    }
    if first == "(" && *i < a.len() {
        let v = test_or(a, i)?;
        if a.get(*i) != Some(&")") {
            return Err("missing ')'".into());
        }
        *i += 1;
        return Ok(v);
    }
    const UNARY: &str = "nzefdrwxsLhbcpS";
    if first.len() == 2 && first.starts_with('-') && UNARY.contains(&first[1..]) {
        if let Some(&arg) = a.get(*i) {
            *i += 1;
            let m = fs::metadata(arg).ok();
            let mode = m.as_ref().map(|m| m.mode()).unwrap_or(0);
            return Ok(match &first[1..] {
                "n" => !arg.is_empty(),
                "z" => arg.is_empty(),
                "e" => m.is_some(),
                "f" => m.is_some_and(|m| m.is_file()),
                "d" => m.is_some_and(|m| m.is_dir()),
                "s" => m.is_some_and(|m| m.len() > 0),
                "x" => m.is_some_and(|m| m.permissions().mode() & 0o111 != 0),
                "r" | "w" => m.is_some(),
                "L" | "h" => Path::new(arg).is_symlink(),
                "b" => mode & libc::S_IFMT == libc::S_IFBLK,
                "c" => mode & libc::S_IFMT == libc::S_IFCHR,
                "p" => mode & libc::S_IFMT == libc::S_IFIFO,
                _ => mode & libc::S_IFMT == libc::S_IFSOCK,
            });
        }
    }
    Ok(!first.is_empty())
}

fn cat(args: &[String]) -> Res {
    let o = Opts::parse(args, "nbAEs", "")?;
    let plain = !(o.has('n') || o.has('b') || o.has('A') || o.has('E') || o.has('s'));
    let mut out = io::stdout().lock();
    let (mut no, mut blank) = (0, false);
    Ok(each_input("cat", &o.args, |_, r| {
        if plain {
            loop {
                let buf = r.fill_buf()?;
                if buf.is_empty() {
                    return Ok(());
                }
                let n = buf.len();
                out.write_all(buf)?;
                out.flush()?;
                r.consume(n);
            }
        }
        for line in lines(r) {
            let mut line = line?;
            let empty = line.is_empty();
            if o.has('s') && empty && blank {
                continue;
            }
            blank = empty;
            if o.has('A') {
                line = line.replace('\t', "^I").replace('\r', "^M");
            }
            if o.has('E') || o.has('A') {
                line.push('$');
            }
            if o.has('n') && !o.has('b') || o.has('b') && !empty {
                no += 1;
                writeln!(out, "{:>6}\t{}", no, line)?;
            } else {
                writeln!(out, "{}", line)?;
            }
        }
        Ok(())
    }))
}

fn collect_files(path: &str, out: &mut Vec<String>) {
    if Path::new(path).is_dir() {
        if let Ok(rd) = fs::read_dir(path) {
            let mut kids: Vec<_> = rd.flatten().collect();
            kids.sort_by_key(|e| e.file_name());
            for e in kids {
                let p = e.path().to_string_lossy().into_owned();
                match e.file_type() {
                    Ok(t) if t.is_dir() => collect_files(&p, out),
                    Ok(t) if t.is_file() => out.push(p),
                    _ => {}
                }
            }
        }
    } else {
        out.push(path.to_string());
    }
}

fn grep(args: &[String]) -> Res {
    let o = Opts::parse(args, "ivncloqrREFhHwxs", "emABC")?;
    let mut patterns = o.values('e');
    let mut files = o.args.clone();
    if patterns.is_empty() {
        if files.is_empty() {
            return Err("usage: grep [OPTIONS] PATTERN [FILE...]".into());
        }
        patterns.push(files.remove(0));
    }
    let num = |c: char| -> Result<Option<usize>, String> {
        o.value(c)
            .map(|v| v.parse().map_err(|_| format!("invalid number '{}'", v)))
            .transpose()
    };
    let context = num('C')?.unwrap_or(0);
    let (before, after) = (num('B')?.unwrap_or(context), num('A')?.unwrap_or(context));
    let max = num('m')?.unwrap_or(usize::MAX);

    let regexes: Vec<Regex> = patterns
        .iter()
        .map(|p| {
            let mut p = if o.has('F') {
                p.chars().fold(String::new(), |mut s, c| {
                    if "\\.*[]^$".contains(c) {
                        s.push('\\');
                    }
                    s.push(c);
                    s
                })
            } else {
                p.clone()
            };
            let ere = o.has('E') && !o.has('F');
            if o.has('w') {
                p = if ere {
                    format!("\\b({})\\b", p)
                } else {
                    format!("\\b\\({}\\)\\b", p)
                };
            }
            if o.has('x') {
                p = if ere {
                    format!("^({})$", p)
                } else {
                    format!("^\\({}\\)$", p)
                };
            }
            Regex::new(&p, ere, o.has('i'))
        })
        .collect::<Result<_, _>>()?;

    let recursive = o.has('r') || o.has('R');
    if recursive {
        let roots = if files.is_empty() {
            vec![".".to_string()]
        } else {
            std::mem::take(&mut files)
        };
        for r in &roots {
            collect_files(r, &mut files);
        }
        if files.is_empty() {
            return Ok(1);
        }
    }
    let show_name = !o.has('h') && (o.has('H') || recursive || files.len() > 1);
    let color = io::stdout().is_terminal();
    let mut out = io::stdout().lock();
    let mut any = false;

    let rc = each_input("grep", &files, |path, r| {
        let name = if path == "-" { "(standard input)" } else { path };
        let prefix = |no: usize, sep: char| {
            let mut s = String::new();
            if show_name {
                s.push_str(&format!("{}{}", name, sep));
            }
            if o.has('n') {
                s.push_str(&format!("{}{}", no, sep));
            }
            s
        };
        let mut pending: VecDeque<(usize, String)> = VecDeque::new();
        let (mut count, mut trailing, mut last_printed) = (0, 0, 0);
        for (idx, line) in lines(r).enumerate() {
            let line = line?;
            let no = idx + 1;
            let chars: Vec<char> = line.chars().collect();
            let hit = count < max && regexes.iter().any(|re| re.find_at(&chars, 0).is_some());
            if hit != o.has('v') && count < max {
                any = true;
                count += 1;
                if o.has('q') || o.has('l') {
                    break;
                }
                if o.has('c') {
                    continue;
                }
                let first = pending.front().map(|p| p.0).unwrap_or(no);
                if (before > 0 || after > 0) && last_printed > 0 && first > last_printed + 1 {
                    writeln!(out, "--")?;
                }
                for (n, l) in pending.drain(..) {
                    writeln!(out, "{}{}", prefix(n, '-'), l)?;
                }
                if o.has('o') || (color && !o.has('v')) {
                    let mut pos = 0;
                    let mut painted = String::new();
                    while pos <= chars.len() {
                        let found = regexes
                            .iter()
                            .filter_map(|re| re.find_at(&chars, pos).and_then(|c| c[0]))
                            .min_by_key(|&(s, e)| (s, usize::MAX - e));
                        let Some((s, e)) = found.filter(|&(s, e)| e > s) else {
                            break;
                        };
                        let m: String = chars[s..e].iter().collect();
                        if o.has('o') {
                            writeln!(out, "{}{}", prefix(no, ':'), m)?;
                        }
                        painted.extend(&chars[pos..s]);
                        painted.push_str(&format!("\x1b[1;31m{}\x1b[0m", m));
                        pos = e;
                    }
                    if !o.has('o') {
                        painted.extend(&chars[pos.min(chars.len())..]);
                        writeln!(out, "{}{}", prefix(no, ':'), painted)?;
                    }
                } else {
                    writeln!(out, "{}{}", prefix(no, ':'), line)?;
                }
                last_printed = no;
                trailing = after;
            } else if trailing > 0 {
                writeln!(out, "{}{}", prefix(no, '-'), line)?;
                last_printed = no;
                trailing -= 1;
            } else if before > 0 {
                if pending.len() == before {
                    pending.pop_front();
                }
                pending.push_back((no, line));
            } else if count >= max {
                break;
            }
        }
        if o.has('l') && count > 0 {
            writeln!(out, "{}", name)?;
        } else if o.has('c') && !o.has('q') && !o.has('l') {
            if show_name {
                write!(out, "{}:", name)?;
            }
            writeln!(out, "{}", count)?;
        }
        Ok(())
    });
    Ok(if rc != 0 && !(o.has('q') && any) {
        2
    } else {
        !any as i32
    })
}

#[derive(Debug)]
enum Addr {
    Line(usize),
    Last,
    Re(usize),
}

enum Cmd {
    /// regex index, replacement, global, nth occurrence, print
    Sub(usize, String, bool, usize, bool),
    Trans(Vec<char>, Vec<char>),
    Delete,
    Print,
    Quit,
    LineNo,
    Append(String),
    Insert(String),
    Change(String),
}

struct Rule {
    start: Option<Addr>,
    end: Option<Addr>,
    negate: bool,
    cmd: Cmd,
    active: bool,
}

/// Read up to an unescaped `delim`; `\<delim>` becomes the delimiter itself.
fn read_delim(s: &[char], i: &mut usize, delim: char) -> Result<String, String> {
    let mut out = String::new();
    while *i < s.len() {
        let c = s[*i];
        *i += 1;
        if c == delim {
            return Ok(out);
        }
        if c == '\\' && *i < s.len() {
            if s[*i] != delim {
                out.push('\\');
            }
            out.push(s[*i]);
            *i += 1;
        } else {
            out.push(c);
        }
    }
    Err("unterminated expression".into())
}

fn parse_sed(script: &str, ere: bool, res: &mut Vec<Regex>) -> Result<Vec<Rule>, String> {
    let s: Vec<char> = script.chars().collect();
    let mut i = 0;
    let mut rules = Vec::new();
    let address = |i: &mut usize, res: &mut Vec<Regex>| -> Result<Option<Addr>, String> {
        match s.get(*i) {
            Some(c) if c.is_ascii_digit() => {
                let mut n = 0;
                while let Some(d) = s.get(*i).and_then(|c| c.to_digit(10)) {
                    n = n * 10 + d as usize;
                    *i += 1;
                }
                Ok(Some(Addr::Line(n)))
            }
            Some('$') => {
                *i += 1;
                Ok(Some(Addr::Last))
            }
            Some('/') => {
                *i += 1;
                let pat = read_delim(&s, i, '/')?;
                res.push(Regex::new(&pat, ere, false)?);
                Ok(Some(Addr::Re(res.len() - 1)))
            }
            _ => Ok(None),
        }
    };
    while i < s.len() {
        if matches!(s[i], ' ' | '\t' | '\n' | ';') {
            i += 1;
            continue;
        }
        let start = address(&mut i, res)?;
        let mut end = None;
        if start.is_some() && s.get(i) == Some(&',') {
            i += 1;
            end = address(&mut i, res)?;
        }
        while s.get(i) == Some(&' ') {
            i += 1;
        }
        let negate = s.get(i) == Some(&'!');
        if negate {
            i += 1;
        }
        let c = *s.get(i).ok_or("missing command")?;
        i += 1;
        let cmd = match c {
            'd' => Cmd::Delete,
            'p' => Cmd::Print,
            'q' => Cmd::Quit,
            '=' => Cmd::LineNo,
            's' | 'y' => {
                let delim = *s.get(i).ok_or("missing delimiter")?;
                i += 1;
                let a = read_delim(&s, &mut i, delim)?;
                let b = read_delim(&s, &mut i, delim)?;
                if c == 'y' {
                    let (a, b): (Vec<char>, Vec<char>) = (
                        unescape(&a).0.chars().collect(),
                        unescape(&b).0.chars().collect(),
                    );
                    if a.len() != b.len() {
                        return Err("y: strings are different lengths".into());
                    }
                    Cmd::Trans(a, b)
                } else {
                    let (mut global, mut nth, mut print, mut icase) = (false, 0, false, false);
                    while let Some(&f) = s.get(i) {
                        match f {
                            'g' => global = true,
                            'p' => print = true,
                            'i' | 'I' => icase = true,
                            d if d.is_ascii_digit() => nth = nth * 10 + (d as usize - '0' as usize),
                            ';' | '\n' | ' ' | '}' => break,
                            other => return Err(format!("unknown option to 's': {}", other)),
                        }
                        i += 1;
                    }
                    res.push(Regex::new(&a, ere, icase)?);
                    Cmd::Sub(res.len() - 1, b, global, nth.max(1), print)
                }
            }
            'a' | 'i' | 'c' => {
                if s.get(i) == Some(&'\\') {
                    i += 1;
                }
                while matches!(s.get(i), Some(' ') | Some('\t') | Some('\n')) {
                    i += 1;
                }
                let from = i;
                while i < s.len() && s[i] != '\n' {
                    i += 1;
                }
                let text = unescape(&s[from..i].iter().collect::<String>()).0;
                match c {
                    'a' => Cmd::Append(text),
                    'i' => Cmd::Insert(text),
                    _ => Cmd::Change(text),
                }
            }
            other => return Err(format!("unknown command: '{}'", other)),
        };
        rules.push(Rule {
            start,
            end,
            negate,
            cmd,
            active: false,
        });
    }
    Ok(rules)
}

fn substitute(
    line: &str,
    re: &Regex,
    rep: &str,
    global: bool,
    nth: usize,
) -> Option<String> {
    let t: Vec<char> = line.chars().collect();
    let mut out = String::new();
    let (mut pos, mut copied, mut seen, mut changed) = (0, 0, 0, false);
    while pos <= t.len() {
        let Some(caps) = re.find_at(&t, pos) else {
            break;
        };
        let Some((s, e)) = caps[0] else { break };
        // An empty match directly after the previous match does not count.
        if e == s && seen > 0 && s == copied {
            pos = s + 1;
            continue;
        }
        seen += 1;
        if seen == nth || (global && seen > nth) {
            out.extend(&t[copied..s]);
            let mut chars = rep.chars();
            while let Some(c) = chars.next() {
                let mut group = |n: usize| {
                    if let Some(Some((a, b))) = caps.get(n) {
                        out.extend(&t[*a..*b]);
                    }
                };
                match c {
                    '&' => group(0),
                    '\\' => match chars.next() {
                        Some(d) if d.is_ascii_digit() => group(d as usize - '0' as usize),
                        Some('n') => out.push('\n'),
                        Some('t') => out.push('\t'),
                        Some(o) => out.push(o),
                        None => out.push('\\'),
                    },
                    o => out.push(o),
                }
            }
            copied = e;
            changed = true;
            if !global {
                break;
            }
        }
        pos = if e == s { e + 1 } else { e };
    }
    if !changed {
        return None;
    }
    out.extend(&t[copied..]);
    Some(out)
}

/// Run the script over `input`, writing results to `out`.
fn sed_stream(
    input: &mut dyn BufRead,
    rules: &mut [Rule],
    res: &[Regex],
    quiet: bool,
    out: &mut dyn Write,
) -> io::Result<()> {
    let mut it = lines(input).peekable();
    let mut no = 0;
    while let Some(line) = it.next() {
        let mut line = line?;
        no += 1;
        let last = it.peek().is_none();
        let hit = |a: &Addr, line: &str| match a {
            Addr::Line(n) => *n == no,
            Addr::Last => last,
            Addr::Re(i) => res[*i].is_match(line),
        };
        let (mut deleted, mut quit) = (false, false);
        let mut appended = Vec::new();
        for r in rules.iter_mut() {
            let mut range_end = true;
            let selected = match (&r.start, &r.end) {
                (None, _) => true,
                (Some(a), None) => hit(a, &line),
                (Some(a), Some(b)) => {
                    if r.active {
                        let done = match b {
                            Addr::Line(n) => no >= *n,
                            other => hit(other, &line),
                        };
                        r.active = !done;
                        range_end = done;
                        true
                    } else if hit(a, &line) {
                        r.active = !matches!(b, Addr::Line(n) if *n <= no);
                        range_end = !r.active;
                        true
                    } else {
                        false
                    }
                }
            };
            if selected == r.negate {
                continue;
            }
            match &r.cmd {
                Cmd::Sub(i, rep, global, nth, print) => {
                    if let Some(n) = substitute(&line, &res[*i], rep, *global, *nth) {
                        line = n;
                        if *print {
                            writeln!(out, "{}", line)?;
                        }
                    }
                }
                Cmd::Trans(a, b) => {
                    line = line
                        .chars()
                        .map(|c| a.iter().position(|&x| x == c).map_or(c, |p| b[p]))
                        .collect();
                }
                Cmd::Delete => deleted = true,
                Cmd::Print => writeln!(out, "{}", line)?,
                Cmd::Quit => quit = true,
                Cmd::LineNo => writeln!(out, "{}", no)?,
                Cmd::Append(t) => appended.push(t.clone()),
                Cmd::Insert(t) => writeln!(out, "{}", t)?,
                Cmd::Change(t) => {
                    deleted = true;
                    if range_end {
                        writeln!(out, "{}", t)?;
                    }
                }
            }
            if deleted || quit {
                break;
            }
        }
        if !deleted && !quiet {
            writeln!(out, "{}", line)?;
        }
        for t in appended {
            writeln!(out, "{}", t)?;
        }
        if quit {
            break;
        }
    }
    Ok(())
}

fn sed(args: &[String]) -> Res {
    let o = Opts::parse(args, "nirE", "e")?;
    let mut files = o.args.clone();
    let mut script = o.values('e').join("\n");
    if script.is_empty() {
        if files.is_empty() {
            return Err("usage: sed [-n] [-i] [-E] SCRIPT [FILE...]".into());
        }
        script = files.remove(0);
    }
    let mut res = Vec::new();
    let mut rules = parse_sed(&script, o.has('E') || o.has('r'), &mut res)?;
    let quiet = o.has('n');
    if o.has('i') {
        if files.is_empty() {
            return Err("-i: no input files".into());
        }
        return Ok(each_input("sed", &files, |path, r| {
            let mut buf = Vec::new();
            rules.iter_mut().for_each(|r| r.active = false);
            sed_stream(r, &mut rules, &res, quiet, &mut buf)?;
            // Writing in place keeps the file's permissions and owner.
            fs::write(path, buf)
        }));
    }
    // Without -i all inputs form one stream, so line numbers and `$` span files.
    let mut all = Vec::new();
    let rc = each_input("sed", &files, |_, r| {
        all.extend(read_all(r)?);
        Ok(())
    });
    sed_stream(&mut &all[..], &mut rules, &res, quiet, &mut io::stdout().lock())
        .map_err(|e| e.to_string())?;
    Ok(rc)
}

/// Accept the historic `-5` spelling for `-n 5`.
fn count_flags(args: &[String]) -> Vec<String> {
    args.iter()
        .map(|a| match a.strip_prefix('-') {
            Some(d) if !d.is_empty() && d.chars().all(|c| c.is_ascii_digit()) => {
                format!("-n{}", d)
            }
            _ => a.clone(),
        })
        .collect()
}

fn head(args: &[String]) -> Res {
    let o = Opts::parse(&count_flags(args), "qv", "nc")?;
    let parse = |v: &str| v.parse::<usize>().map_err(|_| format!("invalid number '{}'", v));
    let bytes = o.value('c').map(parse).transpose()?;
    let n = o.value('n').map(parse).transpose()?.unwrap_or(10);
    let many = o.args.len() > 1;
    let mut out = io::stdout().lock();
    let mut first = true;
    Ok(each_input("head", &o.args, |path, r| {
        if many && !o.has('q') {
            writeln!(out, "{}==> {} <==", if first { "" } else { "\n" }, path)?;
            first = false;
        }
        match bytes {
            Some(b) => {
                io::copy(&mut r.take(b as u64), &mut out)?;
            }
            None => {
                let mut line = Vec::new();
                for _ in 0..n {
                    line.clear();
                    if r.read_until(b'\n', &mut line)? == 0 {
                        break;
                    }
                    out.write_all(&line)?;
                }
            }
        }
        Ok(())
    }))
}

fn tail(args: &[String]) -> Res {
    // Long spellings scripts use: --follow[=name|descriptor], --retry, --lines=N, --bytes=N.
    let mut retry = false;
    let mut args: Vec<String> = count_flags(args)
        .into_iter()
        .filter_map(|a| match a.as_str() {
            "--follow" | "--follow=descriptor" => Some("-f".into()),
            "--follow=name" => Some("-F".into()),
            "--retry" => {
                retry = true;
                None
            }
            _ => Some(a),
        })
        .collect();
    for a in args.iter_mut() {
        if let Some(v) = a.strip_prefix("--lines=") {
            *a = format!("-n{}", v);
        } else if let Some(v) = a.strip_prefix("--bytes=") {
            *a = format!("-c{}", v);
        }
    }
    let o = Opts::parse(&args, "fFqv", "ncs")?;
    let raw = o.value('n').unwrap_or("10");
    let from_start = raw.starts_with('+');
    let n: usize = raw
        .trim_start_matches(['+', '-'])
        .parse()
        .map_err(|_| format!("invalid number '{}'", raw))?;
    let bytes = o
        .value('c')
        .map(|v| v.parse::<usize>().map_err(|_| format!("invalid number '{}'", v)))
        .transpose()?;
    let many = o.args.len() > 1;
    let mut out = io::stdout().lock();
    let mut first = true;
    let rc = each_input("tail", &o.args, |path, r| {
        if many && !o.has('q') {
            writeln!(out, "{}==> {} <==", if first { "" } else { "\n" }, path)?;
            first = false;
        }
        if let Some(b) = bytes {
            let data = read_all(r)?;
            out.write_all(&data[data.len().saturating_sub(b)..])?;
            return Ok(());
        }
        let mut ring: VecDeque<Vec<u8>> = VecDeque::new();
        let mut idx = 0;
        loop {
            let mut line = Vec::new();
            if r.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            idx += 1;
            if from_start {
                if idx >= n {
                    out.write_all(&line)?;
                }
            } else if n > 0 {
                if ring.len() == n {
                    ring.pop_front();
                }
                ring.push_back(line);
            }
        }
        for l in ring {
            out.write_all(&l)?;
        }
        out.flush()
    });
    if o.has('f') || o.has('F') {
        let interval = o.value('s').and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.5).max(0.05);
        let by_name = o.has('F');
        let paths: Vec<String> = if o.args.is_empty() { vec!["-".into()] } else { o.args.clone() };
        if paths.iter().any(|p| p == "-") {
            // Following a pipe is just reading it to the end.
            return Ok(rc);
        }
        return follow(&paths, by_name, retry || by_name, interval, many && !o.has('q'), &mut out)
            .map(|_| rc)
            .map_err(|e| e.to_string());
    }
    Ok(rc)
}


/// One file followed by `tail -f/-F`.
struct Followed {
    path: String,
    file: Option<fs::File>,
    pos: u64,
    ino: u64,
}

/// `tail -f` / `tail -F`: print data appended to the files. With `by_name` (-F) a file
/// that is deleted, replaced (log rotation) or created later is reopened by name.
fn follow(paths: &[String], by_name: bool, retry: bool, interval: f64, headers: bool, out: &mut dyn Write) -> io::Result<()> {
    let open = |p: &str| -> Option<(fs::File, u64, u64)> {
        let f = fs::File::open(p).ok()?;
        let m = f.metadata().ok()?;
        Some((f, m.ino(), m.len()))
    };
    let mut files: Vec<Followed> = paths
        .iter()
        .map(|p| match open(p) {
            Some((f, ino, len)) => Followed { path: p.clone(), file: Some(f), pos: len, ino },
            None => Followed { path: p.clone(), file: None, pos: 0, ino: 0 },
        })
        .collect();
    if !retry && files.iter().all(|f| f.file.is_none()) {
        return Err(io::Error::other("no files remaining"));
    }
    let mut last_shown: Option<usize> = if files.len() == 1 { Some(0) } else { None };
    loop {
        std::thread::sleep(std::time::Duration::from_secs_f64(interval));
        for (i, f) in files.iter_mut().enumerate() {
            if by_name {
                // Has the name moved on to a different file (or reappeared)?
                match fs::metadata(&f.path) {
                    Ok(m) if f.file.is_none() || m.ino() != f.ino => {
                        if let Some((nf, ino, _)) = open(&f.path) {
                            let msg = if f.file.is_some() { "has been replaced; following new file" } else { "has appeared; following new file" };
                            eprintln!("tail: '{}' {}", f.path, msg);
                            f.file = Some(nf);
                            f.ino = ino;
                            f.pos = 0;
                        }
                    }
                    Err(_) if f.file.is_some() => {
                        eprintln!("tail: '{}' has become inaccessible: No such file or directory", f.path);
                        f.file = None;
                    }
                    _ => {}
                }
            }
            let Some(file) = f.file.as_mut() else { continue };
            let len = file.metadata()?.len();
            if len < f.pos {
                eprintln!("tail: {}: file truncated", f.path);
                f.pos = 0;
            }
            if len == f.pos {
                continue;
            }
            if headers && last_shown != Some(i) {
                writeln!(out, "\n==> {} <==", f.path)?;
                last_shown = Some(i);
            }
            file.seek(io::SeekFrom::Start(f.pos))?;
            f.pos += io::copy(&mut (&mut *file).take(len - f.pos), out)?;
            out.flush()?;
        }
    }
}

fn wc(args: &[String]) -> Res {
    let o = Opts::parse(args, "lwcmL", "")?;
    let none = !['l', 'w', 'c', 'm', 'L'].iter().any(|&c| o.has(c));
    let columns = |v: [usize; 5]| -> String {
        let picked: Vec<usize> = ['l', 'w', 'm', 'c', 'L']
            .iter()
            .zip(v)
            .filter(|(&f, _)| o.has(f) || (none && matches!(f, 'l' | 'w' | 'c')))
            .map(|(_, n)| n)
            .collect();
        if picked.len() == 1 {
            picked[0].to_string()
        } else {
            picked.iter().map(|n| format!("{:>7}", n)).collect::<Vec<_>>().join(" ")
        }
    };
    let mut total = [0usize; 5];
    let rc = each_input("wc", &o.args, |path, r| {
        let data = read_all(r)?;
        let text = String::from_utf8_lossy(&data);
        let v = [
            data.iter().filter(|&&b| b == b'\n').count(),
            text.split_whitespace().count(),
            text.chars().count(),
            data.len(),
            // -L is the widest line in screen columns, as in GNU wc.
            text.lines().map(crate::unicode::str_width).max().unwrap_or(0),
        ];
        for (t, x) in total.iter_mut().zip(v) {
            *t += x;
        }
        if path == "-" {
            println!("{}", columns(v));
        } else {
            println!("{} {}", columns(v), path);
        }
        Ok(())
    });
    if o.args.len() > 1 {
        println!("{} total", columns(total));
    }
    Ok(rc)
}

fn leading_number(s: &str) -> f64 {
    let s = s.trim_start();
    let end = s
        .char_indices()
        .find(|&(i, c)| !(c.is_ascii_digit() || c == '.' || (i == 0 && c == '-')))
        .map_or(s.len(), |(i, _)| i);
    s[..end].parse().unwrap_or(0.0)
}

fn sort(args: &[String]) -> Res {
    let o = Opts::parse(args, "rnuf", "kto")?;
    let sep = o.value('t').and_then(|s| s.chars().next());
    let field: Option<usize> = o
        .value('k')
        .map(|k| {
            k.split([',', '.'])
                .next()
                .unwrap_or("")
                .parse()
                .map_err(|_| format!("invalid key '{}'", k))
        })
        .transpose()?;
    let mut all: Vec<String> = Vec::new();
    let rc = each_input("sort", &o.args, |_, r| {
        for l in lines(r) {
            all.push(l?);
        }
        Ok(())
    });
    let key = |l: &str| -> String {
        let k = match field {
            Some(n) if n > 0 => match sep {
                Some(c) => l.split(c).skip(n - 1).collect::<Vec<_>>().join(&c.to_string()),
                None => l.split_whitespace().skip(n - 1).collect::<Vec<_>>().join(" "),
            },
            _ => l.to_string(),
        };
        if o.has('f') {
            k.to_lowercase()
        } else {
            k
        }
    };
    let cmp = |a: &String, b: &String| {
        let (ka, kb) = (key(a), key(b));
        if o.has('n') {
            leading_number(&ka).total_cmp(&leading_number(&kb))
        } else {
            ka.cmp(&kb)
        }
    };
    all.sort_by(|a, b| {
        let mut ord = cmp(a, b);
        if !o.has('u') {
            ord = ord.then_with(|| a.cmp(b));
        }
        if o.has('r') {
            ord.reverse()
        } else {
            ord
        }
    });
    if o.has('u') {
        all.dedup_by(|a, b| cmp(a, b).is_eq());
    }
    let mut out: Box<dyn Write> = match o.value('o') {
        Some(p) => Box::new(fs::File::create(p).map_err(|e| format!("{}: {}", p, e))?),
        None => Box::new(io::stdout()),
    };
    for l in all {
        writeln!(out, "{}", l).map_err(|e| e.to_string())?;
    }
    Ok(rc)
}

fn uniq(args: &[String]) -> Res {
    let o = Opts::parse(args, "cdui", "")?;
    let same = |a: &str, b: &str| {
        if o.has('i') {
            a.to_lowercase() == b.to_lowercase()
        } else {
            a == b
        }
    };
    let emit = |line: &str, n: usize| {
        if (o.has('d') && n < 2) || (o.has('u') && n > 1) {
            return;
        }
        if o.has('c') {
            println!("{:>7} {}", n, line);
        } else {
            println!("{}", line);
        }
    };
    let input: Vec<String> = o.args.iter().take(1).cloned().collect();
    Ok(each_input("uniq", &input, |_, r| {
        let mut prev: Option<(String, usize)> = None;
        for l in lines(r) {
            let l = l?;
            match &mut prev {
                Some((p, n)) if same(p, &l) => *n += 1,
                _ => {
                    if let Some((p, n)) = prev.replace((l, 1)) {
                        emit(&p, n);
                    }
                }
            }
        }
        if let Some((p, n)) = prev {
            emit(&p, n);
        }
        Ok(())
    }))
}

fn parse_ranges(spec: &str) -> Result<Vec<(usize, usize)>, String> {
    spec.split(',')
        .map(|part| {
            let bad = || format!("invalid range '{}'", part);
            let num = |s: &str, d: usize| {
                if s.is_empty() {
                    Ok(d)
                } else {
                    s.parse::<usize>().ok().filter(|&n| n > 0).ok_or_else(bad)
                }
            };
            match part.split_once('-') {
                Some(("", "")) => Err(bad()),
                Some((a, b)) => Ok((num(a, 1)?, num(b, usize::MAX)?)),
                None => {
                    let n = num(part, 0)?;
                    if n == 0 {
                        return Err(bad());
                    }
                    Ok((n, n))
                }
            }
        })
        .collect()
}

fn cut(args: &[String]) -> Res {
    let o = Opts::parse(args, "s", "dfcb")?;
    let delim = o.value('d').and_then(|s| s.chars().next()).unwrap_or('\t');
    let (by_char, by_byte) = (o.value('c'), o.value('b'));
    let spec = by_char
        .or(by_byte)
        .or(o.value('f'))
        .ok_or("you must specify a list of bytes, characters, or fields")?;
    let ranges = parse_ranges(spec)?;
    let wanted = |n: usize| ranges.iter().any(|&(a, b)| n >= a && n <= b);
    Ok(each_input("cut", &o.args, |_, r| {
        if by_byte.is_some() && by_char.is_none() {
            // -b counts bytes: a multibyte character may be cut in two, as asked.
            let mut out = io::stdout().lock();
            for line in r.split(b'\n') {
                let mut picked: Vec<u8> = line?
                    .into_iter()
                    .enumerate()
                    .filter(|(i, _)| wanted(i + 1))
                    .map(|(_, b)| b)
                    .collect();
                picked.push(b'\n');
                out.write_all(&picked)?;
            }
            return Ok(());
        }
        for line in lines(r) {
            let line = line?;
            if by_char.is_some() {
                // -c counts characters, so "café" -c4 is "é", not half of it.
                let s: String = line
                    .chars()
                    .enumerate()
                    .filter(|(i, _)| wanted(i + 1))
                    .map(|(_, c)| c)
                    .collect();
                println!("{}", s);
            } else if !line.contains(delim) {
                if !o.has('s') {
                    println!("{}", line);
                }
            } else {
                let parts: Vec<&str> = line
                    .split(delim)
                    .enumerate()
                    .filter(|(i, _)| wanted(i + 1))
                    .map(|(_, p)| p)
                    .collect();
                println!("{}", parts.join(&delim.to_string()));
            }
        }
        Ok(())
    }))
}

/// Expand a `tr` set: ranges, escapes and `[:class:]`.
fn tr_set(spec: &str) -> Vec<char> {
    let mut s = unescape_octal(spec).0;
    for (name, f) in [
        ("[:lower:]", (|c: char| c.is_ascii_lowercase()) as fn(char) -> bool),
        ("[:upper:]", |c| c.is_ascii_uppercase()),
        ("[:digit:]", |c| c.is_ascii_digit()),
        ("[:alpha:]", |c| c.is_ascii_alphabetic()),
        ("[:alnum:]", |c| c.is_ascii_alphanumeric()),
        ("[:space:]", |c| c.is_ascii_whitespace()),
        ("[:punct:]", |c| c.is_ascii_punctuation()),
    ] {
        if s.contains(name) {
            let class: String = (0u8..128).map(char::from).filter(|&c| f(c)).collect();
            s = s.replace(name, &class);
        }
    }
    let c: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        if i + 2 < c.len() && c[i + 1] == '-' && c[i] <= c[i + 2] {
            out.extend(c[i]..=c[i + 2]);
            i += 3;
        } else {
            out.push(c[i]);
            i += 1;
        }
    }
    out
}

fn tr(args: &[String]) -> Res {
    let o = Opts::parse(args, "dscC", "")?;
    let set1 = tr_set(o.args.first().ok_or("missing operand")?);
    let set2 = o.args.get(1).map(|s| tr_set(s)).unwrap_or_default();
    let complement = o.has('c') || o.has('C');
    let (delete, squeeze) = (o.has('d'), o.has('s'));
    if !delete && !squeeze && set2.is_empty() {
        return Err("missing operand".into());
    }
    let data = read_all(&mut io::stdin().lock()).map_err(|e| e.to_string())?;
    let mut out = String::new();
    let mut last = None;
    // Characters, not bytes, so 'é' maps to one character; bytes that are not
    // UTF-8 are carried through unchanged (or matched by an octal escape).
    for c in crate::unicode::from_bytes(&data).chars() {
        let pos = set1.iter().position(|&x| x == c);
        let member = pos.is_some() != complement;
        if delete && member {
            continue;
        }
        let mut n = c;
        if !delete && member && !set2.is_empty() {
            let idx = if complement {
                set2.len() - 1
            } else {
                pos.unwrap_or(0).min(set2.len() - 1)
            };
            n = set2[idx];
        }
        let squeezed = if delete || !set2.is_empty() {
            set2.contains(&n)
        } else {
            member
        };
        if squeeze && squeezed && last == Some(n) {
            continue;
        }
        last = Some(n);
        out.push(n);
    }
    write_text(&out).map_err(|e| e.to_string())?;
    Ok(0)
}

fn tee(args: &[String]) -> Res {
    let o = Opts::parse(args, "ai", "")?;
    let mut rc = 0;
    let mut files = Vec::new();
    for p in &o.args {
        let mut opts = fs::OpenOptions::new();
        opts.create(true)
            .write(true)
            .append(o.has('a'))
            .truncate(!o.has('a'));
        match opts.open(p) {
            Ok(f) => files.push(f),
            Err(e) => {
                eprintln!("tee: {}: {}", p, e);
                rc = 1;
            }
        }
    }
    let mut buf = [0u8; 8192];
    let mut input = io::stdin().lock();
    let mut out = io::stdout().lock();
    loop {
        let n = input.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(rc);
        }
        out.write_all(&buf[..n])
            .and_then(|_| out.flush())
            .map_err(|e| e.to_string())?;
        for f in &mut files {
            if f.write_all(&buf[..n]).is_err() {
                rc = 1;
            }
        }
    }
}

fn seq(args: &[String]) -> Res {
    let (mut sep, mut rest) = ("\n".to_string(), args);
    if rest.first().is_some_and(|a| a == "-s") && rest.len() > 1 {
        sep = rest[1].clone();
        rest = &rest[2..];
    }
    let n: Vec<i64> = rest
        .iter()
        .map(|a| a.parse().map_err(|_| format!("invalid integer '{}'", a)))
        .collect::<Result<_, _>>()?;
    let (first, step, last) = match n.as_slice() {
        [l] => (1, 1, *l),
        [f, l] => (*f, 1, *l),
        [f, s, l] => (*f, *s, *l),
        _ => return Err("usage: seq [-s SEP] [FIRST [STEP]] LAST".into()),
    };
    if step == 0 {
        return Err("step must not be zero".into());
    }
    let mut out = io::stdout().lock();
    let mut v = first;
    let mut started = false;
    while (step > 0 && v <= last) || (step < 0 && v >= last) {
        if started {
            out.write_all(sep.as_bytes()).map_err(|e| e.to_string())?;
        }
        write!(out, "{}", v).map_err(|e| e.to_string())?;
        started = true;
        match v.checked_add(step) {
            Some(n) => v = n,
            None => break,
        }
    }
    if started {
        writeln!(out).map_err(|e| e.to_string())?;
    }
    Ok(0)
}

fn yes(args: &[String]) -> Res {
    let line = if args.is_empty() {
        "y\n".to_string()
    } else {
        args.join(" ") + "\n"
    };
    let block = line.repeat((4096 / line.len()).max(1));
    let mut out = io::stdout().lock();
    while out.write_all(block.as_bytes()).is_ok() {}
    Ok(1)
}

fn sha256sum(args: &[String]) -> Res {
    Ok(each_input("sha256sum", args, |path, r| {
        let mut h = Sha256::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = r.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        let hex: String = h.finalize().iter().map(|b| format!("{:02x}", b)).collect();
        println!("{}  {}", hex, path);
        Ok(())
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    fn run_sed(script: &str, input: &str) -> String {
        let mut res = Vec::new();
        let mut rules = parse_sed(script, false, &mut res).unwrap();
        let mut out = Vec::new();
        sed_stream(&mut input.as_bytes(), &mut rules, &res, false, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn sed_basics() {
        assert_eq!(run_sed("s/a/X/g", "banana\n"), "bXnXnX\n");
        assert_eq!(run_sed("s/\\(an\\)/[\\1]/2", "banana\n"), "ban[an]a\n");
        assert_eq!(run_sed("2,3d", "1\n2\n3\n4\n"), "1\n4\n");
        assert_eq!(run_sed("$a end", "1\n2\n"), "1\n2\nend\n");
        assert_eq!(run_sed("s|x*|-|g", "ab\n"), "-a-b-\n");
    }

    #[test]
    fn test_expr() {
        assert_eq!(test(&v(&["1", "-lt", "2", "-a", "a", "=", "a"])), Ok(0));
        assert_eq!(test(&v(&["!", "-z", ""])), Ok(1));
        assert_eq!(test(&v(&["!", "=", "!"])), Ok(0));
        assert_eq!(test(&v(&[])), Ok(1));
        assert!(test(&v(&["a", "-eq", "1"])).is_err());
    }

    #[test]
    fn ranges_and_sets() {
        assert_eq!(parse_ranges("2,4-").unwrap(), vec![(2, 2), (4, usize::MAX)]);
        assert!(parse_ranges("0").is_err());
        assert_eq!(tr_set("a-c"), vec!['a', 'b', 'c']);
        assert_eq!(tr_set("é-ê"), vec!['é', 'ê']);
    }

    #[test]
    fn escapes_make_bytes() {
        // Octal escapes are bytes: two of them make one UTF-8 character.
        assert_eq!(unescape_octal("caf\\303\\251\\n").0, "café\n");
        assert_eq!(unescape("caf\\0303\\0251").0, "café");
        assert_eq!(unescape("\\xc3\\xa9\\u00e9\\U0001F600").0, "éé😀");
        // A lone invalid byte survives as itself on the way out.
        assert_eq!(crate::unicode::to_bytes(&unescape_octal("\\377").0), b"\xff");
        assert_eq!(unescape("a\\cb"), ("a".to_string(), true));
    }
}
