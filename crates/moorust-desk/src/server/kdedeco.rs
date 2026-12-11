//! KDE's server-side decoration protocol. GTK 3 applications (Remmina and others) do not
//! know xdg-decoration; they look for this one, and draw no title bar of their own when the
//! desktop says it will draw it. The desktop always does.

use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New};

use super::State;

mod generated {
    #![allow(clippy::all, non_camel_case_types, unused_imports, dead_code)]
    use wayland_server;
    use wayland_server::protocol::*;
    pub mod __interfaces {
        use wayland_server::protocol::__interfaces::*;
        use wayland_server::backend as wayland_backend;
        wayland_scanner::generate_interfaces!("protocols/server-decoration.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_server_code!("protocols/server-decoration.xml");
}
use generated::{org_kde_kwin_server_decoration as decoration, org_kde_kwin_server_decoration_manager as manager};

/// "Server" in the protocol's `mode` enum.
pub const SERVER: u32 = 2;

pub fn global(dh: &DisplayHandle) {
    dh.create_global::<State, manager::OrgKdeKwinServerDecorationManager, _>(1, ());
}

impl GlobalDispatch<manager::OrgKdeKwinServerDecorationManager, ()> for State {
    fn bind(_: &mut Self, _: &DisplayHandle, _: &Client, new: New<manager::OrgKdeKwinServerDecorationManager>, _: &(), init: &mut DataInit<'_, Self>) {
        init.init(new, ()).default_mode(SERVER);
    }
}

impl Dispatch<manager::OrgKdeKwinServerDecorationManager, ()> for State {
    fn request(_: &mut Self, _: &Client, _: &manager::OrgKdeKwinServerDecorationManager, request: manager::Request, _: &(), _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        let manager::Request::Create { id, .. } = request;
        init.init(id, ()).mode(SERVER);
    }
}

impl Dispatch<decoration::OrgKdeKwinServerDecoration, ()> for State {
    fn request(_: &mut Self, _: &Client, d: &decoration::OrgKdeKwinServerDecoration, request: decoration::Request, _: &(), _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        // Whatever it asks for, the desktop draws the title bar.
        if let decoration::Request::RequestMode { .. } = request {
            d.mode(SERVER);
        }
    }
}
