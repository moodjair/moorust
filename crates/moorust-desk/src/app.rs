//! What every desktop application shares: one window on the compositor, keys and the mouse.

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, RawFd};
use std::time::{Duration, Instant};

use wayland_client::protocol::{wl_buffer, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::wp::text_input::zv3::client::{zwp_text_input_manager_v3, zwp_text_input_v3};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

use crate::canvas::Canvas;
use crate::ui::Rect;

/// A key as pressed: the evdev code and the modifier masks of the keymap.
#[derive(Clone, Copy)]
pub struct Press {
    pub code: u32,
    pub mods: u32,
    pub locked: u32,
}

pub trait App {
    /// The size the window opens with.
    fn size(&self) -> (i32, i32);
    /// Applications that can change size say so and handle `resize`.
    fn resizable(&self) -> bool {
        false
    }
    fn resize(&mut self, _w: i32, _h: i32) {}
    fn title(&self) -> String;
    fn draw(&mut self, c: &mut Canvas);
    fn key(&mut self, press: Press);
    fn click(&mut self, _x: i32, _y: i32, _double: bool) {}
    /// The modifiers held at the click that follows.
    fn modifiers(&mut self, _mods: u32) {}
    /// A click with the right button.
    fn menu(&mut self, _x: i32, _y: i32) {}
    /// A click with the middle button.
    fn middle(&mut self, _x: i32, _y: i32) {}
    /// True once each time the application wants its window maximized, or back.
    fn take_maximize(&mut self) -> bool {
        false
    }
    /// The left button was let go.
    fn release(&mut self, _x: i32, _y: i32) {}
    fn motion(&mut self, _x: i32, _y: i32) {}
    fn scroll(&mut self, _steps: i32) {}
    /// Another descriptor to wait for, and what to do when it can be read.
    fn fd(&self) -> Option<RawFd> {
        None
    }
    /// Returns whether the window has to be drawn again.
    fn ready(&mut self) -> bool {
        false
    }
    /// The close button was pressed: may the window go?
    /// Call `ready` at least this often, for work that does not announce itself.
    fn tick(&self) -> Option<Duration> {
        None
    }
    fn may_close(&mut self) -> bool {
        true
    }
    fn done(&self) -> bool {
        false
    }
    /// Where text is being typed now, in window coordinates (the caret, or the field that
    /// has the keyboard), if anywhere. The desktop then knows a text field is in use: a
    /// finger's tap brings up the on-screen keyboard, which keeps this place visible.
    fn typing(&self) -> Option<Rect> {
        None
    }
}

#[derive(Default)]
struct State {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm: Option<xdg_wm_base::XdgWmBase>,
    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    configured: bool,
    /// The size the compositor last asked for.
    wanted: (i32, i32),
    close_asked: bool,
    /// The compositor has let go of our one buffer.
    free: bool,
    at: (i32, i32),
    mods: u32,
    locked: u32,
    keys: Vec<Press>,
    held: Option<(u32, Instant)>,
    clicks: Vec<(i32, i32, bool)>,
    last_click: Option<(Instant, i32, i32)>,
    wheel: i32,
    moved: bool,
    released: bool,
    button_down: bool,
    menus: Vec<(i32, i32)>,
    middles: Vec<(i32, i32)>,
    text_manager: Option<zwp_text_input_manager_v3::ZwpTextInputManagerV3>,
    /// The compositor has said that this window has the keyboard (text-input enter).
    text_entered: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(s: &mut Self, r: &wl_registry::WlRegistry, e: wl_registry::Event, _: &(), _: &Connection, q: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, version } = e {
            match interface.as_str() {
                "wl_compositor" => s.compositor = Some(r.bind(name, version.min(4), q, ())),
                "wl_shm" => s.shm = Some(r.bind(name, 1, q, ())),
                "xdg_wm_base" => s.wm = Some(r.bind(name, 1, q, ())),
                "wl_seat" => s.seat = Some(r.bind(name, version.min(5), q, ())),
                "zwp_text_input_manager_v3" => s.text_manager = Some(r.bind(name, 1, q, ())),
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
ignore!(wl_compositor::WlCompositor, wl_shm::WlShm, wl_shm_pool::WlShmPool, wl_surface::WlSurface, zwp_text_input_manager_v3::ZwpTextInputManagerV3);

impl Dispatch<zwp_text_input_v3::ZwpTextInputV3, ()> for State {
    fn event(s: &mut Self, _: &zwp_text_input_v3::ZwpTextInputV3, e: zwp_text_input_v3::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        // Only where the keyboard is matters: the text itself still comes as key presses.
        match e {
            zwp_text_input_v3::Event::Enter { .. } => s.text_entered = true,
            zwp_text_input_v3::Event::Leave { .. } => s.text_entered = false,
            _ => {}
        }
    }
}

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
        match e {
            xdg_toplevel::Event::Close => s.close_asked = true,
            xdg_toplevel::Event::Configure { width, height, .. } => s.wanted = (width, height),
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(s: &mut Self, seat: &wl_seat::WlSeat, e: wl_seat::Event, _: &(), _: &Connection, q: &QueueHandle<Self>) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(c) } = e {
            if c.contains(wl_seat::Capability::Keyboard) && s.keyboard.is_none() {
                s.keyboard = Some(seat.get_keyboard(q, ()));
            }
            if c.contains(wl_seat::Capability::Pointer) && s.pointer.is_none() {
                s.pointer = Some(seat.get_pointer(q, ()));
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
                    s.keys.push(Press { code: key, mods: s.mods, locked: s.locked });
                    // Modifiers and lock keys do not repeat.
                    if ![29, 42, 54, 56, 58, 97, 100, 125, 126].contains(&key) {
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

impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn event(s: &mut Self, _: &wl_pointer::WlPointer, e: wl_pointer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            wl_pointer::Event::Enter { surface_x, surface_y, .. } => s.at = (surface_x as i32, surface_y as i32),
            wl_pointer::Event::Motion { surface_x, surface_y, .. } => (s.at, s.moved) = ((surface_x as i32, surface_y as i32), true),
            wl_pointer::Event::Button { button: 0x110, state: WEnum::Value(wl_pointer::ButtonState::Pressed), .. } => {
                let (x, y) = s.at;
                let double = s.last_click.is_some_and(|(t, px, py)| t.elapsed() < Duration::from_millis(500) && (px - x).abs() < 5 && (py - y).abs() < 5);
                s.last_click = (!double).then(|| (Instant::now(), x, y));
                s.clicks.push((x, y, double));
                s.button_down = true;
            }
            wl_pointer::Event::Button { button: 0x110, state: WEnum::Value(wl_pointer::ButtonState::Released), .. } => (s.released, s.button_down) = (true, false),
            wl_pointer::Event::Button { button: 0x111, state: WEnum::Value(wl_pointer::ButtonState::Pressed), .. } => s.menus.push(s.at),
            wl_pointer::Event::Button { button: 0x112, state: WEnum::Value(wl_pointer::ButtonState::Pressed), .. } => s.middles.push(s.at),
            wl_pointer::Event::Axis { value, .. } => s.wheel += if value > 0.0 { 1 } else { -1 },
            _ => {}
        }
    }
}

/// The pixels shared with the compositor.
struct Pixels {
    w: i32,
    h: i32,
    map: *mut u32,
    pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
    _file: File,
}

impl Pixels {
    fn new(shm: &wl_shm::WlShm, qh: &QueueHandle<State>, w: i32, h: i32) -> Result<Pixels, String> {
        let bytes = (w * h * 4) as usize;
        // SAFETY: a new anonymous file, sized and then mapped; failures are checked.
        let (file, map) = unsafe {
            let fd = libc::memfd_create(c"window".as_ptr(), libc::MFD_CLOEXEC);
            if fd < 0 {
                return Err(std::io::Error::last_os_error().to_string());
            }
            let file = File::from_raw_fd(fd);
            if libc::ftruncate(fd, bytes as _) != 0 {
                return Err(std::io::Error::last_os_error().to_string());
            }
            let map = libc::mmap(std::ptr::null_mut(), bytes, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0);
            if map == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error().to_string());
            }
            (file, map.cast::<u32>())
        };
        let pool = shm.create_pool(file.as_fd(), bytes as i32, qh, ());
        let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, qh, ());
        Ok(Pixels { w, h, map, pool, buffer, _file: file })
    }

    fn canvas(&mut self) -> Canvas<'_> {
        // SAFETY: the mapping holds exactly w x h pixels and lives as long as self.
        let px = unsafe { std::slice::from_raw_parts_mut(self.map, (self.w * self.h) as usize) };
        Canvas { px, w: self.w, h: self.h }
    }
}

impl Drop for Pixels {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
        // SAFETY: the mapping made in `new`.
        unsafe { libc::munmap(self.map.cast(), (self.w * self.h * 4) as usize) };
    }
}

