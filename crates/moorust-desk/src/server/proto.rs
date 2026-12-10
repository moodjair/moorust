//! What outside applications (GTK, Chromium, winit) expect beyond a plain window: the
//! clipboard, subsurfaces, popups, cursors and server-side decorations.

use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use wayland_protocols::wp::cursor_shape::v1::server::{wp_cursor_shape_device_v1, wp_cursor_shape_manager_v1};
use wayland_protocols::xdg::decoration::zv1::server::{zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1};
use wayland_protocols::xdg::shell::server::{xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel};
use wayland_server::backend::ClientId;
use wayland_server::protocol::{
    wl_data_device, wl_data_device_manager, wl_data_offer, wl_data_source, wl_pointer, wl_subcompositor, wl_subsurface,
    wl_surface,
};
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum};

use super::{State, SurfaceData};
use crate::canvas::Canvas;

/// Text types offered for the desktop's own clipboard, best first.
const TEXT: [&str; 5] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "TEXT", "STRING"];
const LIMIT: usize = 1 << 20;

pub struct Sub {
    pub sub: wl_subsurface::WlSubsurface,
    pub surface: wl_surface::WlSurface,
    pub parent: wl_surface::WlSurface,
    pub x: i32,
    pub y: i32,
}

pub struct Popup {
    pub popup: xdg_popup::XdgPopup,
    pub surface: wl_surface::WlSurface,
    pub parent: wl_surface::WlSurface,
    /// Where it is, from the parent's window geometry origin.
    pub x: i32,
    pub y: i32,
    pub grab: bool,
}

#[derive(Clone)]
pub enum Cursor {
    Surface(wl_surface::WlSurface, i32, i32),
    Shape(wp_cursor_shape_device_v1::Shape),
    Hidden,
}

#[derive(Default)]
pub struct Extra {
    pub surfaces: Vec<wl_surface::WlSurface>,
    pub subs: Vec<Sub>,
    pub popups: Vec<Popup>,
    /// What an application asked the pointer to look like; none: our arrow.
    pub cursor: Option<Cursor>,
    pub devices: Vec<wl_data_device::WlDataDevice>,
    /// A client's selection, and when it was made.
    pub selection: Option<(wl_data_source::WlDataSource, SystemTime)>,
    /// The time our copy of a client's selection was written to the shared clipboard file:
    /// a later change there is one of the desktop's own applications copying.
    pub bridged: Arc<Mutex<Option<SystemTime>>>,
    /// The clipboard file's time when the focused application was last given a selection.
    pub offered: Option<SystemTime>,
    pub primary: super::primary::Primary,
    /// Kept here, beside the clipboard, so that the compositor's state needs no new fields:
    /// the workspaces, the clipboard history and a drag in progress.
    pub desks: super::workspace::Desks,
    pub clips: super::cliphist::History,
    pub dnd: super::dnd::Dnd,
}

#[derive(Default, Clone, Copy)]
pub struct Positioner {
    size: (i32, i32),
    anchor_rect: (i32, i32, i32, i32),
    anchor: u32,
    gravity: u32,
    offset: (i32, i32),
    adjust: u32,
}

pub enum OfferFrom {
    Source(wl_data_source::WlDataSource),
    File(String),
}

impl State {
    fn geometry(surface: &wl_surface::WlSurface) -> Option<(i32, i32, i32, i32)> {
        surface.data::<SurfaceData>().and_then(|d| d.geometry.lock().ok().and_then(|g| *g))
    }

    /// The visible size: the window geometry if the application gave one, else its buffer.
    pub(super) fn visible_size(surface: &wl_surface::WlSurface) -> (i32, i32) {
        let image = surface.data::<SurfaceData>().and_then(|d| d.image.lock().ok().map(|i| (i.0, i.1))).unwrap_or((0, 0));
        match Self::geometry(surface) {
            Some((_, _, w, h)) if w > 0 && h > 0 && image.0 > 0 => (w, h),
            _ => image,
        }
    }

    /// Where on the screen a surface's top left corner is.
    pub(super) fn surface_origin(&self, s: &wl_surface::WlSurface) -> Option<(i32, i32)> {
        self.origin_at(s, 0)
    }

    fn origin_at(&self, s: &wl_surface::WlSurface, depth: u32) -> Option<(i32, i32)> {
        if depth > 16 {
            return None;
        }
        let (gx, gy) = Self::geometry(s).map_or((0, 0), |g| (g.0, g.1));
        if let Some(w) = self.windows.iter().find(|w| &w.surface == s) {
            return Some((w.x - gx, w.y - gy));
        }
        if let Some(sub) = self.ext.subs.iter().find(|x| &x.surface == s) {
            return self.origin_at(&sub.parent, depth + 1).map(|(x, y)| (x + sub.x, y + sub.y));
        }
        let p = self.ext.popups.iter().find(|p| &p.surface == s)?;
        let (px, py) = self.origin_at(&p.parent, depth + 1)?;
        let (pgx, pgy) = Self::geometry(&p.parent).map_or((0, 0), |g| (g.0, g.1));
        Some((px + pgx + p.x - gx, py + pgy + p.y - gy))
    }

