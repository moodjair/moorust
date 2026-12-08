use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use rustix::fs::{open, statvfs, Mode, OFlags};

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1}G", b / GB)
    } else if b >= MB {
        format!("{:.1}M", b / MB)
    } else if b >= KB {
        format!("{:.1}K", b / KB)
    } else {
        format!("{}B", bytes)
    }
}

fn format_mode(mode: u32, is_dir: bool, is_symlink: bool) -> String {
    let ftype = if is_symlink {
        'l'
    } else if is_dir {
        'd'
    } else {
        '-'
    };
    let bit = |mask: u32, ch: char| if mode & mask != 0 { ch } else { '-' };
    format!(
        "{}{}{}{}{}{}{}{}{}{}",
        ftype,
        bit(0o400, 'r'),
        bit(0o200, 'w'),
        bit(0o100, 'x'),
        bit(0o040, 'r'),
        bit(0o020, 'w'),
        bit(0o010, 'x'),
        bit(0o004, 'r'),
        bit(0o002, 'w'),
        bit(0o001, 'x')
    )
}

pub fn cmd_ls(args: &[&str]) {
    let mut long = false;
    let mut show_all = false;
    let mut targets = Vec::new();

    for &a in args {
        if let Some(flags) = a.strip_prefix('-') {
            for c in flags.chars() {
                match c {
                    'l' => long = true,
                    'a' => show_all = true,
                    _ => {}
                }
            }
        } else {
            targets.push(a);
        }
    }
    if targets.is_empty() {
        targets.push(".");
    }

    for target in targets {
        let p = Path::new(target);
        if p.is_file() {
            if let Ok(meta) = fs::symlink_metadata(p) {
                if long {
                    let mode = format_mode(
                        meta.permissions().mode(),
                        meta.is_dir(),
                        meta.file_type().is_symlink(),
                    );
                    println!("{} {:>8}  {}", mode, format_bytes(meta.len()), target);
                } else {
                    println!("{}", target);
                }
            }
            continue;
        }

        match fs::read_dir(p) {
            Ok(entries) => {
                let mut items: Vec<(String, Option<fs::Metadata>)> = entries
                    .flatten()
                    .filter_map(|e| {
                        let name = e.file_name().to_string_lossy().into_owned();
                        if !show_all && name.starts_with('.') {
                            return None;
                        }
                        let meta = fs::symlink_metadata(e.path()).ok();
                        Some((name, meta))
                    })
                    .collect();
                items.sort_by(|a, b| a.0.cmp(&b.0));

                for (name, meta) in items {
                    let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
                    let is_sym = meta
                        .as_ref()
                        .map(|m| m.file_type().is_symlink())
                        .unwrap_or(false);
                    let display = if is_dir {
                        format!("{}/", name)
                    } else if is_sym {
                        format!("{}@", name)
                    } else {
                        name
                    };
                    if long {
                        let mode_num = meta
                            .as_ref()
                            .map(|m| m.permissions().mode())
                            .unwrap_or(0o644);
                        let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                        println!(
                            "{} {:>8}  {}",
                            format_mode(mode_num, is_dir, is_sym),
                            format_bytes(len),
                            display
                        );
                    } else {
                        println!("{}", display);
                    }
                }
            }
            Err(err) => eprintln!("ls: {}: {}", target, err),
        }
    }
}

pub fn cmd_cat(args: &[&str]) {
    if args.is_empty() {
        eprintln!("usage: cat <file...>");
        return;
    }
    for &path in args {
        match fs::read_to_string(Path::new(path)) {
            Ok(contents) => print!("{}", contents),
            Err(err) => eprintln!("cat: {}: {}", path, err),
        }
    }
}

pub fn cmd_mkdir(args: &[&str]) {
    let mut parents = false;
    let mut dirs = Vec::new();
    for &a in args {
        if a == "-p" {
            parents = true;
        } else {
            dirs.push(a);
        }
    }
    if dirs.is_empty() {
        eprintln!("usage: mkdir [-p] <dir...>");
        return;
    }
    for d in dirs {
        let res = if parents {
            fs::create_dir_all(d)
        } else {
            fs::create_dir(d)
        };
        if let Err(e) = res {
            eprintln!("mkdir: {}: {}", d, e);
        }
    }
}

pub fn cmd_touch(args: &[&str]) {
    if args.is_empty() {
        eprintln!("usage: touch <file...>");
        return;
    }
    for &f in args {
        if let Err(e) = OpenOptions::new().create(true).append(true).open(f) {
            eprintln!("touch: {}: {}", f, e);
        }
    }
}

