use std::{
    collections::HashMap,
    ffi::OsString,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, Mutex,
    },
};

use smithay::{
    backend::input::{
        AbsolutePositionEvent, Axis, ButtonState, DeviceCapability, Event, InputEvent, KeyState,
        KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent, PointerMotionEvent,
    },
    backend::libinput::LibinputInputBackend,
    desktop::WindowSurfaceType,
    input::{
        keyboard::{keysyms, FilterResult},
        pointer::{AxisFrame, ButtonEvent, CursorIcon, CursorImageStatus, MotionEvent},
        Seat,
    },
    backend::session::Session,
    reexports::rustix::fs::OFlags,
    utils::{IsAlive, Logical, Physical, Point, Rectangle, SERIAL_COUNTER, Size},
    wayland::{compositor::with_states, shell::xdg::XdgToplevelSurfaceData},
};

use crate::{data, input::Action, state};
use super::KmsSession;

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
pub(crate) fn send_tap_click(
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
        pointer.frame(state);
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
/// Held key for repeat synthesis, shared with the KMS main loop which drives the
/// timing. u32::MAX == no key held.
pub(crate) const REPEAT_NONE: u32 = u32::MAX;
pub(crate) static REPEAT_HELD_KEY: AtomicU32 = AtomicU32::new(REPEAT_NONE);


pub struct InputContext {
    pub seat: Seat<state::State>,
    pub primary_output_size: Size<i32, Physical>,
    pub socket_name: OsString,
    pub session: Rc<std::cell::RefCell<KmsSession>>,
    pub is_running: Arc<AtomicBool>,
    pub total_input_count: Arc<Mutex<u64>>,
    pub total_input_lock: Arc<Mutex<u64>>,
}

impl InputContext {
    pub fn process_event(&mut self, event: InputEvent<LibinputInputBackend>, data: &mut data::Data) {
        let seat_clone = &self.seat;
        let primary_output_size = self.primary_output_size;
        let primary_output_size_copy = self.primary_output_size;
        let socket_name_clone = &self.socket_name;
        let session_input = &self.session;
        let is_running_clone = &self.is_running;
        let total_input_count_clone = &self.total_input_count;
        let total_input_lock = &self.total_input_lock;

                // ponytail: TEMP-DIAG count every callback so heartbeat tells
                // "backend dead" (total stuck) from "stream empty" (total grows).
                *total_input_count_clone.lock().unwrap() += 1;
                let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
                if !matches!(event, InputEvent::DeviceAdded { .. } | InputEvent::DeviceRemoved { .. }) {
                    *total_input_lock.lock().unwrap() = now_ms;
                }
                match event {
                    InputEvent::Keyboard { event } => {
                        let serial = SERIAL_COUNTER.next_serial();
                        let time = Event::time_msec(&event);
                        let press_state = event.state();
                        eprintln!("[input] Keyboard event keycode={:?} state={:?}", event.key_code(), press_state);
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
                                eprintln!("[input] Keyboard keysym={:?} modifiers={:?}", keysym, modifiers);

                                if state.is_locked {
                                    if press_state == KeyState::Pressed && modifiers.ctrl && modifiers.alt {
                                        let raw = keysym.raw();
                                        if (keysyms::KEY_F1..=keysyms::KEY_F12).contains(&raw) {
                                            let vt = (raw - keysyms::KEY_F1 + 1) as i32;
                                            return FilterResult::Intercept(Action::ChangeVt(vt));
                                        }
                                        if (keysyms::KEY_1..=keysyms::KEY_9).contains(&raw) {
                                            let vt = (raw - keysyms::KEY_1 + 1) as i32;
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

                                    let raw = keysym.raw();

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
    
                                    // 6. Compositor exit shortcut (Super + Shift + Q; Ctrl+Alt+Q/Backspace above also exits)
                                    if (raw == keysyms::KEY_q || raw == keysyms::KEY_Q)
                                        && state.config.workspace_move_window_modifier == modifiers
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

                                    // 8c. Layout Mode Toggle (Super + Alt + Space)
                                    if raw == keysyms::KEY_space && modifiers.logo && modifiers.alt && !modifiers.ctrl {
                                        return FilterResult::Intercept(Action::ToggleLayoutMode);
                                    }

                                    // 8d. Restore last minimized window (Super + U)
                                    if (raw == keysyms::KEY_u || raw == keysyms::KEY_U)
                                        && state.config.workspace_modifier == modifiers
                                    {
                                        return FilterResult::Intercept(Action::RestoreMinimized);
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
    
                        let intercepted = action.is_some();
                        if let Some(action) = action {
                            // Intercepted by a compositor binding: never repeat it.
                            REPEAT_HELD_KEY.store(REPEAT_NONE, Ordering::SeqCst);
                            // ponytail: TEMP-DIAG log every intercepted shortcut.
                            eprintln!("[input] shortcut -> {action:?}");
                            if matches!(action, Action::Spawn(_))
                                && HELD_SPAWN.swap(true, std::sync::atomic::Ordering::SeqCst)
                            {
                                eprintln!("[spawn] filtered autorepeat");
                                return;
                            }
                            data.state.dispatch_action(action);
                            if let Some(vt) = data.state.pending_vt.take() {
                                println!("Switching to VT {}...", vt);
                                if let Err(err) = session_input.borrow_mut().change_vt(vt) {
                                    eprintln!("Failed to switch to VT {}: {:?}", vt, err);
                                }
                            }
                            if data.state.should_quit {
                                println!("Exiting compositor upon user request...");
                                is_running_clone.store(false, Ordering::SeqCst);
                            }
                        }

                        // Track a forwarded, held key so the main loop can
                        // synthesize typematic repeats. Wayland clients do not
                        // repeat on their own: the compositor owns repeat.
                        if !intercepted {
                            let raw = event.key_code().raw();
                            if press_state == KeyState::Pressed {
                                REPEAT_HELD_KEY.store(raw, Ordering::SeqCst);
                            } else if REPEAT_HELD_KEY.load(Ordering::SeqCst) == raw {
                                REPEAT_HELD_KEY.store(REPEAT_NONE, Ordering::SeqCst);
                            }
                        }
                    }
    
                    InputEvent::PointerButton { event, .. } => {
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
    
                        if ButtonState::Pressed == button_state && !data.state.is_locked && !pointer.is_grabbed() {
                            let modifiers = keyboard.modifier_state();
                            let is_super_held = data.state.config.workspace_modifier == &modifiers
                                || data.state.config.workspace_move_window_modifier == &modifiers;

                            // Built-in bar (top bar / dock / popups) gets first refusal.
                            if data.state.config.builtin_bar && button == 0x110 {
                                let out_logical = crate::bar::logical_output_size(
                                    &data.state,
                                    Size::from((primary_output_size.w, primary_output_size.h)),
                                );
                                if crate::bar::pointer_press(&mut data.state, out_logical) {
                                    return;
                                }
                            }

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
                                    let max_tb_x = (primary_output_size.w - w).max(0);
                                    let max_tb_y = (primary_output_size.h - 30).max(0);
                                    let tb_x = loc.x.clamp(0, max_tb_x);
                                    let tb_y = (loc.y - 30).clamp(0, max_tb_y);
                                    let w = w.min((primary_output_size.w - tb_x).max(1));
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
                                keyboard.set_focus(&mut data.state, Option::<crate::state::FocusTarget>::None, serial);
                            }
                        } else if ButtonState::Released == button_state {
                            crate::bar::pointer_release(&mut data.state);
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
                        pointer.frame(&mut data.state);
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

                        handle_pointer_motion(
                            data,
                            &seat_clone,
                            pointer_location,
                            Some((event.delta(), event.delta_unaccel(), event.time())),
                            primary_output_size_copy,
                            event.time_msec(),
                        );
                    }

                    InputEvent::PointerMotionAbsolute { event, .. } => {
                        let logical_size = Size::<i32, Logical>::from((
                            primary_output_size_copy.w,
                            primary_output_size_copy.h,
                        ));
                        let pointer_location = event.position_transformed(logical_size);
                        let delta = pointer_location - data.state.pointer_location;
                        handle_pointer_motion(
                            data,
                            &seat_clone,
                            pointer_location,
                            Some((delta, delta, event.time())),
                            primary_output_size_copy,
                            event.time_msec(),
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
                        // Delimit the scroll gesture (see winit backend note).
                        pointer.frame(&mut data.state);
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
    }
}

fn handle_pointer_motion(
    data: &mut data::Data,
    seat: &Seat<state::State>,
    raw_pointer_location: Point<f64, Logical>,
    rel_delta: Option<(Point<f64, Logical>, Point<f64, Logical>, u64)>,
    primary_output_size: Size<i32, Physical>,
    time_msec: u32,
) {
    let pointer = seat.get_pointer().unwrap();
    if data.state.grab_mode.is_none() && !data.state.is_locked {
        let (constrained_loc, is_locked) =
            data.state.constrain_pointer_motion(&pointer, raw_pointer_location);
        if is_locked {
            if let Some((delta, delta_unaccel, utime)) = rel_delta {
                if delta.x != 0.0 || delta.y != 0.0 || delta_unaccel.x != 0.0 || delta_unaccel.y != 0.0 {
                    let focus = pointer.current_focus().map(|f| {
                        let origin = data.state.surface_global_origin(&f.0);
                        (f, origin)
                    });
                    pointer.relative_motion(
                        &mut data.state,
                        focus,
                        &smithay::input::pointer::RelativeMotionEvent {
                            delta,
                            delta_unaccel,
                            utime,
                        },
                    );
                    pointer.frame(&mut data.state);
                }
            }
            return;
        }
        data.state.pointer_location = constrained_loc;
    } else {
        data.state.pointer_location = raw_pointer_location;
    }
    let pointer_location = data.state.pointer_location;

    // Hover-reveal dock follows the pointer.
    {
        let out_logical = crate::bar::logical_output_size(
            &data.state,
            Size::from((primary_output_size.w, primary_output_size.h)),
        );
        crate::bar::update_dock_hover(&mut data.state, out_logical);
    }

    // Quick-settings slider drags consume motion outright.
    if data.state.bar.slider_drag.is_some() {
        let out_logical = crate::bar::logical_output_size(
            &data.state,
            Size::from((primary_output_size.w, primary_output_size.h)),
        );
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
                let bounds = crate::workspace::usable_output_bounds(&data.state.space, &data.state.config)
                    .unwrap_or_else(|| Rectangle::new((0, 0).into(), Size::from((primary_output_size.w, primary_output_size.h))));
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
                    data.state.render_requested = true;
                } else {
                    let delta_x = (pointer_location.x - initial_pointer_location.x) as i32;
                    let delta_y = (pointer_location.y - initial_pointer_location.y) as i32;
                    let new_w = (initial_window_size.w + delta_x)
                        .max(100)
                        .min(primary_output_size.w);
                    let new_h = (initial_window_size.h + delta_y)
                        .max(100)
                        .min(primary_output_size.h);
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
                    data.state.render_requested = true;
                } else {
                    let delta_x = (pointer_location.x - initial_pointer_location.x) as i32;
                    let delta_y = (pointer_location.y - initial_pointer_location.y) as i32;

                    let out_w = primary_output_size.w;
                    let out_h = primary_output_size.h;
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
        }
        let pointer = seat.get_pointer().unwrap();
        let serial = SERIAL_COUNTER.next_serial();
        pointer.motion(
            &mut data.state,
            None,
            &MotionEvent {
                location: pointer_location,
                serial,
                time: time_msec,
            },
        );
        pointer.frame(&mut data.state);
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

        let edge_override = element_with_location.as_ref().and_then(|(window, loc)| {
            let screen_bounds = crate::workspace::usable_output_bounds(&data.state.space, &data.state.config);
            detect_resize_edge(*loc, window.geometry().size, pointer_location, 8, screen_bounds)
                .map(|edge| CursorImageStatus::Named(cursor_for_edge(edge)))
        });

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

        let under = layer_surface_under.or_else(|| {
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
            time: time_msec,
        },
    );
    if let Some((delta, delta_unaccel, utime)) = rel_delta {
        if delta.x != 0.0 || delta.y != 0.0 {
            pointer.relative_motion(
                &mut data.state,
                focus_target,
                &smithay::input::pointer::RelativeMotionEvent {
                    delta,
                    delta_unaccel,
                    utime,
                },
            );
        }
    }
    pointer.frame(&mut data.state);
}
