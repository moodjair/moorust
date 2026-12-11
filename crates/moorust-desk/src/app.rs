//! What every desktop application shares: one window on the compositor, keys and the mouse.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use wayland_client::protocol::wl_data_device_manager::DndAction;
use wayland_client::backend::WaylandError;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer, wl_data_source, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_surface,
};
use wayland_client::{event_created_child, Connection, Dispatch, Proxy, QueueHandle, WEnum};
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
    /// Drag and drop, as a source: once the pointer has been pulled far enough with the
    /// button held, what the window offers, as (MIME type, bytes) pairs. Asked while the
    /// button is down; the drag starts at the first answer.
    fn take_drag(&mut self) -> Option<Vec<(String, Vec<u8>)>> {
        None
    }
    /// The drag this window started is over, dropped or given up.
    fn drag_done(&mut self) {}
    /// Something offering `mimes` is dragged over the window at (x, y): the type it would
    /// take there, if any.
    fn drag_over(&mut self, _x: i32, _y: i32, _mimes: &[String]) -> Option<String> {
        None
    }
    /// What was dragged over the window left it (or was dropped).
    fn drag_left(&mut self) {}
    /// A drop at (x, y): the data in the type taken; `moving` when the user asked for a move.
    fn dropped(&mut self, _x: i32, _y: i32, _mime: &str, _data: &[u8], _moving: bool) {}
}

/// What is known about an offer from another window (or this one): the types it has and
/// the action the desktop chose.
#[derive(Default)]
struct OfferData {
    mimes: Mutex<Vec<String>>,
    action: AtomicU32,
}

/// What this window drags out: the bytes for each type.
struct Payload(Vec<(String, Vec<u8>)>);

/// Something dragged over the window.
struct Incoming {
    offer: wl_data_offer::WlDataOffer,
    serial: u32,
    at: (i32, i32),
    taking: Option<String>,
}

enum DragEvent {
    Enter(Option<wl_data_offer::WlDataOffer>, u32, i32, i32),
    Motion(i32, i32),
    Leave,
    Drop,
}

/// A drop's data coming in through a pipe, read as it arrives so that the window stays
/// alive meanwhile (and can be the source itself).
struct Reading {
    file: File,
    data: Vec<u8>,
    offer: wl_data_offer::WlDataOffer,
    mime: String,
    at: (i32, i32),
    moving: bool,
    until: Instant,
}

/// The largest drop read; file lists are far smaller.
const DROP_LIMIT: usize = 16 << 20;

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
    /// Drag and drop: the device, the serial of the last press (a drag starts from it),
    /// the drag this window started, and what is dragged over it.
    data_manager: Option<wl_data_device_manager::WlDataDeviceManager>,
    data_device: Option<wl_data_device::WlDataDevice>,
    press_serial: u32,
    source: Option<wl_data_source::WlDataSource>,
    source_ended: bool,
    drags: Vec<DragEvent>,
    incoming: Option<Incoming>,
    selection: Option<wl_data_offer::WlDataOffer>,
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
                "wl_data_device_manager" => s.data_manager = Some(r.bind(name, version.min(3), q, ())),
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
ignore!(wl_compositor::WlCompositor, wl_shm::WlShm, wl_shm_pool::WlShmPool, wl_surface::WlSurface, zwp_text_input_manager_v3::ZwpTextInputManagerV3, wl_data_device_manager::WlDataDeviceManager);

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

impl Dispatch<wl_data_device::WlDataDevice, ()> for State {
    fn event(s: &mut Self, _: &wl_data_device::WlDataDevice, e: wl_data_device::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            wl_data_device::Event::Enter { serial, x, y, id, .. } => s.drags.push(DragEvent::Enter(id, serial, x as i32, y as i32)),
            wl_data_device::Event::Motion { x, y, .. } => s.drags.push(DragEvent::Motion(x as i32, y as i32)),
            wl_data_device::Event::Leave => s.drags.push(DragEvent::Leave),
            wl_data_device::Event::Drop => s.drags.push(DragEvent::Drop),
            // The clipboard of outside applications: the desktop's applications use their
            // shared file instead, so the offer is only let go of when a new one comes.
            wl_data_device::Event::Selection { id } => {
                if let Some(old) = std::mem::replace(&mut s.selection, id) {
                    old.destroy();
                }
            }
            _ => {}
        }
    }

    event_created_child!(State, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, OfferData::default()),
    ]);
}

