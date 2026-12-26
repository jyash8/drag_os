use std::{rc::Rc, sync::Arc};

use smithay::reexports::{
    calloop::EventLoop,
    wayland_server::Display,
};
use smithay::wayland::socket::ListeningSocketSource;

mod backends;
mod bar;
mod channel;
mod config;
mod data;
mod element;
mod icons;
mod input;
mod renderer;
mod screencopy;
mod state;
mod touchpad;
mod wlr_toplevel;
mod workspace;
mod xwayland;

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
        // No allocation, no formatting machinery: the fault that brought us
        // here is often *inside* the allocator (a broken heap while the
        // dynamic loader is relocating), and an `eprintln!` would deadlock on
        // the very heap that is broken. The message goes into a stack buffer
        // and out with a raw write(2).
        let mut buf = [0u8; 1024];
        let mut len = 0usize;
        let put = |s: &str, buf: &mut [u8; 1024], len: &mut usize| {
            let b = s.as_bytes();
            let take = b.len().min(buf.len() - *len);
            buf[*len..*len + take].copy_from_slice(&b[..take]);
            *len += take;
        };
        let mut hex = |mut v: usize, buf: &mut [u8; 1024], len: &mut usize| {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            let mut tmp = [0u8; 16];
            let mut i = 0;
            if v == 0 {
                tmp[0] = b'0';
                i = 1;
            }
            while v > 0 && i < 16 {
                tmp[i] = HEX[v & 0xf];
                v >>= 4;
                i += 1;
            }
            while i > 0 {
                i -= 1;
                if *len < buf.len() {
                    buf[*len] = tmp[i];
                    *len += 1;
                }
            }
        };
        put("[mywima] fatal signal ", &mut buf, &mut len);
        hex(sig as usize, &mut buf, &mut len);
        put(" (main at 0x", &mut buf, &mut len);
        hex(main as usize, &mut buf, &mut len);
        put(")\n", &mut buf, &mut len);
        for (i, f) in frames.iter().take(n).enumerate() {
            put("[mywima] #", &mut buf, &mut len);
            hex(i, &mut buf, &mut len);
            put(" 0x", &mut buf, &mut len);
            hex(*f as usize, &mut buf, &mut len);
            put("\n", &mut buf, &mut len);
        }
        libc::write(2, buf.as_ptr() as *const libc::c_void, len);
    }
    // Leave without the exit() path: the allocator may be broken, and dying
    // on the signal is what we want anyway.
    unsafe { libc::_exit(128 + sig) }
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
    
    // Do NOT set SIGCHLD to SIG_IGN: with auto-reap, a failed exec makes
    // std's spawn handshake call waitpid() on an already-reaped child
    // (ECHILD) and panic -- and mywima aborts on panic. Fire-and-forget
    // children are reaped explicitly by state::spawn_reaped instead.

    // ... (rest of the file unchanged)

    // calloop::EventLoop: process events from various sources
    let event_loop: EventLoop<'static, data::Data> = EventLoop::try_new()?;

    // State of the compositor, and manages a backend to send events
    // and receive requests.
    let display: Display<state::State> = Display::new()?;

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

    // Start newline-delimited JSON-RPC 2.0 Unix socket IPC inside calloop.
    if let Some(ipc_path) = channel::start_ipc_server(&event_loop.handle(), &socket_name) {
        unsafe {
            std::env::set_var("MYWIMA_SOCKET", &ipc_path);
        }
    }

    let config = Rc::new(get_config());

    #[cfg(feature = "kms")]
    #[cfg(not(feature = "winit"))]
    {
        if let Err(e) = backends::kms::run_kms(event_loop, display, config, socket_name) {
            eprintln!("[mywima] run_kms exited with error: {:?}", e);
            std::process::exit(1);
        }
    }

    #[cfg(feature = "winit")]
    {
        backends::winit::run_winit(event_loop, display, config, socket_name)?;
    }

    #[cfg(not(any(feature = "winit", feature = "kms")))]
    {
        eprintln!("No backend selected. Enable either 'winit' or 'kms' feature.");
    }

    eprintln!("[mywima] main finished cleanly");
    Ok(())
}