    /// The topmost surface of a tree (a surface and its subsurfaces) at a screen point.
    fn hit_tree(&self, s: &wl_surface::WlSurface, ox: i32, oy: i32, x: i32, y: i32, depth: u32) -> Option<(wl_surface::WlSurface, i32, i32)> {
        if depth > 16 {
            return None;
        }
        for sub in self.ext.subs.iter().rev().filter(|c| &c.parent == s && c.surface.is_alive()) {
            if let Some(hit) = self.hit_tree(&sub.surface, ox + sub.x, oy + sub.y, x, y, depth + 1) {
                return Some(hit);
            }
        }
        let (w, h) = s.data::<SurfaceData>().and_then(|d| d.image.lock().ok().map(|i| (i.0, i.1))).unwrap_or((0, 0));
        (x >= ox && y >= oy && x < ox + w && y < oy + h).then(|| (s.clone(), ox, oy))
    }

    /// The surface under a point, popups first, and its origin; title bars are not in it.
    pub(super) fn hit(&self, x: i32, y: i32) -> Option<(wl_surface::WlSurface, i32, i32)> {
        for p in self.ext.popups.iter().rev() {
            if let Some((ox, oy)) = self.surface_origin(&p.surface) {
                if let Some(hit) = self.hit_tree(&p.surface, ox, oy, x, y, 0) {
                    return Some(hit);
                }
            }
        }
        let (i, title) = self.window_at(x, y)?;
        if title {
            return None;
        }
        let win = &self.windows[i];
        let (ox, oy) = self.surface_origin(&win.surface)?;
        // Within the window's frame only: a shadow drawn around it is not the window.
        self.hit_tree(&win.surface, ox, oy, x, y, 0).or(Some((win.surface.clone(), ox, oy)))
    }

    /// A button press: into a popup, or outside open menus, which closes them.
    pub(super) fn client_popup_click(&mut self) -> bool {
        if self.ext.popups.is_empty() {
            return false;
        }
        let (x, y) = self.pointer;
        if self.ext.popups.iter().any(|p| self.surface_origin(&p.surface).is_some_and(|(ox, oy)| self.hit_tree(&p.surface, ox, oy, x, y, 0).is_some())) {
            return false;
        }
        if self.ext.popups.iter().any(|p| p.grab) {
            for p in self.ext.popups.iter().rev() {
                p.popup.popup_done();
            }
            self.dirty = true;
            return true;
        }
        false
    }

    /// Draw a surface, cut to a rectangle, and its subsurfaces.
    fn draw_surface(&self, c: &mut Canvas, s: &wl_surface::WlSurface, x: i32, y: i32, clip: (i32, i32, i32, i32), depth: u32) {
        if depth > 16 {
            return;
        }
        let subs: Vec<(wl_surface::WlSurface, i32, i32)> = self.ext.subs.iter().filter(|c| &c.parent == s && c.surface.is_alive()).map(|c| (c.surface.clone(), c.x, c.y)).collect();
        // A subsurface placed below its parent has a negative place: none here, all above.
        if let Some(data) = s.data::<SurfaceData>() {
            let alpha = data.alpha.load(std::sync::atomic::Ordering::Relaxed);
            if let Ok(image) = data.image.lock() {
                blit(c, x, y, &image.2, image.0, image.1, alpha, clip);
            }
        }
        for (sub, dx, dy) in subs {
            self.draw_surface(c, &sub, x + dx, y + dy, clip, depth + 1);
        }
    }

    /// A window's contents: its surface tree at its place, cut to its frame.
    pub(super) fn draw_window(&self, c: &mut Canvas, s: &wl_surface::WlSurface, x: i32, y: i32) {
        let (w, h) = Self::visible_size(s);
        let (gx, gy) = Self::geometry(s).map_or((0, 0), |g| (g.0, g.1));
        self.draw_surface(c, s, x - gx, y - gy, (x, y, w, h), 0);
    }

    pub(super) fn draw_popups(&self, c: &mut Canvas) {
        for p in &self.ext.popups {
            if let Some((x, y)) = self.surface_origin(&p.surface) {
                self.draw_surface(c, &p.surface, x, y, (0, 0, c.w, c.h), 0);
            }
        }
    }

    /// The application's own cursor, or a drawn shape; false: draw the usual arrow.
    pub(super) fn draw_cursor(&self, c: &mut Canvas) -> bool {
        let (px, py) = self.pointer;
        match &self.ext.cursor {
            None => false,
            Some(Cursor::Hidden) => true,
            Some(Cursor::Surface(s, hx, hy)) => {
                if !s.is_alive() {
                    return false;
                }
                self.draw_surface(c, s, px - hx, py - hy, (0, 0, c.w, c.h), 0);
                true
            }
            Some(Cursor::Shape(shape)) => draw_shape(c, px, py, *shape),
        }
    }

    /// Frames for every surface, mapped or not, so that no application waits forever.
    pub(super) fn all_frames(&mut self) {
        let time = self.time();
        self.ext.surfaces.retain(|s| s.is_alive());
        for s in &self.ext.surfaces {
            if let Some(Ok(mut p)) = s.data::<SurfaceData>().map(|d| d.pending.lock()) {
                for f in p.frames.drain(..) {
                    f.done(time);
                }
            }
        }
    }

