//! The on-screen keyboard, drawn by the compositor itself.
//!
//! The test machine is a touch screen that often has no keyboard at all, so the keyboard
//! has to work everywhere, the login screen and the lock included; that is why it is part
//! of the compositor and not a separate client. Its keys go through `State::key` exactly
//! as physical ones do, so every client sees ordinary wl_keyboard events.
//!
//! It opens from the keyboard icon on the panel (or the one on the login screen), and by
//! itself when the last input was a finger and a text field gets the keyboard: clients tell
//! that through zwp_text_input_v3 (GTK, Chromium and the desktop's own applications do).
//!
//! The pure part (layout, hit testing, the Shift/Ctrl/Alt state) is kept apart from the
//! compositor so that it can be tested.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use wayland_protocols::wp::text_input::zv3::server::{zwp_text_input_manager_v3, zwp_text_input_v3};
use wayland_server::backend::ClientId;
use wayland_server::protocol::wl_surface;
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource};

use super::{State, BUTTON_W, PANEL_H, QUICK, QUICK_W};
use crate::canvas::{glyph_w, Canvas, GLYPH_H};
use crate::keys;
use crate::ui::{self, Rect};

/// What a key of the on-screen keyboard does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Act {
    /// A key of the main block by its key code: its label comes from the layout in use.
    Key(u32),
    /// A character of the symbols page: typed with whatever key (and Shift) gives it.
    Sym(char),
    Esc,
    Tab,
    Back,
    Enter,
    Space,
    Left,
    Right,
    Up,
    Down,
    Shift,
    Ctrl,
    Alt,
    /// Letters to symbols and back.
    Page,
    Hide,
}

impl Act {
    /// The key code of a key that is the same in every layout.
    fn code(self) -> Option<u32> {
        Some(match self {
            Act::Esc => 1,
            Act::Tab => 15,
            Act::Back => 14,
            Act::Enter => 28,
            Act::Space => 57,
            Act::Left => 105,
            Act::Right => 106,
            Act::Up => 103,
            Act::Down => 108,
            _ => return None,
        })
    }

    /// Held down, these keys repeat, as Backspace and the arrows do on a real keyboard.
    pub fn repeats(self) -> bool {
        matches!(self, Act::Back | Act::Left | Act::Right | Act::Up | Act::Down)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Page {
    #[default]
    Letters,
    Symbols,
}

/// Shift is one-shot: it applies to the next key only. Tapped twice quickly it stays on
/// (caps lock) for letters, until tapped again.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Shift {
    #[default]
    Off,
    Once,
    Locked,
}

/// Two taps of Shift closer than this lock it.
const DOUBLE_MS: u128 = 400;
/// A held key starts repeating after this, then repeats this often.
const REPEAT_DELAY: Duration = Duration::from_millis(400);
const REPEAT_EVERY: Duration = Duration::from_millis(50);
/// Key widths are counted in quarters of a letter key; every row is this many.
const ROW_Q: i32 = 60;

/// A key and where it is on the screen. The rectangles of a page tile the keyboard with no
/// gaps, so that a finger landing between two keys still presses one of them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Key {
    pub act: Act,
    pub rect: Rect,
}

/// The rows of a page: each key with its width in quarters.
fn rows(page: Page) -> Vec<Vec<(Act, i32)>> {
    let keys = |codes: std::ops::RangeInclusive<u32>| codes.map(|c| (Act::Key(c), 4));
    let syms = |s: &'static str| s.chars().map(|c| (Act::Sym(c), 4));
    let bottom = vec![(Act::Page, 6), (Act::Alt, 5), (Act::Space, 31), (Act::Left, 4), (Act::Down, 4), (Act::Right, 4), (Act::Hide, 6)];
    match page {
        // The main block of the layout as it is on a real keyboard, so that Dvorak and
        // Colemak users find their keys where they expect them.
        Page::Letters => vec![
            [(Act::Esc, 4)].into_iter().chain(keys(2..=13)).chain([(Act::Back, 8)]).collect(),
            [(Act::Tab, 6)].into_iter().chain(keys(16..=27)).chain([(Act::Key(43), 6)]).collect(),
            [(Act::Ctrl, 6)].into_iter().chain(keys(30..=41)).chain([(Act::Enter, 6)]).collect(),
            [(Act::Shift, 8)].into_iter().chain(keys(44..=53)).chain([(Act::Up, 4), (Act::Shift, 8)]).collect(),
            bottom,
        ],
        // Digits and every symbol without needing Shift.
        Page::Symbols => vec![
            [(Act::Esc, 4)].into_iter().chain(syms("1234567890-=")).chain([(Act::Back, 8)]).collect(),
            [(Act::Tab, 6)].into_iter().chain(syms("!@#$%^&*()_+")).chain([(Act::Sym('\\'), 6)]).collect(),
            [(Act::Ctrl, 6)].into_iter().chain(syms("`~[]{}<>;:'\"")).chain([(Act::Enter, 6)]).collect(),
            [(Act::Shift, 8)].into_iter().chain(syms(",./?!|-+=*")).chain([(Act::Up, 4), (Act::Shift, 8)]).collect(),
            bottom,
        ],
    }
}

