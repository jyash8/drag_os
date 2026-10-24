use std::rc::Rc;

use smithay::{
    backend::renderer::gles::GlesRenderer,
    desktop::{Space, Window},
    reexports::wayland_protocols::xdg::shell::server::xdg_toplevel,
    utils::IsAlive,
    wayland::{
        compositor::with_states,
        shell::xdg::{SurfaceCachedState, ToplevelSurface},
    },
    utils::{Logical, Rectangle, Size},
};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;

use crate::{config::Config, element::MyRenderElement, renderer::BorderShader};

pub fn is_dialog(window: &Window) -> bool {
    window.toplevel().map_or(false, |t| t.parent().is_some())
}

/// The size bounds the client declared with `xdg_toplevel.set_min_size` and
/// `set_max_size`. A value of 0 on an axis means "this axis is not
/// constrained".
pub fn client_size_bounds(window: &Window) -> (Size<i32, Logical>, Size<i32, Logical>) {
    let Some(toplevel) = window.toplevel() else {
        return (Size::from((0, 0)), Size::from((0, 0)));
    };
    with_states(toplevel.wl_surface(), |states| {
        let mut cached = states.cached_state.get::<SurfaceCachedState>();
        // The client sends set_min_size/set_max_size as double-buffered
        // requests; the pending copy holds the newest value, the current copy
        // the last committed one. Prefer pending, fall back to current.
        let pending = cached.pending();
        (pending.min_size, pending.max_size)
    })
}

/// Clamp a size the compositor wants to configure to the bounds the client
/// declared. A fixed-size client (min == max) must not be resized by the
/// compositor, so the tile it is given has to match what it asked for.
fn clamp_size_to_client(window: &Window, width: i32, height: i32) -> (i32, i32) {
    let (min, max) = client_size_bounds(window);
    let mut w = width;
    let mut h = height;
    if min.w > 0 {
        w = w.max(min.w);
    }
    if max.w > 0 {
        w = w.min(max.w);
    }
    if min.h > 0 {
        h = h.max(min.h);
    }
    if max.h > 0 {
        h = h.min(max.h);
    }
    (w, h)
}

/// A client declares "I do not want to be resized" by asking for a fixed size:
/// `xdg_toplevel.set_min_size(w, h)` and `set_max_size(w, h)` with the same
/// non-zero value on both axes. xdg-shell has no dedicated "resizable" boolean,
/// so this min == max convention is the signal every other compositor
/// (sway, Hyprland, mutter) uses.
///
/// Such windows float by default: tiling them would have the compositor
/// configure a size the client has explicitly refused to take, and the client
/// would then keep its own (different) size, overflowing the tile.
pub fn is_fixed_size(window: &Window) -> bool {
    let (min, max) = client_size_bounds(window);
    let fixed_x = min.w > 0 && max.w > 0 && min.w == max.w;
    let fixed_y = min.h > 0 && max.h > 0 && min.h == max.h;
    fixed_x && fixed_y
}

/// True when the window should be floated rather than tiled: either it is a
/// dialog (it has a parent toplevel) or the client told us it has a fixed
/// size and therefore must not be resized.
pub fn should_float(window: &Window) -> bool {
    is_dialog(window) || is_fixed_size(window)
}

/// Centre a floating window on the output without letting it hang off the
/// screen: the window is kept fully inside the output when it fits, and is
/// pinned to the output's top-left corner when it is larger than the output.
///
/// The old code only clamped the position to `>= 0`, which meant a window
/// wider than the output was centred on a negative coordinate and its right
/// half was drawn off-screen.
pub fn center_on_output(
    output_geo: &Rectangle<i32, Logical>,
    win_size: Size<i32, Logical>,
) -> (i32, i32) {
    let max_x = (output_geo.loc.x + output_geo.size.w - win_size.w).max(output_geo.loc.x);
    let max_y = (output_geo.loc.y + output_geo.size.h - win_size.h).max(output_geo.loc.y);

    let x = (output_geo.loc.x + (output_geo.size.w - win_size.w) / 2).clamp(output_geo.loc.x, max_x);
    let y = (output_geo.loc.y + (output_geo.size.h - win_size.h) / 2).clamp(output_geo.loc.y, max_y);
    (x, y)
}

/// Remember where a floating window lives, so it can be put back after being
/// unmapped (a fullscreen/maximized window unmaps everything else).
fn record_floating_pos(positions: &mut Vec<(Window, (i32, i32))>, window: &Window, loc: (i32, i32)) {
    if let Some(entry) = positions.iter_mut().find(|(w, _)| w == window) {
        entry.1 = loc;
    } else {
        positions.push((window.clone(), loc));
    }
}

/// The geometry of a window on the output: where it is and how big it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl WindowRect {
    fn lerp(&self, other: &WindowRect, t: f32) -> WindowRect {
        let l = |a: i32, b: i32| (a as f32 + (b - a) as f32 * t).round() as i32;
        WindowRect {
            x: l(self.x, other.x),
            y: l(self.y, other.y),
            w: l(self.w, other.w),
            h: l(self.h, other.h),
        }
    }
}

/// An in-flight geometry animation: the window is moving (and resizing) from
/// `from` to `to`.
struct WindowAnim {
    from: WindowRect,
    to: WindowRect,
    start: std::time::Instant,
}

/// Ease-out cubic: fast at first, settling gently. Used for the window
/// animations so they do not look mechanical.
fn ease_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

struct Workspace {
    windows: Vec<Window>,
    floating_windows: Vec<Window>,
    /// Last known on-screen position of each floating window. Floating windows
    /// are unmapped when a fullscreen/maximized window takes over, and
    /// `Space::unmap_elem` discards their location, so it has to be remembered
    /// here or the window can never be put back where the user left it.
    floating_positions: Vec<(Window, (i32, i32))>,
    /// The geometry every window is *currently* drawn at. It is the
    /// interpolated value while an animation is running and the final value
    /// once it has finished.
    layout: Vec<(Window, WindowRect)>,
    /// The geometry the layout *wants* every window to have. When this
    /// changes, the window is animated from its current geometry to the new
    /// one.
    target_layout: Vec<(Window, WindowRect)>,
    /// The animations currently in flight.
    animations: Vec<(Window, WindowAnim)>,
    /// The size each client was last told to use, so a configure is only
    /// sent when the size actually changes.
    configured: Vec<(Window, (i32, i32))>,
    active_window: Option<usize>,
    fullscreen_window: Option<Window>,
    maximized_window: Option<Window>,
    minimized_windows: Vec<Window>,
}

