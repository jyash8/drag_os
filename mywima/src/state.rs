use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::cell::Cell;

use smithay::{
    backend::{
        allocator::dmabuf::Dmabuf,
        input::KeyState,
        renderer::gles::GlesRenderer,
        renderer::utils::on_commit_buffer_handler,
    },
    delegate_compositor, delegate_cursor_shape, delegate_data_control, delegate_data_device,
    delegate_dmabuf, delegate_foreign_toplevel_list, delegate_fractional_scale,
    delegate_idle_inhibit, delegate_layer_shell, delegate_output, delegate_pointer_constraints,
    delegate_primary_selection, delegate_relative_pointer, delegate_seat, delegate_session_lock,
    delegate_shm, delegate_single_pixel_buffer, delegate_viewporter, delegate_xdg_activation,
    delegate_xdg_decoration, delegate_xdg_shell, delegate_xwayland_keyboard_grab,
    delegate_xwayland_shell,
    desktop::{
        find_popup_root_surface, layer_map_for_output, LayerSurface, PopupKeyboardGrab, PopupKind,
        PopupManager, PopupPointerGrab, PopupUngrabStrategy, Space, Window, WindowSurfaceType,
    },
    input::{
        keyboard::{KeyboardTarget, KeysymHandle, ModifiersState, XkbConfig},
        pointer::{
            AxisFrame, ButtonEvent, CursorIcon, CursorImageStatus, Focus, GestureHoldBeginEvent,
            GestureHoldEndEvent, GesturePinchBeginEvent, GesturePinchEndEvent,
            GesturePinchUpdateEvent, GestureSwipeBeginEvent, GestureSwipeEndEvent,
            GestureSwipeUpdateEvent, MotionEvent, PointerHandle, PointerTarget, RelativeMotionEvent,
        },
        touch::{
            DownEvent, MotionEvent as TouchMotionEvent, OrientationEvent, ShapeEvent, TouchTarget,
            UpEvent,
        },
        Seat, SeatHandler, SeatState,
    },
    reexports::{
        wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode,
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::{
            protocol::{wl_buffer, wl_output::WlOutput, wl_seat, wl_surface::WlSurface},
            DisplayHandle, Resource,
        },
    },
    utils::{Clock, IsAlive, Logical, Monotonic, Point, Rectangle, Serial, SERIAL_COUNTER, Size},
    wayland::{
        buffer::BufferHandler,
        compositor::{with_states, CompositorHandler, CompositorState},
        cursor_shape::CursorShapeManagerState,
        dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier},
        foreign_toplevel_list::{
            ForeignToplevelHandle, ForeignToplevelListHandler, ForeignToplevelListState,
        },
        fractional_scale::{self, FractionalScaleHandler, FractionalScaleManagerState},
        idle_inhibit::{IdleInhibitHandler, IdleInhibitManagerState},
        output::{OutputHandler, OutputManagerState},
        pointer_constraints::{
            with_pointer_constraint, PointerConstraint, PointerConstraintsHandler,
            PointerConstraintsState,
        },
        relative_pointer::RelativePointerManagerState,
        seat::WaylandFocus,
        selection::{
            data_device::{
                set_data_device_focus, ClientDndGrabHandler, DataDeviceHandler, DataDeviceState,
                ServerDndGrabHandler,
            },
            primary_selection::{
                set_primary_focus, PrimarySelectionHandler, PrimarySelectionState,
            },
            wlr_data_control::{DataControlHandler, DataControlState},
        },
        session_lock::{
            LockSurface, SessionLockHandler, SessionLockManagerState, SessionLocker,
        },
        shell::{
            wlr_layer::{
                Layer, LayerSurface as WlrLayerSurface, LayerSurfaceData, WlrLayerShellHandler,
                WlrLayerShellState,
            },
            xdg::{
                decoration::{XdgDecorationHandler, XdgDecorationState},
                PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
                XdgToplevelSurfaceData,
            },
        },
        shm::{ShmHandler, ShmState},
        single_pixel_buffer::SinglePixelBufferState,
        tablet_manager::TabletSeatHandler,
        viewporter::ViewporterState,
        xdg_activation::{
            XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData,
        },
        xwayland_keyboard_grab::XWaylandKeyboardGrabState,
        xwayland_shell::XWaylandShellState,
    },
    xwayland::X11Wm,
};

// Thread-local pointer to the GlesRenderer, set by the KMS backend after
// creation. Used by dmabuf_imported to eagerly validate DMA-BUF buffers
// before smithay tries to render them (which would otherwise post a fatal
// Wayland protocol error on import failure).
thread_local! {
    static RENDERER_PTR: Cell<Option<*mut GlesRenderer>> = Cell::new(None);
}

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
        was_tiled: bool,
    },
    Resize {
        window: Window,
        initial_window_size: Size<i32, Logical>,
        initial_pointer_location: Point<f64, Logical>,
        was_tiled: bool,
    },
    EdgeResize {
        window: Window,
        edge: ResizeEdge,
        initial_window_location: Point<i32, Logical>,
        initial_window_size: Size<i32, Logical>,
        initial_pointer_location: Point<f64, Logical>,
        was_tiled: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct FocusTarget(pub WlSurface);

impl From<WlSurface> for FocusTarget {
    fn from(s: WlSurface) -> Self {
        Self(s)
    }
}

impl From<PopupKind> for FocusTarget {
    fn from(p: PopupKind) -> Self {
        Self(p.wl_surface().clone())
    }
}

impl IsAlive for FocusTarget {
    fn alive(&self) -> bool {
        self.0.alive()
    }
}

impl WaylandFocus for FocusTarget {
    fn wl_surface(&self) -> Option<std::borrow::Cow<'_, WlSurface>> {
        Some(std::borrow::Cow::Borrowed(&self.0))
    }
}

impl PointerTarget<State> for FocusTarget {
    fn enter(&self, seat: &Seat<State>, data: &mut State, event: &MotionEvent) {
        PointerTarget::enter(&self.0, seat, data, event);
    }
    fn motion(&self, seat: &Seat<State>, data: &mut State, event: &MotionEvent) {
        PointerTarget::motion(&self.0, seat, data, event);
    }
    fn relative_motion(&self, seat: &Seat<State>, data: &mut State, event: &RelativeMotionEvent) {
        PointerTarget::relative_motion(&self.0, seat, data, event);
    }
    fn button(&self, seat: &Seat<State>, data: &mut State, event: &ButtonEvent) {
        PointerTarget::button(&self.0, seat, data, event);
    }
    fn axis(&self, seat: &Seat<State>, data: &mut State, frame: AxisFrame) {
        PointerTarget::axis(&self.0, seat, data, frame);
    }
    fn frame(&self, seat: &Seat<State>, data: &mut State) {
        PointerTarget::frame(&self.0, seat, data);
    }
    fn leave(&self, seat: &Seat<State>, data: &mut State, serial: Serial, time: u32) {
        PointerTarget::leave(&self.0, seat, data, serial, time);
    }
    fn gesture_swipe_begin(&self, seat: &Seat<State>, data: &mut State, event: &GestureSwipeBeginEvent) {
        PointerTarget::gesture_swipe_begin(&self.0, seat, data, event);
    }
    fn gesture_swipe_update(&self, seat: &Seat<State>, data: &mut State, event: &GestureSwipeUpdateEvent) {
        PointerTarget::gesture_swipe_update(&self.0, seat, data, event);
    }
    fn gesture_swipe_end(&self, seat: &Seat<State>, data: &mut State, event: &GestureSwipeEndEvent) {
        PointerTarget::gesture_swipe_end(&self.0, seat, data, event);
    }
    fn gesture_pinch_begin(&self, seat: &Seat<State>, data: &mut State, event: &GesturePinchBeginEvent) {
        PointerTarget::gesture_pinch_begin(&self.0, seat, data, event);
    }
    fn gesture_pinch_update(&self, seat: &Seat<State>, data: &mut State, event: &GesturePinchUpdateEvent) {
        PointerTarget::gesture_pinch_update(&self.0, seat, data, event);
    }
    fn gesture_pinch_end(&self, seat: &Seat<State>, data: &mut State, event: &GesturePinchEndEvent) {
        PointerTarget::gesture_pinch_end(&self.0, seat, data, event);
    }
    fn gesture_hold_begin(&self, seat: &Seat<State>, data: &mut State, event: &GestureHoldBeginEvent) {
        PointerTarget::gesture_hold_begin(&self.0, seat, data, event);
    }
    fn gesture_hold_end(&self, seat: &Seat<State>, data: &mut State, event: &GestureHoldEndEvent) {
        PointerTarget::gesture_hold_end(&self.0, seat, data, event);
    }
}