    /// The pointer went over another surface: its application sets the cursor anew.
    pub(super) fn pointer_left(&mut self) {
        self.ext.cursor = None;
    }

    pub(super) fn clip_path(&self) -> Option<(String, u32, u32)> {
        self.session.as_ref().map(|s| (format!("/run/user/{}/desk-clipboard", s.user.uid), s.user.uid, s.user.gid))
    }

    /// Give the focused application the current selection: a client's, or the text in the
    /// desktop's own clipboard if one of our applications copied later.
    pub(super) fn offer_selection(&mut self) {
        let Some(focus) = self.focus.clone().filter(|f| f.is_alive()) else { return };
        let file = self.clip_path();
        let changed = file.as_ref().and_then(|(p, ..)| std::fs::metadata(p).ok()).filter(|m| m.len() > 0).and_then(|m| m.modified().ok());
        self.ext.offered = changed;
        let bridged = self.ext.bridged.lock().ok().and_then(|b| *b);
        let ours_newer = match (&self.ext.selection, changed) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some((_, when)), Some(t)) => t > *when && Some(t) != bridged,
        };
        if ours_newer {
            if let Some((source, _)) = self.ext.selection.take() {
                source.cancelled();
            }
        }
        self.ext.selection = self.ext.selection.take().filter(|(s, _)| s.is_alive());
        for device in self.ext.devices.iter().filter(|d| d.is_alive() && d.id().same_client_as(&focus.id())) {
            let (Some(client), Some(dh)) = (device.client(), device.handle().upgrade().map(DisplayHandle::from)) else { continue };
            let (from, mimes) = match (&self.ext.selection, &file) {
                (Some((source, _)), _) => (OfferFrom::Source(source.clone()), source.data::<Mutex<Vec<String>>>().and_then(|m| m.lock().ok().map(|m| m.clone())).unwrap_or_default()),
                (None, Some((path, ..))) if changed.is_some() => (OfferFrom::File(path.clone()), TEXT.iter().map(|s| s.to_string()).collect()),
                _ => {
                    device.selection(None);
                    continue;
                }
            };
            let Ok(offer) = client.create_resource::<wl_data_offer::WlDataOffer, OfferFrom, State>(&dh, device.version(), from) else { continue };
            device.data_offer(&offer);
            for m in &mimes {
                offer.offer(m.clone());
            }
            device.selection(Some(&offer));
        }
    }

    /// Before a key reaches an application: if one of ours copied meanwhile, tell it.
    pub(super) fn refresh_selection(&mut self) {
        let Some((path, ..)) = self.clip_path() else { return };
        let now = std::fs::metadata(path).ok().and_then(|m| m.modified().ok());
        if now != self.ext.offered && now != self.ext.bridged.lock().ok().and_then(|b| *b) {
            self.offer_selection();
        }
    }

    /// A client copied: keep it, and put the text where our own applications look.
    fn set_selection(&mut self, source: Option<wl_data_source::WlDataSource>) {
        if let Some((old, _)) = self.ext.selection.take() {
            if Some(&old) != source.as_ref() && old.is_alive() {
                old.cancelled();
            }
        }
        if let Some(source) = source {
            let mimes = source.data::<Mutex<Vec<String>>>().and_then(|m| m.lock().ok().map(|m| m.clone())).unwrap_or_default();
            if let (Some(mime), Some((path, uid, gid))) = (TEXT.iter().find(|t| mimes.iter().any(|m| m == *t)), self.clip_path()) {
                if let Ok((read, write)) = pipe() {
                    source.send(mime.to_string(), write.as_fd());
                    drop(write);
                    let bridged = self.ext.bridged.clone();
                    // The clipboard history gets the text too, unless it is a password or
                    // the login screen or the lock is up.
                    let history = (!self.greeting() && !super::cliphist::secret(&mimes)).then(|| self.ext.clips.inbox());
                    std::thread::spawn(move || {
                        let text = read_all(read);
                        if let (Some(inbox), Ok(t)) = (history, std::str::from_utf8(&text)) {
                            if let Ok(mut inbox) = inbox.lock() {
                                inbox.push(t.to_string());
                            }
                        }
                        // Held while writing, so that the history does not take this write
                        // for one of the desktop's own applications copying.
                        if let Ok(mut b) = bridged.lock() {
                            if !text.is_empty() && std::fs::write(&path, &text).is_ok() {
                                let _ = std::os::unix::fs::chown(&path, Some(uid), Some(gid));
                                *b = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
                            }
                        }
                    });
                }
            }
            self.ext.selection = Some((source, SystemTime::now()));
        }
        self.offer_selection();
    }
}

fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: pipe2 fills two descriptors that we then own.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    use std::os::fd::FromRawFd;
    // SAFETY: just created above.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// What a client writes into a pipe, within a few seconds and a size limit.
