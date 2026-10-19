use std::rc::Rc;

use smithay::{
    backend::allocator::dmabuf::Dmabuf,
    backend::renderer::utils::on_commit_buffer_handler,
    delegate_compositor, delegate_data_device, delegate_dmabuf, delegate_layer_shell, delegate_output,
    delegate_seat, delegate_shm, delegate_xdg_shell,
    desktop::{layer_map_for_output, LayerSurface, Space, Window, WindowSurfaceType},
    input::{
        SeatHandler, SeatState,
        pointer::{CursorIcon, CursorImageStatus},
    },
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::{Resource, protocol::{wl_buffer, wl_output::WlOutput, wl_seat, wl_surface::WlSurface}},
    },
    utils::{Clock, Logical, Monotonic, Point, Serial, SERIAL_COUNTER, Size},
    wayland::{
        buffer::BufferHandler,
        compositor::{CompositorHandler, CompositorState, with_states},
        dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier},
        output::{OutputHandler, OutputManagerState},
        selection::{
            SelectionHandler,
            data_device::{
                ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
            },
        },
        shell::{
            wlr_layer::{
                Layer, LayerSurface as WlrLayerSurface, WlrLayerShellHandler,
                WlrLayerShellState,
            },
            xdg::{
                PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
                XdgToplevelSurfaceData,
            },
        },
        shm::{ShmHandler, ShmState},
    },
};