impl KeyboardTarget<State> for FocusTarget {
    fn enter(&self, seat: &Seat<State>, data: &mut State, keys: Vec<KeysymHandle<'_>>, serial: Serial) {
        KeyboardTarget::enter(&self.0, seat, data, keys, serial);
    }
    fn leave(&self, seat: &Seat<State>, data: &mut State, serial: Serial) {
        KeyboardTarget::leave(&self.0, seat, data, serial);
    }
    fn key(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        key: KeysymHandle<'_>,
        state: KeyState,
        serial: Serial,
        time: u32,
    ) {
        KeyboardTarget::key(&self.0, seat, data, key, state, serial, time);
    }
    fn modifiers(&self, seat: &Seat<State>, data: &mut State, modifiers: ModifiersState, serial: Serial) {
        KeyboardTarget::modifiers(&self.0, seat, data, modifiers, serial);
    }
}

impl TouchTarget<State> for FocusTarget {
    fn down(&self, seat: &Seat<State>, data: &mut State, event: &DownEvent, seq: Serial) {
        TouchTarget::down(&self.0, seat, data, event, seq);
    }
    fn up(&self, seat: &Seat<State>, data: &mut State, event: &UpEvent, seq: Serial) {
        TouchTarget::up(&self.0, seat, data, event, seq);
    }
    fn motion(&self, seat: &Seat<State>, data: &mut State, event: &TouchMotionEvent, seq: Serial) {
        TouchTarget::motion(&self.0, seat, data, event, seq);
    }
    fn frame(&self, seat: &Seat<State>, data: &mut State, seq: Serial) {
        TouchTarget::frame(&self.0, seat, data, seq);
    }
    fn cancel(&self, seat: &Seat<State>, data: &mut State, seq: Serial) {
        TouchTarget::cancel(&self.0, seat, data, seq);
    }
    fn shape(&self, seat: &Seat<State>, data: &mut State, event: &ShapeEvent, seq: Serial) {
        TouchTarget::shape(&self.0, seat, data, event, seq);
    }
    fn orientation(&self, seat: &Seat<State>, data: &mut State, event: &OrientationEvent, seq: Serial) {
        TouchTarget::orientation(&self.0, seat, data, event, seq);
    }
}

pub struct State {
    pub clock: Clock<Monotonic>,
    pub display_handle: DisplayHandle,
    pub csd_windows: HashSet<WlSurface>,
    pub compositor_state: CompositorState,
    pub data_device_state: DataDeviceState,
    pub primary_selection_state: PrimarySelectionState,
    pub data_control_state: DataControlState,
    pub dmabuf_state: DmabufState,
    pub seat_state: SeatState<Self>,
    pub seat: smithay::input::Seat<Self>,
    pub shm_state: ShmState,
    pub xdg_decoration_state: XdgDecorationState,
    pub space: Space<Window>,
    pub popups: PopupManager,
    #[allow(dead_code)]
    pub output_manager_state: OutputManagerState,
    pub xdg_shell_state: XdgShellState,
    pub layer_shell_state: WlrLayerShellState,
    pub single_pixel_buffer_state: SinglePixelBufferState,
    pub cursor_shape_manager_state: CursorShapeManagerState,
    pub foreign_toplevel_list_state: ForeignToplevelListState,
    pub foreign_toplevel_handles: HashMap<u64, ForeignToplevelHandle>,
    pub wlr_foreign_toplevel_state: crate::wlr_toplevel::WlrForeignToplevelManagerState,
    pub wlr_toplevel_handles: HashMap<u64, crate::wlr_toplevel::WlrForeignToplevelHandle>,
    pub screencopy_state: crate::screencopy::ScreencopyManagerState,
    pub pending_screencopies: Vec<crate::screencopy::PendingScreencopy>,
    pub pending_screenshot: Option<String>,
    pub xwayland_shell_state: XWaylandShellState,
    pub xwayland_keyboard_grab_state: XWaylandKeyboardGrabState,
    pub xwm: Option<X11Wm>,
    pub x11_display: Option<String>,
    pub loop_handle: Option<smithay::reexports::calloop::LoopHandle<'static, crate::data::Data>>,
    pub xdg_activation_state: XdgActivationState,
    pub fractional_scale_manager_state: FractionalScaleManagerState,
    pub idle_inhibit_manager_state: IdleInhibitManagerState,
    pub idle_inhibitors: HashSet<WlSurface>,
    pub relative_pointer_manager_state: RelativePointerManagerState,
    pub pointer_constraints_state: PointerConstraintsState,
    pub session_lock_manager_state: SessionLockManagerState,
    pub is_locked: bool,
    pub lock_surfaces: HashMap<WlOutput, LockSurface>,
    pub cursor_status: CursorImageStatus,
    /// The last cursor the focused client asked for (`wl_pointer.set_cursor`
    /// / `wp_cursor_shape_v1`). Kept separately from `cursor_status` so the
    /// compositor's own overrides (resize edges, grabs) never destroy it.
    pub client_cursor: CursorImageStatus,
    /// Server-side cursor override, e.g. a resize-edge icon. `None` means the
    /// client's cursor (or the default) is shown.
    pub cursor_override: Option<CursorImageStatus>,
    pub pointer_location: Point<f64, Logical>,
    pub workspaces: Workspaces,
    pub grab_mode: Option<GrabMode>,
    pub config: Rc<Config>,
    pub viewporter_state: ViewporterState,
    // Set on every client commit; the kms loop consumes it to render.
    // Without this, render-on-demand only sees pointer/window changes and
    // video frames display at the 500ms heartbeat (2fps).
    pub render_requested: bool,
    pub clear_title_cache: bool,
    /// Turns touchpad taps into button clicks (one tap = left, two = right,
    /// three = middle).
    pub touch_taps: crate::touchpad::TouchTaps,
    pub ipc_subscribers: Vec<crate::channel::IpcSubscriber>,
    pub ipc_socket_path: String,
    pub wayland_display: String,
    pub last_known_titles: HashMap<WlSurface, String>,
    pub should_quit: bool,
    pub pending_vt: Option<i32>,
    pub bar: crate::bar::BarState,
}