impl Workspace {
    pub fn new() -> Self {
        Self {
            windows: Vec::new(),
            floating_windows: Vec::new(),
            floating_positions: Vec::new(),
            layout: Vec::new(),
            target_layout: Vec::new(),
            animations: Vec::new(),
            configured: Vec::new(),
            active_window: None,
            fullscreen_window: None,
            maximized_window: None,
            minimized_windows: Vec::new(),
        }
    }
}

pub struct Workspaces {
    config: Rc<Config>,
    workspaces: Vec<Workspace>,
    active_workspace: usize,
    previous_workspace: usize,
    pub csd_windows: std::collections::HashSet<WlSurface>,
}

impl Workspaces {
    pub fn is_ssd(&self, window: &Window) -> bool {
        if let Some(toplevel) = window.toplevel() {
            !self.csd_windows.contains(toplevel.wl_surface())
        } else {
            false
        }
    }

    fn floating_pos(&self, workspace: usize, window: &Window) -> (i32, i32) {
        self.workspaces[workspace]
            .floating_positions
            .iter()
            .find(|(w, _)| w == window)
            .map(|(_, loc)| *loc)
            .unwrap_or((0, 0))
    }

    pub fn new(config: Rc<Config>) -> Self {
        Self {
            config,
            workspaces: (0..=8).map(|_| Workspace::new()).collect(),
            active_workspace: 0,
            previous_workspace: 0,
            csd_windows: std::collections::HashSet::new(),
        }
    }

    pub fn active(&self) -> usize {
        self.active_workspace
    }

    pub fn is_workspace_empty(&self, workspace: usize) -> bool {
        self.workspaces[workspace].windows.is_empty()
            && self.workspaces[workspace].floating_windows.is_empty()
    }

    /// Returns true if the window is in the tiling list (not floating).
    pub fn is_window_tiled(&self, window: &Window) -> bool {
        self.workspaces[self.active_workspace]
            .windows
            .iter()
            .any(|w| w == window)
    }

    #[allow(dead_code)]
    pub fn is_fullscreen(&self) -> bool {
        self.workspaces[self.active_workspace]
            .fullscreen_window
            .is_some()
    }

    pub fn set_active(&mut self, workspace: usize, space: &mut Space<Window>) {
        self.previous_workspace = self.active_workspace;
        self.active_workspace = workspace;
        self.refresh_geometry(space);
    }

    pub fn set_active_window(&mut self, workspace: usize, window: Window) {
        let ws = &mut self.workspaces[workspace];
        if let Some(pos) = ws.windows.iter().position(|w| w == &window) {
            ws.active_window = Some(pos);
        } else if let Some(pos) = ws.floating_windows.iter().position(|w| w == &window) {
            ws.active_window = Some(ws.windows.len() + pos);
        }
    }

    pub fn get_active_window(&self) -> Option<Window> {
        let ws = &self.workspaces[self.active_workspace];
        if let Some(ref fs_win) = ws.fullscreen_window {
            return Some(fs_win.clone());
        }
        if let Some(ref max_win) = ws.maximized_window {
            return Some(max_win.clone());
        }
        let total_windows = ws.windows.len();
        ws.active_window.and_then(|idx| {
            if idx < total_windows {
                ws.windows.get(idx).cloned()
            } else {
                ws.floating_windows.get(idx - total_windows).cloned()
            }
        })
    }

    pub fn find_window_by_surface(&self, surface: &ToplevelSurface) -> Option<Window> {
        for ws in &self.workspaces {
            for w in ws.windows.iter().chain(ws.floating_windows.iter()).chain(ws.minimized_windows.iter()) {
                if w.toplevel() == Some(surface) {
                    return Some(w.clone());
                }
            }
            if let Some(ref fs) = ws.fullscreen_window {
                if fs.toplevel() == Some(surface) {
                    return Some(fs.clone());
                }
            }
            if let Some(ref max) = ws.maximized_window {
                if max.toplevel() == Some(surface) {
                    return Some(max.clone());
                }
            }
        }
        None
    }

    pub fn find_window_by_wl_surface(&self, wl_surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface) -> Option<Window> {
        for ws in &self.workspaces {
            for w in ws.windows.iter().chain(ws.floating_windows.iter()).chain(ws.minimized_windows.iter()) {
                if w.toplevel().map(|t| t.wl_surface() == wl_surface).unwrap_or(false) {
                    return Some(w.clone());
                }
            }
            if let Some(ref fs) = ws.fullscreen_window {
                if fs.toplevel().map(|t| t.wl_surface() == wl_surface).unwrap_or(false) {
                    return Some(fs.clone());
                }
            }
            if let Some(ref max) = ws.maximized_window {
                if max.toplevel().map(|t| t.wl_surface() == wl_surface).unwrap_or(false) {
                    return Some(max.clone());
                }
            }
        }
        None
    }

    pub fn maximize_window(&mut self, window: &Window, space: &mut Space<Window>) {
        let ws = &mut self.workspaces[self.active_workspace];
        if ws.maximized_window.as_ref() == Some(window) {
            return;
        }
        if let Some(prev) = ws.maximized_window.take() {
            if let Some(toplevel) = prev.toplevel() {
                toplevel.with_pending_state(|state| {
                    state.states.unset(xdg_toplevel::State::Maximized);
                });
                toplevel.send_configure();
            }
        }
        ws.maximized_window = Some(window.clone());
        if let Some(toplevel) = window.toplevel() {
            toplevel.with_pending_state(|state| {
                state.states.set(xdg_toplevel::State::Maximized);
            });
            toplevel.send_configure();
        }
        self.set_active_window(self.active_workspace, window.clone());
        self.refresh_geometry(space);
    }

    pub fn unmaximize_window(&mut self, window: &Window, space: &mut Space<Window>) {
        let ws = &mut self.workspaces[self.active_workspace];
        if ws.maximized_window.as_ref() == Some(window) {
            ws.maximized_window = None;
            if let Some(toplevel) = window.toplevel() {
                toplevel.with_pending_state(|state| {
                    state.states.unset(xdg_toplevel::State::Maximized);
                });
                toplevel.send_configure();
            }
            self.refresh_geometry(space);
        }
    }