/// The height of a row of keys: 56 pixels on a 1080-line screen and in proportion on
/// others, never so small that a finger misses a key.
pub fn row_h(screen_h: i32) -> i32 {
    (screen_h * 56 / 1080).clamp(40, 90)
}

/// Where the keyboard is: across the bottom, ending at `bottom` (the panel's top, or the
/// screen's bottom where there is no panel). On very wide screens it stays as wide as
/// hands reach, centred.
pub fn area(screen: (i32, i32), bottom: i32) -> Rect {
    let kh = row_h(screen.1);
    let pad = kh / 8;
    let w = screen.0.min(kh * 28);
    let h = 5 * kh + 2 * pad;
    Rect { x: (screen.0 - w) / 2, y: bottom - h, w, h }
}

/// The keys of a page laid out over the keyboard's area.
pub fn layout(page: Page, area: Rect) -> Vec<Key> {
    let pad = (area.h / 42).max(2);
    let inner = Rect { x: area.x + pad, y: area.y + pad, w: area.w - 2 * pad, h: area.h - 2 * pad };
    let mut out = Vec::new();
    for (r, row) in rows(page).into_iter().enumerate() {
        let (top, next) = (inner.y + r as i32 * inner.h / 5, inner.y + (r as i32 + 1) * inner.h / 5);
        let mut q = 0;
        for (act, width) in row {
            let (left, right) = (inner.x + q * inner.w / ROW_Q, inner.x + (q + width) * inner.w / ROW_Q);
            out.push(Key { act, rect: Rect { x: left, y: top, w: right - left, h: next - top } });
            q += width;
        }
    }
    out
}

/// The key a point presses: the one it is on, or the nearest one for a point in the
/// keyboard's margin. Nothing outside the keyboard.
pub fn key_at(keys: &[Key], area: Rect, x: i32, y: i32) -> Option<usize> {
    if !area.has(x, y) {
        return None;
    }
    let distance = |r: &Rect| {
        let dx = (r.x - x).max(x - (r.x + r.w - 1)).max(0);
        let dy = (r.y - y).max(y - (r.y + r.h - 1)).max(0);
        dx * dx + dy * dy
    };
    (0..keys.len()).min_by_key(|&i| distance(&keys[i].rect))
}

/// The state of the keyboard's own modifiers and page.
#[derive(Debug, Default)]
pub struct Board {
    pub page: Page,
    pub shift: Shift,
    pub ctrl: bool,
    pub alt: bool,
    /// When Shift was last tapped: a second tap soon after locks it.
    shift_at: Option<Instant>,
    /// The layout the letters come from, as an index into `keys::LAYOUTS`.
    pub layout: usize,
}

impl Board {
    /// What a key shows: the letters as they would be typed now.
    pub fn label(&self, act: Act) -> String {
        match act {
            Act::Key(code) => {
                let plain = keys::label_in(self.layout, code, false).unwrap_or(' ');
                let shifted = match self.shift {
                    Shift::Off => false,
                    Shift::Once => true,
                    // Caps lock is for letters only: digits stay digits.
                    Shift::Locked => plain.is_ascii_lowercase(),
                };
                keys::label_in(self.layout, code, shifted).unwrap_or(plain).to_string()
            }
            Act::Sym(c) => c.to_string(),
            Act::Esc => "Esc".into(),
            Act::Tab => "Tab".into(),
            Act::Back => "Bksp".into(),
            Act::Enter => "Enter".into(),
            Act::Space => keys::LAYOUTS.get(self.layout).copied().unwrap_or("").into(),
            Act::Shift if self.shift == Shift::Locked => "CAPS".into(),
            Act::Shift => "Shift".into(),
            Act::Ctrl => "Ctrl".into(),
            Act::Alt => "Alt".into(),
            Act::Page if self.page == Page::Letters => "?123".into(),
            Act::Page => "ABC".into(),
            Act::Hide => "Hide".into(),
            // Arrows are drawn, not written.
            Act::Left | Act::Right | Act::Up | Act::Down => String::new(),
        }
    }