pub fn remove_path(p: &Path, recursive: bool, force: bool) -> io::Result<()> {
    match fs::symlink_metadata(p) {
        Ok(meta) => {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                if recursive {
                    fs::remove_dir_all(p)
                } else {
                    fs::remove_dir(p)
                }
            } else {
                fs::remove_file(p)
            }
        }
        Err(_) if force => Ok(()),
        Err(e) => Err(e),
    }
}

pub fn cmd_rm(args: &[&str]) {
    let mut recursive = false;
    let mut force = false;
    let mut paths = Vec::new();

    for &a in args {
        if let Some(flags) = a.strip_prefix('-') {
            for c in flags.chars() {
                match c {
                    'r' | 'R' => recursive = true,
                    'f' => force = true,
                    _ => {}
                }
            }
        } else {
            paths.push(a);
        }
    }
    if paths.is_empty() {
        if !force {
            eprintln!("usage: rm [-rf] <path...>");
        }
        return;
    }
    for p in paths {
        if p == "/" {
            eprintln!("rm: refusing to remove '/'");
            continue;
        }
        if let Err(e) = remove_path(Path::new(p), recursive, force) {
            eprintln!("rm: {}: {}", p, e);
        }
    }
}

pub fn copy_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    let meta = fs::metadata(src)?;
    if meta.is_dir() {
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let child_dst = dst.join(entry.file_name());
            copy_recursive(&entry.path(), &child_dst)?;
        }
        Ok(())
    } else {
        let final_dst: PathBuf = if dst.is_dir() {
            match src.file_name() {
                Some(name) => dst.join(name),
                None => dst.to_path_buf(),
            }
        } else {
            dst.to_path_buf()
        };
        fs::copy(src, final_dst).map(|_| ())
    }
}

pub fn cmd_cp(args: &[&str]) {
    let mut recursive = false;
    let mut pos = Vec::new();
    for &a in args {
        if a == "-r" || a == "-R" {
            recursive = true;
        } else {
            pos.push(a);
        }
    }
    if pos.len() != 2 {
        eprintln!("usage: cp [-r] <src> <dst>");
        return;
    }
    let src = Path::new(pos[0]);
    let dst = Path::new(pos[1]);
    if src.is_dir() && !recursive {
        eprintln!("cp: -r not specified; omitting directory '{}'", pos[0]);
        return;
    }
    if let Err(e) = copy_recursive(src, dst) {
        eprintln!("cp: {} -> {}: {}", pos[0], pos[1], e);
    }
}

pub fn move_path(src: &Path, dst: &Path) -> io::Result<()> {
    let final_dst = if dst.is_dir() {
        match src.file_name() {
            Some(name) => dst.join(name),
            None => dst.to_path_buf(),
        }
    } else {
        dst.to_path_buf()
    };
    match fs::rename(src, &final_dst) {
        Ok(()) => Ok(()),
        Err(_) => {
            copy_recursive(src, &final_dst)?;
            remove_path(src, true, false)
        }
    }
}

pub fn cmd_mv(args: &[&str]) {
    if args.len() != 2 {
        eprintln!("usage: mv <src> <dst>");
        return;
    }
    if let Err(e) = move_path(Path::new(args[0]), Path::new(args[1])) {
        eprintln!("mv: {} -> {}: {}", args[0], args[1], e);
    }
}

pub fn cmd_grep(args: &[&str]) {
    let mut ignore_case = false;
    let mut show_line_no = false;
    let mut pos = Vec::new();

    for &a in args {
        if let Some(flags) = a.strip_prefix('-') {
            for c in flags.chars() {
                match c {
                    'i' => ignore_case = true,
                    'n' => show_line_no = true,
                    _ => {}
                }
            }
        } else {
            pos.push(a);
        }
    }
    if pos.len() < 2 {
        eprintln!("usage: grep [-in] <pattern> <file...>");
        return;
    }
    let pat = if ignore_case {
        pos[0].to_lowercase()
    } else {
        pos[0].to_string()
    };
    let files = &pos[1..];
    let multi = files.len() > 1;

    for &f in files {
        match fs::read_to_string(f) {
            Ok(text) => {
                for (idx, line) in text.lines().enumerate() {
                    let hay = if ignore_case {
                        line.to_lowercase()
                    } else {
                        line.to_string()
                    };
                    if hay.contains(&pat) {
                        match (multi, show_line_no) {
                            (true, true) => println!("{}:{}:{}", f, idx + 1, line),
                            (true, false) => println!("{}:{}", f, line),
                            (false, true) => println!("{}:{}", idx + 1, line),
                            (false, false) => println!("{}", line),
                        }
                    }
                }
            }
            Err(e) => eprintln!("grep: {}: {}", f, e),
        }
    }
}

