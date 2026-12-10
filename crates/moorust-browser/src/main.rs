//! The MooRust browser: Servo drawing the page, and around it what Chrome has: tabs, an
//! address bar that also searches, bookmarks, history, downloads, find, zoom and menus.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::os::fd::RawFd;
use std::rc::Rc;
use std::time::{Duration, Instant};

use keyboard_types::{Code, Key, KeyState, Location, Modifiers, NamedKey};
use moorust_desk::app::{self, App, Press};
use moorust_desk::canvas::{glyph_w, mix, Canvas, GLYPH_H};
use moorust_desk::clip;
use moorust_desk::keys::bytes_for;
use moorust_desk::ui::{self, Rect};
use servo::{
    ContextMenu, ContextMenuAction, ContextMenuElementInformationFlags, CreateNewWebViewRequest, DeviceIntRect, DeviceIntSize, DevicePoint,
    EmbedderControl, EmbedderControlId, EventLoopWaker, InputEvent, JSValue, KeyboardEvent, MouseButton, MouseButtonAction, MouseButtonEvent,
    MouseMoveEvent, Opts, PixelFormat, RenderingContext, SelectElement, SelectElementOptionOrOptgroup, Servo, ServoBuilder, SimpleDialog,
    SoftwareRenderingContext, WebView, WebViewBuilder, WebViewDelegate, WebViewPoint, WheelDelta, WheelEvent, WheelMode,
};
use url::Url;

mod draw;
mod library;
mod logic;
mod pages;

use logic::{Kind, Line, Suggestion};

const W: i32 = 1100;
const H: i32 = 660;
const TABS_H: i32 = 38;
const TOOL_H: i32 = 42;
const MARKS_H: i32 = 30;
const SHELF_H: i32 = 46;
const TAB_MAX: i32 = 236;
const TAB_MIN: i32 = 44;
const MAX_TABS: usize = 20;
const ROW_H: i32 = 30;

// Mint-Y-Darker, as the rest of the desktop.
const STRIP: u32 = 0x262626;
const TOOLBAR: u32 = 0x383838;
const HOVER: u32 = 0x4a4a4a;
const POPUP: u32 = 0x2f2f2f;

/// Wakes the window's loop from Servo's threads through a pipe.
#[derive(Clone)]
struct Waker(RawFd);

impl EventLoopWaker for Waker {
    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(self.clone())
    }
    fn wake(&self) {
        // SAFETY: a write of one byte to a pipe that lives as long as the program.
        unsafe { libc::write(self.0, [1u8].as_ptr().cast(), 1) };
    }
}

/// What all tabs share: where they draw, pages that asked for a new tab, and the
/// browser's own pages by address.
struct Shared {
    context: Rc<SoftwareRenderingContext>,
    opened: RefCell<Vec<Tab>>,
    changed: Cell<bool>,
    pages: RefCell<HashMap<String, String>>,
    found: RefCell<String>,
}

/// What Servo told about one tab.
#[derive(Default)]
struct Seen {
    frame: Cell<bool>,
    url: RefCell<String>,
    title: RefCell<String>,
    loading: Cell<bool>,
    /// The address of the link under the pointer.
    status: RefCell<String>,
    back: Cell<bool>,
    forward: Cell<bool>,
    icon: Cell<bool>,
    /// The name of the browser's own page shown, such as about:history.
    page: RefCell<String>,
    menu: RefCell<Option<ContextMenu>>,
    select: RefCell<Option<SelectElement>>,
    dialog: RefCell<Option<SimpleDialog>>,
    /// Buttons pressed on the browser's own pages.
    actions: RefCell<Vec<Url>>,
}

struct Delegate {
    seen: Rc<Seen>,
    shared: Rc<Shared>,
}

struct Tab {
    view: WebView,
    seen: Rc<Seen>,
    zoom: f32,
    /// The site's icon, 16 by 16, alpha in the top byte.
    icon: Option<Vec<u32>>,
}

impl Delegate {
    fn new(shared: &Rc<Shared>) -> (Rc<Delegate>, Rc<Seen>) {
        let seen = Rc::new(Seen::default());
        (Rc::new(Delegate { seen: seen.clone(), shared: shared.clone() }), seen)
    }
}

impl WebViewDelegate for Delegate {
    fn notify_new_frame_ready(&self, view: WebView) {
        // Painting at once is what keeps further frames coming.
        view.paint();
        self.seen.frame.set(true);
        self.shared.changed.set(true);
    }
    fn notify_url_changed(&self, _: WebView, url: Url) {
        let url = url.to_string();
        if url.starts_with("data:") {
            if let Some(name) = self.shared.pages.borrow().get(&url) {
                *self.seen.page.borrow_mut() = name.clone();
            }
            self.seen.url.borrow_mut().clear();
        } else {
            self.seen.page.borrow_mut().clear();
            *self.seen.url.borrow_mut() = url;
        }
        self.shared.changed.set(true);
    }
    fn notify_page_title_changed(&self, _: WebView, title: Option<String>) {
        *self.seen.title.borrow_mut() = title.unwrap_or_default();
        self.shared.changed.set(true);
    }
    fn notify_status_text_changed(&self, _: WebView, status: Option<String>) {
        *self.seen.status.borrow_mut() = status.unwrap_or_default();
        self.shared.changed.set(true);
    }
    fn notify_history_changed(&self, _: WebView, entries: Vec<Url>, current: usize) {
        self.seen.back.set(current > 0);
        self.seen.forward.set(current + 1 < entries.len());
        self.shared.changed.set(true);
    }
    fn notify_favicon_changed(&self, _: WebView) {
        self.seen.icon.set(true);
        self.shared.changed.set(true);
    }
    fn notify_load_status_changed(&self, _: WebView, status: servo::LoadStatus) {
        self.seen.loading.set(status != servo::LoadStatus::Complete);
        if status == servo::LoadStatus::Complete {
            library::visited(&self.seen.url.borrow(), &self.seen.title.borrow());
        }
        self.shared.changed.set(true);
    }
    /// The browser's own buttons, and archives, installers and the like, which are
    /// downloaded instead of shown.
    fn request_navigation(&self, _: WebView, request: servo::NavigationRequest) {
        if request.url.host_str() == Some(logic::INTERNAL_HOST) {
            self.seen.actions.borrow_mut().push(request.url.clone());
            self.shared.changed.set(true);
            request.deny();
        } else if library::is_download(&request.url) && library::download(request.url.as_str()) {
            self.seen.actions.borrow_mut().push(Url::parse(&format!("https://{}/started?u={}", logic::INTERNAL_HOST, url_escape(request.url.as_str()))).expect("an address"));
            self.shared.changed.set(true);
            request.deny();
        } else {
            request.allow();
        }
    }
    /// A link that wants a window of its own gets a tab.
    fn request_create_new(&self, _: WebView, request: CreateNewWebViewRequest) {
        let (delegate, seen) = Delegate::new(&self.shared);
        let view = request.builder(self.shared.context.clone()).delegate(delegate).build();
        self.shared.opened.borrow_mut().push(Tab { view, seen, zoom: 1.0, icon: None });
        self.shared.changed.set(true);
    }
    fn show_embedder_control(&self, _: WebView, control: EmbedderControl) {
        match control {
            EmbedderControl::ContextMenu(m) => *self.seen.menu.borrow_mut() = Some(m),
            EmbedderControl::SelectElement(s) => *self.seen.select.borrow_mut() = Some(s),
            EmbedderControl::SimpleDialog(d) => *self.seen.dialog.borrow_mut() = Some(d),
            // Pickers this browser has no window for are answered "nothing chosen".
            _ => {}
        }
        self.shared.changed.set(true);
    }
    fn hide_embedder_control(&self, _: WebView, id: EmbedderControlId) {
        if self.seen.select.borrow().as_ref().is_some_and(|s| s.id() == id) {
            self.seen.select.borrow_mut().take();
        }
        if self.seen.menu.borrow().as_ref().is_some_and(|m| m.id() == id) {
            self.seen.menu.borrow_mut().take();
        }
        self.shared.changed.set(true);
    }
}

fn url_escape(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{:02X}", b) }).collect()
}