    /// Whether a modifier key is lit.
    pub fn lit(&self, act: Act) -> bool {
        match act {
            Act::Shift => self.shift != Shift::Off,
            Act::Ctrl => self.ctrl,
            Act::Alt => self.alt,
            _ => false,
        }
    }

    /// A tap on a key: the key events it makes, as (key code, pressed) in order.
    /// Modifiers are pressed around the key and let go after it, as fingers on a real
    /// keyboard would, and the one-shot ones are then spent.
    pub fn tap(&mut self, act: Act, now: Instant) -> Vec<(u32, bool)> {
        let (code, shift) = match act {
            Act::Shift => {
                let double = self.shift_at.is_some_and(|t| now.duration_since(t).as_millis() < DOUBLE_MS);
                self.shift = match self.shift {
                    Shift::Off => Shift::Once,
                    Shift::Once if double => Shift::Locked,
                    _ => Shift::Off,
                };
                self.shift_at = Some(now);
                return Vec::new();
            }
            Act::Ctrl => {
                self.ctrl = !self.ctrl;
                return Vec::new();
            }
            Act::Alt => {
                self.alt = !self.alt;
                return Vec::new();
            }
            Act::Page => {
                self.page = if self.page == Page::Letters { Page::Symbols } else { Page::Letters };
                return Vec::new();
            }
            Act::Hide => return Vec::new(),
            Act::Key(code) => {
                let letter = keys::label_in(self.layout, code, false).is_some_and(|c| c.is_ascii_lowercase());
                (code, self.shift == Shift::Once || (self.shift == Shift::Locked && letter))
            }
            Act::Sym(c) => match keys::find_in(self.layout, c) {
                Some(found) => found,
                None => return Vec::new(),
            },
            other => match other.code() {
                // Shift+arrows selects, Shift+Tab goes back; caps lock does not do that.
                Some(code) => (code, self.shift == Shift::Once),
                None => return Vec::new(),
            },
        };
        let mods: Vec<u32> = [(self.ctrl, 29), (self.alt, 56), (shift, 42)].into_iter().filter(|m| m.0).map(|m| m.1).collect();
        let mut out: Vec<(u32, bool)> = mods.iter().map(|&m| (m, true)).collect();
        out.extend([(code, true), (code, false)]);
        out.extend(mods.iter().rev().map(|&m| (m, false)));
        if self.shift == Shift::Once {
            self.shift = Shift::Off;
        }
        (self.ctrl, self.alt) = (false, false);
        out
    }
}

/// A key held down under a finger or the mouse button.
#[derive(Debug)]
struct Held {
    rect: Rect,
    /// What a repeat sends again, and when; nothing for keys that do not repeat.
    events: Vec<(u32, bool)>,
    next: Option<Instant>,
}

/// What a client's text input has said, as committed.
#[derive(Default)]
pub struct Field {
    enabled: bool,
    /// Where the text cursor is, in the surface's coordinates.
    cursor: Option<Rect>,
    /// Requests since the last commit.
    next_enabled: Option<bool>,
    next_cursor: Option<Rect>,
    reset: bool,
}

/// Everything the compositor keeps for the keyboard.
#[derive(Default)]
pub struct Osk {
    pub board: Board,
    pub shown: bool,
    /// Shown by itself for a text field: it goes again when the field does.
    auto: bool,
    held: Option<Held>,
    inputs: Vec<zwp_text_input_v3::ZwpTextInputV3>,
    /// The surface the text inputs were last told has the keyboard.
    entered: Option<wl_surface::WlSurface>,
    /// The focused client had a text field enabled, as last seen.
    field_on: bool,
    /// A window moved up out of the keyboard's way: its surface, where it was, where it is.
    lifted: Option<(wl_surface::WlSurface, i32, i32)>,
    /// The login or lock screen was up, as last seen.
    was_greeting: bool,
    /// Hidden by hand on the login screen: a finger does not bring it back there.
    declined: bool,
}

/// The keyboard button of the login and lock screens, which have no panel.
fn greeter_button(screen: (i32, i32)) -> Rect {
    Rect { x: screen.0 - 64, y: screen.1 - 42, w: 48, h: 30 }
}

impl State {
    fn osk_bottom(&self) -> i32 {
        if self.greeting() {
            self.screen.1
        } else {
            self.screen.1 - PANEL_H
        }
    }