    pub fn minimize_window(&mut self, window: &Window, space: &mut Space<Window>) {
        let ws = &mut self.workspaces[self.active_workspace];
        if ws.maximized_window.as_ref() == Some(window) {
            ws.maximized_window = None;
        }
        if ws.fullscreen_window.as_ref() == Some(window) {
            ws.fullscreen_window = None;
        }
        ws.windows.retain(|w| w != window);
        ws.floating_windows.retain(|w| w != window);
        if !ws.minimized_windows.contains(window) {
            ws.minimized_windows.push(window.clone());
        }
        space.unmap_elem(window);
        self.refresh_geometry(space);
    }

    pub fn toggle_fullscreen(&mut self, space: &mut Space<Window>) {
        let ws = &mut self.workspaces[self.active_workspace];
        if let Some(fs_win) = ws.fullscreen_window.take() {
            // Exiting fullscreen
            if let Some(toplevel) = fs_win.toplevel() {
                toplevel.with_pending_state(|state| {
                    state.states.unset(xdg_toplevel::State::Fullscreen);
                });
                toplevel.send_configure();
            }
            self.refresh_geometry(space);
        } else if let Some(active_win) = self.get_active_window() {
            // Entering fullscreen
            let ws = &mut self.workspaces[self.active_workspace];
            ws.fullscreen_window = Some(active_win.clone());
            if let Some(toplevel) = active_win.toplevel() {
                toplevel.with_pending_state(|state| {
                    state.states.set(xdg_toplevel::State::Fullscreen);
                });
                toplevel.send_configure();
            }
            self.refresh_geometry(space);
        }
    }

    /// Set fullscreen for a specific window requested by the client.
    /// Returns true if the fullscreen state changed.
    pub fn set_fullscreen_for_window(
        &mut self,
        workspace: usize,
        window: Window,
        space: &mut Space<Window>,
    ) -> bool {
        let ws = &mut self.workspaces[workspace];
        if ws.fullscreen_window.as_ref() == Some(&window) {
            return false; // already fullscreen
        }
        // Exit any existing fullscreen
        if let Some(fs_win) = ws.fullscreen_window.take() {
            if let Some(toplevel) = fs_win.toplevel() {
                toplevel.with_pending_state(|state| {
                    state.states.unset(xdg_toplevel::State::Fullscreen);
                });
                toplevel.send_configure();
            }
        }
        // Enter fullscreen for the requested window.
        //
        // The size MUST be set in the same pending state as the Fullscreen
        // flag, i.e. before the first send_configure(). If the client instead
        // first sees `configure(<old tiled size>, [FULLSCREEN])` and only
        // then `configure(<output size>, [FULLSCREEN])`, SDL3 derives its
        // Wayland buffer scale from `fullscreen_mode.w / requested_logical_w`
        // on the *first* configure (625 -> 1280/625 = 2) and never revisits it
        // once the size matches, leaving a 1280x800 buffer displayed at
        // 640x400. Clients are entitled to treat every configure as the
        // current truth; a fullscreen configure that still carries the tiled
        // size is simply wrong.
        ws.fullscreen_window = Some(window.clone());
        let fullscreen_size = space
            .outputs()
            .next()
            .and_then(|output| space.output_geometry(output))
            .map(|geometry| geometry.size);
        if let Some(toplevel) = window.toplevel() {
            toplevel.with_pending_state(|state| {
                state.states.set(xdg_toplevel::State::Fullscreen);
                if let Some(size) = fullscreen_size {
                    state.size = Some(size);
                }
            });
            toplevel.send_configure();
        }
        self.refresh_geometry(space);
        true
    }

    /// Exit fullscreen for the given window if it is the current fullscreen window.
    pub fn exit_fullscreen_for_window(
        &mut self,
        workspace: usize,
        window: &Window,
        space: &mut Space<Window>,
    ) -> bool {
        let ws = &mut self.workspaces[workspace];
        if ws.fullscreen_window.as_ref() != Some(window) {
            return false; // not the fullscreen window
        }
        ws.fullscreen_window = None;
        if let Some(toplevel) = window.toplevel() {
            toplevel.with_pending_state(|state| {
                state.states.unset(xdg_toplevel::State::Fullscreen);
            });
            toplevel.send_configure();
        }
        self.refresh_geometry(space);
        true
    }

    /// Get the current fullscreen window for a workspace, if any.
    pub fn get_fullscreen_window(&self, workspace: usize) -> Option<Window> {
        self.workspaces[workspace].fullscreen_window.clone()
    }

    pub fn close_active_window(&mut self) {
        if let Some(window) = self.get_active_window() {
            if let Some(toplevel) = window.toplevel() {
                toplevel.send_close();
            }
        }
    }

    pub fn focus_next(&mut self) -> Option<Window> {
        let ws = &mut self.workspaces[self.active_workspace];
        if ws.fullscreen_window.is_some() {
            return ws.fullscreen_window.clone();
        }
        let count = ws.windows.len() + ws.floating_windows.len();
        if count == 0 {
            return None;
        }
        let next_idx = match ws.active_window {
            Some(idx) => (idx + 1) % count,
            None => 0,
        };
        ws.active_window = Some(next_idx);
        let total_tiling = ws.windows.len();
        if next_idx < total_tiling {
            ws.windows.get(next_idx).cloned()
        } else {
            ws.floating_windows.get(next_idx - total_tiling).cloned()
        }
    }

    pub fn focus_prev(&mut self) -> Option<Window> {
        let ws = &mut self.workspaces[self.active_workspace];
        if ws.fullscreen_window.is_some() {
            return ws.fullscreen_window.clone();
        }
        let count = ws.windows.len() + ws.floating_windows.len();
        if count == 0 {
            return None;
        }
        let prev_idx = match ws.active_window {
            Some(idx) => (idx + count - 1) % count,
            None => 0,
        };
        ws.active_window = Some(prev_idx);
        let total_tiling = ws.windows.len();
        if prev_idx < total_tiling {
            ws.windows.get(prev_idx).cloned()
        } else {
            ws.floating_windows.get(prev_idx - total_tiling).cloned()
        }
    }

    pub fn swap_next(&mut self, space: &mut Space<Window>) {
        let ws = &mut self.workspaces[self.active_workspace];
        if ws.fullscreen_window.is_some() {
            return;
        }
        let count = ws.windows.len();
        if count <= 1 {
            return;
        }
        if let Some(idx) = ws.active_window {
            if idx < count {
                let next_idx = (idx + 1) % count;
                ws.windows.swap(idx, next_idx);
                ws.active_window = Some(next_idx);
                self.refresh_geometry(space);
            }
        }
    }

