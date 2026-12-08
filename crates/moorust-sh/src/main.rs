mod cmds;
mod line_edit;
mod mc;
mod nano;
mod term;
mod top;

use std::env;
use std::io::{self, Write};
use std::path::Path;
use std::process::{self, Command};

use rustix::system::{reboot, uname, RebootCommand};

use line_edit::{read_command_line, ReadOutcome};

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
            println!("MooRust OS v0.4.0 — Pure-Rust CLI & TUI Suite");
            println!("Core CLI:");
            println!("  ls [-la] [dir]   cat <file>       mkdir [-p] <dir>  touch <file>");
            println!("  cp [-r] <s> <d>  mv <src> <dst>   rm [-rf] <path>   grep [-in] <pat> <f>");
            println!("  df, mounts       ps, free, uptime dmesg [-n N]      uname, pwd, cd, clear");
            println!("TUI Apps:");
            println!("  nano [file]      Full-screen text editor (^S save, ^X exit)");
            println!("  mc [dir]         Dual-pane file manager (Tab switch, F3 view, F4 edit)");
            println!("  top / htop       Live CPU, RAM, network & process monitor");
            println!("Networking:");
            println!("  ping [-c N] <h>  dns <domain>     http <url>        netctl <dhcp|addr|route>");
            println!("  telnet <h> [p]   nc [-z] <h> <p>  ssh [-p P] [user@]host [cmd]");
            println!("Session / Power:");
            println!("  exit, reboot, poweroff");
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
            cmds::cmd_ls(args);
            None
        }
        "cat" => {
            cmds::cmd_cat(args);
            None
        }
        "mkdir" => {
            cmds::cmd_mkdir(args);
            None
        }
        "touch" => {
            cmds::cmd_touch(args);
            None
        }
        "rm" => {
            cmds::cmd_rm(args);
            None
        }
        "cp" => {
            cmds::cmd_cp(args);
            None
        }
        "mv" => {
            cmds::cmd_mv(args);
            None
        }
        "grep" => {
            cmds::cmd_grep(args);
            None
        }
        "df" => {
            cmds::cmd_df();
            None
        }
        "dmesg" => {
            cmds::cmd_dmesg(args);
            None
        }
        "mounts" => {
            cmds::cmd_cat(&["/proc/mounts"]);
            None
        }
        "ps" => {
            cmds::cmd_ps();
            None
        }
        "free" => {
            cmds::cmd_free();
            None
        }
        "uptime" => {
            cmds::cmd_uptime();
            None
        }
        "clear" => {
            print!("\x1b[2J\x1b[H");
            let _ = io::stdout().flush();
            None
        }
        "nano" | "edit" => {
            nano::run_nano(args.first().copied());
            None
        }
        "mc" => {
            mc::run_mc(args.first().copied());
            None
        }
        "top" | "htop" => {
            top::run_top();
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
    let raw_args: Vec<String> = env::args().collect();
    let prog = raw_args
        .first()
        .and_then(|p| Path::new(p).file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("sh");
    let args: Vec<String> = raw_args.iter().skip(1).cloned().collect();

    // Multi-call TUI dispatch (/bin/nano, /bin/edit, /bin/mc, /bin/top, /bin/htop)
    match prog {
        "nano" | "edit" => process::exit(nano::run_nano(args.first().map(String::as_str))),
        "mc" => process::exit(mc::run_mc(args.first().map(String::as_str))),
        "top" | "htop" => process::exit(top::run_top()),
        _ => {}
    }

    if args.first().map(String::as_str) == Some("-c") {
        let cmdline = args[1..].join(" ");
        for part in cmdline.split(';') {
            if let Some(code) = eval_line(part.trim()) {
                process::exit(code);
            }
        }
        process::exit(0);
    }

    let mut history: Vec<String> = Vec::new();
    loop {
        let cwd = env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "/".to_string());
        let prompt = format!("moorust:{}# ", cwd);

        match read_command_line(&prompt, &mut history) {
            ReadOutcome::Eof => break,
            ReadOutcome::Line(line) => {
                if let Some(code) = eval_line(line.trim()) {
                    process::exit(code);
                }
            }
        }
    }
}
