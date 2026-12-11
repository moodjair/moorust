//! The compositor: Wayland globals, windows, the panel and the menu.

use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use wayland_protocols::xdg::shell::server::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use wayland_server::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_region, wl_seat, wl_shm,
    wl_shm_pool, wl_surface,
};
use wayland_server::{Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, New, Resource};

mod history;
mod osk;
mod cliphist;
mod dnd;
mod primary;
mod proto;
mod touch;
mod workspace;

use crate::canvas::{glyph_w, Canvas, GLYPH_H};
use crate::input::{self, Event};
use crate::keys::bytes_for;
use crate::chromium::Browser;
use crate::light;
use crate::media::Media;
use crate::output::Output;
use crate::panel;
use crate::session::{Choice, Greeter, Session, APPS, SOCKET};
use crate::settings;
use crate::ui;

const KEYMAP: &str = include_str!("../assets/us.xkb");
const TITLE_H: i32 = 26;
const PANEL_H: i32 = 34;
const MENU_W: i32 = 220;
const ITEM_H: i32 = 28;
const BUTTON_W: i32 = 84;
const TASK_W: i32 = 170;
const MIN_W: i32 = 360;
const MIN_H: i32 = 200;
/// Menu entries: label and the arguments `desk` is started with.
const MENU: [(&str, &[&str]); 20] = [
    ("Web browser", &["browser"]),
    // Only listed when their add-ons are installed.
    ("Chromium", &["chromium"]),
    ("Google Chrome", &["chrome"]),
    ("File explorer", &["files"]),
    ("Text editor", &["edit"]),
    ("Image viewer", &["view"]),
    ("Media player", &["play"]),
    ("Document viewer", &["pdf"]),
    ("Terminal", &["term"]),
    ("Calculator", &["calc"]),
    ("Network", &["network"]),
    ("Software", &["store"]),
    ("Task manager", &["tasks"]),
    ("Disks", &["disks"]),
    ("System logs", &["logs"]),
    ("Settings", &["settings"]),
    ("System monitor", &["term", "top"]),
    ("Midnight Commander", &["term", "mc"]),
    ("Lock screen", &["lock"]),
    ("Log out", &["logout"]),
];
/// Shortcuts on the panel, and the icons on the desktop.
/// The last one opens and closes the on-screen keyboard.
const QUICK: [(&str, &str); 5] = [("files", "folder"), ("browser", "browser"), ("term", "term"), ("edit", "edit"), ("osk", "keyboard")];
const ICONS: [(&str, &[&str], &str); 6] = [
    ("Computer", &["files", "/"], "computer"),
    ("Home", &["files"], "home"),
    ("Browser", &["browser"], "browser"),
    ("Terminal", &["term"], "term"),
    ("Trash", &["files", "trash"], "trash"),
    ("Editor", &["edit"], "edit"),
];
/// The right-click menu of the desktop itself.
const DESKTOP_MENU: [&str; 5] = ["Open Terminal Here", "New Folder", "Change Background...", "Display Settings", "Refresh"];
/// Room on the panel for the battery, when there is one.
const BATTERY_W: i32 = 70;
/// Above the menu's entries: the user's name and the search field.
const MENU_HEAD: i32 = 66;

/// What a click on the panel (or the desktop) has opened over everything.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Popup {
    /// The month shown.
    Calendar(i32, u32),
    /// Level and muted, as last read or set.
    Volume(u32, bool),
    /// What `State::wifi` holds.
    Network,
    /// Where the right click was.
    Desktop(i32, i32),
    /// The notifications kept: `State::history`, from `State::notes_top`.
    Notes,
    /// The clipboard history (Super+V).
    Clips,
}
const QUICK_W: i32 = 34;
/// The bell of the notifications, left of the clock.
const BELL_W: i32 = 30;
/// Room at the right end of the panel for the network, the bell and the clock.
const LINK_W: i32 = 116 + BELL_W;
const SOUND_W: i32 = 56;
/// Rows of the panel's popups, tall enough for a finger.
const POP_ROW: i32 = 32;
const NET_W: i32 = 360;
/// Networks shown at once in the network popup; the wheel scrolls the rest.
const NET_ROWS: i32 = 6;
/// The network popup from its top: status lines, the list's heading, the list, two actions.
const NET_HEAD: i32 = 96;
const NET_LIST: i32 = NET_HEAD + POP_ROW;
const NET_ACTIONS: i32 = NET_LIST + NET_ROWS * POP_ROW + 6;
const ICON_W: i32 = 84;
const ICON_H: i32 = 76;
/// The notifications popup: its width, the rows shown at once (the wheel scrolls the rest),
/// and where the list starts below the heading with the do-not-disturb switch.
const NOTE_W: i32 = 440;
const NOTE_ROWS: i32 = 8;
const NOTE_LIST: i32 = POP_ROW + 12;

struct Window {
    toplevel: xdg_toplevel::XdgToplevel,
    xdg: xdg_surface::XdgSurface,
    surface: wl_surface::WlSurface,
    title: String,
    x: i32,
    y: i32,
    minimized: bool,
    /// Where it was before being maximized.
    restore: Option<(i32, i32, i32, i32)>,
    /// The application asked for one size only.
    fixed: bool,
    /// The workspace it is on.
    desk: usize,
}

/// A window being resized: by which edges, from where the pointer started, the window's
/// place and size then (x, y, w, h), and the size last asked for.
#[derive(Clone)]
struct Resize {
    surface: wl_surface::WlSurface,
    edges: u8,
    from: (i32, i32),
    start: (i32, i32, i32, i32),
    asked: (i32, i32),
}

#[derive(Default)]
struct Pending {
    buffer: Option<Option<wl_buffer::WlBuffer>>,
    frames: Vec<wl_callback::WlCallback>,
}

/// What a surface currently shows, copied out of the client's buffer at commit.
#[derive(Default)]
pub struct SurfaceData {
    pending: Mutex<Pending>,
    image: Mutex<(i32, i32, Vec<u32>)>,
    /// The picture has an alpha channel (premultiplied ARGB).
    alpha: std::sync::atomic::AtomicBool,
    /// The window geometry inside the buffer: what is the window, without its shadow.
    geometry: Mutex<Option<(i32, i32, i32, i32)>>,
    xdg: Mutex<Option<xdg_surface::XdgSurface>>,
}

struct Pool {
    fd: OwnedFd,
    map: Mutex<(*mut u8, usize)>,
}
// SAFETY: the mapping is only touched under the mutex.
unsafe impl Send for Pool {}
unsafe impl Sync for Pool {}

impl Pool {
    fn map(fd: &OwnedFd, size: usize) -> *mut u8 {
        // SAFETY: a read-only shared mapping of the client's file; failure is checked.
        let p = unsafe { libc::mmap(std::ptr::null_mut(), size, libc::PROT_READ, libc::MAP_SHARED, fd.as_raw_fd(), 0) };
        if p == libc::MAP_FAILED { std::ptr::null_mut() } else { p.cast() }
    }

    /// The size the client's file really has, so that a lie cannot crash the desktop.
    fn real_size(fd: &OwnedFd) -> usize {
        // SAFETY: fstat fills the struct.
        let mut s: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut s) } == 0 { s.st_size as usize } else { 0 }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        if let Ok(m) = self.map.lock() {
            if !m.0.is_null() {
                // SAFETY: the mapping made above.
                unsafe { libc::munmap(m.0.cast(), m.1) };
            }
        }
    }
}

struct BufferData {
    pool: Arc<Pool>,
    offset: i32,
    width: i32,
    height: i32,
    stride: i32,
    alpha: bool,
}

struct State {
    screen: (i32, i32),
    windows: Vec<Window>,
    pointers: Vec<wl_pointer::WlPointer>,
    keyboards: Vec<wl_keyboard::WlKeyboard>,
    pointer: (i32, i32),
    /// The surface under the pointer that was sent `enter`.
    inside: Option<wl_surface::WlSurface>,
    focus: Option<wl_surface::WlSurface>,
    drag: Option<(wl_surface::WlSurface, i32, i32)>,
    resize: Option<Resize>,
    /// A resize just ended: the application may still be catching up with the last size,
    /// and a window resized from the left or top has to follow it.
    settle: Option<(Resize, Instant)>,
    /// The last press or move came from a touch screen: wider edges, and gestures.
    touch: bool,
    /// A finger down on contents or the desktop, until it is known what it means.
    press: Option<touch::Press>,
    /// A maximized window taken by the title with a finger: it is given its old size back
    /// only once the finger really moves (else a double tap would restore it twice).
    tear: Option<(i32, i32)>,
    /// A button went down in a window's contents: it keeps the pointer until released.
    held: bool,
    menu: bool,
    dirty: bool,
    mods: u32,
    locked: u32,
    serial: u32,
    started: Instant,
    children: Vec<Child>,
    next_place: i32,
    last_title: Option<Instant>,
    clock: String,
    quit: bool,
    /// Whether this desktop was started at boot: logging out goes to the login screen.
    boot: bool,
    session: Option<Session>,
    greeter: Greeter,
    notes: Vec<(String, Instant)>,
    /// Where the next release of a dragged window would snap it: 0 left, 1 top, 2 right.
    snap: Option<u8>,
    clicked_icon: Option<(usize, Instant)>,
    media: Media,
    /// What the panel says about the network, and the WiFi signal when known.
    link: panel::Link,
    signal: Option<i32>,
    /// The network popup's contents and its background `wifi` commands.
    wifi: panel::WifiView,
    /// A finger or button is dragging the volume slider; when the level was last sent.
    sliding: bool,
    slid: Instant,
    /// The screen is locked: the greeter is shown over a session that goes on.
    screen_locked: bool,
    last_input: Instant,
    /// Picking the part of the screen to save: where the button went down.
    selecting: Option<Option<(i32, i32)>>,
    /// Save this part of the next picture drawn.
    shot: Option<ui::Rect>,
    /// Subsurfaces, popups, cursors and the clipboard of outside applications.
    ext: proto::Extra,
    popup: Option<Popup>,
    /// Typed into the open menu to find an entry.
    search: String,
    battery: Option<(u32, bool)>,
    /// Every notification of the session, for the bell's popup, and the first row it shows.
    history: history::History,
    notes_top: usize,
    /// The screen's backlight, when it has one, and a brightness set by the keys that is
    /// still to be saved (once they rest, so that holding a key does not write each step).
    backlight: Option<light::Backlight>,
    brightness_save: Option<(u32, Instant)>,
    /// The night light's filter while it is on, applied when the frame goes to the screen.
    warm: Option<light::Warm>,
    /// The on-screen keyboard.
    osk: osk::Osk,
    /// A Bluetooth adapter, and whether it is on.
    bluetooth: Option<bool>,
}

struct Quiet;
impl ClientData for Quiet {
    fn initialized(&self, _: ClientId) {}
    fn disconnected(&self, _: ClientId, reason: DisconnectReason) {
        // A program closing is ordinary; one thrown out for breaking the protocol is not.
        if let DisconnectReason::ProtocolError(error) = reason {
            eprintln!("desk: a program was disconnected: {:?}", error);
        }
    }
}

impl State {
    fn time(&self) -> u32 {
        self.started.elapsed().as_millis() as u32
    }

    /// Give a media key to the media player's window, unless a browser has the keyboard.
    /// False when it is to take the ordinary way.
    fn media_key(&mut self, code: u32) -> bool {
        let focused = self.windows.iter().find(|w| self.focus.as_ref() == Some(&w.surface));
        if focused.is_some_and(|w| w.title.ends_with("Chromium") || w.title.ends_with("Google Chrome")) {
            return false;
        }
        let Some(player) = self.windows.iter().find(|w| w.title.ends_with("Media player")).map(|w| w.surface.clone()) else {
            return false;
        };
        let (serial, time) = (self.serial(), self.time());
        for k in self.keyboards.iter().filter(|k| k.id().same_client_as(&player.id())) {
            k.key(serial, time, code, wl_keyboard::KeyState::Pressed);
            k.key(serial, time, code, wl_keyboard::KeyState::Released);
        }
        true
    }