    /// The keyboard's place, while it is shown.
    pub(super) fn osk_area(&self) -> Option<Rect> {
        self.osk.shown.then(|| area(self.screen, self.osk_bottom()))
    }

    /// The screen above the keyboard: the login screen fits itself into it.
    pub(super) fn osk_free(&self) -> (i32, i32) {
        (self.screen.0, self.osk_area().map_or(self.screen.1, |a| a.y))
    }

    pub(super) fn osk_covers(&self, x: i32, y: i32) -> bool {
        self.osk_area().is_some_and(|a| a.has(x, y))
    }

    fn osk_show(&mut self, auto: bool) {
        (self.osk.shown, self.osk.auto, self.dirty) = (true, auto, true);
        self.osk_place();
    }

    fn osk_hide(&mut self) {
        (self.osk.shown, self.osk.auto, self.dirty) = (false, false, true);
        self.osk.board = Board::default();
        self.osk_place();
    }

    /// The keyboard icon on the panel.
    pub(super) fn osk_toggle(&mut self) {
        if self.osk.shown {
            self.osk_hide();
            self.osk.declined = self.greeting();
        } else {
            self.osk_show(false);
        }
    }

    /// A mouse button or a finger, before anything else sees it. Returns whether the
    /// keyboard took it: then no window, and no touch gesture, gets it.
    pub(super) fn osk_button(&mut self, code: u32, down: bool) -> bool {
        let (x, y) = self.pointer;
        if !down {
            // The release of a press the keyboard took is the keyboard's too.
            if self.osk.held.take().is_some() {
                self.dirty = true;
                return true;
            }
            return false;
        }
        if self.greeting() && !self.osk.shown && greeter_button(self.screen).has(x, y) {
            self.osk.held = Some(Held { rect: greeter_button(self.screen), events: Vec::new(), next: None });
            self.osk_toggle();
            return true;
        }
        let Some(a) = self.osk_area().filter(|a| a.has(x, y)) else { return false };
        // The start menu and the panel's popups lie over the keyboard and keep their clicks.
        if self.menu && x < super::MENU_W {
            return false;
        }
        if self.popup.is_some_and(|p| self.popup_rect(p).has(x, y)) {
            return false;
        }
        let keys = layout(self.osk.board.page, a);
        let Some(i) = key_at(&keys, a, x, y) else { return true };
        let key = keys[i];
        self.osk.held = Some(Held { rect: key.rect, events: Vec::new(), next: None });
        self.dirty = true;
        if code != 0x110 {
            return true;
        }
        self.osk.board.layout = keys::layout();
        let now = Instant::now();
        let events = self.osk.board.tap(key.act, now);
        if key.act == Act::Hide {
            self.osk_hide();
            self.osk.declined = self.greeting();
            return true;
        }
        for &(code, down) in &events {
            self.key(code, down);
        }
        if key.act.repeats() {
            self.osk.held = Some(Held { rect: key.rect, events, next: Some(now + REPEAT_DELAY) });
        }
        true
    }

    /// A finger tapped a window's contents: if it holds a text field, the keyboard is wanted.
    pub(super) fn osk_tapped(&mut self, at: (i32, i32)) {
        if self.osk.shown || !self.osk.field_on {
            return;
        }
        let Some(f) = self.focus.clone() else { return };
        let inside = self.windows.iter().any(|w| w.surface == f && !w.minimized && {
            let (ww, wh) = Self::size_of(&w.surface);
            Rect { x: w.x, y: w.y, w: ww, h: wh }.has(at.0, at.1)
        });
        if inside {
            self.osk_show(true);
        }
    }

    /// Called on every turn of the main loop: repeats, the login screen, the lifted window.
    pub(super) fn osk_tick(&mut self) {
        let greeting = self.greeting();
        if greeting != self.osk.was_greeting {
            // Logged in, locked or unlocked: a keyboard that came by itself goes.
            (self.osk.was_greeting, self.osk.declined) = (greeting, false);
            if self.osk.auto {
                self.osk_hide();
            }
        }
        // On the login screen a finger means there is likely no keyboard at all.
        if greeting && self.touch && !self.osk.shown && !self.osk.declined {
            self.osk_show(true);
        }
        let now = Instant::now();
        if let Some(h) = self.osk.held.as_mut().filter(|h| h.next.is_some_and(|t| now >= t)) {
            h.next = Some(now + REPEAT_EVERY);
            for (code, down) in h.events.clone() {
                self.key(code, down);
            }
        }
        self.osk_place();
    }

