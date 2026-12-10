//! Drag and drop between windows (wl_data_device). While a button is held on its window an
//! application starts a drag with a data source listing what it offers. From then on the
//! pointer belongs to the drag: the window under it is told what is offered (enter, motion,
//! leave), says which type it would take and which actions (copy, move) it can do, and on
//! release it gets `drop` and reads the data straight from the source through a pipe.
//! Shift asks for a move and Ctrl for a copy, as in Nemo.

use std::os::fd::AsFd;
use std::sync::Mutex;

use wayland_server::backend::ClientId;
use wayland_server::protocol::wl_data_device_manager::DndAction;
use wayland_server::protocol::{wl_data_offer, wl_data_source, wl_surface};
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, Resource, WEnum};

use super::{frame, State, SurfaceData, PANEL_H};
use crate::canvas::Canvas;
use crate::ui;

pub const COPY: u32 = 1;
pub const MOVE: u32 = 2;
pub const ASK: u32 = 4;

/// A drag in progress.
pub struct Drag {
    /// None: a drag inside one application, whose data does not pass through the desktop.
    source: Option<wl_data_source::WlDataSource>,
    origin: wl_surface::WlSurface,
    icon: Option<wl_surface::WlSurface>,
    /// The surface that was told `enter`, and the offer it was given.
    target: Option<wl_surface::WlSurface>,
    offer: Option<wl_data_offer::WlDataOffer>,
}

#[derive(Default)]
pub struct Dnd {
    drag: Option<Drag>,
    /// What each data source allows; sources say so before the drag starts.
    actions: Vec<(wl_data_source::WlDataSource, u32)>,
}

impl Dnd {
    pub fn set_source_actions(&mut self, source: &wl_data_source::WlDataSource, actions: u32) {
        self.actions.retain(|(s, _)| s.is_alive() && s != source);
        self.actions.push((source.clone(), actions & 7));
    }

    pub fn forget_source(&mut self, source: &wl_data_source::WlDataSource) {
        self.actions.retain(|(s, _)| s.is_alive() && s != source);
    }

    /// What a source allows: older sources (before version 3) know only copying, and a
    /// source that never said is taken as copying too rather than refusing every drop.
    fn source_actions(&self, source: &wl_data_source::WlDataSource) -> u32 {
        if source.version() < 3 {
            return COPY;
        }
        match self.actions.iter().find(|(s, _)| s == source) {
            Some(&(_, a)) if a != 0 => a,
            _ => COPY,
        }
    }
}

/// What the desktop keeps about an offer made to a drop target.
pub struct DragOffer {
    source: Option<wl_data_source::WlDataSource>,
    state: Mutex<OfferState>,
}

#[derive(Default)]
struct OfferState {
    /// The type the target said it would take.
    accepted: Option<String>,
    /// The actions the target can do, and the one it likes best.
    actions: u32,
    preferred: u32,
    /// The action chosen and last told to both sides.
    action: u32,
    dropped: bool,
    finished: bool,
}

/// The action of a drop: one both sides can do; Shift asks for a move and Ctrl for a copy,
/// else the target's preference, else copy before move before ask.
pub fn choose_action(source: u32, target: u32, preferred: u32, mods: u32) -> u32 {
    let both = source & target & 7;
    if mods & 1 != 0 && both & MOVE != 0 {
        return MOVE;
    }
    if mods & 4 != 0 && both & COPY != 0 {
        return COPY;
    }
    if preferred.count_ones() == 1 && both & preferred != 0 {
        return preferred;
    }
    [COPY, MOVE, ASK].into_iter().find(|a| both & a != 0).unwrap_or(0)
}

fn bits(v: WEnum<DndAction>) -> u32 {
    match v {
        WEnum::Value(a) => a.bits(),
        WEnum::Unknown(a) => a,
    }
}

impl State {
    pub(super) fn dragging(&self) -> bool {
        self.ext.dnd.drag.is_some()
    }

