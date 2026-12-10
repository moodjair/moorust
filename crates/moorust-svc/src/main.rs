//! Multi-call binary: `service` (control), `svcd` (supervisor) and `ntp` (time sync).

mod disk;
mod metrics;
mod ntp;
mod schedule;
mod service;
mod supervisor;

use std::path::Path;

fn main() {
    // Die quietly when a pipeline reader exits early (`service logs x | head`).
    // SAFETY: restoring the default disposition before any other thread exists.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let mut args = std::env::args();
    let name = args.next().unwrap_or_default();
    let name = Path::new(&name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("service");
    let mut args: Vec<String> = args.collect();
    // `svc <tool> ...` also works.
    let tool = match name {
        "svc" if !args.is_empty() => args.remove(0),
        other => other.to_string(),
    };
    let result = match tool.as_str() {
        "svcd" => supervisor::run(),
        "ntp" => ntp::command(&args),
        // Check disk space now (svcd also does it every minute).
        "disk" => disk::command(),
        "metrics" => {
            print!("{}", metrics::render_prometheus());
            Ok(())
        }
        _ => service::command(&args),
    };
    if let Err(e) = result {
        eprintln!("{}: {}", tool, e);
        std::process::exit(1);
    }
}
