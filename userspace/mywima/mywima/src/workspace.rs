use std::rc::Rc;

use smithay::{
    backend::renderer::gles::GlesRenderer,
    desktop::{Space, Window},
    reexports::wayland_protocols::xdg::shell::server::xdg_toplevel,
    utils::IsAlive,
    wayland::{
        compositor::with_states,
        shell::xdg::{SurfaceCachedState, ToplevelSurface, XdgToplevelSurfaceData},
    },
    utils::{Logical, Rectangle, Size},
};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;

use crate::{
    config::{Config, LayoutMode, WindowRule},
    element::MyRenderElement,
    input::SnapTarget,
    renderer::BorderShader,
};

pub const TITLEBAR_HEIGHT: i32 = 30;
pub const SNAP_EDGE_THRESHOLD: f64 = 16.0;
pub const SNAP_CORNER_BAND: f64 = 80.0;

pub fn window_id(window: &Window) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    window.hash(&mut hasher);
    Some(hasher.finish())
}

pub fn window_wl_surface(window: &Window) -> Option<WlSurface> {
    window
        .toplevel()
        .map(|t| t.wl_surface().clone())
        .or_else(|| window.x11_surface().and_then(|x| x.wl_surface()))
}

pub fn close_window(window: &Window) {
    if let Some(toplevel) = window.toplevel() {
        toplevel.send_close();
    } else if let Some(x11) = window.x11_surface() {
        let _ = x11.close();
    }
}

pub fn window_title_and_app_id(window: &Window) -> (String, String) {
    if let Some(t) = window.toplevel() {
        with_states(t.wl_surface(), |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .map(|d| {
                    let guard = d.lock().unwrap();
                    (
                        guard.title.clone().unwrap_or_default(),
                        guard.app_id.clone().unwrap_or_default(),
                    )
                })
                .unwrap_or_default()
        })
    } else if let Some(x) = window.x11_surface() {
        (x.title(), x.class())
    } else {
        Default::default()
    }
}

