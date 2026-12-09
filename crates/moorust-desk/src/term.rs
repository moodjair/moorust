//! `desk term [COMMAND]`: a terminal window, a Wayland client of the desktop.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use wayland_client::protocol::{wl_buffer, wl_compositor, wl_keyboard, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

use crate::canvas::{glyph_w, Canvas, GLYPH_H};
use crate::grid::{Grid, BG};

const COLS: usize = 80;
const ROWS: usize = 25;
const PAD: i32 = 4;

#[derive(Default)]
struct State {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm: Option<xdg_wm_base::XdgWmBase>,
    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    configured: bool,
    closed: bool,
    /// The compositor has let go of our one buffer.
    free: bool,
    typed: Vec<u8>,
    mods: u32,
    locked: u32,
    held: Option<(u32, Instant)>,
    app_cursor: bool,
}

/// What a key sends to the program, on a US keyboard.
pub fn bytes_for(code: u32, mods: u32, locked: u32, app_cursor: bool) -> Vec<u8> {
    let (shift, ctrl, alt) = (mods & 1 != 0, mods & 4 != 0, mods & 8 != 0);
    let special: Option<&str> = match code {
        1 => Some("\x1b"),
        14 => Some("\x7f"),
        15 => Some(if shift { "\x1b[Z" } else { "\t" }),
        28 | 96 => Some("\r"),
        103 => Some(if app_cursor { "\x1bOA" } else { "\x1b[A" }),
        108 => Some(if app_cursor { "\x1bOB" } else { "\x1b[B" }),
        106 => Some(if app_cursor { "\x1bOC" } else { "\x1b[C" }),
        105 => Some(if app_cursor { "\x1bOD" } else { "\x1b[D" }),
        102 => Some("\x1b[H"),
        107 => Some("\x1b[F"),
        104 => Some("\x1b[5~"),
        109 => Some("\x1b[6~"),
        110 => Some("\x1b[2~"),
        111 => Some("\x1b[3~"),
        59 => Some("\x1bOP"),
        60 => Some("\x1bOQ"),
        61 => Some("\x1bOR"),
        62 => Some("\x1bOS"),
        63 => Some("\x1b[15~"),
        64 => Some("\x1b[17~"),
        65 => Some("\x1b[18~"),
        66 => Some("\x1b[19~"),
        67 => Some("\x1b[20~"),
        68 => Some("\x1b[21~"),
        _ => None,
    };
    if let Some(s) = special {
        return s.as_bytes().to_vec();
    }
    // Rows of the keyboard by key code, plain and shifted.
    let rows: [(u32, &str, &str); 5] = [
        (2, "1234567890-=", "!@#$%^&*()_+"),
        (16, "qwertyuiop[]", "QWERTYUIOP{}"),
        (30, "asdfghjkl;'`", "ASDFGHJKL:\"~"),
        (43, "\\zxcvbnm,./", "|ZXCVBNM<>?"),
        (57, " ", " "),
    ];
    for (first, plain, shifted) in rows {
        let Some(mut c) = code.checked_sub(first).and_then(|i| plain.chars().nth(i as usize)) else { continue };
        let upper = shift != (locked & 2 != 0 && c.is_ascii_lowercase());
        if upper {
            c = shifted.chars().nth((code - first) as usize).unwrap_or(c);
        }
        let mut out = if alt { vec![0x1b] } else { Vec::new() };
        match c {
            'a'..='z' | 'A'..='Z' | '[' | '\\' | ']' if ctrl => out.push(c as u8 & 0x1f),
            ' ' if ctrl => out.push(0),
            _ => out.push(c as u8),
        }
        return out;
    }
    Vec::new()
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(s: &mut Self, r: &wl_registry::WlRegistry, e: wl_registry::Event, _: &(), _: &Connection, q: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, version } = e {
            match interface.as_str() {
                "wl_compositor" => s.compositor = Some(r.bind(name, version.min(4), q, ())),
                "wl_shm" => s.shm = Some(r.bind(name, 1, q, ())),
                "xdg_wm_base" => s.wm = Some(r.bind(name, 1, q, ())),
                "wl_seat" => s.seat = Some(r.bind(name, version.min(5), q, ())),
                _ => {}
            }
        }
    }
}