impl State {
    pub fn new(dh: &smithay::reexports::wayland_server::DisplayHandle, config: Rc<Config>) -> anyhow::Result<(Self, smithay::input::Seat<Self>)> {
        let clock = Clock::new();
        let compositor_state = CompositorState::new::<Self>(dh);
        let dmabuf_state = DmabufState::new();
        let shm_state = ShmState::new::<Self>(dh, vec![]);
        let xdg_decoration_state = XdgDecorationState::new::<Self>(dh);
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(dh);
        let xdg_shell_state = XdgShellState::new::<Self>(dh);
        let layer_shell_state = WlrLayerShellState::new::<Self>(dh);
        let mut seat_state = SeatState::<Self>::new();
        let space = Space::<Window>::default();
        let popups = PopupManager::default();
        let data_device_state = DataDeviceState::new::<Self>(dh);
        let primary_selection_state = PrimarySelectionState::new::<Self>(dh);
        let data_control_state = DataControlState::new::<Self, _>(dh, Some(&primary_selection_state), |_| true);
        let viewporter_state = ViewporterState::new::<Self>(dh);
        let single_pixel_buffer_state = SinglePixelBufferState::new::<Self>(dh);
        let cursor_shape_manager_state = CursorShapeManagerState::new::<Self>(dh);
        let foreign_toplevel_list_state = ForeignToplevelListState::new::<Self>(dh);
        let wlr_foreign_toplevel_state = crate::wlr_toplevel::WlrForeignToplevelManagerState::new::<Self>(dh);
        let screencopy_state = crate::screencopy::ScreencopyManagerState::new::<Self>(dh);
        let xwayland_shell_state = XWaylandShellState::new::<Self>(dh);
        let xwayland_keyboard_grab_state = XWaylandKeyboardGrabState::new::<Self>(dh);
        let xdg_activation_state = XdgActivationState::new::<Self>(dh);
        let fractional_scale_manager_state = FractionalScaleManagerState::new::<Self>(dh);
        let idle_inhibit_manager_state = IdleInhibitManagerState::new::<Self>(dh);
        let relative_pointer_manager_state = RelativePointerManagerState::new::<Self>(dh);
        let pointer_constraints_state = PointerConstraintsState::new::<Self>(dh);
        let session_lock_manager_state = SessionLockManagerState::new::<Self, _>(dh, |_| true);

        let mut seat = seat_state.new_wl_seat(dh, "seat0");
        let xkb_config = XkbConfig {
            rules: &config.keyboard.rules,
            model: &config.keyboard.model,
            layout: &config.keyboard.layout,
            variant: &config.keyboard.variant,
            options: config.keyboard.options.clone(),
        };
        seat.add_keyboard(
            xkb_config,
            config.keyboard.repeat_delay_ms as i32,
            config.keyboard.repeat_rate_ms as i32,
        )?;
        seat.add_pointer();

        let workspaces = Workspaces::new(config.clone());

        let state = Self {
            clock,
            display_handle: dh.clone(),
            csd_windows: std::collections::HashSet::new(),
            compositor_state,
            data_device_state,
            primary_selection_state,
            data_control_state,
            dmabuf_state,
            seat_state,
            seat: seat.clone(),
            shm_state,
            xdg_decoration_state,
            space,
            popups,
            output_manager_state,
            xdg_shell_state,
            layer_shell_state,
            single_pixel_buffer_state,
            cursor_shape_manager_state,
            foreign_toplevel_list_state,
            foreign_toplevel_handles: HashMap::new(),
            wlr_foreign_toplevel_state,
            wlr_toplevel_handles: HashMap::new(),
            screencopy_state,
            pending_screencopies: Vec::new(),
            pending_screenshot: None,
            xwayland_shell_state,
            xwayland_keyboard_grab_state,
            xwm: None,
            x11_display: None,
            loop_handle: None,
            xdg_activation_state,
            fractional_scale_manager_state,
            idle_inhibit_manager_state,
            idle_inhibitors: HashSet::new(),
            relative_pointer_manager_state,
            pointer_constraints_state,
            session_lock_manager_state,
            is_locked: false,
            lock_surfaces: HashMap::new(),
            cursor_status: CursorImageStatus::Named(CursorIcon::Default),
            client_cursor: CursorImageStatus::Named(CursorIcon::Default),
            cursor_override: None,
            pointer_location: (0.0, 0.0).into(),
            workspaces,
            grab_mode: None,
            config,
            viewporter_state,
            render_requested: false,
            clear_title_cache: true,
            touch_taps: crate::touchpad::TouchTaps::default(),
            ipc_subscribers: Vec::new(),
            ipc_socket_path: std::env::var("MYWIMA_SOCKET").unwrap_or_default(),
            wayland_display: String::new(),
            last_known_titles: HashMap::new(),
            should_quit: false,
            pending_vt: None,
            bar: crate::bar::BarState::new(),
        };

        Ok((state, seat))
    }

    /// Recompute the effective cursor from the client's request and any
    /// server-side override. `over_surface` is whether the pointer is over a
    /// client surface; over the bare desktop the default arrow is shown
    /// regardless of whatever cursor the last surface set.
    pub fn refresh_cursor(&mut self, over_surface: bool) {
        self.cursor_status = if let Some(override_status) = &self.cursor_override {
            override_status.clone()
        } else if over_surface {
            self.client_cursor.clone()
        } else {
            CursorImageStatus::Named(CursorIcon::Default)
        };
    }

    /// Install (or clear) a server-side cursor override such as a resize-edge
    /// icon, then refresh the effective cursor.
    pub fn set_cursor_override(
        &mut self,
        override_status: Option<CursorImageStatus>,
        over_surface: bool,
    ) {
        self.cursor_override = override_status;
        self.refresh_cursor(over_surface);
    }

