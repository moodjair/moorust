//! Who is using the desktop: the login screen, starting applications as that account, and
//! the requests applications send back.

use std::os::unix::fs::{chown, PermissionsExt};
use std::os::unix::net::UnixDatagram;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};

use moorust_users::{self as users, User};

use crate::canvas::{glyph_w, Canvas};
use crate::ui::{self, Rect};

pub const SOCKET: &str = "/run/desk/wayland-0";
/// The applications that may be asked for.
pub const APPS: [&str; 18] = ["term", "files", "edit", "calc", "settings", "browser", "chromium", "chrome", "app", "view", "store", "tasks", "network", "play", "pdf", "disks", "logs", "install"];

pub struct Session {
    pub user: User,
    pub requests: UnixDatagram,
    runtime: String,
}

impl Session {
    /// Prepare the account's runtime directory and give it the desktop's sockets.
    pub fn open(user: User) -> Result<Session, String> {
        let e = |e: std::io::Error| e.to_string();
        let runtime = format!("/run/user/{}", user.uid);
        let _ = std::fs::remove_dir_all(&runtime);
        std::fs::create_dir_all(&runtime).map_err(e)?;
        let socket = format!("{}/desk.sock", runtime);
        let requests = UnixDatagram::bind(&socket).map_err(e)?;
        requests.set_nonblocking(true).map_err(e)?;
        for path in [runtime.as_str(), &socket, SOCKET] {
            chown(path, Some(user.uid), Some(user.gid)).map_err(e)?;
        }
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).map_err(e)?;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).map_err(e)?;
        std::fs::set_permissions(SOCKET, std::fs::Permissions::from_mode(0o600)).map_err(e)?;
        let _ = std::fs::create_dir_all(&user.home);
        // Whoever sits at the machine may use its speakers.
        give_sound(user.uid, user.gid);
        // For `who` and `last`; the desktop process lives as long as the session.
        users::sessions::start(&user.name, "seat0", "-", std::process::id());
        Ok(Session { user, requests, runtime })
    }

    /// Start `desk ARGS` for this account. The browsers start as root, because they have to
    /// set up their own view of the file system, and drop their rights themselves.
    pub fn launch(&self, args: &[&str]) -> std::io::Result<Child> {
        self.command(args).spawn()
    }

    /// `desk ARGS` set up for this account, not yet started.
    pub fn command(&self, args: &[&str]) -> Command {
        let u = &self.user;
        let mut c = Command::new("/proc/self/exe");
        c.args(args)
            .env("WAYLAND_DISPLAY", SOCKET)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("HOME", &u.home)
            .env("USER", &u.name)
            .env("LOGNAME", &u.name)
            .env("PATH", "/bin:/data/bin:/data/dev/bin:/usr/bin")
            // Applications and what they start (terminals, bundles) use UTF-8 text.
            .env("LANG", "C.UTF-8")
            .current_dir(&u.home);
        // The desktop protects itself from the OOM killer; its applications are ordinary.
        // SAFETY: only async-signal-safe calls (open, write, close) between fork and exec.
        unsafe {
            c.pre_exec(|| {
                let fd = libc::open(c"/proc/self/oom_score_adj".as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
                if fd >= 0 {
                    libc::write(fd, b"0".as_ptr().cast(), 1);
                    libc::close(fd);
                }
                Ok(())
            });
        }
        if args.first().is_some_and(|a| ["browser", "chromium", "chrome", "app"].contains(a)) {
            c.env("DESK_UID", u.uid.to_string()).env("DESK_GID", u.gid.to_string());
        } else if u.uid != 0 {
            let (uid, gid) = (u.uid, u.gid);
            // SAFETY: only async-signal-safe calls between fork and exec.
            unsafe {
                c.pre_exec(move || {
                    if libc::setgroups(0, std::ptr::null()) != 0 || libc::setgid(gid) != 0 || libc::setuid(uid) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        c
    }
}

/// Hand the sound devices to an account (root again at logout).
pub fn give_sound(uid: u32, gid: u32) {
    // The same for sound over Bluetooth: `bt daemon` lets this account play.
    let _ = std::fs::write("/run/sound.user", format!("{}\n", uid));
    for device in std::fs::read_dir("/dev/snd").into_iter().flatten().flatten() {
        let _ = chown(device.path(), Some(uid), Some(gid));
    }
}

/// What the login screen was asked to do.
pub enum Choice {
    None,
    Login(User),
    Restart,
    ShutDown,
    Console,
}

#[derive(Default)]
pub struct Greeter {
    users: Vec<User>,
    chosen: usize,
    password: String,
    message: String,
    /// The screen lock of one account: only its password, and no way round it.
    lock: bool,
}

const BOX_W: i32 = 360;

impl Greeter {
    pub fn new() -> Greeter {
        Greeter { users: users::all(), ..Greeter::default() }
    }

    pub fn lock(user: User) -> Greeter {
        Greeter { users: vec![user], lock: true, ..Greeter::default() }
    }

    fn buttons(&self) -> &'static [&'static str] {
        if self.lock {
            &["Restart", "Shut down"]
        } else {
            &["Restart", "Shut down", "Text console"]
        }
    }

    fn layout(&self, screen: (i32, i32)) -> (Rect, Vec<Rect>, Rect, Rect, Vec<Rect>) {
        let rows = self.users.len().min(6) as i32;
        let h = 240 + rows * 32;
        let b = Rect { x: (screen.0 - BOX_W) / 2, y: (screen.1 - h) / 2, w: BOX_W, h };
        let names = (0..rows).map(|i| Rect { x: b.x + 24, y: b.y + 114 + i * 32, w: BOX_W - 48, h: 28 }).collect();
        let field = Rect { x: b.x + 24, y: b.y + 126 + rows * 32, w: BOX_W - 48, h: 28 };
        let enter = Rect { x: b.x + 24, y: field.y + 40, w: BOX_W - 48, h: 30 };
        let mut at = 16;
        let power = self
            .buttons()
            .iter()
            .map(|l| {
                let r = Rect { x: at, y: screen.1 - 40, w: crate::canvas::text_width(l) + 24, h: 26 };
                at += r.w + 8;
                r
            })
            .collect();
        (b, names, field, enter, power)
    }

    pub fn draw(&self, c: &mut Canvas) {
        let (b, names, field, enter, power) = self.layout((c.w, c.h));
        c.shadow(b.x, b.y, b.w, b.h, 18);
        c.round(b.x - 1, b.y - 1, b.w + 2, b.h + 2, 11, ui::BORDER);
        c.round(b.x, b.y, b.w, b.h, 10, 0x2f2f2f);
        // The chosen account's picture: its first letter on a green disc.
        let name = self.users.get(self.chosen).map_or("?", |u| u.name.as_str());
        let (cx, cy) = (b.x + b.w / 2, b.y + 46);
        c.circle(cx, cy, 30, 0x6f8a5a);
        c.circle(cx, cy, 28, ui::ACCENT);
        c.glyph(cx - glyph_w() / 2, cy - 8, name.chars().next().unwrap_or('?').to_ascii_uppercase(), 0xffffff, true);
        let heading = if self.lock { format!("{} (locked)", name) } else { "Welcome to MooRust".to_string() };
        c.text(b.x + (b.w - heading.chars().count() as i32 * glyph_w()) / 2, b.y + 86, &heading, ui::TEXT);
        let first = self.chosen.saturating_sub(5);
        for (r, (i, u)) in names.into_iter().zip(self.users.iter().enumerate().skip(first)) {
            ui::button(c, r, &u.name, if i == self.chosen { ui::ACCENT } else { ui::BUTTON });
        }
        c.round(field.x, field.y, field.w, field.h, 4, ui::ACCENT);
        c.round(field.x + 1, field.y + 1, field.w - 2, field.h - 2, 3, ui::FIELD);
        let stars: String = "*".repeat(self.password.chars().count().min(40));
        let shown = if self.password.is_empty() { "Password".to_string() } else { format!("{}_", stars) };
        c.text(field.x + 8, field.y + 6, &shown, if self.password.is_empty() { ui::DIM } else { ui::TEXT });
        ui::button(c, enter, if self.lock { "Unlock" } else { "Log in" }, ui::ACCENT);
        c.text(b.x + 24, enter.y + 40, &ui::clip(&self.message, ((b.w - 48) / glyph_w()) as usize), 0xe88a8a);
        for (r, label) in power.into_iter().zip(self.buttons()) {
            c.shadow(r.x, r.y, r.w, r.h, 4);
            ui::button(c, r, label, 0x2f2f2f);
        }
    }

    fn login(&mut self) -> Choice {
        let Some(user) = self.users.get(self.chosen).cloned() else { return Choice::None };
        let password = std::mem::take(&mut self.password);
        // Root without a password is open, as the console is. Other accounts need one.
        let open = user.uid == 0 && !users::has_password(&user.name);
        if open || users::verify(&user.name, &password) {
            return Choice::Login(user);
        }
        self.message = if users::has_password(&user.name) { "wrong password".into() } else { format!("set one first: passwd {}", user.name) };
        Choice::None
    }

    /// A key, as the bytes a terminal would get.
    pub fn key(&mut self, bytes: &[u8]) -> Choice {
        match bytes {
            [b'\r'] => return self.login(),
            [b'\t'] | b"\x1b[B" => self.chosen = (self.chosen + 1) % self.users.len().max(1),
            b"\x1b[A" => self.chosen = (self.chosen + self.users.len().max(1) - 1) % self.users.len().max(1),
            [0x7f] => {
                self.password.pop();
            }
            [0x1b] => self.password.clear(),
            [b] if (32..127).contains(b) && self.password.len() < 128 => self.password.push(*b as char),
            _ => {}
        }
        Choice::None
    }

    pub fn click(&mut self, screen: (i32, i32), x: i32, y: i32) -> Choice {
        let (_, names, _, enter, power) = self.layout(screen);
        let first = self.chosen.saturating_sub(5);
        if let Some(i) = names.iter().position(|r| r.has(x, y)) {
            self.chosen = first + i;
            self.message.clear();
        } else if enter.has(x, y) {
            return self.login();
        } else if let Some(i) = power.iter().position(|r| r.has(x, y)) {
            return match i {
                0 => Choice::Restart,
                1 => Choice::ShutDown,
                _ => Choice::Console,
            };
        }
        Choice::None
    }
}
