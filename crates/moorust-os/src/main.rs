//! `moorust`: install the system to a disk, and update it with a way back.

mod disk;
mod gpt;
mod install;
mod slots;

const USAGE: &str = "usage:
  moorust install DISK [--serial] [--from DIR|BUNDLE] [--yes]   ERASES the disk
  moorust update BUNDLE|- [--reboot]     install a new version in the unused slot
  moorust status
  moorust rollback                       boot the other slot from now on";

fn main() {
    // SAFETY: restoring the default disposition before any other thread exists.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest = args.get(1..).unwrap_or(&[]);
    let result = match args.first().map(String::as_str) {
        Some("install") => install::run(rest),
        Some("update") => slots::update(rest),
        Some("status") => slots::status(),
        Some("rollback") => slots::rollback(),
        // Run by init at boot.
        Some("confirm") => slots::confirm(),
        _ => Err(USAGE.into()),
    };
    if let Err(e) = result {
        eprintln!("moorust: {}", e);
        std::process::exit(1);
    }
}