    pub fn activate_window(&mut self, window: &Window) {
        if self.is_locked {
            return;
        }
        self.workspaces.set_active_window(self.workspaces.active(), window.clone());
        self.space.raise_element(window, true);
        let active_surface = crate::workspace::window_wl_surface(window);
        let serial = SERIAL_COUNTER.next_serial();
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.set_focus(self, active_surface.clone().map(FocusTarget), serial);
        }
        if let (Some(xwm), Some(x11)) = (self.xwm.as_mut(), window.x11_surface()) {
            let _ = xwm.raise_window(x11);
        }
        let all_space: Vec<Window> = self.space.elements().cloned().collect();
        for w in &all_space {
            let is_active = w == window;
            w.set_activated(is_active);
            if let Some(toplevel) = w.toplevel() {
                toplevel.send_configure();
            } else if let Some(x11) = w.x11_surface() {
                let _ = x11.set_activated(is_active);
            }
            self.sync_foreign_toplevel(w);
        }
        let win_id = crate::workspace::window_id(window);
        let (title, app_id) = crate::workspace::window_title_and_app_id(window);
        self.emit_ipc_event(
            "window",
            "window.focused",
            serde_json::json!({
                "id": win_id,
                "title": title,
                "app_id": app_id,
            }),
        );
    }

    pub fn window_wlr_states(&self, window: &Window) -> Vec<u32> {
        let mut states = Vec::new();
        if self.workspaces.is_window_maximized(window) {
            states.push(crate::wlr_toplevel::STATE_MAXIMIZED);
        }
        if self.workspaces.is_window_minimized(window) {
            states.push(crate::wlr_toplevel::STATE_MINIMIZED);
        }
        if self.workspaces.get_active_window().as_ref() == Some(window) {
            states.push(crate::wlr_toplevel::STATE_ACTIVATED);
        }
        if self.workspaces.is_window_fullscreen(window) {
            states.push(crate::wlr_toplevel::STATE_FULLSCREEN);
        }
        states
    }

    pub fn register_foreign_toplevel(&mut self, window: &Window) {
        let Some(wid) = crate::workspace::window_id(window) else {
            return;
        };
        let (title, app_id) = crate::workspace::window_title_and_app_id(window);
        let ext_handle = self
            .foreign_toplevel_list_state
            .new_toplevel::<Self>(&title, &app_id);
        self.foreign_toplevel_handles.insert(wid, ext_handle);

        let states = self.window_wlr_states(window);
        let wl_out = self
            .space
            .outputs()
            .next()
            .and_then(|o| o.client_outputs(&self.display_handle.get_client(
                crate::workspace::window_wl_surface(window).map(|s| s.id()).unwrap_or_else(|| smithay::reexports::wayland_server::backend::ObjectId::null())
            ).ok()?).into_iter().next());
        let wlr_handle = self.wlr_foreign_toplevel_state.new_toplevel::<Self>(
            &self.display_handle,
            wid,
            title,
            app_id,
            states,
            wl_out,
        );
        self.wlr_toplevel_handles.insert(wid, wlr_handle);
    }

    pub fn sync_foreign_toplevel(&mut self, window: &Window) {
        let Some(wid) = crate::workspace::window_id(window) else {
            return;
        };
        let (title, app_id) = crate::workspace::window_title_and_app_id(window);
        if let Some(ext) = self.foreign_toplevel_handles.get(&wid) {
            ext.send_title(&title);
            ext.send_app_id(&app_id);
            ext.send_done();
        }
        let states = self.window_wlr_states(window);
        if let Some(wlr) = self.wlr_toplevel_handles.get(&wid) {
            wlr.update(&title, &app_id, &states, None);
        }
    }

    pub fn unregister_foreign_toplevel(&mut self, window: &Window) {
        let Some(wid) = crate::workspace::window_id(window) else {
            return;
        };
        if let Some(ext) = self.foreign_toplevel_handles.remove(&wid) {
            ext.send_closed();
        }
        if let Some(wlr) = self.wlr_toplevel_handles.remove(&wid) {
            wlr.send_closed();
        }
    }

    pub fn emit_ipc_event(&mut self, topic: &str, method: &str, params: serde_json::Value) {
        crate::channel::emit_event(&mut self.ipc_subscribers, topic, method, params);
    }

    /// Re-read `config.toml`, swap it in, reflow geometry, and notify IPC
    /// subscribers. Shared by the `config.reload` RPC and the built-in bar.
    pub fn reload_config(&mut self) {
        let new_cfg = std::rc::Rc::new(crate::config::get_config());
        self.config = new_cfg.clone();
        self.workspaces.reload_config(new_cfg, &mut self.space);
        self.render_requested = true;
        self.emit_ipc_event(
            "config",
            "config.reloaded",
            serde_json::json!({
                "builtin_bar": self.config.builtin_bar,
                "border_gap": self.config.border_gap,
                "border_radius": self.config.border_radius,
                "theme": self.config.theme,
            }),
        );
    }

    pub fn switch_workspace(&mut self, workspace: usize) {
        let ws_idx = workspace.min(8);
        self.workspaces.set_active(ws_idx, &mut self.space);
        if let Some(w) = self.workspaces.get_active_window() {
            self.activate_window(&w);
        } else {
            let serial = SERIAL_COUNTER.next_serial();
            if let Some(keyboard) = self.seat.get_keyboard() {
                keyboard.set_focus(self, Option::<FocusTarget>::None, serial);
            }
            self.emit_ipc_event(
                "window",
                "window.focused",
                serde_json::json!({ "id": serde_json::Value::Null }),
            );
        }
        let mode = self.workspaces.active_layout_mode();
        self.emit_ipc_event(
            "workspace",
            "workspace.changed",
            serde_json::json!({
                "workspace": ws_idx,
                "number": ws_idx + 1,
                "mode": mode,
            }),
        );
    }

    pub fn set_workspace_mode(&mut self, workspace: usize, mode: crate::config::LayoutMode) {
        if self.workspaces.set_layout_mode(workspace, mode, &mut self.space) {
            self.emit_ipc_event(
                "mode",
                "workspace.mode_changed",
                serde_json::json!({
                    "workspace": workspace,
                    "mode": mode,
                }),
            );
        }
    }

    pub fn minimize_target_window(&mut self, window: &Window) {
        let wid = crate::workspace::window_id(window);
        self.workspaces.minimize_window(window, &mut self.space);
        self.emit_ipc_event(
            "window",
            "window.minimized",
            serde_json::json!({ "id": wid, "minimized": true }),
        );
        if let Some(w) = self.workspaces.get_active_window() {
            self.activate_window(&w);
        } else {
            let serial = SERIAL_COUNTER.next_serial();
            if let Some(keyboard) = self.seat.get_keyboard() {
                keyboard.set_focus(self, Option::<FocusTarget>::None, serial);
            }
        }
    }

    pub fn spawn_command(&self, command_str: &str) {
        let mut parts = command_str.split_whitespace();
        let Some(bin) = parts.next() else {
            return;
        };
        if bin == "fuzzel" {
            let is_open = self
                .space
                .outputs()
                .next()
                .map(|output| {
                    let map = layer_map_for_output(output);
                    map.layers()
                        .any(|l| l.namespace() == "fuzzel" || l.namespace() == "launcher")
                })
                .unwrap_or(false);
            if is_open {
                let _ = std::process::Command::new("pkill")
                    .arg("-x")
                    .arg("fuzzel")
                    .status();
                return;
            }
        }
        let mut cmd = std::process::Command::new(bin);
        for arg in parts {
            cmd.arg(arg);
        }
        if bin == "kitty" {
            cmd.arg("--single-instance=false");
            cmd.arg("-o").arg("allow_remote_control=no");
        }
        if !self.wayland_display.is_empty() {
            cmd.env("WAYLAND_DISPLAY", &self.wayland_display);
        }
        if !self.ipc_socket_path.is_empty() {
            cmd.env("MYWIMA_SOCKET", &self.ipc_socket_path);
        }
        if let Some(ref disp) = self.x11_display {
            cmd.env("DISPLAY", disp);
        }
        cmd.env("QT_QPA_PLATFORM", "wayland;xcb");
        cmd.env("QT_WAYLAND_SHELL_INTEGRATION", "xdg-shell");
        cmd.env("GDK_BACKEND", "wayland,x11");
        cmd.env(
            "XDG_RUNTIME_DIR",
            std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/run/user/1000".into()),
        );
        if let Err(err) = Self::spawn_reaped(&mut cmd) {
            eprintln!("Failed to spawn {}: {}", command_str, err);
        }
    }

    /// Spawn `cmd` and reap the child on a detached thread.
    ///
    /// The compositor needs both: no zombies (children are reaped), and no
    /// `SIGCHLD = SIG_IGN` (with auto-reap, a failed exec makes std's spawn
    /// handshake call waitpid() on an already-reaped child and panic --
    /// mywima builds with panic=abort, so that kills the compositor).
    pub fn spawn_reaped(cmd: &mut std::process::Command) -> std::io::Result<()> {
        let mut child = cmd.spawn()?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }

    pub fn surface_global_origin(&self, surface: &WlSurface) -> Point<f64, Logical> {
        for w in self.space.elements() {
            if crate::workspace::window_wl_surface(w).as_ref() == Some(surface) {
                if let Some(loc) = self.space.element_location(w) {
                    return loc.to_f64();
                }
            }
        }
        for output in self.space.outputs() {
            let map = layer_map_for_output(output);
            for layer in map.layers() {
                if layer.wl_surface() == surface {
                    if let Some(geo) = map.layer_geometry(layer) {
                        return geo.loc.to_f64();
                    }
                }
            }
        }
        (0.0, 0.0).into()
    }

    pub fn constrain_pointer_motion(
        &self,
        pointer: &PointerHandle<Self>,
        next_loc: Point<f64, Logical>,
    ) -> (Point<f64, Logical>, bool) {
        let Some(target) = pointer.current_focus() else {
            return (next_loc, false);
        };
        let origin = self.surface_global_origin(&target.0);
        let local_next: Point<i32, Logical> = (
            (next_loc.x - origin.x).round() as i32,
            (next_loc.y - origin.y).round() as i32,
        )
            .into();
        with_pointer_constraint(&target.0, pointer, |constraint| {
            let Some(c) = constraint else {
                return (next_loc, false);
            };
            if !c.is_active() {
                let inside = c
                    .region()
                    .map(|r| r.contains(local_next))
                    .unwrap_or(true);
                if inside {
                    c.activate();
                } else {
                    return (next_loc, false);
                }
            }
            match &*c {
                PointerConstraint::Locked(_) => (self.pointer_location, true),
                PointerConstraint::Confined(confined) => {
                    let bbox = smithay::desktop::utils::bbox_from_surface_tree(&target.0, (0, 0));
                    let mut clamped = next_loc;
                    if bbox.size.w > 0 && bbox.size.h > 0 {
                        let min_x = origin.x + bbox.loc.x as f64;
                        let max_x = origin.x + (bbox.loc.x + bbox.size.w - 1).max(bbox.loc.x) as f64;
                        let min_y = origin.y + bbox.loc.y as f64;
                        let max_y = origin.y + (bbox.loc.y + bbox.size.h - 1).max(bbox.loc.y) as f64;
                        clamped.x = clamped.x.clamp(min_x, max_x);
                        clamped.y = clamped.y.clamp(min_y, max_y);
                    }
                    if let Some(region) = confined.region() {
                        let local_c: Point<i32, Logical> = (
                            (clamped.x - origin.x).round() as i32,
                            (clamped.y - origin.y).round() as i32,
                        )
                            .into();
                        if !region.contains(local_c) {
                            return (self.pointer_location, false);
                        }
                    }
                    (clamped, false)
                }
            }
        })
    }

    pub fn maybe_activate_pointer_constraint(
        &self,
        pointer: &PointerHandle<Self>,
        surface: &WlSurface,
        local_pos: Point<f64, Logical>,
    ) {
        let pt: Point<i32, Logical> = (local_pos.x.round() as i32, local_pos.y.round() as i32).into();
        with_pointer_constraint(surface, pointer, |constraint| {
            if let Some(c) = constraint {
                if !c.is_active() && c.region().map(|r| r.contains(pt)).unwrap_or(true) {
                    c.activate();
                }
            }
        });
    }

    pub fn dispatch_action(&mut self, action: crate::input::Action) {
        use crate::input::Action;
        match action {
            Action::WorkspaceSetActive(ws) => {
                self.switch_workspace(ws);
            }
            Action::WindowSetWorkspace(ws) => {
                self.workspaces.move_window(ws, &mut self.space);
                if let Some(w) = self.workspaces.get_active_window() {
                    self.activate_window(&w);
                } else {
                    let serial = SERIAL_COUNTER.next_serial();
                    if let Some(keyboard) = self.seat.get_keyboard() {
                        keyboard.set_focus(self, Option::<FocusTarget>::None, serial);
                    }
                }
            }
            Action::CloseWindow => {
                self.workspaces.close_active_window();
            }
            Action::ToggleFullscreen => {
                self.workspaces.toggle_fullscreen(&mut self.space);
            }
            Action::ToggleFloat => {
                if let Some(w) = self.workspaces.get_active_window() {
                    self.workspaces.toggle_float(
                        self.workspaces.active(),
                        &w,
                        &mut self.space,
                    );
                    self.render_requested = true;
                }
            }
            Action::RestoreMinimized => {
                if let Some(w) = self.workspaces.restore_last_minimized(&mut self.space) {
                    let wid = crate::workspace::window_id(&w);
                    self.activate_window(&w);
                    self.emit_ipc_event(
                        "window",
                        "window.minimized",
                        serde_json::json!({ "id": wid, "minimized": false }),
                    );
                    self.render_requested = true;
                }
            }
            Action::ToggleLayoutMode => {
                let ws_idx = self.workspaces.active();
                let next = self.workspaces.toggle_layout_mode(&mut self.space);
                self.emit_ipc_event(
                    "mode",
                    "workspace.mode_changed",
                    serde_json::json!({ "workspace": ws_idx, "mode": next }),
                );
                self.render_requested = true;
            }
            Action::SnapWindow(zone) => {
                if let Some(w) = self.workspaces.get_active_window() {
                    if self.workspaces.snap_window(&w, zone, &mut self.space) {
                        self.render_requested = true;
                    }
                }
            }
            Action::UnsnapWindow => {
                if let Some(w) = self.workspaces.get_active_window() {
                    if self.workspaces.unsnap_window(&w, &mut self.space) {
                        self.render_requested = true;
                    }
                }
            }
            Action::ResizeDirection(dir) => {
                self.workspaces.resize_active_split(dir, &mut self.space);
                self.render_requested = true;
            }
            Action::FocusNext => {
                if let Some(w) = self.workspaces.focus_next() {
                    self.activate_window(&w);
                }
            }
            Action::FocusPrev => {
                if let Some(w) = self.workspaces.focus_prev() {
                    self.activate_window(&w);
                }
            }
            Action::FocusDirection(dir) => {
                if let Some(w) = self.workspaces.focus_direction(dir, &self.space) {
                    self.activate_window(&w);
                }
            }
            Action::SwapNext => {
                self.workspaces.swap_next(&mut self.space);
                if let Some(w) = self.workspaces.get_active_window() {
                    self.activate_window(&w);
                }
            }
            Action::SwapPrev => {
                self.workspaces.swap_prev(&mut self.space);
                if let Some(w) = self.workspaces.get_active_window() {
                    self.activate_window(&w);
                }
            }
            Action::SwapDirection(dir) => {
                self.workspaces.swap_direction(dir, &mut self.space);
                if let Some(w) = self.workspaces.get_active_window() {
                    self.activate_window(&w);
                }
            }
            Action::Spawn(command_str) => {
                self.spawn_command(&command_str);
            }
            Action::ChangeVt(vt) => {
                self.pending_vt = Some(vt);
            }
            Action::Quit => {
                self.should_quit = true;
            }
        }
    }

    pub fn unconstrain_popup(&self, popup: &PopupSurface, positioner: PositionerState) {
        let Some(output) = self.space.outputs().next() else {
            popup.with_pending_state(|state| {
                state.geometry = positioner.get_geometry();
            });
            return;
        };
        let Some(output_geo) = self.space.output_geometry(output) else {
            popup.with_pending_state(|state| {
                state.geometry = positioner.get_geometry();
            });
            return;
        };

        let parent_loc = find_popup_root_surface(&PopupKind::Xdg(popup.clone()))
            .ok()
            .and_then(|root| {
                self.space
                    .elements()
                    .find(|w| w.toplevel().map(|t| t.wl_surface() == &root).unwrap_or(false))
                    .and_then(|w| self.space.element_location(w))
                    .or_else(|| {
                        let map = layer_map_for_output(output);
                        map.layers()
                            .find(|l| l.wl_surface() == &root)
                            .and_then(|l| map.layer_geometry(l).map(|g| g.loc))
                    })
            })
            .unwrap_or_default();

        let target = Rectangle::new(
            (output_geo.loc.x - parent_loc.x, output_geo.loc.y - parent_loc.y).into(),
            output_geo.size,
        );
        popup.with_pending_state(|state| {
            state.geometry = positioner.get_unconstrained_geometry(target);
            state.positioner = positioner;
        });
    }

    fn drain_frame_callbacks(surface: &WlSurface, time: u32) {
        smithay::wayland::compositor::with_surface_tree_downward(
            surface,
            (),
            |_, _, &()| smithay::wayland::compositor::TraversalAction::DoChildren(()),
            |_surf, states, &()| {
                for callback in states
                    .cached_state
                    .get::<smithay::wayland::compositor::SurfaceAttributes>()
                    .pending()
                    .frame_callbacks
                    .drain(..)
                {
                    callback.done(time);
                }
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

    pub fn send_frames(&self, time: u32) {
        for surface in self.xdg_shell_state.toplevel_surfaces() {
            Self::drain_frame_callbacks(surface.wl_surface(), time);
        }

        for win in self.space.elements() {
            if let Some(surface) = crate::workspace::window_wl_surface(win) {
                Self::drain_frame_callbacks(&surface, time);
            }
        }

        for popup in self.xdg_shell_state.popup_surfaces() {
            Self::drain_frame_callbacks(popup.wl_surface(), time);
        }

        for output in self.space.outputs() {
            let map = layer_map_for_output(output);
            for layer in map.layers() {
                Self::drain_frame_callbacks(layer.wl_surface(), time);
            }
        }

        for lock_surface in self.lock_surfaces.values() {
            Self::drain_frame_callbacks(lock_surface.wl_surface(), time);
        }
    }

    /// Set the GlesRenderer pointer for eager DMA-BUF validation.
    /// Called by the KMS backend after renderer creation.
    /// Unsafe because the caller must ensure the pointer outlives State.
    pub unsafe fn set_renderer_ptr(renderer: *mut GlesRenderer) {
        RENDERER_PTR.set(Some(renderer));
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
        if let Some(data) = client.get_data::<ClientData>() {
            &data.compositor_state
        } else if let Some(xwl) = client.get_data::<smithay::xwayland::XWaylandClientData>() {
            &xwl.compositor_state
        } else {
            panic!("unknown client data type");
        }
    }

    fn commit(
        &mut self,
        surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    ) {
        // Any client commit is new content: ask the render loop for a frame.
        self.render_requested = true;
        on_commit_buffer_handler::<Self>(surface);
        self.popups.commit(surface);
        self.popups.cleanup();

        if let Some(PopupKind::Xdg(popup)) = self.popups.find_popup(surface) {
            if !popup.is_initial_configure_sent() {
                let _ = popup.send_configure();
            }
        }

        let window_opt = self
            .space
            .elements()
            .find(|w| crate::workspace::window_wl_surface(w).as_ref() == Some(surface))
            .cloned()
            .or_else(|| self.workspaces.find_window_by_wl_surface(surface));

        if let Some(window) = window_opt {
            let old_geo = window.geometry();
            // Refresh the window state.
            window.on_commit();

            let initial_configure_sent = if window.toplevel().is_some() {
                with_states(surface, |states| {
                    states
                        .data_map
                        .get::<XdgToplevelSurfaceData>()
                        .map(|d| d.lock().unwrap().initial_configure_sent)
                        .unwrap_or(true)
                })
            } else {
                true
            };
            let (title, app_id) = crate::workspace::window_title_and_app_id(&window);
            self.sync_foreign_toplevel(&window);

            let title_changed = self
                .last_known_titles
                .get(surface)
                .map(|prev| prev != &title)
                .unwrap_or(!title.is_empty());
            if title_changed {
                self.last_known_titles.insert(surface.clone(), title.clone());
                let wid = crate::workspace::window_id(&window);
                self.emit_ipc_event(
                    "window",
                    "window.title",
                    serde_json::json!({
                        "id": wid,
                        "title": title,
                        "app_id": app_id,
                    }),
                );
            }

            if !initial_configure_sent {
                // Configure window size/attributes.
                if let Some(toplevel) = window.toplevel() {
                    toplevel.send_configure();
                }
            }

            let ws_index = self.workspaces.active();
            let refloated = self
                .workspaces
                .refloat_if_should_float(ws_index, &window, &mut self.space);

            if old_geo.size.w == 0 || old_geo.size.h == 0 {
                if !refloated {
                    self.workspaces.refresh_geometry(&mut self.space);
                }
                // The window's size was unknown when it was placed (the client
                // commits an empty surface before it attaches its buffer), so
                // a floating window is re-centred now that the real size is
                // known — otherwise it hangs off the right/bottom edge.
                self.workspaces
                    .recenter_floating(ws_index, &window, &mut self.space);
                self.activate_window(&window.clone());
                self.render_requested = true;
            }

            if refloated {
                self.render_requested = true;
            }
        }

        // If a layer surface committed, arrange layer_map, send initial configure if needed,
        // check keyboard focus, and refresh tiling geometry.
        let layer_output = self.space.outputs().find(|o| {
            let map = layer_map_for_output(o);
            map.layer_for_surface(surface, WindowSurfaceType::ALL).is_some()
        }).cloned();

        if let Some(output) = layer_output {
            let mut map = layer_map_for_output(&output);
            map.arrange();

            let committed_layer = map
                .layers()
                .find(|l| l.wl_surface() == surface)
                .cloned();
            let focus_layer = map
                .layers()
                .find(|l| l.wl_surface() == surface && l.can_receive_keyboard_focus())
                .cloned();

            drop(map);

            if let Some(layer) = committed_layer {
                let initial_configure_sent = with_states(surface, |states| {
                    states
                        .data_map
                        .get::<LayerSurfaceData>()
                        .map(|d| d.lock().unwrap().initial_configure_sent)
                        .unwrap_or(true)
                });
                if !initial_configure_sent {
                    layer.layer_surface().send_configure();
                }
            }

            if !self.is_locked {
                if let Some(layer) = focus_layer {
                    let serial = SERIAL_COUNTER.next_serial();
                    if let Some(keyboard) = self.seat.get_keyboard() {
                        keyboard.set_focus(self, Some(FocusTarget(layer.wl_surface().clone())), serial);
                    }
                }
            }

            self.workspaces.refresh_geometry(&mut self.space);
        }
    }
}
delegate_compositor!(State);

impl ClientDndGrabHandler for State {}
impl ServerDndGrabHandler for State {}

impl DataDeviceHandler for State {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}
delegate_data_device!(State);

impl PrimarySelectionHandler for State {
    fn primary_selection_state(&self) -> &PrimarySelectionState {
        &self.primary_selection_state
    }
}
delegate_primary_selection!(State);

impl DataControlHandler for State {
    fn data_control_state(&self) -> &DataControlState {
        &self.data_control_state
    }
}
delegate_data_control!(State);

impl OutputHandler for State {}

impl TabletSeatHandler for State {}

impl SeatHandler for State {
    type KeyboardFocus = FocusTarget;
    type PointerFocus = FocusTarget;
    type TouchFocus = FocusTarget;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    fn cursor_image(
        &mut self,
        _: &smithay::input::Seat<Self>,
        image: smithay::input::pointer::CursorImageStatus,
    ) {
        // Remember what the client wants. Smithay also calls this with
        // `default_named()` when the pointer leaves a surface, which is the
        // correct reset for the client cursor.
        self.client_cursor = image;
        // A server-side override (resize edge / grab) wins until it is
        // cleared; otherwise the client's cursor takes effect immediately.
        if self.cursor_override.is_none() {
            self.cursor_status = self.client_cursor.clone();
        }
    }

    fn focus_changed(&mut self, seat: &smithay::input::Seat<Self>, focused: Option<&FocusTarget>) {
        let dh = &self.display_handle;
        let client = focused.and_then(|f| dh.get_client(f.0.id()).ok());
        set_data_device_focus(dh, seat, client.clone());
        set_primary_focus(dh, seat, client);
    }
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
        // Send initial configure so the client knows its surface size before
        // committing a buffer. Without this, clients (e.g. Firefox) exit
        // immediately because they never receive an xdg_toplevel.configure
        // event and have no valid surface geometry to render into.
        surface.send_configure();

        let window = Window::new_wayland_window(surface);
        // ponytail: lifecycle trace (one line per window, proves clients map)
        println!("[window] new geo={:?}", window.geometry());

        // Add the window to the workspace (handles floating for dialogs or tiling for regular windows)
        self.workspaces
            .insert_window(self.workspaces.active(), window.clone(), &mut self.space);

        self.register_foreign_toplevel(&window);
        self.activate_window(&window);
        self.clear_title_cache = true;
        self.render_requested = true;

        let wid = crate::workspace::window_id(&window);
        let (title, app_id) = crate::workspace::window_title_and_app_id(&window);
        self.emit_ipc_event(
            "window",
            "window.opened",
            serde_json::json!({
                "id": wid,
                "title": title,
                "app_id": app_id,
                "workspace": self.workspaces.workspace_of_window(&window).unwrap_or_else(|| self.workspaces.active()),
            }),
        );
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        // ponytail: lifecycle trace
        println!("[window] destroyed");
        let wl_surface = surface.wl_surface();
        let closed_win = self.workspaces.find_window_by_surface(&surface);
        let closed_id = closed_win.as_ref().and_then(crate::workspace::window_id);
        self.last_known_titles.remove(wl_surface);
        self.csd_windows.remove(wl_surface);
        self.workspaces.csd_windows.remove(wl_surface);
        if let Some(ref w) = closed_win {
            self.unregister_foreign_toplevel(w);
        }
        // The client destroyed this toplevel. The `wl_surface` can outlive
        // the `xdg_toplevel`, so the window is still "alive" here and the
        // dead-window sweep would keep it in the workspace — with the
        // keyboard focus still pointing at it. Remove it explicitly, then
        // re-map and re-focus whatever is left.
        if let Some(window) = closed_win {
            self.space.unmap_elem(&window);
            self.workspaces.remove_window(&window);
        }
        self.emit_ipc_event(
            "window",
            "window.closed",
            serde_json::json!({ "id": closed_id }),
        );
        self.workspaces.refresh_geometry(&mut self.space);
        self.clear_title_cache = true;
        self.render_requested = true;

        if !self.is_locked {
            if let Some(w) = self.workspaces.get_active_window() {
                self.activate_window(&w);
            } else {
                let serial = SERIAL_COUNTER.next_serial();
                if let Some(keyboard) = self.seat.get_keyboard() {
                    keyboard.set_focus(self, Option::<FocusTarget>::None, serial);
                }
            }
        }

        if self.workspaces.is_workspace_empty(self.workspaces.active())
            && self.cursor_status != CursorImageStatus::Named(CursorIcon::Default)
        {
            self.cursor_status = CursorImageStatus::Named(CursorIcon::Default);
        }
    }

    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        self.unconstrain_popup(&surface, positioner);
        let _ = self.popups.track_popup(PopupKind::Xdg(surface));
    }

    fn move_request(&mut self, surface: ToplevelSurface, _: wl_seat::WlSeat, _: Serial) {
        // ponytail: CSD titlebar drag — client hit its own titlebar, enter Move grab.
        println!("[window] move_request");
        if let Some(window) = self.workspaces.find_window_by_surface(&surface) {
            self.activate_window(&window);
            if let Some(loc) = self.space.element_location(&window) {
                let was_tiled = self.workspaces.is_window_tiled(&window);
                self.grab_mode = Some(GrabMode::Move {
                    window,
                    initial_window_location: loc,
                    initial_pointer_location: self.pointer_location,
                    was_tiled,
                });
            }
        }
    }

    fn reposition_request(&mut self, surface: PopupSurface, positioner: PositionerState, token: u32) {
        self.unconstrain_popup(&surface, positioner);
        surface.send_repositioned(token);
    }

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
            let was_tiled = self.workspaces.is_window_tiled(&window);
            if let Some(loc) = self.space.element_location(&window) {
                let size = window.geometry().size;
                self.grab_mode = Some(GrabMode::EdgeResize {
                    window,
                    edge,
                    initial_window_location: loc,
                    initial_window_size: size,
                    initial_pointer_location: self.pointer_location,
                    was_tiled,
                });
            }
        }
    }

    fn grab(&mut self, surface: PopupSurface, seat: wl_seat::WlSeat, serial: Serial) {
        let Some(seat) = Seat::from_resource(&seat) else {
            return;
        };
        let kind = PopupKind::Xdg(surface);
        let Ok(root) = find_popup_root_surface(&kind) else {
            return;
        };
        if let Ok(mut grab) = self.popups.grab_popup(FocusTarget(root), kind, &seat, serial) {
            if let Some(keyboard) = seat.get_keyboard() {
                if keyboard.is_grabbed()
                    && !(keyboard.has_grab(serial)
                        || keyboard.has_grab(grab.previous_serial().unwrap_or(serial)))
                {
                    grab.ungrab(PopupUngrabStrategy::All);
                    return;
                }
                keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
            }
            if let Some(pointer) = seat.get_pointer() {
                pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
            }
        }
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        // Like Hyprland, tell the window it is maximized, but don't change tiling or layout
        println!("[window] maximize_request (ignoring layout change, acking maximized state)");
        surface.with_pending_state(|state| {
            state.states.set(xdg_toplevel::State::Maximized);
        });
        surface.send_configure();
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        println!("[window] unmaximize_request (acking unmaximized state)");
        surface.with_pending_state(|state| {
            state.states.unset(xdg_toplevel::State::Maximized);
        });
        surface.send_configure();
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, _output: Option<WlOutput>) {
        println!("[window] fullscreen_request");
        if let Some(window) = self.workspaces.find_window_by_surface(&surface) {
            let ws_idx = self.workspaces.active();
            let changed = self.workspaces.set_fullscreen_for_window(
                ws_idx,
                window.clone(),
                &mut self.space,
            );
            if changed {
                self.activate_window(&window);
            }
        }
    }

    fn minimize_request(&mut self, surface: ToplevelSurface) {
        println!("[window] minimize_request");
        if let Some(window) = self.workspaces.find_window_by_surface(&surface) {
            self.minimize_target_window(&window);
        }
    }
}
delegate_xdg_shell!(State);