    /// How long the main loop may sleep before a held key repeats.
    pub(super) fn osk_wait(&self) -> Option<i32> {
        let next = self.osk.held.as_ref()?.next?;
        Some(next.saturating_duration_since(Instant::now()).as_millis().clamp(1, 1000) as i32)
    }

    /// The keyboard focus moved: tell the text inputs of the clients concerned.
    pub(super) fn osk_focus(&mut self) {
        if self.osk.entered == self.focus {
            return;
        }
        if let Some(old) = self.osk.entered.take().filter(|s| s.is_alive()) {
            for t in self.osk.inputs.iter().filter(|t| t.id().same_client_as(&old.id())) {
                t.leave(&old);
                if let Some(Ok(mut f)) = t.data::<Mutex<Field>>().map(|f| f.lock()) {
                    f.enabled = false;
                }
            }
        }
        if let Some(new) = self.focus.clone().filter(|s| s.is_alive()) {
            for t in self.osk.inputs.iter().filter(|t| t.id().same_client_as(&new.id())) {
                t.enter(&new);
            }
            self.osk.entered = Some(new);
        }
        self.osk_fields();
    }

    /// The focused client's text field, if one is enabled: where its cursor is, if known.
    fn osk_field(&self) -> Option<Option<Rect>> {
        let f = self.focus.as_ref().filter(|s| s.is_alive())?;
        self.osk.inputs.iter().filter(|t| t.id().same_client_as(&f.id())).find_map(|t| {
            let d = t.data::<Mutex<Field>>()?.lock().ok()?;
            d.enabled.then_some(d.cursor)
        })
    }

    /// A text field came or went: a finger's tap into one brings the keyboard, and one
    /// that came by itself goes with the field.
    fn osk_fields(&mut self) {
        let on = self.osk_field().is_some();
        if on && !self.osk.field_on && self.touch && !self.greeting() && !self.osk.shown {
            self.osk_show(true);
        }
        if !on && self.osk.field_on && self.osk.auto && !self.greeting() {
            self.osk_hide();
        }
        self.osk.field_on = on;
        self.dirty = true;
    }

    /// Move the focused window up while the keyboard would hide its text cursor (or, when
    /// the application does not say where that is, its bottom), and back down afterwards.
    /// Windows keep their size: resizing would make applications lay themselves out anew.
    fn osk_place(&mut self) {
        // The user is moving a window: leave it where the hand puts it.
        if self.drag.is_some() || self.resize.is_some() {
            return;
        }
        let keep_clear = match (self.osk_area(), self.greeting(), self.focus.clone()) {
            (Some(a), false, Some(f)) if self.windows.iter().any(|w| w.surface == f && !w.minimized) => Some((f, a.y)),
            _ => None,
        };
        if let Some((s, from, to)) = self.osk.lifted.clone() {
            let still = keep_clear.as_ref().is_some_and(|(f, _)| *f == s);
            match self.windows.iter().position(|w| w.surface == s) {
                // Gone, or moved by the user since: nothing to put back.
                None => self.osk.lifted = None,
                Some(i) if self.windows[i].y != to => self.osk.lifted = None,
                Some(i) if !still => {
                    self.windows[i].y = from;
                    (self.osk.lifted, self.dirty) = (None, true);
                }
                Some(_) => {}
            }
        }
        let Some((s, top)) = keep_clear else { return };
        let Some(i) = self.windows.iter().position(|w| w.surface == s) else { return };
        let y = self.windows[i].y;
        let from = self.osk.lifted.as_ref().map_or(y, |l| l.1);
        let (_, height) = Self::size_of(&s);
        let need = match (self.osk_field().flatten(), self.surface_origin(&s)) {
            // Where the cursor would be with the window in its own place, and a little room.
            (Some(r), Some((_, oy))) => oy + (from - y) + r.y + r.h + 8,
            _ => from + height,
        };
        let lift = (need - top).clamp(0, self.screen.1 - top);
        if from - lift != y {
            self.windows[i].y = from - lift;
            self.dirty = true;
        }
        self.osk.lifted = (lift > 0).then(|| (s, from, from - lift));
    }

