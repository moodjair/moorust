use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::cmds::{copy_recursive, format_bytes, move_path, remove_path};
use crate::nano::run_nano;
use crate::term::{
    is_tty_stdin, read_key_timeout, term_size, truncate_pad, AltScreenGuard, Key, RawModeGuard,
};

#[derive(Clone)]
struct FileEntry {
    name: String,
    is_dir: bool,
    size: u64,
}

struct Panel {
    cwd: PathBuf,
    entries: Vec<FileEntry>,
    selected: usize,
    scroll: usize,
}

impl Panel {
    fn new(start: PathBuf) -> Self {
        let mut p = Self {
            cwd: start,
            entries: Vec::new(),
            selected: 0,
            scroll: 0,
        };
        p.reload();
        p
    }

    fn reload(&mut self) {
        let mut dirs = Vec::new();
        let mut files = Vec::new();

        if self.cwd.parent().is_some() {
            dirs.push(FileEntry {
                name: "..".to_string(),
                is_dir: true,
                size: 0,
            });
        }

        if let Ok(rd) = fs::read_dir(&self.cwd) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let meta = fs::metadata(e.path()).ok();
                let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
                let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                let item = FileEntry { name, is_dir, size };
                if is_dir {
                    dirs.push(item);
                } else {
                    files.push(item);
                }
            }
        }

        dirs.sort_by(|a, b| {
            if a.name == ".." {
                std::cmp::Ordering::Less
            } else if b.name == ".." {
                std::cmp::Ordering::Greater
            } else {
                a.name.cmp(&b.name)
            }
        });
        files.sort_by(|a, b| a.name.cmp(&b.name));
        dirs.extend(files);
        self.entries = dirs;
        if self.selected >= self.entries.len() {
            self.selected = self.entries.len().saturating_sub(1);
        }
    }

    fn current(&self) -> Option<&FileEntry> {
        self.entries.get(self.selected)
    }

    fn current_path(&self) -> Option<PathBuf> {
        let entry = self.current()?;
        if entry.name == ".." {
            self.cwd.parent().map(|p| p.to_path_buf())
        } else {
            Some(self.cwd.join(&entry.name))
        }
    }

    fn adjust_scroll(&mut self, height: usize) {
        if height == 0 {
            return;
        }
        if self.selected < self.scroll {
            self.scroll = self.selected;
        }
        if self.selected >= self.scroll + height {
            self.scroll = self.selected - height + 1;
        }
    }
}

fn prompt_bottom(label: &str, initial: &str) -> Option<String> {
    let (cols, rows) = term_size();
    let mut val = initial.to_string();
    loop {
        let mut out = io::stdout();
        let line = format!(" {}: {}", label, val);
        let _ = write!(
            out,
            "\x1b[{};1H\x1b[2K\x1b[44;97m{}\x1b[0m\x1b[?25h",
            rows - 1,
            truncate_pad(&line, cols)
        );
        let _ = out.flush();
        if let Some(k) = read_key_timeout(-1) {
            match k {
                Key::Enter => return Some(val),
                Key::Esc | Key::Ctrl('c') => return None,
                Key::Backspace => {
                    val.pop();
                }
                Key::Char(c) => val.push(c),
                _ => {}
            }
        }
    }
}