    pub fn swap_prev(&mut self, space: &mut Space<Window>) {
        let ws = &mut self.workspaces[self.active_workspace];
        if ws.fullscreen_window.is_some() {
            return;
        }
        let count = ws.windows.len();
        if count <= 1 {
            return;
        }
        if let Some(idx) = ws.active_window {
            if idx < count {
                let prev_idx = (idx + count - 1) % count;
                ws.windows.swap(idx, prev_idx);
                ws.active_window = Some(prev_idx);
                self.refresh_geometry(space);
            }
        }
    }

    pub fn focus_direction(&mut self, dir: crate::input::Direction, space: &Space<Window>) -> Option<Window> {
        let ws = &mut self.workspaces[self.active_workspace];
        if ws.fullscreen_window.is_some() {
            return ws.fullscreen_window.clone();
        }
        let current_win = match ws.active_window {
            Some(idx) => {
                if idx < ws.windows.len() {
                    ws.windows.get(idx).cloned()
                } else {
                    ws.floating_windows.get(idx - ws.windows.len()).cloned()
                }
            }
            None => return None,
        }?;

        let current_loc = space.element_location(&current_win)?;
        let current_size = current_win.geometry().size;
        let c_cx = current_loc.x as f64 + current_size.w as f64 / 2.0;
        let c_cy = current_loc.y as f64 + current_size.h as f64 / 2.0;

        let mut best_target: Option<(usize, Window)> = None;
        let mut best_score = f64::MAX;

        let all_windows: Vec<(usize, Window)> = ws.windows.iter().enumerate()
            .chain(ws.floating_windows.iter().enumerate().map(|(i, w)| (i + ws.windows.len(), w)))
            .map(|(i, w)| (i, w.clone()))
            .collect();

        for (idx, win) in all_windows {
            if win == current_win {
                continue;
            }
            if let Some(loc) = space.element_location(&win) {
                let size = win.geometry().size;
                let cx = loc.x as f64 + size.w as f64 / 2.0;
                let cy = loc.y as f64 + size.h as f64 / 2.0;
                let dx = cx - c_cx;
                let dy = cy - c_cy;

                let matches = match dir {
                    crate::input::Direction::Left => dx < -1.0,
                    crate::input::Direction::Right => dx > 1.0,
                    crate::input::Direction::Up => dy < -1.0,
                    crate::input::Direction::Down => dy > 1.0,
                };

                if matches {
                    // Primary axis distance weighted heavily against secondary axis divergence
                    let score = match dir {
                        crate::input::Direction::Left | crate::input::Direction::Right => {
                            dx.abs() + 2.0 * dy.abs()
                        }
                        crate::input::Direction::Up | crate::input::Direction::Down => {
                            dy.abs() + 2.0 * dx.abs()
                        }
                    };
                    if score < best_score {
                        best_score = score;
                        best_target = Some((idx, win));
                    }
                }
            }
        }

        if let Some((idx, win)) = best_target {
            ws.active_window = Some(idx);
            Some(win)
        } else {
            None
        }
    }

    pub fn swap_direction(&mut self, dir: crate::input::Direction, space: &mut Space<Window>) {
        let ws = &mut self.workspaces[self.active_workspace];
        if ws.fullscreen_window.is_some() || ws.windows.len() <= 1 {
            return;
        }
        let current_idx = match ws.active_window {
            Some(idx) if idx < ws.windows.len() => idx,
            _ => return,
        };
        let current_win = ws.windows[current_idx].clone();

        let current_loc = match space.element_location(&current_win) {
            Some(loc) => loc,
            None => return,
        };
        let current_size = current_win.geometry().size;
        let c_cx = current_loc.x as f64 + current_size.w as f64 / 2.0;
        let c_cy = current_loc.y as f64 + current_size.h as f64 / 2.0;

        let mut best_target: Option<usize> = None;
        let mut best_score = f64::MAX;

        for (idx, win) in ws.windows.iter().enumerate() {
            if idx == current_idx {
                continue;
            }
            if let Some(loc) = space.element_location(win) {
                let size = win.geometry().size;
                let cx = loc.x as f64 + size.w as f64 / 2.0;
                let cy = loc.y as f64 + size.h as f64 / 2.0;
                let dx = cx - c_cx;
                let dy = cy - c_cy;

                let matches = match dir {
                    crate::input::Direction::Left => dx < -1.0,
                    crate::input::Direction::Right => dx > 1.0,
                    crate::input::Direction::Up => dy < -1.0,
                    crate::input::Direction::Down => dy > 1.0,
                };

                if matches {
                    let score = match dir {
                        crate::input::Direction::Left | crate::input::Direction::Right => {
                            dx.abs() + 2.0 * dy.abs()
                        }
                        crate::input::Direction::Up | crate::input::Direction::Down => {
                            dy.abs() + 2.0 * dx.abs()
                        }
                    };
                    if score < best_score {
                        best_score = score;
                        best_target = Some(idx);
                    }
                }
            }
        }

        if let Some(target_idx) = best_target {
            ws.windows.swap(current_idx, target_idx);
            ws.active_window = Some(target_idx);
            self.refresh_geometry(space);
        }
    }

    pub fn insert_window(&mut self, workspace: usize, window: Window, space: &mut Space<Window>) {
        let float_it = should_float(&window);
        // eprintln! (not println!): the compositor's stdout is a serial
        // device, which is block-buffered, so a trace line can sit in the
        // buffer for a long time.
        eprintln!(
            "[window] place: {} (dialog={} fixed_size={})",
            if float_it { "floating" } else { "tiled" },
            is_dialog(&window),
            is_fixed_size(&window),
        );
        if float_it {
            self.workspaces[workspace].floating_windows.push(window.clone());
            self.set_active_window(workspace, window.clone());

            let output_geo = space.outputs().next().and_then(|o| space.output_geometry(o));
            let win_size = window.geometry().size;
            let loc = if let Some(geo) = output_geo {
                center_on_output(&geo, win_size)
            } else {
                (100, 100)
            };
            record_floating_pos(
                &mut self.workspaces[workspace].floating_positions,
                &window,
                loc,
            );

            space.map_element(window, loc, true);
        } else {
            self.workspaces[workspace].windows.push(window.clone());
            self.set_active_window(workspace, window);
            self.refresh_geometry(space);
        }
    }