    /// An application asks to start a drag from `origin`. Only while a button is held on
    /// that application's window: a program cannot take the pointer on its own.
    pub(super) fn start_drag(&mut self, source: Option<wl_data_source::WlDataSource>, origin: wl_surface::WlSurface, icon: Option<wl_surface::WlSurface>) {
        let allowed = self.held && !self.dragging() && !self.greeting() && self.inside.as_ref().is_some_and(|s| s.id().same_client_as(&origin.id()));
        if !allowed {
            if let Some(s) = source {
                s.cancelled();
            }
            return;
        }
        // The pointer leaves the window it was pressed in; it comes back after the drop.
        self.held = false;
        let serial = self.serial();
        if let Some(old) = self.inside.take().filter(|s| s.is_alive()) {
            for p in self.pointers.iter().filter(|p| p.id().same_client_as(&old.id())) {
                p.leave(serial, &old);
                frame(p);
            }
        }
        self.pointer_left();
        self.ext.dnd.drag = Some(Drag { source, origin, icon, target: None, offer: None });
        self.drag_motion();
    }

    /// The pointer moved during a drag: tell the window under it.
    pub(super) fn drag_motion(&mut self) {
        let Some(drag) = self.ext.dnd.drag.as_ref() else { return };
        if self.greeting() || !drag.origin.is_alive() || drag.source.as_ref().is_some_and(|s| !s.is_alive()) {
            return self.end_drag();
        }
        let (x, y) = self.pointer;
        let under = if y >= self.screen.1 - PANEL_H { None } else { self.hit(x, y) };
        // A drag without a source stays inside its own application.
        let internal = drag.source.is_none();
        let origin = drag.origin.clone();
        let under = under.filter(|(s, ..)| !internal || s.id().same_client_as(&origin.id()));
        let target = drag.target.clone().filter(|t| t.is_alive());
        match under {
            Some((s, ox, oy)) if Some(&s) == target.as_ref() => {
                let time = self.time();
                for d in self.ext.devices.iter().filter(|d| d.is_alive() && d.id().same_client_as(&s.id())) {
                    d.motion(time, (x - ox) as f64, (y - oy) as f64);
                }
            }
            Some((s, ox, oy)) => {
                self.drag_leave();
                self.drag_enter(s, (x - ox) as f64, (y - oy) as f64);
            }
            None => self.drag_leave(),
        }
        self.update_action();
        self.dirty = true;
    }

    fn drag_enter(&mut self, surface: wl_surface::WlSurface, sx: f64, sy: f64) {
        let serial = self.serial();
        let ext = &mut self.ext;
        let Some(source) = ext.dnd.drag.as_ref().map(|d| d.source.clone()) else { return };
        let mimes = source.as_ref().and_then(|s| s.data::<Mutex<Vec<String>>>()).and_then(|m| m.lock().ok().map(|m| m.clone())).unwrap_or_default();
        let source_actions = source.as_ref().map_or(0, |s| ext.dnd.source_actions(s));
        let Some(drag) = ext.dnd.drag.as_mut() else { return };
        let mut made = None;
        for device in ext.devices.iter().filter(|d| d.is_alive() && d.id().same_client_as(&surface.id())) {
            let offer = match &drag.source {
                Some(source) => {
                    let (Some(client), Some(dh)) = (device.client(), device.handle().upgrade().map(DisplayHandle::from)) else { continue };
                    let data = DragOffer { source: Some(source.clone()), state: Mutex::default() };
                    let Ok(offer) = client.create_resource::<wl_data_offer::WlDataOffer, DragOffer, State>(&dh, device.version(), data) else { continue };
                    device.data_offer(&offer);
                    for m in &mimes {
                        offer.offer(m.clone());
                    }
                    if offer.version() >= 3 {
                        offer.source_actions(DndAction::from_bits_truncate(source_actions));
                    }
                    Some(offer)
                }
                None => None,
            };
            device.enter(serial, &surface, sx, sy, offer.as_ref());
            made = made.or(offer);
        }
        drag.target = Some(surface);
        drag.offer = made;
    }