/// What a menu entry does.
#[derive(Clone, Debug, PartialEq)]
enum Act {
    Back,
    Forward,
    Reload,
    NewTab,
    Reopen,
    OpenTab(String),
    Open(String),
    Copy(String),
    Save(String),
    Servo(ContextMenuAction),
    Bookmark,
    Unbookmark(String),
    SavePage,
    Page(&'static str),
    ToggleBar,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    Find,
    Fullscreen,
    CloseTab(usize),
    CloseOthers(usize),
    Duplicate(usize),
    ReloadTab(usize),
}

struct Item {
    label: String,
    key: &'static str,
    act: Act,
    enabled: bool,
}

fn item(label: &str, key: &'static str, act: Act) -> Option<Item> {
    Some(Item { label: label.into(), key, act, enabled: true })
}

struct Popup {
    x: i32,
    y: i32,
    items: Vec<Option<Item>>,
    /// The page's own menu, answered when this one closes.
    servo: Option<ContextMenu>,
}

impl Popup {
    fn width(&self) -> i32 {
        let longest = self.items.iter().flatten().map(|i| i.label.chars().count() + i.key.len() + 4).max().unwrap_or(10);
        (longest as i32 * glyph_w() + 40).max(220)
    }
    fn height(&self) -> i32 {
        self.items.iter().map(|i| if i.is_some() { ROW_H } else { 9 }).sum::<i32>() + 12
    }
    /// The entry at a point.
    fn at(&self, x: i32, y: i32) -> Option<usize> {
        if x < self.x || x >= self.x + self.width() {
            return None;
        }
        let mut top = self.y + 6;
        for (k, i) in self.items.iter().enumerate() {
            let h = if i.is_some() { ROW_H } else { 9 };
            if y >= top && y < top + h {
                return i.as_ref().filter(|i| i.enabled).map(|_| k);
            }
            top += h;
        }
        None
    }
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Busy,
    Done,
    Failed,
}

/// Where the parts of the window are.
struct Layout {
    tabs: Vec<Rect>,
    plus: Rect,
    back: Rect,
    forward: Rect,
    reload: Rect,
    home: Rect,
    omni: Rect,
    star: Rect,
    zoom: Option<Rect>,
    downloads: Rect,
    menu: Rect,
    marks: Vec<Rect>,
    find: Option<Rect>,
    shelf: Option<Rect>,
    shelf_items: Vec<Rect>,
    show_all: Rect,
    shelf_close: Rect,
}

struct Browser {
    servo: Servo,
    shared: Rc<Shared>,
    tabs: Vec<Tab>,
    active: usize,
    wake: RawFd,
    page: Vec<u32>,
    /// The window, and the page area within it.
    win: (i32, i32),
    size: (i32, i32),
    omni: Line,
    typing: bool,
    suggestions: Vec<Suggestion>,
    chosen: Option<usize>,
    find: Option<Line>,
    /// Keys go to the find field, not the page.
    find_focus: bool,
    pressed: bool,
    closed: bool,
    /// For a while after something happens the page is looked at again and again: Servo
    /// does not always announce its last frame.
    busy: Instant,
    looked: Instant,
    mods: u32,
    pointer: (i32, i32),
    popup: Option<Popup>,
    /// A right click on the page waiting for Servo's menu: when and where.
    asked_menu: Option<(Instant, i32, i32)>,
    shelf: Vec<(State, String)>,
    full: bool,
    maximize: bool,
    closed_tabs: Vec<String>,
    bar: bool,
    phase: u32,
    turned: Instant,
    hovered: bool,
}

fn key_of(p: Press) -> Option<Key> {
    let named = match p.code {
        1 => NamedKey::Escape,
        14 => NamedKey::Backspace,
        15 => NamedKey::Tab,
        28 | 96 => NamedKey::Enter,
        103 => NamedKey::ArrowUp,
        108 => NamedKey::ArrowDown,
        105 => NamedKey::ArrowLeft,
        106 => NamedKey::ArrowRight,
        102 => NamedKey::Home,
        107 => NamedKey::End,
        104 => NamedKey::PageUp,
        109 => NamedKey::PageDown,
        111 => NamedKey::Delete,
        _ => {
            // The character without Ctrl or Alt, which are sent as modifiers.
            let b = bytes_for(p.code, p.mods & 1, p.locked, false);
            return match b.as_slice() {
                [c] if (32..127).contains(c) => Some(Key::Character((*c as char).to_string())),
                _ => None,
            };
        }
    };
    Some(Key::Named(named))
}

/// A site icon made 16 by 16.
fn small_icon(image: &servo::Image) -> Option<Vec<u32>> {
    let (w, h) = (image.width as usize, image.height as usize);
    let data = image.data();
    let bgra = matches!(image.format, PixelFormat::BGRA8);
    let bpp = match image.format {
        PixelFormat::RGBA8 | PixelFormat::BGRA8 => 4,
        PixelFormat::RGB8 => 3,
        _ => return None,
    };
    if w == 0 || h == 0 || data.len() < w * h * bpp {
        return None;
    }
    let mut out = Vec::with_capacity(256);
    for y in 0..16 {
        for x in 0..16 {
            let at = ((y * h / 16) * w + x * w / 16) * bpp;
            let px = &data[at..at + bpp];
            let (r, g, b) = if bgra { (px[2], px[1], px[0]) } else { (px[0], px[1], px[2]) };
            let a = if bpp == 4 { px[3] } else { 255 };
            out.push((a as u32) << 24 | (r as u32) << 16 | (g as u32) << 8 | b as u32);
        }
    }
    Some(out)
}

fn hover(c: &mut Canvas, r: Rect, pointer: (i32, i32), colour: u32) {
    if r.has(pointer.0, pointer.1) {
        c.round(r.x, r.y, r.w, r.h, r.h / 2, colour);
    }
}

impl Browser {
    fn view(&self) -> &WebView {
        &self.tabs[self.active].view
    }

    fn seen(&self) -> &Seen {
        &self.tabs[self.active].seen
    }

    fn top(&self) -> i32 {
        if self.full {
            0
        } else {
            TABS_H + TOOL_H + if self.bar { MARKS_H } else { 0 }
        }
    }

    fn shelf_open(&self) -> bool {
        !self.full && !self.shelf.is_empty()
    }

    fn engine(&self) -> String {
        library::setting("engine", logic::ENGINES[0].0)
    }

    /// Fit the page into what the bars leave.
    fn relayout(&mut self) {
        let bottom = if self.shelf_open() { SHELF_H } else { 0 };
        let size = (self.win.0.max(200), (self.win.1 - self.top() - bottom).max(100));
        if size != self.size {
            self.size = size;
            self.view().resize(dpi::PhysicalSize::new(size.0 as u32, size.1 as u32));
            self.page.clear();
            self.busy = Instant::now();
            self.seen().frame.set(true);
            self.servo.spin_event_loop();
        }
    }

    fn point(&self, x: i32, y: i32) -> WebViewPoint {
        WebViewPoint::Device(DevicePoint::new(x as f32, (y - self.top()) as f32))
    }

    fn in_page(&self, y: i32) -> bool {
        y >= self.top() && y < self.top() + self.size.1
    }

    fn layout(&self) -> Layout {
        let w = self.win.0;
        let n = self.tabs.len().max(1) as i32;
        let tw = ((w - 8 - 48) / n).clamp(TAB_MIN.min((w - 56) / n), TAB_MAX);
        let tabs = (0..n).map(|i| Rect { x: 8 + i * tw, y: 6, w: tw, h: TABS_H - 6 }).collect();
        let plus = Rect { x: 8 + n * tw + 6, y: 9, w: 28, h: 26 };
        let y = TABS_H + 5;
        let button = |x: i32| Rect { x, y, w: 32, h: 32 };
        let omni = Rect { x: 154, y: TABS_H + 6, w: w - 154 - 90, h: 30 };
        let zoom = (self.tabs.get(self.active).is_some_and(|t| (t.zoom - 1.0).abs() > 0.001)).then(|| Rect { x: omni.x + omni.w - 96, y: omni.y + 3, w: 60, h: 24 });
        let mut marks = Vec::new();
        if self.bar {
            let mut x = 10;
            for (url, title) in library::bookmarks() {
                let name = if title.is_empty() { logic::display(&url).0 } else { title };
                let width = name.chars().count().min(18) as i32 * glyph_w() + 36;
                if x + width > w - 10 {
                    break;
                }
                marks.push(Rect { x, y: TABS_H + TOOL_H + 3, w: width, h: MARKS_H - 6 });
                x += width + 4;
            }
        }
        let find = self.find.as_ref().map(|_| Rect { x: w - 392, y: self.top() + 4, w: 380, h: 40 });
        let shelf = self.shelf_open().then(|| Rect { x: 0, y: self.win.1 - SHELF_H, w, h: SHELF_H });
        let sy = self.win.1 - SHELF_H + 7;
        let shelf_items = if shelf.is_some() { (0..self.shelf.len() as i32).map(|i| Rect { x: 10 + i * 250, y: sy, w: 240, h: 32 }).filter(|r| r.x + r.w < w - 140).collect() } else { Vec::new() };
        Layout {
            tabs,
            plus,
            back: button(8),
            forward: button(44),
            reload: button(80),
            home: button(116),
            omni,
            star: Rect { x: omni.x + omni.w - 32, y: omni.y + 3, w: 26, h: 24 },
            zoom,
            downloads: button(w - 80),
            menu: button(w - 42),
            marks,
            find,
            shelf,
            shelf_items,
            show_all: Rect { x: w - 128, y: sy, w: 84, h: 32 },
            shelf_close: Rect { x: w - 38, y: sy + 2, w: 28, h: 28 },
        }
    }

