//! XWayland server spawn & X11 Window Manager (`X11Wm` / `XwmHandler`) integration.

use std::os::unix::io::OwnedFd;
use std::process::Stdio;

use smithay::{
    desktop::Window,
    reexports::{
        calloop::LoopHandle,
        wayland_server::{protocol::wl_surface::WlSurface, DisplayHandle},
    },
    utils::{Logical, Rectangle, SERIAL_COUNTER},
    wayland::{
        selection::{
            data_device::{request_data_device_client_selection, set_data_device_selection},
            primary_selection::{request_primary_client_selection, set_primary_selection},
            SelectionHandler, SelectionSource, SelectionTarget,
        },
        xwayland_keyboard_grab::XWaylandKeyboardGrabHandler,
        xwayland_shell::{XWaylandShellHandler, XWaylandShellState},
    },
    xwayland::{
        xwm::{Reorder, ResizeEdge as X11ResizeEdge, WmWindowProperty, X11Surface, X11Wm, XwmHandler, XwmId},
        XWayland, XWaylandEvent,
    },
};

use crate::data::Data;
use crate::state::{FocusTarget, GrabMode, ResizeEdge, State};
use crate::workspace::{close_window, window_id};

/// True when an `Xwayland` executable exists on `PATH`.
///
/// Spawning a missing binary is not harmless on every kernel: the child's
/// exec-failure handshake (CLOEXEC pipe + waitpid) can panic inside
/// `std::process` (DragOS does), and with `panic = "abort"` that kills the
/// compositor. Skipping the spawn keeps Wayland-only operation working.
fn xwayland_available() -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| dir.join("Xwayland").is_file())
}

pub fn start_xwayland(
    loop_handle: &LoopHandle<'static, Data>,
    dh: &DisplayHandle,
    state: &mut State,
) {
    state.loop_handle = Some(loop_handle.clone());
    if !xwayland_available() {
        println!("[xwayland] Xwayland not installed - skipping X11 support");
        return;
    }
    match XWayland::spawn(
        dh,
        None,
        std::iter::empty::<(String, String)>(),
        true,
        Stdio::null(),
        Stdio::null(),
        |_| {},
    ) {
        Ok((xwayland, client)) => {
            let handle_clone = loop_handle.clone();
            if let Err(e) = loop_handle.insert_source(xwayland, move |event, _, data| match event {
                XWaylandEvent::Ready {
                    x11_socket,
                    display_number,
                } => {
                    println!("[xwayland] ready on DISPLAY=:{display_number}");
                    data.state.x11_display = Some(format!(":{display_number}"));
                    match X11Wm::start_wm::<Data>(handle_clone.clone(), x11_socket, client.clone()) {
                        Ok(wm) => {
                            data.state.xwm = Some(wm);
                        }
                        Err(e) => {
                            eprintln!("[xwayland] X11Wm::start_wm failed: {e}");
                        }
                    }
                }
                XWaylandEvent::Error => {
                    eprintln!("[xwayland] XWayland server exited unexpectedly");
                }
            }) {
                eprintln!("[xwayland] failed to insert XWayland source: {:?}", e.error);
            }
        }
        Err(e) => {
            eprintln!("[xwayland] failed to spawn Xwayland (continuing Wayland-only): {e}");
        }
    }
}

impl XWaylandShellHandler for State {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.xwayland_shell_state
    }

    fn surface_associated(&mut self, _xwm: XwmId, surface: WlSurface, window: X11Surface) {
        if let Some(win) = self.workspaces.find_window_by_x11(&window) {
            self.sync_foreign_toplevel(&win);
            if self.workspaces.get_active_window().as_ref() == Some(&win) && !self.is_locked {
                let serial = SERIAL_COUNTER.next_serial();
                if let Some(keyboard) = self.seat.get_keyboard() {
                    keyboard.set_focus(self, Some(FocusTarget(surface)), serial);
                }
            }
            self.workspaces.refresh_geometry(&mut self.space);
            self.render_requested = true;
        }
    }
}

impl XWaylandKeyboardGrabHandler for State {
    fn keyboard_focus_for_xsurface(&self, surface: &WlSurface) -> Option<Self::KeyboardFocus> {
        Some(FocusTarget(surface.clone()))
    }
}

impl SelectionHandler for State {
    type SelectionUserData = Option<XwmId>;

    fn new_selection(&mut self, ty: SelectionTarget, source: Option<SelectionSource>, _seat: smithay::input::Seat<Self>) {
        if let Some(xwm) = self.xwm.as_mut() {
            let _ = xwm.new_selection(ty, source.map(|s| s.mime_types()));
        }
    }

