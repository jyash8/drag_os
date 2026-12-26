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
        input::KeyState,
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
        drm::control::{connector, Device as DrmControlDevice, Mode as DrmControlMode, ModeTypeFlags},
        input::Libinput,
        rustix,
        rustix::fs::OFlags,
        wayland_server::Display,
    },
    utils::{DeviceFd, Logical, Physical, Point, Size, Transform, SERIAL_COUNTER},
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

// Session management: support both LibSeatSession (via seatd, /run/seatd.sock)
// and DirectSession fallback for standalone / unmanaged execution.
#[derive(Debug)]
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

#[derive(Debug)]
pub enum KmsSessionError {
    #[cfg(feature = "backend_session_libseat")]
    LibSeat(smithay::backend::session::libseat::Error),
    Direct,
}

impl smithay::backend::session::AsErrno for KmsSessionError {
    fn as_errno(&self) -> Option<i32> {
        match self {
            #[cfg(feature = "backend_session_libseat")]
            KmsSessionError::LibSeat(e) => e.as_errno(),
            KmsSessionError::Direct => None,
        }
    }
}

impl std::fmt::Display for KmsSessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(feature = "backend_session_libseat")]
            KmsSessionError::LibSeat(e) => write!(f, "LibSeat error: {:?}", e),
            KmsSessionError::Direct => write!(f, "DirectSession error"),
        }
    }
}

impl std::error::Error for KmsSessionError {}

#[derive(Debug)]
pub enum KmsSession {
    #[cfg(feature = "backend_session_libseat")]
    LibSeat(smithay::backend::session::libseat::LibSeatSession),
    Direct(DirectSession),
}

impl smithay::backend::session::Session for KmsSession {
    type Error = KmsSessionError;

    fn open(&mut self, path: &std::path::Path, flags: rustix::fs::OFlags) -> Result<std::os::unix::io::OwnedFd, Self::Error> {
        match self {
            #[cfg(feature = "backend_session_libseat")]
            KmsSession::LibSeat(s) => s.open(path, flags).map_err(KmsSessionError::LibSeat),
            KmsSession::Direct(s) => s.open(path, flags).map_err(|_| KmsSessionError::Direct),
        }
    }

    fn close(&mut self, fd: std::os::unix::io::OwnedFd) -> Result<(), Self::Error> {
        match self {
            #[cfg(feature = "backend_session_libseat")]
            KmsSession::LibSeat(s) => s.close(fd).map_err(KmsSessionError::LibSeat),
            KmsSession::Direct(s) => s.close(fd).map_err(|_| KmsSessionError::Direct),
        }
    }

    fn change_vt(&mut self, vt: i32) -> Result<(), Self::Error> {
        match self {
            #[cfg(feature = "backend_session_libseat")]
            KmsSession::LibSeat(s) => s.change_vt(vt).map_err(KmsSessionError::LibSeat),
            KmsSession::Direct(s) => s.change_vt(vt).map_err(|_| KmsSessionError::Direct),
        }
    }

    fn is_active(&self) -> bool {
        match self {
            #[cfg(feature = "backend_session_libseat")]
            KmsSession::LibSeat(s) => s.is_active(),
            KmsSession::Direct(s) => s.is_active(),
        }
    }

    fn seat(&self) -> String {
        match self {
            #[cfg(feature = "backend_session_libseat")]
            KmsSession::LibSeat(s) => s.seat(),
            KmsSession::Direct(s) => s.seat(),
        }
    }
}

/// Pick the mode to drive a connector with: PREFERRED (native) first.
/// Pinning 1280x800 when native differs makes the kernel blit a shorter FB
/// top-left into a taller GOP/scanout, leaving the bar floating above a
/// black gap. 1280x800 is only the fallback, then the first listed mode.
/// Used at startup and by the uevent-driven rescan (resolution changes).
fn choose_drm_mode(modes: &[DrmControlMode]) -> Option<DrmControlMode> {
    modes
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
}

