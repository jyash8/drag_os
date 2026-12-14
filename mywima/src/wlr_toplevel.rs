//! `zwlr_foreign_toplevel_manager_v1` (version 3) implementation for interactive
//! taskbar / dock window control (activate, close, minimize, maximize, fullscreen).

use std::sync::{Arc, Mutex};

use smithay::reexports::{
    wayland_protocols_wlr::foreign_toplevel::v1::server::{
        zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
        zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
    },
    wayland_server::{
        backend::{ClientId, GlobalId},
        protocol::wl_output::WlOutput,
        Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
    },
};

pub const STATE_MAXIMIZED: u32 = 0;
pub const STATE_MINIMIZED: u32 = 1;
pub const STATE_ACTIVATED: u32 = 2;
pub const STATE_FULLSCREEN: u32 = 3;

fn encode_states(states: &[u32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(states.len() * 4);
    for &s in states {
        bytes.extend_from_slice(&s.to_ne_bytes());
    }
    bytes
}

pub trait WlrForeignToplevelHandler: Sized + 'static {
    fn wlr_foreign_toplevel_state(&mut self) -> &mut WlrForeignToplevelManagerState;
    fn wlr_toplevel_activate(&mut self, window_id: u64);
    fn wlr_toplevel_close(&mut self, window_id: u64);
    fn wlr_toplevel_set_maximized(&mut self, window_id: u64, maximized: bool);
    fn wlr_toplevel_set_minimized(&mut self, window_id: u64, minimized: bool);
    fn wlr_toplevel_set_fullscreen(&mut self, window_id: u64, fullscreen: bool);
}

#[derive(Debug)]
struct WlrToplevelInner {
    window_id: u64,
    title: String,
    app_id: String,
    states: Vec<u32>,
    outputs: Vec<WlOutput>,
    instances: Vec<Weak<ZwlrForeignToplevelHandleV1>>,
    closed: bool,
}

#[derive(Debug, Clone)]
pub struct WlrForeignToplevelHandle {
    inner: Arc<Mutex<WlrToplevelInner>>,
}

impl WlrForeignToplevelHandle {
    pub fn window_id(&self) -> u64 {
        self.inner.lock().unwrap().window_id
    }

    pub fn update(
        &self,
        title: &str,
        app_id: &str,
        states: &[u32],
        output: Option<&WlOutput>,
    ) {
        let mut inner = self.inner.lock().unwrap();
        if inner.closed {
            return;
        }
        let title_changed = inner.title != title;
        let app_changed = inner.app_id != app_id;
        let state_changed = inner.states != states;
        let output_added = output.is_some_and(|o| !inner.outputs.iter().any(|x| x == o));
        if !title_changed && !app_changed && !state_changed && !output_added {
            return;
        }
        if title_changed {
            inner.title = title.to_string();
        }
        if app_changed {
            inner.app_id = app_id.to_string();
        }
        if state_changed {
            inner.states = states.to_vec();
        }
        if let Some(o) = output {
            if output_added {
                inner.outputs.push(o.clone());
            }
        }
        let encoded_states = encode_states(&inner.states);
        let title_copy = inner.title.clone();
        let app_copy = inner.app_id.clone();
        inner.instances.retain(|w| {
            let Ok(inst) = w.upgrade() else {
                return false;
            };
            if title_changed {
                inst.title(title_copy.clone());
            }
            if app_changed {
                inst.app_id(app_copy.clone());
            }
            if state_changed {
                inst.state(encoded_states.clone());
            }
            if output_added {
                if let Some(o) = output {
                    inst.output_enter(o);
                }
            }
            inst.done();
            true
        });
    }

    pub fn send_closed(&self) {
        let mut inner = self.inner.lock().unwrap();
        if inner.closed {
            return;
        }
        inner.closed = true;
        for weak in inner.instances.drain(..) {
            if let Ok(inst) = weak.upgrade() {
                inst.closed();
            }
        }
    }

    fn attach_instance(&self, inst: ZwlrForeignToplevelHandleV1) {
        let mut inner = self.inner.lock().unwrap();
        if inner.closed {
            return;
        }
        inst.title(inner.title.clone());
        inst.app_id(inner.app_id.clone());
        for o in &inner.outputs {
            inst.output_enter(o);
        }
        inst.state(encode_states(&inner.states));
        inst.done();
        inner.instances.push(inst.downgrade());
    }

    fn detach_instance(&self, inst: &ZwlrForeignToplevelHandleV1) {
        let mut inner = self.inner.lock().unwrap();
        inner
            .instances
            .retain(|w| w.upgrade().map(|x| &x != inst).unwrap_or(false));
    }
}

#[derive(Debug)]
pub struct WlrForeignToplevelManagerState {
    #[allow(dead_code)]
    global: GlobalId,
    managers: Vec<ZwlrForeignToplevelManagerV1>,
    toplevels: Vec<WlrForeignToplevelHandle>,
}

