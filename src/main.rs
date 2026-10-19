use std::{rc::Rc, sync::Arc};

use smithay::reexports::{
    calloop::EventLoop,
    wayland_server::Display,
};
use smithay::wayland::socket::ListeningSocketSource;

mod backends;
mod config;
mod data;
mod element;
mod input;
mod renderer;
mod state;
mod workspace;

use crate::config::get_config;

use std::io::Write;

fn main() -> anyhow::Result<()> {
    println!("[mywima] Starting...");
    let _ = std::io::stdout().flush();
    
    // Automatically reap child processes so spawned clients (fuzzel, terminals) don't become zombies
    unsafe {
        libc::signal(libc::SIGCHLD, libc::SIG_IGN);
    }

    // ... (rest of the file unchanged)

    // calloop::EventLoop: process events from various sources
    let event_loop: EventLoop<data::Data> = EventLoop::try_new()?;

    // State of the compositor, and manages a backend to send events
    // and receive requests.
    let display: Display<state::State> = Display::new()?;

    // ListeningSocket (implements calloop::EventSource) used as a source.
    // Wayland Clients connect to this socket to receive events and send requests.
    let socket = ListeningSocketSource::new_auto()?;
    let socket_name = socket.socket_name().to_os_string();
    println!("Listening on WAYLAND_DISPLAY={}", socket_name.to_string_lossy());

    // Add Wayland socket to event loop
    event_loop
        .handle()
        .insert_source(socket, |stream, _, data| {
            match data
                .display
                .handle()
                .insert_client(stream, Arc::new(data::ClientData::default()))
            {
                Ok(_) => {
                    println!("[wayland] client connected");
                    let _ = data.display.flush_clients();
                }
                Err(e) => eprintln!("[wayland] insert_client failed: {e}"),
            }
        })?;

    let config = Rc::new(get_config());

    #[cfg(feature = "kms")]
    #[cfg(not(feature = "winit"))]
    {
        backends::kms::run_kms(event_loop, display, config, socket_name)?;
    }

    #[cfg(feature = "winit")]
    {
        backends::winit::run_winit(event_loop, display, config, socket_name)?;
    }

    #[cfg(not(any(feature = "winit", feature = "kms")))]
    {
        eprintln!("No backend selected. Enable either 'winit' or 'kms' feature.");
    }

    Ok(())
}

