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
            compositor::{FrameFlags, PrimaryPlaneElement},
            exporter::gbm::GbmFramebufferExporter,
            output::{DrmOutputManager, DrmOutputRenderElements},
            DrmDevice, DrmDeviceFd, DrmEvent,
        },
        egl::{EGLContext, EGLDisplay},
        input::{
            AbsolutePositionEvent, Axis, ButtonState, DeviceCapability, Event, InputEvent, KeyState,
            KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent, PointerMotionEvent,
        },
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        renderer::{
            element::AsRenderElements,
            gles::{GlesRenderer, GlesTexture},
            utils::CommitCounter,
            ImportDma,
        },
        session::{
            Event as SessionEvent, Session,
        },
        udev::{all_gpus, primary_gpu, UdevBackend},
    },
    desktop::WindowSurfaceType,
    input::{
        keyboard::{FilterResult, keysyms},
        pointer::{AxisFrame, ButtonEvent, MotionEvent},
    },
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::{
        calloop::EventLoop,
        drm::control::{connector, Device as DrmControlDevice, ModeTypeFlags},
        input::Libinput,
        rustix,
        rustix::fs::OFlags,
        wayland_server::{Display, protocol::wl_surface::WlSurface},
    },
    utils::{DeviceFd, IsAlive, Logical, Physical, Point, Scale, SERIAL_COUNTER, Size, Transform},
    wayland::{
        compositor::with_states,
        dmabuf::DmabufFeedbackBuilder,
        shell::xdg::XdgToplevelSurfaceData,
    },
};

use smithay::input::pointer::{CursorIcon, CursorImageStatus};

use crate::{
    config::Config,
    data,
    element::{self, MyRenderElement, PointerElement},
    input::Action,
    renderer::compile_shaders,
    state,
};

/// True if the device is a touchpad.
///
/// libinput classifies a device as a touch device from its udev properties,
/// and the guest has no udev, so the classification is not available: the
/// device is recognised by its name instead. The kernel names the virtual
/// pointing device "dragos-usbtablet".
fn is_touchpad_device(name: &str) -> bool {
    let name = name.to_lowercase();
    name.contains("touch") || name.contains("tablet")
}

/// Send a button click to the pointer.
///
/// The touchpad support turns a tap into a click, but the tap never goes
/// through the input stack as a button event, so the press and the release
/// are synthesised here. The compositor's own hit testing (focus, the status
/// bar, the resize edges) is done for the position the tap happened at.
fn send_tap_click(
    state: &mut state::State,
    pointer: &smithay::input::pointer::PointerHandle<state::State>,
    button: crate::touchpad::TapButton,
    time: u32,
) {
    let serial = SERIAL_COUNTER.next_serial();
    let code = button.code();
    eprintln!(
        "[input] tap -> button 0x{:x} at ({:.0},{:.0})",
        code, state.pointer_location.x, state.pointer_location.y
    );

    // The same hit testing a real button press goes through.
    let layer_under = state
        .space
        .outputs()
        .next()
        .and_then(|output| {
            let map = smithay::desktop::layer_map_for_output(output);
            map.layer_under(smithay::wayland::shell::wlr_layer::Layer::Overlay, state.pointer_location)
                .or_else(|| {
                    map.layer_under(smithay::wayland::shell::wlr_layer::Layer::Top, state.pointer_location)
                })
                .or_else(|| {
                    map.layer_under(smithay::wayland::shell::wlr_layer::Layer::Bottom, state.pointer_location)
                })
                .cloned()
        });
    if let Some(window) = state
        .space
        .element_under(state.pointer_location)
        .map(|(w, _)| w.clone())
    {
        state.activate_window(&window);
    }
    let _ = layer_under;

    for press_state in [ButtonState::Pressed, ButtonState::Released] {
        pointer.button(
            state,
            &ButtonEvent {
                button: code as u32,
                state: press_state,
                serial,
                time,
            },
        );
    }
}

pub fn detect_resize_edge(
    window_loc: Point<i32, Logical>,
    window_size: Size<i32, Logical>,
    pointer_pos: Point<f64, Logical>,
    border_margin: i32,
    screen_bounds: Option<smithay::utils::Rectangle<i32, Logical>>,
) -> Option<crate::state::ResizeEdge> {
    let x = pointer_pos.x as i32;
    let y = pointer_pos.y as i32;

    let wx = window_loc.x;
    let wy = window_loc.y;
    let ww = window_size.w;
    let wh = window_size.h;

    if x < wx - border_margin
        || x > wx + ww + border_margin
        || y < wy - border_margin
        || y > wy + wh + border_margin
    {
        return None;
    }

    let mut on_left = x <= wx + border_margin;
    let mut on_right = x >= wx + ww - border_margin;
    let mut on_top = y <= wy + border_margin;
    let mut on_bottom = y >= wy + wh - border_margin;

    if let Some(bounds) = screen_bounds {
        let screen_thresh = border_margin * 2 + 10;
        if wx <= bounds.loc.x + screen_thresh {
            on_left = false;
        }
        if (wx + ww) >= (bounds.loc.x + bounds.size.w - screen_thresh) {
            on_right = false;
        }
        if wy <= bounds.loc.y + screen_thresh {
            on_top = false;
        }
        if (wy + wh) >= (bounds.loc.y + bounds.size.h - screen_thresh) {
            on_bottom = false;
        }
    }

    match (on_top, on_bottom, on_left, on_right) {
        (true, _, true, _) => Some(crate::state::ResizeEdge::TopLeft),
        (true, _, _, true) => Some(crate::state::ResizeEdge::TopRight),
        (_, true, true, _) => Some(crate::state::ResizeEdge::BottomLeft),
        (_, true, _, true) => Some(crate::state::ResizeEdge::BottomRight),
        (true, _, _, _) => Some(crate::state::ResizeEdge::Top),
        (_, true, _, _) => Some(crate::state::ResizeEdge::Bottom),
        (_, _, true, _) => Some(crate::state::ResizeEdge::Left),
        (_, _, _, true) => Some(crate::state::ResizeEdge::Right),
        _ => None,
    }
}

pub fn cursor_for_edge(edge: crate::state::ResizeEdge) -> CursorIcon {
    match edge {
        crate::state::ResizeEdge::Top => CursorIcon::NResize,
        crate::state::ResizeEdge::Bottom => CursorIcon::SResize,
        crate::state::ResizeEdge::Left => CursorIcon::WResize,
        crate::state::ResizeEdge::Right => CursorIcon::EResize,
        crate::state::ResizeEdge::TopLeft => CursorIcon::NwResize,
        crate::state::ResizeEdge::TopRight => CursorIcon::NeResize,
        crate::state::ResizeEdge::BottomLeft => CursorIcon::SwResize,
        crate::state::ResizeEdge::BottomRight => CursorIcon::SeResize,
    }
}

// ponytail: spawn repeat filter — prevents held-key typematic autorepeat
// from flooding spawns. Cleared on KeyState::Released.
static HELD_SPAWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

// Damage wire protocol (matches kernel DIRTYFB in drm-uapi; Linux ABI shapes).
const DRM_IOCTL_MODE_GETCRTC: libc::c_ulong = 0xC06864A1;
const DRM_IOCTL_MODE_DIRTYFB: libc::c_ulong = 0xC01864B1;
const DRM_FB_DIRTY_FULL: u32 = 0x1;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct DrmClipRect {
    x1: u16,
    y1: u16,
    x2: u16,
    y2: u16,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct DrmFbDirtyCmd {
    fb_id: u32,
    flags: u32,
    color: u32,
    num_clips: u32,
    clips_ptr: u64,
}

/// DrmModeCrtc mirror for GETCRTC (106 bytes incl. mode; must match kernel).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct CrtcReq {
    set_connectors_ptr: u64,
    count_connectors: u32,
    crtc_id: u32,
    fb_id: u32,
    x: u32,
    y: u32,
    gamma_size: u32,
    mode_valid: u32,
    mode: [u8; 70],
}

