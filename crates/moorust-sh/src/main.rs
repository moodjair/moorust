use std::env;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::process::{self, Command};

use rustix::system::{reboot, uname, RebootCommand};

fn cmd_ls(path: &str) {
    let target = if path.is_empty() { "." } else { path };
    match fs::read_dir(target) {
        Ok(entries) => {
            let mut names: Vec<String> = entries
                .filter_map(|e| e.ok())
                .map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                        format!("{}/", name)
                    } else {
                        name
                    }
                })
                .collect();
            names.sort();
            for name in names {
                println!("{}", name);
            }
        }
        Err(err) => eprintln!("ls: {}: {}", target, err),
    }
}

fn cmd_cat(path: &str) {
    if path.is_empty() {
        eprintln!("usage: cat <file>");
        return;
    }
    match fs::read_to_string(Path::new(path)) {
        Ok(contents) => print!("{}", contents),
        Err(err) => eprintln!("cat: {}: {}", path, err),
    }
}

fn cmd_ps() {
    let Ok(entries) = fs::read_dir("/proc") else {
        eprintln!("ps: /proc not mounted");
        return;
    };
    let mut pids: Vec<u32> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().to_string_lossy().parse::<u32>().ok())
        .collect();
    pids.sort_unstable();

    println!("{:>6}  {}", "PID", "COMM");
    for pid in pids {
        let comm = fs::read_to_string(format!("/proc/{}/comm", pid))
            .unwrap_or_else(|_| "?".to_string());
        println!("{:>6}  {}", pid, comm.trim());
    }
}

fn cmd_free() {
    match fs::read_to_string("/proc/meminfo") {
        Ok(s) => {
            for line in s.lines().take(5) {
                println!("{}", line);
            }
        }
        Err(e) => eprintln!("free: {}", e),
    }
}

fn cmd_uptime() {
    match fs::read_to_string("/proc/uptime") {
        Ok(s) => println!("uptime: {}s", s.split_whitespace().next().unwrap_or("?")),
        Err(e) => eprintln!("uptime: {}", e),
    }
}

fn run_external(cmd: &str, args: &[&str]) -> i32 {
    let candidate = if cmd.contains('/') {
        cmd.to_string()
    } else {
        let bin_path = format!("/bin/{}", cmd);
        if Path::new(&bin_path).exists() {
            bin_path
        } else {
            cmd.to_string()
        }
    };

    match Command::new(&candidate).args(args).status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(e) => {
            eprintln!("sh: {}: {}", cmd, e);
            127
        }
    }
}

fn eval_line(line: &str) -> Option<i32> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.is_empty() {
        return None;
    }
    let cmd = parts[0];
    let args = &parts[1..];

    match cmd {
        "help" => {
            println!("MooRust Shell (pure Rust) built-ins:");
            println!("  help, uname, ps, free, uptime, mounts, ls [dir], cat <file>");
            println!("  pwd, cd <dir>, echo [...], exit, reboot, poweroff");
            println!("Network tools:");
            println!("  ping [-c N] <host>   ICMP echo test");
            println!("  dns <domain>         DNS IPv4 lookup (/etc/resolv.conf)");
            println!("  http <url>           Plain HTTP GET connectivity check");
            println!("  netctl <dhcp|addr|route|up|add>");
            None
        }
        "uname" => {
            let info = uname();
            println!(
                "{} {} {} {}",
                info.sysname().to_string_lossy(),
                info.nodename().to_string_lossy(),
                info.release().to_string_lossy(),
                info.machine().to_string_lossy()
            );
            None
        }
        "ls" => {
            cmd_ls(args.first().copied().unwrap_or(""));
            None
        }
        "cat" => {
            for a in args {
                cmd_cat(a);
            }
            if args.is_empty() {
                cmd_cat("");
            }
            None
        }
        "mounts" => {
            cmd_cat("/proc/mounts");
            None
        }
        "ps" => {
            cmd_ps();
            None
        }
        "free" => {
            cmd_free();
            None
        }
        "uptime" => {
            cmd_uptime();
            None
        }
        "pwd" => {
            match env::current_dir() {
                Ok(p) => println!("{}", p.display()),
                Err(e) => eprintln!("pwd: {}", e),
            }
            None
        }
        "cd" => {
            let target = args.first().copied().unwrap_or("/");
            if let Err(e) = env::set_current_dir(target) {
                eprintln!("cd: {}: {}", target, e);
            }
            None
        }
        "echo" => {
            println!("{}", args.join(" "));
            None
        }
        "exit" => Some(0),
        "reboot" => {
            rustix::fs::sync();
            let _ = reboot(RebootCommand::Restart);
            Some(0)
        }
        "poweroff" | "halt" => {
            rustix::fs::sync();
            let _ = reboot(RebootCommand::PowerOff);
            Some(0)
        }
        _ => {
            run_external(cmd, args);
            None
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("-c") {
        let cmdline = args[1..].join(" ");
        for part in cmdline.split(';') {
            if let Some(code) = eval_line(part.trim()) {
                process::exit(code);
            }
        }
        process::exit(0);
    }

    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut line = String::new();

    loop {
        print!("moorust# ");
        let _ = stdout.flush();
        line.clear();
        match stdin.lock().read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                if let Some(code) = eval_line(line.trim()) {
                    process::exit(code);
                }
            }
            Err(_) => break,
        }
    }
}