    fn send_selection(
        &mut self,
        ty: SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
        _seat: smithay::input::Seat<Self>,
        user_data: &Self::SelectionUserData,
    ) {
        if user_data.is_some() {
            if let (Some(xwm), Some(handle)) = (self.xwm.as_mut(), self.loop_handle.clone()) {
                let _ = xwm.send_selection::<Data>(ty, mime_type, fd, handle);
            }
        }
    }
}

impl XwmHandler for State {
    fn xwm_state(&mut self, _xwm: XwmId) -> &mut X11Wm {
        self.xwm.as_mut().expect("X11Wm must be initialized")
    }

    fn new_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    fn new_override_redirect_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    fn map_window_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Err(e) = window.set_mapped(true) {
            eprintln!("[xwayland] set_mapped failed: {e:?}");
            return;
        }
        let win = Window::new_x11_window(window.clone());
        let active_ws = self.workspaces.active();
        self.workspaces
            .insert_window(active_ws, win.clone(), &mut self.space);
        self.register_foreign_toplevel(&win);
        self.activate_window(&win);
        self.clear_title_cache = true;
        self.render_requested = true;

        let wid = window_id(&win);
        self.emit_ipc_event(
            "window",
            "window.opened",
            serde_json::json!({
                "id": wid,
                "title": window.title(),
                "app_id": window.class(),
                "workspace": self.workspaces.workspace_of_window(&win).unwrap_or(active_ws),
            }),
        );
    }

    fn mapped_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
        let loc = window.geometry().loc;
        let win = Window::new_x11_window(window);
        self.space.map_element(win, loc, true);
        self.render_requested = true;
    }

    fn unmapped_window(&mut self, _xwm: XwmId, window: X11Surface) {
        let found = self
            .space
            .elements()
            .find(|w| w.x11_surface() == Some(&window))
            .cloned()
            .or_else(|| self.workspaces.find_window_by_x11(&window));
        if let Some(win) = found {
            self.space.unmap_elem(&win);
            if !window.is_override_redirect() {
                self.unregister_foreign_toplevel(&win);
                self.workspaces.remove_window(&win);
                self.workspaces.refresh_geometry(&mut self.space);
                if !self.is_locked {
                    if let Some(active) = self.workspaces.get_active_window() {
                        self.activate_window(&active);
                    } else {
                        let serial = SERIAL_COUNTER.next_serial();
                        if let Some(keyboard) = self.seat.get_keyboard() {
                            keyboard.set_focus(self, None, serial);
                        }
                    }
                }
            }
            self.clear_title_cache = true;
            self.render_requested = true;
        }
    }

    fn destroyed_window(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(win) = self.workspaces.find_window_by_x11(&window) {
            let wid = window_id(&win);
            self.space.unmap_elem(&win);
            self.unregister_foreign_toplevel(&win);
            self.workspaces.remove_window(&win);
            self.workspaces.refresh_geometry(&mut self.space);
            self.emit_ipc_event(
                "window",
                "window.closed",
                serde_json::json!({ "id": wid }),
            );
            if !self.is_locked {
                if let Some(active) = self.workspaces.get_active_window() {
                    self.activate_window(&active);
                }
            }
            self.clear_title_cache = true;
            self.render_requested = true;
        }
    }

    fn configure_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        x: Option<i32>,
        y: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
        _reorder: Option<Reorder>,
    ) {
        let mut geo = window.geometry();
        if let Some(nx) = x {
            geo.loc.x = nx;
        }
        if let Some(ny) = y {
            geo.loc.y = ny;
        }
        if let Some(nw) = w {
            geo.size.w = nw.max(1) as i32;
        }
        if let Some(nh) = h {
            geo.size.h = nh.max(1) as i32;
        }
        if let Some(win) = self.workspaces.find_window_by_x11(&window) {
            if self.workspaces.is_window_tiled(&win) {
                self.workspaces.refresh_geometry(&mut self.space);
                return;
            }
        }
        let _ = window.configure(geo);
    }

    fn configure_notify(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        geometry: Rectangle<i32, Logical>,
        _above: Option<smithay::xwayland::xwm::X11Window>,
    ) {
        if window.is_override_redirect() {
            let found = self
                .space
                .elements()
                .find(|w| w.x11_surface() == Some(&window))
                .cloned();
            if let Some(win) = found {
                self.space.map_element(win, geometry.loc, false);
                self.render_requested = true;
            }
        }
    }

    fn property_notify(&mut self, _xwm: XwmId, window: X11Surface, property: WmWindowProperty) {
        if matches!(property, WmWindowProperty::Title | WmWindowProperty::Class) {
            if let Some(win) = self.workspaces.find_window_by_x11(&window) {
                self.sync_foreign_toplevel(&win);
                self.clear_title_cache = true;
                self.render_requested = true;
            }
        }
    }

    fn maximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        let _ = window.set_maximized(true);
    }

    fn unmaximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        let _ = window.set_maximized(false);
    }

    fn fullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(win) = self.workspaces.find_window_by_x11(&window) {
            let ws_idx = self.workspaces.active();
            if self.workspaces.set_fullscreen_for_window(ws_idx, win.clone(), &mut self.space) {
                let _ = window.set_fullscreen(true);
                self.activate_window(&win);
                self.sync_foreign_toplevel(&win);
            }
        }
    }

    fn unfullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(win) = self.workspaces.find_window_by_x11(&window) {
            let ws_idx = self.workspaces.active();
            if self.workspaces.exit_fullscreen_for_window(ws_idx, &win, &mut self.space) {
                let _ = window.set_fullscreen(false);
                self.sync_foreign_toplevel(&win);
            }
        }
    }

    fn minimize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(win) = self.workspaces.find_window_by_x11(&window) {
            self.minimize_target_window(&win);
        }
    }

    fn unminimize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(win) = self.workspaces.find_window_by_x11(&window) {
            if let Some(id) = window_id(&win) {
                if let Some(restored) = self.workspaces.unminimize_window_by_id(id, &mut self.space) {
                    self.activate_window(&restored);
                    self.sync_foreign_toplevel(&restored);
                }
            }
        }
    }

    fn resize_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        _button: u32,
        resize_edge: X11ResizeEdge,
    ) {
        let edge = match resize_edge {
            X11ResizeEdge::Top => ResizeEdge::Top,
            X11ResizeEdge::Bottom => ResizeEdge::Bottom,
            X11ResizeEdge::Left => ResizeEdge::Left,
            X11ResizeEdge::Right => ResizeEdge::Right,
            X11ResizeEdge::TopLeft => ResizeEdge::TopLeft,
            X11ResizeEdge::TopRight => ResizeEdge::TopRight,
            X11ResizeEdge::BottomLeft => ResizeEdge::BottomLeft,
            X11ResizeEdge::BottomRight => ResizeEdge::BottomRight,
        };
        if let Some(win) = self.workspaces.find_window_by_x11(&window) {
            self.activate_window(&win);
            let was_tiled = self.workspaces.is_window_tiled(&win);
            if let Some(loc) = self.space.element_location(&win) {
                let size = win.geometry().size;
                self.grab_mode = Some(GrabMode::EdgeResize {
                    window: win,
                    edge,
                    initial_window_location: loc,
                    initial_window_size: size,
                    initial_pointer_location: self.pointer_location,
                    was_tiled,
                });
            }
        }
    }

    fn move_request(&mut self, _xwm: XwmId, window: X11Surface, _button: u32) {
        if let Some(win) = self.workspaces.find_window_by_x11(&window) {
            self.activate_window(&win);
            let was_tiled = self.workspaces.is_window_tiled(&win);
            if let Some(loc) = self.space.element_location(&win) {
                self.grab_mode = Some(GrabMode::Move {
                    window: win,
                    initial_window_location: loc,
                    initial_pointer_location: self.pointer_location,
                    was_tiled,
                });
            }
        }
    }

    fn allow_selection_access(&mut self, _xwm: XwmId, _selection: SelectionTarget) -> bool {
        true
    }

    fn send_selection(
        &mut self,
        _xwm: XwmId,
        selection: SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
    ) {
        match selection {
            SelectionTarget::Clipboard => {
                let _ = request_data_device_client_selection(&self.seat, mime_type, fd);
            }
            SelectionTarget::Primary => {
                let _ = request_primary_client_selection(&self.seat, mime_type, fd);
            }
        }
    }

    fn new_selection(&mut self, xwm: XwmId, selection: SelectionTarget, mime_types: Vec<String>) {
        match selection {
            SelectionTarget::Clipboard => {
                set_data_device_selection(&self.display_handle, &self.seat, mime_types, Some(xwm));
            }
            SelectionTarget::Primary => {
                set_primary_selection(&self.display_handle, &self.seat, mime_types, Some(xwm));
            }
        }
    }

    fn cleared_selection(&mut self, _xwm: XwmId, selection: SelectionTarget) {
        match selection {
            SelectionTarget::Clipboard => {
                set_data_device_selection(&self.display_handle, &self.seat, Vec::new(), None);
            }
            SelectionTarget::Primary => {
                set_primary_selection(&self.display_handle, &self.seat, Vec::new(), None);
            }
        }
    }
}

pub fn close_any_window(win: &Window) {
    close_window(win);
}
