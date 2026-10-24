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
        wayland_server::{Display, protocol::wl_surface::WlSurface},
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
    mut event_loop: EventLoop<data::Data>,
    display: Display<state::State>,
    config: Rc<Config>,
    socket_name: OsString,
) -> anyhow::Result<()> {
    println!("Starting Winit backend window...");
    let dh = display.handle();

    // ----------------- Global Objects ---------------
    let (state, seat) = state::State::new(&dh, config.clone())?;

    let mut data = data::Data { display, state };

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

    // Clock text rasterised once per second, cached across frames.
    let mut clock_text: Option<crate::element::ClockText> = None;
    let mut title_texts = std::collections::HashMap::<smithay::desktop::Window, crate::element::TitleText>::new();

    backend.window().request_redraw();

    let is_running = std::rc::Rc::new(std::cell::Cell::new(true));
    let mut frame_count: u64 = 0;

    let is_running_closure = is_running.clone();
    let socket_name_clone = socket_name.clone();

    while is_running.get() {
        let is_running_action = is_running_closure.clone();
        let socket_name_action = socket_name_clone.clone();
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
                            }

                            FilterResult::Forward
                        },
                    );

                    if let Some(action) = action {
                        match action {
                            Action::WorkspaceSetActive(workspace) => {
                                data.state.workspaces.set_active(workspace, &mut data.state.space);
                                if let Some(w) = data.state.workspaces.get_active_window() {
                                    data.state.activate_window(&w);
                                } else {
                                    let serial = SERIAL_COUNTER.next_serial();
                                    if let Some(keyboard) = data.state.seat.get_keyboard() {
                                        keyboard.set_focus(&mut data.state, Option::<WlSurface>::None, serial);
                                    }
                                }
                            }
                            Action::WindowSetWorkspace(workspace) => {
                                data.state.workspaces.move_window(workspace, &mut data.state.space);
                                if let Some(w) = data.state.workspaces.get_active_window() {
                                    data.state.activate_window(&w);
                                } else {
                                    let serial = SERIAL_COUNTER.next_serial();
                                    if let Some(keyboard) = data.state.seat.get_keyboard() {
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
                                if let Some(w) = data.state.workspaces.get_active_window() {
                                    data.state.workspaces.toggle_float(
                                        data.state.workspaces.active(),
                                        &w,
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
                                        cmd.arg("-o").arg("allow_remote_control=no");
                                    }
                                    cmd.env("WAYLAND_DISPLAY", &socket_name_action);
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
                            }
                            Action::Quit => {
                                println!("Exiting compositor upon user request...");
                                is_running_action.set(false);
                            }
                        }
                    }
                }

                InputEvent::PointerButton { event, .. } => {
                    let pointer = seat.get_pointer().unwrap();
                    let keyboard = seat.get_keyboard().unwrap();
                    let button = event.button_code();
                    let button_state = event.state();
                    let serial = SERIAL_COUNTER.next_serial();

                    if button_state == ButtonState::Pressed {
                        let modifiers = keyboard.modifier_state();
                        let is_super_held = data.state.config.workspace_modifier == &modifiers
                            || data.state.config.workspace_move_window_modifier == &modifiers;

                        let ptr_loc = data.state.pointer_location;
                        let cur_scale = output.current_scale().fractional_scale();
                        let out_h: i32 = output.current_mode().map(|m| m.size).unwrap_or(size).to_f64().to_logical(cur_scale).to_i32_round().h;
                        let btn_y_min = (out_h - 25) as f64;
                        let btn_y_max = (out_h - 5) as f64;
                        if button == 0x110 && ptr_loc.x >= 10.0 && ptr_loc.x <= 100.0 && ptr_loc.y >= btn_y_min && ptr_loc.y <= btn_y_max {
                            eprintln!("[winit] Status bar click -> terminal");
                            let mut cmd = std::process::Command::new(&data.state.config.terminal);
                            if data.state.config.terminal == "kitty" {
                                cmd.arg("--single-instance=false");
                                cmd.arg("-o").arg("allow_remote_control=no");
                            }
                            cmd.env("WAYLAND_DISPLAY", &socket_name_action);
                            cmd.env("QT_QPA_PLATFORM", "wayland;xcb");
                            cmd.env("QT_WAYLAND_SHELL_INTEGRATION", "xdg-shell");
                            cmd.env("GDK_BACKEND", "wayland,x11");
                            cmd.env(
                                "XDG_RUNTIME_DIR",
                                std::env::var("XDG_RUNTIME_DIR")
                                    .unwrap_or_else(|_| "/run/user/1000".into()),
                            );
                            if let Err(err) = cmd.spawn() {
                                eprintln!("Failed to spawn terminal: {}", err);
                            }
                            return;
                        }

                        let output_geo = data.state.space.output_geometry(&output).unwrap();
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
                                let max_tb_x = (output_geo.size.w - w).max(0);
                                let max_tb_y = (output_geo.size.h - 30).max(0);
                                let tb_x = loc.x.clamp(0, max_tb_x);
                                let tb_y = (loc.y - 30).clamp(0, max_tb_y);
                                let w = w.min((output_geo.size.w - tb_x).max(1));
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
                                keyboard.set_focus(&mut data.state, Some(layer.wl_surface().clone()), serial);
                            }
                        } else if let Some((window, loc)) = under {
                            data.state.activate_window(&window);

                            let screen_bounds = data.state.space.output_geometry(&output).map(|mut geo| {
                                geo.size.h = geo.size.h.saturating_sub(30); // Status bar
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
                            keyboard.set_focus(&mut data.state, Option::<WlSurface>::None, serial);
                        }
                    } else if button_state == ButtonState::Released {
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
                                        // Snap back to strict tiling layout on release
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
                    let pointer_location = event.position_transformed(output_geo.size);

                    data.state.pointer_location = pointer_location;

                    if let Some(ref grab) = data.state.grab_mode {
                        match grab {
                            crate::state::GrabMode::Move {
                                window,
                                initial_window_location,
                                initial_pointer_location,
                                was_tiled: _,
                            } => {
                                let delta_x = (pointer_location.x - initial_pointer_location.x) as i32;
                                let delta_y = (pointer_location.y - initial_pointer_location.y) as i32;
                                let geo = window.geometry().size;
                                let nx = (initial_window_location.x + delta_x)
                                    .clamp(0, output_geo.size.w.saturating_sub(geo.w).max(0));
                                let ny = (initial_window_location.y + delta_y)
                                    .clamp(0, (output_geo.size.h - 30).saturating_sub(geo.h).max(0));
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
                                was_tiled: _,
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
                    let element_with_location = data.state.space.element_under(pointer_location);

                    // Update cursor icon if hovering over window resize edge
                    if let Some((ref window, loc)) = element_with_location {
                        let screen_bounds = data.state.space.output_geometry(&output).map(|mut geo| {
                            geo.size.h = geo.size.h.saturating_sub(30); // Status bar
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

                    let surface_under_pointer = layer_surface_under.or_else(|| {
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

            let output_mode_size = output.current_mode().map(|m| m.size).unwrap_or(size);
            let output_logical = output_mode_size.to_f64().to_logical(scale).to_i32_round();

            // 2. Chrome: terminal button, clock, status bar.
            {
                for elem in crate::element::create_terminal_button_elements(&mut renderer, output_logical) {
                    elements.push(elem);
                }
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
                let time_str = format!("{:02}:{:02}:{:02}", (now / 3600) % 24, (now / 60) % 60, now % 60);
                let clock = clock_text.get_or_insert_with(|| {
                    crate::element::ClockText::build(&time_str, None)
                });
                if clock.time != time_str {
                    *clock = crate::element::ClockText::build(&time_str, Some(clock));
                }
                if let Some(clock_element) = crate::element::create_clock_element_from_text(renderer, clock, output_logical) {
                    elements.push(MyRenderElement::from(clock_element));
                }
                elements.push(MyRenderElement::from(crate::element::create_statusbar_element(renderer, output_logical)));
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
                if let Some(loc) = data.state.space.element_location(window) {
                    let geo = window.geometry();
                    let title = window
                        .toplevel()
                        .and_then(|t| {
                            smithay::wayland::compositor::with_states(t.wl_surface(), |states| {
                                states
                                    .data_map
                                    .get::<smithay::wayland::shell::xdg::XdgToplevelSurfaceData>()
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
                    let w = w.min((output_logical.w - tb_x).max(1));
                    let entry = title_texts
                        .entry(window.clone())
                        .or_insert_with(|| crate::element::TitleText::build(&title, None));
                    if entry.title != title {
                        *entry = crate::element::TitleText::build(&title, Some(entry));
                    }
                    for dec in crate::element::create_titlebar_elements(
                        renderer,
                        tb_x,
                        tb_y,
                        w,
                        entry,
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

            let render_res = output_damage_tracker
                .render_output(
                    renderer,
                    &mut framebuffer,
                    age,
                    elements.as_slice(),
                    [0.118, 0.118, 0.180, 1.0],
                )
                .unwrap();

            render_res.damage
        };

        // 4. Send frame callbacks to windows and flush so clients begin drawing next frame immediately
        data.state.send_frames(start_time.elapsed().as_millis() as u32);
        data.state.space.refresh();
        data.display.flush_clients().unwrap();

        // 5. Submit the back buffer to the display with damaged regions
        backend.submit(render_damage.as_deref().map(|v| v.as_slice())).unwrap();
        backend.window().request_redraw();

        frame_count += 1;
        if frame_count == 1 || frame_count % 300 == 0 {
            println!(
                "[winit] Active rendering frame #{} | Windows mapped: {}",
                frame_count,
                data.state.space.elements().count()
            );
            let _ = std::io::stdout().flush();
        }

        // Throttle to 60 FPS if VSync did not sleep
        let elapsed = loop_start.elapsed();
        if elapsed < Duration::from_millis(16) {
            std::thread::sleep(Duration::from_millis(16) - elapsed);
        }
    }

    Ok(())
}
