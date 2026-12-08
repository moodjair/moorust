use std::fs;
use std::io::{self, BufRead, Write};
use std::path::Path;

use crate::term::{is_tty_stdin, read_key_timeout, Key, RawModeGuard};

const BUILTINS: &[&str] = &[
    "cat", "cd", "clear", "cp", "df", "dmesg", "echo", "exit", "free", "grep", "halt", "help",
    "ls", "mc", "mkdir", "mounts", "mv", "nano", "poweroff", "ps", "pwd", "reboot", "rm", "top",
    "touch", "uname", "uptime",
];

pub enum ReadOutcome {
    Line(String),
    Eof,
}

fn complete_token(buf: &str, cursor: usize) -> Option<(usize, usize, Vec<String>)> {
    let before = &buf[..cursor];
    let tok_start = before
        .rfind(char::is_whitespace)
        .map(|i| i + 1)
        .unwrap_or(0);
    let token = &before[tok_start..];
    let is_first_word = before[..tok_start].trim().is_empty();

    let mut matches = Vec::new();

    if is_first_word && !token.contains('/') {
        for &b in BUILTINS {
            if b.starts_with(token) {
                matches.push(format!("{} ", b));
            }
        }
        if let Ok(entries) = fs::read_dir("/bin") {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with(token) {
                    let cand = format!("{} ", name);
                    if !matches.contains(&cand) {
                        matches.push(cand);
                    }
                }
            }
        }
    }

    // Path completion
    let (dir_part, prefix) = match token.rfind('/') {
        Some(idx) => (&token[..=idx], &token[idx + 1..]),
        None => ("", token),
    };
    let search_dir = if dir_part.is_empty() { "." } else { dir_part };
    if let Ok(entries) = fs::read_dir(Path::new(search_dir)) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') && !prefix.starts_with('.') {
                continue;
            }
            if name.starts_with(prefix) {
                let is_dir = fs::metadata(e.path()).map(|m| m.is_dir()).unwrap_or(false);
                let suffix = if is_dir { "/" } else { " " };
                let cand = format!("{}{}{}", dir_part, name, suffix);
                if !matches.contains(&cand) {
                    matches.push(cand);
                }
            }
        }
    }

    matches.sort();
    if matches.is_empty() {
        None
    } else {
        Some((tok_start, cursor, matches))
    }
}

fn common_prefix(items: &[String]) -> String {
    let Some(first) = items.first() else {
        return String::new();
    };
    let mut prefix_len = first.len();
    for item in &items[1..] {
        prefix_len = first
            .chars()
            .zip(item.chars())
            .take_while(|(a, b)| a == b)
            .map(|(a, _)| a.len_utf8())
            .sum::<usize>()
            .min(prefix_len);
    }
    first[..prefix_len].to_string()
}

fn redraw_prompt(prompt: &str, buf: &str, cursor: usize) {
    let mut out = io::stdout();
    let chars_after = buf[cursor..].chars().count();
    let _ = write!(out, "\r\x1b[2K{}{}", prompt, buf);
    if chars_after > 0 {
        let _ = write!(out, "\x1b[{}D", chars_after);
    }
    let _ = out.flush();
}

