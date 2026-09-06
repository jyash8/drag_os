use std::{
    cell::RefCell,
    collections::HashMap,
    ffi::OsString,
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
            compositor::FrameFlags,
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
            ImportDma,
        },
        session::{
            libseat::LibSeatSession,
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
    utils::{DeviceFd, Logical, Physical, Point, Scale, SERIAL_COUNTER, Size, Transform},
    wayland::dmabuf::DmabufFeedbackBuilder,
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

pub fn detect_resize_edge(
    window_loc: Point<i32, Logical>,
    window_size: Size<i32, Logical>,
    pointer_pos: Point<f64, Logical>,
    border_margin: i32,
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

    let on_left = x <= wx + border_margin;
    let on_right = x >= wx + ww - border_margin;
    let on_top = y <= wy + border_margin;
    let on_bottom = y >= wy + wh - border_margin;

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

pub fn run_kms(
    mut event_loop: EventLoop<data::Data>,
    display: Display<state::State>,
    config: Rc<Config>,
    socket_name: OsString,
) -> anyhow::Result<()> {
    println!("Initializing KMS / DRM backend...");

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

    // 1. Initialize session using libseat
    let (session, session_notifier) = LibSeatSession::new()
        .map_err(|e| anyhow::anyhow!("Failed to initialize libseat session: {:?}", e))?;

    let seat_name = session.seat();
    println!("KMS Session active on seat: {}", seat_name);

    let session = Rc::new(RefCell::new(session));

    // 2. Setup libinput for keyboard/pointer devices
    let mut libinput_context =
        Libinput::new_with_udev(LibinputSessionInterface::from(session.clone()));
    libinput_context
        .udev_assign_seat(&seat_name)
        .map_err(|_| anyhow::anyhow!("Failed to assign seat to libinput"))?;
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

    let drm_fd = session
        .borrow_mut()
        .open(
            &primary_gpu_path,
            OFlags::RDWR | OFlags::CLOEXEC,
        )
        .map_err(|e| anyhow::anyhow!("Failed to open DRM device {:?}: {:?}", primary_gpu_path, e))?;

    let drm_fd = DrmDeviceFd::new(DeviceFd::from(drm_fd));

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

    let mut primary_output_size: Size<i32, Physical> = (1920, 1080).into();

    let init_render_elements = DrmOutputRenderElements::<GlesRenderer, MyRenderElement>::default();

    let available_crtcs = res_handles.crtcs().to_vec();
    let mut crtc_iter = available_crtcs.into_iter();

    for &conn_handle in res_handles.connectors() {
        let connector_info = output_manager.borrow().device().get_connector(conn_handle, false);
        if let Ok(info) = connector_info {
            if info.state() == connector::State::Connected {
                let modes = info.modes();
                if let Some(drm_mode) = modes
                    .iter()
                    .find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
                    .cloned()
                    .or_else(|| modes.first().cloned())
                {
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
                            size: (0, 0).into(),
                            subpixel: Subpixel::Unknown,
                            make,
                            model,
                        },
                    );

                    output.change_current_state(
                        Some(mode),
                        Some(Transform::Normal),
                        None,
                        Some((0, 0).into()),
                    );
                    output.set_preferred(mode);
                    output.create_global::<state::State>(&dh);

                    data.state.space.map_output(&output, (0, 0));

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
    let output_manager_session = output_manager.clone();

    handle
        .insert_source(session_notifier, move |event, _, _| match event {
            SessionEvent::PauseSession => {
                println!("Session paused (VT switched away).");
                session_paused_clone.store(true, Ordering::SeqCst);
                output_manager_session.borrow_mut().pause();
                libinput_ctx_session.suspend();
            }
            SessionEvent::ActivateSession => {
                println!("Session activated (VT switched back).");
                session_paused_clone.store(false, Ordering::SeqCst);
                if let Err(e) = output_manager_session.borrow_mut().activate(true) {
                    eprintln!("Failed to activate DRM device: {:?}", e);
                }
                if let Err(e) = libinput_ctx_session.resume() {
                    eprintln!("Failed to resume libinput: {:?}", e);
                }
            }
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
            if let Err(err) = cmd.spawn() {
                eprintln!("Failed to autostart '{}': {}", expanded_cmd, err);
            }
        }
    }

    handle
        .insert_source(libinput_backend, move |event, _, data| {
            match event {
                InputEvent::Keyboard { event } => {
                    let serial = SERIAL_COUNTER.next_serial();
                    let time = Event::time_msec(&event);
                    let press_state = event.state();
                    let action = seat_clone.get_keyboard().unwrap().input::<Action, _>(
                        &mut data.state,
                        event.key_code(),
                        press_state,
                        serial,
                        time,
                        |state, modifiers, handle| {
                            let keysym = handle.modified_sym();

                            if press_state == KeyState::Pressed {
                                if let Some(cmd) = crate::input::find_custom_bind(&state.config.binds, modifiers, keysym) {
                                    return FilterResult::Intercept(Action::Spawn(cmd));
                                }

                                let raw = keysym.raw();

                                // 1. Linux Virtual Terminal Switching (Ctrl + Alt + F1..F12 or Ctrl + Alt + 1..9)
                                if modifiers.ctrl && modifiers.alt {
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

                                // 2. Close Window (Super + Shift + C or Super + C)
                                if (raw == keysyms::KEY_c || raw == keysyms::KEY_C)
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
                            Action::Spawn(command_str) => {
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
                    let pointer = seat_clone.get_pointer().unwrap();
                    let keyboard = seat_clone.get_keyboard().unwrap();
                    let serial = SERIAL_COUNTER.next_serial();
                    let button = event.button_code();
                    let button_state = event.state();

                    if ButtonState::Pressed == button_state {
                        let modifiers = keyboard.modifier_state();
                        let is_super_held = data.state.config.workspace_modifier == &modifiers
                            || data.state.config.workspace_move_window_modifier == &modifiers;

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

                            let edge = detect_resize_edge(
                                loc,
                                window.geometry().size,
                                data.state.pointer_location,
                                8,
                            );

                            // 1. Direct Edge Click Resize (button == 0x110 = Left Click)
                            if let Some(edge) = edge {
                                if button == 0x110 {
                                    let geo = window.geometry();
                                    data.state.grab_mode = Some(crate::state::GrabMode::EdgeResize {
                                        window,
                                        edge,
                                        initial_window_location: loc,
                                        initial_window_size: geo.size,
                                        initial_pointer_location: data.state.pointer_location,
                                    });
                                    return;
                                }
                            }

                            // 2. Super + Click Move or Resize
                            if is_super_held {
                                // Super + Left Button (0x110 / 272): Move Grab
                                if button == 0x110 {
                                    data.state.grab_mode = Some(crate::state::GrabMode::Move {
                                        window,
                                        initial_window_location: loc,
                                        initial_pointer_location: data.state.pointer_location,
                                    });
                                    return;
                                }
                                // Super + Right Button (0x111 / 273): Resize Grab
                                if button == 0x111 {
                                    let geo = window.geometry();
                                    data.state.grab_mode = Some(crate::state::GrabMode::Resize {
                                        window,
                                        initial_window_size: geo.size,
                                        initial_pointer_location: data.state.pointer_location,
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
                        if data.state.grab_mode.take().is_some() {
                            return;
                        }
                    };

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

                InputEvent::PointerMotion { event, .. } => {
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

                    eprintln!("[input] pointer motion: pos={:?} absolute={}", pointer_location, false);
                    data.state.pointer_location = pointer_location;

                    if let Some(ref grab) = data.state.grab_mode {
                        match grab {
                            crate::state::GrabMode::Move {
                                window,
                                initial_window_location,
                                initial_pointer_location,
                            } => {
                                let delta_x = (pointer_location.x - initial_pointer_location.x) as i32;
                                let delta_y = (pointer_location.y - initial_pointer_location.y) as i32;
                                let new_loc = *initial_window_location + Point::from((delta_x, delta_y));
                                data.state.space.map_element(window.clone(), new_loc, false);
                            }
                            crate::state::GrabMode::Resize {
                                window,
                                initial_window_size,
                                initial_pointer_location,
                            } => {
                                let delta_x = (pointer_location.x - initial_pointer_location.x) as i32;
                                let delta_y = (pointer_location.y - initial_pointer_location.y) as i32;
                                let new_w = (initial_window_size.w + delta_x).max(100);
                                let new_h = (initial_window_size.h + delta_y).max(100);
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
                            } => {
                                let delta_x = (pointer_location.x - initial_pointer_location.x) as i32;
                                let delta_y = (pointer_location.y - initial_pointer_location.y) as i32;

                                let mut new_x = initial_window_location.x;
                                let mut new_y = initial_window_location.y;
                                let mut new_w = initial_window_size.w;
                                let mut new_h = initial_window_size.h;

                                match edge {
                                    crate::state::ResizeEdge::Right => {
                                        new_w = (initial_window_size.w + delta_x).max(100);
                                    }
                                    crate::state::ResizeEdge::Left => {
                                        let clamped = delta_x.min(initial_window_size.w - 100);
                                        new_x = initial_window_location.x + clamped;
                                        new_w = initial_window_size.w - clamped;
                                    }
                                    crate::state::ResizeEdge::Bottom => {
                                        new_h = (initial_window_size.h + delta_y).max(100);
                                    }
                                    crate::state::ResizeEdge::Top => {
                                        let clamped = delta_y.min(initial_window_size.h - 100);
                                        new_y = initial_window_location.y + clamped;
                                        new_h = initial_window_size.h - clamped;
                                    }
                                    crate::state::ResizeEdge::BottomRight => {
                                        new_w = (initial_window_size.w + delta_x).max(100);
                                        new_h = (initial_window_size.h + delta_y).max(100);
                                    }
                                    crate::state::ResizeEdge::BottomLeft => {
                                        let clamped = delta_x.min(initial_window_size.w - 100);
                                        new_x = initial_window_location.x + clamped;
                                        new_w = initial_window_size.w - clamped;
                                        new_h = (initial_window_size.h + delta_y).max(100);
                                    }
                                    crate::state::ResizeEdge::TopRight => {
                                        new_w = (initial_window_size.w + delta_x).max(100);
                                        let clamped = delta_y.min(initial_window_size.h - 100);
                                        new_y = initial_window_location.y + clamped;
                                        new_h = initial_window_size.h - clamped;
                                    }
                                    crate::state::ResizeEdge::TopLeft => {
                                        let clamped_x = delta_x.min(initial_window_size.w - 100);
                                        new_x = initial_window_location.x + clamped_x;
                                        new_w = initial_window_size.w - clamped_x;
                                        let clamped_y = delta_y.min(initial_window_size.h - 100);
                                        new_y = initial_window_location.y + clamped_y;
                                        new_h = initial_window_size.h - clamped_y;
                                    }
                                }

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
                        if let Some(edge) = detect_resize_edge(loc, window.geometry().size, pointer_location, 8) {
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
                    eprintln!("[input] pointer motion: pos={:?} absolute={}", pointer_location, true);
                    data.state.pointer_location = pointer_location;

                    if let Some(ref grab) = data.state.grab_mode {
                        match grab {
                            crate::state::GrabMode::Move {
                                window,
                                initial_window_location,
                                initial_pointer_location,
                            } => {
                                let delta_x = (pointer_location.x - initial_pointer_location.x) as i32;
                                let delta_y = (pointer_location.y - initial_pointer_location.y) as i32;
                                let new_loc = *initial_window_location + Point::from((delta_x, delta_y));
                                data.state.space.map_element(window.clone(), new_loc, false);
                            }
                            crate::state::GrabMode::Resize {
                                window,
                                initial_window_size,
                                initial_pointer_location,
                            } => {
                                let delta_x = (pointer_location.x - initial_pointer_location.x) as i32;
                                let delta_y = (pointer_location.y - initial_pointer_location.y) as i32;
                                let new_w = (initial_window_size.w + delta_x).max(100);
                                let new_h = (initial_window_size.h + delta_y).max(100);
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
                            } => {
                                let delta_x = (pointer_location.x - initial_pointer_location.x) as i32;
                                let delta_y = (pointer_location.y - initial_pointer_location.y) as i32;

                                let mut new_x = initial_window_location.x;
                                let mut new_y = initial_window_location.y;
                                let mut new_w = initial_window_size.w;
                                let mut new_h = initial_window_size.h;

                                match edge {
                                    crate::state::ResizeEdge::Right => {
                                        new_w = (initial_window_size.w + delta_x).max(100);
                                    }
                                    crate::state::ResizeEdge::Left => {
                                        let clamped = delta_x.min(initial_window_size.w - 100);
                                        new_x = initial_window_location.x + clamped;
                                        new_w = initial_window_size.w - clamped;
                                    }
                                    crate::state::ResizeEdge::Bottom => {
                                        new_h = (initial_window_size.h + delta_y).max(100);
                                    }
                                    crate::state::ResizeEdge::Top => {
                                        let clamped = delta_y.min(initial_window_size.h - 100);
                                        new_y = initial_window_location.y + clamped;
                                        new_h = initial_window_size.h - clamped;
                                    }
                                    crate::state::ResizeEdge::BottomRight => {
                                        new_w = (initial_window_size.w + delta_x).max(100);
                                        new_h = (initial_window_size.h + delta_y).max(100);
                                    }
                                    crate::state::ResizeEdge::BottomLeft => {
                                        let clamped = delta_x.min(initial_window_size.w - 100);
                                        new_x = initial_window_location.x + clamped;
                                        new_w = initial_window_size.w - clamped;
                                        new_h = (initial_window_size.h + delta_y).max(100);
                                    }
                                    crate::state::ResizeEdge::TopRight => {
                                        new_w = (initial_window_size.w + delta_x).max(100);
                                        let clamped = delta_y.min(initial_window_size.h - 100);
                                        new_y = initial_window_location.y + clamped;
                                        new_h = initial_window_size.h - clamped;
                                    }
                                    crate::state::ResizeEdge::TopLeft => {
                                        let clamped_x = delta_x.min(initial_window_size.w - 100);
                                        new_x = initial_window_location.x + clamped_x;
                                        new_w = initial_window_size.w - clamped_x;
                                        let clamped_y = delta_y.min(initial_window_size.h - 100);
                                        new_y = initial_window_location.y + clamped_y;
                                        new_h = initial_window_size.h - clamped_y;
                                    }
                                }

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
                        if let Some(edge) = detect_resize_edge(loc, window.geometry().size, pointer_location, 8) {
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
    match uevent_socket() {
        Some(nl) => {
            // Register-then-recheck (same discipline as the kernel Input park
            // path): drain anything queued before we park in the loop, so a
            // boot-time add sitting in the queue isn't mistaken for hotplug.
            let pre = drain_uevents(&nl);
            if pre > 0 {
                eprintln!("[input] uevent: drained {pre} boot-time datagram(s)");
                let _ = libinput_rescan.resume();
            }
            let src = smithay::reexports::calloop::generic::Generic::new(
                nl,
                smithay::reexports::calloop::Interest::READ,
                smithay::reexports::calloop::Mode::Level,
            );
            if let Err(e) = handle.insert_source(src, move |_, fd, _data| {
                let n = drain_uevents(fd);
                eprintln!("[input] uevent: {n} datagram(s), rescanning devices");
                match libinput_rescan.resume() {
                    Ok(()) => eprintln!("[input] uevent: libinput resume ok"),
                    Err(()) => eprintln!("[input] uevent: libinput resume failed"),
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
    while is_running.load(Ordering::SeqCst) {
        // 1. Dispatch Wayland sockets, clients, libinput, and DRM events
        event_loop.dispatch(Some(Duration::from_millis(1)), &mut data)?;
        let _ = data.display.dispatch_clients(&mut data.state);
        let _ = data.display.flush_clients();

        // 2. Mark completed frames from VBlank notifications
        let mut completed_crtcs = vblank_crtcs.borrow_mut();
        for crtc in completed_crtcs.drain(..) {
            if let Some((_, drm_output)) = drm_outputs.get_mut(&crtc) {
                drm_output.with_compositor(|compositor| {
                    let _ = compositor.frame_submitted();
                });
            }
        }
        drop(completed_crtcs);

        // 3. Deliver frame callbacks to all windows so clients can render their next frame immediately
        data.state.send_frames(start_time.elapsed().as_millis() as u32);
        data.display.flush_clients().unwrap();

        // 4. Render frame if session is active
        if !session_paused.load(Ordering::SeqCst) {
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

                // 2. Window borders from active workspace
                elements.extend(
                    data.state
                        .workspaces
                        .render_elements(&data.state.space, &mut renderer),
                );

                // 3. Space windows and Layer-shell surfaces (Overlay, Top, Windows, Bottom, Background)
                if let Ok(space_elements) = smithay::desktop::space::space_render_elements(
                    &mut renderer,
                    [&data.state.space],
                    output,
                    1.0,
                ) {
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

                // 4. Background wallpaper (rendered underneath windows with Aspect Fill / Cover scaling)
                if let Some((ref buffer, img_size)) = wallpaper_buffer {
                    let output_mode_size = output.current_mode().map(|m| m.size).unwrap_or((1920, 1080).into());
                    let output_logical_size = output_mode_size.to_f64().to_logical(scale).to_i32_round();
                    elements.push(MyRenderElement::from(crate::element::create_wallpaper_element(
                        buffer,
                        img_size,
                        output_logical_size,
                    )));
                }

                let needs_initial_frame = output
                    .user_data()
                    .get::<std::sync::atomic::AtomicBool>()
                    .map(|b| b.swap(false, std::sync::atomic::Ordering::SeqCst))
                    .unwrap_or(false);

                drm_output.with_compositor(|compositor| {
                    let res = compositor.render_frame::<_, MyRenderElement>(
                        &mut renderer,
                        &elements,
                        [0.118, 0.118, 0.180, 1.0],
                        FrameFlags::DEFAULT,
                    );
                    match res {
                        Ok(frame_result) => {
                            if !frame_result.is_empty || needs_initial_frame {
                                if let Err(e) = compositor.queue_frame(()) {
                                    eprintln!("[kms] queue_frame error: {:?}", e);
                                }
                            }
                        }
                        Err(e) => {
                            eprintln!("[kms] render_frame error: {:?}", e);
                        }
                    }
                });
            }

            data.state.space.refresh();
            data.display.flush_clients().unwrap();

            frame_count += 1;
            if frame_count == 1 || frame_count % 300 == 0 {
                println!(
                    "[kms] Active rendering frame #{} | Windows mapped: {}",
                    frame_count,
                    data.state.space.elements().count()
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
