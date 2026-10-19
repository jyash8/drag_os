use crate::state::State;
use smithay::{
    reexports::wayland_server::{Display, backend},
    wayland::compositor::CompositorClientState,
};

// Used for calloop::EventLoop data
pub struct Data {
    pub display: Display<State>,
    pub state: State,
}

// Used to store client data associated with Wayland clients
#[derive(Default)]
pub struct ClientData {
    pub compositor_state: CompositorClientState,
}

impl backend::ClientData for ClientData {}
