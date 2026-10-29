use std::{
    cell::RefCell,
    collections::HashMap,
    ffi::OsString,
    os::unix::io::{AsFd, AsRawFd},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use smithay::{
    backend::{
        allocator::{
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
            Fourcc,
        },
        drm::{
            exporter::gbm::GbmFramebufferExporter,
            output::{DrmOutputManager, DrmOutputRenderElements},
            DrmDevice, DrmDeviceFd, DrmEvent,
        },
        egl::{EGLContext, EGLDisplay},
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        renderer::{
            gles::{GlesRenderer, GlesTexture},
            ImportDma,
        },
        session::{
            Event as SessionEvent, Session,
        },
        udev::{all_gpus, primary_gpu, UdevBackend},
    },
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::{
        calloop::EventLoop,
        drm::control::{connector, Device as DrmControlDevice, ModeTypeFlags},
        input::Libinput,
        rustix,
        rustix::fs::OFlags,
        wayland_server::Display,
    },
    utils::{DeviceFd, Logical, Physical, Point, Size, Transform},
    wayland::dmabuf::DmabufFeedbackBuilder,
};

use crate::{
    config::Config,
    data,
    element::{self, MyRenderElement, PointerElement},
    renderer::compile_shaders,
    state,
};

pub mod damage;
pub mod uevent;
pub mod input;
pub mod render;

pub use input::{detect_resize_edge, cursor_for_edge};

// Direct session (ponytail: libseat always fails on DragOS guest
// with ENOSYS 38 — seatd socket never binds — so skip it entirely and
// open devices directly; single concrete type, no branching).
pub struct DirectSession;
impl smithay::backend::session::Session for DirectSession {
    type Error = ();
    fn open(&mut self, path: &std::path::Path, flags: rustix::fs::OFlags) -> Result<std::os::unix::io::OwnedFd, ()> {
        rustix::fs::open(path, flags, rustix::fs::Mode::empty()).map_err(|_| ())
    }
    fn close(&mut self, _fd: std::os::unix::io::OwnedFd) -> Result<(), ()> { Ok(()) }
    fn change_vt(&mut self, _: i32) -> Result<(), ()> { Ok(()) }
    fn is_active(&self) -> bool { true }
    fn seat(&self) -> String { "seat0".to_string() }
}

pub fn run_kms(
    mut event_loop: EventLoop<data::Data>,
    display: Display<state::State>,
    config: Rc<Config>,
    socket_name: OsString,
) -> anyhow::Result<()> {
    // GPU renderer (virpipe/virgl): kernel now has syncobj ioctls; Gallium
    // driver comes from the daemon env (GALLIUM_DRIVER=virpipe).
    // SAFETY: single-threaded startup, before any thread spawns.
    // NOTE: MESA_LOADER_DRIVER_OVERRIDE="swrast" causes ENOENT (looks for swrast_gbm.so);
    // never set it — GBM backend stays dri, Gallium driver is separate.
    unsafe {
        std::env::set_var("GBM_BACKEND", "dri");
        std::env::set_var("GBM_BACKENDS_PATH", "/usr/lib/gbm");
    };
        eprintln!("[mywima] opts: virpipe debounce=300ms syncwait=1000ms");
        println!("Initializing KMS / DRM backend...");
        println!("[mywima] note: virpipe rendering via kernel syncobj");

    // Install panic hook to ensure terminal text mode is restored on unexpected crash
    let default_panic_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        eprintln!("\n[mywima] Caught unexpected error in KMS backend! Releasing DRM master...");
        default_panic_hook(panic_info);
    }));

    // Auto-configure native Wayland environment for child processes & toolkits in KMS mode
    unsafe {
        std::env::set_var("WAYLAND_DISPLAY", &socket_name);
        std::env::set_var("XDG_CURRENT_DESKTOP", "mywima");
        std::env::set_var("XDG_SESSION_DESKTOP", "mywima");
        std::env::set_var("XDG_SESSION_TYPE", "wayland");
        std::env::set_var("QT_QPA_PLATFORM", "wayland;xcb");
        std::env::set_var("GDK_BACKEND", "wayland,x11");
        std::env::set_var("CLUTTER_BACKEND", "wayland");
        std::env::set_var("SDL_VIDEODRIVER", "wayland");
        std::env::set_var("ELECTRON_OZONE_PLATFORM_HINT", "wayland");
    }

    let dh = display.handle();

    // 1. Direct session (ponytail: libseat always fails on DragOS guest
    // with ENOSYS 38 — seatd socket never binds — so skip it entirely and
    // open devices directly; single concrete type, no branching).
    let session = Rc::new(RefCell::new(DirectSession));
    let seat_name = session.borrow().seat();
    println!("KMS Session active (direct, no libseat) on seat: {}", seat_name);
    // Dummy session event source: never fires, keeps event-loop wiring unchanged.
    let (session_notifier_tx, session_notifier) =
        smithay::reexports::calloop::channel::channel::<smithay::backend::session::Event>();
    let _ = session_notifier_tx;

    // 2. Setup libinput for keyboard/pointer devices
    // ponytail: udev_assign_seat hangs on DragOS, and path_add_device on a
    // udev context is rejected ("Mismatching backends"), so use a path
    // context with explicit event nodes.
    let mut libinput_context =
        Libinput::new_from_path(LibinputSessionInterface::from(session.clone()));
    // ponytail: udev_assign_seat BLOCKS forever on DragOS (never returns),
    // so it is not called at all; devices come from explicit paths below.
    // eprintln!("[mywima] PROBE before udev_assign_seat");
    // Path devices: explicit event nodes (seat-tag match yields nothing usable).
    let mut path_added = 0;
    match std::fs::read_dir("/dev/input") {
        Ok(entries) => {
            let mut nodes: Vec<_> = entries
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name().and_then(|n| n.to_str()).map(|n| {
                        // ponytail: eventN only — the `events` legacy alias
                        // starts with "event" too but libinput rejects it
                        // ("client bug: Invalid path"); its backing node is
                        // already added via its real eventN path.
                        n.strip_prefix("event").map(|rest| {
                            !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
                        }).unwrap_or(false)
                    }).unwrap_or(false)
                })
                .collect();
            nodes.sort();
            eprintln!("[mywima] input: {} event nodes in /dev/input", nodes.len());
            for node in nodes {
                match node.to_str() {
                    Some(s) => {
                        match libinput_context.path_add_device(s) {
                            Some(mut device) => {
                                eprintln!("[mywima] input: added {}", node.display());
                                // In the guest nudge has no udev database, so libinput's
                                // heuristic classification can leave pointer buttons in
                                // tap-to-click hold state even for a real mouse. The status
                                // bar swallows the press, which is never followed by a
                                // release in that case and the pointer appears stuck.
                                // Disable taps for non-touch pointing devices so physical
                                // click events use normal press/release delivery.
                                if !device.has_capability(smithay::reexports::input::DeviceCapability::Touch.into()) {
                                    let _ = device.config_tap_set_enabled(false);
                                }
                                path_added += 1;
                            }
                            None => eprintln!("[mywima] input: libinput rejected {}", node.display()),
                        }
                    }
                    None => eprintln!("[mywima] input: bad path {}", node.display()),
                }
            }
        }
        Err(e) => eprintln!("[mywima] input: no /dev/input ({})", e),
    }
    eprintln!("[mywima] input: {} path devices", path_added);
    let libinput_backend = LibinputInputBackend::new(libinput_context.clone());

    // 3. Initialize Udev backend to monitor DRM devices
    let udev_backend = UdevBackend::new(&seat_name)
        .map_err(|e| anyhow::anyhow!("Failed to initialize udev backend: {:?}", e))?;

    // 4. Find primary GPU
    let primary_gpu_path = primary_gpu(&seat_name)
        .ok()
        .flatten()
        .or_else(|| all_gpus(&seat_name).ok()?.into_iter().next())
        .ok_or_else(|| anyhow::anyhow!("No GPU found for seat {}", seat_name))?;

    println!("Using primary GPU: {:?}", primary_gpu_path);

    // ponytail: open DRM via our own session (direct open, RDWR).
    use smithay::backend::session::Session;
    let drm_raw_fd = session
        .borrow_mut()
        .open(&primary_gpu_path, OFlags::RDWR | OFlags::CLOEXEC)
        .map_err(|e| anyhow::anyhow!("Failed to open DRM device {:?}: {:?}", primary_gpu_path, e))?;

    let drm_fd = DrmDeviceFd::new(DeviceFd::from(drm_raw_fd));

    // 5. Initialize DRM device
    let (drm_device, drm_notifier) = DrmDevice::new(drm_fd.clone(), true)
        .map_err(|e| anyhow::anyhow!("Failed to initialize DRM device: {:?}", e))?;

    // 6. Initialize GBM device and EGL
    let gbm = GbmDevice::new(drm_fd.clone())
        .map_err(|e| anyhow::anyhow!("Failed to create GBM device: {:?}", e))?;

    let egl = unsafe { EGLDisplay::new(gbm.clone()) }
        .map_err(|e| anyhow::anyhow!("Failed to create EGL display: {:?}", e))?;

    let egl_context = EGLContext::new(&egl)
        .map_err(|e| anyhow::anyhow!("Failed to create EGL context: {:?}", e))?;

    let mut renderer = unsafe { GlesRenderer::new(egl_context) }
        .map_err(|e| anyhow::anyhow!("Failed to create GlesRenderer: {:?}", e))?;

    compile_shaders(&mut renderer);

    // Set renderer pointer for eager DMA-BUF validation in dmabuf_imported.
    unsafe {
        state::State::set_renderer_ptr(&mut renderer as *mut GlesRenderer);
    }

    // 7. Global state
    let (state, seat) = state::State::new(&dh, config.clone())?;
    let mut data = data::Data { display, state };

    let gbm_allocator = GbmAllocator::new(
        gbm.clone(),
        GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
    );
    let gbm_exporter = GbmFramebufferExporter::new(gbm.clone(), None);

    let color_formats = [
        Fourcc::Argb8888,
        Fourcc::Xrgb8888,
        Fourcc::Abgr8888,
        Fourcc::Xbgr8888,
    ];
    let renderer_formats = renderer.dmabuf_formats();

    // Query DRM file descriptor stat to provide exact hardware device ID in DMA-BUF feedback
    let drm_stat = rustix::fs::fstat(&drm_fd)
        .map_err(|e| anyhow::anyhow!("Failed to stat DRM device: {:?}", e))?;

    if let Ok(feedback) = DmabufFeedbackBuilder::new(drm_stat.st_rdev, renderer_formats.clone()).build() {
        data.state
            .dmabuf_state
            .create_global_with_default_feedback::<state::State>(&dh, &feedback);
    } else {
        data.state
            .dmabuf_state
            .create_global::<state::State>(&dh, renderer_formats.clone());
    }

    let output_manager = DrmOutputManager::new(
        drm_device,
        gbm_allocator,
        gbm_exporter,
        Some(gbm.clone()),
        color_formats,
        renderer_formats,
    );
    let output_manager = Rc::new(RefCell::new(output_manager));

    // 8. Enumerate and initialize connected outputs
    let mut drm_outputs = HashMap::new();
    let res_handles = output_manager.borrow().device().resource_handles()?;

    let mut primary_output_size: Size<i32, Physical> = (1280, 800).into(); // ponytail: QEMU default, not 1080p
    // ponytail: damage path needs the primary CRTC id (for GETCRTC->fb_id)
    // and the raw DRM fd (for damage ioctls). Single-output backend.
    let mut primary_crtc_id: u32 = 0;
    let drm_ioctl_fd: std::os::unix::io::RawFd = drm_fd.as_fd().as_raw_fd();

    let init_render_elements = DrmOutputRenderElements::<GlesRenderer, MyRenderElement>::default();

    let available_crtcs = res_handles.crtcs().to_vec();
    let mut crtc_iter = available_crtcs.into_iter();

    for &conn_handle in res_handles.connectors() {
        let connector_info = output_manager.borrow().device().get_connector(conn_handle, false);
        if let Ok(info) = connector_info {
            if info.state() == connector::State::Connected {
                let modes = info.modes();
                for m in modes.iter() {
                    let (mw, mh) = m.size();
                    println!("[drm] available mode: {}x{}@{}Hz type={:?}", mw, mh, m.vrefresh(), m.mode_type());
                }
                // ponytail: take the connector PREFERRED (native) mode first. Pinning
                // 1280x800 when native differs makes the kernel blit a shorter FB
                // top-left into a taller GOP/scanout, leaving the bar floating
                // above a black gap. 1280x800 is only the fallback.
                if let Some(drm_mode) = modes
                    .iter()
                    .find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
                    .cloned()
                    .or_else(|| {
                        modes
                            .iter()
                            .find(|m| { let (w, h) = m.size(); w == 1280 && h == 800 })
                            .cloned()
                    })
                    .or_else(|| modes.first().cloned())
                {
                    let (mw, mh) = drm_mode.size();
                    println!("[drm] CHOSEN mode: {}x{}@{}Hz", mw, mh, drm_mode.vrefresh());
                    let (w, h) = drm_mode.size();
                    let vrefresh = drm_mode.vrefresh();
                    primary_output_size = (w as i32, h as i32).into();

                    let mode = Mode {
                        size: (w as i32, h as i32).into(),
                        refresh: (vrefresh * 1000) as i32,
                    };

                    let make = info.interface().as_str().to_string();
                    let model = format!("Display-{}", u32::from(conn_handle));

                    let output = Output::new(
                        format!("KMS-{}", u32::from(conn_handle)),
                        PhysicalProperties {
                            size: (340, 270).into(), // 1280x800@96dpi ponytail: 0,0 gave 0.64 scale → 288px bar
                            subpixel: Subpixel::Unknown,
                            make,
                            model,
                        },
                    );

                    // ponytail: force scale 1.0 to avoid 288px black bar from fractional scale
                    output.change_current_state(
                        Some(mode),
                        Some(Transform::Normal),
                        Some(smithay::output::Scale::Fractional(1.0)),
                        Some((0, 0).into()),
                    );
                    output.set_preferred(mode);
                    output.create_global::<state::State>(&dh);

                    data.state.space.map_output(&output, (0, 0));
                    println!("[space] mapped output {} mode {}x{} scale {:?}", output.name(), primary_output_size.w, primary_output_size.h, output.current_scale());

                    // Find suitable CRTC
                    if let Some(crtc_handle) = crtc_iter.next() {
                        match output_manager.borrow_mut().initialize_output::<GlesRenderer, MyRenderElement>(
                            crtc_handle,
                            drm_mode,
                            &[conn_handle],
                            &output,
                            None,
                            &mut renderer,
                            &init_render_elements,
                        ) {
                            Ok(drm_output) => {
                                println!(
                                    "Initialized KMS output: {:?} with mode {}x{}@{}Hz",
                                    output.name(),
                                    w,
                                    h,
                                    vrefresh
                                );
                                output.user_data().insert_if_missing(|| std::sync::atomic::AtomicBool::new(true));
                                primary_crtc_id = u32::from(crtc_handle);
                                drm_outputs.insert(crtc_handle, (output, drm_output));
                            }
                            Err(e) => {
                                eprintln!(
                                    "Failed to initialize KMS output for crtc {:?}: {:?}",
                                    crtc_handle, e
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    unsafe {
        std::env::set_var("WAYLAND_DISPLAY", &socket_name);
    }

    let mut pointer_element = PointerElement::<GlesTexture>::new(&mut renderer);

    let wallpaper_buffer = element::load_wallpaper(&mut renderer, config.wallpaper.as_deref(), (primary_output_size.w, primary_output_size.h).into());

    let start_time = std::time::Instant::now();

    let handle = event_loop.handle();

    // Session switch handler (VT Switch / Sleep)
    let session_paused = Arc::new(AtomicBool::new(false));
    let session_paused_clone = session_paused.clone();

    let mut libinput_ctx_session = libinput_context.clone();
    // ponytail: resume() on a never-suspended context re-opens every device
    // (new fd, old fd leaks) — each key then dispatches once per leaked fd.
    // Boot + uevent paths below only resume when actually suspended.
    let libinput_suspended = Arc::new(AtomicBool::new(false));
    let libinput_suspended_pause = libinput_suspended.clone();
    let libinput_suspended_activate = libinput_suspended.clone();
    let output_manager_session = output_manager.clone();

    handle
        // ponytail: direct session never pauses (no VT switch events); channel never fires.
        .insert_source(session_notifier, move |event, _, _| match event {
            smithay::reexports::calloop::channel::Event::Msg(SessionEvent::PauseSession) => {
                println!("Session paused (VT switched away).");
                session_paused_clone.store(true, Ordering::SeqCst);
                output_manager_session.borrow_mut().pause();
                libinput_ctx_session.suspend();
                libinput_suspended_pause.store(true, Ordering::SeqCst);
            }
            smithay::reexports::calloop::channel::Event::Msg(SessionEvent::ActivateSession) => {
                println!("Session activated (VT switched back).");
                session_paused_clone.store(false, Ordering::SeqCst);
                if let Err(e) = output_manager_session.borrow_mut().activate(true) {
                    eprintln!("Failed to activate DRM device: {:?}", e);
                }
                if libinput_suspended_activate.swap(false, Ordering::SeqCst) {
                    if let Err(e) = libinput_ctx_session.resume() {
                        eprintln!("Failed to resume libinput: {:?}", e);
                    }
                }
            }
            smithay::reexports::calloop::channel::Event::Closed => {}
        })
        .map_err(|e| anyhow::anyhow!("Failed to insert session source: {:?}", e.error))?;

    handle
        .insert_source(udev_backend, |_, _, _| {})
        .map_err(|e| anyhow::anyhow!("Failed to insert udev source: {:?}", e.error))?;

    // DRM VBlank & PageFlip completion notifier
    let vblank_crtcs = Rc::new(RefCell::new(Vec::new()));
    let vblank_crtcs_notifier = vblank_crtcs.clone();

    handle
        .insert_source(drm_notifier, move |event, _, _| {
            if let DrmEvent::VBlank(crtc) = event {
                vblank_crtcs_notifier.borrow_mut().push(crtc);
            }
        })
        .map_err(|e| anyhow::anyhow!("Failed to insert drm source: {:?}", e.error))?;

    let is_running = Arc::new(AtomicBool::new(true));

    // Center pointer on primary output
    let logical_size = primary_output_size;
    data.state.pointer_location = Point::from((
        logical_size.w as f64 / 2.0,
        logical_size.h as f64 / 2.0,
    ));

    // Execute autostart commands
    let home = std::env::var("HOME").unwrap_or_default();
    for cmd_str in &data.state.config.autostart {
        let expanded_cmd = if cmd_str.contains('~') {
            cmd_str.replace('~', &home)
        } else {
            cmd_str.clone()
        };
        let mut parts = expanded_cmd.split_whitespace();
        if let Some(bin) = parts.next() {
            let mut cmd = std::process::Command::new(bin);
            for arg in parts {
                cmd.arg(arg);
            }
            cmd.env("WAYLAND_DISPLAY", &socket_name);
            cmd.env("MOZ_ENABLE_WAYLAND", "1");
            cmd.env("QT_QPA_PLATFORM", "wayland;xcb");
            cmd.env("QT_WAYLAND_SHELL_INTEGRATION", "xdg-shell");
            cmd.env("GDK_BACKEND", "wayland,x11");
            cmd.env("WAYLAND_DEBUG", "1");
            cmd.env("MOZ_LOG", "timestamp,nsBrowserApp:5,nsXPCOM:5,Wayland:5,WaylandWidget:5");
            cmd.env(
                "XDG_RUNTIME_DIR",
                std::env::var("XDG_RUNTIME_DIR")
                    .unwrap_or_else(|_| "/run/user/1000".into()),
            );

            // Let Firefox inherit stdout/stderr so its diagnostic output
            // (GTK warnings, Wayland protocol messages, D-Bus errors, etc.)
            // reaches the serial console for debugging.
            println!("Autostarting: {}", expanded_cmd);
            match cmd.spawn() {
                Ok(child) => println!("Autostarted {} pid {}", expanded_cmd, child.id()),
                Err(err) => eprintln!("Failed to autostart '{}': {}", expanded_cmd, err),
            }
        }
    }

    let last_input_lock: std::sync::Arc<std::sync::Mutex<u64>> = std::sync::Arc::new(std::sync::Mutex::new(0u64));
    let last_input_lock_clone = last_input_lock.clone();
    let total_input_count: std::sync::Arc<std::sync::Mutex<u64>> = std::sync::Arc::new(std::sync::Mutex::new(0u64));

    let mut input_context = input::InputContext {
        seat: seat.clone(),
        primary_output_size,
        socket_name: socket_name.clone(),
        session: session.clone(),
        is_running: is_running.clone(),
        total_input_count: total_input_count.clone(),
        total_input_lock: last_input_lock.clone(),
    };

    handle
        .insert_source(libinput_backend, move |event, _, data| {
            input_context.process_event(event, data);
        })
        .map_err(|e| anyhow::anyhow!("Failed to insert libinput source: {:?}", e.error))?;

    // ponytail: uevent-driven device rescan — one AF_NETLINK/SOCK_DGRAM/15
    // socket (libc + calloop already deps, nothing new). The kernel wakes
    // protocol-15 readers on every input add/remove; libinput's own udev
    // monitor shares the kernel's single global uevent queue, so every drain
    // is followed by resume() (stolen monitor datagrams included). resume()
    // is the whole rescan path: if logs show it missing new nodes, swap this
    // for a Libinput context recreate (udev_assign_seat re-enumerates).
    let mut libinput_rescan = libinput_context.clone();
    let libinput_suspended_boot = libinput_suspended.clone();
    let libinput_suspended_uevent = libinput_suspended.clone();
    match uevent::uevent_socket() {
        Some(nl) => {
            // Register-then-recheck (same discipline as the kernel Input park
            // path): drain anything queued before we park in the loop, so a
            // boot-time add sitting in the queue isn't mistaken for hotplug.
            let pre = uevent::drain_uevents(&nl);
            if pre > 0 {
                eprintln!("[input] uevent: drained {pre} boot-time datagram(s)");
                // ponytail: guarded — unpaired resume() re-opens devices (double keys).
                if libinput_suspended_boot.swap(false, Ordering::SeqCst) {
                    let _ = libinput_rescan.resume();
                }
            }
            let src = smithay::reexports::calloop::generic::Generic::new(
                nl,
                smithay::reexports::calloop::Interest::READ,
                smithay::reexports::calloop::Mode::Level,
            );
            if let Err(e) = handle.insert_source(src, move |_, fd, _data| {
                let n = uevent::drain_uevents(fd);
                eprintln!("[input] uevent: {n} datagram(s), rescanning devices");
                // ponytail: guarded — unpaired resume() re-opens devices (double keys).
                if libinput_suspended_uevent.swap(false, Ordering::SeqCst) {
                    match libinput_rescan.resume() {
                        Ok(()) => eprintln!("[input] uevent: libinput resume ok"),
                        Err(()) => eprintln!("[input] uevent: libinput resume failed"),
                    }
                }
                Ok(smithay::reexports::calloop::PostAction::Continue)
            }) {
                eprintln!("[input] uevent listener failed: {:?}", e.error);
            }
        }
        None => eprintln!("[input] uevent listener disabled (netlink socket failed)"),
    }


    println!("KMS backend started successfully.");
    println!("Shortcuts available:");
    println!("  - Exit compositor:  Super+Shift+Q, Super+Escape, Super+Backspace, Ctrl+Alt+Backspace");
    println!("  - Switch TTY:       Ctrl+Alt+F1 .. Ctrl+Alt+F12, Ctrl+Alt+1 .. Ctrl+Alt+9");
    println!("  - Open terminal:    Super+T or Super+Return");
    println!("  - Close window:     Super+Shift+C or Super+C");
    println!("  - Fullscreen:       Super+F");
    println!("  - Focus next/prev:  Super+J / Super+K");
    println!("  - Swap next/prev:   Super+Shift+J / Super+Shift+K");
    println!("  - Mouse Move/Drag:  Super + Left Click (drag)");
    println!("  - Mouse Resize:     Super + Right Click (drag)");
    println!("  - Workspaces:       Super+1..9 (switch), Super+Shift+1..9 (move window)");

    let last_input_ms = last_input_lock_clone.clone();
    let total_input_seen = total_input_count.clone();
    let start_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;

    let mut render_state = render::RenderState::new(data.state.pointer_location);

    eprintln!("[kms-loop] entering main loop");
    while is_running.load(Ordering::SeqCst) {
        let loop_timeout = if !session_paused.load(Ordering::SeqCst) {
            Duration::from_millis(16)
        } else {
            Duration::from_millis(50)
        };
        let dispatch_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            match event_loop.dispatch(Some(loop_timeout), &mut data) {
                Ok(()) => {}
                Err(e) => {
                    eprintln!("[kms] event loop dispatch error: {:?}", e);
                    return Err(());
                }
            }
            let _ = data.display.dispatch_clients(&mut data.state);
            let _ = data.display.flush_clients();
            Ok(())
        }));
        match dispatch_result {
            Ok(Ok(())) => {}
            Ok(Err(())) => {
                break;
            }
            Err(panic_payload) => {
                eprintln!(
                    "[kms] event loop dispatch PANIC caught — continuing. Payload: {:?}",
                    panic_payload
                );
                if let Some(s) = panic_payload.downcast_ref::<&str>() {
                    eprintln!("[kms] panic message: {}", s);
                }
                if let Some(s) = panic_payload.downcast_ref::<String>() {
                    eprintln!("[kms] panic message: {}", s);
                }
            }
        }

        // 2. Mark completed frames from VBlank notifications
        let mut completed_crtcs = vblank_crtcs.borrow_mut();
        let had_vblank = !completed_crtcs.is_empty();
        for crtc in completed_crtcs.drain(..) {
            if let Some((_, drm_output)) = drm_outputs.get_mut(&crtc) {
                drm_output.with_compositor(|compositor| {
                    let _ = compositor.frame_submitted();
                });
            }
        }
        drop(completed_crtcs);

        // 3. Deliver frame callbacks on vblank completion
        if had_vblank {
            data.state.send_frames(start_time.elapsed().as_millis() as u32);
            let _ = data.display.flush_clients();
        }

        // 4. Render frame if session is active
        if !session_paused.load(Ordering::SeqCst) {
            render_state.render_frame(
                &mut data,
                &mut drm_outputs,
                &mut renderer,
                &mut pointer_element,
                primary_output_size,
                primary_crtc_id,
                drm_ioctl_fd,
                wallpaper_buffer.as_ref(),
                start_time,
                start_ms,
                &last_input_ms,
                &total_input_seen,
            );
        } else {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    // 9. Clean shutdown and restoration of graphics settings
    println!("Cleaning up KMS outputs and restoring console state...");
    drop(drm_outputs);
    if let Ok(mut mgr) = output_manager.try_borrow_mut() {
        if let Err(e) = mgr.device_mut().reset_state() {
            eprintln!("Warning: failed to reset DRM state: {:?}", e);
        }
    }
    drop(output_manager);
    drop(gbm);
    drop(libinput_context);
    drop(session);
    println!("KMS backend exited cleanly. Console restored.");

    Ok(())
}

