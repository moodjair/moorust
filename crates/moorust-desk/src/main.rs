//! `desk`: the MooRust desktop. `desk` starts it; `desk term [CMD]` opens a terminal window.

mod addons;
mod admin;
mod apps;
mod browser;
mod calc;
mod chromium;
mod disks;
mod download;
mod media;
mod network;
mod bluetooth;
mod editor;
mod files;
mod find;
mod logs;
mod grid;
mod input;
mod installer;
mod light;
mod output;
mod panel;
mod pdf;
mod play;
mod printdlg;
mod server;
mod session;
mod settings;
mod store;
mod tasks;
mod screenshot;
mod term;
mod viewer;
mod warnings;

use moorust_desk::{app, canvas, clip, dialog, ipc, keys, rfb, ui};

use std::process::Command;

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `/bin/print` is a link to this program.
    if std::env::args().next().is_some_and(|a| a.rsplit('/').next() == Some("print")) {
        return moorust_desk::print::cli::run(&args);
    }
    match args.first().map(String::as_str) {
        Some("print") => moorust_desk::print::cli::run(&args[1..]),
        Some("cups-bridge") => moorust_desk::print::cups::bridge(args.get(1).map_or(".", String::as_str), args.get(2).map(String::as_str)),
        Some("print-dialog") => printdlg::run(&args[1..]),
        Some("term") => term::run(args.get(1).map(String::as_str)),
        Some("files") => app::run(&mut files::Files::new(args.get(1).map(String::as_str))),
        Some("edit") => app::run(&mut editor::Editor::new(args.get(1).map(String::as_str))),
        Some("calc") => app::run(&mut calc::Calc::default()),
        Some("download-helper") => download::helper(args.get(1).map_or(".", String::as_str)),
        Some("tasks") => app::run(&mut tasks::Tasks::new()),
        Some("kill") => tasks::kill_command(&args[1..]),
        Some("screenshot") => ipc::screenshot(),
        // Run for the user by the desktop: things it does from the panel and the desktop menu.
        Some("set-setting") if args.len() == 3 => settings::save_setting(&args[1], &args[2]),
        Some("new-folder") => files::new_folder_in_home(),
        Some("remote") => server::remote::command(&args[1..]),
        Some("open") => ipc::open_remote(&args[1..]),
        Some("save-png") => screenshot::save(&args[1..]),
        Some("network") => app::run(&mut network::Network::new()),
        Some("store") => app::run(&mut store::Store::new()),
        Some("play") => app::run(&mut play::Player::new(args.get(1).map(String::as_str))),
        Some("pdf") => app::run(&mut pdf::PdfViewer::new(args.get(1).map(String::as_str))),
        Some("view") => app::run(&mut viewer::Viewer::new(args.get(1).map(String::as_str))),
        Some("install") => app::run(&mut installer::Installer::new()),
        Some("disks") => app::run(&mut disks::Disks::new()),
        Some("logs") => app::run(&mut logs::Logs::new(args.get(1).map(String::as_str))),
        Some("settings") => app::run(&mut settings::Settings::new(args.get(1).map(String::as_str))),
        Some("browser") => browser::run(args.get(1).map(String::as_str), args.get(2).map(String::as_str)),
        Some("chromium") => chromium::run(chromium::Browser::Chromium, args.get(1).map(String::as_str)),
        Some("chrome") => chromium::run(chromium::Browser::Chrome, args.get(1).map(String::as_str)),
        Some("addon") => addons::command(&args[1..]),
        Some("app") => apps::run(&args[1..]),
        Some("-h" | "--help") => {
            println!("usage: desk [COMMAND...]   start the desktop, with a terminal window per COMMAND\n       desk files|edit|calc|settings|browser [PATH or URL]  open an application on it\n       desk chromium|chrome [URL]  open an add-on browser\n       desk addon install NAME | remove NAME  add-ons, as Software does\n       desk logs [NAME]  read the system logs (wifi, kernel, sshd, timers, a service...)\n       desk term [COMMAND]  open a terminal window on a running desktop\n       desk remote on|off|status|password [new]|disconnect  the remote screen (VNC, through ssh -L)\nLeave with the menu or Ctrl+Alt+Backspace.");
            Ok(())
        }
        _ => {
            // Drivers for keyboards, mice and virtual screens, where they are modules.
            for module in ["evdev", "psmouse", "virtio_gpu", "virtio_input", "hid_multitouch", "i2c_hid_acpi"] {
                let _ = Command::new("/bin/modprobe").arg(module).stderr(std::process::Stdio::null()).status();
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
            // Keep the desktop alive when an application eats all memory: the kernel then
            // kills the application rather than the screen (applications start at 0 again).
            let _ = std::fs::write("/proc/self/oom_score_adj", "-800");
            // `--boot` is how init starts the desktop: with the login screen.
            let boot = args.first().is_some_and(|a| a == "--boot");
            let console = Console::graphics();
            let result = server::run(if boot { &args[1..] } else { &args }, boot);
            drop(console);
            result
        }
    }
}

/// Keeps the text console from drawing over the desktop, and gives it back at the end.
struct Console(bool);

impl Console {
    fn graphics() -> Console {
        // KDSETMODE KD_GRAPHICS on the console we were started from.
        // SAFETY: plain integer argument.
        Console(unsafe { libc::ioctl(0, 0x4B3A as _, 1) } == 0)
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: as above, back to KD_TEXT.
            unsafe { libc::ioctl(0, 0x4B3A as _, 0) };
        }
    }
}

fn main() {
    if let Err(e) = run() {
        eprintln!("desk: {}", e);
        std::process::exit(1);
    }
}
