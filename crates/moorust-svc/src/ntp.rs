//! The time service: keeps the clock right using the shared SNTP client (`moorust-ntp`).

use std::fs;
use std::thread;
use std::time::Duration;

use moorust_ntp::{configured_servers, sync as sync_with};

const STATUS: &str = "/run/ntp.status";

fn sync(servers: &[String]) -> Result<String, String> {
    let reply = sync_with(servers, true)?;
    let message = format!("synchronised with {} (offset {:+.3} s)", reply.server, reply.offset);
    let _ = fs::write(STATUS, format!("{}\n", message));
    Ok(message)
}

/// Background task of the supervisor: retry until it works, then once an hour.
pub fn keep_synchronised() {
    loop {
        let wait = match sync(&configured_servers()) {
            Ok(_) => 3600,
            Err(e) => {
                let _ = fs::write(STATUS, format!("not synchronised: {}\n", e));
                30
            }
        };
        thread::sleep(Duration::from_secs(wait));
    }
}

pub fn command(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        None | Some("status") => {
            print!("{}", fs::read_to_string(STATUS).unwrap_or_else(|_| "not synchronised yet\n".into()));
            Ok(())
        }
        Some("sync") => {
            let chosen = match args.get(1) {
                Some(s) => vec![s.clone()],
                None => configured_servers(),
            };
            println!("ntp: {}", sync(&chosen)?);
            Ok(())
        }
        _ => Err("usage: ntp [status] | ntp sync [server[:port]]".into()),
    }
}