    /// Move the focused window between the tiling list and the floating list.
    /// When newly floating, center it on the output; when newly tiled, let the
    /// next `refresh_geometry` lay it out with dwindle.
    pub fn toggle_float(&mut self, workspace: usize, window: &Window, space: &mut Space<Window>) {
        let ws = &mut self.workspaces[workspace];
        let output_geo = space.outputs().next().and_then(|o| space.output_geometry(o));

        let was_tiling = ws.windows.iter().position(|w| w == window).is_some();

        if was_tiling {
            let pos = ws.windows.iter().position(|w| w == window).unwrap();
            let win = ws.windows.remove(pos);
            let loc = if let Some(geo) = output_geo {
                center_on_output(&geo, win.geometry().size)
            } else {
                (100, 100)
            };
            space.unmap_elem(&win);
            space.map_element(win.clone(), loc, true);
            record_floating_pos(&mut ws.floating_positions, &win, loc);
            ws.floating_windows.push(win);
        } else {
            let pos = ws.floating_windows.iter().position(|w| w == window).unwrap();
            let win = ws.floating_windows.remove(pos);
            ws.windows.push(win);
        }

        // Keep focus on this window if it still exists; otherwise fall back to 0.
        let total_tiling = ws.windows.len();
        let total = total_tiling + ws.floating_windows.len();
        let mut idx: Option<usize> = None;
        for (i, w) in ws.windows.iter().enumerate() {
            if w == window {
                idx = Some(i);
                break;
            }
        }
        if idx.is_none() {
            for (i, w) in ws.floating_windows.iter().enumerate() {
                if w == window {
                    idx = Some(total_tiling + i);
                    break;
                }
            }
        }
        ws.active_window = if total == 0 {
            None
        } else {
            Some(idx.unwrap_or(0).min(total - 1))
        };
        self.refresh_geometry(space);
    }

    pub fn move_window(&mut self, workspace: usize, space: &mut Space<Window>) {
        if let Some(active_window) = self.workspaces[self.active_workspace].active_window {
            let total_tiling = self.workspaces[self.active_workspace].windows.len();
            let window = if active_window < total_tiling {
                let win = self.workspaces[self.active_workspace].windows[active_window].clone();
                self.workspaces[self.active_workspace]
                    .windows
                    .retain(|w| w != &win);
                win
            } else {
                let float_idx = active_window - total_tiling;
                let win = self.workspaces[self.active_workspace].floating_windows[float_idx].clone();
                self.workspaces[self.active_workspace]
                    .floating_windows
                    .retain(|w| w != &win);
                win
            };

            self.insert_window(workspace, window, space);
            self.workspaces[self.active_workspace].active_window = None;
            self.workspaces[self.active_workspace].fullscreen_window = None;
            self.refresh_geometry(space);
        }
    }

    /// Drop a window from the workspace bookkeeping.
    ///
    /// `toplevel_destroyed` fires on an explicit `xdg_toplevel.destroy`, and
    /// at that point the `wl_surface` is usually *still alive* — the client
    /// may keep it around. Two consequences:
    ///
    /// * the `alive()`-based sweep in `remove_dead_windows` keeps the dead
    ///   window in the list, so the active-window index still points at it and
    ///   `get_active_window()` hands it back;
    /// * `activate_window()` then moves the keyboard focus to that dead
    ///   surface. The client never receives `wl_keyboard.enter` (the surface
    ///   is gone) and therefore never receives any key events — which looks
    ///   exactly like a terminal that has stopped reacting to the keyboard.
    ///
    /// So the window is removed explicitly here.
    pub fn remove_window(&mut self, window: &Window) {
        for ws in self.workspaces.iter_mut() {
            ws.windows.retain(|w| w != window);
            ws.floating_windows.retain(|w| w != window);
            ws.floating_positions.retain(|(w, _)| w != window);
            ws.minimized_windows.retain(|w| w != window);
            if ws.fullscreen_window.as_ref() == Some(window) {
                ws.fullscreen_window = None;
            }
            if ws.maximized_window.as_ref() == Some(window) {
                ws.maximized_window = None;
            }
            let total = ws.windows.len() + ws.floating_windows.len();
            if total == 0 {
                ws.active_window = None;
            } else if let Some(idx) = ws.active_window {
                if idx >= total {
                    ws.active_window = Some(total - 1);
                }
            } else {
                ws.active_window = Some(0);
            }
        }
    }

    /// Re-place a floating window once its real size is known.
    ///
    /// A client commits an empty surface first (to get the initial
    /// configure) and only attaches its buffer afterwards, so at placement
    /// time the window's size is still 0x0. Centring on a 0x0 window puts
    /// its top-left corner in the middle of the output; when the real size
    /// arrives the window then hangs off the right/bottom edge. So the
    /// window is re-centred as soon as its size becomes known.
    pub fn recenter_floating(
        &mut self,
        workspace: usize,
        window: &Window,
        space: &mut Space<Window>,
    ) -> bool {
        if !self.workspaces[workspace]
            .floating_windows
            .iter()
            .any(|w| w == window)
        {
            return false;
        }
        let size = window.geometry().size;
        if size.w <= 0 || size.h <= 0 {
            return false;
        }
        let Some(geo) = space.outputs().next().and_then(|o| space.output_geometry(o)) else {
            return false;
        };
        let loc = center_on_output(&geo, size);
        record_floating_pos(&mut self.workspaces[workspace].floating_positions, window, loc);
        space.map_element(window.clone(), loc, true);
        true
    }

    /// Re-evaluate whether a tiled window should actually float.
    ///
    /// Clients send `xdg_toplevel.set_min_size`/`set_max_size` *after*
    /// `get_toplevel`, i.e. after the compositor has already created the
    /// toplevel and decided how to place it. The decision therefore has to be
    /// revisited once the window is actually mapped.
    ///
    /// Returns true when the window was moved to the floating list.
    pub fn refloat_if_fixed_size(
        &mut self,
        workspace: usize,
        window: &Window,
        space: &mut Space<Window>,
    ) -> bool {
        let fixed = is_fixed_size(window);
        let pos = self.workspaces[workspace]
            .windows
            .iter()
            .position(|w| w == window);
        if !fixed {
            return false;
        }
        let Some(pos) = pos else {
            return false;
        };

        let ws = &mut self.workspaces[workspace];
        let win = ws.windows.remove(pos);
        let output_geo = space.outputs().next().and_then(|o| space.output_geometry(o));
        let loc = if let Some(geo) = output_geo {
            center_on_output(&geo, win.geometry().size)
        } else {
            (100, 100)
        };
        space.unmap_elem(&win);
        space.map_element(win.clone(), loc, true);
        record_floating_pos(&mut ws.floating_positions, &win, loc);
        ws.floating_windows.push(win);
        true
    }