/// Send present damage for the next flip. Best-effort by design: any failure
/// falls back to a kernel full-frame transfer (today's behavior), so errors
/// are silent. `full` (damage unknown) sends the FULL flag to invalidate.
fn send_frame_damage(
    drm_fd: std::os::unix::io::RawFd,
    crtc_id: u32,
    full: bool,
    clips: &[DrmClipRect],
) {
    if !full && clips.is_empty() {
        return; // nothing changed that the kernel must transfer
    }
    debug_assert_eq!(std::mem::size_of::<CrtcReq>(), 106);
    let mut crtc = CrtcReq {
        set_connectors_ptr: 0,
        count_connectors: 0,
        crtc_id,
        fb_id: 0,
        x: 0,
        y: 0,
        gamma_size: 0,
        mode_valid: 0,
        mode: [0; 70],
    };
    let fb_id = unsafe {
        if libc::ioctl(drm_fd, DRM_IOCTL_MODE_GETCRTC, &mut crtc) < 0 {
            return;
        }
        crtc.fb_id
    };
    if fb_id == 0 {
        return;
    }
    let (flags, num, ptr) = if full {
        (DRM_FB_DIRTY_FULL, 0u32, 0u64)
    } else {
        (0u32, clips.len() as u32, clips.as_ptr() as u64)
    };
    let mut dirty = DrmFbDirtyCmd { fb_id, flags, color: 0, num_clips: num, clips_ptr: ptr };
    unsafe {
        libc::ioctl(drm_fd, DRM_IOCTL_MODE_DIRTYFB, &mut dirty);
    }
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
    struct DirectSession;
    impl smithay::backend::session::Session for DirectSession {
        type Error = ();
        fn open(&mut self, path: &std::path::Path, flags: rustix::fs::OFlags) -> Result<std::os::unix::io::OwnedFd, ()> {
            // ponytail: pass libinput's flags through (O_NONBLOCK especially);
            // opening blocking hangs device init on DragOS.
            rustix::fs::open(path, flags, rustix::fs::Mode::empty()).map_err(|_| ())
        }
        fn close(&mut self, _fd: std::os::unix::io::OwnedFd) -> Result<(), ()> { Ok(()) }
        fn change_vt(&mut self, _: i32) -> Result<(), ()> { Ok(()) }
        fn is_active(&self) -> bool { true }
        fn seat(&self) -> String { "seat0".to_string() }
    }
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
                            Some(_) => {
                                eprintln!("[mywima] input: added {}", node.display());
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
    let is_running_clone = is_running.clone();

    let seat_clone = seat.clone();
    let primary_output_size_copy = primary_output_size;
    let socket_name_clone = socket_name.clone();
    let session_input = session.clone();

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
            cmd.env("QT_QPA_PLATFORM", "wayland;xcb");
            cmd.env("QT_WAYLAND_SHELL_INTEGRATION", "xdg-shell");
            cmd.env("GDK_BACKEND", "wayland,x11");
            cmd.env(
                "XDG_RUNTIME_DIR",
                std::env::var("XDG_RUNTIME_DIR")
                    .unwrap_or_else(|_| "/run/user/1000".into()),
            );
            println!("Autostarting: {}", expanded_cmd);
            match cmd.spawn() {
                Ok(child) => println!("Autostarted {} pid {}", expanded_cmd, child.id()),
                Err(err) => eprintln!("Failed to autostart '{}': {}", expanded_cmd, err),
            }
        }
    }

    let last_input_lock: std::sync::Arc<std::sync::Mutex<u64>> = std::sync::Arc::new(std::sync::Mutex::new(0u64));
    let last_input_lock_clone = last_input_lock.clone();

    let total_input_lock = last_input_lock.clone();
    let total_input_count: std::sync::Arc<std::sync::Mutex<u64>> = std::sync::Arc::new(std::sync::Mutex::new(0u64));
    let total_input_count_clone = total_input_count.clone();
    handle
        .insert_source(libinput_backend, move |event, _, data| {
            // ponytail: TEMP-DIAG count every callback so heartbeat tells
            // "backend dead" (total stuck) from "stream empty" (total grows).
            *total_input_count_clone.lock().unwrap() += 1;
            let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
            if !matches!(event, InputEvent::DeviceAdded { .. } | InputEvent::DeviceRemoved { .. }) {
                *total_input_lock.lock().unwrap() = now_ms;
            }
            match event {
                InputEvent::Keyboard { event } => {
                    // ponytail: TEMP-DIAG key trace (mirrors the PointerMotion
                    // one) — proves keys reach the compositor and shows codes.
                    eprintln!("[input] Key code={:?} state={:?}", event.key_code(), event.state());
                    let serial = SERIAL_COUNTER.next_serial();
                    let time = Event::time_msec(&event);
                    let press_state = event.state();
                    if press_state == KeyState::Released {
                        HELD_SPAWN.store(false, std::sync::atomic::Ordering::SeqCst);
                    }
                    let action = seat_clone.get_keyboard().unwrap().input::<Action, _>(
                        &mut data.state,
                        event.key_code(),
                        press_state,
                        serial,
                        time,
                        |state, modifiers, handle| {
                            let keysym = handle.modified_sym();

                            if press_state == KeyState::Pressed {
                                if let Some(action) = crate::input::find_custom_action(&state.config.binds, modifiers, keysym) {
                                    return FilterResult::Intercept(action);
                                }

                                let raw = keysym.raw();
                                // ponytail: TEMP-DIAG keysym trace — shows what
                                // Super+T resolves to (modifiers + raw keysym).
                                eprintln!("[input] keysym raw={} mods=ctrl:{} alt:{} shift:{} logo:{}",
                                    raw, modifiers.ctrl, modifiers.alt, modifiers.shift, modifiers.logo);

                                // 1. Linux Virtual Terminal Switching (Ctrl + Alt + F1..F12 or Ctrl + Alt + 1..9)
                                if modifiers.ctrl && modifiers.alt {
                                    // Escape hatch: Ctrl+Alt+Q (and Ctrl+Alt+Backspace)
                                    // quit the compositor.
                                    //
                                    // The existing exit bindings are all Super-based
                                    // (Super+Shift+Q, Super+Escape, Super+Backspace).
                                    // Super is the least reliable key to depend on
                                    // when the compositor is not working: if the
                                    // Logo mapping is wrong, or the keyboard lacks
                                    // one, there is no way out at all -- and mywima
                                    // grabs input, so the user is stuck staring at
                                    // it. Ctrl+Alt needs no mapping and is not
                                    // claimed by any VT-switch binding.
                                    if raw == keysyms::KEY_q || raw == keysyms::KEY_Q {
                                        eprintln!("[input] shortcut Ctrl+Alt+Q -> quit");
                                        return FilterResult::Intercept(Action::Quit);
                                    }
                                    if raw == keysyms::KEY_BackSpace {
                                        eprintln!("[input] shortcut Ctrl+Alt+Backspace -> quit");
                                        return FilterResult::Intercept(Action::Quit);
                                    }
                                    // ponytail: Ctrl+Alt+T spawns the terminal
                                    // (matches Linux muscle memory alongside Super+T).
                                    if raw == keysyms::KEY_t || raw == keysyms::KEY_T {
                                        eprintln!("[input] shortcut Ctrl+Alt+T -> terminal");
                                        return FilterResult::Intercept(Action::Spawn(
                                            state.config.terminal.clone(),
                                        ));
                                    }
                                    if (keysyms::KEY_F1..=keysyms::KEY_F12).contains(&raw) {
                                        let vt = (raw - keysyms::KEY_F1 + 1) as i32;
                                        return FilterResult::Intercept(Action::ChangeVt(vt));
                                    }
                                    if (keysyms::KEY_1..=keysyms::KEY_9).contains(&raw) {
                                        let vt = (raw - keysyms::KEY_1 + 1) as i32;
                                        return FilterResult::Intercept(Action::ChangeVt(vt));
                                    }
                                    if raw == keysyms::KEY_BackSpace
                                        || raw == keysyms::KEY_Escape
                                        || raw == keysyms::KEY_q
                                        || raw == keysyms::KEY_Q
                                    {
                                        return FilterResult::Intercept(Action::Quit);
                                    }
                                }

                                // 2. Close Window (Super + Shift + C, Super + C, or Super + Z)
                                if (raw == keysyms::KEY_c || raw == keysyms::KEY_C || raw == keysyms::KEY_z || raw == keysyms::KEY_Z)
                                    && (state.config.workspace_move_window_modifier == modifiers
                                        || state.config.workspace_modifier == modifiers)
                                {
                                    return FilterResult::Intercept(Action::CloseWindow);
                                }

                                // 3. Window Swapping (Super + Shift + J / Super + Shift + K)
                                if (raw == keysyms::KEY_j || raw == keysyms::KEY_J)
                                    && state.config.workspace_move_window_modifier == modifiers
                                {
                                    return FilterResult::Intercept(Action::SwapNext);
                                }
                                if (raw == keysyms::KEY_k || raw == keysyms::KEY_K)
                                    && state.config.workspace_move_window_modifier == modifiers
                                {
                                    return FilterResult::Intercept(Action::SwapPrev);
                                }

                                // 4. Focus Navigation (Super + J / Super + K)
                                if (raw == keysyms::KEY_j || raw == keysyms::KEY_J)
                                    && state.config.workspace_modifier == modifiers
                                {
                                    return FilterResult::Intercept(Action::FocusNext);
                                }
                                if (raw == keysyms::KEY_k || raw == keysyms::KEY_K)
                                    && state.config.workspace_modifier == modifiers
                                {
                                    return FilterResult::Intercept(Action::FocusPrev);
                                }

                                // 5. Fullscreen Toggle (Super + F)
                                if (raw == keysyms::KEY_f || raw == keysyms::KEY_F)
                                    && state.config.workspace_modifier == modifiers
                                {
                                    return FilterResult::Intercept(Action::ToggleFullscreen);
                                }

                                // 6. Compositor exit shortcuts (Super + Shift + Q, Super + Escape, Super + Backspace)
                                if (raw == keysyms::KEY_q || raw == keysyms::KEY_Q)
                                    && (state.config.workspace_move_window_modifier == modifiers
                                        || state.config.workspace_modifier == modifiers)
                                {
                                    return FilterResult::Intercept(Action::Quit);
                                }
                                if raw == keysyms::KEY_Escape
                                    && (state.config.workspace_modifier == modifiers
                                        || state.config.workspace_move_window_modifier == modifiers)
                                {
                                    return FilterResult::Intercept(Action::Quit);
                                }
                                if raw == keysyms::KEY_BackSpace
                                    && (state.config.workspace_modifier == modifiers
                                        || state.config.workspace_move_window_modifier == modifiers)
                                {
                                    return FilterResult::Intercept(Action::Quit);
                                }

                                // 7. Spawn Terminal (Super + T or Super + Return)
                                if (raw == keysyms::KEY_t || raw == keysyms::KEY_T || raw == keysyms::KEY_Return)
                                    && state.config.workspace_modifier == modifiers
                                {
                                    return FilterResult::Intercept(Action::Spawn(
                                        state.config.terminal.clone(),
                                    ));
                                }

                                // 8b. Float/Tile toggle (Super + Space)
                                if raw == keysyms::KEY_space
                                    && state.config.workspace_modifier == modifiers
                                {
                                    return FilterResult::Intercept(Action::ToggleFloat);
                                }

                                // 8. App Launcher (Super + A -> fuzzel)
                                if (raw == keysyms::KEY_a || raw == keysyms::KEY_A)
                                    && state.config.workspace_modifier == modifiers
                                {
                                    return FilterResult::Intercept(Action::Spawn(
                                        "fuzzel".to_string(),
                                    ));
                                }

                                // 8. Workspace Management (Super + 1..9, Super + Shift + 1..9)
                                if (keysyms::KEY_1..=keysyms::KEY_9).contains(&raw) {
                                    let ws_idx = (raw - keysyms::KEY_1) as usize;
                                    if state.config.workspace_move_window_modifier == modifiers {
                                        return FilterResult::Intercept(
                                            Action::WindowSetWorkspace(ws_idx),
                                        );
                                    }
                                    if state.config.workspace_modifier == modifiers {
                                        return FilterResult::Intercept(
                                            Action::WorkspaceSetActive(ws_idx),
                                        );
                                    }
                                }
                            }

                            FilterResult::Forward
                        },
                    );

                    if let Some(action) = action {
                        // ponytail: TEMP-DIAG log every intercepted shortcut.
                        eprintln!("[input] shortcut -> {action:?}");
                        match action {
                            Action::WorkspaceSetActive(workspace) => {
                                data.state
                                    .workspaces
                                    .set_active(workspace, &mut data.state.space);
                                if let Some(w) = data.state.workspaces.get_active_window() {
                                    data.state.activate_window(&w);
                                } else {
                                    let serial = SERIAL_COUNTER.next_serial();
                                    if let Some(keyboard) = seat_clone.get_keyboard() {
                                        keyboard.set_focus(&mut data.state, Option::<WlSurface>::None, serial);
                                    }
                                }
                            }
                            Action::WindowSetWorkspace(workspace) => {
                                data.state
                                    .workspaces
                                    .move_window(workspace, &mut data.state.space);
                                if let Some(w) = data.state.workspaces.get_active_window() {
                                    data.state.activate_window(&w);
                                } else {
                                    let serial = SERIAL_COUNTER.next_serial();
                                    if let Some(keyboard) = seat_clone.get_keyboard() {
                                        keyboard.set_focus(&mut data.state, Option::<WlSurface>::None, serial);
                                    }
                                }
                            }
                            Action::CloseWindow => {
                                data.state.workspaces.close_active_window();
                            }
                            Action::ToggleFullscreen => {
                                data.state.workspaces.toggle_fullscreen(&mut data.state.space);
                            }
                            Action::ToggleFloat => {
                                if let Some(window) =
                                    data.state.workspaces.get_active_window()
                                {
                                    data.state.workspaces.toggle_float(
                                        data.state.workspaces.active(),
                                        &window,
                                        &mut data.state.space,
                                    );
                                }
                            }
                            Action::FocusNext => {
                                if let Some(w) = data.state.workspaces.focus_next() {
                                    data.state.activate_window(&w);
                                }
                            }
                            Action::FocusPrev => {
                                if let Some(w) = data.state.workspaces.focus_prev() {
                                    data.state.activate_window(&w);
                                }
                            }
                            Action::FocusDirection(dir) => {
                                if let Some(w) = data.state.workspaces.focus_direction(dir, &data.state.space) {
                                    data.state.activate_window(&w);
                                }
                            }
                            Action::SwapNext => {
                                data.state.workspaces.swap_next(&mut data.state.space);
                                if let Some(w) = data.state.workspaces.get_active_window() {
                                    data.state.activate_window(&w);
                                }
                            }
                            Action::SwapPrev => {
                                data.state.workspaces.swap_prev(&mut data.state.space);
                                if let Some(w) = data.state.workspaces.get_active_window() {
                                    data.state.activate_window(&w);
                                }
                            }
                            Action::SwapDirection(dir) => {
                                data.state.workspaces.swap_direction(dir, &mut data.state.space);
                                if let Some(w) = data.state.workspaces.get_active_window() {
                                    data.state.activate_window(&w);
                                }
                            }
                            Action::Spawn(command_str) => {
                                // Filter typematic autorepeat while key is held down.
                                // KeyState::Released resets HELD_SPAWN so every new press spawns immediately.
                                if HELD_SPAWN.swap(true, std::sync::atomic::Ordering::SeqCst) {
                                    eprintln!("[spawn] filtered autorepeat ({command_str})");
                                    return;
                                }
                                println!(
                                    "Launching {} on WAYLAND_DISPLAY={:?}",
                                    command_str, socket_name_clone
                                );
                                let mut parts = command_str.split_whitespace();
                                if let Some(bin) = parts.next() {
                                    if bin == "fuzzel" {
                                        let is_open = data.state.space.outputs().next().map(|output| {
                                            let map = smithay::desktop::layer_map_for_output(output);
                                            map.layers().any(|l| l.namespace() == "fuzzel" || l.namespace() == "launcher")
                                        }).unwrap_or(false);

                                        if is_open {
                                            let _ = std::process::Command::new("pkill").arg("-x").arg("fuzzel").status();
                                            return;
                                        }
                                    }

                                    let mut cmd = std::process::Command::new(bin);
                                    for arg in parts {
                                        cmd.arg(arg);
                                    }
                                    if bin == "kitty" {
                                        cmd.arg("--single-instance=false");
                                    }
                                    cmd.env("WAYLAND_DISPLAY", &socket_name_clone);
                                    cmd.env("QT_QPA_PLATFORM", "wayland;xcb");
                                    cmd.env("QT_WAYLAND_SHELL_INTEGRATION", "xdg-shell");
                                    cmd.env("GDK_BACKEND", "wayland,x11");
                                    cmd.env(
                                        "XDG_RUNTIME_DIR",
                                        std::env::var("XDG_RUNTIME_DIR")
                                            .unwrap_or_else(|_| "/run/user/1000".into()),
                                    );
                                    if let Err(err) = cmd.spawn() {
                                        eprintln!("Failed to spawn {}: {}", command_str, err);
                                    }
                                }
                            }
                            Action::ChangeVt(vt) => {
                                println!("Switching to VT {}...", vt);
                                if let Err(err) = session_input.borrow_mut().change_vt(vt) {
                                    eprintln!("Failed to switch to VT {}: {:?}", vt, err);
                                }
                            }
                            Action::Quit => {
                                println!("Exiting compositor upon user request...");
                                is_running_clone.store(false, Ordering::SeqCst);
                            }
                        }
                    }
                }

                InputEvent::PointerButton { event, .. } => {
                    // ponytail: TEMP-DIAG button trace (mirrors motion/keys).
                    eprintln!(
                        "[input] Button code={} state={:?} at=({:.0},{:.0}) device={:?}",
                        event.button_code(),
                        event.state(),
                        data.state.pointer_location.x,
                        data.state.pointer_location.y,
                        event.device().name()
                    );
                    let pointer = seat_clone.get_pointer().unwrap();
                    let keyboard = seat_clone.get_keyboard().unwrap();
                    let serial = SERIAL_COUNTER.next_serial();
                    let button = event.button_code();
                    let button_state = event.state();

                    // A touchpad does not click: it taps. One tap is a left
                    // click, two a right click and three a middle click.
                    //
                    // Only a device that reports *touches* goes through the
                    // tap detector (see the TouchDown/TouchUp arms below).
                    // A device that reports buttons is a mouse: libinput does
                    // not deliver the button release for the guest's pointing
                    // device -- it classifies a device from the udev
                    // properties, and the guest has no udev -- so a tap built
                    // from button events could never complete, and swallowing
                    // the press would leave the guest without a left click at
                    // all.

                    if ButtonState::Pressed == button_state {
                        let modifiers = keyboard.modifier_state();
                        let is_super_held = data.state.config.workspace_modifier == &modifiers
                            || data.state.config.workspace_move_window_modifier == &modifiers;

                        // Status bar hit detection (Terminal button at bottom-left)
                        let ptr_loc = data.state.pointer_location;
                        let out_h = primary_output_size.h;
                        let btn_y_min = (out_h - 25) as f64;
                        let btn_y_max = (out_h - 5) as f64;
                        if button == 0x110 && ptr_loc.x >= 10.0 && ptr_loc.x <= 100.0 && ptr_loc.y >= btn_y_min && ptr_loc.y <= btn_y_max {
                            eprintln!("[input] Status bar click -> terminal");
                            let _ = std::process::Command::new(&data.state.config.terminal).spawn();
                            return;
                        }

                        // Check if pointer hit a server-side window titlebar or close button
                        let mut dec_hit = None;
                        for window in data.state.space.elements() {
                            if !window.alive() {
                                continue;
                            }
                            if !data.state.workspaces.is_ssd(window) {
                                continue;
                            }
                            if let Some(loc) = data.state.space.element_location(window) {
                                let geo = window.geometry();
                                let w = geo.size.w.max(60);
                                let max_tb_x = (primary_output_size.w - w).max(0);
                                let max_tb_y = (primary_output_size.h - 30).max(0);
                                let tb_x = loc.x.clamp(0, max_tb_x);
                                let tb_y = (loc.y - 30).clamp(0, max_tb_y);
                                let w = w.min((primary_output_size.w - tb_x).max(1));
                                let btn_w = 30;
                                let btn_x = tb_x + w - btn_w;

                                let px = data.state.pointer_location.x as i32;
                                let py = data.state.pointer_location.y as i32;
                                if py >= tb_y && py < tb_y + 30 && px >= tb_x && px < tb_x + w {
                                    let is_close = px >= btn_x && px < btn_x + btn_w;
                                    dec_hit = Some((window.clone(), loc, is_close));
                                    break;
                                }
                            }
                        }

                        if let Some((window, loc, is_close)) = dec_hit {
                            if button == 0x110 {
                                if is_close {
                                    if let Some(toplevel) = window.toplevel() {
                                        toplevel.send_close();
                                    }
                                } else {
                                    data.state.activate_window(&window);
                                    let was_tiled = data.state.workspaces.is_window_tiled(&window);
                                    data.state.grab_mode = Some(crate::state::GrabMode::Move {
                                        window,
                                        initial_window_location: loc,
                                        initial_pointer_location: data.state.pointer_location,
                                        was_tiled,
                                    });
                                }
                                return;
                            }
                        }

                        let layer_under = data.state.space.outputs().next().and_then(|output| {
                            let map = smithay::desktop::layer_map_for_output(output);
                            map.layer_under(smithay::wayland::shell::wlr_layer::Layer::Overlay, data.state.pointer_location)
                                .or_else(|| map.layer_under(smithay::wayland::shell::wlr_layer::Layer::Top, data.state.pointer_location))
                                .or_else(|| map.layer_under(smithay::wayland::shell::wlr_layer::Layer::Bottom, data.state.pointer_location))
                                .cloned()
                        });

                        let under = data
                            .state
                            .space
                            .element_under(data.state.pointer_location)
                            .map(|(w, l)| (w.clone(), l));

                        if let Some(ref layer) = layer_under {
                            if layer.can_receive_keyboard_focus() {
                                keyboard.set_focus(&mut data.state, Some(layer.wl_surface().clone()), serial);
                            }
                        } else if let Some((window, loc)) = under {
                            data.state.activate_window(&window);

                            let screen_bounds = data.state.space.outputs().next().and_then(|o| data.state.space.output_geometry(o)).map(|mut geo| {
                                geo.size.h = geo.size.h.saturating_sub(30);
                                geo
                            });
                            let edge = detect_resize_edge(
                                loc,
                                window.geometry().size,
                                data.state.pointer_location,
                                8,
                                screen_bounds,
                            );

                            // 1. Direct Edge Click Resize (button == 0x110 = Left Click)
                            if let Some(edge) = edge {
                                if button == 0x110 {
                                    let was_tiled = data.state.workspaces.is_window_tiled(&window);
                                    let geo = window.geometry();
                                    data.state.grab_mode = Some(crate::state::GrabMode::EdgeResize {
                                        window,
                                        edge,
                                        initial_window_location: loc,
                                        initial_window_size: geo.size,
                                        initial_pointer_location: data.state.pointer_location,
                                        was_tiled,
                                    });
                                    return;
                                }
                            }

                            // 2. Super + Click Move or Resize
                            if is_super_held {
                                // Super + Left Button (0x110 / 272): Move Grab
                                if button == 0x110 {
                                    let was_tiled = data.state.workspaces.is_window_tiled(&window);
                                    data.state.grab_mode = Some(crate::state::GrabMode::Move {
                                        window,
                                        initial_window_location: loc,
                                        initial_pointer_location: data.state.pointer_location,
                                        was_tiled,
                                    });
                                    return;
                                }
                                // Super + Right Button (0x111 / 273): Resize Grab
                                if button == 0x111 {
                                    let was_tiled = data.state.workspaces.is_window_tiled(&window);
                                    let geo = window.geometry();
                                    data.state.grab_mode = Some(crate::state::GrabMode::Resize {
                                        window,
                                        initial_window_size: geo.size,
                                        initial_pointer_location: data.state.pointer_location,
                                        was_tiled,
                                    });
                                    return;
                                }
                            }
                        } else {
                            data.state.space.elements().for_each(|w| {
                                w.set_activated(false);
                                if let Some(toplevel) = w.toplevel() {
                                    toplevel.send_configure();
                                }
                            });
                            keyboard.set_focus(&mut data.state, Option::<WlSurface>::None, serial);
                        }
                    } else if ButtonState::Released == button_state {
                        // End any in-progress grab, but still deliver the
                        // button-release to the pointer so the compositor (and
                        // clients) see the button go up. Swallowing it left the
                        // pointer stuck in "pressed" state and broke all input.
                        if let Some(grab) = data.state.grab_mode.take() {
                            match grab {
                                crate::state::GrabMode::Move { window, was_tiled, .. } => {
                                    if was_tiled {
                                        data.state.workspaces.refresh_geometry(&mut data.state.space);
                                        data.state.render_requested = true;
                                    } else if let Some(loc) = data.state.space.element_location(&window) {
                                        data.state.workspaces.record_floating_pos(
                                            data.state.workspaces.active(),
                                            &window,
                                            (loc.x, loc.y),
                                        );
                                    }
                                }
                                crate::state::GrabMode::Resize { was_tiled, .. } | crate::state::GrabMode::EdgeResize { was_tiled, .. } => {
                                    if was_tiled {
                                        data.state.workspaces.refresh_geometry(&mut data.state.space);
                                        data.state.render_requested = true;
                                    }
                                }
                            }
                        }
                    }

                    pointer.button(
                        &mut data.state,
                        &ButtonEvent {
                            button,
                            state: button_state,
                            serial,
                            time: event.time_msec(),
                        },
                    );
                }

                // Touchpad support: a tap is a touch that goes down and up
                // again quickly; one tap is a left click, two a right click
                // and three a middle click. The finger also drives the
                // pointer, so the cursor follows it.
                InputEvent::TouchDown { event } => {
                    let logical_size = Size::<i32, Logical>::from((
                        primary_output_size_copy.w,
                        primary_output_size_copy.h,
                    ));
                    let pos = event.position_transformed(logical_size);
                    data.state.pointer_location = pos;
                    data.state
                        .touch_taps
                        .touch_down(std::time::Instant::now(), (pos.x, pos.y));
                }
                InputEvent::TouchMotion { event } => {
                    let logical_size = Size::<i32, Logical>::from((
                        primary_output_size_copy.w,
                        primary_output_size_copy.h,
                    ));
                    let pos = event.position_transformed(logical_size);
                    data.state.pointer_location = pos;
                    data.state.touch_taps.touch_motion((pos.x, pos.y));
                }
                InputEvent::TouchUp { event } => {
                    if let Some(button) = data
                        .state
                        .touch_taps
                        .touch_up(std::time::Instant::now())
                    {
                        let pointer = seat_clone.get_pointer().unwrap();
                        send_tap_click(&mut data.state, &pointer, button, event.time_msec());
                    }
                }
                InputEvent::TouchCancel { .. } => {
                    data.state.touch_taps.touch_cancel();
                }

                InputEvent::PointerMotion { event, .. } => {
//                    eprintln!(
//                        "[input] Pointer rel delta=({:.1},{:.1})",
//                        event.delta_x(),
//                        event.delta_y()
//                    );
                    let mut pointer_location = data.state.pointer_location;
                    pointer_location.x += event.delta_x();
                    pointer_location.y += event.delta_y();

                    // Clamp to output bounds
                    pointer_location.x = pointer_location
                        .x
                        .max(0.0)
                        .min(primary_output_size_copy.w as f64);
                    pointer_location.y = pointer_location
                        .y
                        .max(0.0)
                        .min(primary_output_size_copy.h as f64);

                    data.state.pointer_location = pointer_location;

                    if let Some(ref grab) = data.state.grab_mode {
                        match grab {
                            crate::state::GrabMode::Move {
                                window,
                                initial_window_location,
                                initial_pointer_location,
                                was_tiled: _,
                            } => {
                                // ponytail: clamp so the window can never leave
                                // the output bounds on any side (an unclamped drag
                                // lets the right/bottom edges run off-screen).
                                let delta_x = (pointer_location.x - initial_pointer_location.x) as i32;
                                let delta_y = (pointer_location.y - initial_pointer_location.y) as i32;
                                let geo = window.geometry().size;
                                let nx = (initial_window_location.x + delta_x)
                                    .clamp(0, primary_output_size_copy.w.saturating_sub(geo.w).max(0));
                                let ny = (initial_window_location.y + delta_y)
                                    .clamp(30, (primary_output_size_copy.h - 30).saturating_sub(geo.h).max(30));
                                data.state.space.map_element(window.clone(), (nx, ny), false);
                            }
                            crate::state::GrabMode::Resize {
                                window,
                                initial_window_size,
                                initial_pointer_location,
                                was_tiled: _,
                            } => {
                                let delta_x = (pointer_location.x - initial_pointer_location.x) as i32;
                                let delta_y = (pointer_location.y - initial_pointer_location.y) as i32;
                                // Keep the window inside the output: an
                                // unbounded resize lets the user drag a window
                                // past the right/bottom edge, where it is
                                // drawn off-screen.
                                let new_w = (initial_window_size.w + delta_x)
                                    .max(100)
                                    .min(primary_output_size_copy.w);
                                let new_h = (initial_window_size.h + delta_y)
                                    .max(100)
                                    .min(primary_output_size_copy.h);
                                if let Some(toplevel) = window.toplevel() {
                                    toplevel.with_pending_state(|s| {
                                        s.size = Some((new_w, new_h).into());
                                    });
                                    toplevel.send_configure();
                                }
                            }
                            crate::state::GrabMode::EdgeResize {
                                window,
                                edge,
                                initial_window_location,
                                initial_window_size,
                                initial_pointer_location,
                                was_tiled: _,
                            } => {
                                let delta_x = (pointer_location.x - initial_pointer_location.x) as i32;
                                let delta_y = (pointer_location.y - initial_pointer_location.y) as i32;

                                // Resize in terms of the *fixed* edge: dragging
                                // the left/top edge keeps the right/bottom edge
                                // where it was. Every moving edge is clamped
                                // against the output bounds and against the
                                // 100px minimum size, so an edge resize can
                                // never push a window off-screen.
                                let out_w = primary_output_size_copy.w;
                                let out_h = primary_output_size_copy.h;
                                let x0 = initial_window_location.x;
                                let y0 = initial_window_location.y;
                                let right = x0 + initial_window_size.w;
                                let bottom = y0 + initial_window_size.h;

                                let move_left = |d: i32| (x0 + d).clamp(0, (right - 100).max(0));
                                let move_right = |d: i32| {
                                    let lo = (x0 + 100).min(out_w);
                                    (right - d).clamp(lo, out_w)
                                };
                                let move_top = |d: i32| (y0 + d).clamp(0, (bottom - 100).max(0));
                                let move_bottom = |d: i32| {
                                    let lo = (y0 + 100).min(out_h);
                                    (bottom - d).clamp(lo, out_h)
                                };

                                let mut new_x = x0;
                                let mut new_y = y0;
                                let mut new_w = initial_window_size.w;
                                let mut new_h = initial_window_size.h;

                                match edge {
                                    crate::state::ResizeEdge::Right => {
                                        new_w = move_right(delta_x);
                                    }
                                    crate::state::ResizeEdge::Left => {
                                        new_x = move_left(delta_x);
                                        new_w = right - new_x;
                                    }
                                    crate::state::ResizeEdge::Bottom => {
                                        new_h = move_bottom(delta_y);
                                    }
                                    crate::state::ResizeEdge::Top => {
                                        new_y = move_top(delta_y);
                                        new_h = bottom - new_y;
                                    }
                                    crate::state::ResizeEdge::BottomRight => {
                                        new_w = move_right(delta_x);
                                        new_h = move_bottom(delta_y);
                                    }
                                    crate::state::ResizeEdge::BottomLeft => {
                                        new_x = move_left(delta_x);
                                        new_w = right - new_x;
                                        new_h = move_bottom(delta_y);
                                    }
                                    crate::state::ResizeEdge::TopRight => {
                                        new_w = move_right(delta_x);
                                        new_y = move_top(delta_y);
                                        new_h = bottom - new_y;
                                    }
                                    crate::state::ResizeEdge::TopLeft => {
                                        new_x = move_left(delta_x);
                                        new_w = right - new_x;
                                        new_y = move_top(delta_y);
                                        new_h = bottom - new_y;
                                    }
                                }

                                // Final safety net: the whole window has to
                                // stay inside the output.
                                new_x = new_x.clamp(0, (out_w - new_w).max(0));
                                new_y = new_y.clamp(0, (out_h - new_h).max(0));

                                data.state.space.map_element(window.clone(), (new_x, new_y), false);
                                if let Some(toplevel) = window.toplevel() {
                                    toplevel.with_pending_state(|s| {
                                        s.size = Some((new_w, new_h).into());
                                    });
                                    toplevel.send_configure();
                                }
                            }
                        }
                        let pointer = seat_clone.get_pointer().unwrap();
                        let serial = SERIAL_COUNTER.next_serial();
                        pointer.motion(
                            &mut data.state,
                            None,
                            &MotionEvent {
                                location: pointer_location,
                                serial,
                                time: event.time_msec(),
                            },
                        );
                        return;
                    }

                    let pointer = seat_clone.get_pointer().unwrap();
                    let element_with_location =
                        data.state.space.element_under(pointer_location);

                    // Update cursor icon if hovering over window resize edge
                    if let Some((ref window, loc)) = element_with_location {
                        let screen_bounds = data.state.space.outputs().next().and_then(|o| data.state.space.output_geometry(o)).map(|mut geo| {
                            geo.size.h = geo.size.h.saturating_sub(30);
                            geo
                        });
                        if let Some(edge) = detect_resize_edge(loc, window.geometry().size, pointer_location, 8, screen_bounds) {
                            data.state.cursor_status = CursorImageStatus::Named(cursor_for_edge(edge));
                        } else {
                            data.state.cursor_status = CursorImageStatus::Named(CursorIcon::Default);
                        }
                    } else {
                        data.state.cursor_status = CursorImageStatus::Named(CursorIcon::Default);
                    }

                    let layer_surface_under = data.state.space.outputs().next().and_then(|output| {
                        let map = smithay::desktop::layer_map_for_output(output);
                        let layer = map
                            .layer_under(smithay::wayland::shell::wlr_layer::Layer::Overlay, pointer_location)
                            .or_else(|| map.layer_under(smithay::wayland::shell::wlr_layer::Layer::Top, pointer_location))
                            .or_else(|| map.layer_under(smithay::wayland::shell::wlr_layer::Layer::Bottom, pointer_location))
                            .or_else(|| map.layer_under(smithay::wayland::shell::wlr_layer::Layer::Background, pointer_location))
                            .cloned();
                        layer.and_then(|l| {
                            let loc = map.layer_geometry(&l).map(|g| g.loc).unwrap_or_default();
                            l.surface_under(pointer_location - loc.to_f64(), WindowSurfaceType::ALL)
                                .map(|(s, p)| (s, p.to_f64() + loc.to_f64()))
                        })
                    });

                    let surface_under_pointer = layer_surface_under.or_else(|| {
                        element_with_location.and_then(|(window, location)| {
                            data.state.workspaces.set_active_window(
                                data.state.workspaces.active(),
                                window.clone(),
                            );

                            window
                                .surface_under(
                                    pointer_location - location.to_f64(),
                                    WindowSurfaceType::ALL,
                                )
                                .map(|(s, p)| (s, p.to_f64() + location.to_f64()))
                        })
                    });

                    let serial = SERIAL_COUNTER.next_serial();
                    pointer.motion(
                        &mut data.state,
                        surface_under_pointer,
                        &MotionEvent {
                            location: pointer_location,
                            serial,
                            time: event.time_msec(),
                        },
                    );
                }

                InputEvent::PointerMotionAbsolute { event, .. } => {
                    let logical_size = Size::<i32, Logical>::from((
                        primary_output_size_copy.w,
                        primary_output_size_copy.h,
                    ));
                    let pointer_location = event.position_transformed(logical_size);
//                    eprintln!(
//                        "[input] Pointer abs=({:.0},{:.0})",
//                        pointer_location.x, pointer_location.y
//                    );
                    data.state.pointer_location = pointer_location;

                    if let Some(ref grab) = data.state.grab_mode {
                        match grab {
                            crate::state::GrabMode::Move {
                                window,
                                initial_window_location,
                                initial_pointer_location,
                                was_tiled: _,
                            } => {
                                // ponytail: same output clamping as relative motion.
                                let delta_x = (pointer_location.x - initial_pointer_location.x) as i32;
                                let delta_y = (pointer_location.y - initial_pointer_location.y) as i32;
                                let geo = window.geometry().size;
                                let nx = (initial_window_location.x + delta_x)
                                    .clamp(0, primary_output_size_copy.w.saturating_sub(geo.w).max(0));
                                let ny = (initial_window_location.y + delta_y)
                                    .clamp(30, (primary_output_size_copy.h - 30).saturating_sub(geo.h).max(30));
                                data.state.space.map_element(window.clone(), (nx, ny), false);
                            }
                            crate::state::GrabMode::Resize {
                                window,
                                initial_window_size,
                                initial_pointer_location,
                                was_tiled: _,
                            } => {
                                let delta_x = (pointer_location.x - initial_pointer_location.x) as i32;
                                let delta_y = (pointer_location.y - initial_pointer_location.y) as i32;
                                // Keep the window inside the output: an
                                // unbounded resize lets the user drag a window
                                // past the right/bottom edge, where it is
                                // drawn off-screen.
                                let new_w = (initial_window_size.w + delta_x)
                                    .max(100)
                                    .min(primary_output_size_copy.w);
                                let new_h = (initial_window_size.h + delta_y)
                                    .max(100)
                                    .min(primary_output_size_copy.h);
                                if let Some(toplevel) = window.toplevel() {
                                    toplevel.with_pending_state(|s| {
                                        s.size = Some((new_w, new_h).into());
                                    });
                                    toplevel.send_configure();
                                }
                            }
                            crate::state::GrabMode::EdgeResize {
                                window,
                                edge,
                                initial_window_location,
                                initial_window_size,
                                initial_pointer_location,
                                was_tiled: _,
                            } => {
                                let delta_x = (pointer_location.x - initial_pointer_location.x) as i32;
                                let delta_y = (pointer_location.y - initial_pointer_location.y) as i32;

                                // Resize in terms of the *fixed* edge: dragging
                                // the left/top edge keeps the right/bottom edge
                                // where it was. Every moving edge is clamped
                                // against the output bounds and against the
                                // 100px minimum size, so an edge resize can
                                // never push a window off-screen.
                                let out_w = primary_output_size_copy.w;
                                let out_h = primary_output_size_copy.h;
                                let x0 = initial_window_location.x;
                                let y0 = initial_window_location.y;
                                let right = x0 + initial_window_size.w;
                                let bottom = y0 + initial_window_size.h;

                                let move_left = |d: i32| (x0 + d).clamp(0, (right - 100).max(0));
                                let move_right = |d: i32| {
                                    let lo = (x0 + 100).min(out_w);
                                    (right - d).clamp(lo, out_w)
                                };
                                let move_top = |d: i32| (y0 + d).clamp(0, (bottom - 100).max(0));
                                let move_bottom = |d: i32| {
                                    let lo = (y0 + 100).min(out_h);
                                    (bottom - d).clamp(lo, out_h)
                                };

                                let mut new_x = x0;
                                let mut new_y = y0;
                                let mut new_w = initial_window_size.w;
                                let mut new_h = initial_window_size.h;

                                match edge {
                                    crate::state::ResizeEdge::Right => {
                                        new_w = move_right(delta_x);
                                    }
                                    crate::state::ResizeEdge::Left => {
                                        new_x = move_left(delta_x);
                                        new_w = right - new_x;
                                    }
                                    crate::state::ResizeEdge::Bottom => {
                                        new_h = move_bottom(delta_y);
                                    }
                                    crate::state::ResizeEdge::Top => {
                                        new_y = move_top(delta_y);
                                        new_h = bottom - new_y;
                                    }
                                    crate::state::ResizeEdge::BottomRight => {
                                        new_w = move_right(delta_x);
                                        new_h = move_bottom(delta_y);
                                    }
                                    crate::state::ResizeEdge::BottomLeft => {
                                        new_x = move_left(delta_x);
                                        new_w = right - new_x;
                                        new_h = move_bottom(delta_y);
                                    }
                                    crate::state::ResizeEdge::TopRight => {
                                        new_w = move_right(delta_x);
                                        new_y = move_top(delta_y);
                                        new_h = bottom - new_y;
                                    }
                                    crate::state::ResizeEdge::TopLeft => {
                                        new_x = move_left(delta_x);
                                        new_w = right - new_x;
                                        new_y = move_top(delta_y);
                                        new_h = bottom - new_y;
                                    }
                                }

                                // Final safety net: the whole window has to
                                // stay inside the output.
                                new_x = new_x.clamp(0, (out_w - new_w).max(0));
                                new_y = new_y.clamp(0, (out_h - new_h).max(0));

                                data.state.space.map_element(window.clone(), (new_x, new_y), false);
                                if let Some(toplevel) = window.toplevel() {
                                    toplevel.with_pending_state(|s| {
                                        s.size = Some((new_w, new_h).into());
                                    });
                                    toplevel.send_configure();
                                }
                            }
                        }
                        let pointer = seat_clone.get_pointer().unwrap();
                        let serial = SERIAL_COUNTER.next_serial();
                        pointer.motion(
                            &mut data.state,
                            None,
                            &MotionEvent {
                                location: pointer_location,
                                serial,
                                time: event.time_msec(),
                            },
                        );
                        return;
                    }

                    let pointer = seat_clone.get_pointer().unwrap();
                    let element_with_location =
                        data.state.space.element_under(pointer_location);

                    // Update cursor icon if hovering over window resize edge
                    if let Some((ref window, loc)) = element_with_location {
                        let screen_bounds = data.state.space.outputs().next().and_then(|o| data.state.space.output_geometry(o)).map(|mut geo| {
                            geo.size.h = geo.size.h.saturating_sub(30);
                            geo
                        });
                        if let Some(edge) = detect_resize_edge(loc, window.geometry().size, pointer_location, 8, screen_bounds) {
                            data.state.cursor_status = CursorImageStatus::Named(cursor_for_edge(edge));
                        } else {
                            data.state.cursor_status = CursorImageStatus::Named(CursorIcon::Default);
                        }
                    } else {
                        data.state.cursor_status = CursorImageStatus::Named(CursorIcon::Default);
                    }

                    let layer_surface_under = data.state.space.outputs().next().and_then(|output| {
                        let map = smithay::desktop::layer_map_for_output(output);
                        let layer = map
                            .layer_under(smithay::wayland::shell::wlr_layer::Layer::Overlay, pointer_location)
                            .or_else(|| map.layer_under(smithay::wayland::shell::wlr_layer::Layer::Top, pointer_location))
                            .or_else(|| map.layer_under(smithay::wayland::shell::wlr_layer::Layer::Bottom, pointer_location))
                            .or_else(|| map.layer_under(smithay::wayland::shell::wlr_layer::Layer::Background, pointer_location))
                            .cloned();
                        layer.and_then(|l| {
                            let loc = map.layer_geometry(&l).map(|g| g.loc).unwrap_or_default();
                            l.surface_under(pointer_location - loc.to_f64(), WindowSurfaceType::ALL)
                                .map(|(s, p)| (s, p.to_f64() + loc.to_f64()))
                        })
                    });

                    let surface_under_pointer = layer_surface_under.or_else(|| {
                        element_with_location.and_then(|(window, location)| {
                            data.state.workspaces.set_active_window(
                                data.state.workspaces.active(),
                                window.clone(),
                            );

                            window
                                .surface_under(
                                    pointer_location - location.to_f64(),
                                    WindowSurfaceType::ALL,
                                )
                                .map(|(s, p)| (s, p.to_f64() + location.to_f64()))
                        })
                    });

                    let serial = SERIAL_COUNTER.next_serial();
                    pointer.motion(
                        &mut data.state,
                        surface_under_pointer,
                        &MotionEvent {
                            location: pointer_location,
                            serial,
                            time: event.time_msec(),
                        },
                    );
                }

                InputEvent::PointerAxis { event, .. } => {
                    // ponytail: TEMP-DIAG scroll trace.
                    eprintln!("[input] Axis h={:?} v={:?}",
                        event.amount(Axis::Horizontal), event.amount(Axis::Vertical));
                    let pointer = seat_clone.get_pointer().unwrap();
                    let mut frame = AxisFrame::new(event.time_msec()).source(event.source());
                    if let Some(h) = event.amount(Axis::Horizontal) {
                        frame = frame.value(Axis::Horizontal, h);
                        if let Some(v120) = event.amount_v120(Axis::Horizontal) {
                            frame = frame.v120(Axis::Horizontal, v120 as i32);
                        }
                    }
                    if let Some(v) = event.amount(Axis::Vertical) {
                        frame = frame.value(Axis::Vertical, v);
                        if let Some(v120) = event.amount_v120(Axis::Vertical) {
                            frame = frame.v120(Axis::Vertical, v120 as i32);
                        }
                    }
                    pointer.axis(&mut data.state, frame);
                }

                InputEvent::DeviceAdded { mut device } => {
                    // ponytail: TEMP-DIAG list every device libinput opens
                    // (proves event1 is seen; mouse readers=0 says it isn't).
                    eprintln!("[input] DeviceAdded {:?} kbd={} ptr={} touch={} tapfingers={}",
                        device.name(),
                        device.has_capability(DeviceCapability::Keyboard.into()),
                        device.has_capability(DeviceCapability::Pointer.into()),
                        device.has_capability(DeviceCapability::Touch.into()),
                        device.config_tap_finger_count());
                    if is_touchpad_device(&device.name()) {
                        // The tap-to-button mapping is done by the compositor
                        // (one tap is a left click, two a right click, three a
                        // middle click), so libinput must not hold the button
                        // back: its own tap handling keeps the release until
                        // the tap window closes, and the compositor would
                        // never see the second half of the tap.
                        println!("Touchpad device: {:?}", device.name());
                        let _ = device.config_tap_set_enabled(false);
                    }
                    if device.has_capability(DeviceCapability::Gesture.into())
                        || device.has_capability(DeviceCapability::Touch.into())
                        || device.config_tap_finger_count() > 0
                    {
                        println!("Configuring touchpad device: {:?}", device.name());
                        let _ = device.config_tap_set_enabled(true);
                        let _ = device.config_scroll_set_natural_scroll_enabled(true);
                        let _ = device.config_scroll_set_method(smithay::reexports::input::ScrollMethod::TwoFinger);
                    }
                }

                _ => {}
            }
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
    match uevent_socket() {
        Some(nl) => {
            // Register-then-recheck (same discipline as the kernel Input park
            // path): drain anything queued before we park in the loop, so a
            // boot-time add sitting in the queue isn't mistaken for hotplug.
            let pre = drain_uevents(&nl);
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
                let n = drain_uevents(fd);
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

    let mut frame_count: u64 = 0;
    let last_input_ms = last_input_lock_clone.clone();
    let total_input_seen = total_input_count.clone();
    let start_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    // ponytail: render-on-demand state — idle iterations skip GL so libinput
    // drains at dispatch rate instead of render rate.
    let mut last_ptr = data.state.pointer_location;
    let mut last_count = data.state.space.elements().count();
    let mut last_status = data.state.cursor_status.clone();
    // ponytail: clock-driven heartbeat second (status bar shows HH:MM:SS —
    // rendering only when the displayed second actually changes halves idle
    // presents vs the old blind 500ms timer and its tear opportunities).
    let mut last_second = 0u64;
    // The rasterised title text of every window. Rasterising text is
    // expensive and a title hardly ever changes, so the rasterisation is
    // cached and only re-done when the title does.
    let mut title_texts: std::collections::HashMap<smithay::desktop::Window, crate::element::TitleText> =
        std::collections::HashMap::new();
    // The rasterised clock text.
    let mut clock_text: Option<crate::element::ClockText> = None;
    // ponytail: commit counter of the last PRESENTED frame, for
    // damage_since(). Only advanced on successful queue_frame; skipped
    // frames accumulate automatically. None initially => first damage is full.
    let mut last_presented_commit: Option<CommitCounter> = None;
    let mut last_print = std::time::Instant::now();
    eprintln!("[kms-loop] entering main loop");
    while is_running.load(Ordering::SeqCst) {
        // 1. Dispatch Wayland sockets, clients, libinput, and DRM events.
        // Wait up to 16ms (60 FPS pacing) when active, or 50ms when idle.
        // Incoming input/Wayland events wake epoll immediately.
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
            // Recover from a fullscreen/maximized window whose client died
            // without a clean `xdg_toplevel.destroy` (crash, SIGKILL). The
            // compositor never hears about the death, so the fullscreen
            // window would keep the whole screen reserved and every other
            // window would stay unmapped — a blank screen. Re-running
            // refresh_geometry drops the dead window and re-maps the rest.
            if data.state.workspaces.has_dead_window() {
                data.state.workspaces.refresh_geometry(&mut data.state.space);
                data.state.render_requested = true;
                data.state.clear_title_cache = true;
            }

            // Advance the window animations (a window moving or resizing to
            // its new place). While one is running the scene changes every
            // frame, so a frame has to be drawn even if nothing was committed.
            if data
                .state
                .workspaces
                .tick_animations(&mut data.state.space, std::time::Instant::now())
            {
                data.state.render_requested = true;
            }

            // A tap that was not followed by another one becomes a click
            // once the double-tap window has passed.
            if data.state.touch_taps.has_pending() {
                let pointer = data.state.seat.get_pointer().unwrap();
                let now = std::time::Instant::now();
                if let Some(button) = data.state.touch_taps.expire(now) {
                    let time = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u32;
                    send_tap_click(&mut data.state, &pointer, button, time);
                }
            }

            // ponytail: skip GL when the scene is static so input dispatch
            // runs at ~1kHz instead of the render rate; the clock second
            // tick is the only time-based trigger. Client commits set
            // render_requested.
            let ptr = data.state.pointer_location;
            let count = data.state.space.elements().count();
            let committed = std::mem::replace(&mut data.state.render_requested, false);
            let second = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
            let dirty = frame_count < 5
                || committed
                || ptr != last_ptr
                || count != last_count
                || data.state.cursor_status != last_status
                || second != last_second;
            // if frame_count <= 2 {
            //     eprintln!("[kms-loop] frame={} rendering (session active)", frame_count);
            // }
            if dirty {
                last_ptr = ptr;
                last_count = count;
                last_status = data.state.cursor_status.clone();
                last_second = second;
                // Eagerly drop cached title texts for windows that are gone:
                if data.state.clear_title_cache {
                    data.state.clear_title_cache = false;
                    title_texts.clear();
                } else {
                    title_texts.retain(|w, _| w.alive() && data.state.space.elements().any(|e| *e == *w));
                }
            for (_crtc, (output, drm_output)) in drm_outputs.iter_mut() {
                pointer_element.set_current_delay(&data.state.clock);
                pointer_element.set_status(data.state.cursor_status.clone());

                let scale = Scale::from(output.current_scale().fractional_scale());
                let cursor_pos = data.state.pointer_location;
                let cursor_pos_scaled = cursor_pos.to_physical(scale).to_i32_round();

                let mut elements = Vec::<MyRenderElement>::new();

                // 1. Pointer cursor (topmost)
                elements.extend(pointer_element.render_elements::<MyRenderElement>(
                    &mut renderer,
                    cursor_pos_scaled,
                    scale,
                    1.0,
                ));

                let output_mode_size = output.current_mode().map(|m| m.size).unwrap_or(primary_output_size);
                let output_logical: Size<i32, Logical> = output_mode_size.to_f64().to_logical(scale).to_i32_round();

                // ponytail: chrome BEFORE space/wallpaper, text before its
                // background — smithay takes elements front-to-back: later
                // elements are occluded by earlier opaque ones, so the bar
                // (previously pushed last) sat behind the wallpaper.
                {
                    // Terminal button: a small drawn icon (no text label).
                    for elem in crate::element::create_terminal_button_elements(&mut renderer, output_logical) {
                        elements.push(elem);
                    }
                    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
                    let time_str = format!("{:02}:{:02}:{:02}", (now / 3600) % 24, (now / 60) % 60, now % 60);
                    // The clock text is rasterised once a second, not once
                    // per frame.
                    let clock = clock_text.get_or_insert_with(|| {
                        crate::element::ClockText::build(&time_str, None)
                    });
                    if clock.time != time_str {
                        *clock = crate::element::ClockText::build(&time_str, Some(clock));
                    }
                    if let Some(clock_element) = crate::element::create_clock_element_from_text(&mut renderer, clock, output_logical) {
                        elements.push(MyRenderElement::from(clock_element));
                    }
                    elements.push(MyRenderElement::from(crate::element::create_statusbar_element(&renderer, output_logical)));
                }

                // 3. Server-side window decorations (titlebar + close button) drawn on top of windows
                for window in data.state.space.elements() {
                    if !window.alive() {
                        continue;
                    }
                    if !data.state.workspaces.is_ssd(window) {
                        continue;
                    }
                    if let Some(loc) = data.state.space.element_location(window) {
                        let geo = window.geometry();
                        let title = window
                        .toplevel()
                        .and_then(|t| {
                            with_states(t.wl_surface(), |states| {
                                states
                                    .data_map
                                    .get::<XdgToplevelSurfaceData>()
                                    .map(|d| d.lock().unwrap().title.clone())
                                    .unwrap_or(None)
                            })
                        })
                        .unwrap_or_else(|| String::new());
                        let w = geo.size.w.max(60);
                        let max_tb_x = (output_logical.w - w).max(0);
                        let max_tb_y = (output_logical.h - 30).max(0);
                        let tb_x = loc.x.clamp(0, max_tb_x);
                        let tb_y = (loc.y - 30).clamp(0, max_tb_y);
                        // Keep titlebar within horizontal screen bounds.
                        let w = w.min((output_logical.w - tb_x).max(1));
                        // The title text is rasterised once and reused: it
                        // hardly ever changes, and rasterising it for every
                        // window on every frame was one of the biggest
                        // per-frame costs.
                        let entry = title_texts
                            .entry(window.clone())
                            .or_insert_with(|| crate::element::TitleText::build(&title, None));
                        if entry.title != title {
                            *entry = crate::element::TitleText::build(&title, Some(entry));
                        }
                        for dec in crate::element::create_titlebar_elements(
                            &mut renderer,
                            tb_x,
                            tb_y,
                            w,
                            entry,
                        ) {
                            elements.push(dec);
                        }
                    }
                }

                // 3b. Space windows and Layer-shell surfaces (Overlay, Top, Windows, Bottom, Background)
                let space_res = smithay::desktop::space::space_render_elements(
                    &mut renderer,
                    [&data.state.space],
                    output,
                    1.0,
                );
                match space_res {
                    Ok(space_elements) => {
                        for elem in space_elements {
                            match elem {
                                smithay::desktop::space::SpaceRenderElements::Element(elem) => {
                                    elements.push(MyRenderElement::from(elem));
                                }
                                smithay::desktop::space::SpaceRenderElements::Surface(surf) => {
                                    elements.push(MyRenderElement::from(surf));
                                }
                                _ => {}
                            }
                        }
                    }
                    Err(ref e) => {
                        eprintln!("[kms] space_render_elements error: {:?}", e);
                    }
                }

                // 4. Background wallpaper (bottom-most: smithay takes elements
                // front-to-back, so it must be pushed *after* every window).
                if let Some((ref buffer, img_size)) = wallpaper_buffer {
                    elements.push(MyRenderElement::from(crate::element::create_wallpaper_element(
                        buffer,
                        img_size,
                        output_logical,
                    )));
                }

                // Suppressed [kms-render] frame logs to reduce noise
                // if frame_count <= 3 || frame_count % 300 == 0 || space_count > 0 || border_count > 0 {
                //     println!(
                //         "[kms-render] frame #{} | borders={} space_elems={} total_elems={}",
                //         frame_count, border_count, space_count, elements.len()
                //     );
                // }

                let needs_initial_frame = output
                    .user_data()
                    .get::<std::sync::atomic::AtomicBool>()
                    .map(|b| b.swap(false, std::sync::atomic::Ordering::SeqCst))
                    .unwrap_or(false);

                // Reborrow for the FnMut closure below: Option<CommitCounter>
                // is Copy, so naming the variable directly would capture it
                // by value and silently drop commit updates.
                let last_commit_slot = &mut last_presented_commit;
                drm_output.with_compositor(|compositor| {
                    let render_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        compositor.render_frame::<_, MyRenderElement>(
                            &mut renderer,
                            &elements,
                            [0.118, 0.118, 0.180, 1.0],
                            FrameFlags::DEFAULT,
                        )
                    }));
                    match render_result {
                        Ok(Ok(frame_result)) => {
                            // ponytail: present damage for the kernel
                            // damage-clips path. Buffer-age-correct via
                            // damage_since(last presented commit): skipped
                            // frames accumulate automatically; stale windows
                            // and fresh/direct-scanout buffers resolve to
                            // full frame (kernel full-fallback). Send BEFORE
                            // queue so clips are pending when the flip lands.
                            let mut full_frame = true;
                            let mut clips: Vec<DrmClipRect> = Vec::new();
                            let mut cur_commit: Option<CommitCounter> = None;
                            if let PrimaryPlaneElement::Swapchain(elem) =
                                &frame_result.primary_element
                            {
                                cur_commit = Some(elem.damage.current_commit());
                                if let Some(set) = elem.damage.damage_since(*last_commit_slot) {
                                    full_frame = false;
                                    // BufferCoords == pixels at scale 1.0 /
                                    // Normal (fixed for this backend).
                                    let (ow, oh) = (primary_output_size.w, primary_output_size.h);
                                    for r in set {
                                        let x1 = r.loc.x.max(0).min(ow);
                                        let y1 = r.loc.y.max(0).min(oh);
                                        let x2 = r.loc.x.saturating_add(r.size.w).max(0).min(ow);
                                        let y2 = r.loc.y.saturating_add(r.size.h).max(0).min(oh);
                                        if x2 > x1 && y2 > y1 {
                                            // Too fragmented: full is cheaper
                                            // than clips (kernel caps at 12).
                                            if clips.len() >= 12 {
                                                full_frame = true;
                                                clips.clear();
                                                break;
                                            }
                                            clips.push(DrmClipRect {
                                                x1: x1 as u16,
                                                y1: y1 as u16,
                                                x2: x2 as u16,
                                                y2: y2 as u16,
                                            });
                                        }
                                    }
                                }
                            }
                            // Force full frame: damage clips were not covering the terminal region.
                            let full_frame = true;
                            let will_flip = !frame_result.is_empty || needs_initial_frame;
                            if will_flip && (!clips.is_empty() || full_frame) {
                                send_frame_damage(drm_ioctl_fd, primary_crtc_id, full_frame, &clips);
                            }
                            if !frame_result.is_empty || needs_initial_frame {
                                // Always present.
                                //
                                // This used to be gated on `!frame_result.needs_sync()`,
                                // skipping the frame when the renderer reported
                                // pending GPU work. On the DragOS virtio-gpu driver
                                // needs_sync() is a permanent false positive: our
                                // VIRTGPU_EXECBUF path is fully synchronous
                                // (submit_3d busy-waits for the host to consume the
                                // command) and raises the out-fence before the ioctl
                                // returns, so there is never genuinely pending work.
                                //
                                // Skipping therefore meant queue_frame() was never
                                // called, so no DRM_IOCTL_MODE_PAGE_FLIP was ever
                                // issued, so the host's scanout was never pointed at
                                // anything -- a black screen with no error anywhere.
                                // Rendering happened; presentation never did.
                                match compositor.queue_frame(()) {
                                    Ok(()) => {
                                        // Damage now presented; future
                                        // damage_since() covers from here.
                                        if let Some(c) = cur_commit {
                                            *last_commit_slot = Some(c);
                                        }
                                    }
                                    Err(e) => {
                                        eprintln!("[kms] queue_frame error: {:?}", e);
                                    }
                                }
                                // (debug removed)
                            }
                        }
                        Ok(Err(e)) => {
                            eprintln!("[kms] render_frame error: {:?}", e);
                        }
                        Err(panic_payload) => {
                            eprintln!(
                                "[kms] render_frame PANIC caught — skipping frame. Payload: {:?}",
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
                });
            } // end for outputs
            } // end if dirty

            data.state.space.refresh();
            let _ = data.display.flush_clients();

            // Send wl_callback.done() for any pending frame requests.
            // Mesa's Vulkan WSI calls wl_surface.frame() during present and
            // then waits for wl_callback.done() via wl_display_dispatch_queue().
            // Without this, vkQueuePresentKHR returns VK_ERROR_DEVICE_LOST (-4)
            // on Frame 1+ because mywima never sends the frame callback.
            data.state.send_frames(start_time.elapsed().as_millis() as u32);
            let _ = data.display.flush_clients();

            if dirty {
                frame_count += 1;
            }
            if frame_count == 1 || last_print.elapsed().as_secs() >= 10 {
                last_print = std::time::Instant::now();
                let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
                let last_in = *last_input_ms.lock().unwrap();
                let since_input = if last_in > 0 { now_ms - last_in } else { 0 };
                println!(
                    "[kms] t={}s renders={} | mapped: {} | since_input={}ms libinput_cb={}",
                    (now_ms - start_ms) / 1000,
                    frame_count,
                    data.state.space.elements().count(),
                    since_input,
                    *total_input_seen.lock().unwrap()
                );
            }
        } else {
            // If session paused (VT switched away), yield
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

// ponytail: NETLINK_KOBJECT_UEVENT listener plumbing (kernel speaks raw
// kobject strings on protocol 15, no netlink header). Best-effort: any
// failure logs and leaves the compositor running without hotplug rescan.
fn uevent_socket() -> Option<std::os::unix::io::OwnedFd> {
    use std::os::unix::io::{FromRawFd, OwnedFd};
    let fd = unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_DGRAM | libc::SOCK_NONBLOCK, 15) };
    if fd < 0 {
        return None;
    }
    // sockaddr_nl { family=AF_NETLINK, pid=0 (kernel autopsy), groups=1 }.
    // The kernel accepts any AF_NETLINK bind (no multicast, one global queue).
    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as u16;
    addr.nl_groups = 1;
    let ret = unsafe {
        libc::bind(
            fd,
            &addr as *const _ as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_nl>() as u32,
        )
    };
    if ret != 0 {
        unsafe { libc::close(fd) };
        return None;
    }
    Some(unsafe { OwnedFd::from_raw_fd(fd) })
}

// Drain every pending datagram without blocking (caller parks in calloop
// only after this returns 0/EAGAIN — never assume a later wakeup covers
// datagrams that arrived before park). Returns the count drained.
fn drain_uevents(fd: &impl std::os::unix::io::AsFd) -> usize {
    use std::os::unix::io::{AsFd, AsRawFd};
    let mut buf = [0u8; 8192];
    let mut n = 0;
    loop {
        let r = unsafe {
            libc::recv(
                fd.as_fd().as_raw_fd(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
                libc::MSG_DONTWAIT,
            )
        };
        if r <= 0 {
            break;
        }
        n += 1;
        // Payload: `ACTION@DEVPATH\0ACTION=..\0DEVPATH=..\0SUBSYSTEM=..\0...`.
        let seg0 = buf[..r as usize]
            .split(|&b| b == 0)
            .next()
            .map(String::from_utf8_lossy)
            .unwrap_or_default();
        eprintln!("[input] uevent: {seg0}");
    }
    n
}