    fn serial(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1);
        self.serial
    }

    fn size_of(surface: &wl_surface::WlSurface) -> (i32, i32) {
        Self::visible_size(surface)
    }

    fn focus_on(&mut self, surface: Option<wl_surface::WlSurface>) {
        if self.focus == surface {
            return;
        }
        let serial = self.serial();
        if let Some(old) = self.focus.take().filter(|s| s.is_alive()) {
            for k in self.keyboards.iter().filter(|k| k.id().same_client_as(&old.id())) {
                k.leave(serial, &old);
            }
        }
        if let Some(new) = &surface {
            for k in self.keyboards.iter().filter(|k| k.id().same_client_as(&new.id())) {
                k.enter(serial, new, Vec::new());
                k.modifiers(serial, self.mods, 0, self.locked, 0);
            }
        }
        self.focus = surface;
        self.dirty = true;
        self.offer_selection();
        self.offer_primary();
        self.osk_focus();
    }

    fn raise(&mut self, i: usize) {
        let w = self.windows.remove(i);
        let s = w.surface.clone();
        self.windows.push(w);
        self.focus_on(Some(s));
        self.dirty = true;
    }

    /// The topmost window at a point and whether the point is on its title bar.
    fn window_at(&self, x: i32, y: i32) -> Option<(usize, bool)> {
        self.windows.iter().enumerate().rev().find_map(|(i, w)| {
            let (ww, wh) = Self::size_of(&w.surface);
            (!w.minimized && w.desk == self.ext.desks.current && ww > 0 && x >= w.x && x < w.x + ww && y >= w.y - TITLE_H && y < w.y + wh).then_some((i, y < w.y))
        })
    }

    /// The window whose edges a point takes hold of, and which edges. Windows above hide
    /// the ones below; fixed and maximized windows have no edges.
    fn edge_hit(&self, x: i32, y: i32) -> Option<(usize, u8)> {
        if self.greeting() || self.menu || self.selecting.is_some() || self.popup.is_some() || !self.ext.popups.is_empty() || y >= self.screen.1 - PANEL_H {
            return None;
        }
        let band = if self.touch { touch::TOUCH_BAND } else { touch::BAND };
        for (i, w) in self.windows.iter().enumerate().rev() {
            let (ww, wh) = Self::size_of(&w.surface);
            if w.minimized || w.desk != self.ext.desks.current || ww <= 0 {
                continue;
            }
            let frame = touch::Frame { x: w.x, y: w.y - TITLE_H, w: ww, h: wh + TITLE_H, title: TITLE_H };
            let edges = touch::edge_at(x, y, frame, band);
            if edges != 0 && !w.fixed && w.restore.is_none() {
                return Some((i, edges));
            }
            if frame.has(x, y) {
                return None;
            }
        }
        None
    }

    /// Keep the edges opposite to the ones being dragged where they were, whatever size
    /// the application has taken so far.
    fn follow_resize(&mut self) {
        if self.settle.as_ref().is_some_and(|(_, t)| t.elapsed().as_millis() > 1000) {
            self.settle = None;
        }
        let Some(r) = self.resize.as_ref().or(self.settle.as_ref().map(|s| &s.0)) else { return };
        if r.edges & (touch::LEFT | touch::TOP) == 0 {
            return;
        }
        let (edges, start) = (r.edges, r.start);
        if let Some(w) = self.windows.iter_mut().find(|w| w.surface == r.surface) {
            let (ww, wh) = Self::size_of(&w.surface);
            let place = touch::anchored(edges, start, (ww, wh));
            if ww > 0 && (w.x, w.y) != place {
                (w.x, w.y) = place;
                self.dirty = true;
            }
        }
    }

    fn ask_size(&mut self, i: usize, w: i32, h: i32) {
        eprintln!("desk: asking window {} for {}x{} at {},{}", i, w, h, self.windows[i].x, self.windows[i].y);
        let serial = self.serial();
        let win = &self.windows[i];
        win.toplevel.configure(w, h, Vec::new());
        win.xdg.configure(serial);
    }

    fn toggle_maximized(&mut self, i: usize) {
        if self.windows[i].fixed {
            return;
        }
        // A resize that just ended must not pull the window back afterwards.
        self.settle = None;
        let (ww, wh) = Self::size_of(&self.windows[i].surface);
        let screen = self.screen;
        let w = &mut self.windows[i];
        let (width, height) = match w.restore.take() {
            Some((x, y, width, height)) => {
                (w.x, w.y) = (x, y);
                (width, height)
            }
            None => {
                w.restore = Some((w.x, w.y, ww, wh));
                (w.x, w.y) = (0, TITLE_H);
                (screen.0, screen.1 - PANEL_H - TITLE_H)
            }
        };
        self.ask_size(i, width, height);
        self.dirty = true;
    }

    /// Half of the screen at a side, or all of it at the top.
    fn snap_window(&mut self, i: usize, side: u8) {
        if self.windows[i].fixed {
            return;
        }
        if side == 1 {
            self.toggle_maximized(i);
            return;
        }
        let (ww, wh) = Self::size_of(&self.windows[i].surface);
        let (width, height) = (self.screen.0 / 2, self.screen.1 - PANEL_H - TITLE_H);
        let w = &mut self.windows[i];
        w.restore.get_or_insert((w.x, w.y, ww, wh));
        (w.x, w.y) = (if side == 0 { 0 } else { width }, TITLE_H);
        self.ask_size(i, width, height);
    }

    fn minimize(&mut self, i: usize) {
        self.windows[i].minimized = true;
        if self.focus.as_ref() == Some(&self.windows[i].surface) {
            let current = self.ext.desks.current;
            let next = self.windows.iter().rev().find(|w| !w.minimized && w.desk == current).map(|w| w.surface.clone());
            self.focus_on(next);
        }
        self.dirty = true;
    }

    /// Windows in the order the task list shows them: as they were opened, those of the
    /// current workspace only.
    fn tasks(&self) -> Vec<usize> {
        let desks: Vec<usize> = self.windows.iter().map(|w| w.desk).collect();
        let mut order = workspace::listed(&desks, self.ext.desks.current);
        order.sort_by_key(|&i| self.windows[i].toplevel.id().protocol_id());
        order
    }

    fn task_width(&self) -> i32 {
        TASK_W.min((self.screen.0 - self.tasks_left() - self.right_w() - workspace::SWITCH_W - 10) / (self.tasks().len() as i32).max(1))
    }

    /// The status area at the right end of the panel.
    fn right_w(&self) -> i32 {
        LINK_W + SOUND_W + if self.battery.is_some() { BATTERY_W } else { 0 } + if self.bluetooth.is_some() { panel::BT_W } else { 0 }
    }

    /// The menu's entries that match what was typed.
    fn menu_items(&self) -> Vec<usize> {
        let labels: Vec<&str> = MENU.iter().map(|m| m.0).collect();
        let mut items = panel::find_entries(&labels, &self.search);
        for browser in [Browser::Chromium, Browser::Chrome] {
            if !browser.installed() {
                items.retain(|&i| MENU[i].1 != [browser.command()]);
            }
        }
        items
    }

    fn popup_rect(&self, p: Popup) -> ui::Rect {
        let (w, h) = self.screen;
        let top = h - PANEL_H;
        match p {
            Popup::Calendar(..) => ui::Rect { x: w - 274, y: top - 270, w: 268, h: 264 },
            Popup::Volume(..) => ui::Rect { x: (w - LINK_W - SOUND_W - 110).max(0), y: top - 140, w: 260, h: 134 },
            Popup::Network => {
                let h = NET_ACTIONS + 2 * POP_ROW + 6;
                ui::Rect { x: (w - NET_W - 6).max(0), y: (top - h - 6).max(0), w: NET_W, h }
            }
            Popup::Desktop(x, y) => {
                let (mw, mh) = (220, DESKTOP_MENU.len() as i32 * ITEM_H + 8);
                ui::Rect { x: x.min(w - mw - 2), y: y.min(top - mh - 2), w: mw, h: mh }
            }
            Popup::Notes => {
                let rows = (self.history.len() as i32).clamp(1, NOTE_ROWS);
                let h = NOTE_LIST + rows * POP_ROW + 6 + POP_ROW + 8;
                ui::Rect { x: (w - NOTE_W - 6).max(0), y: (top - h - 6).max(0), w: NOTE_W.min(w), h }
            }
            Popup::Clips => self.clips_rect(),
        }
    }

    /// The do-not-disturb switch and the "Clear all" button of the notifications popup `r`.
    fn notes_buttons(&self, r: ui::Rect) -> (ui::Rect, ui::Rect) {
        let quiet = ui::Rect { x: r.x + r.w - 196, y: r.y + 6, w: 184, h: POP_ROW };
        let clear = ui::Rect { x: r.x + 12, y: r.y + r.h - POP_ROW - 8, w: 120, h: POP_ROW };
        (quiet, clear)
    }

    /// Open the notifications: the newest at the top, and the bell's dot goes out.
    fn open_notes(&mut self) {
        self.history.seen();
        self.notes_top = 0;
        self.popup = Some(Popup::Notes);
    }

    /// A click inside an open popup.
    fn popup_click(&mut self, p: Popup, x: i32, y: i32) {
        let r = self.popup_rect(p);
        match p {
            Popup::Calendar(year, month) => {
                // The arrows beside the month's name.
                let step = if y < r.y + 66 && y >= r.y + 38 {
                    if x < r.x + 40 { -1 } else if x >= r.x + r.w - 40 { 1 } else { 0 }
                } else {
                    0
                };
                let (year, month) = panel::next_month(year, month, step);
                self.popup = Some(Popup::Calendar(year, month));
            }
            Popup::Volume(level, muted) => {
                self.popup = Some(p);
                // The track with room above and below it: a finger is not a pixel.
                if y >= r.y + 36 && y < r.y + 84 {
                    let level = panel::slider_level(x, r.x + 20, r.w - 40);
                    self.popup = Some(Popup::Volume(level, muted));
                    // Following the finger until it lifts; the level is kept then.
                    self.sliding = true;
                    self.send_level(level);
                } else if mute_rect(r).has(x, y) {
                    self.set_volume(level, !muted);
                }
            }
            Popup::Network => {
                self.popup = Some(p);
                if y >= r.y + NET_HEAD && y < r.y + NET_LIST {
                    if x >= r.x + r.w - 120 {
                        self.wifi.start_scan();
                    }
                } else if y >= r.y + NET_LIST && y < r.y + NET_LIST + NET_ROWS * POP_ROW {
                    let row = ((y - r.y - NET_LIST) / POP_ROW) as usize;
                    let Some(name) = self.wifi.found.get(self.wifi.top + row).map(|f| f.name.clone()) else { return };
                    if self.wifi.current().as_deref() == Some(name.as_str()) {
                        self.wifi.message = format!("Already connected to {}", name);
                    } else if self.wifi.saved.contains(&name) {
                        self.wifi.prefer(&name);
                    } else {
                        // A new network needs its password typed: the Network application asks.
                        self.popup = None;
                        self.launch(&["network"]);
                    }
                } else if y >= r.y + NET_ACTIONS && y < r.y + NET_ACTIONS + 2 * POP_ROW {
                    self.popup = None;
                    if y < r.y + NET_ACTIONS + POP_ROW {
                        self.launch(&["network"]);
                    } else {
                        self.launch(&["settings", "Network"]);
                    }
                }
            }
            Popup::Desktop(..) => match (y - r.y - 4) / ITEM_H {
                0 => self.launch(&["term"]),
                1 => {
                    self.launch(&["new-folder"]);
                    self.notify("New folder made in your home".into());
                }
                2 | 3 => self.launch(&["settings", "Screen"]),
                _ => {
                    (self.link, self.signal) = panel::link();
                    self.battery = panel::battery();
                }
            },
            Popup::Notes => {
                // Rows only show what came; the popup stays open for more reading.
                self.popup = Some(p);
                let (quiet, clear) = self.notes_buttons(r);
                if quiet.has(x, y) {
                    self.history.quiet = !self.history.quiet;
                } else if clear.has(x, y) && !self.history.is_empty() {
                    self.history.clear();
                    self.notes_top = 0;
                }
            }
            Popup::Clips => self.clips_click(x, y),
        }
    }

    /// Set the level while the slider is dragged: not saved yet, and at most every 60 ms
    /// so that a drag does not start a crowd of `sound` processes.
    fn send_level(&mut self, level: u32) {
        self.slid = Instant::now();
        let level = level.to_string();
        if let Ok(child) = Command::new("/bin/sound").args(["volume", &level]).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn() {
            self.children.push(child);
        }
    }

    /// The pointer moved while the volume slider is held.
    fn slide(&mut self) {
        let Some(Popup::Volume(old, muted)) = self.popup else {
            // Closed meanwhile (Esc): nothing to follow.
            self.sliding = false;
            return;
        };
        let r = self.popup_rect(Popup::Volume(old, muted));
        let level = panel::slider_level(self.pointer.0, r.x + 20, r.w - 40);
        self.popup = Some(Popup::Volume(level, muted));
        if level != old && self.slid.elapsed().as_millis() >= 60 {
            self.send_level(level);
        }
    }

    /// The slider let go: the level it ends on is set and kept.
    fn slide_end(&mut self) {
        self.sliding = false;
        if let Some(Popup::Volume(level, muted)) = self.popup {
            self.set_volume(level, muted);
        }
    }

    /// Open the network popup: what is quick to read now, the scan in the background.
    fn open_network(&mut self) {
        self.wifi.message.clear();
        self.wifi.top = 0;
        self.wifi.look();
        self.wifi.start_scan();
        self.popup = Some(Popup::Network);
    }

    /// The wheel over the panel's popups and its sound icon; false when it is for a window.
    fn panel_wheel(&mut self, steps: i32) -> bool {
        if self.greeting() {
            return false;
        }
        let (x, y) = self.pointer;
        let (w, top) = (self.screen.0, self.screen.1 - PANEL_H);
        let step = |level: u32| (level as i32 - steps * 5).clamp(0, 100) as u32;
        match self.popup {
            Some(Popup::Volume(level, muted)) => self.set_volume(step(level), muted),
            Some(Popup::Clips) => self.clips_wheel(steps),
            Some(Popup::Network) if self.popup_rect(Popup::Network).has(x, y) => {
                let most = self.wifi.found.len().saturating_sub(NET_ROWS as usize) as i64;
                self.wifi.top = (self.wifi.top as i64 + steps as i64).clamp(0, most) as usize;
            }
            Some(Popup::Notes) if self.popup_rect(Popup::Notes).has(x, y) => {
                let most = self.history.len().saturating_sub(NOTE_ROWS as usize) as i64;
                self.notes_top = (self.notes_top as i64 + steps as i64).clamp(0, most) as usize;
            }
            // Over the speaker: read the level once; the popup it opens then keeps it.
            _ if y >= top && x >= w - LINK_W - SOUND_W - 6 && x < w - LINK_W - 6 => {
                let (level, muted) = panel::volume().unwrap_or((0, false));
                self.set_volume(step(level), muted);
            }
            _ => return false,
        }
        true
    }

    /// Change the volume from the panel and keep it as the user's choice.
    fn set_volume(&mut self, level: u32, muted: bool) {
        let level_text = level.to_string();
        for args in [vec!["volume", level_text.as_str()], vec![if muted { "mute" } else { "unmute" }]] {
            if let Ok(child) = Command::new("/bin/sound").args(&args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn() {
                self.children.push(child);
            }
        }
        self.launch(&["set-setting", "volume", &level_text]);
        self.popup = Some(Popup::Volume(level, muted));
    }

    fn tasks_left(&self) -> i32 {
        BUTTON_W + 8 + QUICK.len() as i32 * QUICK_W + 6
    }

    fn icon_at(&self, x: i32, y: i32) -> Option<usize> {
        let (col, row) = ((x - 16) / ICON_W, (y - 16) / ICON_H);
        (x >= 16 && y >= 16 && col == 0 && (row as usize) < ICONS.len()).then_some(row as usize)
    }

    fn activate(&mut self, i: usize) {
        // A window on another workspace is brought up there.
        if !self.on_current(i) {
            self.switch_desk(self.windows[i].desk, None);
        }
        self.windows[i].minimized = false;
        self.raise(i);
    }

    fn launch(&mut self, args: &[&str]) {
        if args == ["logout"] {
            self.log_out();
            return;
        }
        if args == ["lock"] {
            self.lock_screen();
            return;
        }
        if args == ["osk"] {
            self.osk_toggle();
            return;
        }
        let Some(session) = &self.session else { return };
        match session.launch(args) {
            Ok(child) => self.children.push(child),
            Err(e) => self.notify(format!("cannot start {}: {}", args[0], e)),
        }
    }

    /// A notification: kept for the bell's list, and shown in the corner for a few seconds
    /// unless the user asked not to be disturbed or the screen is locked (whoever stands at
    /// a locked screen should not read the session's messages).
    fn notify(&mut self, text: String) {
        let time = if self.clock.is_empty() { "--:--" } else { self.clock.as_str() };
        self.history.push(time, &text);
        if self.popup == Some(Popup::Notes) {
            // Being looked at already: nothing unread.
            self.history.seen();
        }
        if !self.history.quiet && !self.screen_locked {
            self.flash(text);
        }
        self.dirty = true;
    }

    /// A short notice in the corner that is not kept: the answer to a key just pressed
    /// (volume, brightness), which would only crowd the list of notifications.
    fn flash(&mut self, text: String) {
        if self.notes.len() == 4 {
            self.notes.remove(0);
        }
        self.notes.push((text, Instant::now()));
        self.dirty = true;
    }

    /// Set the screen's brightness in percent; with `notice`, say so on the screen.
    fn set_brightness(&mut self, percent: u32, notice: bool) {
        let Some(b) = &self.backlight else {
            if notice {
                self.flash("This screen has no brightness control".into());
            }
            return;
        };
        match b.set_percent(percent) {
            Ok(set) if notice => self.flash(format!("Brightness {}%", set)),
            Ok(_) => {}
            Err(e) => self.flash(format!("brightness: {}", e)),
        }
    }

    /// The brightness keys: one step, kept as the user's choice once the keys rest.
    fn brightness_key(&mut self, up: bool) {
        let Some(now) = self.brightness_save.map(|s| s.0).or_else(|| self.backlight.as_ref().and_then(|b| b.percent())) else {
            return self.set_brightness(0, true);
        };
        let next = light::step(now, up);
        self.set_brightness(next, true);
        self.brightness_save = Some((next, Instant::now()));
    }

    /// The night light from the settings and the time of day; the frame is drawn again
    /// when it changes, since the filter is applied as the frame goes to the screen.
    fn read_night_light(&mut self) {
        let home = self.session.as_ref().map(|s| s.user.home.clone());
        let value = |key| setting(home.as_deref(), key).unwrap_or_default();
        let warm = light::night_filter(&value("nightlight="), &value("nightlight-strength="), light::minute_of(&self.clock));
        if warm != self.warm {
            self.warm = warm;
            self.dirty = true;
        }
    }

    /// The screen changed size: keep windows and pointer on it.
    fn resized(&mut self, screen: (i32, i32)) {
        self.screen = screen;
        self.pointer = (self.pointer.0.min(screen.0 - 1), self.pointer.1.min(screen.1 - 1));
        for i in 0..self.windows.len() {
            let w = &mut self.windows[i];
            (w.x, w.y) = (w.x.clamp(0, (screen.0 - 80).max(0)), w.y.clamp(TITLE_H, (screen.1 - PANEL_H - 40).max(TITLE_H)));
            if w.restore.take().is_some() {
                self.ask_size(i, MIN_W.max(screen.0 * 2 / 3), MIN_H.max(screen.1 / 2));
            }
        }
        self.dirty = true;
    }

    fn log_in(&mut self, user: moorust_users::User) {
        let name = user.name.clone();
        match Session::open(user) {
            Ok(s) => {
                // Cards start silent: set the user's volume.
                let volume = setting(Some(&s.user.home), "volume=").unwrap_or_else(|| "70".into());
                if let Ok(child) = Command::new("/bin/sound").args(["volume", &volume]).stderr(std::process::Stdio::null()).spawn() {
                    self.children.push(child);
                }
                // The brightness the user chose last time; the night light follows their settings.
                let brightness = setting(Some(&s.user.home), "brightness=").and_then(|v| v.trim().parse().ok());
                self.session = Some(s);
                if let Some(percent) = brightness {
                    self.set_brightness(percent, false);
                }
                self.read_night_light();
                self.notify(format!("Welcome, {}", name));
            }
            Err(e) => self.notify(format!("cannot log in: {}", e)),
        }
        self.dirty = true;
    }

    fn lock_screen(&mut self) {
        let Some(user) = self.session.as_ref().map(|s| s.user.clone()) else { return };
        if !moorust_users::has_password(&user.name) {
            self.notify(format!("{} has no password: nothing would be locked (passwd {})", user.name, user.name));
            return;
        }
        self.greeter = Greeter::lock(user);
        self.focus_on(None);
        (self.screen_locked, self.menu, self.drag, self.resize, self.held, self.selecting, self.shot, self.dirty) = (true, false, None, None, false, None, None, true);
        self.notes.clear();
    }

    /// Whether the login screen or the lock has the keyboard and mouse.
    fn greeting(&self) -> bool {
        self.session.is_none() || self.screen_locked
    }

    /// Hand the picture to a helper of the user's, which writes it into their folder.
    fn save_shot(&mut self, c: &Canvas, r: ui::Rect) {
        let Some(session) = &self.session else { return };
        let (x, y) = (r.x.clamp(0, c.w - 1), r.y.clamp(0, c.h - 1));
        let (w, h) = (r.w.min(c.w - x).max(1), r.h.min(c.h - y).max(1));
        let mut data = Vec::with_capacity((w * h * 4) as usize);
        for row in y..y + h {
            for p in &c.px[(row * c.w + x) as usize..(row * c.w + x + w) as usize] {
                data.extend_from_slice(&p.to_le_bytes());
            }
        }
        match session.command(&["save-png", &w.to_string(), &h.to_string()]).stdin(std::process::Stdio::piped()).spawn() {
            Ok(mut child) => {
                if let Some(mut pipe) = child.stdin.take() {
                    std::thread::spawn(move || std::io::Write::write_all(&mut pipe, &data));
                }
                self.children.push(child);
            }
            Err(e) => self.notify(format!("screenshot: {}", e)),
        }
    }

    fn log_out(&mut self) {
        for mut child in self.children.drain(..) {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.media.release();
        crate::session::give_sound(0, 0);
        moorust_users::sessions::end(std::process::id());
        self.session = None;
        self.screen_locked = false;
        self.notes.clear();
        // The next one to log in does not read this user's messages.
        self.history = history::History::default();
        self.brightness_save = None;
        self.read_night_light();
        // The next one to log in must not see what this user copied.
        self.ext.clips.clear();
        (self.menu, self.drag, self.resize, self.held, self.dirty) = (false, None, None, false, true);
        // With only an open root account there is nothing to log in to.
        let alone = moorust_users::all().len() == 1 && !moorust_users::has_password("root");
        if !self.boot || alone {
            self.quit = true;
        }
        self.greeter = Greeter::new();
    }

    fn choose(&mut self, choice: Choice) {
        self.dirty = true;
        match choice {
            Choice::None => {}
            Choice::Login(user) if self.screen_locked => {
                // Only the one who locked it opens it again.
                if self.session.as_ref().is_some_and(|s| s.user.uid == user.uid) {
                    (self.screen_locked, self.last_input) = (false, Instant::now());
                    let current = self.ext.desks.current;
                    let top = self.windows.iter().rev().find(|w| !w.minimized && w.desk == current).map(|w| w.surface.clone());
                    self.focus_on(top);
                }
            }
            Choice::Login(user) => self.log_in(user),
            Choice::Restart => drop(Command::new("/bin/reboot").spawn()),
            Choice::ShutDown => drop(Command::new("/bin/poweroff").spawn()),
            Choice::Console => self.quit = true,
        }
    }

    /// A message from an application of the session.
    fn request(&mut self, message: &str) {
        let parts: Vec<&str> = message.split('\0').collect();
        match parts.split_first() {
            Some((&"open", args)) if args.first().is_some_and(|a| APPS.contains(a)) => {
                // Installing is for administrators, not for any program that asks.
                if args[0] != "browser" || !args.get(1).is_some_and(|a| *a == "install" || *a == "setup") {
                    self.launch(args);
                }
            }
            Some((&"shot", [])) => {
                self.shot = Some(ui::Rect { x: 0, y: 0, w: self.screen.0, h: self.screen.1 });
                self.dirty = true;
            }
            Some((&"power", ["restart"])) => self.choose(Choice::Restart),
            Some((&"power", ["off"])) => self.choose(Choice::ShutDown),
            Some((&"eject", [device])) => {
                let said = self.media.eject(device);
                self.notify(said);
            }
            Some((&"mount", [device])) => {
                if let Some((uid, gid)) = self.session.as_ref().map(|s| (s.user.uid, s.user.gid)) {
                    let said = self.media.remount(device, uid, gid);
                    self.notify(said);
                }
            }
            Some((&"notify", [text])) => self.notify(text.chars().take(80).collect()),
            // From Settings: its brightness slider, and "the night light settings changed".
            Some((&"brightness", [value])) => {
                if let Ok(percent) = value.trim().parse() {
                    self.set_brightness(percent, false);
                }
            }
            Some((&"light", [])) => self.read_night_light(),
            _ => {}
        }
    }

    fn menu_top(&self) -> i32 {
        self.screen.1 - PANEL_H - ITEM_H * (self.menu_items().len() as i32).max(1)
    }

    fn pointer_moved(&mut self) {
        let (x, y) = self.pointer;
        self.dirty = true;
        if self.dragging() {
            return self.drag_motion();
        }
        if self.sliding {
            self.slide();
            return;
        }
        if let Some((surface, dx, dy)) = &self.drag {
            let (surface, mut dx, dy) = (surface.clone(), *dx, *dy);
            if let Some((tx, ty)) = self.tear {
                if (x - tx).abs() <= touch::SLOP && (y - ty).abs() <= touch::SLOP {
                    return;
                }
                // Moved for real: now the maximized window gets its old size back.
                self.tear = None;
                if let Some(i) = self.windows.iter().position(|w| w.surface == surface) {
                    if let Some((_, _, width, height)) = self.windows[i].restore.take() {
                        dx = width / 2;
                        self.drag = Some((surface.clone(), dx, dy));
                        self.ask_size(i, width, height);
                    }
                }
            }
            let limit = self.screen.1 - PANEL_H;
            self.snap = match (x, y) {
                (x, _) if x <= 2 => Some(0),
                (x, _) if x >= self.screen.0 - 3 => Some(2),
                (_, y) if y <= 2 => Some(1),
                _ => None,
            };
            let screen_w = self.screen.0;
            if let Some(w) = self.windows.iter_mut().find(|w| w.surface == surface) {
                // Some of the title bar always stays on the screen, to take it back by.
                let width = Self::size_of(&w.surface).0.max(MIN_W);
                (w.x, w.y) = ((x - dx).clamp(80 - width, screen_w - 80), (y - dy).clamp(TITLE_H, limit));
            }
            return;
        }
        if let Some(r) = self.resize.clone() {
            if let Some(i) = self.windows.iter().position(|w| w.surface == r.surface) {
                let (dx, dy) = (x - r.from.0, y - r.from.1);
                let size = touch::resized(r.edges, r.start, dx, dy, (MIN_W, MIN_H), self.screen.1 - PANEL_H, TITLE_H);
                if size != r.asked {
                    self.resize = Some(Resize { asked: size, ..r });
                    self.ask_size(i, size.0, size.1);
                }
            }
            return;
        }
        let target = if self.held {
            self.inside.clone()
        } else if self.menu || y >= self.screen.1 - PANEL_H || self.osk_covers(x, y) {
            None
        } else {
            self.hit(x, y).map(|h| h.0)
        };
        let origin = |s: &wl_surface::WlSurface| self.surface_origin(s);
        let time = self.time();
        let entered = target != self.inside;
        let at = target.as_ref().and_then(origin).map(|(wx, wy)| ((x - wx) as f64, (y - wy) as f64));
        if entered {
            let serial = self.serial.wrapping_add(1);
            self.serial = serial;
            if let Some(old) = self.inside.take().filter(|s| s.is_alive()) {
                for p in self.pointers.iter().filter(|p| p.id().same_client_as(&old.id())) {
                    p.leave(serial, &old);
                    frame(p);
                }
            }
            self.inside = target.clone();
            self.pointer_left();
        }
        if let (Some(s), Some((sx, sy))) = (&target, at) {
            for p in self.pointers.iter().filter(|p| p.id().same_client_as(&s.id())) {
                if entered {
                    p.enter(self.serial, s, sx, sy);
                } else {
                    p.motion(time, sx, sy);
                }
                frame(p);
            }
        }
    }

    fn button(&mut self, code: u32, down: bool) {
        let (x, y) = self.pointer;
        self.dirty = true;
        // During drag and drop the release drops; behind the lock the drag is given up.
        if self.dragging() {
            if !self.greeting() {
                if !down {
                    self.drop_drag();
                }
                return;
            }
            self.end_drag();
        }
        if self.greeting() {
            if down && code == 0x110 {
                let choice = self.greeter.click(self.osk_free(), x, y);
                self.choose(choice);
            }
            return;
        }
        if let Some(start) = self.selecting {
            if down && code == 0x110 {
                self.selecting = Some(Some((x, y)));
            } else if let (false, Some((sx, sy))) = (down, start) {
                self.selecting = None;
                self.shot = Some(ui::Rect { x: x.min(sx), y: y.min(sy), w: (x - sx).abs(), h: (y - sy).abs() });
            }
            return;
        }
        if !down {
            if self.sliding {
                self.slide_end();
                return;
            }
            if let (Some((surface, ..)), Some(side)) = (self.drag.take(), self.snap.take()) {
                if let Some(i) = self.windows.iter().position(|w| w.surface == surface) {
                    self.snap_window(i, side);
                }
            }
            self.drag = None;
            self.tear = None;
            if let Some(r) = self.resize.take() {
                self.settle = Some((r, Instant::now()));
            }
            if self.held {
                self.held = false;
                self.send_button(code, false);
            }
            return;
        }
        // A popup takes the click inside it; any click outside closes it, and a click on
        // the panel button that opened it does nothing more.
        let mut closed = None;
        if let Some(p) = self.popup.take() {
            if self.popup_rect(p).has(x, y) {
                if code == 0x110 {
                    self.popup_click(p, x, y);
                } else {
                    self.popup = Some(p);
                }
                return;
            }
            closed = Some(std::mem::discriminant(&p));
        }
        // An application's own menus (xdg popups) close on a click outside them.
        if self.client_popup_click() {
            return;
        }
        if self.menu {
            self.menu = false;
            let top = self.menu_top();
            if x < MENU_W && y >= top && y < self.screen.1 - PANEL_H {
                if let Some(&i) = self.menu_items().get(((y - top) / ITEM_H) as usize) {
                    self.launch(MENU[i].1);
                }
                return;
            }
            if x < BUTTON_W && y >= self.screen.1 - PANEL_H {
                return;
            }
            // The name and the search field at the top of the menu are not buttons.
            if x < MENU_W && y >= top - MENU_HEAD && y < top {
                self.menu = true;
                return;
            }
        }
        if y >= self.screen.1 - PANEL_H {
            if x < BUTTON_W {
                self.menu = true;
                self.search.clear();
            } else {
                let w = self.screen.0;
                let opened = |p: Popup| closed == Some(std::mem::discriminant(&p));
                if x >= w - 50 {
                    let (year, month, _) = panel::today();
                    let p = Popup::Calendar(year, month);
                    self.popup = (!opened(p)).then_some(p);
                    return;
                }
                if x >= w - 50 - BELL_W {
                    if !opened(Popup::Notes) {
                        self.open_notes();
                    }
                    return;
                }
                if x >= w - LINK_W - 6 {
                    if !opened(Popup::Network) {
                        self.open_network();
                    }
                    return;
                }
                if x >= w - LINK_W - SOUND_W - 6 {
                    let p = Popup::Volume(0, false);
                    if !opened(p) {
                        let (level, muted) = panel::volume().unwrap_or((0, false));
                        self.popup = Some(Popup::Volume(level, muted));
                    }
                    return;
                }
                if self.switcher_click(x) {
                    return;
                }
                if self.bluetooth.is_some() && x >= w - self.right_w() - 6 && x < w - self.right_w() + panel::BT_W {
                    self.launch(&["settings", "Bluetooth"]);
                    return;
                }
                if self.battery.is_some() && x >= w - self.right_w() - 6 {
                    self.launch(&["settings", "Power"]);
                    return;
                }
                if x < self.tasks_left() {
                    let k = (x - BUTTON_W - 8) / QUICK_W;
                    if let Some(q) = QUICK.get(k as usize) {
                        self.launch(&[q.0]);
                    }
                    return;
                }
                let at = (x - self.tasks_left()) / self.task_width().max(1);
                if let Some(&i) = self.tasks().get(at as usize) {
                    // The active window's button puts it away; any other brings it up.
                    if !self.windows[i].minimized && self.focus.as_ref() == Some(&self.windows[i].surface) {
                        self.minimize(i);
                    } else {
                        self.activate(i);
                    }
                }
            }
            return;
        }
        self.settle = None;
        if let Some((i, edges)) = self.edge_hit(x, y) {
            self.raise(i);
            let w = &self.windows[self.windows.len() - 1];
            let (ww, wh) = Self::size_of(&w.surface);
            self.resize = Some(Resize { surface: w.surface.clone(), edges, from: (x, y), start: (w.x, w.y, ww, wh), asked: (ww, wh) });
            return;
        }
        let Some((i, title)) = self.window_at(x, y) else {
            if code == 0x111 {
                self.popup = Some(Popup::Desktop(x, y));
                return;
            }
            // A double click on a desktop icon starts it.
            if let Some(k) = self.icon_at(x, y) {
                if self.clicked_icon.is_some_and(|(j, t)| j == k && t.elapsed().as_millis() < 600) {
                    self.clicked_icon = None;
                    self.launch(ICONS[k].1);
                } else {
                    self.clicked_icon = Some((k, Instant::now()));
                }
            }
            return;
        };
        self.raise(i);
        let top = self.windows.len() - 1;
        let (ww, _) = Self::size_of(&self.windows[top].surface);
        let w = &self.windows[top];
        if title {
            // Close, maximize and minimize, from the right.
            match (w.x + ww - 1 - x) / TITLE_H {
                0 => w.toplevel.close(),
                1 if !w.fixed => self.toggle_maximized(top),
                1 => self.minimize(top),
                2 if !w.fixed => self.minimize(top),
                _ => {
                    let double = self.last_title.is_some_and(|t| t.elapsed().as_millis() < 500);
                    self.last_title = (!double).then(Instant::now);
                    if double {
                        self.toggle_maximized(top);
                    } else {
                        let w = &mut self.windows[top];
                        let mut grab = (x - w.x, y - w.y);
                        if self.touch && w.restore.is_some() {
                            // A finger waits to see whether this is a drag at all.
                            self.drag = Some((w.surface.clone(), grab.0, grab.1));
                            self.tear = Some((x, y));
                        } else if let Some((_, _, width, height)) = w.restore.take() {
                            // Dragging a maximized window gives it its old size back.
                            grab.0 = width / 2;
                            self.drag = Some((w.surface.clone(), grab.0, grab.1));
                            self.ask_size(top, width, height);
                        } else {
                            self.drag = Some((w.surface.clone(), grab.0, grab.1));
                        }
                    }
                }
            }
            return;
        }
        self.pointer_moved();
        self.held = true;
        self.send_button(code, true);
    }

    fn send_button(&mut self, code: u32, down: bool) {
        let (serial, time) = (self.serial(), self.time());
        let Some(s) = self.inside.as_ref().filter(|s| s.is_alive()) else { return };
        let state = if down { wl_pointer::ButtonState::Pressed } else { wl_pointer::ButtonState::Released };
        for p in self.pointers.iter().filter(|p| p.id().same_client_as(&s.id())) {
            p.button(serial, time, code, state);
            frame(p);
        }
    }

    fn key(&mut self, code: u32, down: bool) {
        // Modifier bits as in the keymap: Shift 1, Lock 2, Control 4, Mod1 (Alt) 8, Mod4 (Super) 64.
        let bit = match code {
            42 | 54 => 1,
            29 | 97 => 4,
            56 | 100 => 8,
            125 | 126 => 64,
            _ => 0,
        };
        let before = (self.mods, self.locked);
        // The brightness keys work everywhere, the login screen too: one may need to see it.
        if down && (code == 224 || code == 225) {
            self.brightness_key(code == 225);
            return;
        }
        if self.greeting() {
            if code == 42 || code == 54 {
                self.mods = if down { self.mods | 1 } else { self.mods & !1 };
            } else if code == 58 && down {
                self.locked ^= 2;
            } else if code == 69 && down {
                self.locked ^= 16;
            } else if down {
                // Leaving for the console is for the login screen only, never past a lock.
                if code == 14 && self.mods & 12 == 12 && !self.screen_locked {
                    self.quit = true;
                    return;
                }
                let choice = self.greeter.key(&bytes_for(code, self.mods, self.locked, false));
                self.choose(choice);
                self.mods &= 1;
            }
            return;
        }
        if down && bit == 0 {
            self.refresh_selection();
        }
        if down {
            self.mods |= bit;
            if code == 58 {
                self.locked ^= 2;
            }
            if code == 69 {
                self.locked ^= 16;
            }
        } else {
            self.mods &= !bit;
        }
        if down {
            // Ctrl+Alt+Backspace leaves the desktop; Super opens the menu.
            if code == 14 && self.mods & 12 == 12 {
                self.quit = true;
                return;
            }
            // Workspaces, and the clipboard history.
            if self.desk_key(code) || self.clips_key(code) {
                return;
            }
            // Alt+Tab walks the windows of the workspace, Alt+F4 closes one.
            if code == 15 && self.mods & 8 != 0 {
                self.alt_tab();
                return;
            }
            if code == 62 && self.mods & 8 != 0 {
                if let Some(w) = self.windows.iter().find(|w| self.focus.as_ref() == Some(&w.surface)) {
                    w.toplevel.close();
                }
                return;
            }
            // The volume keys: mute, quieter, louder.
            if let 113..=115 = code {
                let args: &[&str] = match code {
                    113 => &["mute"],
                    114 => &["volume", "-5"],
                    _ => &["volume", "+5"],
                };
                if let Ok(child) = Command::new("/bin/sound").args(args).spawn() {
                    self.children.push(child);
                    self.flash(args.join(" "));
                }
                return;
            }
            // Play, pause, next and so on (a keyboard's or earbuds') go to the media player
            // even when another window has the keyboard, but not away from a browser.
            if matches!(code, 163..=166 | 200 | 201) && self.media_key(code) {
                return;
            }
            // Super+L locks, PrintScreen saves the screen, with Shift a part of it.
            if code == 38 && self.mods & 64 != 0 {
                self.lock_screen();
                self.mods = 0;
                return;
            }
            if code == 99 {
                if self.mods & 1 != 0 {
                    self.selecting = Some(None);
                    self.notify("Drag over the part to save (Esc cancels)".into());
                } else {
                    self.shot = Some(ui::Rect { x: 0, y: 0, w: self.screen.0, h: self.screen.1 });
                    self.dirty = true;
                }
                return;
            }
            if code == 1 && self.selecting.is_some() {
                (self.selecting, self.dirty) = (None, true);
                return;
            }
            if code == 125 {
                self.menu = !self.menu;
                self.search.clear();
                self.popup = None;
                self.dirty = true;
                return;
            }
            if code == 1 && self.popup.is_some() {
                (self.popup, self.dirty) = (None, true);
                return;
            }
            if code == 1 && self.menu {
                self.menu = false;
                self.dirty = true;
                return;
            }
            // Typing into the open menu finds an entry; Enter starts the first one found.
            if self.menu && self.mods & 12 == 0 {
                match code {
                    14 => {
                        self.search.pop();
                    }
                    28 | 96 => {
                        if let Some(&i) = self.menu_items().first() {
                            self.menu = false;
                            self.launch(MENU[i].1);
                        }
                    }
                    _ => {
                        let typed = String::from_utf8_lossy(&bytes_for(code, self.mods, self.locked, false)).into_owned();
                        if typed.chars().all(|c| !c.is_control()) && self.search.chars().count() < 24 {
                            self.search.push_str(&typed);
                        }
                    }
                }
                self.dirty = true;
                return;
            }
        }
        let (serial, time) = (self.serial(), self.time());
        let Some(s) = self.focus.as_ref().filter(|s| s.is_alive()) else { return };
        let state = if down { wl_keyboard::KeyState::Pressed } else { wl_keyboard::KeyState::Released };
        for k in self.keyboards.iter().filter(|k| k.id().same_client_as(&s.id())) {
            if before != (self.mods, self.locked) {
                k.modifiers(serial, self.mods, 0, self.locked, 0);
            }
            k.key(serial, time, code, state);
        }
    }

    fn input(&mut self, event: Event) {
        let (w, h) = self.screen;
        match event {
            Event::Move { dx, dy } => {
                self.touch = false;
                self.pointer = ((self.pointer.0 + dx).clamp(0, w - 1), (self.pointer.1 + dy).clamp(0, h - 1));
                self.pointer_moved();
            }
            Event::Place { x, y, touch } => {
                self.touch = touch;
                if let Some(x) = x {
                    self.pointer.0 = (x * (w - 1) as f64) as i32;
                }
                if let Some(y) = y {
                    self.pointer.1 = (y * (h - 1) as f64) as i32;
                }
                if self.press.is_some() {
                    self.finger_moved();
                } else {
                    self.pointer_moved();
                }
            }
            Event::Button { code, down, touch } => {
                self.touch = touch;
                // The on-screen keyboard first: a finger on it is no gesture for a window.
                if self.osk_button(code, down) {
                    return;
                }
                if touch && code == 0x110 {
                    self.finger(down);
                } else {
                    self.button(code, down);
                }
            }
            // Clients repeat held keys themselves.
            Event::Key { code, down, repeat } => {
                if !repeat {
                    self.key(code, down);
                }
            }
            Event::Wheel(steps) => {
                self.touch = false;
                self.wheel(steps);
            }
        }
    }

    fn wheel(&mut self, steps: i32) {
        // Over the speaker or an open popup, the wheel belongs to the panel.
        if self.panel_wheel(steps) {
            self.dirty = true;
            return;
        }
        let time = self.time();
        if let Some(s) = self.inside.as_ref().filter(|s| s.is_alive()) {
            for p in self.pointers.iter().filter(|p| p.id().same_client_as(&s.id())) {
                p.axis(time, wl_pointer::Axis::VerticalScroll, (steps * 15) as f64);
                frame(p);
            }
        }
    }

    /// A finger touched or left the screen. On a title bar, an edge, the panel or a menu
    /// it acts at once, as a mouse button; on a window's contents or the desktop it waits
    /// to become a tap, a scroll, a drag or a long press.
    fn finger(&mut self, down: bool) {
        let (x, y) = self.pointer;
        if !down {
            let Some(p) = self.press.take() else { return self.button(0x110, false) };
            match p.gesture {
                touch::Gesture::Pending => {
                    self.click_at(p.at, 0x110);
                    self.osk_tapped(p.at);
                }
                touch::Gesture::Drag => self.button(0x110, false),
                touch::Gesture::Scroll | touch::Gesture::Long => {}
            }
            return;
        }
        let waits = !self.greeting()
            && self.selecting.is_none()
            && !self.menu
            && self.popup.is_none()
            && y < self.screen.1 - PANEL_H
            && self.edge_hit(x, y).is_none()
            && self.window_at(x, y).is_none_or(|(_, title)| !title);
        if !waits {
            return self.button(0x110, true);
        }
        // Tell the window where the finger is, so that a scroll goes to it.
        self.pointer_moved();
        self.press = Some(touch::Press::new((x, y)));
    }

    /// A press and a release of a button at a place, as a finger's tap or long press.
    fn click_at(&mut self, at: (i32, i32), code: u32) {
        self.pointer = at;
        self.pointer_moved();
        self.button(code, true);
        self.button(code, false);
    }

    /// The finger moved while it was not yet known what it means, or while it scrolls.
    fn finger_moved(&mut self) {
        let (x, y) = self.pointer;
        let Some(p) = self.press.as_mut() else { return };
        if p.gesture == touch::Gesture::Pending {
            p.gesture = touch::classify(x - p.at.0, y - p.at.1, p.when.elapsed().as_millis());
            match p.gesture {
                touch::Gesture::Drag => {
                    // A drag sideways is a mouse drag: press where the finger went down.
                    let at = p.at;
                    self.pointer = at;
                    self.pointer_moved();
                    self.button(0x110, true);
                    self.pointer = (x, y);
                }
                touch::Gesture::Long => {
                    let at = p.at;
                    self.click_at(at, 0x111);
                    return;
                }
                _ => {}
            }
        }
        let Some(p) = self.press.as_mut() else { return };
        match p.gesture {
            touch::Gesture::Scroll => {
                p.travel += y - p.last;
                p.last = y;
                let (steps, rest) = touch::wheel_steps(p.travel);
                p.travel = rest;
                // The pointer stays with the window being scrolled, as the finger does.
                self.dirty = true;
                if steps != 0 {
                    self.wheel(steps);
                }
            }
            touch::Gesture::Drag => self.pointer_moved(),
            _ => self.dirty = true,
        }
    }

    /// A finger held still long enough: a right click where it is.
    fn tick(&mut self) {
        if let Some((percent, at)) = self.brightness_save {
            if at.elapsed().as_millis() >= 800 {
                self.brightness_save = None;
                self.launch(&["set-setting", "brightness", &percent.to_string()]);
            }
        }
        if let Some(p) = self.press.as_mut().filter(|p| p.gesture == touch::Gesture::Pending) {
            if p.when.elapsed().as_millis() >= touch::LONG_MS {
                p.gesture = touch::Gesture::Long;
                let at = p.at;
                self.click_at(at, 0x111);
            }
        }
        self.follow_resize();
        self.osk_tick();
        self.desk_tick();
        self.clip_tick();
    }

    /// How long the main loop may sleep: less while a finger may become a long press.
    fn wait_ms(&self) -> i32 {
        let wait = match &self.press {
            Some(p) if p.gesture == touch::Gesture::Pending => (touch::LONG_MS.saturating_sub(p.when.elapsed().as_millis()) as i32).clamp(1, 1000),
            _ => 1000,
        };
        self.osk_wait().map_or(wait, |k| k.min(wait)).min(self.desk_wait_ms())
    }

    fn draw(&mut self, c: &mut Canvas) {
        let (w, h) = self.screen;
        // Wallpaper: a quiet vertical gradient.
        let base = wallpaper(self.session.as_ref().map(|x| x.user.home.as_str()));
        for y in 0..h {
            // Darker at the top, lighter below, keeping the colour's own hue.
            let t = 70 + (y * 70 / h.max(1)) as u32;
            let lift = |shift: u32| ((((base >> shift) & 255) * t / 100).min(255)) << shift;
            c.fill(0, y, w, 1, lift(16) | lift(8) | lift(0));
        }
        if self.greeting() {
            // With the on-screen keyboard up, the login screen fits into what is left above it.
            let free = self.osk_free().1;
            self.greeter.draw(&mut Canvas { px: &mut c.px[..(w * free) as usize], w, h: free });
            self.draw_osk(c);
            self.draw_notes(c);
            self.draw_pointer(c);
            return;
        }
        for (k, (label, _, kind)) in ICONS.iter().enumerate() {
            let (x, y) = (16, 16 + k as i32 * ICON_H);
            if self.clicked_icon.is_some_and(|(j, _)| j == k) {
                c.round(x + 4, y, ICON_W - 8, ICON_H - 6, 6, 0x4a5a40);
            }
            ui::icon(c, kind, x + 22, y + 4, 40);
            let lx = x + (ICON_W - crate::canvas::text_width(label)) / 2;
            c.text(lx + 1, y + 50, label, 0x000000);
            c.text(lx, y + 49, label, 0xffffff);
        }
        for win in self.windows.iter().filter(|w| !w.minimized && w.desk == self.ext.desks.current) {
            let (iw, ih) = Self::size_of(&win.surface);
            if iw == 0 {
                continue;
            }
            let active = self.focus.as_ref() == Some(&win.surface);
            let (x, y) = (win.x, win.y - TITLE_H);
            c.shadow(x, y, iw, ih + TITLE_H, if active { 14 } else { 8 });
            let bar = if active { 0x2b2b2b } else { 0x353535 };
            c.round(x - 1, y - 1, iw + 2, ih + TITLE_H + 2, 7, ui::BORDER);
            c.round(x, y, iw, TITLE_H + 8, 6, bar);
            c.fill(x, y + TITLE_H - 1, iw, 1, 0x232323);
            let buttons = if win.fixed { 2 } else { 3 };
            let room = ((iw - 2 * buttons * TITLE_H - 16) / glyph_w()).max(0) as usize;
            let title: String = win.title.chars().take(room).collect();
            let tx = x + (iw - title.chars().count() as i32 * glyph_w()) / 2;
            c.text(tx, y + 5, &title, if active { 0xdadada } else { 0x8a8a8a });
            // Close, maximize, minimize from the right; round, as in Mint-Y.
            let cell = |k: i32| (x + iw - (k + 1) * TITLE_H + TITLE_H / 2, y + TITLE_H / 2);
            let under = |k: i32| {
                let (cx, cy) = cell(k);
                (self.pointer.0 - cx).abs() < TITLE_H / 2 && (self.pointer.1 - cy).abs() < TITLE_H / 2
            };
            let (cx, cy) = cell(0);
            let close = if under(0) { ui::WARN } else if active { ui::ACCENT } else { 0x5a5a5a };
            c.circle(cx, cy, 8, close);
            for d in -3..=3 {
                c.fill(cx + d, cy + d, 2, 2, 0x2b2b2b);
                c.fill(cx + d, cy - d - 1, 2, 2, 0x2b2b2b);
            }
            let others: &[(i32, bool)] = if win.fixed { &[(1, false)] } else { &[(1, true), (2, false)] };
            for &(k, maximize) in others {
                let (cx, cy) = cell(k);
                if under(k) {
                    c.circle(cx, cy, 9, 0x4a4a4a);
                }
                let mark = if active { 0xc8c8c8 } else { 0x7a7a7a };
                if maximize {
                    c.fill(cx - 4, cy - 4, 9, 9, mark);
                    c.fill(cx - 3, cy - 2, 7, 6, if under(k) { 0x4a4a4a } else { bar });
                } else {
                    c.fill(cx - 4, cy + 2, 9, 2, mark);
                }
            }
            self.draw_window(c, &win.surface, win.x, win.y);
            if !win.fixed && win.restore.is_none() {
                for k in 0..3 {
                    c.fill(win.x + iw - 4 - k * 4, win.y + ih - 3, 2, 2, 0x7a7a7a);
                    c.fill(win.x + iw - 3, win.y + ih - 4 - k * 4, 2, 2, 0x7a7a7a);
                }
            }
        }
        self.draw_popups(c);
        let top = h - PANEL_H;
        c.fill(0, top, w, PANEL_H, 0x2f2f2f);
        c.fill(0, top, w, 1, 0x454545);
        let on_menu = self.menu || (self.pointer.1 >= top && self.pointer.0 < BUTTON_W);
        if on_menu {
            c.round(4, top + 4, BUTTON_W - 8, PANEL_H - 8, 4, 0x474747);
        }
        // The Mint leaf: a green disc with a white bar.
        c.circle(20, top + PANEL_H / 2, 9, ui::ACCENT);
        c.fill(16, top + 12, 3, 11, 0xffffff);
        c.fill(16, top + 20, 9, 3, 0xffffff);
        c.text(34, top + 9, "Menu", 0xdadada);
        for (k, (_, kind)) in QUICK.iter().enumerate() {
            let x = BUTTON_W + 8 + k as i32 * QUICK_W;
            if self.pointer.1 >= top && self.pointer.0 >= x && self.pointer.0 < x + QUICK_W - 4 {
                c.round(x, top + 4, QUICK_W - 4, PANEL_H - 8, 4, 0x474747);
            }
            ui::icon(c, kind, x + 5, top + 7, 20);
        }
        let task = self.task_width();
        for (k, i) in self.tasks().into_iter().enumerate() {
            let win = &self.windows[i];
            let x = self.tasks_left() + k as i32 * task;
            let active = self.focus.as_ref() == Some(&win.surface);
            if active {
                c.round(x, top + 4, task - 6, PANEL_H - 8, 4, 0x474747);
                c.fill(x + 4, top + PANEL_H - 6, task - 14, 2, ui::ACCENT);
            } else if !win.minimized {
                c.round(x, top + 4, task - 6, PANEL_H - 8, 4, 0x3a3a3a);
            }
            let title: String = win.title.chars().take(((task - 20) / glyph_w()).max(0) as usize).collect();
            c.text(x + 8, top + 9, &title, if win.minimized { 0x8a8a8a } else { 0xdadada });
        }
        let hover = |from: i32, to: i32| self.pointer.1 >= top && self.pointer.0 >= from && self.pointer.0 < to;
        if hover(w - 50, w) {
            c.round(w - 52, top + 4, 50, PANEL_H - 8, 4, 0x474747);
        }
        // The icon of an open popup stays lit, as it does under the pointer.
        let open = |p: Popup| self.popup.is_some_and(|q| std::mem::discriminant(&q) == std::mem::discriminant(&p));
        if hover(w - LINK_W - SOUND_W - 6, w - LINK_W - 6) || open(Popup::Volume(0, false)) {
            c.round(w - LINK_W - SOUND_W + 4, top + 4, SOUND_W - 12, PANEL_H - 8, 4, 0x474747);
        }
        if hover(w - LINK_W - 6, w - 50 - BELL_W) || open(Popup::Network) {
            c.round(w - LINK_W - 4, top + 4, LINK_W - 48 - BELL_W, PANEL_H - 8, 4, 0x474747);
        }
        let bell = w - 50 - BELL_W;
        if hover(bell, w - 50) || open(Popup::Notes) {
            c.round(bell, top + 4, BELL_W - 2, PANEL_H - 8, 4, 0x474747);
        }
        draw_bell(c, bell + 7, top + 8, self.history.quiet, self.history.unread() > 0);
        c.text(w - 10 - self.clock.len() as i32 * glyph_w(), top + 9, &self.clock, 0xdadada);
        self.draw_switcher(c);
        if let Some((level, charging)) = self.battery {
            // A battery outline filled to its charge; red when low.
            let bx = w - self.right_w() + 4 + if self.bluetooth.is_some() { panel::BT_W } else { 0 };
            let colour = if level <= 15 && !charging { 0xd25454 } else { 0xdadada };
            c.round(bx, top + 10, 24, 14, 2, colour);
            c.fill(bx + 2, top + 12, 20, 10, 0x2f2f2f);
            c.fill(bx + 24, top + 14, 3, 6, colour);
            c.fill(bx + 3, top + 13, (18 * level as i32 / 100).max(1), 8, if charging { ui::ACCENT } else { colour });
            let label = format!("{}%{}", level, if charging { "+" } else { "" });
            c.text(bx + 31, top + 9, &label, 0xdadada);
        }
        if let Some(on) = self.bluetooth {
            panel::draw_bluetooth(c, w - self.right_w() + 8, top + 9, on);
        }
        // Network: WiFi bars lit by the signal, or a wired plug; the warning colour when
        // joined but the router does not answer, red when offline.
        let nx = w - LINK_W;
        let colour = match self.link {
            panel::Link::Wifi | panel::Link::Wired => 0xdadada,
            panel::Link::NoRouter => ui::NOTE,
            panel::Link::Connecting => ui::DIM,
            panel::Link::Offline => 0xd87878,
        };
        if self.link == panel::Link::Wired {
            // Three boxes joined, as wired networks are drawn.
            c.fill(nx + 6, top + 8, 9, 7, colour);
            c.fill(nx + 10, top + 15, 1, 4, colour);
            c.fill(nx + 2, top + 18, 17, 1, colour);
            c.fill(nx + 2, top + 18, 1, 3, colour);
            c.fill(nx + 18, top + 18, 1, 3, colour);
            c.fill(nx, top + 21, 6, 5, colour);
            c.fill(nx + 15, top + 21, 6, 5, colour);
        } else {
            let lit = match self.link {
                panel::Link::Wifi | panel::Link::NoRouter => self.signal.map_or(4, panel::bars),
                _ => 0,
            };
            for b in 0..4 {
                c.fill(nx + b * 5, top + 23 - b * 4, 3, 4 + b * 4, if b < lit { colour } else { 0x5a5a5a });
            }
        }
        c.text(nx + 24, top + 9, self.link.label(), colour);
        // Sound: a speaker.
        let sx = w - LINK_W - SOUND_W + 14;
        c.fill(sx, top + 13, 4, 8, 0xdadada);
        for k in 0..6 {
            c.fill(sx + 4 + k, top + 13 - k, 1, 8 + 2 * k, 0xdadada);
        }
        c.fill(sx + 13, top + 12, 2, 10, 0xdadada);
        c.fill(sx + 17, top + 9, 2, 16, 0xdadada);
        self.draw_osk(c);
        if self.menu {
            let mt = self.menu_top();
            c.shadow(0, mt - MENU_HEAD, MENU_W, top - mt + MENU_HEAD, 10);
            c.round(0, mt - MENU_HEAD, MENU_W, top - mt + MENU_HEAD + 6, 6, 0x2f2f2f);
            let who = self.session.as_ref().map_or("", |s| s.user.name.as_str());
            let hy = mt - MENU_HEAD + 6;
            c.circle(18, hy + 11, 10, ui::ACCENT);
            c.glyph(15, hy + 3, who.chars().next().unwrap_or('?').to_ascii_uppercase(), 0xffffff, true);
            c.text(36, hy + 3, who, 0xdadada);
            // The search field: what was typed, or a hint.
            let field = ui::Rect { x: 8, y: mt - 34, w: MENU_W - 16, h: 26 };
            c.round(field.x, field.y, field.w, field.h, 4, if self.search.is_empty() { 0x454545 } else { ui::ACCENT });
            c.round(field.x + 1, field.y + 1, field.w - 2, field.h - 2, 3, ui::FIELD);
            // A magnifier.
            c.circle(field.x + 13, field.y + 11, 5, 0x9d9d9d);
            c.circle(field.x + 13, field.y + 11, 3, ui::FIELD);
            for k in 0..4 {
                c.fill(field.x + 16 + k, field.y + 15 + k, 2, 2, 0x9d9d9d);
            }
            if self.search.is_empty() {
                c.text(field.x + 26, field.y + 5, "Type to search", ui::DIM);
            } else {
                c.text(field.x + 26, field.y + 5, &format!("{}_", self.search), ui::TEXT);
            }
            let items = self.menu_items();
            if items.is_empty() {
                c.text(14, mt + (ITEM_H - GLYPH_H) / 2, "Nothing found", ui::DIM);
            }
            for (row, &i) in items.iter().enumerate() {
                let (label, args) = MENU[i];
                let y = mt + row as i32 * ITEM_H;
                let first_found = row == 0 && !self.search.is_empty();
                if args.first() == Some(&"lock") && self.search.is_empty() {
                    c.fill(8, y, MENU_W - 16, 1, 0x454545);
                }
                if first_found || (self.pointer.0 < MENU_W && self.pointer.1 >= y && self.pointer.1 < y + ITEM_H) {
                    c.round(4, y + 1, MENU_W - 8, ITEM_H - 2, 4, ui::SELECT);
                }
                let kind = match args {
                    ["term", "top"] => "tasks",
                    ["term", "mc"] => "mc",
                    ["chromium" | "chrome"] => "browser",
                    [first, ..] => first,
                    [] => "logout",
                };
                ui::icon(c, kind, 10, y + 4, 20);
                c.text(40, y + (ITEM_H - GLYPH_H) / 2, label, 0xdadada);
            }
        }
        if let Some(p) = self.popup {
            self.draw_popup(c, p);
        }
        if let Some(Some((sx, sy))) = self.selecting {
            let (x, y) = self.pointer;
            let (l, t, w, h) = (x.min(sx), y.min(sy), (x - sx).abs(), (y - sy).abs());
            for (a, b, cw, ch) in [(l, t, w, 1), (l, t + h, w, 1), (l, t, 1, h), (l + w, t, 1, h)] {
                c.fill(a, b, cw.max(1), ch.max(1), 0xffd75f);
            }
        }
        self.draw_desk_label(c);
        self.draw_notes(c);
        self.draw_drag(c);
        self.draw_pointer(c);
    }

    fn draw_popup(&self, c: &mut Canvas, p: Popup) {
        let r = self.popup_rect(p);
        c.shadow(r.x, r.y, r.w, r.h, 10);
        c.round(r.x - 1, r.y - 1, r.w + 2, r.h + 2, 7, ui::BORDER);
        c.round(r.x, r.y, r.w, r.h, 6, 0x2f2f2f);
        let centre = |c: &mut Canvas, y: i32, text: &str, colour: u32| c.text(r.x + (r.w - text.chars().count() as i32 * glyph_w()) / 2, y, text, colour);
        let hover = |x: i32, y: i32, w: i32, h: i32| self.pointer.0 >= x && self.pointer.0 < x + w && self.pointer.1 >= y && self.pointer.1 < y + h;
        match p {
            Popup::Calendar(year, month) => {
                let (ty, tm, td) = panel::today();
                centre(c, r.y + 12, &panel::long_date(ty, tm, td), ui::TEXT);
                c.fill(r.x + 10, r.y + 34, r.w - 20, 1, 0x454545);
                // The month, with arrows to the others.
                for (ax, mark) in [(r.x + 10, '<'), (r.x + r.w - 34, '>')] {
                    if hover(ax, r.y + 40, 24, 24) {
                        c.round(ax, r.y + 40, 24, 24, 4, 0x474747);
                    }
                    c.glyph(ax + 8, r.y + 44, mark, ui::TEXT, true);
                }
                centre(c, r.y + 44, &format!("{} {}", panel::MONTHS[month as usize - 1], year), ui::TEXT);
                let (cell_w, cell_h, gx, gy) = (34, 26, r.x + 15, r.y + 74);
                for (k, d) in ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"].iter().enumerate() {
                    c.text(gx + k as i32 * cell_w + 9, gy, d, if k >= 5 { 0xb07878 } else { ui::DIM });
                }
                for (k, day) in panel::month_grid(year, month).iter().enumerate() {
                    let Some(day) = day else { continue };
                    let (cx, cy) = (gx + (k % 7) as i32 * cell_w, gy + 22 + (k / 7) as i32 * cell_h);
                    let today = (year, month, *day) == (ty, tm, td);
                    if today {
                        c.round(cx + 3, cy - 3, cell_w - 6, cell_h - 4, 4, ui::ACCENT);
                    }
                    let text = day.to_string();
                    let colour = if today { 0xffffff } else if k % 7 >= 5 { 0xd0a0a0 } else { ui::TEXT };
                    c.text(cx + (cell_w - text.len() as i32 * glyph_w()) / 2, cy + 2, &text, colour);
                }
            }
            Popup::Volume(level, muted) => {
                c.text(r.x + 16, r.y + 12, "Volume", ui::TEXT);
                let value = if muted { format!("{}% muted", level) } else { format!("{}%", level) };
                c.text(r.x + r.w - 16 - value.len() as i32 * glyph_w(), r.y + 12, &value, ui::DIM);
                // The slider: a track, the part up to the level, and a knob big enough to see
                // under a finger.
                let (tx, tw, ty) = (r.x + 20, r.w - 40, r.y + 57);
                c.round(tx, ty, tw, 6, 3, 0x474747);
                let filled = tw * level as i32 / 100;
                c.round(tx, ty, filled.max(6), 6, 3, if muted { 0x6a6a6a } else { ui::ACCENT });
                c.circle(tx + filled, ty + 3, 10, if self.sliding { 0xffffff } else { 0xdadada });
                let mute = mute_rect(r);
                ui::button(c, mute, if muted { "Unmute" } else { "Mute" }, if hover(mute.x, mute.y, mute.w, mute.h) { 0x5a5a5a } else { ui::BUTTON });
                c.text(mute.x + mute.w + 14, mute.y + 8, "wheel: +/-5", ui::DIM);
            }
            Popup::Network => self.draw_network(c, r),
            Popup::Notes => self.draw_history(c, r),
            Popup::Clips => self.draw_clips(c, r),
            Popup::Desktop(..) => {
                for (k, label) in DESKTOP_MENU.iter().enumerate() {
                    let y = r.y + 4 + k as i32 * ITEM_H;
                    if hover(r.x, y, r.w, ITEM_H) {
                        c.round(r.x + 4, y + 1, r.w - 8, ITEM_H - 2, 4, ui::SELECT);
                    }
                    let kind = ["term", "folder", "view", "monitor", "settings"][k];
                    ui::icon(c, kind, r.x + 10, y + 4, 20);
                    c.text(r.x + 40, y + (ITEM_H - GLYPH_H) / 2, label, ui::TEXT);
                }
            }
        }
    }

    /// The network popup: the daemon's status, signal and addresses, the networks in range,
    /// and the ways on to the Network application and Settings.
    fn draw_network(&self, c: &mut Canvas, r: ui::Rect) {
        let v = &self.wifi;
        let hover = |x: i32, y: i32, w: i32, h: i32| self.pointer.0 >= x && self.pointer.0 < x + w && self.pointer.1 >= y && self.pointer.1 < y + h;
        let room = |px: i32| (px / glyph_w()).max(0) as usize;
        let warn = self.link == panel::Link::NoRouter;
        c.text(r.x + 16, r.y + 12, &ui::clip(&v.status, room(r.w - 32)), if warn { ui::NOTE } else { ui::TEXT });
        // Below it, signal and addresses; the last thing asked takes the last line.
        let message = (!v.message.is_empty()).then_some((v.message.as_str(), ui::NOTE));
        let shown = v.info.iter().take(if message.is_some() { 2 } else { 3 }).map(|l| (l.as_str(), ui::DIM)).chain(message);
        for (k, (line, colour)) in shown.enumerate() {
            c.text(r.x + 16, r.y + 34 + k as i32 * 20, &ui::clip(line, room(r.w - 32)), colour);
        }
        c.fill(r.x + 10, r.y + NET_HEAD - 3, r.w - 20, 1, 0x454545);
        let hy = r.y + NET_HEAD;
        c.text(r.x + 16, hy + 8, "Networks", ui::TEXT);
        let again = ui::Rect { x: r.x + r.w - 116, y: hy + 3, w: 104, h: POP_ROW - 6 };
        if v.scanning() {
            c.text(again.x + 4, hy + 8, "Scanning...", ui::DIM);
        } else {
            ui::button(c, again, "Rescan", if hover(again.x, again.y, again.w, again.h) { 0x5a5a5a } else { ui::BUTTON });
        }
        let ly = r.y + NET_LIST;
        if v.found.is_empty() {
            c.text(r.x + 16, ly + 8, if v.scanning() { "Looking for networks..." } else { "No networks to show" }, ui::DIM);
        }
        let current = v.current();
        for (k, f) in v.found.iter().skip(v.top).take(NET_ROWS as usize).enumerate() {
            let y = ly + k as i32 * POP_ROW;
            let here = current.as_deref() == Some(f.name.as_str());
            if hover(r.x, y, r.w, POP_ROW) {
                c.round(r.x + 4, y + 1, r.w - 8, POP_ROW - 2, 4, ui::SELECT);
            } else if here {
                c.round(r.x + 4, y + 1, r.w - 8, POP_ROW - 2, 4, 0x3d4a35);
            }
            for b in 0..4 {
                let lit = b < panel::bars(f.signal);
                c.fill(r.x + 14 + b * 5, y + 22 - b * 4, 3, 4 + b * 4, if lit { ui::TEXT } else { 0x5a5a5a });
            }
            // What clicking does shows on the right: in use, saved (joins), or its security
            // (opens the Network application to type the password).
            let (mark, mark_colour) = if here {
                ("connected", 0xa6be8d)
            } else if v.saved.contains(&f.name) {
                ("saved", ui::TEXT)
            } else {
                (f.security.as_str(), ui::DIM)
            };
            let mark_w = mark.chars().count() as i32 * glyph_w();
            c.text(r.x + r.w - 16 - mark_w, y + 8, mark, mark_colour);
            c.text(r.x + 44, y + 8, &ui::clip(&f.name, room(r.w - 44 - 26 - mark_w)), ui::TEXT);
        }
        // Where the rows shown are among all of them.
        let all = v.found.len() as i32;
        if all > NET_ROWS {
            let track = NET_ROWS * POP_ROW;
            c.fill(r.x + r.w - 5, ly + track * v.top as i32 / all, 3, track * NET_ROWS / all, 0x5a5a5a);
        }
        let ay = r.y + NET_ACTIONS;
        c.fill(r.x + 10, ay - 3, r.w - 20, 1, 0x454545);
        for (k, (label, kind)) in [("Other network...", "network"), ("Network settings", "settings")].into_iter().enumerate() {
            let y = ay + k as i32 * POP_ROW;
            if hover(r.x, y, r.w, POP_ROW) {
                c.round(r.x + 4, y + 1, r.w - 8, POP_ROW - 2, 4, ui::SELECT);
            }
            ui::icon(c, kind, r.x + 12, y + 6, 20);
            c.text(r.x + 44, y + 8, label, ui::TEXT);
        }
    }

    /// The notifications popup: a heading with the do-not-disturb switch, the notifications
    /// newest first with their time, and "Clear all".
    fn draw_history(&self, c: &mut Canvas, r: ui::Rect) {
        let hover = |b: ui::Rect| b.has(self.pointer.0, self.pointer.1);
        let room = |px: i32| (px / glyph_w()).max(0) as usize;
        let (quiet, clear) = self.notes_buttons(r);
        c.text(r.x + 16, r.y + 6 + (POP_ROW - GLYPH_H) / 2, "Notifications", ui::TEXT);
        // The switch: a track lit when on, with a knob at the side that is on.
        if hover(quiet) {
            c.round(quiet.x, quiet.y, quiet.w, quiet.h, 4, 0x474747);
        }
        c.text(quiet.x + 8, quiet.y + (POP_ROW - GLYPH_H) / 2, "Do not disturb", ui::TEXT);
        let (sx, sy) = (quiet.x + quiet.w - 40, quiet.y + 8);
        c.round(sx, sy, 32, 16, 8, if self.history.quiet { ui::ACCENT } else { 0x5a5a5a });
        c.circle(if self.history.quiet { sx + 24 } else { sx + 8 }, sy + 8, 6, 0xffffff);
        c.fill(r.x + 10, r.y + NOTE_LIST - 4, r.w - 20, 1, 0x454545);
        let ly = r.y + NOTE_LIST;
        if self.history.is_empty() {
            c.text(r.x + 16, ly + (POP_ROW - GLYPH_H) / 2, "No notifications", ui::DIM);
        }
        let time_w = 6 * glyph_w();
        for (k, note) in self.history.newest_first().skip(self.notes_top).take(NOTE_ROWS as usize).enumerate() {
            let y = ly + k as i32 * POP_ROW;
            if hover(ui::Rect { x: r.x, y, w: r.w, h: POP_ROW }) {
                c.round(r.x + 4, y + 1, r.w - 8, POP_ROW - 2, 4, 0x3a3a3a);
            }
            let ty = y + (POP_ROW - GLYPH_H) / 2;
            c.text(r.x + 14, ty, &note.time, ui::DIM);
            c.text(r.x + 14 + time_w, ty, &ui::clip(&note.text, room(r.w - 28 - time_w)), ui::TEXT);
        }
        // Where the rows shown are among all of them.
        let all = self.history.len() as i32;
        if all > NOTE_ROWS {
            let track = NOTE_ROWS * POP_ROW;
            c.fill(r.x + r.w - 5, ly + track * self.notes_top as i32 / all, 3, track * NOTE_ROWS / all, 0x5a5a5a);
        }
        c.fill(r.x + 10, clear.y - 5, r.w - 20, 1, 0x454545);
        let colour = if self.history.is_empty() { 0x3a3a3a } else if hover(clear) { 0x5a5a5a } else { ui::BUTTON };
        ui::button(c, clear, "Clear all", colour);
        if self.history.quiet {
            c.text(clear.x + clear.w + 14, clear.y + (POP_ROW - GLYPH_H) / 2, "kept here, not shown", ui::DIM);
        }
    }

    fn draw_notes(&self, c: &mut Canvas) {
        for (i, (text, _)) in self.notes.iter().enumerate() {
            let width = text.chars().count() as i32 * glyph_w() + 40;
            let r = ui::Rect { x: self.screen.0 - width - 12, y: 12 + i as i32 * 44, w: width, h: 36 };
            c.shadow(r.x, r.y, r.w, r.h, 8);
            c.round(r.x - 1, r.y - 1, r.w + 2, r.h + 2, 7, ui::BORDER);
            c.round(r.x, r.y, r.w, r.h, 6, 0x2f2f2f);
            c.circle(r.x + 15, r.y + r.h / 2, 5, ui::ACCENT);
            c.text(r.x + 28, r.y + 10, text, 0xdadada);
        }
    }

    fn draw_pointer(&self, c: &mut Canvas) {
        let (px, py) = self.pointer;
        // Over a window's edge, or resizing: a double arrow.
        let edges = match &self.resize {
            Some(r) => Some(r.edges),
            None if !self.held && self.drag.is_none() && self.press.is_none() => self.edge_hit(px, py).map(|e| e.1),
            None => None,
        };
        if let Some(e) = edges {
            if proto::draw_shape(c, px, py, touch::shape(e)) {
                return;
            }
        }
        if self.draw_cursor(c) {
            return;
        }
        // The mouse pointer: an arrow with a dark edge.
        for row in 0..17 {
            let width = if row < 12 { row + 1 } else { 17 - row };
            c.fill(px, py + row, width, 1, 0x000000);
            if width > 2 && row < 15 {
                c.fill(px + 1, py + row, width - 2, 1, 0xffffff);
            }
        }
    }

    fn send_frames(&mut self) {
        self.all_frames();
    }
}