macro_rules! ignore {
    ($($interface:ty),*) => {$(
        impl Dispatch<$interface, ()> for State {
            fn event(_: &mut Self, _: &$interface, _: <$interface as wayland_client::Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}
ignore!(wl_compositor::WlCompositor, wl_shm::WlShm, wl_shm_pool::WlShmPool, wl_surface::WlSurface);

impl Dispatch<wl_buffer::WlBuffer, ()> for State {
    fn event(s: &mut Self, _: &wl_buffer::WlBuffer, e: wl_buffer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_buffer::Event::Release = e {
            s.free = true;
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for State {
    fn event(_: &mut Self, wm: &xdg_wm_base::XdgWmBase, e: xdg_wm_base::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_wm_base::Event::Ping { serial } = e {
            wm.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for State {
    fn event(s: &mut Self, x: &xdg_surface::XdgSurface, e: xdg_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_surface::Event::Configure { serial } = e {
            x.ack_configure(serial);
            s.configured = true;
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for State {
    fn event(s: &mut Self, _: &xdg_toplevel::XdgToplevel, e: xdg_toplevel::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_toplevel::Event::Close = e {
            s.closed = true;
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(s: &mut Self, seat: &wl_seat::WlSeat, e: wl_seat::Event, _: &(), _: &Connection, q: &QueueHandle<Self>) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(c) } = e {
            if c.contains(wl_seat::Capability::Keyboard) && s.keyboard.is_none() {
                s.keyboard = Some(seat.get_keyboard(q, ()));
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
    fn event(s: &mut Self, _: &wl_keyboard::WlKeyboard, e: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            wl_keyboard::Event::Modifiers { mods_depressed, mods_locked, .. } => (s.mods, s.locked) = (mods_depressed, mods_locked),
            wl_keyboard::Event::Key { key, state: WEnum::Value(state), .. } => {
                if state == wl_keyboard::KeyState::Pressed {
                    let bytes = bytes_for(key, s.mods, s.locked, s.app_cursor);
                    if !bytes.is_empty() {
                        s.typed.extend(bytes);
                        s.held = Some((key, Instant::now() + Duration::from_millis(400)));
                    }
                } else if s.held.is_some_and(|(k, _)| k == key) {
                    s.held = None;
                }
            }
            wl_keyboard::Event::Leave { .. } => s.held = None,
            _ => {}
        }
    }
}

/// A shell (or `sh -c COMMAND`) on a new pseudo-terminal: its master side and the process.
fn start(command: Option<&str>) -> std::io::Result<(File, std::process::Child)> {
    let (mut master, mut slave) = (-1, -1);
    let size = libc::winsize { ws_row: ROWS as u16, ws_col: COLS as u16, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: openpty fills two descriptors, which the Files below own.
    if unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), &size) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    // SAFETY: the program must not keep the master side open.
    unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    let mut c = Command::new("/bin/sh");
    match command {
        Some(line) => c.args(["-c", line]),
        None => c.arg("-l"),
    };
    c.env("TERM", "xterm-256color")
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    if let Ok(home) = std::env::var("HOME") {
        c.current_dir(home);
    }
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            libc::ioctl(0, libc::TIOCSCTTY as _, 0);
            Ok(())
        });
    }
    let child = c.spawn()?;
    Ok((master, child))
}

pub fn run(command: Option<&str>) -> Result<(), String> {
    let e = |e: &dyn std::fmt::Display| e.to_string();
    let conn = Connection::connect_to_env().map_err(|x| format!("no desktop to open a window on: {}", x))?;
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut s = State { free: true, ..State::default() };
    queue.roundtrip(&mut s).map_err(|x| e(&x))?;
    let (Some(compositor), Some(shm), Some(wm)) = (s.compositor.clone(), s.shm.clone(), s.wm.clone()) else {
        return Err("the desktop is missing a Wayland interface".into());
    };
    let surface = compositor.create_surface(&qh, ());
    let xdg = wm.get_xdg_surface(&surface, &qh, ());
    let top = xdg.get_toplevel(&qh, ());
    let name = command.unwrap_or("Terminal").to_string();
    top.set_title(name.clone());
    top.set_app_id("moorust-term".into());
    surface.commit();
    while !s.configured {
        queue.blocking_dispatch(&mut s).map_err(|x| e(&x))?;
    }

    let (w, h) = (COLS as i32 * glyph_w() + 2 * PAD, ROWS as i32 * GLYPH_H + 2 * PAD);
    let bytes = (w * h * 4) as usize;
    // SAFETY: a new anonymous file, sized and then mapped; failures are checked.
    let (file, px) = unsafe {
        let fd = libc::memfd_create(c"window".as_ptr(), libc::MFD_CLOEXEC);
        if fd < 0 || libc::ftruncate(fd, bytes as _) != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let map = libc::mmap(std::ptr::null_mut(), bytes, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0);
        if map == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error().to_string());
        }
        (File::from_raw_fd(fd), std::slice::from_raw_parts_mut(map.cast::<u32>(), (w * h) as usize))
    };
    let pool = shm.create_pool(file.as_fd(), bytes as i32, &qh, ());
    let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, &qh, ());

    let (mut master, mut child) = start(command).map_err(|x| format!("cannot start the shell: {}", x))?;
    let mut grid = Grid::new(COLS, ROWS);
    let mut parser = vte::Parser::new();
    let mut dirty = true;
    let mut data = [0u8; 4096];
    while !s.closed {
        if dirty && s.free {
            let mut c = Canvas { px: &mut *px, w, h };
            c.fill(0, 0, w, h, BG);
            for (i, cell) in grid.cells.iter().enumerate() {
                let (x, y) = (PAD + (i % COLS) as i32 * glyph_w(), PAD + (i / COLS) as i32 * GLYPH_H);
                let at_cursor = grid.cursor && i == grid.y * COLS + grid.x;
                let (fg, bg) = if at_cursor { (cell.bg, cell.fg) } else { (cell.fg, cell.bg) };
                if bg != BG {
                    c.fill(x, y, glyph_w(), GLYPH_H, bg);
                }
                if cell.c != ' ' {
                    c.glyph(x, y, cell.c, fg, cell.bold);
                }
            }
            surface.attach(Some(&buffer), 0, 0);
            surface.damage(0, 0, w, h);
            surface.commit();
            (s.free, dirty) = (false, false);
        }
        queue.dispatch_pending(&mut s).map_err(|x| e(&x))?;
        conn.flush().map_err(|x| e(&x))?;
        let Some(read) = queue.prepare_read() else { continue };
        let wait = s.held.map_or(-1, |(_, at)| at.saturating_duration_since(Instant::now()).as_millis() as i32);
        let mut fds = [read.connection_fd().as_raw_fd(), master.as_raw_fd()].map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
        // SAFETY: two valid pollfd.
        unsafe { libc::poll(fds.as_mut_ptr(), 2, wait) };
        if fds[0].revents != 0 {
            read.read().map_err(|x| format!("the desktop went away: {}", x))?;
        } else {
            drop(read);
        }
        queue.dispatch_pending(&mut s).map_err(|x| e(&x))?;
        if fds[1].revents != 0 {
            match master.read(&mut data) {
                Ok(n) if n > 0 => {
                    for &b in &data[..n] {
                        parser.advance(&mut grid, b);
                    }
                    dirty = true;
                }
                // The program ended.
                _ => break,
            }
        }
        if let Some((key, at)) = s.held {
            if Instant::now() >= at {
                s.typed.extend(bytes_for(key, s.mods, s.locked, grid.app_cursor));
                s.held = Some((key, Instant::now() + Duration::from_millis(33)));
            }
        }
        s.app_cursor = grid.app_cursor;
        s.typed.append(&mut grid.reply);
        if !s.typed.is_empty() {
            let _ = master.write_all(&s.typed);
            s.typed.clear();
        }
        if let Some(title) = grid.title.take() {
            top.set_title(title);
        }
    }
    // Closing the window hangs up on the program.
    drop(master);
    let _ = child.try_wait();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::bytes_for;

    #[test]
    fn keys() {
        assert_eq!(bytes_for(30, 0, 0, false), b"a");
        assert_eq!(bytes_for(30, 1, 0, false), b"A");
        assert_eq!(bytes_for(30, 0, 2, false), b"A");
        assert_eq!(bytes_for(46, 4, 0, false), [3]);
        assert_eq!(bytes_for(3, 1, 0, false), b"@");
        assert_eq!(bytes_for(53, 0, 0, false), b"/");
        assert_eq!(bytes_for(103, 0, 0, true), b"\x1bOA");
    }
}