    /// True when the active workspace still points at a fullscreen or
    /// maximized window whose client is gone.
    ///
    /// `XdgShellHandler::toplevel_destroyed` only fires on an explicit
    /// `xdg_toplevel.destroy` request. When a client dies some other way
    /// (crash, SIGKILL) the compositor never hears about it, so the
    /// fullscreen window would keep the whole screen reserved and every other
    /// window would stay unmapped. The render loop polls this and re-runs
    /// `refresh_geometry` to recover.
    pub fn has_dead_special_window(&self) -> bool {
        self.has_dead_window()
    }

    pub fn has_dead_window(&self) -> bool {
        let ws = &self.workspaces[self.active_workspace];
        ws.windows.iter().any(|w| !w.alive())
            || ws.floating_windows.iter().any(|w| !w.alive())
            || ws.fullscreen_window.as_ref().is_some_and(|w| !w.alive())
            || ws.maximized_window.as_ref().is_some_and(|w| !w.alive())
    }

    pub fn record_floating_pos(&mut self, workspace: usize, window: &Window, loc: (i32, i32)) {
        record_floating_pos(&mut self.workspaces[workspace].floating_positions, window, loc);
    }

    pub fn remove_dead_windows(&mut self) {
        self.workspaces.iter_mut().for_each(|ws| {
            ws.windows.retain(|w| w.alive());
            ws.floating_windows.retain(|w| w.alive());
            ws.floating_positions.retain(|(w, _)| w.alive());
            if let Some(ref fs_win) = ws.fullscreen_window {
                if !fs_win.alive() {
                    ws.fullscreen_window = None;
                }
            }
            if let Some(ref max_win) = ws.maximized_window {
                if !max_win.alive() {
                    ws.maximized_window = None;
                }
            }
            ws.minimized_windows.retain(|w| w.alive());
            let total = ws.windows.len() + ws.floating_windows.len();
            if total == 0 {
                ws.active_window = None;
            } else if let Some(idx) = ws.active_window {
                if idx >= total {
                    ws.active_window = Some(total - 1);
                }
            } else {
                ws.active_window = Some(0);
            }
        });
    }

    pub fn refresh_geometry(&mut self, space: &mut Space<Window>) {
        space.refresh();
        self.remove_dead_windows();
        self.workspaces[self.previous_workspace]
            .windows
            .iter()
            .chain(self.workspaces[self.previous_workspace].floating_windows.iter())
            .for_each(|window| space.unmap_elem(window));

        let Some(output) = space.outputs().next().cloned() else {
            return;
        };

        let Some(output_geometry) = space.output_geometry(&output) else {
            return;
        };

        let (output_x, output_y, output_width, output_height) = {
            let mut map = smithay::desktop::layer_map_for_output(&output);
            map.arrange();
            let zone = map.non_exclusive_zone();
            if map.layers().count() > 0 && zone.size.w > 0 && zone.size.h > 0 {
                (zone.loc.x, zone.loc.y, zone.size.w, zone.size.h)
            } else {
                (
                    output_geometry.loc.x,
                    output_geometry.loc.y,
                    output_geometry.size.w,
                    output_geometry.size.h,
                )
            }
        };

        // Reserve room for the compositor-drawn status bar so tiled windows
        // never render underneath it (it is a compositor overlay at the
        // *bottom*, not a layer surface, so it does not shrink
        // `non_exclusive_zone`). Only the usable height changes; do not shift
        // the origin down — that would create a blank strip at the top.
        const STATUS_BAR_HEIGHT: i32 = 30;
        let output_height = output_height.saturating_sub(STATUS_BAR_HEIGHT);

        let ws_index = self.active_workspace;
        let gap = self.config.border_gap;

        // Snapshot the floating windows and their remembered positions up
        // front: the code below needs `&mut self.workspaces[ws_index]`, and a
        // closure over `self` would conflict with that borrow.
        let floating: Vec<(Window, (i32, i32))> = self.workspaces[ws_index]
            .floating_windows
            .iter()
            .map(|w| (w.clone(), self.floating_pos(ws_index, w)))
            .collect();
        let csd_windows = self.csd_windows.clone();

        // The geometry the layout wants every window to have.
        let mut target: Vec<(Window, WindowRect)> = Vec::new();

        {
            let ws = &mut self.workspaces[ws_index];

            // If there is an active fullscreen window, map ONLY the fullscreen window across the entire output
            if let Some(ref fs_win) = ws.fullscreen_window {
                for window in ws.windows.iter().chain(ws.floating_windows.iter()) {
                    if window != fs_win {
                        space.unmap_elem(window);
                    }
                }
                if let Some(toplevel) = fs_win.toplevel() {
                    toplevel.with_pending_state(|state| {
                        state.size = Some((output_geometry.size.w, output_geometry.size.h).into());
                    });
                    toplevel.send_configure();
                }
                space.map_element(fs_win.clone(), (0, 0), false);
                ws.animations.clear();
                ws.layout.clear();
                ws.target_layout.clear();
                return;
            }

            // If there is an active maximized window, map it over the usable output geometry
            if let Some(ref max_win) = ws.maximized_window {
                for window in ws.windows.iter().chain(ws.floating_windows.iter()) {
                    if window != max_win {
                        space.unmap_elem(window);
                    }
                }
                if let Some(toplevel) = max_win.toplevel() {
                    toplevel.with_pending_state(|state| {
                        state.size = Some((output_width, output_height).into());
                    });
                    toplevel.send_configure();
                }
                space.map_element(max_win.clone(), (output_x, output_y), false);
                ws.animations.clear();
                ws.layout.clear();
                ws.target_layout.clear();
                return;
            }

            let count = ws.windows.len();
            let rects =
                compute_dwindle_layout(output_x, output_y, output_width, output_height, gap, count);

            const TITLEBAR_HEIGHT: i32 = 30;

            for (i, window) in ws.windows.iter().enumerate() {
                let (x, y, width, height) = rects[i];
                let is_ssd = window
                    .toplevel()
                    .map(|t| !csd_windows.contains(t.wl_surface()))
                    .unwrap_or(false);

                let (target_x, target_y, target_w, target_h) = if is_ssd {
                    let win_y = y + TITLEBAR_HEIGHT;
                    let win_h = (height - TITLEBAR_HEIGHT).max(1);
                    (x, win_y, width, win_h)
                } else {
                    (x, y, width, height)
                };

                // Never configure a size the client refused: a fixed-size
                // client asked for exactly one size and would ignore
                // anything else, ending up overflowing its tile.
                let (target_w, target_h) = clamp_size_to_client(window, target_w, target_h);

                // The tile is what we *ask* for, but the client owns the real
                // surface size and is free to ignore the configure. Clamp the
                // position to *this tile's* requested size rather than the
                // client's current surface size: using the client's buffer
                // size here made a small/vibrant client drift across tiles
                // (each tile thought to start at x+client_w even when the
                // tile itself only covers x..x+tile_w), which is exactly the
                // "windows reported wrong size / small black rectangle" that
                // a dwindle-split shows.
                let max_x = (output_x + output_width - target_w).max(output_x);
                let max_y = (output_y + output_height - target_h).max(output_y);
                let target_x = target_x.clamp(output_x, max_x);
                let target_y = target_y.clamp(output_y, max_y);

                target.push((
                    window.clone(),
                    WindowRect {
                        x: target_x,
                        y: target_y,
                        w: target_w,
                        h: target_h,
                    },
                ));
            }
        }

        // Floating windows are unmapped when a fullscreen/maximized window
        // takes over the screen. `Space::unmap_elem` throws their location
        // away, so they have to be re-mapped explicitly here — otherwise they
        // stay invisible forever once the fullscreen window goes away.
        for (window, loc) in floating {
            // Floating windows may go under the status bar: clamp only to the
            // full output geometry, not the usable area.
            let size = window.geometry().size;
            let max_x = (output_x + output_width).max(output_x);
            let max_y = (output_y + output_height + STATUS_BAR_HEIGHT).max(output_y);
            let x = loc.0.clamp(output_x, max_x.saturating_sub(size.w));
            let y = loc.1.clamp(output_y, max_y.saturating_sub(size.h));
            target.push((
                window.clone(),
                WindowRect {
                    x,
                    y,
                    w: size.w,
                    h: size.h,
                },
            ));
        }

        self.set_target_layout(ws_index, target, space);
    }