impl WlrForeignToplevelManagerState {
    pub fn new<D>(dh: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<ZwlrForeignToplevelManagerV1, ()>,
        D: Dispatch<ZwlrForeignToplevelManagerV1, ()>,
        D: Dispatch<ZwlrForeignToplevelHandleV1, WlrForeignToplevelHandle>,
        D: WlrForeignToplevelHandler + 'static,
    {
        let global = dh.create_global::<D, ZwlrForeignToplevelManagerV1, _>(3, ());
        Self {
            global,
            managers: Vec::new(),
            toplevels: Vec::new(),
        }
    }

    pub fn new_toplevel<D>(
        &mut self,
        dh: &DisplayHandle,
        window_id: u64,
        title: String,
        app_id: String,
        states: Vec<u32>,
        output: Option<WlOutput>,
    ) -> WlrForeignToplevelHandle
    where
        D: Dispatch<ZwlrForeignToplevelHandleV1, WlrForeignToplevelHandle> + 'static,
    {
        self.toplevels
            .retain(|h| !h.inner.lock().unwrap().closed);
        let outputs = output.into_iter().collect::<Vec<_>>();
        let handle = WlrForeignToplevelHandle {
            inner: Arc::new(Mutex::new(WlrToplevelInner {
                window_id,
                title,
                app_id,
                states,
                outputs,
                instances: Vec::new(),
                closed: false,
            })),
        };
        self.managers.retain(|m| m.is_alive());
        for mgr in &self.managers {
            if let Some(client) = mgr.client() {
                if let Ok(inst) = client.create_resource::<ZwlrForeignToplevelHandleV1, _, D>(
                    dh,
                    mgr.version(),
                    handle.clone(),
                ) {
                    mgr.toplevel(&inst);
                    handle.attach_instance(inst);
                }
            }
        }
        self.toplevels.push(handle.clone());
        handle
    }
}

impl<D> GlobalDispatch<ZwlrForeignToplevelManagerV1, (), D> for WlrForeignToplevelManagerState
where
    D: WlrForeignToplevelHandler
        + GlobalDispatch<ZwlrForeignToplevelManagerV1, ()>
        + Dispatch<ZwlrForeignToplevelManagerV1, ()>
        + Dispatch<ZwlrForeignToplevelHandleV1, WlrForeignToplevelHandle>,
{
    fn bind(
        state: &mut D,
        dh: &DisplayHandle,
        client: &Client,
        resource: New<ZwlrForeignToplevelManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, D>,
    ) {
        let mgr = data_init.init(resource, ());
        let mgr_state = state.wlr_foreign_toplevel_state();
        mgr_state
            .toplevels
            .retain(|h| !h.inner.lock().unwrap().closed);
        for handle in &mgr_state.toplevels {
            if let Ok(inst) = client.create_resource::<ZwlrForeignToplevelHandleV1, _, D>(
                dh,
                mgr.version(),
                handle.clone(),
            ) {
                mgr.toplevel(&inst);
                handle.attach_instance(inst);
            }
        }
        mgr_state.managers.push(mgr);
    }
}

impl<D> Dispatch<ZwlrForeignToplevelManagerV1, (), D> for WlrForeignToplevelManagerState
where
    D: WlrForeignToplevelHandler,
{
    fn request(
        state: &mut D,
        _client: &Client,
        mgr: &ZwlrForeignToplevelManagerV1,
        request: zwlr_foreign_toplevel_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        if let zwlr_foreign_toplevel_manager_v1::Request::Stop = request {
            state
                .wlr_foreign_toplevel_state()
                .managers
                .retain(|m| m != mgr);
            mgr.finished();
        }
    }

    fn destroyed(
        state: &mut D,
        _client: ClientId,
        mgr: &ZwlrForeignToplevelManagerV1,
        _data: &(),
    ) {
        state
            .wlr_foreign_toplevel_state()
            .managers
            .retain(|m| m != mgr);
    }
}

impl<D> Dispatch<ZwlrForeignToplevelHandleV1, WlrForeignToplevelHandle, D>
    for WlrForeignToplevelManagerState
where
    D: WlrForeignToplevelHandler,
{
    fn request(
        state: &mut D,
        _client: &Client,
        _resource: &ZwlrForeignToplevelHandleV1,
        request: zwlr_foreign_toplevel_handle_v1::Request,
        handle: &WlrForeignToplevelHandle,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        let wid = handle.window_id();
        match request {
            zwlr_foreign_toplevel_handle_v1::Request::Activate { .. } => {
                state.wlr_toplevel_activate(wid);
            }
            zwlr_foreign_toplevel_handle_v1::Request::Close => {
                state.wlr_toplevel_close(wid);
            }
            zwlr_foreign_toplevel_handle_v1::Request::SetMaximized => {
                state.wlr_toplevel_set_maximized(wid, true);
            }
            zwlr_foreign_toplevel_handle_v1::Request::UnsetMaximized => {
                state.wlr_toplevel_set_maximized(wid, false);
            }
            zwlr_foreign_toplevel_handle_v1::Request::SetMinimized => {
                state.wlr_toplevel_set_minimized(wid, true);
            }
            zwlr_foreign_toplevel_handle_v1::Request::UnsetMinimized => {
                state.wlr_toplevel_set_minimized(wid, false);
            }
            zwlr_foreign_toplevel_handle_v1::Request::SetFullscreen { .. } => {
                state.wlr_toplevel_set_fullscreen(wid, true);
            }
            zwlr_foreign_toplevel_handle_v1::Request::UnsetFullscreen => {
                state.wlr_toplevel_set_fullscreen(wid, false);
            }
            zwlr_foreign_toplevel_handle_v1::Request::SetRectangle { .. }
            | zwlr_foreign_toplevel_handle_v1::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        _state: &mut D,
        _client: ClientId,
        resource: &ZwlrForeignToplevelHandleV1,
        handle: &WlrForeignToplevelHandle,
    ) {
        handle.detach_instance(resource);
    }
}

#[macro_export]
macro_rules! delegate_wlr_foreign_toplevel {
    ($ty:ty) => {
        smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::foreign_toplevel::v1::server::zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1: ()
        ] => $crate::wlr_toplevel::WlrForeignToplevelManagerState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::foreign_toplevel::v1::server::zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1: ()
        ] => $crate::wlr_toplevel::WlrForeignToplevelManagerState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::foreign_toplevel::v1::server::zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1: $crate::wlr_toplevel::WlrForeignToplevelHandle
        ] => $crate::wlr_toplevel::WlrForeignToplevelManagerState);
    };
}