use crate::{config::Config, data::ClientData, workspace::Workspaces};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ResizeEdge {
    Top,
    Bottom,
    Left,
    Right,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

#[derive(Debug, Clone)]
pub enum GrabMode {
    Move {
        window: Window,
        initial_window_location: Point<i32, Logical>,
        initial_pointer_location: Point<f64, Logical>,
    },
    Resize {
        window: Window,
        initial_window_size: Size<i32, Logical>,
        initial_pointer_location: Point<f64, Logical>,
    },
    EdgeResize {
        window: Window,
        edge: ResizeEdge,
        initial_window_location: Point<i32, Logical>,
        initial_window_size: Size<i32, Logical>,
        initial_pointer_location: Point<f64, Logical>,
    },
}

pub struct State {
    pub clock: Clock<Monotonic>,
    pub compositor_state: CompositorState,
    pub data_device_state: DataDeviceState,
    pub dmabuf_state: DmabufState,
    pub seat_state: SeatState<Self>,
    pub seat: smithay::input::Seat<Self>,
    pub shm_state: ShmState,
    pub space: Space<Window>,
    #[allow(dead_code)]
    pub output_manager_state: OutputManagerState,
    pub xdg_shell_state: XdgShellState,
    pub layer_shell_state: WlrLayerShellState,
    pub cursor_status: CursorImageStatus,
    pub pointer_location: Point<f64, Logical>,
    pub workspaces: Workspaces,
    pub grab_mode: Option<GrabMode>,
    pub config: Rc<Config>,
    // Set on every client commit; the kms loop consumes it to render.
    // Without this, render-on-demand only sees pointer/window changes and
    // video frames display at the 500ms heartbeat (2fps).
    pub render_requested: bool,
}

impl State {
    pub fn new(dh: &smithay::reexports::wayland_server::DisplayHandle, config: Rc<Config>) -> anyhow::Result<(Self, smithay::input::Seat<Self>)> {
        let clock = Clock::new();
        let compositor_state = CompositorState::new::<Self>(dh);
        let dmabuf_state = DmabufState::new();
        let shm_state = ShmState::new::<Self>(dh, vec![]);
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(dh);
        let xdg_shell_state = XdgShellState::new::<Self>(dh);
        let layer_shell_state = WlrLayerShellState::new::<Self>(dh);
        let mut seat_state = SeatState::<Self>::new();
        let space = Space::<Window>::default();
        let data_device_state = DataDeviceState::new::<Self>(dh);

        let mut seat = seat_state.new_wl_seat(dh, "seat0");
        seat.add_keyboard(Default::default(), 500, 500)?;
        seat.add_pointer();

        let workspaces = Workspaces::new(config.clone());

        let state = Self {
            clock,
            compositor_state,
            data_device_state,
            dmabuf_state,
            seat_state,
            seat: seat.clone(),
            shm_state,
            space,
            output_manager_state,
            xdg_shell_state,
            layer_shell_state,
            cursor_status: CursorImageStatus::Named(CursorIcon::Default),
            pointer_location: (0.0, 0.0).into(),
            workspaces,
            grab_mode: None,
            config,
            render_requested: false,
        };

        Ok((state, seat))
    }

    pub fn activate_window(&mut self, window: &Window) {
        self.space.raise_element(window, true);
        let active_surface = window.toplevel().map(|t| t.wl_surface().clone());
        let serial = SERIAL_COUNTER.next_serial();
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.set_focus(self, active_surface.clone(), serial);
        }
        self.space.elements().for_each(|w| {
            let is_active = active_surface
                .as_ref()
                .map(|s| w.toplevel().map(|t| t.wl_surface() == s).unwrap_or(false))
                .unwrap_or(false);
            w.set_activated(is_active);
            if let Some(toplevel) = w.toplevel() {
                toplevel.send_configure();
            }
        });
    }

    pub fn send_frames(&self, time: u32) {
        for surface in self.xdg_shell_state.toplevel_surfaces() {
            smithay::wayland::compositor::with_surface_tree_downward(
                surface.wl_surface(),
                (),
                |_, _, &()| smithay::wayland::compositor::TraversalAction::DoChildren(()),
                |_surf, states, &()| {
                    for callback in states
                        .cached_state
                        .get::<smithay::wayland::compositor::SurfaceAttributes>()
                        .current()
                        .frame_callbacks
                        .drain(..)
                    {
                        callback.done(time);
                    }
                },
                |_, _, &()| true,
            );
        }

        for popup in self.xdg_shell_state.popup_surfaces() {
            smithay::wayland::compositor::with_surface_tree_downward(
                popup.wl_surface(),
                (),
                |_, _, &()| smithay::wayland::compositor::TraversalAction::DoChildren(()),
                |_surf, states, &()| {
                    for callback in states
                        .cached_state
                        .get::<smithay::wayland::compositor::SurfaceAttributes>()
                        .current()
                        .frame_callbacks
                        .drain(..)
                    {
                        callback.done(time);
                    }
                },
                |_, _, &()| true,
            );
        }

        if let Some(output) = self.space.outputs().next() {
            let map = layer_map_for_output(output);
            for layer in map.layers() {
                smithay::wayland::compositor::with_surface_tree_downward(
                    layer.wl_surface(),
                    (),
                    |_, _, &()| smithay::wayland::compositor::TraversalAction::DoChildren(()),
                    |_surf, states, &()| {
                        for callback in states
                            .cached_state
                            .get::<smithay::wayland::compositor::SurfaceAttributes>()
                            .current()
                            .frame_callbacks
                            .drain(..)
                        {
                            callback.done(time);
                        }
                    },
                    |_, _, &()| true,
                );
            }
        }
    }
}

// Implement required handlers for State.
// We call the delegate_* macro to automatically implement
// required traits from wayland_server

impl BufferHandler for State {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}

impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(
        &self,
        client: &'a smithay::reexports::wayland_server::Client,
    ) -> &'a smithay::wayland::compositor::CompositorClientState {
        &client.get_data::<ClientData>().unwrap().compositor_state
    }

    fn commit(
        &mut self,
        surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    ) {
        // Any client commit is new content: ask the render loop for a frame.
        self.render_requested = true;
        on_commit_buffer_handler::<Self>(surface);

        let window_opt = self
            .space
            .elements()
            .find(|w| w.toplevel().map(|t| t.wl_surface() == surface).unwrap_or(false))
            .cloned();

        if let Some(window) = window_opt {
            let old_geo = window.geometry();
            // Refresh the window state.
            window.on_commit();

            let initial_configure_sent = with_states(surface, |states| {
                states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .map(|d| d.lock().unwrap().initial_configure_sent)
                    .unwrap_or(true)
            });

            if !initial_configure_sent {
                // Configure window size/attributes.
                if let Some(toplevel) = window.toplevel() {
                    toplevel.send_configure();
                }
            }

            if old_geo.size.w == 0 || old_geo.size.h == 0 {
                self.workspaces.refresh_geometry(&mut self.space);
                println!("[state-commit] window geometry updated from 0x0, refreshed workspace geometry!");
                self.activate_window(&window.clone());
            }
        } else {
            // ponytail: no per-commit log (subsurface/cursor commits flood serial).
        }

        // If a layer surface committed, arrange layer_map, check keyboard focus, and refresh tiling geometry
        let layer_output = self.space.outputs().find(|o| {
            let map = layer_map_for_output(o);
            map.layer_for_surface(surface, WindowSurfaceType::ALL).is_some()
        }).cloned();

        if let Some(output) = layer_output {
            let mut map = layer_map_for_output(&output);
            map.arrange();

            let focus_layer = map
                .layers()
                .find(|l| l.wl_surface() == surface && l.can_receive_keyboard_focus())
                .cloned();

            drop(map);

            if let Some(layer) = focus_layer {
                let serial = SERIAL_COUNTER.next_serial();
                if let Some(keyboard) = self.seat.get_keyboard() {
                    keyboard.set_focus(self, Some(layer.wl_surface().clone()), serial);
                }
            }

            self.workspaces.refresh_geometry(&mut self.space);
        }
    }
}
delegate_compositor!(State);

impl ClientDndGrabHandler for State {}
impl ServerDndGrabHandler for State {}

impl SelectionHandler for State {
    type SelectionUserData = ();
}

impl DataDeviceHandler for State {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}
delegate_data_device!(State);

impl OutputHandler for State {}

impl SeatHandler for State {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    fn cursor_image(
        &mut self,
        _: &smithay::input::Seat<Self>,
        image: smithay::input::pointer::CursorImageStatus,
    ) {
        self.cursor_status = image;
    }

    fn focus_changed(&mut self, _: &smithay::input::Seat<Self>, _: Option<&WlSurface>) {}
}
delegate_seat!(State);

impl ShmHandler for State {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}
delegate_shm!(State);

impl XdgShellHandler for State {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        let window = Window::new_wayland_window(surface);
        // ponytail: lifecycle trace (one line per window, proves clients map)
        println!("[window] new geo={:?}", window.geometry());

        // Add the window to the workspace (handles floating for dialogs or tiling for regular windows)
        self.workspaces
            .insert_window(self.workspaces.active(), window.clone(), &mut self.space);

