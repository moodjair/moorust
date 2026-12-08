use std::fs;
use std::io::{self, Write};

use rustix::process::{kill_process, Pid, Signal};

use crate::cmds::format_bytes;
use crate::term::{
    is_tty_stdin, read_key_timeout, term_size, truncate_pad, AltScreenGuard, Key, RawModeGuard,
};

struct ProcRow {
    pid: i32,
    ppid: i32,
    state: char,
    rss_kb: u64,
    ticks: u64,
    cmd: String,
}

fn read_cpu_totals() -> (u64, u64) {
    let Ok(stat) = fs::read_to_string("/proc/stat") else {
        return (0, 0);
    };
    let Some(first) = stat.lines().next() else {
        return (0, 0);
    };
    let nums: Vec<u64> = first
        .split_whitespace()
        .skip(1)
        .filter_map(|s| s.parse().ok())
        .collect();
    let total: u64 = nums.iter().sum();
    let idle = nums.get(3).copied().unwrap_or(0) + nums.get(4).copied().unwrap_or(0);
    (total, idle)
}

fn read_mem_kb() -> (u64, u64, u64) {
    let Ok(info) = fs::read_to_string("/proc/meminfo") else {
        return (0, 0, 0);
    };
    let mut total = 0u64;
    let mut avail = 0u64;
    let mut cached = 0u64;
    for line in info.lines() {
        let mut it = line.split_whitespace();
        let key = it.next().unwrap_or("");
        let val: u64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        match key {
            "MemTotal:" => total = val,
            "MemAvailable:" => avail = val,
            "Cached:" => cached = val,
            _ => {}
        }
    }
    let used = total.saturating_sub(avail);
    (total, used, cached)
}

fn read_uptime_load() -> String {
    let up = fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
        .unwrap_or(0.0) as u64;
    let load = fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let mut lp = load.split_whitespace();
    let l1 = lp.next().unwrap_or("0.00");
    let l5 = lp.next().unwrap_or("0.00");
    let l15 = lp.next().unwrap_or("0.00");
    format!(
        "Uptime: {:02}:{:02}:{:02}   Load avg: {} {} {}",
        up / 3600,
        (up % 3600) / 60,
        up % 60,
        l1,
        l5,
        l15
    )
}

fn read_net_summary() -> String {
    let Ok(dev) = fs::read_to_string("/proc/net/dev") else {
        return String::new();
    };
    let mut parts = Vec::new();
    for line in dev.lines().skip(2) {
        if let Some((iface, rest)) = line.split_once(':') {
            let cols: Vec<u64> = rest
                .split_whitespace()
                .filter_map(|v| v.parse().ok())
                .collect();
            if cols.len() >= 9 {
                parts.push(format!(
                    "{}: RX {} / TX {}",
                    iface.trim(),
                    format_bytes(cols[0]),
                    format_bytes(cols[8])
                ));
            }
        }
    }
    parts.join("   |   ")
}

fn read_processes() -> Vec<ProcRow> {
    let Ok(rd) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for e in rd.flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(format!("/proc/{}/stat", pid)) else {
            continue;
        };
        let (Some(lp), Some(rp)) = (stat.find('('), stat.rfind(')')) else {
            continue;
        };
        let comm = stat[lp + 1..rp].to_string();
        let f: Vec<&str> = stat[rp + 1..].split_whitespace().collect();
        let state = f.first().and_then(|s| s.chars().next()).unwrap_or('?');
        let ppid: i32 = f.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        let utime: u64 = f.get(11).and_then(|s| s.parse().ok()).unwrap_or(0);
        let stime: u64 = f.get(12).and_then(|s| s.parse().ok()).unwrap_or(0);
        let rss_pages: i64 = f.get(21).and_then(|s| s.parse().ok()).unwrap_or(0);

        let cmdline = fs::read(format!("/proc/{}/cmdline", pid))
            .ok()
            .and_then(|b| {
                if b.is_empty() {
                    None
                } else {
                    let s: Vec<String> = b
                        .split(|&c| c == 0)
                        .filter(|p| !p.is_empty())
                        .map(|p| String::from_utf8_lossy(p).into_owned())
                        .collect();
                    if s.is_empty() {
                        None
                    } else {
                        Some(s.join(" "))
                    }
                }
            })
            .unwrap_or_else(|| format!("[{}]", comm));

        rows.push(ProcRow {
            pid,
            ppid,
            state,
            rss_kb: (rss_pages.max(0) as u64) * 4,
            ticks: utime + stime,
            cmd: cmdline,
        });
    }

    // Put userland processes (with RSS > 0) first, then sort by ticks/pid
    rows.sort_by(|a, b| {
        (b.rss_kb > 0)
            .cmp(&(a.rss_kb > 0))
            .then_with(|| b.ticks.cmp(&a.ticks))
            .then_with(|| a.pid.cmp(&b.pid))
    });
    rows
}

fn render_bar(label: &str, pct: f64, detail: &str, width: usize) -> String {
    let bar_w = width.saturating_sub(32).clamp(10, 40);
    let filled = ((pct / 100.0) * (bar_w as f64)).round() as usize;
    let filled = filled.min(bar_w);
    let mut bar = String::with_capacity(bar_w);
    for i in 0..bar_w {
        bar.push(if i < filled { '|' } else { '.' });
    }
    format!(" {:<4} [\x1b[32m{}\x1b[0m] {:>5.1}%  {}", label, bar, pct, detail)
}