    pub(super) fn draw_osk(&self, c: &mut Canvas) {
        let Some(a) = self.osk_area() else {
            if self.greeting() {
                let r = greeter_button(self.screen);
                c.shadow(r.x, r.y, r.w, r.h, 4);
                c.round(r.x, r.y, r.w, r.h, 4, 0x2f2f2f);
                ui::icon(c, "keyboard", r.x + 12, r.y + 3, 24);
            }
            return;
        };
        // The panel's keyboard icon stays marked while the keyboard is up.
        if !self.greeting() {
            if let Some(k) = QUICK.iter().position(|q| q.0 == "osk") {
                let x = BUTTON_W + 8 + k as i32 * QUICK_W;
                c.fill(x + 4, self.screen.1 - 6, QUICK_W - 12, 2, ui::ACCENT);
            }
        }
        c.shadow(a.x, a.y, a.w, a.h, 10);
        c.round(a.x, a.y, a.w, a.h, 8, 0x1f1f1f);
        let b = &self.osk.board;
        let gap = (row_h(self.screen.1) / 14).max(2);
        let held = self.osk.held.as_ref().map(|h| h.rect);
        for k in layout(b.page, a) {
            let r = Rect { x: k.rect.x + gap / 2, y: k.rect.y + gap / 2, w: k.rect.w - gap, h: k.rect.h - gap };
            let plain = matches!(k.act, Act::Key(_) | Act::Sym(_) | Act::Space);
            let colour = if held == Some(k.rect) {
                ui::ACCENT
            } else if b.lit(k.act) {
                if k.act == Act::Shift && b.shift == Shift::Locked { 0x7fa863 } else { ui::SELECT }
            } else if plain {
                0x4a4a4a
            } else {
                0x343434
            };
            c.round(r.x, r.y, r.w, r.h, 5, colour);
            let (cx, cy) = (r.x + r.w / 2, r.y + r.h / 2);
            let arrow = match k.act {
                Act::Left => Some((-1, 0)),
                Act::Right => Some((1, 0)),
                Act::Up => Some((0, -1)),
                Act::Down => Some((0, 1)),
                _ => None,
            };
            if let Some((dx, dy)) = arrow {
                // A small solid triangle pointing the arrow's way.
                for s in 0..7 {
                    let (along, half) = (s - 3, 6 - s);
                    if dx != 0 {
                        c.fill(cx + along * dx, cy - half, 1, 2 * half + 1, ui::TEXT);
                    } else {
                        c.fill(cx - half, cy + along * dy, 2 * half + 1, 1, ui::TEXT);
                    }
                }
                continue;
            }
            let label = b.label(k.act);
            let colour = if plain { 0xf0f0f0 } else { ui::TEXT };
            let width = label.chars().count() as i32 * glyph_w();
            c.text(cx - width / 2, cy - GLYPH_H / 2, &label, if k.act == Act::Space { ui::DIM } else { colour });
        }
    }
}

pub fn globals(dh: &DisplayHandle) {
    dh.create_global::<State, zwp_text_input_manager_v3::ZwpTextInputManagerV3, _>(1, ());
}

impl GlobalDispatch<zwp_text_input_manager_v3::ZwpTextInputManagerV3, ()> for State {
    fn bind(_: &mut Self, _: &DisplayHandle, _: &Client, new: New<zwp_text_input_manager_v3::ZwpTextInputManagerV3>, _: &(), init: &mut DataInit<'_, Self>) {
        init.init(new, ());
    }
}

impl Dispatch<zwp_text_input_manager_v3::ZwpTextInputManagerV3, ()> for State {
    fn request(state: &mut Self, _: &Client, _: &zwp_text_input_manager_v3::ZwpTextInputManagerV3, request: zwp_text_input_manager_v3::Request, _: &(), _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        if let zwp_text_input_manager_v3::Request::GetTextInput { id, .. } = request {
            let t = init.init(id, Mutex::new(Field::default()));
            // A client that already has the keyboard is told so at once.
            if let Some(f) = state.focus.as_ref().filter(|f| f.is_alive() && f.id().same_client_as(&t.id())) {
                t.enter(f);
            }
            state.osk.inputs.push(t);
        }
    }
}