impl Dispatch<wl_data_offer::WlDataOffer, OfferData> for State {
    fn event(_: &mut Self, _: &wl_data_offer::WlDataOffer, e: wl_data_offer::Event, data: &OfferData, _: &Connection, _: &QueueHandle<Self>) {
        match e {
            wl_data_offer::Event::Offer { mime_type } => {
                if let Ok(mut m) = data.mimes.lock() {
                    if m.len() < 64 {
                        m.push(mime_type);
                    }
                }
            }
            wl_data_offer::Event::Action { dnd_action: WEnum::Value(a) } => data.action.store(a.bits(), Ordering::Relaxed),
            _ => {}
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, Payload> for State {
    fn event(s: &mut Self, source: &wl_data_source::WlDataSource, e: wl_data_source::Event, payload: &Payload, _: &Connection, _: &QueueHandle<Self>) {
        match e {
            wl_data_source::Event::Send { mime_type, fd } => {
                let bytes = payload.0.iter().find(|(m, _)| *m == mime_type).map(|p| p.1.clone()).unwrap_or_default();
                // Written from a thread: the reader may be this very window, which reads
                // only once it is back in its loop.
                std::thread::spawn(move || {
                    let _ = File::from(fd).write_all(&bytes);
                });
            }
            wl_data_source::Event::Cancelled | wl_data_source::Event::DndFinished => {
                source.destroy();
                if s.source.as_ref() == Some(source) {
                    s.source = None;
                }
                s.source_ended = true;
            }
            _ => {}
        }
    }
}

impl State {
    /// Start dragging what the application offers, from the press that is still held.
    fn start_drag(&mut self, offers: Vec<(String, Vec<u8>)>, surface: &wl_surface::WlSurface, qh: &QueueHandle<State>) {
        let (Some(manager), Some(device)) = (&self.data_manager, &self.data_device) else { return };
        let mimes: Vec<String> = offers.iter().map(|o| o.0.clone()).collect();
        let source = manager.create_data_source(qh, Payload(offers));
        for m in mimes {
            source.offer(m);
        }
        if source.version() >= 3 {
            source.set_actions(DndAction::Copy | DndAction::Move);
        }
        device.start_drag(Some(&source), surface, None, self.press_serial);
        self.source = Some(source);
        // The desktop keeps the button's release for the drop.
        self.button_down = false;
    }

    /// Ask the application whether it takes what is dragged over it here.
    fn hover(&mut self, app: &mut dyn App) {
        let Some(inc) = self.incoming.as_mut() else { return };
        let mimes = inc.offer.data::<OfferData>().and_then(|d| d.mimes.lock().ok().map(|m| m.clone())).unwrap_or_default();
        let taking = app.drag_over(inc.at.0, inc.at.1, &mimes);
        if taking != inc.taking {
            inc.offer.accept(inc.serial, taking.clone());
            inc.taking = taking;
        }
    }

    /// Drag and drop events, now that the application can be asked.
    fn drag_events(&mut self, app: &mut dyn App) -> Option<Reading> {
        let mut reading = None;
        for e in std::mem::take(&mut self.drags) {
            match e {
                DragEvent::Enter(offer, serial, x, y) => {
                    if let Some(old) = self.incoming.take() {
                        old.offer.destroy();
                        app.drag_left();
                    }
                    let Some(offer) = offer else { continue };
                    if offer.version() >= 3 {
                        // Copy unless the user asks for a move (Shift).
                        offer.set_actions(DndAction::Copy | DndAction::Move, DndAction::Copy);
                    }
                    offer.accept(serial, None);
                    self.incoming = Some(Incoming { offer, serial, at: (x, y), taking: None });
                    self.hover(app);
                }
                DragEvent::Motion(x, y) => {
                    if let Some(inc) = self.incoming.as_mut() {
                        inc.at = (x, y);
                        self.hover(app);
                    }
                }
                DragEvent::Leave => {
                    if let Some(old) = self.incoming.take() {
                        old.offer.destroy();
                        app.drag_left();
                    }
                }
                DragEvent::Drop => {
                    let Some(inc) = self.incoming.take() else { continue };
                    app.drag_left();
                    let action = inc.offer.data::<OfferData>().map_or(0, |d| d.action.load(Ordering::Relaxed));
                    match (inc.taking, pipe()) {
                        (Some(mime), Ok((read, write))) => {
                            inc.offer.receive(mime.clone(), write.as_fd());
                            drop(write);
                            let moving = action == DndAction::Move.bits();
                            let file = File::from(read);
                            reading = Some(Reading { file, data: Vec::new(), offer: inc.offer, mime, at: inc.at, moving, until: Instant::now() + Duration::from_secs(10) });
                        }
                        _ => inc.offer.destroy(),
                    }
                }
            }
        }
        reading
    }
}

/// A pipe whose reading end does not block.
fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: pipe2 fills two descriptors that we then own.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: just created above; only the reading end is made non-blocking.
    unsafe {
        libc::fcntl(fds[0], libc::F_SETFL, libc::O_NONBLOCK);
        Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])))
    }
}