pub fn read_command_line(prompt: &str, history: &mut Vec<String>) -> ReadOutcome {
    if !is_tty_stdin() {
        let mut out = io::stdout();
        let _ = write!(out, "{}", prompt);
        let _ = out.flush();
        let mut line = String::new();
        return match io::stdin().lock().read_line(&mut line) {
            Ok(0) | Err(_) => ReadOutcome::Eof,
            Ok(_) => ReadOutcome::Line(line),
        };
    }

    let Ok(_guard) = RawModeGuard::acquire() else {
        return ReadOutcome::Eof;
    };

    let mut buf = String::new();
    let mut cursor: usize = 0;
    let mut hist_idx: usize = history.len();
    let mut saved_draft = String::new();

    redraw_prompt(prompt, &buf, cursor);

    loop {
        let Some(key) = read_key_timeout(-1) else {
            continue;
        };
        match key {
            Key::Enter => {
                let mut out = io::stdout();
                let _ = write!(out, "\r\n");
                let _ = out.flush();
                let trimmed = buf.trim().to_string();
                if !trimmed.is_empty() && history.last() != Some(&trimmed) {
                    if history.len() >= 100 {
                        history.remove(0);
                    }
                    history.push(trimmed);
                }
                return ReadOutcome::Line(buf);
            }
            Key::Ctrl('c') => {
                let mut out = io::stdout();
                let _ = write!(out, "^C\r\n");
                let _ = out.flush();
                buf.clear();
                cursor = 0;
                hist_idx = history.len();
                redraw_prompt(prompt, &buf, cursor);
            }
            Key::Ctrl('d') => {
                if buf.is_empty() {
                    let mut out = io::stdout();
                    let _ = write!(out, "\r\n");
                    let _ = out.flush();
                    return ReadOutcome::Eof;
                }
            }
            Key::Ctrl('l') => {
                let mut out = io::stdout();
                let _ = write!(out, "\x1b[2J\x1b[H");
                let _ = out.flush();
                redraw_prompt(prompt, &buf, cursor);
            }
            Key::Ctrl('a') | Key::Home => {
                cursor = 0;
                redraw_prompt(prompt, &buf, cursor);
            }
            Key::Ctrl('e') | Key::End => {
                cursor = buf.len();
                redraw_prompt(prompt, &buf, cursor);
            }
            Key::Ctrl('u') => {
                buf.drain(..cursor);
                cursor = 0;
                redraw_prompt(prompt, &buf, cursor);
            }
            Key::Ctrl('w') => {
                if cursor > 0 {
                    let trimmed_len = buf[..cursor].trim_end().len();
                    let start = buf[..trimmed_len]
                        .rfind(char::is_whitespace)
                        .map(|i| i + 1)
                        .unwrap_or(0);
                    buf.drain(start..cursor);
                    cursor = start;
                    redraw_prompt(prompt, &buf, cursor);
                }
            }
            Key::Backspace => {
                if cursor > 0 {
                    let prev = buf[..cursor]
                        .char_indices()
                        .last()
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                    buf.drain(prev..cursor);
                    cursor = prev;
                    redraw_prompt(prompt, &buf, cursor);
                }
            }
            Key::Delete => {
                if cursor < buf.len() {
                    let next = buf[cursor..]
                        .chars()
                        .next()
                        .map(|c| cursor + c.len_utf8())
                        .unwrap_or(cursor);
                    buf.drain(cursor..next);
                    redraw_prompt(prompt, &buf, cursor);
                }
            }
            Key::Left => {
                if cursor > 0 {
                    cursor = buf[..cursor]
                        .char_indices()
                        .last()
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                    redraw_prompt(prompt, &buf, cursor);
                }
            }
            Key::Right => {
                if cursor < buf.len() {
                    cursor = buf[cursor..]
                        .chars()
                        .next()
                        .map(|c| cursor + c.len_utf8())
                        .unwrap_or(cursor);
                    redraw_prompt(prompt, &buf, cursor);
                }
            }
            Key::Up => {
                if hist_idx > 0 {
                    if hist_idx == history.len() {
                        saved_draft = buf.clone();
                    }
                    hist_idx -= 1;
                    buf = history[hist_idx].clone();
                    cursor = buf.len();
                    redraw_prompt(prompt, &buf, cursor);
                }
            }
            Key::Down => {
                if hist_idx < history.len() {
                    hist_idx += 1;
                    if hist_idx == history.len() {
                        buf = saved_draft.clone();
                    } else {
                        buf = history[hist_idx].clone();
                    }
                    cursor = buf.len();
                    redraw_prompt(prompt, &buf, cursor);
                }
            }
            Key::Tab => {
                if let Some((start, end, cands)) = complete_token(&buf, cursor) {
                    if cands.len() == 1 {
                        buf.replace_range(start..end, &cands[0]);
                        cursor = start + cands[0].len();
                        redraw_prompt(prompt, &buf, cursor);
                    } else {
                        let lcp = common_prefix(&cands);
                        if lcp.len() > end - start {
                            buf.replace_range(start..end, &lcp);
                            cursor = start + lcp.len();
                        } else {
                            let mut out = io::stdout();
                            let _ = write!(out, "\r\n");
                            for c in &cands {
                                let _ = write!(out, "{}  ", c.trim());
                            }
                            let _ = write!(out, "\r\n");
                            let _ = out.flush();
                        }
                        redraw_prompt(prompt, &buf, cursor);
                    }
                }
            }
            Key::Char(ch) => {
                buf.insert(cursor, ch);
                cursor += ch.len_utf8();
                redraw_prompt(prompt, &buf, cursor);
            }
            _ => {}
        }
    }
}
