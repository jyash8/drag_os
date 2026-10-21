use std::rc::Rc;

use smithay::{
    backend::renderer::gles::GlesRenderer,
    desktop::{Space, Window},
    reexports::wayland_protocols::xdg::shell::server::xdg_toplevel,
    utils::IsAlive,
    wayland::shell::xdg::ToplevelSurface,
};

use crate::{config::Config, element::MyRenderElement, renderer::BorderShader};

pub fn is_dialog(window: &Window) -> bool {
    window.toplevel().map_or(false, |t| t.parent().is_some())
}

struct Workspace {
    windows: Vec<Window>,
    floating_windows: Vec<Window>,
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
}

impl Workspaces {
    pub fn new(config: Rc<Config>) -> Self {
        Self {
            config,
            workspaces: (0..=8).map(|_| Workspace::new()).collect(),
            active_workspace: 0,
            previous_workspace: 0,
        }
    }

    pub fn active(&self) -> usize {
        self.active_workspace
    }

    pub fn is_workspace_empty(&self, workspace: usize) -> bool {
        self.workspaces[workspace].windows.is_empty()
            && self.workspaces[workspace].floating_windows.is_empty()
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

    pub fn insert_window(&mut self, workspace: usize, window: Window, space: &mut Space<Window>) {
        if is_dialog(&window) {
            self.workspaces[workspace].floating_windows.push(window.clone());
            self.set_active_window(workspace, window.clone());

            let output_geo = space.outputs().next().and_then(|o| space.output_geometry(o));
            let win_size = window.geometry().size;
            let loc = if let Some(geo) = output_geo {
                let x = geo.loc.x + (geo.size.w - win_size.w.max(300)) / 2;
                let y = geo.loc.y + (geo.size.h - win_size.h.max(200)) / 2;
                (x.max(0), y.max(0))
            } else {
                (100, 100)
            };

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
                let win_size = win.geometry().size;
                let x = geo.loc.x + (geo.size.w - win_size.w.max(300)) / 2;
                let y = geo.loc.y + (geo.size.h - win_size.h.max(200)) / 2;
                (x.max(0), y.max(0))
            } else {
                (100, 100)
            };
            space.unmap_elem(&win);
            space.map_element(win.clone(), loc, true);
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

    pub fn remove_dead_windows(&mut self) {
        self.workspaces.iter_mut().for_each(|ws| {
            ws.windows.retain(|w| w.alive());
            ws.floating_windows.retain(|w| w.alive());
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
            let map = smithay::desktop::layer_map_for_output(&output);
            let zone = map.non_exclusive_zone();
            if zone.size.w > 0 && zone.size.h > 0 {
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
        // never render underneath it (the status bar is a compositor overlay,
        // not a layer surface, so it does not shrink `non_exclusive_zone`).
        const STATUS_BAR_HEIGHT: i32 = 30;
        let output_y = output_y + STATUS_BAR_HEIGHT;
        let output_height = output_height.saturating_sub(STATUS_BAR_HEIGHT);

        let ws = &mut self.workspaces[self.active_workspace];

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
            return;
        }

        let gap = self.config.border_gap;

        let windows = &mut ws.windows;
        let count = windows.len();
        let rects = compute_dwindle_layout(output_x, output_y, output_width, output_height, gap, count);

        for (i, window) in windows.iter().enumerate() {
            let (x, y, width, height) = rects[i];

            if let Some(toplevel) = window.toplevel() {
                toplevel.with_pending_state(|state| {
                    state.size = Some((width, height).into());
                });
                // configure event due to state change
                toplevel.send_configure();
            }

            space.map_element(window.clone(), (x, y), false);
        }
    }

    pub fn render_elements(
        &self,
        space: &Space<Window>,
        renderer: &GlesRenderer,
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
            if let Some(mut geo) = space.element_geometry(window) {
                let thickness_i32 = border_thickness as i32;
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