fn read_all(fd: OwnedFd) -> Vec<u8> {
    let mut out = Vec::new();
    let end = Instant::now() + Duration::from_secs(5);
    let mut file = std::fs::File::from(fd);
    let mut buf = [0u8; 16384];
    while Instant::now() < end && out.len() < LIMIT {
        let mut p = libc::pollfd { fd: file.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        if unsafe { libc::poll(&mut p, 1, 500) } <= 0 {
            continue;
        }
        match file.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
        }
    }
    out
}

/// Copy a picture onto the canvas inside `clip`; with alpha, blended (premultiplied).
pub(super) fn blit(c: &mut Canvas, x: i32, y: i32, px: &[u32], w: i32, h: i32, alpha: bool, clip: (i32, i32, i32, i32)) {
    let (x0, x1) = (x.max(clip.0).max(0), (x + w).min(clip.0 + clip.2).min(c.w));
    let (y0, y1) = (y.max(clip.1).max(0), (y + h).min(clip.1 + clip.3).min(c.h));
    if x1 <= x0 || px.len() < (w * h) as usize {
        return;
    }
    for row in y0..y1 {
        let from = ((row - y) * w + (x0 - x)) as usize;
        let to = (row * c.w + x0) as usize;
        let n = (x1 - x0) as usize;
        let src = &px[from..from + n];
        let dst = &mut c.px[to..to + n];
        if !alpha {
            dst.copy_from_slice(src);
            continue;
        }
        for (d, &s) in dst.iter_mut().zip(src) {
            let a = s >> 24;
            if a == 255 {
                *d = s & 0xffffff;
            } else if a != 0 || s & 0xffffff != 0 {
                // Premultiplied: the colour already carries its alpha.
                let keep = 255 - a;
                *d = [16u32, 8, 0].iter().fold(0, |out, sh| {
                    let v = ((s >> sh) & 255) + ((*d >> sh) & 255) * keep / 255;
                    out | (v.min(255) << sh)
                });
            }
        }
    }
}

/// Our own drawing of the named cursors; false for the ones that are just the arrow.
pub(super) fn draw_shape(c: &mut Canvas, x: i32, y: i32, shape: wp_cursor_shape_device_v1::Shape) -> bool {
    use wp_cursor_shape_device_v1::Shape as S;
    let (b, w) = (0x000000, 0xffffff);
    let line = |c: &mut Canvas, x0: i32, y0: i32, x1: i32, y1: i32| {
        let n = (x1 - x0).abs().max((y1 - y0).abs()).max(1);
        for k in 0..=n {
            let (px, py) = (x0 + (x1 - x0) * k / n, y0 + (y1 - y0) * k / n);
            c.fill(px - 1, py - 1, 3, 3, b);
        }
        for k in 0..=n {
            let (px, py) = (x0 + (x1 - x0) * k / n, y0 + (y1 - y0) * k / n);
            c.fill(px, py, 1, 1, w);
        }
    };
    match shape {
        S::Text | S::VerticalText => {
            c.fill(x - 1, y - 9, 3, 19, b);
            c.fill(x - 4, y - 10, 9, 3, b);
            c.fill(x - 4, y + 8, 9, 3, b);
            c.fill(x, y - 8, 1, 17, w);
            c.fill(x - 3, y - 9, 7, 1, w);
            c.fill(x - 3, y + 9, 7, 1, w);
        }
        S::EwResize | S::EResize | S::WResize | S::ColResize => {
            line(c, x - 9, y, x + 9, y);
            line(c, x - 9, y, x - 5, y - 4);
            line(c, x - 9, y, x - 5, y + 4);
            line(c, x + 9, y, x + 5, y - 4);
            line(c, x + 9, y, x + 5, y + 4);
        }
        S::NsResize | S::NResize | S::SResize | S::RowResize => {
            line(c, x, y - 9, x, y + 9);
            line(c, x, y - 9, x - 4, y - 5);
            line(c, x, y - 9, x + 4, y - 5);
            line(c, x, y + 9, x - 4, y + 5);
            line(c, x, y + 9, x + 4, y + 5);
        }
        S::NwseResize | S::NwResize | S::SeResize => {
            line(c, x - 7, y - 7, x + 7, y + 7);
            line(c, x - 7, y - 7, x - 7, y - 2);
            line(c, x - 7, y - 7, x - 2, y - 7);
            line(c, x + 7, y + 7, x + 7, y + 2);
            line(c, x + 7, y + 7, x + 2, y + 7);
        }
        S::NeswResize | S::NeResize | S::SwResize => {
            line(c, x + 7, y - 7, x - 7, y + 7);
            line(c, x + 7, y - 7, x + 7, y - 2);
            line(c, x + 7, y - 7, x + 2, y - 7);
            line(c, x - 7, y + 7, x - 7, y + 2);
            line(c, x - 7, y + 7, x - 2, y + 7);
        }
        S::Move | S::AllScroll | S::Grab | S::Grabbing => {
            line(c, x - 9, y, x + 9, y);
            line(c, x, y - 9, x, y + 9);
        }
        S::Crosshair | S::Cell => {
            line(c, x - 8, y, x + 8, y);
            line(c, x, y - 8, x, y + 8);
        }
        S::Wait | S::Progress => {
            c.circle(x + 8, y + 8, 8, b);
            c.circle(x + 8, y + 8, 6, w);
            line(c, x + 8, y + 8, x + 8, y + 3);
            line(c, x + 8, y + 8, x + 11, y + 8);
            return shape == S::Wait;
        }
        S::NotAllowed | S::NoDrop => {
            c.circle(x + 8, y + 8, 8, 0xd25454);
            c.circle(x + 8, y + 8, 5, w);
            line(c, x + 4, y + 4, x + 12, y + 12);
        }
        S::Pointer => {
            // A hand: a finger and a palm.
            c.fill(x - 2, y - 1, 6, 9, b);
            c.fill(x - 1, y, 4, 8, w);
            c.fill(x - 6, y + 6, 15, 11, b);
            c.fill(x - 5, y + 7, 13, 9, w);
        }
        _ => return false,
    }
    true
}