/// The bell of the notifications, 16 by 18 from (x, y): crossed out for do not disturb, a
/// dot when something came that was not looked at yet.
fn draw_bell(c: &mut Canvas, x: i32, y: i32, quiet: bool, unread: bool) {
    let colour = if quiet { 0x8a8a8a } else { 0xdadada };
    // The dome, widening to the rim, then the rim and the clapper.
    c.circle(x + 8, y + 6, 5, colour);
    c.fill(x + 3, y + 6, 11, 6, colour);
    c.fill(x + 1, y + 12, 15, 2, colour);
    c.fill(x + 6, y + 15, 5, 2, colour);
    if quiet {
        for k in 0..18 {
            c.fill(x + k, y + k, 2, 1, 0x2f2f2f);
            c.fill(x + k - 1, y + k, 1, 1, colour);
        }
    }
    if unread {
        c.circle(x + 15, y + 2, 4, 0x2f2f2f);
        c.circle(x + 15, y + 2, 3, ui::WARN);
    }
}

/// The mute button of the volume popup `r`.
fn mute_rect(r: ui::Rect) -> ui::Rect {
    ui::Rect { x: r.x + 16, y: r.y + 92, w: 110, h: POP_ROW }
}

fn frame(p: &wl_pointer::WlPointer) {
    if p.version() >= 5 {
        p.frame();
    }
}