impl Dispatch<zwp_text_input_v3::ZwpTextInputV3, Mutex<Field>> for State {
    fn request(state: &mut Self, _: &Client, _: &zwp_text_input_v3::ZwpTextInputV3, request: zwp_text_input_v3::Request, data: &Mutex<Field>, _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        use zwp_text_input_v3::Request as R;
        let Ok(mut f) = data.lock() else { return };
        match request {
            // Enabling starts over: what was said before about the field no longer holds.
            R::Enable => (f.next_enabled, f.next_cursor, f.reset) = (Some(true), None, true),
            R::Disable => f.next_enabled = Some(false),
            R::SetCursorRectangle { x, y, width, height } => f.next_cursor = Some(Rect { x, y, w: width, h: height }),
            R::Commit => {
                if std::mem::take(&mut f.reset) {
                    f.cursor = None;
                }
                if let Some(on) = f.next_enabled.take() {
                    f.enabled = on;
                }
                if let Some(r) = f.next_cursor.take() {
                    f.cursor = Some(r);
                }
                drop(f);
                state.osk_fields();
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, t: &zwp_text_input_v3::ZwpTextInputV3, _: &Mutex<Field>) {
        state.osk.inputs.retain(|x| x != t);
        state.osk_fields();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tap the key showing `label` on the current page, at its centre, through hit testing.
    fn tap(b: &mut Board, a: Rect, label: &str, now: Instant) -> Vec<(u32, bool)> {
        let keys = layout(b.page, a);
        let k = keys.iter().find(|k| b.label(k.act) == label).unwrap_or_else(|| panic!("no key {}", label));
        let i = key_at(&keys, a, k.rect.x + k.rect.w / 2, k.rect.y + k.rect.h / 2).unwrap();
        b.tap(keys[i].act, now)
    }

    #[test]
    fn geometry_scales_and_tiles() {
        for screen in [(1920, 1080), (1280, 800), (1024, 600), (3840, 2160), (800, 1280)] {
            let a = area(screen, screen.1 - PANEL_H);
            assert_eq!(a.y + a.h, screen.1 - PANEL_H);
            assert!(a.x >= 0 && a.x + a.w <= screen.0);
            for page in [Page::Letters, Page::Symbols] {
                let keys = layout(page, a);
                // Every key a finger can hit: at least 48 pixels on 1080 lines, 38 on any.
                for k in &keys {
                    assert!(k.rect.h >= if screen.1 >= 1080 { 48 } else { 38 }, "{:?} {:?}", screen, k);
                    assert!(k.rect.w >= 30, "{:?} {:?}", screen, k);
                    assert!(a.has(k.rect.x, k.rect.y) && a.has(k.rect.x + k.rect.w - 1, k.rect.y + k.rect.h - 1));
                }
                // Each key's own centre hits it.
                for (i, k) in keys.iter().enumerate() {
                    assert_eq!(key_at(&keys, a, k.rect.x + k.rect.w / 2, k.rect.y + k.rect.h / 2), Some(i));
                }
                // The corners of the keyboard hit the corner keys; outside hits nothing.
                assert_eq!(keys[key_at(&keys, a, a.x, a.y).unwrap()].act, Act::Esc);
                assert_eq!(keys[key_at(&keys, a, a.x + a.w - 1, a.y + a.h - 1).unwrap()].act, Act::Hide);
                assert_eq!(key_at(&keys, a, a.x, a.y - 1), None);
                assert_eq!(key_at(&keys, a, a.x + a.w, a.y + 10), None);
            }
        }
    }

    #[test]
    fn keys_at_points() {
        // The 1280x800 screen of the QEMU test (tests/desktop.py clicks these places).
        let a = area((1280, 800), 800 - PANEL_H);
        assert_eq!(a, Rect { x: 66, y: 551, w: 1148, h: 215 });
        let keys = layout(Page::Letters, a);
        let at = |x, y| keys[key_at(&keys, a, x, y).unwrap()].act;
        assert_eq!(at(829, 658), Act::Key(38));
        assert_eq!(at(298, 658), Act::Key(31));
        assert_eq!(at(1180, 658), Act::Enter);
        assert_eq!(at(1180, 740), Act::Hide);
        // 1920x1080: the gap between two keys still goes to one of them.
        let a = area((1920, 1080), 1080 - PANEL_H);
        let keys = layout(Page::Letters, a);
        let q = keys.iter().find(|k| k.act == Act::Key(16)).unwrap().rect;
        let hit = keys[key_at(&keys, a, q.x + q.w, q.y + 1).unwrap()].act;
        assert!(hit == Act::Key(16) || hit == Act::Key(17));
        assert!(q.h >= 48);
    }

    #[test]
    fn shift_once_double_and_off() {
        let now = Instant::now();
        let later = now + Duration::from_secs(2);
        let mut b = Board::default();
        b.tap(Act::Shift, now);
        assert_eq!(b.shift, Shift::Once);
        assert_eq!(b.label(Act::Key(30)), "A");
        assert_eq!(b.label(Act::Key(2)), "!");
        assert_eq!(b.tap(Act::Key(30), now), vec![(42, true), (30, true), (30, false), (42, false)]);
        assert_eq!(b.shift, Shift::Off, "one-shot");
        assert_eq!(b.tap(Act::Key(30), now), vec![(30, true), (30, false)]);
        // Double tap: caps lock, for letters only, until Shift is tapped again.
        b.tap(Act::Shift, later);
        b.tap(Act::Shift, later + Duration::from_millis(200));
        assert_eq!(b.shift, Shift::Locked);
        assert_eq!(b.label(Act::Shift), "CAPS");
        assert_eq!(b.label(Act::Key(2)), "1");
        assert_eq!(b.tap(Act::Key(30), later), vec![(42, true), (30, true), (30, false), (42, false)]);
        assert_eq!(b.tap(Act::Key(31), later), vec![(42, true), (31, true), (31, false), (42, false)]);
        assert_eq!(b.tap(Act::Key(2), later), vec![(2, true), (2, false)]);
        assert_eq!(b.tap(Act::Left, later), vec![(105, true), (105, false)]);
        assert_eq!(b.shift, Shift::Locked);
        b.tap(Act::Shift, later + Duration::from_secs(1));
        assert_eq!(b.shift, Shift::Off);
        // Two slow taps: on, then off.
        b.tap(Act::Shift, later + Duration::from_secs(3));
        b.tap(Act::Shift, later + Duration::from_secs(4));
        assert_eq!(b.shift, Shift::Off);
    }

    #[test]
    fn ctrl_and_alt_are_one_shot() {
        let now = Instant::now();
        let mut b = Board::default();
        b.tap(Act::Ctrl, now);
        assert!(b.lit(Act::Ctrl));
        assert_eq!(b.tap(Act::Key(46), now), vec![(29, true), (46, true), (46, false), (29, false)]);
        assert!(!b.lit(Act::Ctrl));
        b.tap(Act::Ctrl, now);
        b.tap(Act::Alt, now);
        b.tap(Act::Shift, now);
        assert_eq!(b.tap(Act::Tab, now), vec![(29, true), (56, true), (42, true), (15, true), (15, false), (42, false), (56, false), (29, false)]);
        assert!(!b.ctrl && !b.alt && b.shift == Shift::Off);
        // Tapped twice, a modifier is off again.
        b.tap(Act::Alt, now);
        b.tap(Act::Alt, now);
        assert_eq!(b.tap(Act::Esc, now), vec![(1, true), (1, false)]);
    }

    #[test]
    fn symbols_page() {
        let now = Instant::now();
        let mut b = Board::default();
        let a = area((1920, 1080), 1080 - PANEL_H);
        assert_eq!(b.label(Act::Page), "?123");
        tap(&mut b, a, "?123", now);
        assert_eq!(b.page, Page::Symbols);
        assert_eq!(b.label(Act::Page), "ABC");
        assert_eq!(tap(&mut b, a, "@", now), vec![(42, true), (3, true), (3, false), (42, false)]);
        assert_eq!(tap(&mut b, a, "-", now), vec![(12, true), (12, false)]);
        assert_eq!(tap(&mut b, a, "\"", now), vec![(42, true), (40, true), (40, false), (42, false)]);
        assert_eq!(tap(&mut b, a, "7", now), vec![(8, true), (8, false)]);
        // The page stays until it is changed back.
        assert_eq!(b.page, Page::Symbols);
        tap(&mut b, a, "ABC", now);
        assert_eq!(b.page, Page::Letters);
        // In Dvorak the same symbol is typed with another key.
        b.layout = 1;
        b.page = Page::Symbols;
        assert_eq!(tap(&mut b, a, "-", now), vec![(40, true), (40, false)]);
        b.page = Page::Letters;
        assert_eq!(b.label(Act::Key(16)), "'");
    }

    #[test]
    fn taps_make_key_events() {
        // "Hi!" typed by tapping: Shift, h, i, then ! from the symbols page.
        let now = Instant::now();
        let mut b = Board::default();
        let a = area((1280, 800), 800 - PANEL_H);
        let mut events = Vec::new();
        for label in ["Shift", "H", "i", "?123", "!"] {
            events.extend(tap(&mut b, a, label, now));
        }
        assert_eq!(events, vec![(42, true), (35, true), (35, false), (42, false), (23, true), (23, false), (42, true), (2, true), (2, false), (42, false)]);
        // And "ls" with Enter, as the QEMU test does.
        let mut b = Board::default();
        let typed: Vec<(u32, bool)> = ["l", "s", "Enter"].iter().flat_map(|l| tap(&mut b, a, l, now)).collect();
        assert_eq!(typed, vec![(38, true), (38, false), (31, true), (31, false), (28, true), (28, false)]);
        assert!(Act::Back.repeats() && !Act::Key(30).repeats());
    }
}