delegate_xdg_decoration!(State);

delegate_output!(State);

impl XdgDecorationHandler for State {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        // Default to client-side decorations (clients draw their own titlebar/borders)
        let surface = toplevel.wl_surface().clone();
        self.csd_windows.insert(surface.clone());
        self.workspaces.csd_windows.insert(surface);
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(Mode::ClientSide);
        });
        toplevel.send_configure();
    }
    fn request_mode(&mut self, toplevel: ToplevelSurface, _mode: Mode) {
        let surface = toplevel.wl_surface();
        self.csd_windows.insert(surface.clone());
        self.workspaces.csd_windows.insert(surface.clone());
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(Mode::ClientSide);
        });
        toplevel.send_configure();
    }
    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        let surface = toplevel.wl_surface();
        self.csd_windows.insert(surface.clone());
        self.workspaces.csd_windows.insert(surface.clone());
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(Mode::ClientSide);
        });
        toplevel.send_configure();
    }
}

impl DmabufHandler for State {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        use std::io::Write;
        println!("[MYWIMA DMABUF] dmabuf_imported CALLED num_planes={}", dmabuf.num_planes());
        let _ = std::io::stdout().flush();

        // Accept the DMA-BUF unconditionally. Mesa's zwp_linux_buffer_params_v1
        // create_immed needs notifier.successful() to produce a valid wl_buffer.
        // If we call notifier.failed(), Mesa reports a fatal protocol error and
        // vkQueuePresentKHR returns VK_ERROR_DEVICE_LOST (-4).
        //
        // The eager renderer.import_dmabuf() call was removed because EGLImage
        // creation can fail spuriously (e.g. second frame with same stride), and
        // a failed import causes Smithay's GLES renderer to segfault instead of
        // gracefully drawing a blank surface. Render-time import failures are
        // caught by the render loop's error handling in kms.rs.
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
        // Do not call `surface.send_configure()` before the client commits its
        // initial size/anchor/exclusive_zone; CompositorHandler::commit arranges
        // the layer map and sends the initial configure in response to commit.
    }

    fn new_popup(&mut self, _parent: WlrLayerSurface, popup: PopupSurface) {
        let positioner = popup.with_pending_state(|state| state.positioner);
        self.unconstrain_popup(&popup, positioner);
        let _ = self.popups.track_popup(PopupKind::Xdg(popup));
    }

    fn layer_destroyed(&mut self, surface: WlrLayerSurface) {
        for output in self.space.outputs() {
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
        if !self.is_locked {
            if let Some(keyboard) = self.seat.get_keyboard() {
                if keyboard.current_focus().map(|f| &f.0 == surface.wl_surface()).unwrap_or(false) {
                    if let Some(w) = self.workspaces.get_active_window() {
                        self.activate_window(&w);
                    } else {
                        keyboard.set_focus(self, None, serial);
                    }
                }
            }
        }

        self.workspaces.refresh_geometry(&mut self.space);
    }
}
delegate_layer_shell!(State);
delegate_viewporter!(State);
delegate_single_pixel_buffer!(State);
delegate_cursor_shape!(State);