    /// Record the geometry the layout wants and start an animation for every
    /// window whose geometry changed.
    fn set_target_layout(
        &mut self,
        ws_index: usize,
        target: Vec<(Window, WindowRect)>,
        space: &mut Space<Window>,
    ) {
        let now = std::time::Instant::now();
        let animate = self.config.animation_duration_ms > 0;
        let ws = &mut self.workspaces[ws_index];

        // Windows that are gone.
        ws.layout.retain(|(w, _)| target.iter().any(|(t, _)| t == w));
        ws.animations.retain(|(w, _)| target.iter().any(|(t, _)| t == w));
        ws.configured.retain(|(w, _)| target.iter().any(|(t, _)| t == w));

        for (window, rect) in target {
            let old_target = ws
                .target_layout
                .iter()
                .find(|(w, _)| *w == window)
                .map(|(_, r)| *r);
            let current = ws
                .layout
                .iter()
                .find(|(w, _)| *w == window)
                .map(|(_, r)| *r);

            // The target only changed -> animate towards it.
            if animate && old_target != Some(rect) {
                if let Some(from) = current {
                    if from != rect {
                        ws.animations.retain(|(w, _)| *w != window);
                        ws.animations.push((
                            window.clone(),
                            WindowAnim {
                                from,
                                to: rect,
                                start: now,
                            },
                        ));
                    }
                }
            }

            // Update the target and the current geometry.
            match ws.target_layout.iter_mut().find(|(w, _)| *w == window) {
                Some(entry) => entry.1 = rect,
                None => ws.target_layout.push((window.clone(), rect)),
            }
            if current.is_none() {
                // A window that has just appeared has no animation: it shows
                // up at its final place.
                ws.layout.push((window.clone(), rect));
            } else if !animate {
                // Animations are switched off: jump straight to the target.
                match ws.layout.iter_mut().find(|(w, _)| *w == window) {
                    Some(entry) => entry.1 = rect,
                    None => ws.layout.push((window.clone(), rect)),
                }
            }
        }

        // Windows that are no longer part of the layout.
        ws.target_layout.retain(|(w, _)| ws.layout.iter().any(|(l, _)| l == w));

        self.apply_layout(ws_index, space);
    }

    /// Map every window into the space at the geometry it is currently drawn
    /// at, and tell the client what size it should have.
    ///
    /// The windows are mapped in the same order the layout has always used
    /// (tiled windows first, floating windows on top) so that the stacking
    /// order does not change while an animation runs.
    fn apply_layout(&mut self, ws_index: usize, space: &mut Space<Window>) {
        let ws = &self.workspaces[ws_index];
        let floating: Vec<Window> = ws.floating_windows.clone();
        let layout: Vec<(Window, WindowRect)> = ws.layout.clone();
        // Clamp configure size to target layout size so clients only get a
        // pair of configures (final, stable) instead of an animated series of
        // intermediate sizes, which was making clients resize/reallocate on
        // every animation frame.
        let target_layout: Vec<(Window, WindowRect)> = ws.target_layout.clone();
        let mut configured: Vec<(Window, (i32, i32))> = ws.configured.clone();

        for (window, rect) in layout {
            let is_floating = floating.iter().any(|w| *w == window);
            space.map_element(window.clone(), (rect.x, rect.y), is_floating);
            if is_floating {
                // A floating window keeps the size its client chose: the
                // compositor only moves it.
                continue;
            }
            // Send the configuration based on the final target size, never the
            // (possibly half-animating) current size. Otherwise a client sees a
            // new smaller/bigger size every animation frame.
            let (target_w, target_h) = target_layout
                .iter()
                .find(|(w, _)| *w == window)
                .map(|(_, r)| (r.w, r.h))
                .unwrap_or((rect.w, rect.h));
            // Only tell the client about a size it does not know yet.
            let known = configured
                .iter()
                .find(|(w, _)| *w == window)
                .map(|(_, s)| *s);
            if known == Some((target_w, target_h)) {
                continue;
            }
            if let Some(toplevel) = window.toplevel() {
                toplevel.with_pending_state(|state| {
                    state.size = Some((target_w, target_h).into());
                });
                toplevel.send_configure();
            }
            match configured.iter_mut().find(|(w, _)| *w == window) {
                Some(entry) => entry.1 = (target_w, target_h),
                None => configured.push((window.clone(), (target_w, target_h))),
            }
        }
        self.workspaces[ws_index].configured = configured;
    }