    fn drag_leave(&mut self) {
        let ext = &mut self.ext;
        let Some(drag) = ext.dnd.drag.as_mut() else { return };
        if let Some(t) = drag.target.take() {
            for d in ext.devices.iter().filter(|d| d.is_alive() && d.id().same_client_as(&t.id())) {
                d.leave();
            }
        }
        drag.offer = None;
        if let Some(s) = drag.source.as_ref().filter(|s| s.is_alive()) {
            s.target(None);
        }
    }

    /// Choose the action again (the modifiers or the target's wishes may have changed) and
    /// tell both sides when it changes.
    pub(super) fn update_action(&mut self) {
        let Some(drag) = self.ext.dnd.drag.as_ref() else { return };
        let (Some(offer), Some(source)) = (&drag.offer, &drag.source) else { return };
        let Some(data) = offer.data::<DragOffer>() else { return };
        let Ok(mut st) = data.state.lock() else { return };
        let (target, preferred) = if offer.version() >= 3 { (st.actions, st.preferred) } else { (COPY, COPY) };
        let action = choose_action(self.ext.dnd.source_actions(source), target, preferred, self.mods);
        if action != st.action {
            st.action = action;
            if offer.version() >= 3 {
                offer.action(DndAction::from_bits_truncate(action));
            }
            if source.version() >= 3 && source.is_alive() {
                source.action(DndAction::from_bits_truncate(action));
            }
        }
    }

    /// The button was let go: drop if the window under it takes what is offered.
    pub(super) fn drop_drag(&mut self) {
        self.drag_motion();
        let Some(drag) = self.ext.dnd.drag.take() else { return };
        let taken = match (&drag.offer, &drag.source) {
            (Some(o), Some(_)) => o.data::<DragOffer>().and_then(|d| d.state.lock().ok().map(|s| s.accepted.is_some() && (o.version() < 3 || s.action != 0))).unwrap_or(false),
            (None, None) => drag.target.is_some(),
            _ => false,
        };
        if let Some(t) = drag.target.as_ref().filter(|t| t.is_alive()) {
            for d in self.ext.devices.iter().filter(|d| d.is_alive() && d.id().same_client_as(&t.id())) {
                if taken {
                    d.drop();
                } else {
                    d.leave();
                }
            }
        }
        if let Some(source) = drag.source.as_ref().filter(|s| s.is_alive()) {
            if !taken {
                source.cancelled();
            } else if source.version() >= 3 {
                source.dnd_drop_performed();
            }
        }
        if let (true, Some(Ok(mut st))) = (taken, drag.offer.as_ref().and_then(|o| o.data::<DragOffer>()).map(|d| d.state.lock())) {
            st.dropped = true;
        }
        self.dirty = true;
        // The pointer goes back to whatever is under it.
        self.pointer_moved();
    }

    /// Give the drag up (the source went away, the screen was locked).
    pub(super) fn end_drag(&mut self) {
        self.drag_leave();
        if let Some(drag) = self.ext.dnd.drag.take() {
            if let Some(s) = drag.source.filter(|s| s.is_alive()) {
                s.cancelled();
            }
        }
        self.dirty = true;
        self.pointer_moved();
    }