fn view_file(path: &Path) {
    let content = match fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) => format!("Error reading {}: {}", path.display(), e),
    };
    let lines: Vec<&str> = content.lines().collect();
    let mut top = 0usize;

    loop {
        let (cols, rows) = term_size();
        let body_h = rows.saturating_sub(2).max(1);
        let mut buf = String::with_capacity(cols * rows + 128);
        buf.push_str("\x1b[?25l\x1b[H\x1b[44;97m");
        let hdr = format!(
            " View: {}  ({} lines) ",
            path.display(),
            lines.len()
        );
        buf.push_str(&truncate_pad(&hdr, cols));
        buf.push_str("\x1b[0m\r\n");

        for r in 0..body_h {
            buf.push_str("\x1b[2K");
            if let Some(line) = lines.get(top + r) {
                buf.push_str(&truncate_pad(line, cols));
            }
            buf.push_str("\r\n");
        }

        buf.push_str("\x1b[2K\x1b[7m");
        buf.push_str(&truncate_pad(
            " Up/Down/PgUp/PgDn Scroll   |   Q / Esc / F3 / F10 Close Viewer",
            cols,
        ));
        buf.push_str("\x1b[0m");

        let mut out = io::stdout();
        let _ = out.write_all(buf.as_bytes());
        let _ = out.flush();

        if let Some(k) = read_key_timeout(-1) {
            match k {
                Key::Esc | Key::Char('q') | Key::Char('Q') | Key::F(3) | Key::F(10) => break,
                Key::Up => top = top.saturating_sub(1),
                Key::Down => {
                    if top + body_h < lines.len() {
                        top += 1;
                    }
                }
                Key::PageUp => top = top.saturating_sub(body_h),
                Key::PageDown => {
                    if top + body_h < lines.len() {
                        top = (top + body_h).min(lines.len().saturating_sub(body_h));
                    }
                }
                Key::Home => top = 0,
                Key::End => top = lines.len().saturating_sub(body_h),
                _ => {}
            }
        }
    }
}

fn format_panel_row(entry: &FileEntry, inner_w: usize) -> String {
    let size_col = if entry.is_dir {
        "<DIR>".to_string()
    } else {
        format_bytes(entry.size)
    };
    let prefix = if entry.is_dir { "/" } else { " " };
    let name_w = inner_w.saturating_sub(9).max(1);
    let label = format!("{}{}", prefix, entry.name);
    format!("{} {:>8}", truncate_pad(&label, name_w), size_col)
}