    /// Advance the running window animations.
    ///
    /// Returns true when something moved, so the caller knows it has to draw
    /// another frame.
    pub fn tick_animations(&mut self, space: &mut Space<Window>, now: std::time::Instant) -> bool {
        let ws_index = self.active_workspace;
        if self.workspaces[ws_index].animations.is_empty() {
            return false;
        }
        let duration = std::time::Duration::from_millis(self.config.animation_duration_ms as u64);
        let secs = duration.as_secs_f32().max(0.0001);

        let ws = &mut self.workspaces[ws_index];
        let mut finished = Vec::new();
        for (window, anim) in ws.animations.iter_mut() {
            let t = (now.saturating_duration_since(anim.start).as_secs_f32() / secs).min(1.0);
            let rect = anim.from.lerp(&anim.to, ease_out_cubic(t));
            match ws.layout.iter_mut().find(|(w, _)| *w == *window) {
                Some(entry) => entry.1 = rect,
                None => ws.layout.push((window.clone(), rect)),
            }
            if t >= 1.0 {
                finished.push(window.clone());
            }
        }
        ws.animations.retain(|(w, _)| !finished.contains(w));

        self.apply_layout(ws_index, space);
        true
    }

    pub fn render_elements(
        &self,
        space: &Space<Window>,
        renderer: &GlesRenderer,
        csd_windows: &std::collections::HashSet<WlSurface>,
    ) -> Vec<MyRenderElement> {
        let ws = &self.workspaces[self.active_workspace];
        if ws.fullscreen_window.is_some() {
            return vec![];
        }

        let active_window = ws.active_window;
        let border_thickness = self.config.border_thickness as f32;
        let border_radius = self.config.border_radius as f32;

        let mut elements = vec![];
        for (i, window) in ws
            .windows
            .iter()
            .chain(ws.floating_windows.iter())
            .filter(|w| !w.geometry().is_empty())
            .enumerate()
        {
            // Skip server-side border for clients that requested CSD.
            if let Some(toplevel) = window.toplevel() {
                if csd_windows.contains(toplevel.wl_surface()) {
                    continue;
                }
            }
            if let Some(mut geo) = space.element_geometry(window) {
                let thickness_i32 = border_thickness as i32;
                if self.is_ssd(window) {
                    geo.loc.y -= 30;
                    geo.size.h += 30;
                }
                geo.size += (thickness_i32 * 2, thickness_i32 * 2).into();
                geo.loc -= (thickness_i32, thickness_i32).into();

                let color = if Some(i) == active_window {
                    self.config.active_border
                } else {
                    self.config.inactive_border
                };

                elements.push(MyRenderElement::from(BorderShader::element(
                    renderer,
                    geo,
                    1.0,
                    color,
                    border_thickness,
                    border_radius,
                )));
            };
        }

        elements
    }
}

pub fn compute_dwindle_layout(
    output_x: i32,
    output_y: i32,
    output_w: i32,
    output_h: i32,
    gap: i32,
    count: usize,
) -> Vec<(i32, i32, i32, i32)> {
    if count == 0 {
        return vec![];
    }
    if count == 1 {
        return vec![(
            output_x + gap,
            output_y + gap,
            (output_w - 2 * gap).max(100),
            (output_h - 2 * gap).max(100),
        )];
    }

    let mut rects = Vec::with_capacity(count);
    let mut curr_x = output_x;
    let mut curr_y = output_y;
    let mut curr_w = output_w;
    let mut curr_h = output_h;

    let half_gap = gap / 2;

    for i in 0..count {
        if i == count - 1 {
            let x = curr_x + if curr_x == output_x { gap } else { half_gap };
            let y = curr_y + if curr_y == output_y { gap } else { half_gap };
            let right_margin = if (curr_x + curr_w) >= (output_x + output_w - 1) {
                gap
            } else {
                half_gap
            };
            let bottom_margin = if (curr_y + curr_h) >= (output_y + output_h - 1) {
                gap
            } else {
                half_gap
            };
            let w = (curr_w - (x - curr_x) - right_margin).max(100);
            let h = (curr_h - (y - curr_y) - bottom_margin).max(100);
            rects.push((x, y, w, h));
        } else if curr_w >= curr_h {
            // Horizontal split: Left gets window i, Right is remaining subcell
            let split_w = curr_w / 2;
            let x = curr_x + if curr_x == output_x { gap } else { half_gap };
            let y = curr_y + if curr_y == output_y { gap } else { half_gap };
            let bottom_margin = if (curr_y + curr_h) >= (output_y + output_h - 1) {
                gap
            } else {
                half_gap
            };
            let w = (split_w - (x - curr_x) - half_gap).max(100);
            let h = (curr_h - (y - curr_y) - bottom_margin).max(100);
            rects.push((x, y, w, h));

            curr_x += split_w;
            curr_w -= split_w;
        } else {
            // Vertical split: Top gets window i, Bottom is remaining subcell
            let split_h = curr_h / 2;
            let x = curr_x + if curr_x == output_x { gap } else { half_gap };
            let y = curr_y + if curr_y == output_y { gap } else { half_gap };
            let right_margin = if (curr_x + curr_w) >= (output_x + output_w - 1) {
                gap
            } else {
                half_gap
            };
            let w = (curr_w - (x - curr_x) - right_margin).max(100);
            let h = (split_h - (y - curr_y) - half_gap).max(100);
            rects.push((x, y, w, h));

            curr_y += split_h;
            curr_h -= split_h;
        }
    }

    rects
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dwindle_layout_single_window() {
        let rects = compute_dwindle_layout(0, 0, 1920, 1080, 10, 1);
        assert_eq!(rects.len(), 1);
        assert_eq!(rects[0], (10, 10, 1900, 1060));
    }

    #[test]
    fn test_dwindle_layout_two_windows() {
        let rects = compute_dwindle_layout(0, 0, 1920, 1080, 10, 2);
        assert_eq!(rects.len(), 2);
        assert_eq!(rects[0].0, 10);
        assert_eq!(rects[0].1, 10);
        assert_eq!(rects[1].0, 965);
        assert_eq!(rects[1].1, 10);
    }

    #[test]
    fn test_dwindle_layout_three_windows() {
        let rects = compute_dwindle_layout(0, 0, 1920, 1080, 10, 3);
        assert_eq!(rects.len(), 3);
        // Window 0 is left half
        assert_eq!(rects[0].0, 10);
        // Window 1 is top right
        assert_eq!(rects[1].0, 965);
        assert_eq!(rects[1].1, 10);
        // Window 2 is bottom right
        assert_eq!(rects[2].0, 965);
        assert_eq!(rects[2].1, 545);
    }
}