/// Read what has arrived of a drop; true once it is all there (or too long, or too big).
fn read_some(r: &mut Reading) -> bool {
    let mut buf = [0u8; 65536];
    loop {
        match r.file.read(&mut buf) {
            Ok(0) => return true,
            Ok(n) => {
                r.data.extend_from_slice(&buf[..n]);
                if r.data.len() > DROP_LIMIT {
                    return true;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return Instant::now() >= r.until,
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
            wl_pointer::Event::Button { button: 0x110, state: WEnum::Value(wl_pointer::ButtonState::Pressed), serial, .. } => {
                s.press_serial = serial;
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
            // A drag took the pointer away, or it left with the button held.
            wl_pointer::Event::Leave { .. } => s.button_down = false,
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

/// "Nothing more just now" is not a failure: half a message has arrived (as happens when
/// a window is being resized fast), or the socket is full. The next turn carries on.
fn later(done: Result<(), WaylandError>) -> Result<(), WaylandError> {
    match done {
        Err(WaylandError::Io(x)) if x.kind() == std::io::ErrorKind::WouldBlock => Ok(()),
        other => other,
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
    if let (Some(manager), Some(seat)) = (&s.data_manager, &s.seat) {
        s.data_device = Some(manager.get_data_device(seat, &qh, ()));
    }
    let mut reading: Option<Reading> = None;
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
        later(conn.flush()).map_err(|x| e(&x))?;
        let Some(read) = queue.prepare_read() else { continue };
        let mut wait = s.held.map_or(-1, |(_, at)| at.saturating_duration_since(Instant::now()).as_millis() as i32);
        if let Some(every) = app.tick() {
            let every = every.as_millis() as i32;
            wait = if wait < 0 { every } else { wait.min(every) };
        }
        if reading.is_some() {
            // Waking now and then to give up on a drop that never comes.
            wait = if wait < 0 { 500 } else { wait.min(500) };
        }
        let drop_fd = reading.as_ref().map_or(-1, |r| r.file.as_raw_fd());
        let mut fds = [read.connection_fd().as_raw_fd(), app.fd().unwrap_or(-1), drop_fd].map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
        // SAFETY: three valid pollfd; a negative one is ignored.
        unsafe { libc::poll(fds.as_mut_ptr(), 3, wait) };
        let heard = fds[0].revents != 0;
        if heard {
            later(read.read().map(drop)).map_err(|x| format!("the desktop went away: {}", x))?;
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
        if s.button_down && s.source.is_none() {
            if let Some(offers) = app.take_drag() {
                s.start_drag(offers, &surface, &qh);
            }
        }
        if !s.drags.is_empty() {
            if let Some(r) = s.drag_events(app) {
                reading = Some(r);
            }
            dirty = true;
        }
        if reading.as_mut().is_some_and(read_some) {
            if let Some(r) = reading.take() {
                app.dropped(r.at.0, r.at.1, &r.mime, &r.data, r.moving);
                if r.offer.version() >= 3 {
                    r.offer.finish();
                }
                r.offer.destroy();
                dirty = true;
            }
        }
        if std::mem::take(&mut s.source_ended) {
            app.drag_done();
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
