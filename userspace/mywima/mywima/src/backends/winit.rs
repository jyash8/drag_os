use std::{ffi::OsString, io::Write, rc::Rc, time::Duration};

use smithay::{
    backend::{
        input::{
            AbsolutePositionEvent, Axis, ButtonState, Event, InputEvent, KeyState, KeyboardKeyEvent,
            PointerAxisEvent, PointerButtonEvent,
        },
        renderer::{
            damage::OutputDamageTracker,
            element::AsRenderElements,
            gles::{GlesRenderer, GlesTexture},
        },

        winit::{self, WinitEvent},
    },
    desktop::WindowSurfaceType,
    input::{
        keyboard::{FilterResult, keysyms},
        pointer::{AxisFrame, ButtonEvent, MotionEvent},
    },
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::{
        calloop::EventLoop,
        wayland_server::Display,
        winit::platform::pump_events::PumpStatus,
    },
    utils::{IsAlive, Logical, Point, Scale, SERIAL_COUNTER, Size, Transform},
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
    screen_bounds: Option<smithay::utils::Rectangle<i32, Logical>>,
) -> Option<crate::state::ResizeEdge> {
    let x = pointer_pos.x as i32;
    let y = pointer_pos.y as i32;

    let wx = window_loc.x;
    let wy = window_loc.y;
    let ww = window_size.w;
    let wh = window_size.h;

    // Check if within expanded bounding box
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

    // Disable resizing on edges that touch or are adjacent to screen perimeter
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

pub fn run_winit(
    mut event_loop: EventLoop<'static, data::Data>,
    display: Display<state::State>,
    config: Rc<Config>,
    socket_name: OsString,
) -> anyhow::Result<()> {
    println!("Starting Winit backend window...");
    let dh = display.handle();

    // ----------------- Global Objects ---------------
    let (mut state, seat) = state::State::new(&dh, config.clone())?;
    state.wayland_display = socket_name.to_string_lossy().into_owned();

    let mut data = data::Data { display, state };
    crate::xwayland::start_xwayland(&event_loop.handle(), &data.display.handle(), &mut data.state);

    let window_size = smithay::reexports::winit::dpi::LogicalSize::new(960.0, 540.0);
    let scale: f64 = 1.0;

    // Use winit with OpenGL ES 2.0 renderer and VSync enabled
    let (mut backend, mut winit) = winit::init_from_attributes_with_gl_attr::<GlesRenderer>(
        smithay::reexports::winit::window::WindowAttributes::default()
            .with_inner_size(window_size)
            .with_title("mywima")
            .with_visible(true)
            .with_resizable(true),
        smithay::backend::egl::context::GlAttributes {
            version: (3, 0),
            profile: None,
            debug: cfg!(debug_assertions),
            vsync: false,
        },
    )
    .map_err(|e| anyhow::anyhow!("Failed to initialize winit backend: {:?}", e))?;

    // Compile shaders that the renderer uses to draw borders around windows.
    compile_shaders(backend.renderer());

    // Get size of winit window (host window).
    let host_size = backend.window_size();
    let size = host_size;
    println!(
        "Winit window created with host size {:?}, scale {}x, size {:?}",
        host_size, scale, size
    );

    // Hide host OS mouse cursor so only the compositor's pointer is displayed
    backend.window().set_cursor_visible(false);

    let mode = Mode {
        size,
        refresh: 60_000,
    };

    let physical_properties = PhysicalProperties {
        size: (0, 0).into(),
        subpixel: Subpixel::Unknown,
        make: "mywima".into(),
        model: "Winit".into(),
    };
    let output = Output::new("winit".into(), physical_properties);
    output.change_current_state(
        Some(mode),
        Some(Transform::Flipped180),
        Some(smithay::output::Scale::Fractional(scale)),
        Some((0, 0).into()),
    );
    output.set_preferred(mode);
    output.create_global::<state::State>(&dh);
    data.state.space.map_output(&output, (0, 0));

    // Center pointer on screen
    let scale = Scale::from(output.current_scale().fractional_scale());
    let logical_size = size.to_f64().to_logical(scale);
    data.state.pointer_location = Point::from((logical_size.w / 2.0, logical_size.h / 2.0));

    unsafe {
        std::env::set_var("WAYLAND_DISPLAY", &socket_name);
    }

    // Execute autostart commands (or fallback to spawning the configured terminal)
    let home = std::env::var("HOME").unwrap_or_default();
    let autostart_cmds: Vec<String> = if data.state.config.autostart.is_empty() {
        vec![data.state.config.terminal.clone()]
    } else {
        data.state.config.autostart.clone()
    };
    for cmd_str in &autostart_cmds {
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
            if bin == "kitty" {
                cmd.arg("--single-instance=false");
                cmd.arg("-o").arg("allow_remote_control=no");
            }
            cmd.env("WAYLAND_DISPLAY", &socket_name);
            if !data.state.ipc_socket_path.is_empty() {
                cmd.env("MYWIMA_SOCKET", &data.state.ipc_socket_path);
            }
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

    let start_time = std::time::Instant::now();
    let mut output_damage_tracker = OutputDamageTracker::from_output(&output);
    let mut pointer_element = PointerElement::<GlesTexture>::new(backend.renderer());

    let wallpaper_buffer = element::load_wallpaper(backend.renderer(), config.wallpaper.as_deref(), size);
    println!("Wallpaper ready, entering while loop...");

    let mut title_texts = std::collections::HashMap::<smithay::desktop::Window, crate::element::TitleText>::new();

    backend.window().request_redraw();

    let is_running = std::rc::Rc::new(std::cell::Cell::new(true));
    let mut frame_count: u64 = 0;
    // Frame-timing stats (measure slowness): rolling 1s window.
    let mut stats_window_start = std::time::Instant::now();
    let mut stats_frames: u32 = 0;
    let mut stats_frame_ms_acc: f64 = 0.0;
    let mut stats_frame_ms_max: f64 = 0.0;
    // Key-repeat synthesis: a held, forwarded key wakes after the delay and
    // re-fires at the interval. (The compositor owns repeat on Wayland.)
    let repeat_delay = std::time::Duration::from_millis(data.state.config.keyboard.repeat_delay_ms);
    let repeat_interval = std::time::Duration::from_millis(data.state.config.keyboard.repeat_rate_ms);
    let mut held_key: Option<(smithay::input::keyboard::Keycode, std::time::Instant)> = None;
    let uptime_origin = std::time::Instant::now();
    // Honor the attached display's refresh rate instead of hard-capping at 60
    // (which feels choppy on 120-144 Hz panels). Fall back to 60 Hz if the
    // refresh can't be determined. `MYWIMA_REFRESH_HZ` overrides the query,
    // because a nested Wayland window's `wl_output.mode` does not always carry
    // the parent compositor's real refresh (Hyprland at 144 Hz reports 60).
    let target_frame_period = {
        let override_hz = std::env::var("MYWIMA_REFRESH_HZ")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .map(|hz| hz.saturating_mul(1000)); // Hz -> mHz, like wl_output
        let hz = override_hz
            .or_else(|| {
                backend
                    .window()
                    .current_monitor()
                    .and_then(|m| m.refresh_rate_millihertz())
            })
            .unwrap_or(60_000);
        std::time::Duration::from_nanos((1_000_000_000_000_u64 / u64::from(hz.max(1000))) as u64)
    };
    eprintln!(
        "[winit-perf] target frame period {:.3}ms ({:.1} Hz)",
        target_frame_period.as_secs_f64() * 1000.0,
        1.0 / target_frame_period.as_secs_f64()
    );
    let mut next_deadline = std::time::Instant::now() + target_frame_period;

    let is_running_closure = is_running.clone();

    while is_running.get() {
        let is_running_action = is_running_closure.clone();
        let cur_win_size = backend.window_size();
        let cur_mode_size = output.current_mode().map(|m| m.size).unwrap_or(size);
        if cur_win_size != cur_mode_size && cur_win_size.w > 0 && cur_win_size.h > 0 {
            println!("[winit] Frame detected window size changed: {:?} -> {:?}", cur_mode_size, cur_win_size);
            let mode = Mode {
                size: cur_win_size,
                refresh: 60_000,
            };
            output.change_current_state(
                Some(mode),
                Some(Transform::Flipped180),
                Some(smithay::output::Scale::Fractional(1.0)),
                None,
            );
            data.state.space.map_output(&output, (0, 0));
            data.state.workspaces.refresh_geometry(&mut data.state.space);
            data.state.render_requested = true;
        }

        // 1. Process events from winit event loop
        let status = winit.dispatch_new_events(|event| {
            match event {
                WinitEvent::Resized { size, scale_factor: _ } => {
                    println!("[winit] Resized event: size={:?}, backend.window_size={:?}", size, backend.window_size());
                    let mode = Mode {
                        size,
                        refresh: 60_000,
                    };
                    output.change_current_state(
                        Some(mode),
                        Some(Transform::Flipped180),
                        Some(smithay::output::Scale::Fractional(1.0)),
                        None,
                    );
                    data.state.space.map_output(&output, (0, 0));
                    data.state.workspaces.refresh_geometry(&mut data.state.space);
                    data.state.render_requested = true;
                }
                WinitEvent::Input(event) => match event {
                InputEvent::Keyboard { event } => {
                    let serial = SERIAL_COUNTER.next_serial();
                    let time = Event::time_msec(&event);
                    let press_state = event.state();
                    let action = seat.get_keyboard().unwrap().input::<Action, _>(
                        &mut data.state,
                        event.key_code(),
                        press_state,
                        serial,
                        time,
                        |state, modifiers, handle| {
                            let keysym = handle.modified_sym();
                            let raw = keysym.raw();

                            if state.is_locked {
                                if press_state == KeyState::Pressed && modifiers.ctrl && modifiers.alt {
                                    if (keysyms::KEY_F1..=keysyms::KEY_F12).contains(&raw) {
                                        let vt = (raw - keysyms::KEY_F1 + 1) as i32;
                                        return FilterResult::Intercept(Action::ChangeVt(vt));
                                    }
                                    if raw == keysyms::KEY_BackSpace || raw == keysyms::KEY_q || raw == keysyms::KEY_Q {
                                        return FilterResult::Intercept(Action::Quit);
                                    }
                                }
                                return FilterResult::Forward;
                            }

                            if press_state == KeyState::Pressed {
                                if let Some(action) = crate::input::find_custom_action(&state.config.binds, modifiers, keysym) {
                                    return FilterResult::Intercept(action);
                                }
                            }

                            if press_state == KeyState::Pressed
                                && (keysym.raw() == keysyms::KEY_t || keysym.raw() == keysyms::KEY_T || keysym.raw() == keysyms::KEY_Return)
                                && state.config.workspace_modifier == modifiers
                            {
                                return FilterResult::Intercept(Action::Spawn(
                                    state.config.terminal.clone(),
                                ));
                            }

                            // App Launcher (Super + A -> fuzzel)
                            if press_state == KeyState::Pressed
                                && (keysym.raw() == keysyms::KEY_a || keysym.raw() == keysyms::KEY_A)
                                && state.config.workspace_modifier == modifiers
                            {
                                return FilterResult::Intercept(Action::Spawn(
                                    "fuzzel".to_string(),
                                ));
                            }

                            if press_state == KeyState::Pressed
                                && keysym.raw() >= keysyms::KEY_1
                                && keysym.raw() <= keysyms::KEY_9
                            {
                                let ws_idx = (keysym.raw() - keysyms::KEY_1) as usize;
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

                            if press_state == KeyState::Pressed {
                                let raw = keysym.raw();

                                if modifiers.ctrl && modifiers.alt {
                                    if (keysyms::KEY_F1..=keysyms::KEY_F12).contains(&raw) {
                                        let vt = (raw - keysyms::KEY_F1 + 1) as i32;
                                        return FilterResult::Intercept(Action::ChangeVt(vt));
                                    }
                                    if (keysyms::KEY_1..=keysyms::KEY_9).contains(&raw) {
                                        let vt = (raw - keysyms::KEY_1 + 1) as i32;
                                        return FilterResult::Intercept(Action::ChangeVt(vt));
                                    }
                                    if raw == keysyms::KEY_BackSpace || raw == keysyms::KEY_Escape || raw == keysyms::KEY_q || raw == keysyms::KEY_Q {
                                        return FilterResult::Intercept(Action::Quit);
                                    }
                                }

                                // Close Window (Super + Shift + C or Super + C)
                                if (raw == keysyms::KEY_c || raw == keysyms::KEY_C)
                                    && (state.config.workspace_move_window_modifier == modifiers
                                        || state.config.workspace_modifier == modifiers)
                                {
                                    return FilterResult::Intercept(Action::CloseWindow);
                                }

                                // Window Swapping (Super + Shift + J / Super + Shift + K)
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

                                // Focus Navigation (Super + J / Super + K)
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

                                // Fullscreen Toggle (Super + F)
                                if (raw == keysyms::KEY_f || raw == keysyms::KEY_F)
                                    && state.config.workspace_modifier == modifiers
                                {
                                    return FilterResult::Intercept(Action::ToggleFullscreen);
                                }

                                // Layout Mode Toggle (Super + Alt + Space)
                                if raw == keysyms::KEY_space && modifiers.logo && modifiers.alt && !modifiers.ctrl {
                                    return FilterResult::Intercept(Action::ToggleLayoutMode);
                                }

                                // Restore last minimized window (Super + U)
                                if (raw == keysyms::KEY_u || raw == keysyms::KEY_U)
                                    && state.config.workspace_modifier == modifiers
                                {
                                    return FilterResult::Intercept(Action::RestoreMinimized);
                                }

                                if (raw == keysyms::KEY_q || raw == keysyms::KEY_Q)
                                    && state.config.workspace_move_window_modifier == modifiers
                                {
                                    return FilterResult::Intercept(Action::Quit);
                                }
                            }

                            FilterResult::Forward
                        },
                    );

                    // Key-repeat synthesis bookkeeping.
                    let keycode = event.key_code();
                    if press_state == KeyState::Pressed && action.is_none() {
                        held_key = Some((keycode, std::time::Instant::now() + repeat_delay));
                    } else if press_state == KeyState::Released
                        && held_key.map(|(k, _)| k == keycode).unwrap_or(false)
                    {
                        held_key = None;
                    }

                    if let Some(action) = action {
                        data.state.dispatch_action(action);
                        if data.state.should_quit {
                            is_running_action.set(false);
                        }
                    }
                }

                InputEvent::PointerButton { event, .. } => {
                    let pointer = seat.get_pointer().unwrap();
                    let keyboard = seat.get_keyboard().unwrap();
                    let button = event.button_code();
                    let button_state = event.state();
                    let serial = SERIAL_COUNTER.next_serial();

                    if button_state == ButtonState::Pressed && !data.state.is_locked && !pointer.is_grabbed() {
                        let modifiers = keyboard.modifier_state();
                        let is_super_held = data.state.config.workspace_modifier == &modifiers
                            || data.state.config.workspace_move_window_modifier == &modifiers;

                        // Built-in bar (top bar / dock / popups) gets first refusal.
                        if data.state.config.builtin_bar && button == 0x110 {
                            let cur_scale = output.current_scale().fractional_scale();
                            let out_logical = output.current_mode().map(|m| m.size).unwrap_or(size).to_f64().to_logical(cur_scale).to_i32_round();
                            if crate::bar::pointer_press(&mut data.state, out_logical) {
                                return;
                            }
                        }

                        let output_geo = data.state.space.output_geometry(&output).unwrap();
                        // Check if pointer hit a server-side window titlebar or action buttons
                        // Button layout from right to left: Close (btn_w=26), Maximize (btn_w=26), Minimize (btn_w=26)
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
                                let max_tb_x = (output_geo.size.w - w).max(0);
                                let max_tb_y = (output_geo.size.h - 30).max(0);
                                let tb_x = loc.x.clamp(0, max_tb_x);
                                let tb_y = (loc.y - 30).clamp(0, max_tb_y);
                                let w = w.min((output_geo.size.w - tb_x).max(1));
                                let btn_w = 26;
                                let close_x = tb_x + w - btn_w;
                                let max_x = close_x - btn_w;
                                let min_x = max_x - btn_w;

                                let px = data.state.pointer_location.x as i32;
                                let py = data.state.pointer_location.y as i32;
                                if py >= tb_y && py < tb_y + 30 && px >= tb_x && px < tb_x + w {
                                    let action = if px >= close_x {
                                        0 // Close
                                    } else if px >= max_x {
                                        1 // Maximize
                                    } else if px >= min_x {
                                        2 // Minimize
                                    } else {
                                        3 // Titlebar Drag
                                    };
                                    dec_hit = Some((window.clone(), loc, action));
                                    break;
                                }
                            }
                        }

                        if let Some((window, loc, action)) = dec_hit {
                            if button == 0x110 {
                                match action {
                                    0 => { // Close
                                        crate::workspace::close_window(&window);
                                    }
                                    1 => { // Maximize / Unmaximize
                                        if data.state.workspaces.get_active_window().as_ref() == Some(&window)
                                            && data.state.workspaces.is_fullscreen()
                                        {
                                            data.state.workspaces.toggle_fullscreen(&mut data.state.space);
                                        } else {
                                            data.state.workspaces.maximize_window(&window, &mut data.state.space);
                                        }
                                        data.state.render_requested = true;
                                    }
                                    2 => { // Minimize
                                        data.state.workspaces.minimize_window(&window, &mut data.state.space);
                                        data.state.render_requested = true;
                                    }
                                    _ => { // Titlebar Drag / Move
                                        data.state.activate_window(&window);
                                        let was_tiled = data.state.workspaces.is_window_tiled(&window);
                                        data.state.grab_mode = Some(crate::state::GrabMode::Move {
                                            window,
                                            initial_window_location: loc,
                                            initial_pointer_location: data.state.pointer_location,
                                            was_tiled,
                                        });
                                    }
                                }
                                return;
                            }
                        }

                        let layer_under = {
                            let map = smithay::desktop::layer_map_for_output(&output);
                            map.layer_under(smithay::wayland::shell::wlr_layer::Layer::Overlay, data.state.pointer_location)
                                .or_else(|| map.layer_under(smithay::wayland::shell::wlr_layer::Layer::Top, data.state.pointer_location))
                                .or_else(|| map.layer_under(smithay::wayland::shell::wlr_layer::Layer::Bottom, data.state.pointer_location))
                                .cloned()
                        };

                        let under = data
                            .state
                            .space
                            .element_under(data.state.pointer_location)
                            .map(|(w, l)| (w.clone(), l));

                        if let Some(ref layer) = layer_under {
                            if layer.can_receive_keyboard_focus() {
                                keyboard.set_focus(&mut data.state, Some(crate::state::FocusTarget(layer.wl_surface().clone())), serial);
                            }
                        } else if let Some((window, loc)) = under {
                            data.state.activate_window(&window);

                            let screen_bounds = crate::workspace::usable_output_bounds(&data.state.space, &data.state.config);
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
                                // Super + Left Button (0x110): Move Grab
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
                                // Super + Right Button (0x111): Resize Grab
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
                            keyboard.set_focus(&mut data.state, Option::<crate::state::FocusTarget>::None, serial);
                        }
                    } else if button_state == ButtonState::Released {
                        crate::bar::pointer_release(&mut data.state);
                        if let Some(grab) = data.state.grab_mode.take() {
                            match grab {
                                crate::state::GrabMode::Move { window, was_tiled, .. } => {
                                    if was_tiled {
                                        data.state.workspaces.refresh_geometry(&mut data.state.space);
                                        data.state.render_requested = true;
                                    } else {
                                        let snapped = data.state.workspaces.finish_snap_drag(
                                            &window,
                                            data.state.pointer_location.x,
                                            data.state.pointer_location.y,
                                            &mut data.state.space,
                                        );
                                        if !snapped {
                                            if let Some(loc) = data.state.space.element_location(&window) {
                                                data.state.workspaces.record_floating_pos(
                                                    data.state.workspaces.active(),
                                                    &window,
                                                    (loc.x, loc.y),
                                                );
                                            }
                                        }
                                        data.state.render_requested = true;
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

                InputEvent::PointerMotionAbsolute { event, .. } => {
                    let output_geo = data.state.space.output_geometry(&output).unwrap();
                    let raw_pointer_location = event.position_transformed(output_geo.size);
                    let prev_pointer_location = data.state.pointer_location;
                    let raw_delta = raw_pointer_location - prev_pointer_location;
                    let pointer = seat.get_pointer().unwrap();

                    if data.state.grab_mode.is_none() && !data.state.is_locked {
                        let (constrained_loc, is_locked) =
                            data.state.constrain_pointer_motion(&pointer, raw_pointer_location);
                        if is_locked {
                            let focus = pointer
                                .current_focus()
                                .map(|f| {
                                    let origin = data.state.surface_global_origin(&f.0);
                                    (f, origin)
                                });
                            if raw_delta.x != 0.0 || raw_delta.y != 0.0 {
                                pointer.relative_motion(
                                    &mut data.state,
                                    focus,
                                    &smithay::input::pointer::RelativeMotionEvent {
                                        delta: raw_delta,
                                        delta_unaccel: raw_delta,
                                        utime: event.time(),
                                    },
                                );
                                pointer.frame(&mut data.state);
                            }
                            return;
                        }
                        data.state.pointer_location = constrained_loc;
                    } else {
                        data.state.pointer_location = raw_pointer_location;
                    }
                    let pointer_location = data.state.pointer_location;

                    // Hover-reveal dock follows the pointer.
                    crate::bar::update_dock_hover(&mut data.state, output_geo.size);

                    // Quick-settings slider drags consume motion outright.
                    if data.state.bar.slider_drag.is_some() {
                        let out_logical = crate::bar::logical_output_size(&data.state, output_geo.size);
                        if crate::bar::pointer_motion(&mut data.state, out_logical) {
                            return;
                        }
                    }

                    if let Some(ref grab) = data.state.grab_mode {
                        match grab {
                            crate::state::GrabMode::Move {
                                window,
                                initial_window_location,
                                initial_pointer_location,
                                was_tiled,
                            } => {
                                if !*was_tiled {
                                    let dist_sq = (pointer_location.x - initial_pointer_location.x).powi(2)
                                        + (pointer_location.y - initial_pointer_location.y).powi(2);
                                    if dist_sq > 64.0 && data.state.workspaces.is_window_snapped(window) {
                                        let win_clone = window.clone();
                                        if let Some((rx, ry)) = data.state.workspaces.restore_pre_snap_on_drag(
                                            &win_clone,
                                            pointer_location.x,
                                            pointer_location.y,
                                            &mut data.state.space,
                                        ) {
                                            if let Some(crate::state::GrabMode::Move {
                                                initial_window_location: ref mut iwloc,
                                                initial_pointer_location: ref mut iploc,
                                                ..
                                            }) = data.state.grab_mode
                                            {
                                                *iwloc = (rx, ry).into();
                                                *iploc = pointer_location;
                                            }
                                            data.state.render_requested = true;
                                            return;
                                        }
                                    }
                                }
                                let delta_x = (pointer_location.x - initial_pointer_location.x) as i32;
                                let delta_y = (pointer_location.y - initial_pointer_location.y) as i32;
                                let geo = window.geometry().size;
                                let bounds = crate::workspace::usable_output_bounds(&data.state.space, &data.state.config).unwrap_or(output_geo);
                                let tb_offset = if data.state.workspaces.is_ssd(window) { crate::workspace::TITLEBAR_HEIGHT } else { 0 };
                                let (nx, ny) = crate::workspace::clamp_drag_location(
                                    bounds,
                                    geo,
                                    tb_offset,
                                    (initial_window_location.x + delta_x, initial_window_location.y + delta_y),
                                );
                                data.state.space.map_element(window.clone(), (nx, ny), false);
                                if !*was_tiled {
                                    let win_clone = window.clone();
                                    data.state.workspaces.update_snap_preview(
                                        &win_clone,
                                        pointer_location.x,
                                        pointer_location.y,
                                        &data.state.space,
                                    );
                                }
                            }
                            crate::state::GrabMode::Resize {
                                window,
                                initial_window_size,
                                initial_pointer_location,
                                was_tiled,
                            } => {
                                if *was_tiled {
                                    data.state.workspaces.adjust_tiled_split_for_edge(
                                        window,
                                        crate::state::ResizeEdge::BottomRight,
                                        pointer_location.x,
                                        pointer_location.y,
                                        &mut data.state.space,
                                    );
                                } else {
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
                            }
                            crate::state::GrabMode::EdgeResize {
                                window,
                                edge,
                                initial_window_location,
                                initial_window_size,
                                initial_pointer_location,
                                was_tiled,
                            } => {
                                if *was_tiled {
                                    data.state.workspaces.adjust_tiled_split_for_edge(
                                        window,
                                        *edge,
                                        pointer_location.x,
                                        pointer_location.y,
                                        &mut data.state.space,
                                    );
                                } else {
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
                        }
                        let pointer = seat.get_pointer().unwrap();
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

                    let pointer = seat.get_pointer().unwrap();
                    let surface_under_pointer = if data.state.is_locked {
                        data.state.set_cursor_override(None, true);
                        data.state.lock_surfaces.values().next().and_then(|lock| {
                            smithay::desktop::utils::under_from_surface_tree(
                                lock.wl_surface(),
                                pointer_location,
                                (0, 0),
                                WindowSurfaceType::ALL,
                            )
                            .map(|(s, p)| (s, p.to_f64()))
                        })
                    } else {
                        let element_with_location = data.state.space.element_under(pointer_location);

                        // Server-side cursor override for window resize edges.
                        // Applied after the surface under the pointer is known
                        // (below); otherwise the client's `set_cursor` icon is
                        // left untouched.
                        let edge_override = element_with_location.as_ref().and_then(|(window, loc)| {
                            let screen_bounds = crate::workspace::usable_output_bounds(&data.state.space, &data.state.config);
                            detect_resize_edge(*loc, window.geometry().size, pointer_location, 8, screen_bounds)
                                .map(|edge| CursorImageStatus::Named(cursor_for_edge(edge)))
                        });

                        let layer_surface_under = {
                            let map = smithay::desktop::layer_map_for_output(&output);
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
                        };

                        let under = layer_surface_under.or_else(|| {
                            element_with_location.and_then(|(window, location)| {
                                data.state
                                    .workspaces
                                    .set_active_window(data.state.workspaces.active(), window.clone());

                                window
                                    .surface_under(
                                        pointer_location - location.to_f64(),
                                        WindowSurfaceType::ALL,
                                    )
                                    .map(|(s, p)| (s, p.to_f64() + location.to_f64()))
                            })
                        });

                        data.state.set_cursor_override(edge_override, under.is_some());
                        under
                    };
                    let serial = SERIAL_COUNTER.next_serial();
                    let focus_target = surface_under_pointer.map(|(s, p)| (crate::state::FocusTarget(s), p));
                    if let Some((ref tgt, origin)) = focus_target {
                        data.state.maybe_activate_pointer_constraint(
                            &pointer,
                            &tgt.0,
                            pointer_location - origin,
                        );
                    }
                    pointer.motion(
                        &mut data.state,
                        focus_target.clone(),
                        &MotionEvent {
                            location: pointer_location,
                            serial,
                            time: event.time_msec(),
                        },
                    );
                    if raw_delta.x != 0.0 || raw_delta.y != 0.0 {
                        pointer.relative_motion(
                            &mut data.state,
                            focus_target,
                            &smithay::input::pointer::RelativeMotionEvent {
                                delta: raw_delta,
                                delta_unaccel: raw_delta,
                                utime: event.time(),
                            },
                        );
                    }
                    pointer.frame(&mut data.state);
                }

                InputEvent::PointerAxis { event, .. } => {
                    let pointer = seat.get_pointer().unwrap();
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
                    // Delimit the scroll gesture so clients apply it immediately
                    // rather than buffering until a later event (e.g. button
                    // release). Without wl_pointer.frame GTK/toolkits hold scroll.
                    pointer.frame(&mut data.state);
                }

                _ => {}
            }
            WinitEvent::CloseRequested => {
                println!("Host window requested close!");
                is_running_action.set(false);
            }
            _ => {}
        }});

        match status {
            PumpStatus::Continue => (),
            PumpStatus::Exit(code) => {
                println!("winit dispatch_new_events returned PumpStatus::Exit({:?})", code);
                let _ = std::io::stdout().flush();
                break;
            }
        }

        // 2. Dispatch Wayland sockets & clients
        event_loop.dispatch(Some(Duration::from_millis(1)), &mut data)?;
        let _ = data.display.dispatch_clients(&mut data.state);
        let _ = data.display.flush_clients();

        if data.state.workspaces.has_dead_window() {
            data.state.workspaces.refresh_geometry(&mut data.state.space);
            data.state.render_requested = true;
        }

        if data
            .state
            .workspaces
            .tick_animations(&mut data.state.space, std::time::Instant::now())
        {
            data.state.render_requested = true;
        }

        // 3. Render frame
        let loop_start = std::time::Instant::now();
        let age = backend.buffer_age().unwrap_or(0);

        let render_damage = {
            let (mut renderer, mut framebuffer) = backend.bind().unwrap();

            pointer_element.set_current_delay(&data.state.clock);
            pointer_element.set_status(data.state.cursor_status.clone());

            let scale = Scale::from(output.current_scale().fractional_scale());
            let cursor_pos = data.state.pointer_location;
            let cursor_pos_scaled = cursor_pos.to_physical(scale).to_i32_round();

            let mut elements = Vec::<MyRenderElement>::new();

            // 1. Pointer element (topmost) — draw at 1.0 since cursor_pos is
            // already physical pixels and the texture is physical-sized.
            elements.extend(pointer_element.render_elements::<MyRenderElement>(
                renderer,
                cursor_pos_scaled,
                smithay::utils::Scale::from(1.0),
                1.0,
            ));
            let cursor_elem_count = elements.len();

            let output_mode_size = output.current_mode().map(|m| m.size).unwrap_or(size);
            let output_logical = output_mode_size.to_f64().to_logical(scale).to_i32_round();

            if data.state.is_locked {
                for lock_surface in data.state.lock_surfaces.values() {
                    let lock_elems = smithay::backend::renderer::element::surface::render_elements_from_surface_tree(
                        renderer,
                        lock_surface.wl_surface(),
                        (0, 0),
                        1.0,
                        1.0,
                        smithay::backend::renderer::element::Kind::Unspecified,
                    );
                    for elem in lock_elems {
                        elements.push(MyRenderElement::Surface(elem));
                    }
                }
            } else {
            // 2. Chrome: built-in Material 3 bar (top bar + popups + dock).
            if data.state.config.builtin_bar {
                elements.extend(crate::bar::render_bar(renderer, &mut data.state, output_logical));
            }

            // 3. Window borders from active workspace (skip CSD clients)
            elements.extend(
                data.state
                    .workspaces
                    .render_elements(
                        &data.state.space,
                        renderer,
                        &data.state.csd_windows,
                    ),
            );

            // Eagerly drop cached title texts for windows that are gone:
            if data.state.clear_title_cache {
                data.state.clear_title_cache = false;
                title_texts.clear();
            } else {
                title_texts.retain(|w, _| w.alive() && data.state.space.elements().any(|e| *e == *w));
            }

            // 4. Server-side window decorations (titlebar + close button) drawn on top of windows
            for window in data.state.space.elements() {
                if !window.alive() {
                    continue;
                }
                if data.state.workspaces.is_fullscreen() {
                    continue;
                }
                if !data.state.workspaces.is_ssd(window) {
                    continue;
                }
                if let Some(geom) = data.state.space.element_geometry(window) {
                    // Skip until the client commits a real size (avoid a bogus
                    // titlebar during slow client startup, e.g. Tor).
                    if geom.size.w <= 0 || geom.size.h <= 0 {
                        continue;
                    }
                    let title = crate::workspace::window_title_and_app_id(window).0;
                    let w = geom.size.w.max(60);
                    let max_tb_x = (output_logical.w - w).max(0);
                    let max_tb_y = (output_logical.h - 30).max(0);
                    let tb_x = geom.loc.x.clamp(0, max_tb_x);
                    let tb_y = (geom.loc.y - 30).clamp(0, max_tb_y);
                    let w = w.min((output_logical.w - tb_x).max(1));
                    let entry = title_texts
                        .entry(window.clone())
                        .or_insert_with(|| crate::element::TitleText::build(renderer, &title, None));
                    if entry.title != title {
                        *entry = crate::element::TitleText::build(renderer, &title, Some(entry));
                    }
                    for dec in crate::element::create_titlebar_elements(
                        renderer,
                        tb_x,
                        tb_y,
                        w,
                        entry,
                        &data.state.config,
                    ) {
                        elements.push(dec);
                    }
                }
            }

            // 3. Space windows and Layer-shell surfaces (Overlay, Top, Windows, Bottom, Background)
            if let Ok(space_elements) = smithay::desktop::space::space_render_elements(
                renderer,
                [&data.state.space],
                &output,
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
                elements.push(MyRenderElement::from(element::create_wallpaper_element(
                    buffer,
                    img_size,
                    output_logical,
                )));
            }
            }

            let clear_color = if data.state.is_locked {
                [0.0, 0.0, 0.0, 1.0]
            } else {
                [0.118, 0.118, 0.180, 1.0]
            };

            let render_res = output_damage_tracker
                .render_output(
                    renderer,
                    &mut framebuffer,
                    age,
                    elements.as_slice(),
                    clear_color,
                )
                .unwrap();

            let dmg = render_res.damage;
            drop(framebuffer);

            if !data.state.pending_screencopies.is_empty() || data.state.pending_screenshot.is_some() {
                if let Some(res) = crate::screencopy::process_pending_captures(
                    renderer,
                    output_mode_size,
                    scale.x,
                    elements.as_slice(),
                    cursor_elem_count,
                    clear_color,
                    &mut data.state.pending_screencopies,
                    &mut data.state.pending_screenshot,
                ) {
                    match res {
                        Ok(path) => {
                            println!("[screenshot] saved {}", path);
                            data.state.emit_ipc_event(
                                "system",
                                "screenshot.saved",
                                serde_json::json!({ "path": path }),
                            );
                        }
                        Err(e) => eprintln!("[screenshot] failed: {e}"),
                    }
                }
            }

            dmg
        };

        // 4. Send frame callbacks to windows and flush so clients begin drawing next frame immediately
        data.state.send_frames(start_time.elapsed().as_millis() as u32);
        data.state.space.refresh();
        data.display.flush_clients().unwrap();

        // 5. Submit the back buffer to the display with damaged regions
        backend.submit(render_damage.as_deref().map(|v| v.as_slice())).unwrap();
        backend.window().request_redraw();

        frame_count += 1;

        // Per-frame timing (measure slowness). `loop_start` is captured at the
        // top of this frame, before the artificial vsync sleep below, so dt
        // below is the real render+processing cost and fps is the delivered
        // cadence.
        {
            let dt_ms = loop_start.elapsed().as_nanos() as f64 / 1e6;
            stats_frames += 1;
            stats_frame_ms_acc += dt_ms;
            if dt_ms > stats_frame_ms_max {
                stats_frame_ms_max = dt_ms;
            }
            if stats_window_start.elapsed().as_secs_f64() >= 1.0 {
                let win = stats_window_start.elapsed().as_secs_f64();
                let fps = stats_frames as f64 / win.max(1e-6);
                let avg = stats_frame_ms_acc / stats_frames.max(1) as f64;
                println!(
                    "[winit-perf] frames={} fps={:.1} avg={:.2}ms max={:.2}ms mapped={}",
                    stats_frames,
                    fps,
                    avg,
                    stats_frame_ms_max,
                    data.state.space.elements().count()
                );
                let _ = std::io::stdout().flush();
                stats_window_start = std::time::Instant::now();
                stats_frames = 0;
                stats_frame_ms_acc = 0.0;
                stats_frame_ms_max = 0.0;
            }
        }

        // Synthesize repeats for a held, forwarded key.
        if let Some((kc, due)) = held_key {
            let now = std::time::Instant::now();
            if now >= due {
                if let Some(keyboard) = seat.get_keyboard() {
                    let serial = SERIAL_COUNTER.next_serial();
                    let time_ms = uptime_origin.elapsed().as_millis() as u32;
                    keyboard.input_forward(&mut data.state, kc, KeyState::Pressed, serial, time_ms, false);
                }
                held_key = Some((kc, now + repeat_interval));
            }
        }

        if frame_count == 1 || frame_count % 300 == 0 {
            println!(
                "[winit] Active rendering frame #{} | Windows mapped: {}",
                frame_count,
                data.state.space.elements().count()
            );
            let _ = std::io::stdout().flush();
        }

        // Throttle to the display's refresh rate if VSync did not sleep. The
        // deadline advances by exactly one period per frame so sleep overshoot
        // (~1 ms) does not accumulate into a lower frame rate.
        next_deadline += target_frame_period;
        let now = std::time::Instant::now();
        if now < next_deadline {
            std::thread::sleep(next_deadline - now);
        } else if now.duration_since(next_deadline) > target_frame_period {
            // Fell more than a frame behind: resync rather than burst.
            next_deadline = now;
        }
    }

    Ok(())
}