pub fn run_kms(
    mut event_loop: EventLoop<'static, data::Data>,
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

    // 1. Session initialization: try LibSeatSession first (e.g. via /run/seatd.sock),
    // falling back to DirectSession if seatd is not running or fails.
    let (session, session_notifier): (Rc<RefCell<KmsSession>>, Option<smithay::backend::session::libseat::LibSeatSessionNotifier>) = {
        #[cfg(feature = "backend_session_libseat")]
        {
            match smithay::backend::session::libseat::LibSeatSession::new() {
                Ok((libseat_session, notifier)) => {
                    let seat_name = libseat_session.seat();
                    println!("KMS Session active (libseat) on seat: {}", seat_name);
                    (Rc::new(RefCell::new(KmsSession::LibSeat(libseat_session))), Some(notifier))
                }
                Err(err) => {
                    eprintln!("[kms] libseat failed ({:?}), falling back to direct session", err);
                    let direct = DirectSession;
                    let seat_name = direct.seat();
                    println!("KMS Session active (direct, no libseat) on seat: {}", seat_name);
                    (Rc::new(RefCell::new(KmsSession::Direct(direct))), None)
                }
            }
        }
        #[cfg(not(feature = "backend_session_libseat"))]
        {
            let direct = DirectSession;
            let seat_name = direct.seat();
            println!("KMS Session active (direct, no libseat) on seat: {}", seat_name);
            (Rc::new(RefCell::new(KmsSession::Direct(direct))), None)
        }
    };
    let seat_name = session.borrow().seat();
    let _ = session_notifier;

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

    // 3. Initialize Udev backend to monitor DRM devices (optional fallback)
    let udev_backend = UdevBackend::new(&seat_name).ok();

    // 4. Find primary GPU
    let primary_gpu_path = primary_gpu(&seat_name)
        .ok()
        .flatten()
        .or_else(|| all_gpus(&seat_name).ok()?.into_iter().next())
        .or_else(|| {
            let card0 = std::path::PathBuf::from("/dev/dri/card0");
            if card0.exists() {
                Some(card0)
            } else {
                None
            }
        })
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
    let (mut state, seat) = state::State::new(&dh, config.clone())?;
    state.wayland_display = socket_name.to_string_lossy().into_owned();
    let mut data = data::Data { display, state };
    crate::xwayland::start_xwayland(&event_loop.handle(), &data.display.handle(), &mut data.state);

    // R1 discriminator: MYWIMA_GBM_FLAGS selects the GBM allocation hints so
    // the scanout-vs-render question can be A/B'd without a source edit.
    // Default keeps the historical RENDERING|SCANOUT behaviour.
    let gbm_flags_env = std::env::var("MYWIMA_GBM_FLAGS").unwrap_or_default();
    let (gbm_flags, gbm_flags_desc) = match gbm_flags_env.as_str() {
        "render-only" => (GbmBufferFlags::RENDERING, "RENDERING (SCANOUT dropped)"),
        "scanout-only" => (GbmBufferFlags::SCANOUT, "SCANOUT (RENDERING dropped)"),
        _ => (
            GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
            "RENDERING|SCANOUT (default)",
        ),
    };
    eprintln!("[kms] GBM buffer flags: {} (MYWIMA_GBM_FLAGS={:?})", gbm_flags_desc, gbm_flags_env);
    let gbm_allocator = GbmAllocator::new(
        gbm.clone(),
        gbm_flags,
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
                if let Some(drm_mode) = choose_drm_mode(modes) {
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
                                drm_outputs.insert(crtc_handle, (output, drm_output, conn_handle));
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
    // Set by DRM uevents (and session activation); the main loop rescans
    // connector modes and reflows the layout when it sees this.
    let outputs_dirty = Arc::new(AtomicBool::new(false));
    let outputs_dirty_activate = outputs_dirty.clone();

    if let Some(notifier) = session_notifier {
        handle
            .insert_source(notifier, move |event, _, _| match event {
                SessionEvent::PauseSession => {
                    println!("Session paused (VT switched away).");
                    session_paused_clone.store(true, Ordering::SeqCst);
                    output_manager_session.borrow_mut().pause();
                    libinput_ctx_session.suspend();
                    libinput_suspended_pause.store(true, Ordering::SeqCst);
                }
                SessionEvent::ActivateSession => {
                    println!("Session activated (VT switched back).");
                    session_paused_clone.store(false, Ordering::SeqCst);
                    outputs_dirty_activate.store(true, Ordering::SeqCst);
                    if let Err(e) = output_manager_session.borrow_mut().activate(true) {
                        eprintln!("Failed to activate DRM device: {:?}", e);
                    }
                    if libinput_suspended_activate.swap(false, Ordering::SeqCst) {
                        if let Err(e) = libinput_ctx_session.resume() {
                            eprintln!("Failed to resume libinput: {:?}", e);
                        }
                    }
                }
            })
            .map_err(|e| anyhow::anyhow!("Failed to insert session source: {:?}", e.error))?;
    }

    if let Some(udev_src) = udev_backend {
        handle
            .insert_source(udev_src, |_, _, _| {})
            .map_err(|e| anyhow::anyhow!("Failed to insert udev source: {:?}", e.error))?;
    }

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
    // Ensure the dynamic linker finds staged system libs (libc, librt, ...) for
    // any child process: LD_LIBRARY_PATH is inherited by default from
    // std::process::Command, so set it system-wide for the whole mywima tree.
    unsafe { std::env::set_var("LD_LIBRARY_PATH", "/lib64:/usr/lib:/lib:/usr/lib64:/usr/lib/firefox"); }
    println!("[startup-env] LD_LIBRARY_PATH={:?}", std::env::var("LD_LIBRARY_PATH"));
    println!("[startup-env] PATH={:?}", std::env::var("PATH"));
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
            // Propagate the staged library search path so the dynamic linker
            // (ld-linux) finds libc, librt, libstdc++, etc. without
            // ld.so.cache. Inherited from draginit's daemon.env by default,
            // but make it explicit here since mywima build/boot sometimes run
            // with a restricted PATH.
            cmd.env("LD_LIBRARY_PATH", "/lib64:/usr/lib:/lib:/usr/lib64:/usr/lib/firefox");
            cmd.env("MOZ_ENABLE_WAYLAND", "1");
            cmd.env("QT_QPA_PLATFORM", "wayland;xcb");
            cmd.env("QT_WAYLAND_SHELL_INTEGRATION", "xdg-shell");
            cmd.env("GDK_BACKEND", "wayland,x11");
            cmd.env(
                "XDG_RUNTIME_DIR",
                std::env::var("XDG_RUNTIME_DIR")
                    .unwrap_or_else(|_| "/run/user/1000".into()),
            );

            // Autostart children are piped back through the compositor's own
            // stdout. A child's inherited stdout is a TtyDevice (VT cell buffer
            // only) and never reaches COM1, so without this its diagnostics —
            // WAYLAND_DEBUG, MOZ_LOG, loader errors — are invisible in the
            // serial log. See AGENTS.md §0a.
            cmd.stdout(std::process::Stdio::piped());
            cmd.stderr(std::process::Stdio::piped());

            println!("Autostarting: {}", expanded_cmd);
            match cmd.spawn() {
                Ok(mut child) => {
                    let pid = child.id();
                    println!("Autostarted {} pid {}", expanded_cmd, pid);
                    for (stream, name) in [
                        (
                            child.stdout.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
                            "out",
                        ),
                        (
                            child.stderr.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
                            "err",
                        ),
                    ] {
                        if let Some(stream) = stream {
                            let label = format!("{}[{}]", expanded_cmd, name);
                            std::thread::spawn(move || {
                                use std::io::BufRead;
                                let reader = std::io::BufReader::new(stream);
                                for line in reader.split(b'\n') {
                                    match line {
                                        Ok(bytes) => println!(
                                            "[{}] {}",
                                            label,
                                            String::from_utf8_lossy(&bytes)
                                        ),
                                        Err(_) => break,
                                    }
                                }
                            });
                        }
                    }
                    let label = expanded_cmd.clone();
                    std::thread::spawn(move || match child.wait() {
                        Ok(status) => println!("[autostart] {} exited: {:?}", label, status),
                        Err(err) => println!("[autostart] {} wait failed: {}", label, err),
                    });
                }
                Err(err) => eprintln!("Failed to autostart '{}': {}", expanded_cmd, err),
            }
        }
    }

    let last_input_lock: std::sync::Arc<std::sync::Mutex<u64>> = std::sync::Arc::new(std::sync::Mutex::new(0u64));
    let last_input_lock_clone = last_input_lock.clone();
    let total_input_count: std::sync::Arc<std::sync::Mutex<u64>> = std::sync::Arc::new(std::sync::Mutex::new(0u64));

    let input_context = std::rc::Rc::new(std::cell::RefCell::new(input::InputContext {
        seat: seat.clone(),
        primary_output_size,
        socket_name: socket_name.clone(),
        session: session.clone(),
        is_running: is_running.clone(),
        total_input_count: total_input_count.clone(),
        total_input_lock: last_input_lock.clone(),
    }));
    // Shared with the main loop's libinput drain below: libinput queues some
    // events without making its fd readable (DEVICE_ADDED after a resume), so
    // the queue has to be drained independently of the calloop source.
    let input_context_loop = input_context.clone();
    let mut libinput_context_loop = libinput_context.clone();

    // Drain events libinput has already queued but not signalled on its fd.
    //
    // libinput does NOT make its epoll fd readable for queued events like
    // DEVICE_ADDED (measured on Linux: poll(fd) times out and
    // libinput_dispatch() returns 0 while libinput_get_event() still yields
    // DEVICE_ADDED; the guest libinput watches only the evdev nodes and a
    // timerfd, no eventfd). calloop invokes a source only when its fd is
    // readable, so without this drain the initial device events strand until
    // unrelated device activity arrives -- devices never get configured and
    // the first real input is lost. Processing them here runs the exact same
    // handler the event loop would.
    // Only DEVICE_ADDED/REMOVED can strand (they are the events libinput
    // queues without a fd wake-up); key/pointer events always come with
    // evdev activity that makes the fd readable, so they stay on the loop.
    // Smithay's EventSource owns the full raw->InputEvent conversion and
    // needs a registered token, so the two device variants are rebuilt
    // here exactly as it does (backend/libinput/mod.rs:724-737).
    let _ = libinput_context.dispatch();
    let mut early_events = 0u32;
    while let Some(event) = libinput_context.next() {
        if let smithay::reexports::input::Event::Device(device_event) = event {
            match device_event {
                smithay::reexports::input::event::DeviceEvent::Added(added) => {
                    let device = smithay::reexports::input::event::EventTrait::device(&added);
                    input_context_loop.borrow_mut().process_event(
                        smithay::backend::input::InputEvent::DeviceAdded { device },
                        &mut data,
                    );
                    early_events += 1;
                }
                smithay::reexports::input::event::DeviceEvent::Removed(removed) => {
                    let device = smithay::reexports::input::event::EventTrait::device(&removed);
                    input_context_loop.borrow_mut().process_event(
                        smithay::backend::input::InputEvent::DeviceRemoved { device },
                        &mut data,
                    );
                    early_events += 1;
                }
                _ => {}
            }
        }
        if early_events >= 256 {
            break;
        }
    }
    if early_events > 0 {
        eprintln!("[mywima] input: drained {} early device event(s)", early_events);
    }

    handle
        .insert_source(libinput_backend, move |event, _, data| {
            input_context.borrow_mut().process_event(event, data);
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
    let outputs_dirty_uevent = outputs_dirty.clone();
    match uevent::uevent_socket() {
        Some(nl) => {
            // Register-then-recheck (same discipline as the kernel Input park
            // path): drain anything queued before we park in the loop, so a
            // boot-time add sitting in the queue isn't mistaken for hotplug.
            let (pre, _) = uevent::drain_uevents(&nl);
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
                let (n, drm_changed) = uevent::drain_uevents(fd);
                eprintln!("[input] uevent: {n} datagram(s), rescanning devices");
                if drm_changed {
                    outputs_dirty_uevent.store(true, Ordering::SeqCst);
                }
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
    // Typematic key repeat. Wayland clients do not repeat on their own: the
    // compositor owns repeat. The libinput callback records the held forwarded
    // key; this loop fires the repeats so nothing runs in the input path.
    let key_repeat_delay = Duration::from_millis(data.state.config.keyboard.repeat_delay_ms);
    let key_repeat_interval = Duration::from_millis(data.state.config.keyboard.repeat_rate_ms);
    // Input-priority (Linux-style): if rendering takes longer than this, drain
    // pending libinput events immediately instead of waiting for the next
    // dispatch timeout. Keeps input responsive during heavy GL scenes.
    const INPUT_PRIORITY_THRESHOLD: Duration = Duration::from_millis(8);
    let mut repeat_key = input::REPEAT_NONE;
    let mut repeat_due = std::time::Instant::now();
    let uptime_origin = std::time::Instant::now();
    while is_running.load(Ordering::SeqCst) {
        let loop_timeout = if !session_paused.load(Ordering::SeqCst) {
            Duration::from_millis(16)
        } else {
            Duration::from_millis(50)
        };
        let dispatch_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let t0 = std::time::Instant::now();
            // Drain libinput's userspace queue every iteration: DEVICE_ADDED
            // (queued at resume) never makes the epoll fd readable, so the
            // calloop source alone strands it. Skipped while the fd IS
            // readable so queued key/pointer events stay for the source
            // (only device events are converted here; narrow race accepted:
            // a key queued between the poll and the drain is dropped).
            {
                use std::os::fd::AsFd;
                let raw_fd = libinput_context_loop.as_fd().as_raw_fd();
                let mut pfd = libc::pollfd { fd: raw_fd, events: libc::POLLIN, revents: 0 };
                // SAFETY: one valid pollfd for the duration of the call.
                let readable = unsafe { libc::poll(&mut pfd, 1, 0) } > 0;
                if !readable {
                    let _ = libinput_context_loop.dispatch();
                    while let Some(event) = libinput_context_loop.next() {
                        if let smithay::reexports::input::Event::Device(device_event) = event {
                            match device_event {
                                smithay::reexports::input::event::DeviceEvent::Added(added) => {
                                    let device = smithay::reexports::input::event::EventTrait::device(&added);
                                    input_context_loop.borrow_mut().process_event(
                                        smithay::backend::input::InputEvent::DeviceAdded { device },
                                        &mut data,
                                    );
                                }
                                smithay::reexports::input::event::DeviceEvent::Removed(removed) => {
                                    let device = smithay::reexports::input::event::EventTrait::device(&removed);
                                    input_context_loop.borrow_mut().process_event(
                                        smithay::backend::input::InputEvent::DeviceRemoved { device },
                                        &mut data,
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            match event_loop.dispatch(Some(loop_timeout), &mut data) {
                Ok(()) => {}
                Err(e) => {
                    eprintln!("[kms] event loop dispatch error: {:?}", e);
                    return Err(());
                }
            }
            let dt = t0.elapsed();
            if dt.as_millis() > 50 {
                eprintln!("[kms] event_loop.dispatch took {}ms", dt.as_millis());
            }
            let t1 = std::time::Instant::now();
            match data.display.dispatch_clients(&mut data.state) {
                Ok(n) => {
                    static LAST_DISPATCH_SEC: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(0);
                    let now_sec = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    let prev = LAST_DISPATCH_SEC.swap(now_sec, std::sync::atomic::Ordering::Relaxed);
                    if n > 0 || prev != now_sec {
                        eprintln!("[kms] dispatch_clients: {n} requests dispatched (took {}ms)", t1.elapsed().as_millis());
                    }
                }
                Err(e) => eprintln!("[kms] dispatch_clients error: {:?} (took {}ms)", e, t1.elapsed().as_millis()),
            }
            let dt2 = t1.elapsed();
            if dt2.as_millis() > 50 {
                eprintln!("[kms] dispatch_clients took {}ms", dt2.as_millis());
            }
            if let Err(e) = data.display.flush_clients() {
                eprintln!("[kms] flush_clients error: {:?}", e);
            }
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

        // Synthesize repeats for a held, forwarded key. Suppressed while the
        // session is paused (VT switch) so a key held across a switch cannot
        // keep repeating into another VT.
        if !session_paused.load(Ordering::SeqCst) {
            let held = input::REPEAT_HELD_KEY.load(Ordering::SeqCst);
            let now = std::time::Instant::now();
            if held == input::REPEAT_NONE {
                repeat_key = input::REPEAT_NONE;
            } else if held != repeat_key {
                repeat_key = held;
                repeat_due = now + key_repeat_delay;
            } else if now >= repeat_due {
                if let Some(keyboard) = data.state.seat.get_keyboard() {
                    let serial = SERIAL_COUNTER.next_serial();
                    let time_ms = uptime_origin.elapsed().as_millis() as u32;
                    keyboard.input_forward(
                        &mut data.state,
                        smithay::input::keyboard::Keycode::new(held),
                        KeyState::Pressed,
                        serial,
                        time_ms,
                        false,
                    );
                }
                repeat_due = now + key_repeat_interval;
            }
        } else {
            // Release events are lost while libinput is suspended, so forget the
            // held key rather than repeat it forever on resume.
            input::REPEAT_HELD_KEY.store(input::REPEAT_NONE, Ordering::SeqCst);
            repeat_key = input::REPEAT_NONE;
        }

        // 2. Mark completed frames from VBlank notifications
        let mut completed_crtcs = vblank_crtcs.borrow_mut();
        let had_vblank = !completed_crtcs.is_empty();
        for crtc in completed_crtcs.drain(..) {
            if let Some((_, drm_output, _)) = drm_outputs.get_mut(&crtc) {
                drm_output.with_compositor(|compositor| {
                    let _ = compositor.frame_submitted();
                });
            }
        }
        drop(completed_crtcs);

        // 3. Deliver frame callbacks on vblank completion
        if had_vblank {
            data.state.send_frames(start_time.elapsed().as_millis() as u32);
            if let Err(e) = data.display.flush_clients() {
                eprintln!("[kms] flush_clients(vblank) error: {:?}", e);
            }
        }

        // 3b. Display rescan on DRM uevents: if a connector's mode changed
        // (resolution change, hotplug EDID change), switch the CRTC mode,
        // publish the new output mode to clients, and reflow the layout.
        // Skipped while paused (VT switched away, DRM master released);
        // the flag stays set and the rescan runs after activation.
        if outputs_dirty.load(Ordering::SeqCst) && !session_paused.load(Ordering::SeqCst) {
            outputs_dirty.store(false, Ordering::SeqCst);
            let mut layout_changed = false;
            for (crtc, (output, _drm_output, conn)) in drm_outputs.iter_mut() {
                let info = output_manager.borrow().device().get_connector(*conn, false);
                match info {
                    Ok(info) if info.state() == connector::State::Connected => {
                        if let Some(drm_mode) = choose_drm_mode(info.modes()) {
                            let (w, h) = drm_mode.size();
                            let cur_size = output.current_mode().map(|m| m.size);
                            if cur_size != Some((w as i32, h as i32).into()) {
                                let vrefresh = drm_mode.vrefresh();
                                match output_manager
                                    .borrow_mut()
                                    .use_mode(crtc, drm_mode, &mut renderer, &init_render_elements)
                                {
                                    Ok(()) => {
                                        let mode = Mode {
                                            size: (w as i32, h as i32).into(),
                                            refresh: (vrefresh * 1000) as i32,
                                        };
                                        output.change_current_state(
                                            Some(mode),
                                            Some(Transform::Normal),
                                            Some(smithay::output::Scale::Fractional(1.0)),
                                            Some((0, 0).into()),
                                        );
                                        output.set_preferred(mode);
                                        if u32::from(*crtc) == primary_crtc_id {
                                            primary_output_size = (w as i32, h as i32).into();
                                        }
                                        if let Some(flag) =
                                            output.user_data().get::<std::sync::atomic::AtomicBool>()
                                        {
                                            flag.store(true, Ordering::SeqCst);
                                        }
                                        layout_changed = true;
                                        eprintln!(
                                            "[kms] output {} mode changed to {}x{}@{}Hz — reflowing layout",
                                            output.name(), w, h, vrefresh
                                        );
                                    }
                                    Err(e) => {
                                        eprintln!("[kms] use_mode failed for {}: {:?}", output.name(), e);
                                    }
                                }
                            }
                        }
                    }
                    Ok(_) => {
                        // ponytail: full hot-unplug (destroy Output/DrmOutput,
                        // reallocate the CRTC) is out of scope for the
                        // single-output backend; keep the stale output mapped
                        // so the session stays alive on the remaining display.
                        eprintln!(
                            "[kms] connector {:?} disconnected (hot-unplug unsupported; output kept)",
                            conn
                        );
                    }
                    Err(e) => {
                        eprintln!("[kms] connector {:?} query failed: {:?}", conn, e);
                    }
                }
            }
            if layout_changed {
                data.state.workspaces.refresh_geometry(&mut data.state.space);
                data.state.clear_title_cache = true;
                data.state.render_requested = true;
            }
        }

        // 4. Render frame if session is active
        if !session_paused.load(Ordering::SeqCst) {
            let render_t0 = std::time::Instant::now();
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
            let render_dt = render_t0.elapsed();
            // Linux-style input priority: after a heavy render, immediately
            // drain any libinput events that arrived during render instead of
            // waiting for the next blocking dispatch timeout. A zero-timeout
            // poll is cheap when nothing arrived and bounds input latency to
            // one render cycle.
            if render_dt > INPUT_PRIORITY_THRESHOLD {
                let drain_t0 = std::time::Instant::now();
                if let Err(e) = event_loop.dispatch(Some(Duration::ZERO), &mut data) {
                    eprintln!("[kms] input-priority drain error: {:?}", e);
                }
                let drain_dt = drain_t0.elapsed();
                if drain_dt.as_millis() > 0 {
                    eprintln!(
                        "[kms] input-priority drain after {}ms render took {}ms",
                        render_dt.as_millis(),
                        drain_dt.as_millis()
                    );
                }
            }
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

