mod applets;
mod cmds;
mod fbview;
mod help_pages;
mod line_edit;
mod mc;
mod motd;
mod nano;
mod pager;
mod regex;
mod remote;
mod shell;
mod subshell;
mod syntax;
mod term;
mod top;
mod ui;
mod unicode;
mod vi;
mod viewer;

use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process;

use line_edit::{read_command_line, ReadOutcome};
use shell::{ParseErr, Shell};

pub fn print_help() {
    println!("MooRust shell — POSIX-style: | > >> < 2>&1 && || ; & $VAR $(cmd) $((1+2)) globs");
    println!("               if / for / while / case / functions / aliases / scripts");
    println!();
    println!("Built-ins: {}", shell::stateful_builtins().join(" "));
    println!();
    println!("Commands:");
    for row in applets::APPLETS.chunks(10) {
        println!("  {}", row.join(" "));
    }
    println!();
    println!("Network:  ifconfig ip route netstat ss arp ping traceroute nslookup wget");
    println!("          telnet nc ssh ssh-keygen scp sftp  (see `netctl help`)");
    println!("Develop:  moorust dev install (python3 pip git node npm bash)");
    println!("          moorust dev claude (Claude Code)  moorust dev agy (Antigravity CLI)");
    println!();
    println!("help COMMAND shows details (also: man COMMAND)");
}

fn interactive(sh: &mut Shell) -> i32 {
    shell::catch_sigint();
    sh.init_login();
    let mut pending = String::new();
    while sh.exit_requested().is_none() {
        sh.reap_jobs();
        // The hostname may have changed since the shell started.
        let host = rustix::system::uname().nodename().to_string_lossy().into_owned();
        sh.set_var("HOSTNAME", host);
        let prompt = sh.prompt(!pending.is_empty());
        let mut history = std::mem::take(&mut sh.history);
        let outcome = read_command_line(&prompt, &mut history);
        sh.history = history;
        match outcome {
            ReadOutcome::Eof => break,
            ReadOutcome::Interrupted => {
                pending.clear();
                sh.status = 130;
            }
            ReadOutcome::Line(line) => {
                pending.push_str(line.trim_end_matches('\n'));
                pending.push('\n');
                if matches!(sh.parse(&pending), Err(ParseErr::Incomplete)) {
                    continue;
                }
                sh.clear_interrupt();
                sh.run_str(&std::mem::take(&mut pending));
                sh.clear_interrupt();
                let _ = io::stdout().flush();
            }
        }
    }
    sh.exit_requested().unwrap_or(sh.status)
}

fn shell_main(args: &[String]) -> i32 {
    let mut i = 0;
    let mut command = false;
    let mut login = false;
    let mut flags = Vec::new();
    while let Some(a) = args.get(i).filter(|a| a.len() > 1 && a.starts_with('-')) {
        i += 1;
        match a.as_str() {
            "--" => break,
            "-c" => command = true,
            "-l" | "--login" => login = true,
            "-i" => {}
            other => flags.push(other.to_string()),
        }
        if command {
            break;
        }
    }
    let rest = &args[i..];
    let source = if command {
        let Some((cmd, params)) = rest.split_first() else {
            eprintln!("sh: -c: option requires an argument");
            return 2;
        };
        Some((cmd.clone(), params.first().cloned(), params.iter().skip(1).cloned().collect()))
    } else if let Some((file, params)) = rest.split_first() {
        match fs::read_to_string(file) {
            Ok(text) => Some((text, Some(file.clone()), params.to_vec())),
            Err(e) => {
                eprintln!("sh: {}: {}", file, e);
                return 127;
            }
        }
    } else if !term::is_tty_stdin() {
        let mut text = String::new();
        if io::stdin().read_to_string(&mut text).is_err() {
            return 1;
        }
        Some((text, None, Vec::new()))
    } else {
        None
    };

    let mut sh = Shell::new(source.is_none());
    for f in flags {
        sh.run_str(&format!("set {}", f));
    }
    let status = match source {
        Some((text, argv0, params)) => {
            if let Some(a) = argv0 {
                sh.argv0 = a;
            }
            sh.positional = params;
            let st = sh.run_str(&text);
            sh.exit_requested().unwrap_or(st)
        }
        None => {
            if login && term::is_tty_stdin() {
                motd::show();
            }
            interactive(&mut sh)
        }
    };
    sh.run_exit_trap();
    status
}

fn main() {
    // Rust ignores SIGPIPE by default; shell tools must die quietly in `cmd | head`.
    // SAFETY: restoring the default disposition at startup.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    // Arguments may be file names that are not valid UTF-8; keep their bytes.
    let mut args = env::args_os().map(|a| unicode::from_os(&a));
    let argv0 = args.next().unwrap_or_default();
    let args: Vec<String> = args.collect();
    let name = Path::new(&argv0)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("sh");

    let status = applets::run(name, &args).unwrap_or_else(|| shell_main(&args));
    let _ = io::stdout().flush();
    process::exit(status);
}
