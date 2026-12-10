//! The primary selection (selected text, pasted with the middle button), between
//! outside applications. Kept apart from the clipboard, as on other desktops.

use std::os::fd::AsFd;
use std::sync::Mutex;

use wayland_protocols::wp::primary_selection::zv1::server::{
    zwp_primary_selection_device_manager_v1 as manager, zwp_primary_selection_device_v1 as device,
    zwp_primary_selection_offer_v1 as offer, zwp_primary_selection_source_v1 as source,
};
use wayland_server::backend::ClientId;
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource};

use super::State;

#[derive(Default)]
pub struct Primary {
    devices: Vec<device::ZwpPrimarySelectionDeviceV1>,
    selection: Option<source::ZwpPrimarySelectionSourceV1>,
}

pub fn global(dh: &DisplayHandle) {
    dh.create_global::<State, manager::ZwpPrimarySelectionDeviceManagerV1, _>(1, ());
}

impl State {
    /// Tell the focused application what the primary selection is.
    pub(super) fn offer_primary(&mut self) {
        let Some(focus) = self.focus.clone().filter(|f| f.is_alive()) else { return };
        let p = &mut self.ext.primary;
        p.selection = p.selection.take().filter(|s| s.is_alive());
        for d in p.devices.iter().filter(|d| d.is_alive() && d.id().same_client_as(&focus.id())) {
            let Some(src) = &p.selection else {
                d.selection(None);
                continue;
            };
            let (Some(client), Some(dh)) = (d.client(), d.handle().upgrade().map(DisplayHandle::from)) else { continue };
            let Ok(o) = client.create_resource::<offer::ZwpPrimarySelectionOfferV1, source::ZwpPrimarySelectionSourceV1, State>(&dh, d.version(), src.clone()) else { continue };
            d.data_offer(&o);
            for m in src.data::<Mutex<Vec<String>>>().and_then(|m| m.lock().ok().map(|m| m.clone())).unwrap_or_default() {
                o.offer(m);
            }
            d.selection(Some(&o));
        }
    }
}

impl GlobalDispatch<manager::ZwpPrimarySelectionDeviceManagerV1, ()> for State {
    fn bind(_: &mut Self, _: &DisplayHandle, _: &Client, new: New<manager::ZwpPrimarySelectionDeviceManagerV1>, _: &(), init: &mut DataInit<'_, Self>) {
        init.init(new, ());
    }
}

impl Dispatch<manager::ZwpPrimarySelectionDeviceManagerV1, ()> for State {
    fn request(state: &mut Self, _: &Client, _: &manager::ZwpPrimarySelectionDeviceManagerV1, request: manager::Request, _: &(), _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        match request {
            manager::Request::CreateSource { id } => {
                init.init(id, Mutex::new(Vec::<String>::new()));
            }
            manager::Request::GetDevice { id, .. } => {
                let d = init.init(id, ());
                state.ext.primary.devices.push(d);
                state.offer_primary();
            }
            _ => {}
        }
    }
}

impl Dispatch<source::ZwpPrimarySelectionSourceV1, Mutex<Vec<String>>> for State {
    fn request(_: &mut Self, _: &Client, _: &source::ZwpPrimarySelectionSourceV1, request: source::Request, mimes: &Mutex<Vec<String>>, _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        if let source::Request::Offer { mime_type } = request {
            if let Ok(mut m) = mimes.lock() {
                if m.len() < 64 {
                    m.push(mime_type);
                }
            }
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, s: &source::ZwpPrimarySelectionSourceV1, _: &Mutex<Vec<String>>) {
        if state.ext.primary.selection.as_ref() == Some(s) {
            state.ext.primary.selection = None;
        }
    }
}

impl Dispatch<device::ZwpPrimarySelectionDeviceV1, ()> for State {
    fn request(state: &mut Self, _: &Client, _: &device::ZwpPrimarySelectionDeviceV1, request: device::Request, _: &(), _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        if let device::Request::SetSelection { source, .. } = request {
            if let Some(old) = state.ext.primary.selection.take() {
                if Some(&old) != source.as_ref() && old.is_alive() {
                    old.cancelled();
                }
            }
            state.ext.primary.selection = source;
            state.offer_primary();
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, d: &device::ZwpPrimarySelectionDeviceV1, _: &()) {
        state.ext.primary.devices.retain(|x| x != d);
    }
}

impl Dispatch<offer::ZwpPrimarySelectionOfferV1, source::ZwpPrimarySelectionSourceV1> for State {
    fn request(_: &mut Self, _: &Client, _: &offer::ZwpPrimarySelectionOfferV1, request: offer::Request, from: &source::ZwpPrimarySelectionSourceV1, _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        if let offer::Request::Receive { mime_type, fd } = request {
            if from.is_alive() {
                from.send(mime_type, fd.as_fd());
            }
        }
    }
}