/// The time of day as `date` prints it, so that the zone chosen with `timezone` applies.
fn clock() -> String {
    Command::new("/bin/date")
        .arg("+%H:%M")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// A `key=value` line of the user's own settings, else of those for everybody.
fn setting(home: Option<&str>, key: &str) -> Option<String> {
    // Only an ordinary small file: reading a pipe would stall the whole desktop.
    let read = |p: String| std::fs::metadata(&p).ok().filter(|m| m.is_file() && m.len() < 4096).and_then(|_| std::fs::read_to_string(p).ok());
    let find = |text: String| text.lines().find_map(|l| l.strip_prefix(key).map(String::from));
    home.and_then(|h| read(format!("{}/.desk.conf", h))).and_then(find).or_else(|| read(settings::CONFIG.into()).and_then(find))
}

fn wallpaper(home: Option<&str>) -> u32 {
    let name = setting(home, "background=").unwrap_or_default();
    settings::BACKGROUNDS.iter().find(|b| b.0 == name).unwrap_or(&settings::BACKGROUNDS[0]).1
}

macro_rules! global {
    ($interface:ty) => {
        impl GlobalDispatch<$interface, ()> for State {
            fn bind(_: &mut Self, _: &DisplayHandle, _: &Client, new: New<$interface>, _: &(), init: &mut DataInit<'_, Self>) {
                init.init(new, ());
            }
        }
    };
}
global!(wl_compositor::WlCompositor);
global!(xdg_wm_base::XdgWmBase);

impl GlobalDispatch<wl_shm::WlShm, ()> for State {
    fn bind(_: &mut Self, _: &DisplayHandle, _: &Client, new: New<wl_shm::WlShm>, _: &(), init: &mut DataInit<'_, Self>) {
        let shm = init.init(new, ());
        shm.format(wl_shm::Format::Argb8888);
        shm.format(wl_shm::Format::Xrgb8888);
    }
}

impl GlobalDispatch<wl_output::WlOutput, ()> for State {
    fn bind(state: &mut Self, _: &DisplayHandle, _: &Client, new: New<wl_output::WlOutput>, _: &(), init: &mut DataInit<'_, Self>) {
        let o = init.init(new, ());
        let (w, h) = state.screen;
        o.geometry(0, 0, 0, 0, wl_output::Subpixel::Unknown, "MooRust".into(), "screen".into(), wl_output::Transform::Normal);
        o.mode(wl_output::Mode::Current | wl_output::Mode::Preferred, w, h, 60000);
        if o.version() >= 2 {
            o.scale(1);
            o.done();
        }
    }
}

impl GlobalDispatch<wl_seat::WlSeat, ()> for State {
    fn bind(_: &mut Self, _: &DisplayHandle, _: &Client, new: New<wl_seat::WlSeat>, _: &(), init: &mut DataInit<'_, Self>) {
        let seat = init.init(new, ());
        seat.capabilities(wl_seat::Capability::Pointer | wl_seat::Capability::Keyboard);
    }
}

/// Requests that need no action.
macro_rules! ignore {
    ($($interface:ty),*) => {$(
        impl Dispatch<$interface, ()> for State {
            fn request(_: &mut Self, _: &Client, _: &$interface, _: <$interface as Resource>::Request, _: &(), _: &DisplayHandle, _: &mut DataInit<'_, Self>) {}
        }
    )*};
}
ignore!(wl_region::WlRegion, wl_output::WlOutput, wl_keyboard::WlKeyboard);

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn request(_: &mut Self, _: &Client, _: &wl_callback::WlCallback, _: wl_callback::Request, _: &(), _: &DisplayHandle, _: &mut DataInit<'_, Self>) {}
}

impl Dispatch<wl_compositor::WlCompositor, ()> for State {
    fn request(_state: &mut Self, _: &Client, _: &wl_compositor::WlCompositor, request: wl_compositor::Request, _: &(), _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        match request {
            wl_compositor::Request::CreateSurface { id } => {
                let s = init.init(id, SurfaceData::default());
                _state.ext.surfaces.push(s);
            }
            wl_compositor::Request::CreateRegion { id } => {
                init.init(id, ());
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_surface::WlSurface, SurfaceData> for State {
    fn request(state: &mut Self, _: &Client, surface: &wl_surface::WlSurface, request: wl_surface::Request, data: &SurfaceData, _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        let Ok(mut pending) = data.pending.lock() else { return };
        match request {
            wl_surface::Request::Attach { buffer, .. } => pending.buffer = Some(buffer),
            wl_surface::Request::Frame { callback } => pending.frames.push(init.init(callback, ())),
            wl_surface::Request::Commit => {
                let attached = pending.buffer.take();
                drop(pending);
                if let Some(buffer) = attached {
                    let image = buffer.as_ref().and_then(copy_buffer).unwrap_or_default();
                    // A window with no picture is not shown at all: say why it went.
                    if let (0, Some(b)) = (image.0, buffer.as_ref().and_then(|b| b.data::<BufferData>())) {
                        let have = b.pool.map.lock().map_or(0, |m| if m.0.is_null() { 0 } else { m.1 });
                        eprintln!(
                            "desk: unusable buffer {}x{} stride {} offset {}: mapped {} bytes, file {} bytes",
                            b.width, b.height, b.stride, b.offset, have, Pool::real_size(&b.pool.fd)
                        );
                    }
                    let alpha = buffer.as_ref().and_then(|b| b.data::<BufferData>()).is_some_and(|b| b.alpha);
                    data.alpha.store(alpha, std::sync::atomic::Ordering::Relaxed);
                    let first = Self::size_of(surface).0 == 0 && image.0 > 0;
                    if let Ok(mut i) = data.image.lock() {
                        *i = image;
                    }
                    if let Some(b) = buffer {
                        b.release();
                    }
                    if first {
                        if let Some(i) = state.windows.iter().position(|w| &w.surface == surface) {
                            // It shows up where the user is now, even if they switched
                            // while it was starting.
                            state.windows[i].desk = state.ext.desks.current;
                            state.raise(i);
                        }
                    }
                }
                state.dirty = true;
            }
            _ => {}
        }
    }
}

/// The pixels of a client's buffer, or nothing if its description does not fit its file.
fn copy_buffer(buffer: &wl_buffer::WlBuffer) -> Option<(i32, i32, Vec<u32>)> {
    let b = buffer.data::<BufferData>()?;
    let map = b.pool.map.lock().ok()?;
    let (w, h) = (b.width, b.height);
    if map.0.is_null() || w <= 0 || h <= 0 || w > 8192 || h > 8192 || b.offset < 0 || b.stride < w.checked_mul(4)? {
        return None;
    }
    let end = b.offset as usize + b.stride as usize * h as usize;
    if end > map.1 || end > Pool::real_size(&b.pool.fd) {
        return None;
    }
    let mut px = vec![0u32; (w * h) as usize];
    for y in 0..h as usize {
        // SAFETY: inside the mapping and inside the file, checked above.
        unsafe {
            let from = map.0.add(b.offset as usize + y * b.stride as usize);
            std::ptr::copy_nonoverlapping(from, px[y * w as usize..].as_mut_ptr().cast::<u8>(), w as usize * 4);
        }
    }
    Some((w, h, px))
}

impl Dispatch<wl_shm::WlShm, ()> for State {
    fn request(_: &mut Self, _: &Client, shm: &wl_shm::WlShm, request: wl_shm::Request, _: &(), _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        if let wl_shm::Request::CreatePool { id, fd, size } = request {
            let size = size.max(0) as usize;
            let map = Pool::map(&fd, size);
            if map.is_null() {
                shm.post_error(wl_shm::Error::InvalidFd, "cannot map the pool");
            }
            init.init(id, Arc::new(Pool { fd, map: Mutex::new((map, size)) }));
        }
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, Arc<Pool>> for State {
    fn request(_: &mut Self, _: &Client, _: &wl_shm_pool::WlShmPool, request: wl_shm_pool::Request, pool: &Arc<Pool>, _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        match request {
            wl_shm_pool::Request::CreateBuffer { id, offset, width, height, stride, format } => {
                let alpha = matches!(format, wayland_server::WEnum::Value(wl_shm::Format::Argb8888));
                init.init(id, BufferData { pool: pool.clone(), offset, width, height, stride, alpha });
            }
            wl_shm_pool::Request::Resize { size } => {
                let Ok(mut m) = pool.map.lock() else { return };
                let size = size.max(0) as usize;
                if size > m.1 {
                    if !m.0.is_null() {
                        // SAFETY: the old mapping, replaced below.
                        unsafe { libc::munmap(m.0.cast(), m.1) };
                    }
                    *m = (Pool::map(&pool.fd, size), size);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, BufferData> for State {
    fn request(_: &mut Self, _: &Client, _: &wl_buffer::WlBuffer, _: wl_buffer::Request, _: &BufferData, _: &DisplayHandle, _: &mut DataInit<'_, Self>) {}
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn request(state: &mut Self, _: &Client, _: &wl_seat::WlSeat, request: wl_seat::Request, _: &(), _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        match request {
            wl_seat::Request::GetPointer { id } => state.pointers.push(init.init(id, ())),
            wl_seat::Request::GetKeyboard { id } => {
                let k = init.init(id, ());
                if let Ok(fd) = keymap_file() {
                    k.keymap(wl_keyboard::KeymapFormat::XkbV1, fd.as_fd(), KEYMAP.len() as u32 + 1);
                }
                if k.version() >= 4 {
                    k.repeat_info(30, 400);
                }
                state.keyboards.push(k);
            }
            _ => {}
        }
    }
}

fn keymap_file() -> std::io::Result<std::fs::File> {
    // SAFETY: a new anonymous file owned by the returned File.
    let fd = unsafe { libc::memfd_create(c"keymap".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut f = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd) };
    f.write_all(KEYMAP.as_bytes())?;
    f.write_all(&[0])?;
    Ok(f)
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for State {
    fn request(_: &mut Self, _: &Client, _: &xdg_wm_base::XdgWmBase, request: xdg_wm_base::Request, _: &(), _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        match request {
            xdg_wm_base::Request::GetXdgSurface { id, surface } => {
                let xdg = init.init(id, surface.clone());
                if let Some(Ok(mut x)) = surface.data::<SurfaceData>().map(|d| d.xdg.lock()) {
                    *x = Some(xdg);
                }
            }
            xdg_wm_base::Request::CreatePositioner { id } => {
                init.init(id, Mutex::new(proto::Positioner::default()));
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, wl_surface::WlSurface> for State {
    fn request(state: &mut Self, _: &Client, xdg: &xdg_surface::XdgSurface, request: xdg_surface::Request, surface: &wl_surface::WlSurface, _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        match request {
            xdg_surface::Request::GetToplevel { id } => {
                let toplevel = init.init(id, ());
                let step = state.next_place % 8;
                state.next_place += 1;
                // Size 0x0: the client chooses its own.
                toplevel.configure(0, 0, Vec::new());
                xdg.configure(state.serial());
                state.windows.push(Window { toplevel, xdg: xdg.clone(), surface: surface.clone(), title: "Window".into(), x: 60 + step * 32, y: 60 + step * 28, minimized: false, restore: None, fixed: false, desk: state.ext.desks.current });
            }
            xdg_surface::Request::GetPopup { id, parent, positioner } => {
                state.get_popup(xdg, surface, id, parent, &positioner, init);
            }
            xdg_surface::Request::SetWindowGeometry { x, y, width, height } => {
                state.window_geometry(surface, (x, y, width, height));
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for State {
    fn request(state: &mut Self, _: &Client, toplevel: &xdg_toplevel::XdgToplevel, request: xdg_toplevel::Request, _: &(), _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        match request {
            xdg_toplevel::Request::SetTitle { title } => {
                if let Some(w) = state.windows.iter_mut().find(|w| &w.toplevel == toplevel) {
                    w.title = title;
                    state.dirty = true;
                }
            }
            xdg_toplevel::Request::Move { .. } => state.client_move(toplevel, None),
            xdg_toplevel::Request::Resize { edges, .. } => state.client_move(toplevel, Some(u32::from(edges) as u8 & 15)),
            xdg_toplevel::Request::SetMaximized | xdg_toplevel::Request::UnsetMaximized | xdg_toplevel::Request::SetFullscreen { .. } | xdg_toplevel::Request::UnsetFullscreen => {
                if let Some(i) = state.windows.iter().position(|w| &w.toplevel == toplevel) {
                    state.toggle_maximized(i);
                }
            }
            xdg_toplevel::Request::SetMinimized => {
                if let Some(i) = state.windows.iter().position(|w| &w.toplevel == toplevel) {
                    state.minimize(i);
                }
            }
            // A largest size means the window is not to be resized.
            xdg_toplevel::Request::SetMaxSize { width, .. } => {
                if let Some(w) = state.windows.iter_mut().find(|w| &w.toplevel == toplevel) {
                    w.fixed = width > 0;
                }
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, toplevel: &xdg_toplevel::XdgToplevel, _: &()) {
        state.windows.retain(|w| &w.toplevel != toplevel);
        let current = state.ext.desks.current;
        let next = state.windows.iter().rev().find(|w| !w.minimized && w.desk == current).map(|w| w.surface.clone());
        if state.focus.as_ref().is_some_and(|f| !state.windows.iter().any(|w| &w.surface == f)) {
            state.focus = None;
            state.focus_on(next);
        }
        state.drag = None;
        state.resize = None;
        state.held = false;
        state.dirty = true;
    }
}

pub fn run(autostart: &[String], boot: bool) -> Result<(), String> {
    let mut output = Output::open()?;
    let mut devices = Vec::new();
    input::scan(&mut devices);
    let mut lights = (u32::MAX, 0);
    if devices.is_empty() {
        return Err("no keyboard or mouse in /dev/input (modprobe evdev)".into());
    }
    // SAFETY: plain getter.
    if unsafe { libc::getuid() } != 0 {
        return Err("the desktop has to be started by root (it then runs your programs as you)".into());
    }
    std::fs::create_dir_all("/run/desk").map_err(|e| e.to_string())?;
    // Everybody may pass through; the socket itself belongs to whoever is logged in.
    let _ = std::fs::set_permissions("/run/desk", std::os::unix::fs::PermissionsExt::from_mode(0o755));
    let _ = std::fs::remove_file(SOCKET);
    let listener = UnixListener::bind(SOCKET).map_err(|e| format!("{}: {}", SOCKET, e))?;
    let _ = std::fs::set_permissions(SOCKET, std::os::unix::fs::PermissionsExt::from_mode(0o600));
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;

    let mut display: Display<State> = Display::new().map_err(|e| e.to_string())?;
    let mut dh = display.handle();
    dh.create_global::<State, wl_compositor::WlCompositor, _>(4, ());
    dh.create_global::<State, wl_shm::WlShm, _>(1, ());
    dh.create_global::<State, wl_output::WlOutput, _>(2, ());
    dh.create_global::<State, wl_seat::WlSeat, _>(5, ());
    dh.create_global::<State, xdg_wm_base::XdgWmBase, _>(3, ());
    proto::globals(&dh);
    osk::globals(&dh);

    let mut screen = (output.width, output.height);
    let mut state = State {
        screen,
        windows: Vec::new(),
        pointers: Vec::new(),
        keyboards: Vec::new(),
        pointer: (screen.0 / 2, screen.1 / 2),
        inside: None,
        focus: None,
        drag: None,
        resize: None,
        settle: None,
        touch: false,
        press: None,
        tear: None,
        held: false,
        menu: false,
        dirty: true,
        mods: 0,
        // Num Lock on, as on the text console.
        locked: 16,
        serial: 0,
        started: Instant::now(),
        children: Vec::new(),
        next_place: 0,
        last_title: None,
        clock: String::new(),
        quit: false,
        boot,
        session: None,
        greeter: Greeter::new(),
        notes: Vec::new(),
        snap: None,
        clicked_icon: None,
        media: Media::default(),
        link: panel::Link::Offline,
        signal: None,
        wifi: panel::WifiView::default(),
        sliding: false,
        slid: Instant::now(),
        screen_locked: false,
        last_input: Instant::now(),
        selecting: None,
        shot: None,
        ext: proto::Extra::default(),
        popup: None,
        search: String::new(),
        battery: panel::battery(),
        history: history::History::default(),
        notes_top: 0,
        backlight: light::Backlight::find(std::path::Path::new(light::BACKLIGHTS)),
        brightness_save: None,
        warm: None,
        osk: osk::Osk::default(),
        bluetooth: panel::bluetooth(),
    };
    // Typed at the console, it is the console's root. At boot, ask who is there, unless
    // there is only an open root account.
    let alone = moorust_users::all().len() == 1 && !moorust_users::has_password("root");
    if !boot || alone {
        if let Some(root) = moorust_users::lookup("root") {
            state.log_in(root);
        }
    }
    for command in autostart {
        state.launch(&["term", command]);
    }
    let mut back = vec![0u32; (screen.0 * screen.1) as usize];
    let mut lock_after: Option<u64> = Some(10);
    // For Settings to list.
    let _ = std::fs::write("/run/desk/modes", output.sizes().join("\n"));
    let mut media_looked = Instant::now();
    let mut asked = Instant::now();
    let mut scanned = Instant::now();
    let mut warnings = crate::warnings::Warnings::default();
    state.clock = clock();
    state.read_night_light();
    (state.link, state.signal) = panel::link();
    let mut events = Vec::new();
    while !state.quit {
        let mut fds: Vec<libc::pollfd> = [listener.as_raw_fd(), display.backend().poll_fd().as_raw_fd()]
            .into_iter()
            .chain([state.session.as_ref().map_or(-1, |s| s.requests.as_raw_fd())])
            .chain(devices.iter().map(|d| d.file.as_raw_fd()))
            .map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 })
            .collect();
        // SAFETY: a valid array of pollfd of the given length.
        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, state.wait_ms()) };
        while let Ok((stream, _)) = listener.accept() {
            let _ = dh.insert_client(stream, Arc::new(Quiet));
        }
        for d in &mut devices {
            d.read(&mut events);
        }
        // An unplugged device would otherwise keep waking the loop.
        let gone: Vec<usize> = (0..devices.len()).filter(|&i| fds[i + 3].revents & (libc::POLLHUP | libc::POLLERR) != 0).collect();
        for i in gone.into_iter().rev() {
            devices.remove(i);
        }
        if scanned.elapsed().as_secs() >= 2 {
            scanned = Instant::now();
            input::scan(&mut devices);
        }
        for e in events.drain(..) {
            state.last_input = Instant::now();
            state.input(e);
        }
        // Keyboard lights follow the locks (also on keyboards plugged in later).
        if lights != (state.locked, devices.len()) {
            lights = (state.locked, devices.len());
            for d in &mut devices {
                d.show_locks(state.locked);
            }
        }
        if let (Some(minutes), false) = (lock_after, state.screen_locked) {
            if minutes > 0 && state.session.is_some() && state.last_input.elapsed().as_secs() >= minutes * 60 {
                state.lock_screen();
                // Without a password there is nothing to lock; do not ask again at once.
                state.last_input = Instant::now();
            }
        }
        let mut message = [0u8; 4096];
        let mut requests = Vec::new();
        if let Some(session) = &state.session {
            while let Ok(n) = session.requests.recv(&mut message) {
                requests.push(String::from_utf8_lossy(&message[..n]).into_owned());
            }
        }
        for r in requests {
            state.request(&r);
        }
        if media_looked.elapsed().as_secs() >= 2 {
            media_looked = Instant::now();
            if let Some((uid, gid)) = state.session.as_ref().map(|s| (s.user.uid, s.user.gid)) {
                for news in state.media.scan(uid, gid) {
                    state.notify(news);
                }
            }
        }
        if state.notes.iter().any(|(_, t)| t.elapsed().as_secs() >= 5) {
            state.notes.retain(|(_, t)| t.elapsed().as_secs() < 5);
            state.dirty = true;
        }
        display.dispatch_clients(&mut state).map_err(|e| e.to_string())?;
        state.tick();
        state.pointers.retain(|p| p.is_alive());
        state.keyboards.retain(|k| k.is_alive());
        state.children.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
        // The network popup's scan ends on its own time; the loop wakes at least each second.
        if state.wifi.poll() {
            state.dirty = true;
        }
        if asked.elapsed().as_secs() >= 5 {
            asked = Instant::now();
            let now = clock();
            // Also picks up a new background.
            state.dirty = true;
            state.clock = now;
            (state.link, state.signal) = panel::link();
            if state.popup == Some(Popup::Network) {
                state.wifi.look();
            }
            state.battery = panel::battery();
            state.bluetooth = panel::bluetooth();
            for note in warnings.news(state.session.is_some() && !state.screen_locked) {
                state.notify(note);
            }
            let home = state.session.as_ref().map(|s| s.user.home.clone());
            let value = |key| setting(home.as_deref(), key).unwrap_or_default();
            crate::keys::set_layout(&value("keyboard="));
            if output.configure(&value("mode="), value("scale=").parse().unwrap_or(1)) {
                screen = (output.width, output.height);
                back = vec![0; (screen.0 * screen.1) as usize];
                state.resized(screen);
            }
            lock_after = setting(state.session.as_ref().map(|s| s.user.home.as_str()), "lock=").and_then(|v| v.parse().ok()).or(Some(10));
            // Also turns the evening schedule on and off as the clock passes its hours.
            state.read_night_light();
        }
        if state.dirty {
            state.dirty = false;
            let mut canvas = Canvas { px: &mut back, w: screen.0, h: screen.1 };
            state.draw(&mut canvas);
            if let Some(area) = state.shot.take() {
                state.save_shot(&canvas, area);
            }
            // The night light is laid over only on the way to the screen: the picture kept
            // in `back`, which screenshots are taken from, stays true to its colours.
            output.present(&back, state.warm);
            state.send_frames();
        }
        display.flush_clients().map_err(|e| e.to_string())?;
    }
    for mut child in state.children {
        let _ = child.kill();
        let _ = child.wait();
    }
    let _ = std::fs::remove_file(SOCKET);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_words_name_menu_entries() {
        // A renamed entry would quietly lose its other words.
        for (label, _) in panel::MENU_WORDS {
            assert!(MENU.iter().any(|m| m.0 == label), "{} is not in the menu", label);
        }
        let labels: Vec<&str> = MENU.iter().map(|m| m.0).collect();
        for (typed, wanted) in [("konsol", "Terminal"), ("berkas", "File explorer"), ("files", "File explorer"), ("pengaturan", "Settings"), ("terminal", "Terminal")] {
            let first = panel::find_entries(&labels, typed).first().map(|&i| MENU[i].0);
            assert_eq!(first, Some(wanted), "typed {}", typed);
        }
    }
}
