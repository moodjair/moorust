//! A small browser: back, forward, reload, an address bar, and Servo drawing the page.

use std::cell::{Cell, RefCell};
use std::os::fd::RawFd;
use std::rc::Rc;

use keyboard_types::{Code, Key, KeyState, Location, Modifiers, NamedKey};
use moorust_desk::app::{self, App, Press};
use moorust_desk::canvas::{glyph_w, Canvas};
use moorust_desk::keys::bytes_for;
use moorust_desk::ui::{self, Rect};
use servo::{
    DeviceIntRect, DeviceIntSize, DevicePoint, EventLoopWaker, InputEvent, KeyboardEvent, MouseButton, MouseButtonAction,
    MouseButtonEvent, MouseMoveEvent, RenderingContext, Servo, ServoBuilder, SoftwareRenderingContext, WebView,
    WebViewBuilder, WebViewDelegate, WebViewPoint, WheelDelta, WheelEvent, WheelMode,
};
use url::Url;

const W: i32 = 1024;
const H: i32 = 680;
const BAR: i32 = 36;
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

#[derive(Default)]
struct Seen {
    frame: Cell<bool>,
    url: RefCell<Option<String>>,
    title: RefCell<String>,
    loading: Cell<bool>,
}

impl WebViewDelegate for Seen {
    fn notify_new_frame_ready(&self, view: WebView) {
        view.paint();
        self.frame.set(true);
    }
    fn notify_url_changed(&self, _: WebView, url: Url) {
        *self.url.borrow_mut() = Some(url.to_string());
    }
    fn notify_page_title_changed(&self, _: WebView, title: Option<String>) {
        *self.title.borrow_mut() = title.unwrap_or_default();
    }
    fn notify_load_status_changed(&self, _: WebView, status: servo::LoadStatus) {
        self.loading.set(status != servo::LoadStatus::Complete);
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
    view: WebView,
    context: Rc<SoftwareRenderingContext>,
    seen: Rc<Seen>,
    wake: RawFd,
    page: Vec<u32>,
    bar: String,
    typing: bool,
    pressed: bool,
}

fn buttons() -> Vec<Rect> {
    ui::row(8, 6, &["<", ">", "R"])
}

fn point(x: i32, y: i32) -> WebViewPoint {
    WebViewPoint::Device(DevicePoint::new(x as f32, (y - BAR) as f32))
}

impl Browser {
    fn send(&self, event: InputEvent) {
        self.view.notify_input_event(event);
        self.servo.spin_event_loop();
    }