    /// Copy what Servo has drawn; true if the picture is a different one.
    fn capture(&mut self) -> bool {
        let (w, h) = self.size;
        let Some(image) = self.shared.context.read_to_image(DeviceIntRect::from_size(DeviceIntSize::new(w, h))) else { return false };
        let page: Vec<u32> = image.pixels().map(|p| (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32).collect();
        let changed = page != self.page;
        self.page = page;
        changed
    }

    fn send(&mut self, event: InputEvent) {
        self.busy = Instant::now();
        self.view().notify_input_event(event);
        self.servo.spin_event_loop();
    }

    fn mouse(&mut self, action: MouseButtonAction, button: MouseButton, x: i32, y: i32) {
        let at = self.point(x, y);
        self.send(InputEvent::MouseButton(MouseButtonEvent::new(action, button, at)));
    }

    fn make_tab(&mut self, url: Url) -> Tab {
        let (delegate, seen) = Delegate::new(&self.shared);
        let view = WebViewBuilder::new(&self.servo, self.shared.context.clone()).url(url).delegate(delegate).build();
        Tab { view, seen, zoom: 1.0, icon: None }
    }

    fn open(&mut self, url: Url) {
        if self.tabs.len() >= MAX_TABS {
            return;
        }
        let tab = self.make_tab(url);
        self.tabs.insert((self.active + 1).min(self.tabs.len()), tab);
        let at = if self.tabs.len() == 1 { 0 } else { self.active + 1 };
        self.switch(at);
    }

    /// A tab opened behind the one shown, as a Ctrl+click does.
    fn open_behind(&mut self, url: Url) {
        if self.tabs.len() >= MAX_TABS {
            return;
        }
        let tab = self.make_tab(url);
        tab.view.hide();
        self.tabs.insert(self.active + 1, tab);
        self.switch(self.active);
    }

    /// A page of the browser's own (NAMES) in tab `i`.
    fn show_page(&mut self, i: usize, name: &str) {
        let Some(url) = pages::make(name) else { return };
        self.shared.pages.borrow_mut().insert(url.to_string(), name.to_string());
        let tab = &self.tabs[i];
        *tab.seen.page.borrow_mut() = name.to_string();
        tab.view.load(url);
        self.servo.spin_event_loop();
    }

    fn open_page(&mut self, name: &str) {
        // Chrome opens these in a new tab, or in this one when it is a new tab page.
        if self.seen().page.borrow().as_str() != "about:newtab" && self.tabs.len() < MAX_TABS {
            let Some(url) = pages::make(name) else { return };
            self.shared.pages.borrow_mut().insert(url.to_string(), name.to_string());
            self.open(url);
            *self.seen().page.borrow_mut() = name.to_string();
        } else {
            self.show_page(self.active, name);
        }
    }

    fn add(&mut self, tab: Tab) {
        self.tabs.insert((self.active + 1).min(self.tabs.len()), tab);
        let at = (self.active + 1).min(self.tabs.len() - 1);
        self.switch(at);
    }

    fn switch(&mut self, to: usize) {
        for (i, t) in self.tabs.iter().enumerate() {
            if i != to {
                t.view.hide();
            }
        }
        self.active = to;
        self.busy = Instant::now();
        let tab = &self.tabs[to];
        tab.view.show();
        tab.view.resize(dpi::PhysicalSize::new(self.size.0 as u32, self.size.1 as u32));
        tab.view.paint();
        tab.seen.frame.set(true);
        (self.typing, self.pressed, self.popup) = (false, false, None);
        self.suggestions.clear();
        if self.tabs[to].seen.page.borrow().as_str() == "about:newtab" {
            self.focus_omni();
        }
        self.shared.changed.set(true);
        self.servo.spin_event_loop();
    }

    fn close(&mut self, i: usize) {
        if i >= self.tabs.len() {
            return;
        }
        let url = self.tabs[i].seen.url.borrow().clone();
        if !url.is_empty() {
            self.closed_tabs.push(url);
        }
        let next = logic::after_close(self.active, i, self.tabs.len());
        self.tabs.remove(i);
        match next {
            Some(n) => self.switch(n),
            None => self.closed = true,
        }
    }

    fn reopen(&mut self) {
        if let Some(url) = self.closed_tabs.pop().and_then(|u| Url::parse(&u).ok()) {
            self.open(url);
        }
    }

    fn new_tab(&mut self) {
        if self.tabs.len() >= MAX_TABS {
            return;
        }
        let url = pages::new_tab();
        self.shared.pages.borrow_mut().insert(url.to_string(), "about:newtab".into());
        self.open(url);
        *self.seen().page.borrow_mut() = "about:newtab".into();
        self.focus_omni();
    }

    fn go_home(&mut self) {
        match logic::address(&library::setting("home", ""), &self.engine()) {
            Some(url) => self.load(url),
            None => self.show_page(self.active, "about:newtab"),
        }
    }

    fn load(&mut self, url: Url) {
        self.typing = false;
        self.suggestions.clear();
        // Typed or chosen addresses do not pass request_navigation.
        if library::is_download(&url) {
            return self.download(url.as_str());
        }
        self.view().load(url);
        self.servo.spin_event_loop();
    }

    /// Go where the address bar says.
    fn go(&mut self, text: &str, new_tab: bool) {
        let text = text.trim();
        if pages::NAMES.contains(&text) {
            self.typing = false;
            self.suggestions.clear();
            return if new_tab { self.open_page(text) } else { self.show_page(self.active, text) };
        }
        if let Some(url) = logic::address(text, &self.engine()) {
            if new_tab && !library::is_download(&url) { self.open(url) } else { self.load(url) }
        }
    }

    fn focus_omni(&mut self) {
        let shown = if self.seen().page.borrow().as_str() == "about:newtab" { String::new() } else { self.shown_address() };
        self.omni.set(&shown, true);
        self.typing = true;
        self.chosen = None;
        self.suggestions.clear();
        self.popup = None;
    }

    fn shown_address(&self) -> String {
        let page = self.seen().page.borrow().clone();
        if page.is_empty() { self.seen().url.borrow().clone() } else { page }
    }

    fn suggest(&mut self) {
        self.suggestions = logic::suggestions(&self.omni.string(), &self.engine(), &library::bookmarks(), &library::history(), 7);
        self.chosen = None;
    }

    fn bookmark(&mut self) {
        let tab = &self.tabs[self.active];
        library::toggle_bookmark(&tab.seen.url.borrow(), &tab.seen.title.borrow());
        self.shared.changed.set(true);
    }

    /// Hand an address to the downloader, and show it in the bar at the bottom.
    fn download(&mut self, url: &str) {
        if library::download(url) {
            self.started(url);
        }
    }

    fn started(&mut self, url: &str) {
        let name = Url::parse(url).ok().and_then(|u| u.path_segments().and_then(|mut s| s.next_back().map(str::to_string))).filter(|n| !n.is_empty()).unwrap_or_else(|| "download".into());
        self.shelf.insert(0, (State::Busy, name));
        self.shelf.truncate(6);
        self.relayout();
    }

    fn stop(&mut self) {
        self.view().evaluate_javascript("window.stop()", |_| {});
        self.servo.spin_event_loop();
    }

    fn zoom(&mut self, to: f32) {
        let tab = &mut self.tabs[self.active];
        tab.zoom = to;
        tab.view.set_page_zoom(to);
        self.busy = Instant::now();
        self.servo.spin_event_loop();
    }

    fn find_step(&mut self, step: i32) {
        let Some(line) = &self.find else { return };
        let shared = self.shared.clone();
        self.view().evaluate_javascript(logic::find_script(&line.string(), step), move |r| {
            *shared.found.borrow_mut() = match r {
                Ok(JSValue::String(s)) => s,
                _ => String::new(),
            };
            shared.changed.set(true);
        });
        self.busy = Instant::now();
        self.servo.spin_event_loop();
    }

    fn close_find(&mut self) {
        if self.find.take().is_some() {
            self.view().evaluate_javascript(logic::find_script("", 0), |_| {});
            self.shared.found.borrow_mut().clear();
            self.servo.spin_event_loop();
        }
    }

    fn fullscreen(&mut self) {
        self.full = !self.full;
        self.maximize = true;
        self.relayout();
    }

    fn app_menu(&self) -> Popup {
        let zoom = self.tabs[self.active].zoom;
        let items = vec![
            item("New tab", "Ctrl+T", Act::NewTab),
            Some(Item { label: "Reopen closed tab".into(), key: "Ctrl+Shift+T", act: Act::Reopen, enabled: !self.closed_tabs.is_empty() }),
            None,
            item("History", "Ctrl+H", Act::Page("about:history")),
            item("Downloads", "Ctrl+J", Act::Page("about:downloads")),
            item("Bookmarks", "Ctrl+Shift+O", Act::Page("about:bookmarks")),
            item(if self.bar { "Hide bookmarks bar" } else { "Show bookmarks bar" }, "Ctrl+Shift+B", Act::ToggleBar),
            None,
            item("Zoom in", "Ctrl++", Act::ZoomIn),
            item("Zoom out", "Ctrl+-", Act::ZoomOut),
            item(&format!("Actual size ({}%)", (zoom * 100.0).round()), "Ctrl+0", Act::ZoomReset),
            None,
            item("Find...", "Ctrl+F", Act::Find),
            item("Save page", "Ctrl+S", Act::SavePage),
            item(if self.full { "Exit full screen" } else { "Full screen" }, "F11", Act::Fullscreen),
            None,
            item("Settings", "", Act::Page("about:settings")),
            item("Close tab", "Ctrl+W", Act::CloseTab(self.active)),
        ];
        let p = Popup { x: 0, y: TABS_H + TOOL_H - 4, items, servo: None };
        Popup { x: self.win.0 - p.width() - 8, ..p }
    }

    fn tab_menu(&self, i: usize, x: i32, y: i32) -> Popup {
        Popup {
            x,
            y,
            items: vec![
                item("New tab", "Ctrl+T", Act::NewTab),
                None,
                item("Reload", "Ctrl+R", Act::ReloadTab(i)),
                item("Duplicate", "", Act::Duplicate(i)),
                None,
                item("Close", "Ctrl+W", Act::CloseTab(i)),
                Some(Item { label: "Close other tabs".into(), key: "", act: Act::CloseOthers(i), enabled: self.tabs.len() > 1 }),
                Some(Item { label: "Reopen closed tab".into(), key: "Ctrl+Shift+T", act: Act::Reopen, enabled: !self.closed_tabs.is_empty() }),
            ],
            servo: None,
        }
    }

    /// The menu of a right click on the page: Servo says what is under the pointer.
    fn page_menu(&self, x: i32, y: i32, menu: Option<ContextMenu>) -> Popup {
        let mut items = Vec::new();
        let (link, image, flags) = match &menu {
            Some(m) => {
                let info = m.element_info();
                (info.link_url.as_ref().map(|u| u.to_string()), info.image_url.as_ref().map(|u| u.to_string()), info.flags)
            }
            // No answer from the page: the link under the pointer, if any.
            None => {
                let status = self.seen().status.borrow().clone();
                (Url::parse(&status).ok().map(|u| u.to_string()), None, ContextMenuElementInformationFlags::empty())
            }
        };
        if let Some(link) = &link {
            items.push(item("Open link in new tab", "", Act::OpenTab(link.clone())));
            items.push(item("Save link as...", "", Act::Save(link.clone())));
            items.push(item("Copy link address", "", Act::Copy(link.clone())));
            items.push(None);
        }
        if let Some(image) = &image {
            items.push(item("Open image in new tab", "", Act::OpenTab(image.clone())));
            items.push(item("Save image as...", "", Act::Save(image.clone())));
            items.push(item("Copy image address", "", Act::Copy(image.clone())));
            items.push(None);
        }
        if flags.contains(ContextMenuElementInformationFlags::EditableText) {
            items.push(item("Cut", "Ctrl+X", Act::Servo(ContextMenuAction::Cut)));
            items.push(item("Copy", "Ctrl+C", Act::Servo(ContextMenuAction::Copy)));
            items.push(item("Paste", "Ctrl+V", Act::Servo(ContextMenuAction::Paste)));
            items.push(item("Select all", "Ctrl+A", Act::Servo(ContextMenuAction::SelectAll)));
            items.push(None);
        } else if flags.contains(ContextMenuElementInformationFlags::Selection) {
            items.push(item("Copy", "Ctrl+C", Act::Servo(ContextMenuAction::Copy)));
            items.push(None);
        }
        if link.is_none() && image.is_none() {
            items.push(Some(Item { label: "Back".into(), key: "Alt+Left", act: Act::Back, enabled: self.seen().back.get() }));
            items.push(Some(Item { label: "Forward".into(), key: "Alt+Right", act: Act::Forward, enabled: self.seen().forward.get() }));
            items.push(item("Reload", "Ctrl+R", Act::Reload));
            items.push(None);
            items.push(item("Save page as...", "Ctrl+S", Act::SavePage));
            let marked = library::is_bookmarked(&self.seen().url.borrow());
            items.push(item(if marked { "Remove bookmark" } else { "Bookmark this page" }, "Ctrl+D", Act::Bookmark));
            items.push(item("Find...", "Ctrl+F", Act::Find));
        }
        while items.last().is_some_and(|i| i.is_none()) {
            items.pop();
        }
        let mut p = Popup { x, y, items, servo: menu };
        p.x = p.x.min(self.win.0 - p.width() - 4).max(0);
        p.y = p.y.min(self.win.1 - p.height() - 4).max(0);
        p
    }

    fn act(&mut self, act: Act) {
        let mut popup = self.popup.take();
        let servo_menu = popup.as_mut().and_then(|p| p.servo.take());
        if let Some(m) = servo_menu {
            match &act {
                Act::Servo(a) => m.select(*a),
                _ => m.dismiss(),
            }
        }
        match act {
            Act::Back => drop(self.view().go_back(1)),
            Act::Forward => drop(self.view().go_forward(1)),
            Act::Reload => self.view().reload(),
            Act::NewTab => self.new_tab(),
            Act::Reopen => self.reopen(),
            Act::OpenTab(u) => {
                if let Ok(u) = Url::parse(&u) {
                    self.open_behind(u);
                }
            }
            Act::Open(u) => {
                if let Ok(u) = Url::parse(&u) {
                    self.load(u);
                }
            }
            Act::Copy(u) => clip::copy(&u),
            Act::Save(u) => self.download(&u),
            Act::Servo(_) => {}
            Act::Bookmark => self.bookmark(),
            Act::Unbookmark(u) => {
                library::remove_bookmark(&u);
            }
            Act::SavePage => {
                let url = self.seen().url.borrow().clone();
                self.download(&url);
            }
            Act::Page(name) => self.open_page(name),
            Act::ToggleBar => {
                self.bar = !self.bar;
                library::set_setting("bar", if self.bar { "on" } else { "off" });
                self.relayout();
            }
            Act::ZoomIn => self.zoom(logic::zoom_step(self.tabs[self.active].zoom, true)),
            Act::ZoomOut => self.zoom(logic::zoom_step(self.tabs[self.active].zoom, false)),
            Act::ZoomReset => self.zoom(1.0),
            Act::Find => {
                self.find.get_or_insert_with(Line::default).all = true;
                self.find_focus = true;
                self.typing = false;
            }
            Act::Fullscreen => self.fullscreen(),
            Act::CloseTab(i) => self.close(i),
            Act::CloseOthers(i) => {
                let keep = self.tabs.remove(i);
                for t in std::mem::take(&mut self.tabs) {
                    let url = t.seen.url.borrow().clone();
                    if !url.is_empty() {
                        self.closed_tabs.push(url);
                    }
                }
                self.tabs.push(keep);
                self.switch(0);
            }
            Act::Duplicate(i) => {
                let url = self.tabs[i].seen.url.borrow().clone();
                if let Ok(u) = Url::parse(&url) {
                    self.active = i;
                    self.open(u);
                }
            }
            Act::ReloadTab(i) => self.tabs[i].view.reload(),
        }
        self.shared.changed.set(true);
        self.servo.spin_event_loop();
    }

    /// Buttons pressed on the browser's own pages, and downloads the pages started.
    fn internal_actions(&mut self) {
        for i in 0..self.tabs.len() {
            let actions = std::mem::take(&mut *self.tabs[i].seen.actions.borrow_mut());
            for url in actions {
                let page = self.tabs[i].seen.page.borrow().clone();
                match url.path() {
                    "/open" => {
                        if let Some(name) = logic::query_value(&url, "page").map(|p| format!("about:{}", p)).filter(|n| pages::NAMES.contains(&n.as_str())) {
                            self.show_page(i, &name);
                        }
                    }
                    "/clear-history" => {
                        library::clear_history();
                        self.show_page(i, if page.is_empty() { "about:history" } else { &page });
                    }
                    "/unbookmark" => {
                        if let Some(u) = logic::query_value(&url, "u") {
                            library::remove_bookmark(&u);
                        }
                        self.show_page(i, "about:bookmarks");
                    }
                    "/set" => {
                        for key in ["engine", "home", "bar"] {
                            if let Some(v) = logic::query_value(&url, key) {
                                library::set_setting(key, &v);
                            }
                        }
                        self.bar = library::setting("bar", "on") == "on";
                        self.relayout();
                        self.show_page(i, "about:settings");
                    }
                    "/started" => {
                        if let Some(u) = logic::query_value(&url, "u") {
                            self.started(&u);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn draw_tabs(&self, c: &mut Canvas, l: &Layout) {
        c.fill(0, 0, c.w, TABS_H, STRIP);
        for (i, (t, r)) in self.tabs.iter().zip(&l.tabs).enumerate() {
            let active = i == self.active;
            let under = r.has(self.pointer.0, self.pointer.1);
            if active {
                c.round(r.x, r.y, r.w, r.h + 10, 9, TOOLBAR);
                // The curves where the tab meets the bar, as in Chrome.
                c.fill(r.x - 8, TABS_H - 8, 8, 8, TOOLBAR);
                c.circle(r.x - 8, TABS_H - 8, 8, STRIP);
                c.fill(r.x + r.w, TABS_H - 8, 8, 8, TOOLBAR);
                c.circle(r.x + r.w + 8, TABS_H - 8, 8, STRIP);
            } else {
                if under {
                    c.round(r.x + 2, r.y + 3, r.w - 4, r.h - 6, 8, 0x333333);
                }
                let next_active = i + 1 == self.active;
                if !next_active && i + 1 < self.tabs.len() && !l.tabs[i + 1].has(self.pointer.0, self.pointer.1) && !under {
                    c.fill(r.x + r.w - 1, r.y + 8, 1, r.h - 16, 0x4a4a4a);
                }
            }
            let narrow = r.w < 90;
            let ix = if narrow && active { r.x + 6 } else if narrow { r.x + (r.w - 16) / 2 } else { r.x + 12 };
            let iy = r.y + (r.h - 16) / 2;
            if t.seen.loading.get() {
                draw::spinner(c, ix, iy, self.phase, if active { 0xa9c48c } else { ui::DIM });
            } else if let Some(icon) = &t.icon {
                for (k, px) in icon.iter().enumerate() {
                    let (x, y) = (ix + k as i32 % 16, iy + k as i32 / 16);
                    if x >= 0 && y >= 0 && x < c.w && y < c.h {
                        let at = (y * c.w + x) as usize;
                        c.px[at] = mix(c.px[at], px & 0xffffff, px >> 24);
                    }
                }
            } else if t.seen.page.borrow().is_empty() {
                draw::icon(c, "globe", ix, iy, ui::DIM);
            } else {
                c.circle(ix + 8, iy + 8, 7, ui::ACCENT);
                c.glyph(ix + 4, iy, 'M', 0xffffff, true);
            }
            if !(narrow && !active) {
                let title = t.seen.title.borrow();
                let page = t.seen.page.borrow();
                let name = if !title.is_empty() {
                    title.clone()
                } else if page.as_str() == "about:newtab" {
                    "New Tab".into()
                } else if !t.seen.url.borrow().is_empty() {
                    logic::display(&t.seen.url.borrow()).0
                } else {
                    "New Tab".into()
                };
                let room = ((r.w - 64) / glyph_w()).max(0) as usize;
                c.text(ix + 24, r.y + (r.h - GLYPH_H) / 2, &ui::clip(&name, room), if active { ui::TEXT } else { 0xb0b0b0 });
                let x = Rect { x: r.x + r.w - 26, y: r.y + (r.h - 20) / 2, w: 20, h: 20 };
                hover(c, x, self.pointer, HOVER);
                draw::icon(c, "close", x.x + 2, x.y + 2, if active || under { ui::TEXT } else { 0x8a8a8a });
            }
        }
        hover(c, l.plus, self.pointer, HOVER);
        draw::icon(c, "plus", l.plus.x + 6, l.plus.y + 5, ui::TEXT);
    }

    fn draw_toolbar(&self, c: &mut Canvas, l: &Layout) {
        c.fill(0, TABS_H, c.w, TOOL_H, TOOLBAR);
        let seen = self.seen();
        let on = |b: bool| if b { ui::TEXT } else { 0x6a6a6a };
        for (r, name, enabled) in [(l.back, "back", seen.back.get()), (l.forward, "forward", seen.forward.get())] {
            if enabled {
                hover(c, r, self.pointer, HOVER);
            }
            draw::icon(c, name, r.x + 8, r.y + 8, on(enabled));
        }
        hover(c, l.reload, self.pointer, HOVER);
        draw::icon(c, if seen.loading.get() { "stop" } else { "reload" }, l.reload.x + 8, l.reload.y + 8, ui::TEXT);
        hover(c, l.home, self.pointer, HOVER);
        draw::icon(c, "home", l.home.x + 8, l.home.y + 8, ui::TEXT);

        // The address bar.
        let r = l.omni;
        let edge = if self.typing { ui::ACCENT } else if r.has(self.pointer.0, self.pointer.1) { 0x333333 } else { ui::FIELD };
        c.round(r.x - 1, r.y - 1, r.w + 2, r.h + 2, (r.h + 2) / 2, edge);
        c.round(r.x + 1, r.y + 1, r.w - 2, r.h - 2, (r.h - 2) / 2, ui::FIELD);
        let url = seen.url.borrow().clone();
        let page = seen.page.borrow().clone();
        let text_x = r.x + 38;
        let ty = r.y + (r.h - GLYPH_H) / 2;
        let mut text_x = text_x;
        if !self.typing {
            if !page.is_empty() {
                c.round(r.x + 6, r.y + 4, 84, r.h - 8, (r.h - 8) / 2, 0x3a3a3a);
                c.circle(r.x + 18, r.y + r.h / 2, 6, ui::ACCENT);
                c.text(r.x + 30, ty, "MooRust", ui::TEXT);
                text_x = r.x + 98;
            } else if url.starts_with("https://") {
                draw::icon(c, "lock", r.x + 12, r.y + 7, ui::DIM);
            } else if url.starts_with("http://") {
                draw::icon(c, "info", r.x + 12, r.y + 7, 0xe0a060);
                c.text(r.x + 34, ty, "Not secure", 0xe0a060);
                c.fill(r.x + 34 + 11 * glyph_w(), r.y + 7, 1, r.h - 14, 0x555555);
                text_x = r.x + 46 + 11 * glyph_w();
            } else if url.starts_with("file:") {
                draw::icon(c, "file", r.x + 12, r.y + 7, ui::DIM);
            } else {
                draw::icon(c, "search", r.x + 12, r.y + 7, ui::DIM);
            }
        } else {
            draw::icon(c, "search", r.x + 12, r.y + 7, ui::DIM);
        }
        let right = l.zoom.map_or(l.star.x, |z| z.x) - 6;
        let room = ((right - text_x) / glyph_w()).max(2) as usize;
        if self.typing {
            let chars = &self.omni.text;
            let start = self.omni.cursor.saturating_sub(room.saturating_sub(1));
            let shown: String = chars.iter().skip(start).take(room).collect();
            if self.omni.all && !chars.is_empty() {
                c.fill(text_x - 1, r.y + 6, shown.chars().count() as i32 * glyph_w() + 2, r.h - 12, ui::SELECT);
            }
            if chars.is_empty() {
                c.text(text_x, ty, &ui::clip(&format!("Search {} or type a URL", self.engine()), room), 0x7a7a7a);
            }
            c.text(text_x, ty, &shown, ui::TEXT);
            if !self.omni.all {
                c.fill(text_x + (self.omni.cursor - start) as i32 * glyph_w(), r.y + 6, 2, r.h - 12, ui::TEXT);
            }
        } else if page == "about:newtab" || (page.is_empty() && url.is_empty()) {
            c.text(text_x, ty, &ui::clip(&format!("Search {} or type a URL", self.engine()), room), 0x8a8a8a);
        } else if !page.is_empty() {
            c.text(text_x, ty, &ui::clip(&page, room), ui::TEXT);
        } else {
            let (host, path) = logic::display(&url);
            let host = ui::clip(&host, room);
            c.text(text_x, ty, &host, ui::TEXT);
            let used = host.chars().count();
            if used < room {
                c.text(text_x + used as i32 * glyph_w(), ty, &ui::clip(&path, room - used), ui::DIM);
            }
        }
        if let Some(z) = l.zoom {
            c.round(z.x, z.y, z.w, z.h, z.h / 2, 0x3a3a3a);
            draw::icon(c, "search", z.x + 6, z.y + 4, ui::DIM);
            let pct = format!("{}%", (self.tabs[self.active].zoom * 100.0).round());
            c.text(z.x + 26, z.y + 4, &pct, ui::TEXT);
        }
        if page.is_empty() && !url.is_empty() && !self.typing {
            hover(c, l.star, self.pointer, HOVER);
            let marked = library::is_bookmarked(&url);
            draw::icon(c, if marked { "star-on" } else { "star" }, l.star.x + 5, l.star.y + 4, if marked { 0x8fb0f0 } else { ui::DIM });
        }
        hover(c, l.downloads, self.pointer, HOVER);
        draw::icon(c, "download", l.downloads.x + 8, l.downloads.y + 8, ui::TEXT);
        if self.shelf.iter().any(|s| s.0 == State::Busy) {
            draw::spinner(c, l.downloads.x + 8, l.downloads.y + 8, self.phase, 0xa9c48c);
        }
        hover(c, l.menu, self.pointer, HOVER);
        draw::icon(c, "dots", l.menu.x + 8, l.menu.y + 8, ui::TEXT);
    }

    fn draw_marks(&self, c: &mut Canvas, l: &Layout) {
        let y = TABS_H + TOOL_H;
        c.fill(0, y, c.w, MARKS_H, TOOLBAR);
        c.fill(0, y + MARKS_H - 1, c.w, 1, 0x2a2a2a);
        let marks = library::bookmarks();
        if marks.is_empty() {
            c.text(12, y + 7, "For quick access, place your bookmarks here: press Ctrl+D on a page.", 0x8a8a8a);
        }
        for (r, (url, title)) in l.marks.iter().zip(&marks) {
            hover(c, *r, self.pointer, HOVER);
            let name = if title.is_empty() { logic::display(url).0 } else { title.clone() };
            c.circle(r.x + 12, r.y + r.h / 2, 7, 0x5a5a5a);
            c.glyph(r.x + 12 - glyph_w() / 2, r.y + (r.h - GLYPH_H) / 2, name.chars().find(|c| c.is_alphanumeric()).unwrap_or('?').to_ascii_uppercase(), 0xffffff, true);
            c.text(r.x + 26, r.y + (r.h - GLYPH_H) / 2, &ui::clip(&name, 18), ui::TEXT);
        }
    }

    fn draw_suggestions(&self, c: &mut Canvas, l: &Layout) {
        if !self.typing || self.suggestions.is_empty() {
            return;
        }
        let r = l.omni;
        let h = self.suggestions.len() as i32 * 34 + 10;
        c.shadow(r.x, r.y + r.h + 2, r.w, h, 12);
        c.round(r.x, r.y + r.h + 2, r.w, h, 10, POPUP);
        for (k, s) in self.suggestions.iter().enumerate() {
            let y = r.y + r.h + 7 + k as i32 * 34;
            let row = Rect { x: r.x + 4, y, w: r.w - 8, h: 34 };
            if self.chosen == Some(k) || (self.chosen.is_none() && row.has(self.pointer.0, self.pointer.1)) {
                c.round(row.x, row.y, row.w, row.h, 8, if self.chosen == Some(k) { ui::SELECT } else { 0x3a3a3a });
            }
            let icon = match s.kind {
                Kind::Search => "search",
                Kind::Address => "globe",
                Kind::Bookmark => "star-on",
                Kind::History => "clock",
            };
            draw::icon(c, icon, row.x + 10, y + 9, if s.kind == Kind::Bookmark { 0x8fb0f0 } else { ui::DIM });
            let room = ((row.w - 50) / glyph_w()) as usize;
            let title = ui::clip(&s.title, room);
            c.text(row.x + 38, y + 9, &title, ui::TEXT);
            let used = title.chars().count() + 3;
            if s.kind != Kind::Search && used + 8 < room {
                let (host, path) = logic::display(&s.url);
                c.text(row.x + 38 + used as i32 * glyph_w(), y + 9, &ui::clip(&format!("- {}{}", host, path), room - used), 0x8fb0f0);
            }
        }
    }

    fn draw_find(&self, c: &mut Canvas, l: &Layout) {
        let (Some(r), Some(line)) = (l.find, &self.find) else { return };
        c.shadow(r.x, r.y, r.w, r.h, 10);
        c.round(r.x, r.y, r.w, r.h, 8, POPUP);
        let field = Rect { x: r.x + 10, y: r.y + 7, w: r.w - 130, h: 26 };
        c.round(field.x, field.y, field.w, field.h, 6, ui::FIELD);
        let text = line.string();
        let room = ((field.w - 70) / glyph_w()).max(2) as usize;
        let shown: String = text.chars().skip(text.chars().count().saturating_sub(room)).collect();
        if line.all && !text.is_empty() {
            c.fill(field.x + 7, field.y + 4, shown.chars().count() as i32 * glyph_w() + 2, 18, ui::SELECT);
        }
        c.text(field.x + 8, field.y + 5, &shown, ui::TEXT);
        if !line.all {
            c.fill(field.x + 8 + shown.chars().count() as i32 * glyph_w(), field.y + 5, 2, 16, ui::TEXT);
        }
        let found = self.shared.found.borrow();
        let colour = if found.as_str() == "0/0" && !text.is_empty() { 0xe08a8a } else { ui::DIM };
        c.text(field.x + field.w - found.len() as i32 * glyph_w() - 8, field.y + 5, &found, colour);
        for (k, name) in ["up", "down", "close"].iter().enumerate() {
            let b = Rect { x: r.x + r.w - 112 + k as i32 * 34, y: r.y + 5, w: 30, h: 30 };
            hover(c, b, self.pointer, HOVER);
            draw::icon(c, name, b.x + 7, b.y + 7, ui::TEXT);
        }
    }

    fn draw_shelf(&self, c: &mut Canvas, l: &Layout) {
        let Some(s) = l.shelf else { return };
        c.fill(s.x, s.y, s.w, s.h, TOOLBAR);
        c.fill(s.x, s.y, s.w, 1, 0x4a4a4a);
        for (r, (state, name)) in l.shelf_items.iter().zip(&self.shelf) {
            c.round(r.x, r.y, r.w, r.h, 8, if r.has(self.pointer.0, self.pointer.1) { HOVER } else { 0x2f2f2f });
            match state {
                State::Busy => draw::spinner(c, r.x + 10, r.y + 8, self.phase, 0xa9c48c),
                State::Done => draw::icon(c, "file", r.x + 10, r.y + 8, ui::TEXT),
                State::Failed => draw::icon(c, "info", r.x + 10, r.y + 8, 0xe08a8a),
            }
            let room = ((r.w - 44) / glyph_w()) as usize;
            let note = match state {
                State::Busy => "Downloading...",
                State::Done => "Done - click to open",
                State::Failed => "Failed",
            };
            c.text(r.x + 36, r.y + 1, &ui::clip(name, room), ui::TEXT);
            c.text(r.x + 36, r.y + 15, &ui::clip(note, room), if *state == State::Failed { 0xe08a8a } else { ui::DIM });
        }
        hover(c, l.show_all, self.pointer, HOVER);
        c.round(l.show_all.x, l.show_all.y, l.show_all.w, l.show_all.h, 8, if l.show_all.has(self.pointer.0, self.pointer.1) { HOVER } else { 0x2f2f2f });
        c.text(l.show_all.x + 10, l.show_all.y + 8, "Show all", 0xa9c48c);
        hover(c, l.shelf_close, self.pointer, HOVER);
        draw::icon(c, "close", l.shelf_close.x + 6, l.shelf_close.y + 6, ui::TEXT);
    }

    fn draw_status(&self, c: &mut Canvas) {
        let status = self.seen().status.borrow();
        let text = if !status.is_empty() {
            status.clone()
        } else if self.seen().loading.get() && !self.seen().url.borrow().is_empty() {
            format!("Waiting for {}...", logic::display(&self.seen().url.borrow()).0)
        } else {
            return;
        };
        let room = ((self.size.0 / 2) / glyph_w()) as usize;
        let text = ui::clip(&text, room);
        let w = text.chars().count() as i32 * glyph_w() + 16;
        let y = self.top() + self.size.1 - 24;
        c.round(0, y, w + 6, 24, 6, 0x2f2f2f);
        c.fill(0, y, 6, 24, 0x2f2f2f);
        c.text(8, y + 4, &text, ui::TEXT);
    }

    fn select_rows(select: &SelectElement) -> Vec<(Option<usize>, String, bool)> {
        let mut rows = Vec::new();
        for o in select.options() {
            match o {
                SelectElementOptionOrOptgroup::Option(o) => rows.push((Some(o.id), o.label.clone(), o.is_disabled)),
                SelectElementOptionOrOptgroup::Optgroup { label, options } => {
                    rows.push((None, label.clone(), true));
                    for o in options {
                        rows.push((Some(o.id), format!("  {}", o.label), o.is_disabled));
                    }
                }
            }
        }
        rows.truncate(20);
        rows
    }

    /// Where a page's drop-down list shows its choices.
    fn select_box(&self, select: &SelectElement) -> Rect {
        let rows = Self::select_rows(select).len() as i32;
        let pos = select.position();
        let longest = Self::select_rows(select).iter().map(|r| r.1.chars().count()).max().unwrap_or(4) as i32;
        let w = (longest * glyph_w() + 24).max(pos.max.x - pos.min.x).min(self.win.0 - 8);
        let mut y = self.top() + pos.max.y + 2;
        let h = rows * 26 + 8;
        if y + h > self.win.1 {
            y = (self.top() + pos.min.y - h - 2).max(0);
        }
        Rect { x: pos.min.x.clamp(0, (self.win.0 - w).max(0)), y, w, h }
    }

    fn draw_select(&self, c: &mut Canvas) {
        let seen = self.seen();
        let select = seen.select.borrow();
        let Some(select) = select.as_ref() else { return };
        let r = self.select_box(select);
        c.shadow(r.x, r.y, r.w, r.h, 10);
        c.round(r.x, r.y, r.w, r.h, 6, POPUP);
        let chosen = select.selected_options();
        for (k, (id, label, disabled)) in Self::select_rows(select).iter().enumerate() {
            let row = Rect { x: r.x + 4, y: r.y + 4 + k as i32 * 26, w: r.w - 8, h: 26 };
            if id.is_some_and(|i| chosen.contains(&i)) {
                c.round(row.x, row.y, row.w, row.h, 5, ui::SELECT);
            } else if !disabled && row.has(self.pointer.0, self.pointer.1) {
                c.round(row.x, row.y, row.w, row.h, 5, HOVER);
            }
            c.text(row.x + 8, row.y + 5, &ui::clip(label, ((row.w - 16) / glyph_w()) as usize), if *disabled { 0x7a7a7a } else { ui::TEXT });
        }
    }

    fn dialog_box(&self) -> (Rect, Rect, Option<Rect>) {
        let (w, h) = (440, 170);
        let r = Rect { x: (self.win.0 - w) / 2, y: self.top() + 40, w, h };
        let ok = Rect { x: r.x + r.w - 96, y: r.y + r.h - 46, w: 80, h: 32 };
        let cancel = Rect { x: ok.x - 92, ..ok };
        let two = matches!(self.seen().dialog.borrow().as_ref(), Some(SimpleDialog::Confirm(_)) | Some(SimpleDialog::Prompt(_)));
        (r, ok, two.then_some(cancel))
    }

    fn draw_dialog(&self, c: &mut Canvas) {
        let seen = self.seen();
        let dialog = seen.dialog.borrow();
        let Some(dialog) = dialog.as_ref() else { return };
        c.shade(0, self.top(), self.win.0, self.size.1, 90);
        let (r, ok, cancel) = self.dialog_box();
        c.shadow(r.x, r.y, r.w, r.h, 16);
        c.round(r.x, r.y, r.w, r.h, 10, POPUP);
        let host = logic::display(&seen.url.borrow()).0;
        c.text(r.x + 20, r.y + 16, &ui::clip(&format!("{} says", if host.is_empty() { "This page" } else { &host }), 48), ui::TEXT);
        let room = ((r.w - 40) / glyph_w()) as usize;
        let message: Vec<char> = dialog.message().chars().filter(|c| *c != '\r').collect();
        let mut lines: Vec<String> = Vec::new();
        for part in message.split(|c| *c == '\n') {
            for chunk in part.chunks(room.max(1)) {
                lines.push(chunk.iter().collect());
            }
        }
        for (k, line) in lines.iter().take(4).enumerate() {
            c.text(r.x + 20, r.y + 44 + k as i32 * 18, line, ui::DIM);
        }
        ui::button(c, ok, "OK", ui::ACCENT);
        if let Some(cancel) = cancel {
            ui::button(c, cancel, "Cancel", ui::BUTTON);
        }
    }

    fn draw_popup(&self, c: &mut Canvas) {
        let Some(p) = &self.popup else { return };
        let (w, h) = (p.width(), p.height());
        c.shadow(p.x, p.y, w, h, 12);
        c.round(p.x, p.y, w, h, 8, POPUP);
        let under = p.at(self.pointer.0, self.pointer.1);
        let mut y = p.y + 6;
        for (k, i) in p.items.iter().enumerate() {
            match i {
                None => {
                    c.fill(p.x + 10, y + 4, w - 20, 1, 0x474747);
                    y += 9;
                }
                Some(i) => {
                    if under == Some(k) {
                        c.round(p.x + 4, y, w - 8, ROW_H, 5, ui::SELECT);
                    }
                    c.text(p.x + 16, y + 7, &i.label, if i.enabled { ui::TEXT } else { 0x6a6a6a });
                    c.text(p.x + w - 14 - i.key.len() as i32 * glyph_w(), y + 7, i.key, 0x8a8a8a);
                    y += ROW_H;
                }
            }
        }
    }

    fn page_click(&mut self, x: i32, y: i32, background: bool) {
        // Ctrl+click and the middle button open the link under the pointer behind.
        if background {
            let status = self.seen().status.borrow().clone();
            if let Ok(url) = Url::parse(&status) {
                return self.open_behind(url);
            }
        }
        self.typing = false;
        self.find_focus = false;
        self.suggestions.clear();
        self.pressed = true;
        self.mouse(MouseButtonAction::Down, MouseButton::Primary, x, y);
    }

    fn omni_key(&mut self, p: Press) {
        let (shift, ctrl, alt) = (p.mods & 1 != 0, p.mods & 4 != 0, p.mods & 8 != 0);
        let before = self.omni.string();
        match p.code {
            28 | 96 => {
                let text = match self.chosen.and_then(|k| self.suggestions.get(k)) {
                    Some(s) => s.url.clone(),
                    None => self.omni.string(),
                };
                self.typing = false;
                self.suggestions.clear();
                if !text.trim().is_empty() {
                    self.go(&text, alt);
                }
                return;
            }
            1 => {
                if self.suggestions.is_empty() {
                    self.typing = false;
                } else {
                    self.suggestions.clear();
                    self.chosen = None;
                }
                return;
            }
            103 => {
                self.chosen = match self.chosen {
                    Some(0) | None => None,
                    Some(k) => Some(k - 1),
                };
                return;
            }
            108 => {
                if !self.suggestions.is_empty() {
                    self.chosen = Some(self.chosen.map_or(0, |k| (k + 1).min(self.suggestions.len() - 1)));
                }
                return;
            }
            105 => self.omni.left(),
            106 => self.omni.right(),
            102 => self.omni.home(),
            107 => self.omni.end(),
            14 => self.omni.backspace(),
            111 => self.omni.delete(),
            30 if ctrl => self.omni.all = true,
            46 if ctrl => clip::copy(&self.omni.string()),
            45 if ctrl => {
                clip::copy(&self.omni.string());
                self.omni.set("", false);
            }
            47 if ctrl => self.omni.insert(clip::paste().lines().next().unwrap_or("")),
            _ if ctrl || alt => return,
            _ => {
                if let [c] = bytes_for(p.code, p.mods & 1, p.locked, false).as_slice() {
                    if (32..127).contains(c) {
                        self.omni.insert(&(*c as char).to_string());
                    }
                }
                let _ = shift;
            }
        }
        if self.omni.string() != before {
            self.suggest();
        }
    }

    fn find_key(&mut self, p: Press) {
        let (shift, ctrl) = (p.mods & 1 != 0, p.mods & 4 != 0);
        let Some(line) = self.find.as_mut() else { return };
        let before = line.string();
        match p.code {
            28 | 96 => return self.find_step(if shift { -1 } else { 1 }),
            1 => return self.close_find(),
            105 => line.left(),
            106 => line.right(),
            102 => line.home(),
            107 => line.end(),
            14 => line.backspace(),
            111 => line.delete(),
            30 if ctrl => line.all = true,
            47 if ctrl => line.insert(clip::paste().lines().next().unwrap_or("")),
            _ if ctrl || p.mods & 8 != 0 => return,
            _ => {
                if let [c] = bytes_for(p.code, p.mods & 1, p.locked, false).as_slice() {
                    if (32..127).contains(c) {
                        line.insert(&(*c as char).to_string());
                    }
                }
            }
        }
        if self.find.as_ref().is_some_and(|l| l.string() != before) {
            self.find_step(0);
        }
    }

    fn page_key(&mut self, p: Press) {
        let ctrl = p.mods & 4 != 0;
        // Ctrl+V in a page types the clipboard.
        let typed: Vec<Key> = if ctrl && p.code == 47 {
            clip::paste().chars().take(4096).map(|c| if c == '\n' { Key::Named(NamedKey::Enter) } else { Key::Character(c.to_string()) }).collect()
        } else {
            key_of(p).into_iter().collect()
        };
        let mut mods = Modifiers::empty();
        if !(ctrl && p.code == 47) {
            mods.set(Modifiers::SHIFT, p.mods & 1 != 0);
            mods.set(Modifiers::CONTROL, ctrl);
            mods.set(Modifiers::ALT, p.mods & 8 != 0);
        }
        // The window reports presses only; the page gets the release at once.
        for key in typed {
            for state in [KeyState::Down, KeyState::Up] {
                self.send(InputEvent::Keyboard(KeyboardEvent::new_without_event(state, key.clone(), Code::Unidentified, Location::Standard, mods, false, false)));
            }
        }
    }

    /// The keys that work wherever the focus is; true if `p` was one.
    fn shortcut(&mut self, p: Press) -> bool {
        let (shift, ctrl, alt) = (p.mods & 1 != 0, p.mods & 4 != 0, p.mods & 8 != 0);
        if ctrl && !alt {
            match p.code {
                20 if shift => self.reopen(),
                20 => self.new_tab(),
                17 => self.close(self.active),
                15 => self.switch(logic::cycle(self.active, self.tabs.len(), shift)),
                2..=10 => {
                    if let Some(i) = logic::numbered(p.code as usize - 1, self.tabs.len()) {
                        self.switch(i);
                    }
                }
                38 => self.focus_omni(),
                19 => self.view().reload(),
                32 => self.bookmark(),
                48 if shift => self.act(Act::ToggleBar),
                35 => self.open_page("about:history"),
                36 => self.open_page("about:downloads"),
                24 if shift => self.open_page("about:bookmarks"),
                31 => self.act(Act::SavePage),
                33 => self.act(Act::Find),
                13 | 78 => self.act(Act::ZoomIn),
                12 | 74 => self.act(Act::ZoomOut),
                11 => self.act(Act::ZoomReset),
                _ => return false,
            }
            return true;
        }
        if alt && !ctrl {
            match p.code {
                105 => drop(self.view().go_back(1)),
                106 => drop(self.view().go_forward(1)),
                102 => self.go_home(),
                32 => self.focus_omni(),
                _ => return false,
            }
            return true;
        }
        match p.code {
            64 => self.focus_omni(),
            63 => self.view().reload(),
            87 => self.fullscreen(),
            61 if self.find.is_some() => self.find_step(if shift { -1 } else { 1 }),
            _ => return false,
        }
        true
    }
}

impl App for Browser {
    fn size(&self) -> (i32, i32) {
        (W, H)
    }

    fn resizable(&self) -> bool {
        true
    }

    fn resize(&mut self, w: i32, h: i32) {
        self.win = (w, h);
        self.size = (0, 0);
        self.relayout();
    }

    fn title(&self) -> String {
        let t = self.tabs.get(self.active).map(|t| t.seen.title.borrow().clone()).unwrap_or_default();
        if t.is_empty() { "MooRust Browser".into() } else { format!("{} - MooRust Browser", t) }
    }

    fn draw(&mut self, c: &mut Canvas) {
        if self.seen().frame.replace(false) {
            self.capture();
        }
        let l = self.layout();
        let (w, h) = self.size;
        let top = self.top();
        if self.page.len() == (w * h) as usize {
            c.blit(0, top, &self.page, w, h);
        } else {
            c.fill(0, top, w, h, 0x2b2b2b);
        }
        if !self.full {
            self.draw_tabs(c, &l);
            self.draw_toolbar(c, &l);
            if self.bar {
                self.draw_marks(c, &l);
            }
        }
        self.draw_status(c);
        self.draw_find(c, &l);
        self.draw_shelf(c, &l);
        self.draw_suggestions(c, &l);
        self.draw_select(c);
        self.draw_dialog(c);
        self.draw_popup(c);
    }

    fn key(&mut self, p: Press) {
        // A page's question waits for an answer first.
        if self.seen().dialog.borrow().is_some() {
            let dialog = self.seen().dialog.borrow_mut().take();
            match (p.code, dialog) {
                (28 | 96, Some(d)) => d.confirm(),
                (1, Some(d)) => d.dismiss(),
                (_, d) => *self.seen().dialog.borrow_mut() = d,
            }
            self.servo.spin_event_loop();
            return;
        }
        if self.seen().select.borrow().is_some() {
            if p.code == 1 || p.code == 28 {
                let select = self.seen().select.borrow_mut().take();
                if let Some(s) = select {
                    s.submit();
                }
                self.servo.spin_event_loop();
            }
            return;
        }
        if let Some(popup) = &self.popup {
            match p.code {
                1 => self.popup = None,
                28 | 96 => {
                    let under = popup.at(self.pointer.0, self.pointer.1);
                    if let Some(act) = under.and_then(|k| popup.items[k].as_ref()).map(|i| i.act.clone()) {
                        self.act(act);
                    }
                }
                _ => {}
            }
            return;
        }
        if self.shortcut(p) {
            return;
        }
        if self.typing {
            return self.omni_key(p);
        }
        if self.find.is_some() && self.find_focus {
            return self.find_key(p);
        }
        if p.code == 1 {
            if self.full {
                return self.fullscreen();
            }
            if self.seen().loading.get() {
                return self.stop();
            }
        }
        self.page_key(p);
    }

    fn modifiers(&mut self, mods: u32) {
        self.mods = mods;
    }

    fn click(&mut self, x: i32, y: i32, double: bool) {
        self.pointer = (x, y);
        let ctrl = self.mods & 4 != 0;
        // An answer to the page's question.
        if self.seen().dialog.borrow().is_some() {
            let (_, ok, cancel) = self.dialog_box();
            let answer = if ok.has(x, y) { Some(true) } else if cancel.is_some_and(|c| c.has(x, y)) { Some(false) } else { None };
            if let Some(yes) = answer {
                if let Some(d) = self.seen().dialog.borrow_mut().take() {
                    if yes { d.confirm() } else { d.dismiss() }
                }
                self.servo.spin_event_loop();
            }
            return;
        }
        let select = self.seen().select.borrow_mut().take();
        if let Some(mut s) = select {
            let r = self.select_box(&s);
            if r.has(x, y) {
                let k = ((y - r.y - 4) / 26) as usize;
                if let Some((Some(id), _, false)) = Self::select_rows(&s).get(k).cloned() {
                    s.select(vec![id]);
                }
            }
            s.submit();
            self.servo.spin_event_loop();
            return;
        }
        if let Some(popup) = self.popup.take() {
            if let Some(act) = popup.at(x, y).and_then(|k| popup.items[k].as_ref()).map(|i| i.act.clone()) {
                self.popup = Some(popup);
                self.act(act);
            }
            return;
        }
        let l = self.layout();
        // The suggestions under the address bar.
        if self.typing && !self.suggestions.is_empty() {
            let r = l.omni;
            let k = (y - (r.y + r.h + 7)) / 34;
            if x >= r.x && x < r.x + r.w && y >= r.y + r.h + 7 && (k as usize) < self.suggestions.len() {
                let url = self.suggestions[k as usize].url.clone();
                return self.go(&url, false);
            }
        }
        if let Some(f) = l.find {
            if f.has(x, y) {
                self.typing = false;
                self.find_focus = true;
                match (x - (f.x + f.w - 112)) / 34 {
                    0 if x >= f.x + f.w - 112 => self.find_step(-1),
                    1 => self.find_step(1),
                    2 => self.close_find(),
                    _ => {
                        if let Some(line) = self.find.as_mut() {
                            line.all = false;
                        }
                    }
                }
                return;
            }
        }
        if let Some(s) = l.shelf {
            if s.has(x, y) {
                if l.shelf_close.has(x, y) {
                    self.shelf.clear();
                    self.relayout();
                } else if l.show_all.has(x, y) {
                    self.open_page("about:downloads");
                } else if let Some(k) = l.shelf_items.iter().position(|r| r.has(x, y)) {
                    if self.shelf[k].0 == State::Done {
                        let name = self.shelf[k].1.clone();
                        if let Ok(url) = Url::parse(&format!("file:///downloads/{}", name)) {
                            self.open(url);
                        }
                    }
                }
                return;
            }
        }
        if self.in_page(y) {
            return self.page_click(x, y, ctrl);
        }
        if self.full {
            return;
        }
        if y < TABS_H {
            self.typing = false;
            if l.plus.has(x, y) {
                return self.new_tab();
            }
            if let Some(i) = l.tabs.iter().position(|r| r.has(x, y)) {
                let r = l.tabs[i];
                if r.w >= 90 || i == self.active {
                    if x >= r.x + r.w - 28 {
                        return self.close(i);
                    }
                }
                self.switch(i);
            } else if double {
                self.new_tab();
            }
            return;
        }
        if y < TABS_H + TOOL_H {
            let page = self.seen().page.borrow().is_empty();
            if l.back.has(x, y) {
                drop(self.view().go_back(1));
            } else if l.forward.has(x, y) {
                drop(self.view().go_forward(1));
            } else if l.reload.has(x, y) {
                if self.seen().loading.get() { self.stop() } else { self.view().reload() }
            } else if l.home.has(x, y) {
                self.go_home();
            } else if l.zoom.is_some_and(|z| z.has(x, y)) {
                self.zoom(1.0);
            } else if l.star.has(x, y) && page && !self.typing {
                self.bookmark();
            } else if l.omni.has(x, y) {
                if !self.typing {
                    self.focus_omni();
                } else if double {
                    self.omni.all = true;
                } else {
                    self.omni.all = false;
                    let k = ((x - (l.omni.x + 38)) / glyph_w()).max(0) as usize;
                    let start = self.omni.cursor.saturating_sub(((l.star.x - 6 - l.omni.x - 38) / glyph_w()).max(2) as usize - 1);
                    self.omni.cursor = (start + k).min(self.omni.text.len());
                }
            } else if l.downloads.has(x, y) {
                self.typing = false;
                self.open_page("about:downloads");
            } else if l.menu.has(x, y) {
                self.typing = false;
                self.popup = Some(self.app_menu());
            } else {
                self.typing = false;
            }
            self.servo.spin_event_loop();
            return;
        }
        // The bookmarks bar.
        self.typing = false;
        if let Some(k) = l.marks.iter().position(|r| r.has(x, y)) {
            if let Some((url, _)) = library::bookmarks().get(k).cloned() {
                if let Ok(u) = Url::parse(&url) {
                    if ctrl { self.open_behind(u) } else { self.load(u) }
                }
            }
        }
    }

    fn menu(&mut self, x: i32, y: i32) {
        self.pointer = (x, y);
        self.popup = None;
        self.typing = false;
        if self.in_page(y) {
            // Servo answers with what is under the pointer; see ready().
            self.asked_menu = Some((Instant::now(), x, y));
            self.mouse(MouseButtonAction::Down, MouseButton::Secondary, x, y);
            self.mouse(MouseButtonAction::Up, MouseButton::Secondary, x, y);
            return;
        }
        if self.full {
            return;
        }
        let l = self.layout();
        if let Some(i) = l.tabs.iter().position(|r| r.has(x, y)) {
            self.popup = Some(self.tab_menu(i, x, y));
        } else if let Some(k) = l.marks.iter().position(|r| r.has(x, y)) {
            if let Some((url, _)) = library::bookmarks().get(k).cloned() {
                self.popup = Some(Popup {
                    x,
                    y,
                    items: vec![item("Open", "", Act::Open(url.clone())), item("Open in new tab", "", Act::OpenTab(url.clone())), item("Copy address", "", Act::Copy(url.clone())), None, item("Delete", "", Act::Unbookmark(url))],
                    servo: None,
                });
            }
        }
    }

    fn middle(&mut self, x: i32, y: i32) {
        self.pointer = (x, y);
        if self.in_page(y) {
            return self.page_click(x, y, true);
        }
        let l = self.layout();
        if let Some(i) = l.tabs.iter().position(|r| r.has(x, y)) {
            self.close(i);
        } else if let Some(k) = l.marks.iter().position(|r| r.has(x, y)) {
            if let Some(u) = library::bookmarks().get(k).and_then(|b| Url::parse(&b.0).ok()) {
                self.open_behind(u);
            }
        }
    }

    fn release(&mut self, x: i32, y: i32) {
        if std::mem::take(&mut self.pressed) {
            self.mouse(MouseButtonAction::Up, MouseButton::Primary, x, y);
        }
    }

    fn motion(&mut self, x: i32, y: i32) {
        let was = self.pointer;
        self.pointer = (x, y);
        if self.in_page(y) && self.popup.is_none() && self.seen().select.borrow().is_none() {
            let at = self.point(x, y);
            self.send(InputEvent::MouseMove(MouseMoveEvent::new(at)));
        }
        // The bars light up what is under the pointer.
        if !self.in_page(y) || !self.in_page(was.1) || self.popup.is_some() || self.find.is_some() || self.seen().select.borrow().is_some() {
            self.hovered = true;
        }
    }

    fn scroll(&mut self, steps: i32) {
        if self.popup.is_some() || self.seen().select.borrow().is_some() {
            return;
        }
        if self.mods & 4 != 0 {
            return self.act(if steps < 0 { Act::ZoomIn } else { Act::ZoomOut });
        }
        let (x, y) = if self.in_page(self.pointer.1) { self.pointer } else { (self.size.0 / 2, self.top() + self.size.1 / 2) };
        let delta = WheelDelta { x: 0.0, y: -60.0 * steps as f64, z: 0.0, mode: WheelMode::DeltaPixel };
        let at = self.point(x, y);
        self.send(InputEvent::Wheel(WheelEvent::new(delta, at)));
    }

    fn tick(&self) -> Option<Duration> {
        Some(Duration::from_millis(100))
    }

    fn fd(&self) -> Option<RawFd> {
        Some(self.wake)
    }

    fn ready(&mut self) -> bool {
        let mut drain = [0u8; 256];
        // SAFETY: reads into the buffer from the non-blocking pipe.
        while unsafe { libc::read(self.wake, drain.as_mut_ptr().cast(), drain.len()) } > 0 {}
        self.servo.spin_event_loop();
        let opened = std::mem::take(&mut *self.shared.opened.borrow_mut());
        for tab in opened {
            if self.tabs.len() < MAX_TABS {
                self.add(tab);
            }
        }
        self.internal_actions();
        let mut redraw = self.shared.changed.replace(false) | std::mem::take(&mut self.hovered);
        if redraw {
            self.busy = Instant::now();
        }
        // Site icons.
        for t in &mut self.tabs {
            if t.seen.icon.replace(false) {
                t.icon = t.view.favicon().and_then(|i| small_icon(&i));
            }
        }
        // Servo's menu for a right click on the page, or ours if the page said nothing.
        let menu = self.seen().menu.borrow_mut().take();
        if let Some((at, x, y)) = self.asked_menu {
            if menu.is_some() || at.elapsed() > Duration::from_millis(400) {
                self.asked_menu = None;
                self.popup = Some(self.page_menu(x, y, menu));
                redraw = true;
            }
        } else if let Some(m) = menu {
            let (x, y) = self.pointer;
            self.popup = Some(self.page_menu(x, y, Some(m)));
            redraw = true;
        }
        // The download bar.
        let news = library::download_news();
        if !news.is_empty() {
            for (ok, name) in news {
                let state = if ok { State::Done } else { State::Failed };
                match self.shelf.iter().position(|s| s.0 == State::Busy && name.ends_with(&s.1)) {
                    Some(k) => self.shelf[k] = (state, name),
                    None => self.shelf.insert(0, (state, name)),
                }
            }
            self.shelf.truncate(6);
            self.relayout();
            redraw = true;
        }
        // Spinners turn while something loads.
        let turning = self.tabs.iter().any(|t| t.seen.loading.get()) || self.shelf.iter().any(|s| s.0 == State::Busy);
        if turning && self.turned.elapsed() > Duration::from_millis(90) {
            self.turned = Instant::now();
            self.phase = self.phase.wrapping_add(1);
            redraw = true;
        }
        if !self.tabs.is_empty() && self.busy.elapsed() < Duration::from_secs(8) && self.looked.elapsed() > Duration::from_millis(300) {
            self.looked = Instant::now();
            self.view().paint();
            redraw |= self.capture();
        }
        redraw
    }

    fn take_maximize(&mut self) -> bool {
        std::mem::take(&mut self.maximize)
    }

    fn done(&self) -> bool {
        self.closed
    }
}

fn run() -> Result<(), String> {
    // First: the renderer would otherwise take the connection we were handed.
    let desktop = app::connect()?;
    rustls::crypto::aws_lc_rs::default_provider().install_default().map_err(|_| "no crypto provider")?;
    let mut pipe = [0; 2];
    // SAFETY: pipe2 fills two descriptors.
    if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let bar = library::setting("bar", "on") == "on";
    let top = TABS_H + TOOL_H + if bar { MARKS_H } else { 0 };
    let size = dpi::PhysicalSize::new(W as u32, (H - top) as u32);
    let context = Rc::new(SoftwareRenderingContext::new(size).map_err(|e| format!("rendering: {:?}", e))?);
    context.make_current().map_err(|e| format!("rendering: {:?}", e))?;
    // Cookies and site storage are kept here when the browser is closed.
    let mut opts = Opts::default();
    opts.config_dir = std::path::Path::new("/profile").is_dir().then(|| "/profile".into());
    let servo = ServoBuilder::default().opts(opts).event_loop_waker(Box::new(Waker(pipe[1]))).build();
    let shared = Rc::new(Shared { context, opened: RefCell::new(Vec::new()), changed: Cell::new(true), pages: RefCell::new(HashMap::new()), found: RefCell::new(String::new()) });
    let mut browser = Browser {
        servo,
        shared,
        tabs: Vec::new(),
        active: 0,
        wake: pipe[0],
        page: Vec::new(),
        win: (W, H),
        size: (W, H - top),
        omni: Line::default(),
        typing: false,
        suggestions: Vec::new(),
        chosen: None,
        find: None,
        find_focus: false,
        pressed: false,
        closed: false,
        busy: Instant::now(),
        looked: Instant::now(),
        mods: 0,
        pointer: (0, 0),
        popup: None,
        asked_menu: None,
        shelf: Vec::new(),
        full: false,
        maximize: false,
        closed_tabs: Vec::new(),
        bar,
        phase: 0,
        turned: Instant::now(),
        hovered: false,
    };
    let engine = browser.engine();
    match std::env::args().nth(1).and_then(|a| logic::address(&a, &engine)) {
        Some(start) => browser.open(start),
        None => match logic::address(&library::setting("home", ""), &engine) {
            Some(home) => browser.open(home),
            None => browser.new_tab(),
        },
    }
    app::run_on(desktop, &mut browser)
}

fn main() {
    if let Err(e) = run() {
        eprintln!("moo-browser: {}", e);
        std::process::exit(1);
    }
}
