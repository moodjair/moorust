//! A small browser: tabs, back, forward, reload, an address bar, and Servo drawing the page.

use std::cell::{Cell, RefCell};
use std::os::fd::RawFd;
use std::rc::Rc;
use std::time::{Duration, Instant};

use keyboard_types::{Code, Key, KeyState, Location, Modifiers, NamedKey};
use moorust_desk::app::{self, App, Press};
use moorust_desk::canvas::{glyph_w, Canvas};
use moorust_desk::clip;
use moorust_desk::keys::bytes_for;
use moorust_desk::ui::{self, Rect};
use servo::{
    DeviceIntRect, DeviceIntSize, DevicePoint, EventLoopWaker, InputEvent, KeyboardEvent, MouseButton, MouseButtonAction,
    MouseButtonEvent, MouseMoveEvent, RenderingContext, Servo, ServoBuilder, SoftwareRenderingContext, WebView,
    CreateNewWebViewRequest, Opts, WebViewBuilder, WebViewDelegate, WebViewPoint, WheelDelta, WheelEvent, WheelMode,
};
use url::Url;

const W: i32 = 1024;
const H: i32 = 680;
const TABS: i32 = 28;
const BAR: i32 = TABS + 36;
const TAB_W: i32 = 180;
const MAX_TABS: usize = 12;
const HOME: &str = "data:text/html,<meta charset=utf-8><body style='font-family:sans-serif;text-align:center;margin-top:120px'><h1>MooRust Browser</h1><p>Type an address or a search above and press Enter.</p>";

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

mod library;

/// What all tabs share: where they draw, and pages that asked for a new tab.
struct Shared {
    context: Rc<SoftwareRenderingContext>,
    opened: RefCell<Vec<Tab>>,
    changed: Cell<bool>,
}

#[derive(Default)]
struct Seen {
    frame: Cell<bool>,
    url: RefCell<String>,
    title: RefCell<String>,
    loading: Cell<bool>,
}

struct Delegate {
    seen: Rc<Seen>,
    shared: Rc<Shared>,
}

struct Tab {
    view: WebView,
    seen: Rc<Seen>,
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
        *self.seen.url.borrow_mut() = if url.starts_with("data:") { String::new() } else { url };
        self.shared.changed.set(true);
    }
    fn notify_page_title_changed(&self, _: WebView, title: Option<String>) {
        *self.seen.title.borrow_mut() = title.unwrap_or_default();
        self.shared.changed.set(true);
    }
    fn notify_load_status_changed(&self, _: WebView, status: servo::LoadStatus) {
        self.seen.loading.set(status != servo::LoadStatus::Complete);
        if status == servo::LoadStatus::Complete {
            library::visited(&self.seen.url.borrow(), &self.seen.title.borrow());
        }
        self.shared.changed.set(true);
    }
    /// Archives, installers and the like are downloaded instead of shown.
    fn request_navigation(&self, _: WebView, request: servo::NavigationRequest) {
        if library::is_download(&request.url) && library::download(request.url.as_str()) {
            request.deny();
        } else {
            request.allow();
        }
    }
    /// A link that wants a window of its own gets a tab.
    fn request_create_new(&self, _: WebView, request: CreateNewWebViewRequest) {
        let (delegate, seen) = Delegate::new(&self.shared);
        let view = request.builder(self.shared.context.clone()).delegate(delegate).build();
        self.shared.opened.borrow_mut().push(Tab { view, seen });
        self.shared.changed.set(true);
    }
}

/// What was typed in the address bar: an address, or else words to search for.
fn address(text: &str) -> Option<Url> {
    let text = text.trim();
    if text.contains("://") || text.starts_with("data:") || text.starts_with("about:") {
        return Url::parse(text).ok();
    }
    if !text.contains(' ') && (text.contains('.') || text.starts_with("localhost")) {
        return Url::parse(&format!("https://{}", text)).ok();
    }
    Url::parse_with_params("https://duckduckgo.com/html/", &[("q", text)]).ok()
}

struct Browser {
    servo: Servo,
    shared: Rc<Shared>,
    tabs: Vec<Tab>,
    active: usize,
    wake: RawFd,
    page: Vec<u32>,
    /// Size of the page area.
    size: (i32, i32),
    bar: String,
    typing: bool,
    pressed: bool,
    closed: bool,
    /// For a while after something happens the page is looked at again and again: Servo
    /// does not always announce its last frame.
    busy: Instant,
    looked: Instant,
}

/// Back, forward, reload, bookmark this page, the bookmarks, the history, save.
const BUTTONS: [&str; 7] = ["<", ">", "R", "*", "B", "H", "Save"];

fn buttons() -> Vec<Rect> {
    ui::row(8, TABS + 6, &BUTTONS)
}

fn point(x: i32, y: i32) -> WebViewPoint {
    WebViewPoint::Device(DevicePoint::new(x as f32, (y - BAR) as f32))
}