    /// What is being dragged follows the pointer: the application's icon, or a small sheet
    /// with a mark for the action (+ for copy, an arrow for move).
    pub(super) fn draw_drag(&self, c: &mut Canvas) {
        let Some(drag) = &self.ext.dnd.drag else { return };
        let (px, py) = self.pointer;
        if let Some(icon) = drag.icon.as_ref().filter(|i| i.is_alive()) {
            if let Some(data) = icon.data::<SurfaceData>() {
                let alpha = data.alpha.load(std::sync::atomic::Ordering::Relaxed);
                if let Ok(image) = data.image.lock() {
                    if image.0 > 0 {
                        super::proto::blit(c, px, py, &image.2, image.0, image.1, alpha, (0, 0, c.w, c.h));
                        return;
                    }
                }
            }
        }
        let action = drag.offer.as_ref().and_then(|o| o.data::<DragOffer>()).and_then(|d| d.state.lock().ok().map(|s| if s.accepted.is_some() { s.action } else { 0 })).unwrap_or(0);
        let (x, y) = (px + 14, py + 16);
        c.fill(x - 1, y - 1, 20, 24, ui::BORDER);
        c.fill(x, y, 18, 22, 0xeeeeec);
        for line in [6, 10, 14] {
            c.fill(x + 3, y + line, 12, 1, 0x8a919c);
        }
        let (bx, by) = (x + 18, y + 20);
        match action {
            COPY => {
                c.circle(bx, by, 7, ui::ACCENT);
                c.fill(bx - 4, by - 1, 9, 2, 0xffffff);
                c.fill(bx - 1, by - 4, 2, 9, 0xffffff);
            }
            MOVE => {
                c.circle(bx, by, 7, 0x5f93c9);
                c.fill(bx - 4, by - 1, 7, 2, 0xffffff);
                for k in 0..4 {
                    c.fill(bx + 1 - k, by - 1 - k, 2, 2 * k + 2, 0xffffff);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_offer::WlDataOffer, DragOffer> for State {
    fn request(state: &mut Self, _: &Client, offer: &wl_data_offer::WlDataOffer, request: wl_data_offer::Request, data: &DragOffer, _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        let current = state.ext.dnd.drag.as_ref().is_some_and(|d| d.offer.as_ref() == Some(offer));
        let source = data.source.as_ref().filter(|s| s.is_alive());
        match request {
            wl_data_offer::Request::Accept { mime_type, .. } => {
                if let Ok(mut st) = data.state.lock() {
                    st.accepted = mime_type.clone();
                }
                if let (true, Some(s)) = (current, source) {
                    s.target(mime_type);
                }
                state.dirty = true;
            }
            wl_data_offer::Request::Receive { mime_type, fd } => {
                if let Some(s) = source {
                    s.send(mime_type, fd.as_fd());
                }
            }
            wl_data_offer::Request::SetActions { dnd_actions, preferred_action } => {
                if let Ok(mut st) = data.state.lock() {
                    (st.actions, st.preferred) = (bits(dnd_actions) & 7, bits(preferred_action) & 7);
                }
                if current {
                    state.update_action();
                }
            }
            wl_data_offer::Request::Finish => {
                let Ok(mut st) = data.state.lock() else { return };
                if st.dropped && !st.finished {
                    st.finished = true;
                    if let Some(s) = source.filter(|s| s.version() >= 3) {
                        s.dnd_finished();
                    }
                }
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, offer: &wl_data_offer::WlDataOffer, data: &DragOffer) {
        if let Some(d) = state.ext.dnd.drag.as_mut().filter(|d| d.offer.as_ref() == Some(offer)) {
            d.offer = None;
        }
        let Ok(st) = data.state.lock() else { return };
        // Dropped but never finished: an older target cannot say "finished", a newer one
        // that goes away without it gave up.
        if st.dropped && !st.finished {
            if let Some(s) = data.source.as_ref().filter(|s| s.is_alive()) {
                if offer.version() < 3 && s.version() >= 3 {
                    s.dnd_finished();
                } else if offer.version() >= 3 {
                    s.cancelled();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shift_moves_ctrl_copies() {
        let both = COPY | MOVE;
        assert_eq!(choose_action(both, both, COPY, 0), COPY);
        assert_eq!(choose_action(both, both, COPY, 1), MOVE);
        assert_eq!(choose_action(both, both, MOVE, 4), COPY);
        assert_eq!(choose_action(both, both, MOVE, 0), MOVE);
    }

    #[test]
    fn only_what_both_sides_can_do() {
        assert_eq!(choose_action(COPY, COPY | MOVE, MOVE, 1), COPY);
        assert_eq!(choose_action(MOVE, COPY, COPY, 0), 0);
        assert_eq!(choose_action(COPY | MOVE | ASK, ASK, ASK, 0), ASK);
        assert_eq!(choose_action(COPY | MOVE, COPY | MOVE, 0, 0), COPY);
    }
}