    fn button(&self, action: MouseButtonAction, x: i32, y: i32) {
        self.send(InputEvent::MouseButton(MouseButtonEvent::new(action, MouseButton::Primary, point(x, y))));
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

    fn title(&self) -> String {
        let t = self.seen.title.borrow();
        if t.is_empty() { "Web browser".into() } else { format!("{} - Browser", t) }
    }

    fn draw(&mut self, c: &mut Canvas) {
        if self.seen.frame.replace(false) {
            let size = DeviceIntSize::new(W, H - BAR);
            if let Some(image) = self.context.read_to_image(DeviceIntRect::from_size(size)) {
                self.page = image.pixels().map(|p| (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32).collect();
            }
        }
        c.fill(0, 0, W, BAR, ui::BAR);
        for (r, label) in buttons().into_iter().zip(["<", ">", "R"]) {
            ui::button(c, r, label, ui::BUTTON);
        }
        let x = buttons()[2].x + buttons()[2].w + 10;
        c.fill(x, 6, W - x - 8, 24, if self.typing { 0xffffff } else { ui::FIELD });
        if let Some(url) = self.seen.url.borrow_mut().take() {
            if !self.typing {
                self.bar = if url.starts_with("data:") { String::new() } else { url };
            }
        }
        let room = ((W - x - 20) / glyph_w()) as usize;
        let shown: String = if self.typing {
            let tail: String = self.bar.chars().skip(self.bar.chars().count().saturating_sub(room - 1)).collect();
            tail + "_"
        } else if self.seen.loading.get() {
            ui::clip(&format!("Loading... {}", self.bar), room)
        } else {
            ui::clip(&self.bar, room)
        };
        c.text(x + 6, 10, &shown, if self.typing { 0x16181d } else { ui::TEXT });
        if self.page.len() == (W * (H - BAR)) as usize {
            c.blit(0, BAR, &self.page, W, H - BAR);
        } else {
            c.fill(0, BAR, W, H - BAR, 0xffffff);
        }
    }

    fn key(&mut self, p: Press) {
        let ctrl = p.mods & 4 != 0;
        // Ctrl+L: to the address bar.
        if ctrl && p.code == 38 {
            (self.typing, self.bar) = (true, String::new());
            return;
        }
        if ctrl && p.code == 19 {
            self.view.reload();
            return;
        }
        if self.typing {
            match bytes_for(p.code, p.mods, p.locked, false).as_slice() {
                [b'\r'] => {
                    self.typing = false;
                    if let Some(url) = address(&self.bar) {
                        self.view.load(url);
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
        let Some(key) = key_of(p) else { return };
        let mut mods = Modifiers::empty();
        mods.set(Modifiers::SHIFT, p.mods & 1 != 0);
        mods.set(Modifiers::CONTROL, ctrl);
        mods.set(Modifiers::ALT, p.mods & 8 != 0);
        // The window reports presses only; the page gets the release at once.
        for state in [KeyState::Down, KeyState::Up] {
            self.send(InputEvent::Keyboard(KeyboardEvent::new_without_event(state, key.clone(), Code::Unidentified, Location::Standard, mods, false, false)));
        }
    }

    fn click(&mut self, x: i32, y: i32, _: bool) {
        if y >= BAR {
            self.typing = false;
            self.pressed = true;
            self.button(MouseButtonAction::Down, x, y);
            return;
        }
        match buttons().iter().position(|r| r.has(x, y)) {
            Some(0) => drop(self.view.go_back(1)),
            Some(1) => drop(self.view.go_forward(1)),
            Some(_) => self.view.reload(),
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
        self.send(InputEvent::Wheel(WheelEvent::new(delta, point(W / 2, H / 2))));
    }

    fn tick(&self) -> Option<std::time::Duration> {
        Some(std::time::Duration::from_millis(100))
    }

    fn fd(&self) -> Option<RawFd> {
        Some(self.wake)
    }

    fn ready(&mut self) -> bool {
        let mut drain = [0u8; 256];
        // SAFETY: reads into the buffer from the non-blocking pipe.
        while unsafe { libc::read(self.wake, drain.as_mut_ptr().cast(), drain.len()) } > 0 {}
        self.servo.spin_event_loop();
        self.seen.frame.get() || self.seen.url.borrow().is_some()
    }
}

fn run() -> Result<(), String> {
    rustls::crypto::aws_lc_rs::default_provider().install_default().map_err(|_| "no crypto provider")?;
    let mut pipe = [0; 2];
    // SAFETY: pipe2 fills two descriptors.
    if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let size = dpi::PhysicalSize::new(W as u32, (H - BAR) as u32);
    let context = Rc::new(SoftwareRenderingContext::new(size).map_err(|e| format!("rendering: {:?}", e))?);
    context.make_current().map_err(|e| format!("rendering: {:?}", e))?;
    let servo = ServoBuilder::default().event_loop_waker(Box::new(Waker(pipe[1]))).build();
    let seen = Rc::new(Seen::default());
    let start = std::env::args().nth(1).and_then(|a| address(&a)).or_else(|| Url::parse(HOME).ok()).ok_or("no start page")?;
    let view = WebViewBuilder::new(&servo, context.clone()).url(start).delegate(seen.clone()).build();

    let mut browser = Browser { servo, view, context, seen, wake: pipe[0], page: Vec::new(), bar: String::new(), typing: false, pressed: false };
    app::run(&mut browser)
}

fn main() {
    if let Err(e) = run() {
        eprintln!("moo-browser: {}", e);
        std::process::exit(1);
    }
}