impl Browser {
    fn view(&self) -> &WebView {
        &self.tabs[self.active].view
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

    fn button(&mut self, action: MouseButtonAction, x: i32, y: i32) {
        self.send(InputEvent::MouseButton(MouseButtonEvent::new(action, MouseButton::Primary, point(x, y))));
    }

    fn open(&mut self, url: Url) {
        if self.tabs.len() >= MAX_TABS {
            return;
        }
        let (delegate, seen) = Delegate::new(&self.shared);
        let view = WebViewBuilder::new(&self.servo, self.shared.context.clone()).url(url).delegate(delegate).build();
        self.add(Tab { view, seen });
    }

    fn add(&mut self, tab: Tab) {
        self.tabs.push(tab);
        self.switch(self.tabs.len() - 1);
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
        (self.typing, self.pressed) = (false, false);
        self.shared.changed.set(true);
        self.servo.spin_event_loop();
    }

    fn close(&mut self, i: usize) {
        self.tabs.remove(i);
        if self.tabs.is_empty() {
            self.closed = true;
            return;
        }
        let next = if i < self.active { self.active - 1 } else { self.active.min(self.tabs.len() - 1) };
        self.switch(next);
    }

    fn show_list(&mut self, url: Option<Url>) {
        if let Some(url) = url {
            self.typing = false;
            self.view().load(url);
            self.servo.spin_event_loop();
        }
    }

    fn bookmark(&mut self) {
        let tab = &self.tabs[self.active];
        library::toggle_bookmark(&tab.seen.url.borrow(), &tab.seen.title.borrow());
        self.shared.changed.set(true);
    }

    fn save(&mut self) {
        let url = self.tabs[self.active].seen.url.borrow().clone();
        library::download(&url);
    }

    fn new_tab(&mut self) {
        if let Ok(url) = Url::parse(HOME) {
            self.open(url);
            (self.typing, self.bar) = (true, String::new());
        }
    }

    fn tab_width(&self) -> i32 {
        TAB_W.min((self.size.0 - 36) / self.tabs.len().max(1) as i32)
    }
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

impl App for Browser {
    fn size(&self) -> (i32, i32) {
        (W, H)
    }

    fn resizable(&self) -> bool {
        true
    }

    fn resize(&mut self, w: i32, h: i32) {
        self.size = (w.max(200), (h - BAR).max(100));
        let size = dpi::PhysicalSize::new(self.size.0 as u32, self.size.1 as u32);
        self.view().resize(size);
        self.page.clear();
        self.busy = Instant::now();
        self.tabs[self.active].seen.frame.set(true);
        self.servo.spin_event_loop();
    }

    fn title(&self) -> String {
        let t = self.tabs.get(self.active).map(|t| t.seen.title.borrow().clone()).unwrap_or_default();
        if t.is_empty() { "Web browser".into() } else { format!("{} - Browser", t) }
    }

    fn draw(&mut self, c: &mut Canvas) {
        let (w, h) = self.size;
        if self.tabs[self.active].seen.frame.replace(false) {
            self.capture();
        }
        let tab = &self.tabs[self.active];
        // The tabs.
        c.fill(0, 0, c.w, TABS, ui::FIELD);
        let width = self.tab_width();
        for (i, t) in self.tabs.iter().enumerate() {
            let x = i as i32 * width;
            c.fill(x + 1, 2, width - 2, TABS - 2, if i == self.active { ui::BAR } else { ui::BACK });
            let title = t.seen.title.borrow();
            let name = if title.is_empty() { "New tab" } else { &title };
            c.text(x + 8, 7, &ui::clip(name, ((width - 34) / glyph_w()).max(0) as usize), if i == self.active { ui::TEXT } else { ui::DIM });
            c.glyph(x + width - 18, 7, '×', ui::DIM, true);
        }
        c.text(self.tabs.len() as i32 * width + 12, 7, "+", ui::TEXT);
        // Back, forward, reload and the address.
        c.fill(0, TABS, c.w, BAR - TABS, ui::BAR);
        let marked = library::is_bookmarked(&tab.seen.url.borrow());
        for (r, label) in buttons().into_iter().zip(BUTTONS) {
            ui::button(c, r, label, if label == "*" && marked { ui::ACCENT } else { ui::BUTTON });
        }
        let last = buttons()[BUTTONS.len() - 1];
        let x = last.x + last.w + 10;
        c.fill(x, TABS + 6, c.w - x - 8, 24, if self.typing { 0xffffff } else { ui::FIELD });
        let room = ((c.w - x - 20) / glyph_w()).max(2) as usize;
        let url = tab.seen.url.borrow();
        let shown: String = if self.typing {
            let tail: String = self.bar.chars().skip(self.bar.chars().count().saturating_sub(room - 1)).collect();
            tail + "_"
        } else if tab.seen.loading.get() {
            ui::clip(&format!("Loading... {}", url), room)
        } else {
            ui::clip(&url, room)
        };
        c.text(x + 6, TABS + 10, &shown, if self.typing { 0x16181d } else { ui::TEXT });
        if self.page.len() == (w * h) as usize {
            c.blit(0, BAR, &self.page, w, h);
        } else {
            c.fill(0, BAR, w, h, 0xffffff);
        }
    }

    fn key(&mut self, p: Press) {
        let ctrl = p.mods & 4 != 0;
        if ctrl {
            match p.code {
                // Ctrl+T, W, Tab, L, R.
                20 => return self.new_tab(),
                17 => return self.close(self.active),
                15 => return self.switch((self.active + 1) % self.tabs.len()),
                38 => return (self.typing, self.bar) = (true, String::new()),
                19 => return self.view().reload(),
                // Ctrl+D, B, H, S.
                32 => return self.bookmark(),
                48 => return self.show_list(library::bookmarks_page()),
                35 => return self.show_list(library::history_page()),
                31 => return self.save(),
                // Ctrl+C copies the address (or what is typed in the bar).
                46 if self.typing => return clip::copy(&self.bar),
                46 if p.mods & 1 != 0 => return clip::copy(&self.tabs[self.active].seen.url.borrow()),
                47 if self.typing => return self.bar.push_str(clip::paste().lines().next().unwrap_or("")),
                _ => {}
            }
        }
        if self.typing {
            match bytes_for(p.code, p.mods, p.locked, false).as_slice() {
                [b'\r'] => {
                    self.typing = false;
                    if let Some(url) = address(&self.bar) {
                        self.view().load(url);
                    }
                }
                [0x1b] => self.typing = false,
                [0x7f] => {
                    self.bar.pop();
                }
                [c] if (32..127).contains(c) => self.bar.push(*c as char),
                _ => {}
            }
            self.servo.spin_event_loop();
            return;
        }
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

    fn click(&mut self, x: i32, y: i32, _: bool) {
        if y >= BAR {
            self.typing = false;
            self.pressed = true;
            self.button(MouseButtonAction::Down, x, y);
            return;
        }
        if y < TABS {
            let width = self.tab_width();
            let i = (x / width.max(1)) as usize;
            if i < self.tabs.len() {
                if x % width >= width - 24 {
                    self.close(i);
                } else {
                    self.switch(i);
                }
            } else if x < self.tabs.len() as i32 * width + 36 {
                self.new_tab();
            }
            return;
        }
        match buttons().iter().position(|r| r.has(x, y)) {
            Some(0) => drop(self.view().go_back(1)),
            Some(1) => drop(self.view().go_forward(1)),
            Some(2) => self.view().reload(),
            Some(3) => self.bookmark(),
            Some(4) => self.show_list(library::bookmarks_page()),
            Some(5) => self.show_list(library::history_page()),
            Some(_) => self.save(),
            None => {
                if !self.typing {
                    (self.typing, self.bar) = (true, String::new());
                }
            }
        }
        self.servo.spin_event_loop();
    }

    fn release(&mut self, x: i32, y: i32) {
        if std::mem::take(&mut self.pressed) {
            self.button(MouseButtonAction::Up, x, y);
        }
    }

    fn motion(&mut self, x: i32, y: i32) {
        if y >= BAR {
            self.send(InputEvent::MouseMove(MouseMoveEvent::new(point(x, y))));
        }
    }

    fn scroll(&mut self, steps: i32) {
        let delta = WheelDelta { x: 0.0, y: -60.0 * steps as f64, z: 0.0, mode: WheelMode::DeltaPixel };
        self.send(InputEvent::Wheel(WheelEvent::new(delta, point(self.size.0 / 2, BAR + self.size.1 / 2))));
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
            self.add(tab);
        }
        let mut redraw = self.shared.changed.replace(false);
        if redraw {
            self.busy = Instant::now();
        }
        if !self.tabs.is_empty() && self.busy.elapsed() < Duration::from_secs(8) && self.looked.elapsed() > Duration::from_millis(300) {
            self.looked = Instant::now();
            self.view().paint();
            redraw |= self.capture();
        }
        redraw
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
    let size = dpi::PhysicalSize::new(W as u32, (H - BAR) as u32);
    let context = Rc::new(SoftwareRenderingContext::new(size).map_err(|e| format!("rendering: {:?}", e))?);
    context.make_current().map_err(|e| format!("rendering: {:?}", e))?;
    // Cookies and site storage are kept here when the browser is closed.
    let mut opts = Opts::default();
    opts.config_dir = std::path::Path::new("/profile").is_dir().then(|| "/profile".into());
    let servo = ServoBuilder::default().opts(opts).event_loop_waker(Box::new(Waker(pipe[1]))).build();
    let shared = Rc::new(Shared { context, opened: RefCell::new(Vec::new()), changed: Cell::new(true) });
    let start = std::env::args().nth(1).and_then(|a| address(&a)).or_else(|| Url::parse(HOME).ok()).ok_or("no start page")?;
    let mut browser = Browser { servo, shared, tabs: Vec::new(), active: 0, wake: pipe[0], page: Vec::new(), size: (W, H - BAR), bar: String::new(), typing: false, pressed: false, closed: false, busy: Instant::now(), looked: Instant::now() };
    browser.open(start);
    app::run_on(desktop, &mut browser)
}

fn main() {
    if let Err(e) = run() {
        eprintln!("moo-browser: {}", e);
        std::process::exit(1);
    }
}
