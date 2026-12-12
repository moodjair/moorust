//! `moorust`: install the system to a disk, and update it with a way back.

mod gateway;
mod apk;
mod autobackup;
mod backup;
mod dev;
mod disk;
mod diskmgr;
mod fsck;
mod gpt;
mod crypt;
mod curl;
mod install;
mod pkg;
mod slots;
mod updater;
mod usb;

const USAGE: &str = "usage:
  moorust install DISK [--serial] [--from DIR|BUNDLE] [--yes]   ERASES the disk
          [--hostname NAME]  the new system's computer name
          [--user NAME --password-stdin]  its first account (administrator); the password is the first line of stdin, needs --yes
          [--data DISK2]     keep files and settings on a second disk
          [--keep-data]      reinstall the system, leave files and settings as they are
  moorust update BUNDLE|URL|- [--reboot] install a signed new version in the unused slot
  moorust update check|apply|source [..]  look for, fetch and install from the configured source
  moorust usb-data [DISK] [--yes]        live USB: use the free space for persistent data
  moorust pkg list|install|remove|info  extra programs (rg, fd, bat, ...)
  moorust dev install|claude|agy|status  Python, git, Node.js, Claude Code, Antigravity CLI
  moorust toolchain install go|rust      Go or Rust (Alpine packages, checked) in /data/dev
  moorust backup FILE                    save accounts, settings and personal files (encrypted once a key exists)
  moorust restore FILE [--passphrase-stdin]   put them back
  moorust autobackup status|run|list|verify|restore|set   scheduled backups to a stick or folder
  moorust disk format DEVICE ext4|fat32 [LABEL] --yes   ERASES a stick or partition
  moorust swap [status]                  swap in use, zram compression
  moorust swap zram 50%|2G|off           compressed swap in RAM (default 50%, at most 8 GB)
  moorust swap file 2G [PATH]|off        a swap file on the persistent disk (/data/swapfile)
  moorust fsck [DEVICE]                  read-only health check of an ext4 superblock
  moorust status
  moorust rollback                       boot the other slot from now on
  moorust health                         would an update be kept like this (SSH, address, router)";

fn main() {
    // SAFETY: restoring the default disposition before any other thread exists.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    // Also run as `curl` through a link to this program.
    let name = std::env::args().next().unwrap_or_default();
    if name.rsplit('/').next() == Some("curl") {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if let Err(e) = curl::run(&args) {
            eprintln!("{}", e.strip_prefix("curl: ").map_or(e.clone(), |m| format!("curl: {}", m)));
            std::process::exit(1);
        }
        return;
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest = args.get(1..).unwrap_or(&[]);
    let result = match args.first().map(String::as_str) {
        Some("install") => install::run(rest),
        Some("backup") => backup::backup(rest),
        Some("restore") => backup::restore(rest),
        Some("autobackup") => autobackup::run(rest),
        Some("update") => match rest.first().map(String::as_str) {
            Some("check") => updater::check(&rest[1..]),
            Some("apply") => updater::apply(&rest[1..]),
            Some("source") => updater::source(&rest[1..]),
            _ => slots::update(rest),
        },
        Some("pkg") => pkg::run(rest),
        Some("dev") => dev::run(rest),
        Some("toolchain") => dev::run_toolchain(rest),
        Some("curl") => curl::run(rest),
        Some("disk") => diskmgr::run(rest),
        Some("swap") => moorust_health::swap::command(rest),
        Some("fsck") => fsck::run(rest),
        Some("status") => slots::status(),
        Some("usb-data") => usb::run(rest),
        Some("rollback") => slots::rollback(),
        // What decides whether an update is kept, checked now.
        Some("health") => slots::health(),
        // Run by init at boot.
        Some("confirm") => slots::confirm(),
        _ => Err(USAGE.into()),
    };
    if let Err(e) = result {
        eprintln!("moorust: {}", e);
        std::process::exit(1);
    }
}
