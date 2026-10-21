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
mod touchpad;
mod workspace;

use crate::config::get_config;

use std::io::Write;

/// Print a backtrace when the compositor hits a fatal signal.
///
/// A signal handler may not do much: allocating (which is what
/// `std::backtrace` does) can deadlock. So the raw frame addresses are
/// collected with `backtrace()`, which does not allocate, and printed
/// together with the address of `main`. The binary is position independent,
/// so `address_of_main` is the anchor that turns the raw addresses into file
/// offsets.
extern "C" fn crash_handler(sig: i32, _info: *mut libc::siginfo_t, _ctx: *mut libc::c_void) {
    const MAX_FRAMES: usize = 24;
    let mut frames = [std::ptr::null_mut::<libc::c_void>(); MAX_FRAMES];
    unsafe {
        let n = libc::backtrace(
            frames.as_mut_ptr() as *mut *mut libc::c_void,
            MAX_FRAMES as libc::c_int,
        )
        .max(0) as usize;
        eprintln!(
            "[mywima] fatal signal {} (main at 0x{:x})",
            sig,
            main as usize
        );
        for (i, f) in frames.iter().take(n).enumerate() {
            eprintln!("[mywima] #{i:02} 0x{:x}", *f as usize);
        }
        let _ = std::io::stderr().flush();
    }
    std::process::exit(128 + sig);
}

unsafe fn install_crash_handler() {
    // `backtrace()` takes a lock the first time it is called; doing it here
    // means the crash handler cannot deadlock on it.
    let mut frames = [std::ptr::null_mut::<libc::c_void>(); 4];
    libc::backtrace(frames.as_mut_ptr() as *mut *mut libc::c_void, 4);

    let mut sa: libc::sigaction = std::mem::zeroed();
    sa.sa_sigaction = crash_handler as usize;
    sa.sa_flags = libc::SA_SIGINFO;
    libc::sigemptyset(&mut sa.sa_mask);
    for sig in [libc::SIGSEGV, libc::SIGBUS, libc::SIGABRT, libc::SIGILL, libc::SIGFPE] {
        libc::sigaction(sig, &sa, std::ptr::null_mut());
    }
}

fn main() -> anyhow::Result<()> {
    println!("[mywima] Starting...");
    let _ = std::io::stdout().flush();

    // A compositor that dies without a word is impossible to debug, so catch
    // the fatal signals and print where it was. The address of `main` is
    // printed as well, so the faulting address can be turned into a file
    // offset (the binary is position independent).
    unsafe {
        install_crash_handler();
    }
    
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