impl ForeignToplevelListHandler for State {
    fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState {
        &mut self.foreign_toplevel_list_state
    }
}
delegate_foreign_toplevel_list!(State);

impl XdgActivationHandler for State {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.xdg_activation_state
    }

    fn request_activation(
        &mut self,
        _token: XdgActivationToken,
        token_data: XdgActivationTokenData,
        surface: WlSurface,
    ) {
        if token_data.timestamp.elapsed().as_secs() < 10 {
            if let Some(window) = self.workspaces.find_window_by_wl_surface(&surface) {
                self.workspaces.unminimize_window(&window, &mut self.space);
                self.activate_window(&window);
                self.render_requested = true;
            }
        }
    }
}
delegate_xdg_activation!(State);

impl FractionalScaleHandler for State {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        let scale = self
            .space
            .outputs()
            .next()
            .map(|o| o.current_scale().fractional_scale())
            .unwrap_or(1.0);
        with_states(&surface, |states| {
            fractional_scale::with_fractional_scale(states, |fs| {
                fs.set_preferred_scale(scale);
            });
        });
    }
}
delegate_fractional_scale!(State);

impl IdleInhibitHandler for State {
    fn inhibit(&mut self, surface: WlSurface) {
        self.idle_inhibitors.insert(surface);
    }