/// Where a popup goes, from its positioner, in its parent's window geometry coordinates,
/// kept on the screen: flipped to the other side or slid along.
fn place(p: &Positioner, parent_on_screen: (i32, i32), screen: (i32, i32)) -> (i32, i32) {
    let (ax, ay, aw, ah) = p.anchor_rect;
    let (w, h) = p.size;
    let point = |anchor: u32| -> (i32, i32) {
        use xdg_positioner::Anchor as A;
        let a = A::try_from(anchor).unwrap_or(A::None);
        let x = match a {
            A::Left | A::TopLeft | A::BottomLeft => ax,
            A::Right | A::TopRight | A::BottomRight => ax + aw,
            _ => ax + aw / 2,
        };
        let y = match a {
            A::Top | A::TopLeft | A::TopRight => ay,
            A::Bottom | A::BottomLeft | A::BottomRight => ay + ah,
            _ => ay + ah / 2,
        };
        (x, y)
    };
    let corner = |gravity: u32, (x, y): (i32, i32)| -> (i32, i32) {
        use xdg_positioner::Gravity as G;
        let g = G::try_from(gravity).unwrap_or(G::None);
        let x = match g {
            G::Left | G::TopLeft | G::BottomLeft => x - w,
            G::Right | G::TopRight | G::BottomRight => x,
            _ => x - w / 2,
        };
        let y = match g {
            G::Top | G::TopLeft | G::TopRight => y - h,
            G::Bottom | G::BottomLeft | G::BottomRight => y,
            _ => y - h / 2,
        };
        (x, y)
    };
    let flip = |v: u32, horizontal: bool| -> u32 {
        // Anchor and gravity share their numbers: 1 top, 2 bottom, 3 left, 4 right, 5..8 corners.
        let swap: &[(u32, u32)] = if horizontal { &[(3, 4), (5, 7), (6, 8)] } else { &[(1, 2), (5, 6), (7, 8)] };
        swap.iter().find_map(|&(a, b)| if v == a { Some(b) } else if v == b { Some(a) } else { None }).unwrap_or(v)
    };
    let at = |anchor: u32, gravity: u32, flipx: bool, flipy: bool| {
        let (mut a, mut g) = (anchor, gravity);
        if flipx {
            (a, g) = (flip(a, true), flip(g, true));
        }
        if flipy {
            (a, g) = (flip(a, false), flip(g, false));
        }
        let (x, y) = corner(g, point(a));
        let (ox, oy) = (if flipx { -p.offset.0 } else { p.offset.0 }, if flipy { -p.offset.1 } else { p.offset.1 });
        (x + ox, y + oy)
    };
    let (mut x, mut y) = at(p.anchor, p.gravity, false, false);
    let (sx, sy) = parent_on_screen;
    let out_x = |x: i32| sx + x < 0 || sx + x + w > screen.0;
    let out_y = |y: i32| sy + y < 0 || sy + y + h > screen.1;
    // Adjustments: slide x 1, slide y 2, flip x 4, flip y 8.
    if out_x(x) && p.adjust & 4 != 0 {
        let f = at(p.anchor, p.gravity, true, false).0;
        if !out_x(f) {
            x = f;
        }
    }
    if out_y(y) && p.adjust & 8 != 0 {
        let f = at(p.anchor, p.gravity, false, true).1;
        if !out_y(f) {
            y = f;
        }
    }
    if out_x(x) {
        x = x.clamp(-sx, (screen.0 - w - sx).max(-sx));
    }
    if out_y(y) {
        y = y.clamp(-sy, (screen.1 - h - sy).max(-sy));
    }
    (x, y)
}

impl State {
    pub(super) fn get_popup(&mut self, xdg: &xdg_surface::XdgSurface, surface: &wl_surface::WlSurface, id: New<xdg_popup::XdgPopup>, parent: Option<xdg_surface::XdgSurface>, positioner: &xdg_positioner::XdgPositioner, init: &mut DataInit<'_, Self>) {
        let popup = init.init(id, ());
        let parent = parent.and_then(|p| p.data::<wl_surface::WlSurface>().cloned());
        let Some(parent) = parent else {
            popup.popup_done();
            return;
        };
        let pos = positioner.data::<Mutex<Positioner>>().and_then(|p| p.lock().ok().map(|p| *p)).unwrap_or_default();
        let (x, y) = self.position(&parent, &pos);
        popup.configure(x, y, pos.size.0, pos.size.1);
        xdg.configure(self.serial());
        self.ext.popups.push(Popup { popup, surface: surface.clone(), parent, x, y, grab: false });
        self.dirty = true;
    }