pub fn cmd_df() {
    let Ok(mounts) = fs::read_to_string("/proc/mounts") else {
        eprintln!("df: /proc/mounts unavailable");
        return;
    };
    println!(
        "{:<12} {:<10} {:>9} {:>9} {:>9} {:>5} {}",
        "FILESYSTEM", "TYPE", "SIZE", "USED", "AVAIL", "USE%", "MOUNTED ON"
    );
    for line in mounts.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 3 {
            continue;
        }
        let (src, target, fstype) = (cols[0], cols[1], cols[2]);
        if matches!(fstype, "proc" | "sysfs" | "devpts") {
            continue;
        }
        if let Ok(st) = statvfs(target) {
            let bsize = st.f_frsize;
            let total = st.f_blocks.saturating_mul(bsize);
            if total == 0 {
                continue;
            }
            let avail = st.f_bavail.saturating_mul(bsize);
            let free = st.f_bfree.saturating_mul(bsize);
            let used = total.saturating_sub(free);
            let pct = (used * 100) / total;
            println!(
                "{:<12} {:<10} {:>9} {:>9} {:>9} {:>4}% {}",
                src,
                fstype,
                format_bytes(total),
                format_bytes(used),
                format_bytes(avail),
                pct,
                target
            );
        }
    }
}

pub fn cmd_dmesg(args: &[&str]) {
    let tail_count: Option<usize> = if args.first() == Some(&"-n") {
        args.get(1).and_then(|s| s.parse().ok())
    } else {
        None
    };

    let fd = match open("/dev/kmsg", OFlags::RDONLY | OFlags::NONBLOCK, Mode::empty()) {
        Ok(fd) => fd,
        Err(e) => {
            eprintln!("dmesg: open /dev/kmsg: {}", e);
            return;
        }
    };
    let mut file = fs::File::from(fd);
    let mut records = Vec::new();
    let mut buf = [0u8; 8192];

    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let rec = String::from_utf8_lossy(&buf[..n]);
                if let Some(first_line) = rec.lines().next() {
                    if let Some((hdr, msg)) = first_line.split_once(';') {
                        let usec: u64 = hdr
                            .split(',')
                            .nth(2)
                            .and_then(|t| t.parse().ok())
                            .unwrap_or(0);
                        records.push(format!(
                            "[{:>5}.{:06}] {}",
                            usec / 1_000_000,
                            usec % 1_000_000,
                            msg
                        ));
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(_) => break,
        }
    }

    let start = match tail_count {
        Some(n) if records.len() > n => records.len() - n,
        _ => 0,
    };
    for line in &records[start..] {
        println!("{}", line);
    }
}

pub fn cmd_ps() {
    let Ok(entries) = fs::read_dir("/proc") else {
        eprintln!("ps: /proc not mounted");
        return;
    };
    let mut pids: Vec<u32> = entries
        .flatten()
        .filter_map(|e| e.file_name().to_string_lossy().parse::<u32>().ok())
        .collect();
    pids.sort_unstable();

    println!("{:>6} {:<5} {:>8}  {}", "PID", "STATE", "RSS", "COMM");
    for pid in pids {
        let stat = fs::read_to_string(format!("/proc/{}/stat", pid)).unwrap_or_default();
        let (comm, state, rss_kb) = parse_proc_stat(&stat);
        println!(
            "{:>6} {:<5} {:>8}  {}",
            pid,
            state,
            format_bytes(rss_kb * 1024),
            comm
        );
    }
}

pub fn parse_proc_stat(stat: &str) -> (String, char, u64) {
    let Some(lpar) = stat.find('(') else {
        return ("?".to_string(), '?', 0);
    };
    let Some(rpar) = stat.rfind(')') else {
        return ("?".to_string(), '?', 0);
    };
    let comm = stat[lpar + 1..rpar].to_string();
    let fields: Vec<&str> = stat[rpar + 1..].split_whitespace().collect();
    let state = fields
        .first()
        .and_then(|s| s.chars().next())
        .unwrap_or('?');
    let rss_pages: i64 = fields.get(21).and_then(|s| s.parse().ok()).unwrap_or(0);
    let rss_kb = (rss_pages.max(0) as u64) * 4;
    (comm, state, rss_kb)
}

pub fn cmd_free() {
    match fs::read_to_string("/proc/meminfo") {
        Ok(s) => {
            for line in s.lines().take(5) {
                println!("{}", line);
            }
        }
        Err(e) => eprintln!("free: {}", e),
    }
}

pub fn cmd_uptime() {
    match fs::read_to_string("/proc/uptime") {
        Ok(s) => {
            let secs: f64 = s
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.0);
            let total = secs as u64;
            println!(
                "up {}h {:02}m {:02}s",
                total / 3600,
                (total % 3600) / 60,
                total % 60
            );
        }
        Err(e) => eprintln!("uptime: {}", e),
    }
}