    fn uninhibit(&mut self, surface: WlSurface) {
        self.idle_inhibitors.remove(&surface);
    }
}
delegate_idle_inhibit!(State);

impl SessionLockHandler for State {
    fn lock_state(&mut self) -> &mut SessionLockManagerState {
        &mut self.session_lock_manager_state
    }

    fn lock(&mut self, confirmation: SessionLocker) {
        self.is_locked = true;
        self.grab_mode = None;
        let serial = SERIAL_COUNTER.next_serial();
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.set_focus(self, None, serial);
        }
        confirmation.lock();
        self.render_requested = true;
    }

    fn unlock(&mut self) {
        self.is_locked = false;
        self.lock_surfaces.clear();
        if let Some(w) = self.workspaces.get_active_window() {
            self.activate_window(&w);
        }
        self.render_requested = true;
    }

    fn new_surface(&mut self, surface: LockSurface, output: WlOutput) {
        if let Some(out) = smithay::output::Output::from_resource(&output) {
            if let Some(geo) = self.space.output_geometry(&out) {
                surface.with_pending_state(|state| {
                    state.size = Some((geo.size.w.max(1) as u32, geo.size.h.max(1) as u32).into());
                });
                surface.send_configure();
            }
        }
        let wl = surface.wl_surface().clone();
        self.lock_surfaces.insert(output, surface);
        let serial = SERIAL_COUNTER.next_serial();
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.set_focus(self, Some(FocusTarget(wl)), serial);
        }
        self.render_requested = true;
    }
}
delegate_session_lock!(State);