pub fn run_top() -> i32 {
    if !is_tty_stdin() {
        eprintln!("top: standard input is not a TTY");
        return 1;
    }
    let Ok(_raw) = RawModeGuard::acquire() else {
        eprintln!("top: failed to enter raw terminal mode");
        return 1;
    };
    let _alt = AltScreenGuard::enter();

    let mut prev_cpu = read_cpu_totals();
    let mut selected = 0usize;
    let mut scroll = 0usize;
    let mut status = String::from("Up/Down: Select   |   K: Kill (SIGTERM)   |   Q: Quit");

    loop {
        let (cols, rows) = term_size();
        let cur_cpu = read_cpu_totals();
        let d_tot = cur_cpu.0.saturating_sub(prev_cpu.0);
        let d_idle = cur_cpu.1.saturating_sub(prev_cpu.1);
        let cpu_pct = if d_tot > 0 {
            ((d_tot.saturating_sub(d_idle)) as f64 * 100.0) / (d_tot as f64)
        } else {
            0.0
        };
        prev_cpu = cur_cpu;

        let (mem_tot, mem_used, mem_cached) = read_mem_kb();
        let mem_pct = if mem_tot > 0 {
            (mem_used as f64 * 100.0) / (mem_tot as f64)
        } else {
            0.0
        };

        let procs = read_processes();
        if selected >= procs.len() {
            selected = procs.len().saturating_sub(1);
        }
        let table_h = rows.saturating_sub(7).max(1);
        if selected < scroll {
            scroll = selected;
        }
        if selected >= scroll + table_h {
            scroll = selected - table_h + 1;
        }

        let mut buf = String::with_capacity(cols * rows + 512);
        buf.push_str("\x1b[?25l\x1b[H");

        let hdr = format!("  MooRust Top 0.4   |   {}   |   Tasks: {}", read_uptime_load(), procs.len());
        buf.push_str("\x1b[7m");
        buf.push_str(&truncate_pad(&hdr, cols));
        buf.push_str("\x1b[0m\r\n");

        buf.push_str("\x1b[2K");
        buf.push_str(&render_bar("CPU", cpu_pct, "", cols));
        buf.push_str("\r\n\x1b[2K");
        let mem_detail = format!(
            "{} / {} (cached {})",
            format_bytes(mem_used * 1024),
            format_bytes(mem_tot * 1024),
            format_bytes(mem_cached * 1024)
        );
        buf.push_str(&render_bar("MEM", mem_pct, &mem_detail, cols));
        buf.push_str("\r\n\x1b[2K \x1b[36m");
        buf.push_str(&truncate_pad(&read_net_summary(), cols.saturating_sub(1)));
        buf.push_str("\x1b[0m\r\n");

        let col_hdr = format!(
            " {:>6} {:>6} {:^5} {:>9} {:>8}  {}",
            "PID", "PPID", "STATE", "RES", "TICKS", "COMMAND"
        );
        buf.push_str("\x1b[42;30m");
        buf.push_str(&truncate_pad(&col_hdr, cols));
        buf.push_str("\x1b[0m\r\n");

        for r in 0..table_h {
            let idx = scroll + r;
            buf.push_str("\x1b[2K");
            if let Some(p) = procs.get(idx) {
                let row_txt = format!(
                    " {:>6} {:>6} {:^5} {:>9} {:>8}  {}",
                    p.pid,
                    p.ppid,
                    p.state,
                    format_bytes(p.rss_kb * 1024),
                    p.ticks,
                    p.cmd
                );
                if idx == selected {
                    buf.push_str("\x1b[7m");
                    buf.push_str(&truncate_pad(&row_txt, cols));
                    buf.push_str("\x1b[0m");
                } else {
                    buf.push_str(&truncate_pad(&row_txt, cols));
                }
            }
            buf.push_str("\r\n");
        }

        buf.push_str("\x1b[2K\x1b[7m ");
        buf.push_str(&truncate_pad(&status, cols.saturating_sub(1)));
        buf.push_str("\x1b[0m");

        let mut out = io::stdout();
        let _ = out.write_all(buf.as_bytes());
        let _ = out.flush();

        if let Some(k) = read_key_timeout(1000) {
            match k {
                Key::Char('q') | Key::Char('Q') | Key::F(10) | Key::Esc | Key::Ctrl('c') => break,
                Key::Up => selected = selected.saturating_sub(1),
                Key::Down => {
                    if selected + 1 < procs.len() {
                        selected += 1;
                    }
                }
                Key::PageUp => selected = selected.saturating_sub(table_h),
                Key::PageDown => {
                    selected = (selected + table_h).min(procs.len().saturating_sub(1));
                }
                Key::Char('k') | Key::Char('K') | Key::F(9) => {
                    if let Some(p) = procs.get(selected) {
                        if p.pid <= 1 {
                            status = "Refusing to kill PID 1 (/init)!".to_string();
                        } else if let Some(pid) = Pid::from_raw(p.pid) {
                            match kill_process(pid, Signal::Term) {
                                Ok(()) => status = format!("Sent SIGTERM to PID {} ({})", p.pid, p.cmd),
                                Err(e) => status = format!("kill {}: {}", p.pid, e),
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    0
}