/// Open a window for the application and run it until it is closed.
/// Reach the desktop. A program that loads libraries which may use the connection it was
/// handed for themselves (the browser) calls this before them.
pub fn connect() -> Result<Connection, String> {
    // The user's keyboard layout, as the settings have it now.
    let config = std::env::var("HOME").ok().and_then(|h| std::fs::read_to_string(format!("{}/.desk.conf", h)).ok()).unwrap_or_default();
    crate::keys::set_layout(config.lines().find_map(|l| l.strip_prefix("keyboard=")).unwrap_or("us"));
    Connection::connect_to_env().map_err(|x| format!("no desktop to open a window on: {}", x))
}

pub fn run(app: &mut dyn App) -> Result<(), String> {
    run_on(connect()?, app)
}

pub fn run_on(conn: Connection, app: &mut dyn App) -> Result<(), String> {
    let e = |e: &dyn std::fmt::Display| e.to_string();
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut s = State { free: true, ..State::default() };
    queue.roundtrip(&mut s).map_err(|x| e(&x))?;
    let (Some(compositor), Some(shm), Some(wm)) = (s.compositor.clone(), s.shm.clone(), s.wm.clone()) else {
        return Err("the desktop is missing a Wayland interface".into());
    };
    // Telling the desktop about text fields, where it understands that.
    let text_input = s.text_manager.as_ref().zip(s.seat.as_ref()).map(|(m, seat)| m.get_text_input(seat, &qh, ()));
    let mut typing_said: Option<Rect> = None;
    let surface = compositor.create_surface(&qh, ());
    let xdg = wm.get_xdg_surface(&surface, &qh, ());
    let top = xdg.get_toplevel(&qh, ());
    let mut title = app.title();
    top.set_title(title.clone());
    top.set_app_id("moorust".into());
    surface.commit();
    while !s.configured {
        queue.blocking_dispatch(&mut s).map_err(|x| e(&x))?;
    }

    let (w, h) = app.size();
    if !app.resizable() {
        top.set_min_size(w, h);
        top.set_max_size(w, h);
    }
    let mut pixels = Pixels::new(&shm, &qh, w, h)?;
    let mut dirty = true;
    while !app.done() {
        let (w, h) = s.wanted;
        if app.resizable() && w > 0 && h > 0 && (w, h) != (pixels.w, pixels.h) {
            pixels = Pixels::new(&shm, &qh, w.min(4096), h.min(4096))?;
            app.resize(pixels.w, pixels.h);
            (s.free, dirty) = (true, true);
        }
        if dirty && s.free {
            app.draw(&mut pixels.canvas());
            surface.attach(Some(&pixels.buffer), 0, 0);
            surface.damage(0, 0, pixels.w, pixels.h);
            surface.commit();
            (s.free, dirty) = (false, false);
        }
        queue.dispatch_pending(&mut s).map_err(|x| e(&x))?;
        conn.flush().map_err(|x| e(&x))?;
        let Some(read) = queue.prepare_read() else { continue };
        let mut wait = s.held.map_or(-1, |(_, at)| at.saturating_duration_since(Instant::now()).as_millis() as i32);
        if let Some(every) = app.tick() {
            let every = every.as_millis() as i32;
            wait = if wait < 0 { every } else { wait.min(every) };
        }
        let mut fds = [read.connection_fd().as_raw_fd(), app.fd().unwrap_or(-1)].map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
        // SAFETY: two valid pollfd; a negative one is ignored.
        unsafe { libc::poll(fds.as_mut_ptr(), 2, wait) };
        let heard = fds[0].revents != 0;
        if heard {
            read.read().map_err(|x| format!("the desktop went away: {}", x))?;
        } else {
            drop(read);
        }
        queue.dispatch_pending(&mut s).map_err(|x| e(&x))?;
        if let Some((code, at)) = s.held {
            if Instant::now() >= at && !heard {
                s.keys.push(Press { code, mods: s.mods, locked: s.locked });
                s.held = Some((code, Instant::now() + Duration::from_millis(33)));
            }
        }
        if fds[1].revents != 0 || app.tick().is_some() {
            dirty |= app.ready();
        }
        for press in std::mem::take(&mut s.keys) {
            app.key(press);
            dirty = true;
        }
        if std::mem::take(&mut s.moved) {
            app.motion(s.at.0, s.at.1);
            dirty |= s.button_down;
        }
        for (x, y) in std::mem::take(&mut s.menus) {
            app.menu(x, y);
            dirty = true;
        }
        for (x, y) in std::mem::take(&mut s.middles) {
            app.modifiers(s.mods);
            app.middle(x, y);
            dirty = true;
        }
        if app.take_maximize() {
            // The desktop takes either request as "the other way round".
            top.set_maximized();
            dirty = true;
        }
        for (x, y, double) in std::mem::take(&mut s.clicks) {
            app.modifiers(s.mods);
            app.click(x, y, double);
            dirty = true;
        }
        if std::mem::take(&mut s.released) {
            app.release(s.at.0, s.at.1);
            dirty = true;
        }
        let wheel = std::mem::take(&mut s.wheel);
        if wheel != 0 {
            // Ctrl with the wheel zooms in some applications.
            app.modifiers(s.mods);
            app.scroll(wheel);
            dirty = true;
        }
        if std::mem::take(&mut s.close_asked) {
            if app.may_close() {
                break;
            }
            dirty = true;
        }
        let typing = if s.text_entered { app.typing() } else { None };
        if typing != typing_said {
            if let Some(t) = &text_input {
                match typing {
                    Some(r) => {
                        if typing_said.is_none() {
                            t.enable();
                        }
                        t.set_cursor_rectangle(r.x, r.y, r.w, r.h);
                    }
                    None => t.disable(),
                }
                t.commit();
            }
            typing_said = typing;
        }
        let now = app.title();
        if now != title {
            title = now;
            top.set_title(title.clone());
        }
    }
    Ok(())
}