    fn position(&self, parent: &wl_surface::WlSurface, pos: &Positioner) -> (i32, i32) {
        let origin = self.surface_origin(parent).unwrap_or((0, 0));
        let (gx, gy) = Self::geometry(parent).map_or((0, 0), |g| (g.0, g.1));
        place(pos, (origin.0 + gx, origin.1 + gy), self.screen)
    }

    pub(super) fn window_geometry(&mut self, surface: &wl_surface::WlSurface, g: (i32, i32, i32, i32)) {
        if let Some(d) = surface.data::<SurfaceData>() {
            if let Ok(mut old) = d.geometry.lock() {
                *old = (g.2 > 0 && g.3 > 0).then_some(g);
            }
        }
        self.dirty = true;
    }

    /// A client-side title bar asked to move or resize its window.
    /// `resize`: by which edges (xdg_toplevel's bits), or none for a move.
    pub(super) fn client_move(&mut self, toplevel: &xdg_toplevel::XdgToplevel, resize: Option<u8>) {
        let Some(i) = self.windows.iter().position(|w| &w.toplevel == toplevel) else { return };
        let (x, y) = self.pointer;
        let s = self.windows[i].surface.clone();
        self.held = false;
        if let Some(edges) = resize {
            let (w, h) = Self::visible_size(&s);
            let w0 = &self.windows[i];
            // No edge given: the bottom right corner, as before.
            let edges = if edges == 0 { super::touch::RIGHT | super::touch::BOTTOM } else { edges };
            self.resize = Some(super::Resize { surface: s, edges, from: (x, y), start: (w0.x, w0.y, w, h), asked: (w, h) });
        } else {
            let w = &self.windows[i];
            self.drag = Some((s, x - w.x, y - w.y));
        }
    }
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
global!(wl_subcompositor::WlSubcompositor);
global!(wl_data_device_manager::WlDataDeviceManager);
global!(zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
global!(wp_cursor_shape_manager_v1::WpCursorShapeManagerV1);

pub fn globals(dh: &DisplayHandle) {
    dh.create_global::<State, wl_subcompositor::WlSubcompositor, _>(1, ());
    dh.create_global::<State, wl_data_device_manager::WlDataDeviceManager, _>(3, ());
    dh.create_global::<State, zxdg_decoration_manager_v1::ZxdgDecorationManagerV1, _>(1, ());
    dh.create_global::<State, wp_cursor_shape_manager_v1::WpCursorShapeManagerV1, _>(1, ());
    super::primary::global(dh);
}

impl Dispatch<wl_subcompositor::WlSubcompositor, ()> for State {
    fn request(state: &mut Self, _: &Client, _: &wl_subcompositor::WlSubcompositor, request: wl_subcompositor::Request, _: &(), _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        if let wl_subcompositor::Request::GetSubsurface { id, surface, parent } = request {
            let sub = init.init(id, ());
            state.ext.subs.push(Sub { sub, surface, parent, x: 0, y: 0 });
        }
    }
}

impl Dispatch<wl_subsurface::WlSubsurface, ()> for State {
    fn request(state: &mut Self, _: &Client, sub: &wl_subsurface::WlSubsurface, request: wl_subsurface::Request, _: &(), _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        let Some(i) = state.ext.subs.iter().position(|s| &s.sub == sub) else { return };
        match request {
            wl_subsurface::Request::SetPosition { x, y } => (state.ext.subs[i].x, state.ext.subs[i].y) = (x, y),
            wl_subsurface::Request::PlaceAbove { sibling } | wl_subsurface::Request::PlaceBelow { sibling } => {
                // Only the order among siblings matters to the drawing.
                let s = state.ext.subs.remove(i);
                let at = state.ext.subs.iter().position(|o| o.surface == sibling).map_or(0, |k| k + 1);
                state.ext.subs.insert(at.min(state.ext.subs.len()), s);
            }
            _ => {}
        }
        state.dirty = true;
    }

    fn destroyed(state: &mut Self, _: ClientId, sub: &wl_subsurface::WlSubsurface, _: &()) {
        state.ext.subs.retain(|s| &s.sub != sub);
        state.dirty = true;
    }
}

impl Dispatch<xdg_positioner::XdgPositioner, Mutex<Positioner>> for State {
    fn request(_: &mut Self, _: &Client, _: &xdg_positioner::XdgPositioner, request: xdg_positioner::Request, data: &Mutex<Positioner>, _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        let Ok(mut p) = data.lock() else { return };
        fn raw<T>(v: WEnum<T>, f: impl Fn(T) -> u32) -> u32 {
            match v {
                WEnum::Value(v) => f(v),
                WEnum::Unknown(v) => v,
            }
        }
        match request {
            xdg_positioner::Request::SetSize { width, height } => p.size = (width, height),
            xdg_positioner::Request::SetAnchorRect { x, y, width, height } => p.anchor_rect = (x, y, width, height),
            xdg_positioner::Request::SetAnchor { anchor } => p.anchor = raw(anchor, |a| a as u32),
            xdg_positioner::Request::SetGravity { gravity } => p.gravity = raw(gravity, |g| g as u32),
            xdg_positioner::Request::SetOffset { x, y } => p.offset = (x, y),
            xdg_positioner::Request::SetConstraintAdjustment { constraint_adjustment } => p.adjust = raw(constraint_adjustment, |c| c.bits()),
            _ => {}
        }
    }
}

impl Dispatch<xdg_popup::XdgPopup, ()> for State {
    fn request(state: &mut Self, _: &Client, popup: &xdg_popup::XdgPopup, request: xdg_popup::Request, _: &(), _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        let Some(i) = state.ext.popups.iter().position(|p| &p.popup == popup) else { return };
        match request {
            xdg_popup::Request::Grab { .. } => state.ext.popups[i].grab = true,
            xdg_popup::Request::Reposition { positioner, token } => {
                let pos = positioner.data::<Mutex<Positioner>>().and_then(|p| p.lock().ok().map(|p| *p)).unwrap_or_default();
                let parent = state.ext.popups[i].parent.clone();
                let (x, y) = state.position(&parent, &pos);
                (state.ext.popups[i].x, state.ext.popups[i].y) = (x, y);
                popup.repositioned(token);
                popup.configure(x, y, pos.size.0, pos.size.1);
                let surface = state.ext.popups[i].surface.clone();
                if let Some(xdg) = state.ext_xdg(&surface) {
                    let serial = state.serial();
                    xdg.configure(serial);
                }
            }
            _ => {}
        }
        state.dirty = true;
    }

    fn destroyed(state: &mut Self, _: ClientId, popup: &xdg_popup::XdgPopup, _: &()) {
        state.ext.popups.retain(|p| &p.popup != popup);
        if state.inside.as_ref().is_some_and(|s| !s.is_alive()) {
            state.inside = None;
        }
        state.dirty = true;
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn request(state: &mut Self, _: &Client, pointer: &wl_pointer::WlPointer, request: wl_pointer::Request, _: &(), _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        if let wl_pointer::Request::SetCursor { surface, hotspot_x, hotspot_y, .. } = request {
            // Only the application the pointer is over chooses how it looks.
            if !state.inside.as_ref().is_some_and(|s| s.id().same_client_as(&pointer.id())) {
                return;
            }
            state.ext.cursor = Some(match surface {
                Some(s) => Cursor::Surface(s, hotspot_x, hotspot_y),
                None => Cursor::Hidden,
            });
            state.dirty = true;
        }
    }
}

impl Dispatch<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1, ()> for State {
    fn request(_: &mut Self, _: &Client, _: &wp_cursor_shape_manager_v1::WpCursorShapeManagerV1, request: wp_cursor_shape_manager_v1::Request, _: &(), _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        match request {
            wp_cursor_shape_manager_v1::Request::GetPointer { cursor_shape_device, .. } => {
                init.init(cursor_shape_device, ());
            }
            wp_cursor_shape_manager_v1::Request::GetTabletToolV2 { cursor_shape_device, .. } => {
                init.init(cursor_shape_device, ());
            }
            _ => {}
        }
    }
}

impl Dispatch<wp_cursor_shape_device_v1::WpCursorShapeDeviceV1, ()> for State {
    fn request(state: &mut Self, _: &Client, device: &wp_cursor_shape_device_v1::WpCursorShapeDeviceV1, request: wp_cursor_shape_device_v1::Request, _: &(), _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        if let wp_cursor_shape_device_v1::Request::SetShape { shape: WEnum::Value(shape), .. } = request {
            if state.inside.as_ref().is_some_and(|s| s.id().same_client_as(&device.id())) {
                state.ext.cursor = Some(Cursor::Shape(shape));
                state.dirty = true;
            }
        }
    }
}

impl Dispatch<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1, ()> for State {
    fn request(state: &mut Self, _: &Client, _: &zxdg_decoration_manager_v1::ZxdgDecorationManagerV1, request: zxdg_decoration_manager_v1::Request, _: &(), _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        if let zxdg_decoration_manager_v1::Request::GetToplevelDecoration { id, toplevel } = request {
            let d = init.init(id, toplevel.clone());
            // The desktop draws every window's title bar.
            d.configure(zxdg_toplevel_decoration_v1::Mode::ServerSide);
            if let Some(w) = state.windows.iter().find(|w| w.toplevel == toplevel) {
                let xdg = w.xdg.clone();
                xdg.configure(state.serial());
            }
        }
    }
}

impl Dispatch<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1, xdg_toplevel::XdgToplevel> for State {
    fn request(state: &mut Self, _: &Client, d: &zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1, request: zxdg_toplevel_decoration_v1::Request, toplevel: &xdg_toplevel::XdgToplevel, _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        if matches!(request, zxdg_toplevel_decoration_v1::Request::SetMode { .. } | zxdg_toplevel_decoration_v1::Request::UnsetMode) {
            d.configure(zxdg_toplevel_decoration_v1::Mode::ServerSide);
            if let Some(w) = state.windows.iter().find(|w| &w.toplevel == toplevel) {
                let xdg = w.xdg.clone();
                xdg.configure(state.serial());
            }
        }
    }
}

impl Dispatch<wl_data_device_manager::WlDataDeviceManager, ()> for State {
    fn request(state: &mut Self, _: &Client, _: &wl_data_device_manager::WlDataDeviceManager, request: wl_data_device_manager::Request, _: &(), _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        match request {
            wl_data_device_manager::Request::CreateDataSource { id } => {
                init.init(id, Mutex::new(Vec::<String>::new()));
            }
            wl_data_device_manager::Request::GetDataDevice { id, .. } => {
                let device = init.init(id, ());
                let focused = state.focus.as_ref().is_some_and(|f| f.id().same_client_as(&device.id()));
                state.ext.devices.push(device);
                if focused {
                    state.offer_selection();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, Mutex<Vec<String>>> for State {
    fn request(state: &mut Self, _: &Client, source: &wl_data_source::WlDataSource, request: wl_data_source::Request, mimes: &Mutex<Vec<String>>, _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        match request {
            wl_data_source::Request::Offer { mime_type } => {
                if let Ok(mut m) = mimes.lock() {
                    if m.len() < 64 {
                        m.push(mime_type);
                    }
                }
            }
            wl_data_source::Request::SetActions { dnd_actions } => {
                let bits = match dnd_actions {
                    WEnum::Value(a) => a.bits(),
                    WEnum::Unknown(a) => a,
                };
                state.ext.dnd.set_source_actions(source, bits);
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, source: &wl_data_source::WlDataSource, _: &Mutex<Vec<String>>) {
        state.ext.dnd.forget_source(source);
        if state.ext.selection.as_ref().is_some_and(|(s, _)| s == source) {
            state.ext.selection = None;
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for State {
    fn request(state: &mut Self, _: &Client, _: &wl_data_device::WlDataDevice, request: wl_data_device::Request, _: &(), _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        match request {
            wl_data_device::Request::SetSelection { source, .. } => state.set_selection(source),
            wl_data_device::Request::StartDrag { source, origin, icon, .. } => state.start_drag(source, origin, icon),
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, device: &wl_data_device::WlDataDevice, _: &()) {
        state.ext.devices.retain(|d| d != device);
    }
}

impl Dispatch<wl_data_offer::WlDataOffer, OfferFrom> for State {
    fn request(_: &mut Self, _: &Client, _: &wl_data_offer::WlDataOffer, request: wl_data_offer::Request, from: &OfferFrom, _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        if let wl_data_offer::Request::Receive { mime_type, fd } = request {
            match from {
                OfferFrom::Source(source) if source.is_alive() => source.send(mime_type, fd.as_fd()),
                OfferFrom::Source(_) => {}
                OfferFrom::File(path) => {
                    let path = path.clone();
                    std::thread::spawn(move || {
                        let text = std::fs::read(&path).unwrap_or_default();
                        let mut out = std::fs::File::from(fd);
                        let _ = out.write_all(&text[..text.len().min(LIMIT)]);
                    });
                }
            }
        }
    }
}

impl State {
    fn ext_xdg(&self, surface: &wl_surface::WlSurface) -> Option<xdg_surface::XdgSurface> {
        surface.data::<SurfaceData>().and_then(|d| d.xdg.lock().ok().and_then(|x| x.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_below_its_button() {
        // A 100x50 menu under a button at (10, 20) of size 30x10: anchor bottom left,
        // gravity bottom right.
        let p = Positioner { size: (100, 50), anchor_rect: (10, 20, 30, 10), anchor: 6, gravity: 8, offset: (0, 0), adjust: 0 };
        assert_eq!(place(&p, (0, 0), (1000, 800)), (10, 30));
    }

    #[test]
    fn menu_flips_up_at_the_bottom() {
        let p = Positioner { size: (100, 50), anchor_rect: (10, 760, 30, 10), anchor: 6, gravity: 8, offset: (0, 0), adjust: 8 | 1 | 2 };
        assert_eq!(place(&p, (0, 0), (1000, 800)), (10, 710));
    }

    #[test]
    fn menu_slides_in_from_the_right() {
        let p = Positioner { size: (100, 50), anchor_rect: (950, 20, 30, 10), anchor: 6, gravity: 8, offset: (0, 0), adjust: 1 };
        assert_eq!(place(&p, (0, 0), (1000, 800)), (900, 30));
    }

    #[test]
    fn blending_keeps_opaque_and_mixes_half() {
        let mut px = vec![0x00ff0000u32; 2];
        let mut c = Canvas { px: &mut px, w: 2, h: 1 };
        blit(&mut c, 0, 0, &[0xff00ff00, 0x80000080], 2, 1, true, (0, 0, 2, 1));
        assert_eq!(px[0], 0x0000ff00);
        assert_eq!(px[1] & 0xff, 0x80);
        assert!((px[1] >> 16) & 255 > 0x70);
    }
}