        self.activate_window(&window);
    }

    fn toplevel_destroyed(&mut self, _: ToplevelSurface) {
        // ponytail: lifecycle trace
        println!("[window] destroyed");
        self.workspaces.refresh_geometry(&mut self.space);

        if let Some(w) = self.workspaces.get_active_window() {
            self.activate_window(&w);
        } else {
            let serial = SERIAL_COUNTER.next_serial();
            if let Some(keyboard) = self.seat.get_keyboard() {
                keyboard.set_focus(self, Option::<WlSurface>::None, serial);
            }
        }

        if self.workspaces.is_workspace_empty(self.workspaces.active())
            && self.cursor_status != CursorImageStatus::Named(CursorIcon::Default)
        {
            self.cursor_status = CursorImageStatus::Named(CursorIcon::Default);
        }
    }

    fn new_popup(&mut self, _: PopupSurface, _: PositionerState) {}

    fn move_request(&mut self, surface: ToplevelSurface, _: wl_seat::WlSeat, _: Serial) {
        // ponytail: CSD titlebar drag — client hit its own titlebar, enter Move grab.
        println!("[window] move_request");
        if let Some(window) = self.workspaces.find_window_by_surface(&surface) {
            self.activate_window(&window);
            if let Some(loc) = self.space.element_location(&window) {
                self.grab_mode = Some(GrabMode::Move {
                    window,
                    initial_window_location: loc,
                    initial_pointer_location: self.pointer_location,
                });
            }
        }
    }
    fn reposition_request(&mut self, _: PopupSurface, _: PositionerState, _: u32) {}

    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        _: wl_seat::WlSeat,
        _: Serial,
        edges: xdg_toplevel::ResizeEdge,
    ) {
        // ponytail: CSD edge drag — map protocol edge onto the EdgeResize grab.
        let edge = match edges {
            xdg_toplevel::ResizeEdge::Top => ResizeEdge::Top,
            xdg_toplevel::ResizeEdge::Bottom => ResizeEdge::Bottom,
            xdg_toplevel::ResizeEdge::Left => ResizeEdge::Left,
            xdg_toplevel::ResizeEdge::Right => ResizeEdge::Right,
            xdg_toplevel::ResizeEdge::TopLeft => ResizeEdge::TopLeft,
            xdg_toplevel::ResizeEdge::TopRight => ResizeEdge::TopRight,
            xdg_toplevel::ResizeEdge::BottomLeft => ResizeEdge::BottomLeft,
            xdg_toplevel::ResizeEdge::BottomRight => ResizeEdge::BottomRight,
            _ => return,
        };
        println!("[window] resize_request edge={:?}", edge);
        if let Some(window) = self.workspaces.find_window_by_surface(&surface) {
            self.activate_window(&window);
            if let Some(loc) = self.space.element_location(&window) {
                let size = window.geometry().size;
                self.grab_mode = Some(GrabMode::EdgeResize {
                    window,
                    edge,
                    initial_window_location: loc,
                    initial_window_size: size,
                    initial_pointer_location: self.pointer_location,
                });
            }
        }
    }

    fn grab(&mut self, _surface: PopupSurface, _seat: wl_seat::WlSeat, _serial: Serial) {}

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        println!("[window] maximize_request");
        if let Some(window) = self.workspaces.find_window_by_surface(&surface) {
            self.workspaces.maximize_window(&window, &mut self.space);
            self.activate_window(&window);
        }
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        println!("[window] unmaximize_request");
        if let Some(window) = self.workspaces.find_window_by_surface(&surface) {
            self.workspaces.unmaximize_window(&window, &mut self.space);
        }
    }

    fn minimize_request(&mut self, surface: ToplevelSurface) {
        println!("[window] minimize_request");
        if let Some(window) = self.workspaces.find_window_by_surface(&surface) {
            self.workspaces.minimize_window(&window, &mut self.space);
            if let Some(w) = self.workspaces.get_active_window() {
                self.activate_window(&w);
            }
        }
    }
}
delegate_xdg_shell!(State);

delegate_output!(State);

impl DmabufHandler for State {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        _dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        let _ = notifier.successful::<State>();
    }
}
delegate_dmabuf!(State);

impl WlrLayerShellHandler for State {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layer_shell_state
    }

    fn new_layer_surface(
        &mut self,
        surface: WlrLayerSurface,
        output: Option<WlOutput>,
        _layer: Layer,
        namespace: String,
    ) {
        let output = output
            .as_ref()
            .and_then(smithay::output::Output::from_resource)
            .or_else(|| self.space.outputs().next().cloned());

        if let Some(output) = output {
            let mut map = layer_map_for_output(&output);
            let layer_surface = LayerSurface::new(surface.clone(), namespace);
            let _ = map.map_layer(&layer_surface);
        }
        surface.send_configure();
    }

    fn layer_destroyed(&mut self, surface: WlrLayerSurface) {
        if let Some(output) = self.space.outputs().next() {
            let mut map = layer_map_for_output(output);
            let layer = map
                .layers()
                .find(|l| l.wl_surface() == surface.wl_surface())
                .cloned();
            if let Some(layer) = layer {
                map.unmap_layer(&layer);
            }
        }

        // Restore focus to active window if keyboard was focused on this layer surface
        let serial = SERIAL_COUNTER.next_serial();
        if let Some(keyboard) = self.seat.get_keyboard() {
            if keyboard.current_focus().as_ref() == Some(surface.wl_surface()) {
                if let Some(w) = self.workspaces.get_active_window() {
                    self.activate_window(&w);
                } else {
                    keyboard.set_focus(self, None, serial);
                }
            }
        }

        self.workspaces.refresh_geometry(&mut self.space);
    }
}
delegate_layer_shell!(State);