/// Compute the usable logical output area after reserving layer-shell exclusive
/// zones and (when `config.builtin_bar` is enabled) the built-in bar's 36px
/// top bar. The bottom dock reserves nothing: it is hover-revealed and
/// overlays windows, so tiled windows extend to the screen bottom.
pub fn usable_output_bounds(space: &Space<Window>, config: &Config) -> Option<Rectangle<i32, Logical>> {
    let output = space.outputs().next().cloned()?;
    let output_geometry = space.output_geometry(&output)?;
    let (ox, mut oy, ow, mut oh) = {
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
    if config.builtin_bar {
        oy += crate::bar::BAR_TOP_HEIGHT;
        oh = oh.saturating_sub(crate::bar::BAR_TOP_HEIGHT);
    }
    Some(Rectangle::new((ox, oy).into(), (ow.max(1), oh.max(1)).into()))
}

/// Clamp a pointer position into `bounds`. Used for snap detection so that
/// dragging the pointer onto the built-in top bar / dock (physically over the
/// screen edge, logically outside the usable area) still counts as the edge.
pub fn clamp_point_to_bounds(bounds: Rectangle<i32, Logical>, px: f64, py: f64) -> (f64, f64) {
    (
        px.clamp(
            bounds.loc.x as f64,
            (bounds.loc.x + bounds.size.w) as f64,
        ),
        py.clamp(
            bounds.loc.y as f64,
            (bounds.loc.y + bounds.size.h) as f64,
        ),
    )
}

/// Clamp a dragged window's surface location inside `bounds`.
/// `titlebar_offset` is `TITLEBAR_HEIGHT` for SSD windows (their titlebar is
/// drawn that far above the surface, so the surface must keep it inside the
/// bounds — otherwise the drag handle ends up under the top bar) and `0` for
/// CSD windows.
pub fn clamp_drag_location(
    bounds: Rectangle<i32, Logical>,
    win_size: Size<i32, Logical>,
    titlebar_offset: i32,
    desired: (i32, i32),
) -> (i32, i32) {
    let min_x = bounds.loc.x;
    let max_x = (bounds.loc.x + bounds.size.w - win_size.w).max(min_x);
    let min_y = bounds.loc.y + titlebar_offset;
    let max_y = (bounds.loc.y + bounds.size.h - win_size.h).max(min_y);
    (desired.0.clamp(min_x, max_x), desired.1.clamp(min_y, max_y))
}

pub fn snap_zone_for_pointer(
    bounds: Rectangle<i32, Logical>,
    px: f64,
    py: f64,
) -> Option<SnapTarget> {
    let left = bounds.loc.x as f64;
    let right = (bounds.loc.x + bounds.size.w) as f64;
    let top = bounds.loc.y as f64;
    let bottom = (bounds.loc.y + bounds.size.h) as f64;

    if px < left - 4.0 || px > right + 4.0 || py < top - 4.0 || py > bottom + 4.0 {
        return None;
    }

    let near_left = (px - left) <= SNAP_EDGE_THRESHOLD;
    let near_right = (right - px) <= SNAP_EDGE_THRESHOLD;
    let near_top = (py - top) <= SNAP_EDGE_THRESHOLD;
    let near_bottom = (bottom - py) <= SNAP_EDGE_THRESHOLD;

    let corner_left = (px - left) <= SNAP_CORNER_BAND;
    let corner_right = (right - px) <= SNAP_CORNER_BAND;
    let corner_top = (py - top) <= SNAP_CORNER_BAND;
    let corner_bottom = (bottom - py) <= SNAP_CORNER_BAND;

    if (near_top && corner_left) || (near_left && corner_top) {
        Some(SnapTarget::TopLeft)
    } else if (near_top && corner_right) || (near_right && corner_top) {
        Some(SnapTarget::TopRight)
    } else if (near_bottom && corner_left) || (near_left && corner_bottom) {
        Some(SnapTarget::BottomLeft)
    } else if (near_bottom && corner_right) || (near_right && corner_bottom) {
        Some(SnapTarget::BottomRight)
    } else if near_top {
        Some(SnapTarget::Maximize)
    } else if near_bottom {
        Some(SnapTarget::Bottom)
    } else if near_left {
        Some(SnapTarget::Left)
    } else if near_right {
        Some(SnapTarget::Right)
    } else {
        None
    }
}

pub fn snap_rect_for_zone(
    bounds: Rectangle<i32, Logical>,
    zone: SnapTarget,
    gap: i32,
) -> WindowRect {
    let g = gap.max(0);
    let x = bounds.loc.x + g;
    let y = bounds.loc.y + g;
    let w = (bounds.size.w - 2 * g).max(100);
    let h = (bounds.size.h - 2 * g).max(100);
    let half_w = ((w - g) / 2).max(100);
    let right_x = x + half_w + g;
    let right_w = (x + w - right_x).max(100);
    let half_h = ((h - g) / 2).max(100);
    let bottom_y = y + half_h + g;
    let bottom_h = (y + h - bottom_y).max(100);

    match zone {
        SnapTarget::Left => WindowRect { x, y, w: half_w, h },
        SnapTarget::Right => WindowRect { x: right_x, y, w: right_w, h },
        SnapTarget::Top => WindowRect { x, y, w, h: half_h },
        SnapTarget::Bottom => WindowRect { x, y: bottom_y, w, h: bottom_h },
        SnapTarget::TopLeft => WindowRect { x, y, w: half_w, h: half_h },
        SnapTarget::TopRight => WindowRect { x: right_x, y, w: right_w, h: half_h },
        SnapTarget::BottomLeft => WindowRect { x, y: bottom_y, w: half_w, h: bottom_h },
        SnapTarget::BottomRight => WindowRect { x: right_x, y: bottom_y, w: right_w, h: bottom_h },
        SnapTarget::Maximize => WindowRect { x, y, w, h },
    }
}

pub fn cascade_floating_location(
    bounds: Rectangle<i32, Logical>,
    win_size: Size<i32, Logical>,
    existing_count: usize,
) -> (i32, i32) {
    let (cx, cy) = center_on_output(&bounds, win_size);
    let step = (existing_count % 6) as i32;
    let offset = (step - 2) * 28;
    let max_x = (bounds.loc.x + bounds.size.w - win_size.w).max(bounds.loc.x);
    let max_y = (bounds.loc.y + bounds.size.h - win_size.h).max(bounds.loc.y);
    (
        (cx + offset).clamp(bounds.loc.x, max_x),
        (cy + offset).clamp(bounds.loc.y, max_y),
    )
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct WorkspaceSnapshot {
    pub index: usize,
    pub number: usize,
    pub mode: LayoutMode,
    pub active: bool,
    pub window_count: usize,
    pub floating_count: usize,
    pub minimized_count: usize,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct WindowSnapshot {
    pub id: u64,
    pub title: String,
    pub app_id: String,
    pub workspace: usize,
    pub tiled: bool,
    pub floating: bool,
    pub minimized: bool,
    pub fullscreen: bool,
    pub maximized: bool,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub focused: bool,
}

pub fn is_dialog(window: &Window) -> bool {
    if let Some(t) = window.toplevel() {
        return t.parent().is_some();
    }
    if let Some(x) = window.x11_surface() {
        use smithay::xwayland::xwm::WmWindowType;
        return x.is_popup()
            || x.is_override_redirect()
            || matches!(
                x.window_type(),
                Some(
                    WmWindowType::Dialog
                        | WmWindowType::Utility
                        | WmWindowType::Splash
                        | WmWindowType::Toolbar
                        | WmWindowType::Menu
                        | WmWindowType::DropdownMenu
                        | WmWindowType::PopupMenu
                        | WmWindowType::Notification
                )
            );
    }
    false
}

/// The size bounds the client declared with `xdg_toplevel.set_min_size` and
/// `set_max_size`. A value of 0 on an axis means "this axis is not
/// constrained".
pub fn client_size_bounds(window: &Window) -> (Size<i32, Logical>, Size<i32, Logical>) {
    if let Some(toplevel) = window.toplevel() {
        return with_states(toplevel.wl_surface(), |states| {
            let mut cached = states.cached_state.get::<SurfaceCachedState>();
            let pending = cached.pending();
            (pending.min_size, pending.max_size)
        });
    }
    if let Some(x11) = window.x11_surface() {
        if let Some(hints) = x11.size_hints() {
            let min = hints.min_size.unwrap_or((0, 0));
            let max = hints.max_size.unwrap_or((0, 0));
            return (Size::from(min), Size::from(max));
        }
    }
    (Size::from((0, 0)), Size::from((0, 0)))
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
    /// Saved floating geometry before edge/corner/keyboard snapping so dragging
    /// away or calling `unsnap` restores the original floating size & position.
    pre_snap_geometries: Vec<(Window, WindowRect)>,
    /// Current layout mode for this workspace (`Tiling` or `Floating`).
    mode: LayoutMode,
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
    /// Per-split ratios (`0.15..=0.85`, default `0.5`) for the dwindle tree.
    split_ratios: Vec<f32>,
}

impl Workspace {
    pub fn new(mode: LayoutMode) -> Self {
        Self {
            windows: Vec::new(),
            floating_windows: Vec::new(),
            floating_positions: Vec::new(),
            pre_snap_geometries: Vec::new(),
            mode,
            layout: Vec::new(),
            target_layout: Vec::new(),
            animations: Vec::new(),
            configured: Vec::new(),
            active_window: None,
            fullscreen_window: None,
            maximized_window: None,
            minimized_windows: Vec::new(),
            split_ratios: Vec::new(),
        }
    }
}

pub struct Workspaces {
    config: Rc<Config>,
    workspaces: Vec<Workspace>,
    active_workspace: usize,
    previous_workspace: usize,
    pub csd_windows: std::collections::HashSet<WlSurface>,
    last_layout_bounds: (i32, i32, i32, i32),
    skip_animation_once: bool,
    pub snap_preview: Option<WindowRect>,
}

impl Workspaces {
    pub fn is_ssd(&self, window: &Window) -> bool {
        if let Some(toplevel) = window.toplevel() {
            !self.csd_windows.contains(toplevel.wl_surface())
        } else if let Some(x11) = window.x11_surface() {
            !x11.is_override_redirect() && !x11.is_decorated()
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
        let default_mode = config.default_layout_mode;
        Self {
            config,
            workspaces: (0..=8).map(|_| Workspace::new(default_mode)).collect(),
            active_workspace: 0,
            previous_workspace: 0,
            csd_windows: std::collections::HashSet::new(),
            last_layout_bounds: (0, 0, 1280, 800),
            skip_animation_once: false,
            snap_preview: None,
        }
    }

    pub fn reload_config(&mut self, new_config: Rc<Config>, space: &mut Space<Window>) {
        self.config = new_config;
        self.refresh_geometry(space);
    }

    pub fn layout_mode(&self, workspace: usize) -> LayoutMode {
        self.workspaces
            .get(workspace)
            .map(|w| w.mode)
            .unwrap_or_default()
    }

    pub fn active_layout_mode(&self) -> LayoutMode {
        self.layout_mode(self.active_workspace)
    }

    pub fn set_layout_mode(
        &mut self,
        workspace: usize,
        mode: LayoutMode,
        space: &mut Space<Window>,
    ) -> bool {
        if workspace >= self.workspaces.len() {
            return false;
        }
        if self.workspaces[workspace].mode == mode {
            return false;
        }
        self.workspaces[workspace].mode = mode;

        match mode {
            LayoutMode::Floating => {
                // Move tiled windows into floating_windows preserving their current on-screen coordinates.
                let tiled: Vec<Window> = self.workspaces[workspace].windows.drain(..).collect();
                for win in tiled {
                    let loc = space
                        .element_location(&win)
                        .map(|p| (p.x, p.y))
                        .unwrap_or((80, 80));
                    record_floating_pos(
                        &mut self.workspaces[workspace].floating_positions,
                        &win,
                        loc,
                    );
                    self.workspaces[workspace].floating_windows.push(win);
                }
            }
            LayoutMode::Tiling => {
                // Move eligible floating windows back into the tiled dwindle list.
                let floating: Vec<Window> =
                    self.workspaces[workspace].floating_windows.drain(..).collect();
                for win in floating {
                    let rule_float = self.matching_rule(&win).and_then(|r| r.floating);
                    let must_float = should_float(&win) || rule_float == Some(true);
                    if must_float {
                        self.workspaces[workspace].floating_windows.push(win);
                    } else {
                        self.workspaces[workspace]
                            .pre_snap_geometries
                            .retain(|(w, _)| w != &win);
                        self.workspaces[workspace].windows.push(win);
                    }
                }
            }
        }
        self.refresh_geometry(space);
        true
    }

    pub fn toggle_layout_mode(&mut self, space: &mut Space<Window>) -> LayoutMode {
        let next = match self.active_layout_mode() {
            LayoutMode::Tiling => LayoutMode::Floating,
            LayoutMode::Floating => LayoutMode::Tiling,
        };
        self.set_layout_mode(self.active_workspace, next, space);
        next
    }

    pub fn matching_rule(&self, window: &Window) -> Option<&WindowRule> {
        if self.config.window_rules.is_empty() {
            return None;
        }
        let (title, app_id) = window_title_and_app_id(window);
        let title_low = title.to_lowercase();
        let app_low = app_id.to_lowercase();
        self.config.window_rules.iter().find(|rule| {
            let app_ok = rule
                .app_id
                .as_ref()
                .map(|pat| !pat.is_empty() && app_low.contains(&pat.to_lowercase()))
                .unwrap_or(true);
            let title_ok = rule
                .title
                .as_ref()
                .map(|pat| !pat.is_empty() && title_low.contains(&pat.to_lowercase()))
                .unwrap_or(true);
            (rule.app_id.is_some() || rule.title.is_some()) && app_ok && title_ok
        })
    }

    pub fn should_float_in_ws(&self, workspace: usize, window: &Window) -> bool {
        if let Some(rule) = self.matching_rule(window) {
            if let Some(forced) = rule.floating {
                return forced || should_float(window);
            }
        }
        self.layout_mode(workspace) == LayoutMode::Floating || should_float(window)
    }

    pub fn find_window_by_id(&self, id: u64) -> Option<Window> {
        for ws in &self.workspaces {
            for w in ws
                .windows
                .iter()
                .chain(ws.floating_windows.iter())
                .chain(ws.minimized_windows.iter())
            {
                if window_id(w) == Some(id) {
                    return Some(w.clone());
                }
            }
        }
        None
    }

    pub fn workspace_of_window(&self, window: &Window) -> Option<usize> {
        self.workspaces.iter().position(|ws| {
            ws.windows.iter().any(|w| w == window)
                || ws.floating_windows.iter().any(|w| w == window)
                || ws.minimized_windows.iter().any(|w| w == window)
        })
    }

    pub fn workspace_snapshots(&self) -> Vec<WorkspaceSnapshot> {
        self.workspaces
            .iter()
            .enumerate()
            .map(|(i, ws)| WorkspaceSnapshot {
                index: i,
                number: i + 1,
                mode: ws.mode,
                active: i == self.active_workspace,
                window_count: ws.windows.len() + ws.floating_windows.len(),
                floating_count: ws.floating_windows.len(),
                minimized_count: ws.minimized_windows.len(),
            })
            .collect()
    }

    pub fn window_snapshots(&self, space: &Space<Window>) -> Vec<WindowSnapshot> {
        let active_win = self.get_active_window();
        let mut out = Vec::new();
        for (ws_idx, ws) in self.workspaces.iter().enumerate() {
            for (is_tiled, is_min, w) in ws
                .windows
                .iter()
                .map(|w| (true, false, w))
                .chain(ws.floating_windows.iter().map(|w| (false, false, w)))
                .chain(ws.minimized_windows.iter().map(|w| (false, true, w)))
            {
                let Some(id) = window_id(w) else {
                    continue;
                };
                let (title, app_id) = window_title_and_app_id(w);
                let loc = space.element_location(w).unwrap_or_default();
                let size = w.geometry().size;
                out.push(WindowSnapshot {
                    id,
                    title,
                    app_id,
                    workspace: ws_idx,
                    tiled: is_tiled,
                    floating: !is_tiled && !is_min,
                    minimized: is_min,
                    fullscreen: ws.fullscreen_window.as_ref() == Some(w),
                    maximized: ws.maximized_window.as_ref() == Some(w),
                    x: loc.x,
                    y: loc.y,
                    w: size.w,
                    h: size.h,
                    focused: active_win.as_ref() == Some(w),
                });
            }
        }
        out
    }

    pub fn unminimize_window_by_id(&mut self, id: u64, space: &mut Space<Window>) -> Option<Window> {
        for (ws_idx, ws) in self.workspaces.iter_mut().enumerate() {
            if let Some(pos) = ws.minimized_windows.iter().position(|w| window_id(w) == Some(id)) {
                let win = ws.minimized_windows.remove(pos);
                self.previous_workspace = self.active_workspace;
                self.active_workspace = ws_idx;
                self.insert_window(ws_idx, win.clone(), space);
                return Some(win);
            }
        }
        None
    }

    pub fn focus_window(&mut self, window: &Window, space: &mut Space<Window>) -> bool {
        if let Some(ws_idx) = self.workspace_of_window(window) {
            if let Some(pos) = self.workspaces[ws_idx]
                .minimized_windows
                .iter()
                .position(|w| w == window)
            {
                let win = self.workspaces[ws_idx].minimized_windows.remove(pos);
                self.previous_workspace = self.active_workspace;
                self.active_workspace = ws_idx;
                self.insert_window(ws_idx, win, space);
                return true;
            }
            if ws_idx != self.active_workspace {
                self.previous_workspace = self.active_workspace;
                self.active_workspace = ws_idx;
            }
            self.set_active_window(ws_idx, window.clone());
            self.refresh_geometry(space);
            return true;
        }
        false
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

    pub fn find_window_by_x11(&self, x11: &smithay::xwayland::X11Surface) -> Option<Window> {
        for ws in &self.workspaces {
            for w in ws
                .windows
                .iter()
                .chain(ws.floating_windows.iter())
                .chain(ws.minimized_windows.iter())
            {
                if w.x11_surface() == Some(x11) {
                    return Some(w.clone());
                }
            }
            if let Some(ref fs) = ws.fullscreen_window {
                if fs.x11_surface() == Some(x11) {
                    return Some(fs.clone());
                }
            }
            if let Some(ref max) = ws.maximized_window {
                if max.x11_surface() == Some(x11) {
                    return Some(max.clone());
                }
            }
        }
        None
    }

    pub fn is_window_maximized(&self, window: &Window) -> bool {
        self.workspaces
            .iter()
            .any(|ws| ws.maximized_window.as_ref() == Some(window))
    }

    pub fn is_window_fullscreen(&self, window: &Window) -> bool {
        self.workspaces
            .iter()
            .any(|ws| ws.fullscreen_window.as_ref() == Some(window))
    }

    pub fn is_window_minimized(&self, window: &Window) -> bool {
        self.workspaces
            .iter()
            .any(|ws| ws.minimized_windows.iter().any(|w| w == window))
    }

    pub fn find_window_by_wl_surface(&self, wl_surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface) -> Option<Window> {
        for ws in &self.workspaces {
            for w in ws.windows.iter().chain(ws.floating_windows.iter()).chain(ws.minimized_windows.iter()) {
                if window_wl_surface(w).as_ref() == Some(wl_surface) {
                    return Some(w.clone());
                }
            }
            if let Some(ref fs) = ws.fullscreen_window {
                if window_wl_surface(fs).as_ref() == Some(wl_surface) {
                    return Some(fs.clone());
                }
            }
            if let Some(ref max) = ws.maximized_window {
                if window_wl_surface(max).as_ref() == Some(wl_surface) {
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

    pub fn unminimize_window(&mut self, window: &Window, space: &mut Space<Window>) -> bool {
        let mut found_ws = None;
        for (idx, ws) in self.workspaces.iter_mut().enumerate() {
            if let Some(pos) = ws.minimized_windows.iter().position(|w| w == window) {
                ws.minimized_windows.remove(pos);
                found_ws = Some(idx);
                break;
            }
        }
        let Some(ws_idx) = found_ws else {
            return false;
        };
        if ws_idx != self.active_workspace {
            self.previous_workspace = self.active_workspace;
            self.active_workspace = ws_idx;
        }
        self.insert_window(ws_idx, window.clone(), space);
        true
    }

    pub fn restore_last_minimized(&mut self, space: &mut Space<Window>) -> Option<Window> {
        let ws_idx = self.active_workspace;
        let window = self.workspaces[ws_idx].minimized_windows.pop()?;
        self.insert_window(ws_idx, window.clone(), space);
        Some(window)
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
            close_window(&window);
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
        let target_ws = self
            .matching_rule(&window)
            .and_then(|r| r.workspace)
            .map(|w| w.min(self.workspaces.len().saturating_sub(1)))
            .unwrap_or(workspace);
        let float_it = self.should_float_in_ws(target_ws, &window);
        // eprintln! (not println!): the compositor's stdout is a serial
        // device, which is block-buffered, so a trace line can sit in the
        // buffer for a long time.
        eprintln!(
            "[window] place: {} (mode={:?} dialog={} fixed_size={})",
            if float_it { "floating" } else { "tiled" },
            self.layout_mode(target_ws),
            is_dialog(&window),
            is_fixed_size(&window),
        );
        if float_it {
            let existing_count = self.workspaces[target_ws].floating_windows.len();
            self.workspaces[target_ws].floating_windows.push(window.clone());
            self.set_active_window(target_ws, window.clone());

            let bounds = usable_output_bounds(space, &self.config)
                .or_else(|| space.outputs().next().and_then(|o| space.output_geometry(o)));
            let win_size = window.geometry().size;
            let loc = if let Some(geo) = bounds {
                cascade_floating_location(geo, win_size, existing_count)
            } else {
                (100, 100)
            };
            record_floating_pos(
                &mut self.workspaces[target_ws].floating_positions,
                &window,
                loc,
            );

            space.map_element(window, loc, true);
            self.refresh_geometry(space);
        } else {
            self.workspaces[target_ws].windows.push(window.clone());
            self.set_active_window(target_ws, window);
            self.refresh_geometry(space);
        }
    }

    /// Move the focused window between the tiling list and the floating list.
    /// When newly floating, center it on the output; when newly tiled, let the
    /// next `refresh_geometry` lay it out with dwindle.
    pub fn toggle_float(&mut self, workspace: usize, window: &Window, space: &mut Space<Window>) {
        let bounds = usable_output_bounds(space, &self.config)
            .or_else(|| space.outputs().next().and_then(|o| space.output_geometry(o)));
        let ws = &mut self.workspaces[workspace];

        let was_tiling = ws.windows.iter().position(|w| w == window).is_some();

        if was_tiling {
            let pos = ws.windows.iter().position(|w| w == window).unwrap();
            let win = ws.windows.remove(pos);
            let loc = if let Some(geo) = bounds {
                center_on_output(&geo, win.geometry().size)
            } else {
                (100, 100)
            };
            space.unmap_elem(&win);
            space.map_element(win.clone(), loc, true);
            record_floating_pos(&mut ws.floating_positions, &win, loc);
            ws.configured.retain(|(w, _)| w != &win);
            if let Some(toplevel) = win.toplevel() {
                toplevel.with_pending_state(|state| {
                    state.size = None;
                });
                toplevel.send_configure();
            }
            ws.floating_windows.push(win);
        } else if let Some(pos) = ws.floating_windows.iter().position(|w| w == window) {
            let win = ws.floating_windows.remove(pos);
            ws.pre_snap_geometries.retain(|(w, _)| w != &win);
            ws.windows.push(win);
        } else {
            return;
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
            ws.pre_snap_geometries.retain(|(w, _)| w != window);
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
        let Some(pos_in_floating) = self.workspaces[workspace]
            .floating_windows
            .iter()
            .position(|w| w == window)
        else {
            return false;
        };
        if self.workspaces[workspace]
            .pre_snap_geometries
            .iter()
            .any(|(w, _)| w == window)
        {
            return false;
        }
        let size = window.geometry().size;
        if size.w <= 0 || size.h <= 0 {
            return false;
        }
        let Some(bounds) = usable_output_bounds(space, &self.config)
            .or_else(|| space.outputs().next().and_then(|o| space.output_geometry(o)))
        else {
            return false;
        };
        let loc = cascade_floating_location(bounds, size, pos_in_floating);
        record_floating_pos(&mut self.workspaces[workspace].floating_positions, window, loc);
        space.map_element(window.clone(), loc, true);
        self.refresh_geometry(space);
        true
    }

    /// Re-evaluate whether a tiled window should actually float.
    ///
    /// Clients send `xdg_toplevel.set_min_size`/`set_max_size` or `set_parent`
    /// *after* `get_toplevel`, i.e. after the compositor has already created the
    /// toplevel and decided how to place it. The decision therefore has to be
    /// revisited once the window is actually mapped or committed.
    ///
    /// Returns true when the window was moved to the floating list.
    pub fn refloat_if_should_float(
        &mut self,
        workspace: usize,
        window: &Window,
        space: &mut Space<Window>,
    ) -> bool {
        if !self.should_float_in_ws(workspace, window) {
            return false;
        }
        let pos = self.workspaces[workspace]
            .windows
            .iter()
            .position(|w| w == window);
        let Some(pos) = pos else {
            return false;
        };

        let bounds = usable_output_bounds(space, &self.config)
            .or_else(|| space.outputs().next().and_then(|o| space.output_geometry(o)));
        let ws = &mut self.workspaces[workspace];
        let win = ws.windows.remove(pos);
        let existing_count = ws.floating_windows.len();
        let loc = if let Some(geo) = bounds {
            cascade_floating_location(geo, win.geometry().size, existing_count)
        } else {
            (100, 100)
        };
        space.unmap_elem(&win);
        space.map_element(win.clone(), loc, true);
        record_floating_pos(&mut ws.floating_positions, &win, loc);
        ws.configured.retain(|(w, _)| w != &win);
        if let Some(toplevel) = win.toplevel() {
            toplevel.with_pending_state(|state| {
                state.size = None;
            });
            toplevel.send_configure();
        }
        ws.floating_windows.push(win);
        self.refresh_geometry(space);
        true
    }

    pub fn refloat_if_fixed_size(
        &mut self,
        workspace: usize,
        window: &Window,
        space: &mut Space<Window>,
    ) -> bool {
        self.refloat_if_should_float(workspace, window, space)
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
            ws.pre_snap_geometries.retain(|(w, _)| w.alive());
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

        let bounds = usable_output_bounds(space, &self.config).unwrap_or(output_geometry);
        let (output_x, output_y, output_width, output_height) =
            (bounds.loc.x, bounds.loc.y, bounds.size.w, bounds.size.h);
        self.last_layout_bounds = (output_x, output_y, output_width, output_height);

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
                    let is_ssd = !csd_windows.contains(toplevel.wl_surface());
                    let (win_h, win_y) = if is_ssd {
                        ((output_height - TITLEBAR_HEIGHT).max(1), output_y + TITLEBAR_HEIGHT)
                    } else {
                        (output_height, output_y)
                    };
                    toplevel.with_pending_state(|state| {
                        state.size = Some((output_width, win_h).into());
                    });
                    toplevel.send_configure();
                    space.map_element(max_win.clone(), (output_x, win_y), false);
                } else {
                    space.map_element(max_win.clone(), (output_x, output_y), false);
                }
                ws.animations.clear();
                ws.layout.clear();
                ws.target_layout.clear();
                return;
            }

            let count = ws.windows.len();
            let needed_splits = count.saturating_sub(1);
            if ws.split_ratios.len() < needed_splits {
                ws.split_ratios.resize(needed_splits, 0.5);
            } else if ws.split_ratios.len() > needed_splits {
                ws.split_ratios.truncate(needed_splits);
            }
            let (rects, _) = compute_dwindle_layout_with_splits(
                output_x,
                output_y,
                output_width,
                output_height,
                gap,
                count,
                &ws.split_ratios,
            );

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
            // Floating windows may go under the hover dock (it overlays on
            // reveal): clamp to the usable area, never above it (top bar).
            let size = window.geometry().size;
            let max_x = (output_x + output_width).max(output_x);
            let max_y = (output_y + output_height).max(output_y);
            // `.max(output_*)` guards the case where the window is larger
            // than the (possibly just-resized) output: clamp(min > max)
            // would panic.
            let x = loc.0.clamp(output_x, max_x.saturating_sub(size.w).max(output_x));
            let y = loc.1.clamp(output_y, max_y.saturating_sub(size.h).max(output_y));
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
        let animate = self.config.animation_duration_ms > 0 && !self.skip_animation_once;
        self.skip_animation_once = false;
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
            } else if let Some(x11) = window.x11_surface() {
                let _ = x11.configure(Rectangle::new(
                    (rect.x, rect.y).into(),
                    (target_w.max(1), target_h.max(1)).into(),
                ));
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
        if let Some(preview) = self.snap_preview {
            let preview_geo = Rectangle::new((preview.x, preview.y).into(), (preview.w, preview.h).into());
            let fill = crate::config::parse_hex_color32f(&self.config.theme.primary, 0.20);
            let outline_u32 = u32::from_str_radix(
                self.config.theme.primary.trim().trim_start_matches('#'),
                16,
            )
            .map(|rgb| 0xFF00_0000 | rgb)
            .unwrap_or(self.config.active_border);
            elements.push(MyRenderElement::from(BorderShader::element(
                renderer,
                preview_geo,
                0.85,
                outline_u32,
                2.0,
                border_radius,
            )));
            elements.push(MyRenderElement::from(crate::renderer::RoundedBoxShader::element(
                renderer,
                preview_geo,
                fill,
                border_radius,
                1.5,
            )));
        }
        for (i, window) in ws
            .windows
            .iter()
            .chain(ws.floating_windows.iter())
            .filter(|w| !w.geometry().is_empty())
            .enumerate()
        {
            // Skip server-side border for clients that requested CSD.
            if !self.is_ssd(window) {
                continue;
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

    pub fn refresh_geometry_immediate(&mut self, space: &mut Space<Window>) {
        self.skip_animation_once = true;
        self.refresh_geometry(space);
    }

    pub fn is_window_snapped(&self, window: &Window) -> bool {
        self.workspaces[self.active_workspace]
            .pre_snap_geometries
            .iter()
            .any(|(w, _)| w == window)
    }

    /// Restore a snapped window's pre-snap floating size when the user begins
    /// dragging it away from an edge.
    pub fn restore_pre_snap_on_drag(
        &mut self,
        window: &Window,
        pointer_x: f64,
        pointer_y: f64,
        space: &mut Space<Window>,
    ) -> Option<(i32, i32)> {
        let is_ssd = self.is_ssd(window);
        let ws = &mut self.workspaces[self.active_workspace];
        let pos = ws.pre_snap_geometries.iter().position(|(w, _)| w == window)?;
        let (_, saved) = ws.pre_snap_geometries.remove(pos);
        if let Some(toplevel) = window.toplevel() {
            toplevel.with_pending_state(|s| {
                s.size = Some((saved.w, saved.h).into());
            });
            toplevel.send_configure();
        }
        // Keep the restored window inside the usable area (never under the
        // top bar): origin comes from the bounds, not a hardcoded (0, 0).
        let (ox, oy, max_x, max_y) = match usable_output_bounds(space, &self.config) {
            Some(b) => (b.loc.x, b.loc.y, b.loc.x + b.size.w, b.loc.y + b.size.h),
            None => (0, 0, i32::MAX, i32::MAX),
        };
        let tb_offset = if is_ssd { TITLEBAR_HEIGHT } else { 0 };
        let nx = (pointer_x as i32 - saved.w / 2).clamp(ox, (max_x - saved.w).max(ox));
        let ny = (pointer_y as i32 - 15).clamp(oy + tb_offset, (max_y - saved.h).max(oy + tb_offset));
        record_floating_pos(&mut ws.floating_positions, window, (nx, ny));
        space.map_element(window.clone(), (nx, ny), true);
        Some((nx, ny))
    }

    pub fn update_snap_preview(
        &mut self,
        window: &Window,
        ptr_x: f64,
        ptr_y: f64,
        space: &Space<Window>,
    ) -> Option<SnapTarget> {
        if self.is_window_tiled(window) {
            self.snap_preview = None;
            return None;
        }
        let bounds = usable_output_bounds(space, &self.config)?;
        let (cx, cy) = clamp_point_to_bounds(bounds, ptr_x, ptr_y);
        let zone = snap_zone_for_pointer(bounds, cx, cy);
        self.snap_preview = zone.map(|z| snap_rect_for_zone(bounds, z, self.config.border_gap));
        zone
    }

    pub fn finish_snap_drag(
        &mut self,
        window: &Window,
        ptr_x: f64,
        ptr_y: f64,
        space: &mut Space<Window>,
    ) -> bool {
        self.snap_preview = None;
        if self.is_window_tiled(window) {
            return false;
        }
        let Some(bounds) = usable_output_bounds(space, &self.config) else {
            return false;
        };
        let (cx, cy) = clamp_point_to_bounds(bounds, ptr_x, ptr_y);
        if let Some(zone) = snap_zone_for_pointer(bounds, cx, cy) {
            self.snap_window(window, zone, space)
        } else {
            false
        }
    }

    pub fn snap_window(
        &mut self,
        window: &Window,
        zone: SnapTarget,
        space: &mut Space<Window>,
    ) -> bool {
        if self.is_window_tiled(window) {
            self.toggle_float(self.active_workspace, window, space);
        }
        let Some(bounds) = usable_output_bounds(space, &self.config) else {
            return false;
        };
        let target = snap_rect_for_zone(bounds, zone, self.config.border_gap);
        let is_ssd = self.is_ssd(window);
        let ws = &mut self.workspaces[self.active_workspace];
        if !ws.floating_windows.iter().any(|w| w == window) {
            return false;
        }
        if !ws.pre_snap_geometries.iter().any(|(w, _)| w == window) {
            let loc = space.element_location(window).unwrap_or_default();
            let sz = window.geometry().size;
            ws.pre_snap_geometries.push((
                window.clone(),
                WindowRect {
                    x: loc.x,
                    y: loc.y,
                    w: sz.w.max(200),
                    h: sz.h.max(150),
                },
            ));
        }

        let (win_y, win_h) = if is_ssd {
            (target.y + TITLEBAR_HEIGHT, (target.h - TITLEBAR_HEIGHT).max(100))
        } else {
            (target.y, target.h)
        };
        let (win_w, win_h) = clamp_size_to_client(window, target.w, win_h);
        if let Some(toplevel) = window.toplevel() {
            toplevel.with_pending_state(|s| {
                s.size = Some((win_w, win_h).into());
            });
            toplevel.send_configure();
        }
        record_floating_pos(&mut ws.floating_positions, window, (target.x, win_y));
        space.map_element(window.clone(), (target.x, win_y), true);
        self.refresh_geometry_immediate(space);
        true
    }

    pub fn unsnap_window(&mut self, window: &Window, space: &mut Space<Window>) -> bool {
        let ws = &mut self.workspaces[self.active_workspace];
        let Some(pos) = ws.pre_snap_geometries.iter().position(|(w, _)| w == window) else {
            return false;
        };
        let (_, saved) = ws.pre_snap_geometries.remove(pos);
        if let Some(toplevel) = window.toplevel() {
            toplevel.with_pending_state(|s| {
                s.size = Some((saved.w, saved.h).into());
            });
            toplevel.send_configure();
        }
        record_floating_pos(&mut ws.floating_positions, window, (saved.x, saved.y));
        space.map_element(window.clone(), (saved.x, saved.y), true);
        self.refresh_geometry_immediate(space);
        true
    }

    /// Adjust the dwindle split ratio(s) corresponding to dragging `edge` of `window`
    /// toward `pointer_pos` without detaching `window` from the tiling grid.
    pub fn adjust_tiled_split_for_edge(
        &mut self,
        window: &Window,
        edge: crate::state::ResizeEdge,
        pointer_x: f64,
        pointer_y: f64,
        space: &mut Space<Window>,
    ) -> bool {
        let ws_index = self.active_workspace;
        let (ox, oy, ow, oh) = self.last_layout_bounds;
        let gap = self.config.border_gap;
        let half_gap = gap / 2;

        let changed = {
            let ws = &mut self.workspaces[ws_index];
            let Some(win_idx) = ws.windows.iter().position(|w| w == window) else {
                return false;
            };
            let count = ws.windows.len();
            if count <= 1 {
                return false;
            }
            let needed = count.saturating_sub(1);
            if ws.split_ratios.len() < needed {
                ws.split_ratios.resize(needed, 0.5);
            }
            let (rects, splits) =
                compute_dwindle_layout_with_splits(ox, oy, ow, oh, gap, count, &ws.split_ratios);
            let Some(&(wx, wy, ww, wh)) = rects.get(win_idx) else {
                return false;
            };

            let check_x = matches!(
                edge,
                crate::state::ResizeEdge::Left
                    | crate::state::ResizeEdge::Right
                    | crate::state::ResizeEdge::TopLeft
                    | crate::state::ResizeEdge::BottomLeft
                    | crate::state::ResizeEdge::TopRight
                    | crate::state::ResizeEdge::BottomRight
            );
            let check_y = matches!(
                edge,
                crate::state::ResizeEdge::Top
                    | crate::state::ResizeEdge::Bottom
                    | crate::state::ResizeEdge::TopLeft
                    | crate::state::ResizeEdge::BottomLeft
                    | crate::state::ResizeEdge::TopRight
                    | crate::state::ResizeEdge::BottomRight
            );

            let want_left = matches!(
                edge,
                crate::state::ResizeEdge::Left
                    | crate::state::ResizeEdge::TopLeft
                    | crate::state::ResizeEdge::BottomLeft
            );
            let want_top = matches!(
                edge,
                crate::state::ResizeEdge::Top
                    | crate::state::ResizeEdge::TopLeft
                    | crate::state::ResizeEdge::TopRight
            );

            let mut updated = false;
            if check_x {
                let target_edge_x = if want_left {
                    wx - half_gap
                } else {
                    wx + ww + half_gap
                };
                if let Some(split) = splits.iter().find(|s| {
                    s.horizontal
                        && (s.split_pos - target_edge_x).abs() <= 4
                        && wy >= s.cell_y
                        && (wy + wh) <= (s.cell_y + s.cell_h + 4)
                }) {
                    if split.cell_span > 0 {
                        let new_ratio =
                            ((pointer_x - split.cell_origin as f64) / split.cell_span as f64)
                                as f32;
                        ws.split_ratios[split.split_index] = new_ratio.clamp(0.15, 0.85);
                        updated = true;
                    }
                }
            }
            if check_y {
                let target_edge_y = if want_top {
                    wy - half_gap
                } else {
                    wy + wh + half_gap
                };
                if let Some(split) = splits.iter().find(|s| {
                    !s.horizontal
                        && (s.split_pos - target_edge_y).abs() <= 4
                        && wx >= s.cell_x
                        && (wx + ww) <= (s.cell_x + s.cell_w + 4)
                }) {
                    if split.cell_span > 0 {
                        let new_ratio =
                            ((pointer_y - split.cell_origin as f64) / split.cell_span as f64)
                                as f32;
                        ws.split_ratios[split.split_index] = new_ratio.clamp(0.15, 0.85);
                        updated = true;
                    }
                }
            }
            updated
        };

        if changed {
            self.refresh_geometry_immediate(space);
        }
        changed
    }

    /// Keyboard-driven tiled split resize (`step` along `dir`).
    pub fn resize_active_split(&mut self, dir: crate::input::Direction, space: &mut Space<Window>) {
        let ws_index = self.active_workspace;
        let (ox, oy, ow, oh) = self.last_layout_bounds;
        let gap = self.config.border_gap;
        let half_gap = gap / 2;
        const STEP: f32 = 0.05;

        let changed = {
            let ws = &mut self.workspaces[ws_index];
            let Some(active_idx) = ws.active_window else {
                return;
            };
            if active_idx >= ws.windows.len() || ws.windows.len() <= 1 {
                return;
            }
            let count = ws.windows.len();
            let needed = count.saturating_sub(1);
            if ws.split_ratios.len() < needed {
                ws.split_ratios.resize(needed, 0.5);
            }
            let (rects, splits) =
                compute_dwindle_layout_with_splits(ox, oy, ow, oh, gap, count, &ws.split_ratios);
            let Some(&(wx, wy, ww, wh)) = rects.get(active_idx) else {
                return;
            };

            let horizontal = matches!(dir, crate::input::Direction::Left | crate::input::Direction::Right);
            let delta = match dir {
                crate::input::Direction::Left | crate::input::Direction::Up => -STEP,
                crate::input::Direction::Right | crate::input::Direction::Down => STEP,
            };

            // Prefer the split on the right/bottom side of the window, otherwise the left/top side.
            let near_right_or_bottom = if horizontal { wx + ww + half_gap } else { wy + wh + half_gap };
            let near_left_or_top = if horizontal { wx - half_gap } else { wy - half_gap };

            let target_split = splits
                .iter()
                .find(|s| {
                    s.horizontal == horizontal
                        && (s.split_pos - near_right_or_bottom).abs() <= 4
                        && if horizontal {
                            wy >= s.cell_y && (wy + wh) <= (s.cell_y + s.cell_h + 4)
                        } else {
                            wx >= s.cell_x && (wx + ww) <= (s.cell_x + s.cell_w + 4)
                        }
                })
                .or_else(|| {
                    splits.iter().find(|s| {
                        s.horizontal == horizontal
                            && (s.split_pos - near_left_or_top).abs() <= 4
                            && if horizontal {
                                wy >= s.cell_y && (wy + wh) <= (s.cell_y + s.cell_h + 4)
                            } else {
                                wx >= s.cell_x && (wx + ww) <= (s.cell_x + s.cell_w + 4)
                            }
                    })
                });

            if let Some(split) = target_split {
                let idx = split.split_index;
                ws.split_ratios[idx] = (ws.split_ratios[idx] + delta).clamp(0.15, 0.85);
                true
            } else {
                false
            }
        };

        if changed {
            self.refresh_geometry(space);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DwindleSplit {
    pub split_index: usize,
    pub horizontal: bool,
    pub cell_origin: i32,
    pub cell_span: i32,
    pub split_pos: i32,
    pub cell_x: i32,
    pub cell_y: i32,
    pub cell_w: i32,
    pub cell_h: i32,
}

pub fn compute_dwindle_layout(
    output_x: i32,
    output_y: i32,
    output_w: i32,
    output_h: i32,
    gap: i32,
    count: usize,
) -> Vec<(i32, i32, i32, i32)> {
    compute_dwindle_layout_with_splits(output_x, output_y, output_w, output_h, gap, count, &[]).0
}

pub fn compute_dwindle_layout_with_splits(
    output_x: i32,
    output_y: i32,
    output_w: i32,
    output_h: i32,
    gap: i32,
    count: usize,
    ratios: &[f32],
) -> (Vec<(i32, i32, i32, i32)>, Vec<DwindleSplit>) {
    if count == 0 {
        return (vec![], vec![]);
    }
    if count == 1 {
        return (
            vec![(
                output_x + gap,
                output_y + gap,
                (output_w - 2 * gap).max(100),
                (output_h - 2 * gap).max(100),
            )],
            vec![],
        );
    }

    let mut rects = Vec::with_capacity(count);
    let mut splits = Vec::with_capacity(count.saturating_sub(1));
    let mut curr_x = output_x;
    let mut curr_y = output_y;
    let mut curr_w = output_w;
    let mut curr_h = output_h;
    // Track nominal (0.5-split) aspect ratio so resizing a split never flips
    // downstream split orientations mid-drag.
    let mut nom_w = output_w;
    let mut nom_h = output_h;

    let half_gap = gap / 2;

    for i in 0..count {
        let ratio = ratios.get(i).copied().unwrap_or(0.5).clamp(0.15, 0.85);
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
        } else if nom_w >= nom_h {
            // Horizontal split: Left gets window i, Right is remaining subcell
            let min_pane = (100 + gap).min(curr_w / 2);
            let split_w = ((curr_w as f32 * ratio).round() as i32)
                .clamp(min_pane, (curr_w - min_pane).max(min_pane));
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

            splits.push(DwindleSplit {
                split_index: i,
                horizontal: true,
                cell_origin: curr_x,
                cell_span: curr_w,
                split_pos: curr_x + split_w,
                cell_x: curr_x,
                cell_y: curr_y,
                cell_w: curr_w,
                cell_h: curr_h,
            });

            curr_x += split_w;
            curr_w -= split_w;
            nom_w -= nom_w / 2;
        } else {
            // Vertical split: Top gets window i, Bottom is remaining subcell
            let min_pane = (100 + gap).min(curr_h / 2);
            let split_h = ((curr_h as f32 * ratio).round() as i32)
                .clamp(min_pane, (curr_h - min_pane).max(min_pane));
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

            splits.push(DwindleSplit {
                split_index: i,
                horizontal: false,
                cell_origin: curr_y,
                cell_span: curr_h,
                split_pos: curr_y + split_h,
                cell_x: curr_x,
                cell_y: curr_y,
                cell_w: curr_w,
                cell_h: curr_h,
            });

            curr_y += split_h;
            curr_h -= split_h;
            nom_h -= nom_h / 2;
        }
    }

    (rects, splits)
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

    #[test]
    fn test_floating_windows_do_not_take_tiling_space() {
        // When there is 1 tiled window and 1 floating window,
        // tiling layout must compute rects for count = 1 (full workspace),
        // not count = 2 (half workspace).
        let tiled_count = 1;
        let rects = compute_dwindle_layout(0, 0, 1920, 1080, 10, tiled_count);
        assert_eq!(rects.len(), 1);
        // The single tiled window takes the full available area
        assert_eq!(rects[0], (10, 10, 1900, 1060));
    }

    #[test]
    fn test_dwindle_custom_split_ratios_and_stability() {
        // 3 windows on 1920x1080 with custom 30% horizontal split 0 and 70% vertical split 1.
        // Note nominal 50% right cell is 960x1080 -> split 1 remains vertical even though
        // actual right cell width (1344) > height (1080).
        let (rects, splits) =
            compute_dwindle_layout_with_splits(0, 0, 1920, 1080, 10, 3, &[0.3, 0.7]);
        assert_eq!(rects.len(), 3);
        assert_eq!(splits.len(), 2);
        assert!(splits[0].horizontal);
        assert!(!splits[1].horizontal);

        // Split 0 at ~0.3 * 1920 = 576
        assert_eq!(splits[0].split_pos, 576);
        assert_eq!(rects[0], (10, 10, 561, 1060));
        // Window 1 (top-right): x = 576 + 5 = 581
        assert_eq!(rects[1].0, 581);
        assert_eq!(rects[1].1, 10);
        // Window 2 (bottom-right): x = 581, y = 756 + 5 = 761
        assert_eq!(rects[2].0, 581);
        assert_eq!(rects[2].1, 761);
    }

    #[test]
    fn test_snap_zones_and_rects() {
        let bounds = Rectangle::new((0, 36).into(), (1920, 1004).into());
        assert_eq!(snap_zone_for_pointer(bounds, 5.0, 500.0), Some(SnapTarget::Left));
        assert_eq!(snap_zone_for_pointer(bounds, 1915.0, 500.0), Some(SnapTarget::Right));
        assert_eq!(snap_zone_for_pointer(bounds, 960.0, 40.0), Some(SnapTarget::Maximize));
        assert_eq!(snap_zone_for_pointer(bounds, 10.0, 40.0), Some(SnapTarget::TopLeft));
        assert_eq!(snap_zone_for_pointer(bounds, 1910.0, 1035.0), Some(SnapTarget::BottomRight));
        assert_eq!(snap_zone_for_pointer(bounds, 500.0, 500.0), None);

        let left_rect = snap_rect_for_zone(bounds, SnapTarget::Left, 10);
        assert_eq!(left_rect.x, 10);
        assert_eq!(left_rect.y, 46);
        assert_eq!(left_rect.h, 984);

        let c0 = cascade_floating_location(bounds, (600, 400).into(), 0);
        let c1 = cascade_floating_location(bounds, (600, 400).into(), 1);
        assert_ne!(c0, c1);
    }

    #[test]
    fn test_clamp_point_and_drag_location() {
        // Usable area below the 36px top bar; the hover dock reserves
        // nothing, so tiled windows reach the screen bottom:
        // y in [36, 1080], x in [0, 1920].
        let bounds = Rectangle::new((0, 36).into(), (1920, 1044).into());
        let win: Size<i32, Logical> = (600, 400).into();

        // Pointer over the top bar / bottom edge clamps onto the usable
        // edge, so edge snapping still triggers from the physical edge.
        assert_eq!(clamp_point_to_bounds(bounds, 960.0, 10.0), (960.0, 36.0));
        assert_eq!(clamp_point_to_bounds(bounds, 960.0, 1079.0), (960.0, 1079.0));
        let (cx, cy) = clamp_point_to_bounds(bounds, 960.0, 0.0);
        assert_eq!(snap_zone_for_pointer(bounds, cx, cy), Some(SnapTarget::Maximize));

        // SSD window: surface must stay TITLEBAR_HEIGHT below the top edge so
        // the titlebar (the drag handle) never slides under the bar.
        assert_eq!(clamp_drag_location(bounds, win, TITLEBAR_HEIGHT, (-50, -100)), (0, 66));
        // CSD window: surface may touch the usable top edge.
        assert_eq!(clamp_drag_location(bounds, win, 0, (-50, -100)), (0, 36));
        // Bottom/right clamp keeps the whole window inside the usable area.
        assert_eq!(clamp_drag_location(bounds, win, 0, (5000, 5000)), (1320, 680));
        // Oversize window: pinned at the minimum corner instead of inverting.
        let big: Size<i32, Logical> = (2000, 1200).into();
        assert_eq!(clamp_drag_location(bounds, big, TITLEBAR_HEIGHT, (100, 100)), (0, 66));
    }
}