pub fn run_mc(initial_dir: Option<&str>) -> i32 {
    if !is_tty_stdin() {
        eprintln!("mc: standard input is not a TTY");
        return 1;
    }

    let start_left = initial_dir
        .and_then(|p| fs::canonicalize(p).ok())
        .or_else(|| env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("/"));
    let start_right = PathBuf::from("/");

    let mut panels = [Panel::new(start_left), Panel::new(start_right)];
    let mut active = 0usize;
    let mut status =
        String::from("Tab: Switch Pane | Enter: Open | F3/v: View | F4/e: Edit | F10/q: Quit");

    let Ok(_raw) = RawModeGuard::acquire() else {
        eprintln!("mc: failed to enter raw terminal mode");
        return 1;
    };
    let _alt = AltScreenGuard::enter();

    loop {
        let (cols, rows) = term_size();
        let left_w = cols / 2;
        let right_w = cols.saturating_sub(left_w);
        let list_h = rows.saturating_sub(5).max(1);

        panels[0].adjust_scroll(list_h);
        panels[1].adjust_scroll(list_h);

        let mut buf = String::with_capacity(cols * rows + 512);
        buf.push_str("\x1b[?25l\x1b[H");

        // Top menu bar
        buf.push_str("\x1b[46;30m");
        buf.push_str(&truncate_pad(
            "  MooRust Commander (mc) 0.4   |   Pure-Rust Dual-Pane File Manager",
            cols,
        ));
        buf.push_str("\x1b[0m\r\n");

        // Panel headers
        let l_hdr = format!(" {} ", panels[0].cwd.display());
        let r_hdr = format!(" {} ", panels[1].cwd.display());
        if active == 0 {
            buf.push_str("\x1b[47;30m");
        } else {
            buf.push_str("\x1b[44;97m");
        }
        buf.push_str(&truncate_pad(&l_hdr, left_w));
        if active == 1 {
            buf.push_str("\x1b[47;30m");
        } else {
            buf.push_str("\x1b[44;97m");
        }
        buf.push_str(&truncate_pad(&r_hdr, right_w));
        buf.push_str("\x1b[0m\r\n");

        // Panel body rows
        let l_in = left_w.saturating_sub(2).max(1);
        let r_in = right_w.saturating_sub(2).max(1);

        for r in 0..list_h {
            // Left cell
            let li = panels[0].scroll + r;
            let l_sel = active == 0 && li == panels[0].selected;
            buf.push_str("\x1b[44;97m│");
            if let Some(ent) = panels[0].entries.get(li) {
                if l_sel {
                    buf.push_str("\x1b[46;30m");
                } else if ent.is_dir {
                    buf.push_str("\x1b[44;97;1m");
                } else {
                    buf.push_str("\x1b[44;37m");
                }
                buf.push_str(&truncate_pad(&format_panel_row(ent, l_in), l_in));
            } else {
                buf.push_str(&" ".repeat(l_in));
            }
            buf.push_str("\x1b[0m\x1b[44;97m│");

            // Right cell
            let ri = panels[1].scroll + r;
            let r_sel = active == 1 && ri == panels[1].selected;
            buf.push_str("│");
            if let Some(ent) = panels[1].entries.get(ri) {
                if r_sel {
                    buf.push_str("\x1b[46;30m");
                } else if ent.is_dir {
                    buf.push_str("\x1b[44;97;1m");
                } else {
                    buf.push_str("\x1b[44;37m");
                }
                buf.push_str(&truncate_pad(&format_panel_row(ent, r_in), r_in));
            } else {
                buf.push_str(&" ".repeat(r_in));
            }
            buf.push_str("\x1b[0m\x1b[44;97m│\x1b[0m\r\n");
        }

        // Divider / selected file info
        let sel_info = panels[active]
            .current()
            .map(|e| {
                format!(
                    " Selected: {} ({})",
                    e.name,
                    if e.is_dir {
                        "directory".to_string()
                    } else {
                        format_bytes(e.size)
                    }
                )
            })
            .unwrap_or_default();
        buf.push_str("\x1b[44;93m");
        buf.push_str(&truncate_pad(&sel_info, cols));
        buf.push_str("\x1b[0m\r\n");

        // Status line
        buf.push_str("\x1b[2K ");
        buf.push_str(&truncate_pad(&status, cols.saturating_sub(1)));
        buf.push_str("\r\n");

        // Function key bar
        let fbar = " F3/v View  F4/e Edit  F5/c Copy  F6/m Move  F7/k Mkdir  F8/d Del  F10/q Quit";
        buf.push_str("\x1b[2K\x1b[46;30m");
        buf.push_str(&truncate_pad(fbar, cols));
        buf.push_str("\x1b[0m");

        let mut out = io::stdout();
        let _ = out.write_all(buf.as_bytes());
        let _ = out.flush();

        let Some(key) = read_key_timeout(-1) else {
            continue;
        };

        match key {
            Key::F(10) | Key::Char('q') | Key::Char('0') | Key::Ctrl('q') | Key::Ctrl('c') => break,
            Key::Tab => active = 1 - active,
            Key::Up => {
                panels[active].selected = panels[active].selected.saturating_sub(1);
            }
            Key::Down => {
                let max = panels[active].entries.len().saturating_sub(1);
                if panels[active].selected < max {
                    panels[active].selected += 1;
                }
            }
            Key::PageUp => {
                panels[active].selected = panels[active].selected.saturating_sub(list_h);
            }
            Key::PageDown => {
                let max = panels[active].entries.len().saturating_sub(1);
                panels[active].selected = (panels[active].selected + list_h).min(max);
            }
            Key::Home => panels[active].selected = 0,
            Key::End => {
                panels[active].selected = panels[active].entries.len().saturating_sub(1);
            }
            Key::Enter => {
                if let Some(ent) = panels[active].current().cloned() {
                    if ent.is_dir {
                        let next_dir = if ent.name == ".." {
                            panels[active]
                                .cwd
                                .parent()
                                .map(|p| p.to_path_buf())
                                .unwrap_or_else(|| PathBuf::from("/"))
                        } else {
                            panels[active].cwd.join(&ent.name)
                        };
                        panels[active].cwd =
                            fs::canonicalize(&next_dir).unwrap_or(next_dir);
                        panels[active].selected = 0;
                        panels[active].scroll = 0;
                        panels[active].reload();
                    } else if let Some(p) = panels[active].current_path() {
                        view_file(&p);
                    }
                }
            }
            Key::Backspace => {
                if let Some(parent) = panels[active].cwd.parent().map(|p| p.to_path_buf()) {
                    panels[active].cwd = parent;
                    panels[active].selected = 0;
                    panels[active].scroll = 0;
                    panels[active].reload();
                }
            }
            Key::F(3) | Key::Char('v') | Key::Char('3') => {
                if let Some(ent) = panels[active].current() {
                    if !ent.is_dir {
                        if let Some(p) = panels[active].current_path() {
                            view_file(&p);
                        }
                    }
                }
            }
            Key::F(4) | Key::Char('e') | Key::Char('4') => {
                if let Some(ent) = panels[active].current() {
                    if !ent.is_dir {
                        if let Some(p) = panels[active].current_path() {
                            let s = p.to_string_lossy().into_owned();
                            drop(_raw);
                            run_nano(Some(&s));
                            let _ = io::stdout().write_all(b"\x1b[?1049h");
                            let _ = io::stdout().flush();
                            // Re-enter raw mode for mc
                            return run_mc(Some(&panels[active].cwd.to_string_lossy()));
                        }
                    }
                }
            }
            Key::F(5) | Key::Char('c') | Key::Char('5') => {
                if let Some(ent) = panels[active].current().cloned() {
                    if ent.name != ".." {
                        let src = panels[active].cwd.join(&ent.name);
                        let other_dst = panels[1 - active].cwd.join(&ent.name);
                        if let Some(dst_str) =
                            prompt_bottom("Copy to", &other_dst.to_string_lossy())
                        {
                            match copy_recursive(&src, Path::new(dst_str.trim())) {
                                Ok(()) => status = format!("Copied {} -> {}", ent.name, dst_str),
                                Err(e) => status = format!("Copy failed: {}", e),
                            }
                            panels[0].reload();
                            panels[1].reload();
                        }
                    }
                }
            }
            Key::F(6) | Key::Char('m') | Key::Char('6') => {
                if let Some(ent) = panels[active].current().cloned() {
                    if ent.name != ".." {
                        let src = panels[active].cwd.join(&ent.name);
                        let other_dst = panels[1 - active].cwd.join(&ent.name);
                        if let Some(dst_str) =
                            prompt_bottom("Move/Rename to", &other_dst.to_string_lossy())
                        {
                            match move_path(&src, Path::new(dst_str.trim())) {
                                Ok(()) => status = format!("Moved {} -> {}", ent.name, dst_str),
                                Err(e) => status = format!("Move failed: {}", e),
                            }
                            panels[0].reload();
                            panels[1].reload();
                        }
                    }
                }
            }
            Key::F(7) | Key::Char('k') | Key::Char('7') => {
                if let Some(name) = prompt_bottom("Create directory", "") {
                    let trimmed = name.trim();
                    if !trimmed.is_empty() {
                        let target = panels[active].cwd.join(trimmed);
                        match fs::create_dir_all(&target) {
                            Ok(()) => status = format!("Created {}", target.display()),
                            Err(e) => status = format!("Mkdir failed: {}", e),
                        }
                        panels[0].reload();
                        panels[1].reload();
                    }
                }
            }
            Key::F(8) | Key::Char('d') | Key::Char('8') | Key::Delete => {
                if let Some(ent) = panels[active].current().cloned() {
                    if ent.name != ".." {
                        let target = panels[active].cwd.join(&ent.name);
                        let prompt = format!("Delete '{}' ? (type yes)", ent.name);
                        if let Some(ans) = prompt_bottom(&prompt, "") {
                            if ans.trim().eq_ignore_ascii_case("yes")
                                || ans.trim().eq_ignore_ascii_case("y")
                            {
                                match remove_path(&target, true, false) {
                                    Ok(()) => status = format!("Deleted {}", ent.name),
                                    Err(e) => status = format!("Delete failed: {}", e),
                                }
                                panels[0].reload();
                                panels[1].reload();
                            } else {
                                status = "Delete cancelled.".to_string();
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let _ = env::set_current_dir(&panels[active].cwd);
    0
}