impl PointerConstraintsHandler for State {
    fn new_constraint(&mut self, surface: &WlSurface, pointer: &PointerHandle<Self>) {
        if let Some(target) = pointer.current_focus() {
            if &target.0 == surface {
                let origin = self.surface_global_origin(&target.0);
                let local = self.pointer_location - origin;
                self.maybe_activate_pointer_constraint(pointer, surface, local);
            }
        }
    }

    fn cursor_position_hint(
        &mut self,
        surface: &WlSurface,
        pointer: &PointerHandle<Self>,
        location: Point<f64, Logical>,
    ) {
        if let Some(target) = pointer.current_focus() {
            if &target.0 == surface {
                let origin = self.surface_global_origin(&target.0);
                let active_locked = with_pointer_constraint(surface, pointer, |c| {
                    c.as_ref().is_some_and(|pc| {
                        matches!(&**pc, PointerConstraint::Locked(_)) && pc.is_active()
                    })
                });
                if active_locked {
                    self.pointer_location = origin + location;
                    self.render_requested = true;
                }
            }
        }
    }
}
delegate_pointer_constraints!(State);
delegate_relative_pointer!(State);
delegate_xwayland_shell!(State);
delegate_xwayland_keyboard_grab!(State);

impl crate::wlr_toplevel::WlrForeignToplevelHandler for State {
    fn wlr_foreign_toplevel_state(&mut self) -> &mut crate::wlr_toplevel::WlrForeignToplevelManagerState {
        &mut self.wlr_foreign_toplevel_state
    }

    fn wlr_toplevel_activate(&mut self, window_id: u64) {
        if let Some(win) = self.workspaces.find_window_by_id(window_id) {
            self.workspaces.focus_window(&win, &mut self.space);
            self.activate_window(&win);
            self.render_requested = true;
        }
    }

    fn wlr_toplevel_close(&mut self, window_id: u64) {
        if let Some(win) = self.workspaces.find_window_by_id(window_id) {
            crate::workspace::close_window(&win);
        }
    }

    fn wlr_toplevel_set_maximized(&mut self, window_id: u64, maximized: bool) {
        if let Some(win) = self.workspaces.find_window_by_id(window_id) {
            if maximized {
                self.workspaces.maximize_window(&win, &mut self.space);
            } else {
                self.workspaces.unmaximize_window(&win, &mut self.space);
            }
            self.sync_foreign_toplevel(&win);
            self.render_requested = true;
        }
    }

    fn wlr_toplevel_set_minimized(&mut self, window_id: u64, minimized: bool) {
        if minimized {
            if let Some(win) = self.workspaces.find_window_by_id(window_id) {
                self.minimize_target_window(&win);
                self.sync_foreign_toplevel(&win);
                self.render_requested = true;
            }
        } else if let Some(win) = self.workspaces.unminimize_window_by_id(window_id, &mut self.space) {
            self.activate_window(&win);
            self.sync_foreign_toplevel(&win);
            self.render_requested = true;
        }
    }

    fn wlr_toplevel_set_fullscreen(&mut self, window_id: u64, fullscreen: bool) {
        if let Some(win) = self.workspaces.find_window_by_id(window_id) {
            let ws_idx = self.workspaces.active();
            if fullscreen {
                if self.workspaces.set_fullscreen_for_window(ws_idx, win.clone(), &mut self.space) {
                    self.activate_window(&win);
                }
            } else {
                self.workspaces.exit_fullscreen_for_window(ws_idx, &win, &mut self.space);
            }
            self.sync_foreign_toplevel(&win);
            self.render_requested = true;
        }
    }
}
crate::delegate_wlr_foreign_toplevel!(State);

impl crate::screencopy::ScreencopyHandler for State {
    fn queue_screencopy(&mut self, job: crate::screencopy::PendingScreencopy) {
        self.pending_screencopies.push(job);
        self.render_requested = true;
    }

    fn output_physical_geometry(&self, output: &smithay::output::Output) -> Option<(Size<i32, smithay::utils::Physical>, f64)> {
        let mode = output.current_mode()?;
        let scale = output.current_scale().fractional_scale();
        Some((mode.size, scale))
    }
}
crate::delegate_screencopy!(State);
