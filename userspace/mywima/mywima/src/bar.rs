//! Built-in Material 3 bar: 36px top bar + calendar/Quick-Settings popups +
//! floating bottom dock, mirroring `quickshell/shell.qml` but rendered
//! in-process by the compositor (no layer-shell surface, no IPC round-trip).
//!
//! Layout is a pure function ([`compute_layout`]) of the output size and a
//! [`BarView`] snapshot, so hit-testing ([`hit_test`]) and rendering share the
//! exact same rectangles. Text uses the 13x28 ASCII bitmap atlas
//! (`RasterText`), so widths are measured in whole character cells and
//! non-ASCII glyphs from the QML (chevrons, etc.) are mapped to ASCII
//! stand-ins by [`sanitize_text`].

use std::collections::HashMap;
use std::path::PathBuf;

use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::texture::{TextureBuffer, TextureRenderElement};
use smithay::backend::renderer::{Color32F, ImportMem, element::solid::{SolidColorBuffer, SolidColorRenderElement}};
use smithay::utils::{Logical, Rectangle, Size, Transform};

use crate::config::{LayoutMode, parse_hex_color32f, parse_hex_rgb_tuple};
use crate::input::{Action, SnapTarget};
use crate::element::{MyRenderElement, RasterText};
use crate::renderer::RoundedBoxShader;
use crate::state::State;

pub const BAR_TOP_HEIGHT: i32 = 36;
pub const BAR_DOCK_HEIGHT: i32 = 54;
pub const BAR_DOCK_MARGIN: i32 = 8;
/// Dock slide-in/out duration.
const DOCK_ANIM_MS: u128 = 160;

const PILL_H: i32 = 26;
const PILL_Y: i32 = (BAR_TOP_HEIGHT - PILL_H) / 2;
const PILL_R: f32 = 14.0;
/// Glyph cell size of the `termfont.bin` atlas (13x28).
const CHAR_W: i32 = 13;
const GLYPH_H: i32 = 28;

// ---------------------------------------------------------------------------
// Persistent bar state (popups, sliders, text cache)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SliderKind {
    Volume,
    Brightness,
}

pub struct BarState {
    pub calendar_open: bool,
    pub quick_settings_open: bool,
    /// `None` = backend unavailable (no wpctl / no backlight); the slider
    /// row is hidden rather than faked.
    pub volume: Option<f32>,
    pub brightness: Option<f32>,
    pub slider_drag: Option<SliderKind>,
    /// Dock hover-reveal: target visibility + slide animation start. The
    /// dock is hidden (slid off the bottom edge) until the pointer enters
    /// its zone; tiled windows therefore extend to the screen bottom.
    pub dock_hover: bool,
    dock_anim_from: f32,
    dock_anim_start: Option<std::time::Instant>,
    cache: HashMap<(String, (u8, u8, u8)), RasterText>,
}

impl Default for BarState {
    fn default() -> Self {
        Self::new()
    }
}

impl BarState {
    pub fn new() -> Self {
        Self {
            calendar_open: false,
            quick_settings_open: false,
            volume: None,
            brightness: None,
            slider_drag: None,
            dock_hover: false,
            dock_anim_from: 0.0,
            dock_anim_start: None,
            cache: HashMap::new(),
        }
    }

    pub fn any_open(&self) -> bool {
        self.calendar_open || self.quick_settings_open
    }

    pub fn close_popups(&mut self) {
        self.calendar_open = false;
        self.quick_settings_open = false;
    }

    pub fn toggle_calendar(&mut self) {
        self.calendar_open = !self.calendar_open;
        if self.calendar_open {
            self.quick_settings_open = false;
        }
    }

    pub fn toggle_quick_settings(&mut self) {
        self.quick_settings_open = !self.quick_settings_open;
        if self.quick_settings_open {
            self.calendar_open = false;
            self.refresh_sliders();
        }
    }

    /// Set the dock's hover target; starts a slide animation from the
    /// current progress when the target changes.
    pub fn set_dock_hover(&mut self, v: bool) {
        if v != self.dock_hover {
            self.dock_anim_from = self.dock_progress();
            self.dock_hover = v;
            self.dock_anim_start = Some(std::time::Instant::now());
        }
    }

    /// Current dock reveal progress: 0 = slid offscreen, 1 = fully shown.
    pub fn dock_progress(&self) -> f32 {
        let target = if self.dock_hover { 1.0 } else { 0.0 };
        match self.dock_anim_start {
            None => target,
            Some(t) => {
                let k = (t.elapsed().as_millis() as f32 / DOCK_ANIM_MS as f32).clamp(0.0, 1.0);
                if k >= 1.0 {
                    target
                } else {
                    let eased = 1.0 - (1.0 - k).powi(3);
                    self.dock_anim_from + (target - self.dock_anim_from) * eased
                }
            }
        }
    }

    pub fn dock_animating(&self) -> bool {
        self.dock_anim_start
            .map(|t| t.elapsed().as_millis() < DOCK_ANIM_MS)
            .unwrap_or(false)
    }

    /// Re-read volume/brightness from the system. Called when Quick Settings
    /// opens so the sliders never show stale values.
    pub fn refresh_sliders(&mut self) {
        self.volume = read_volume();
        self.brightness = read_brightness();
    }

    /// Update a slider's local value during a drag (no system call yet) or
    /// apply it immediately when `apply` is set.
    pub fn set_slider_value(&mut self, kind: SliderKind, v: f32) {
        match kind {
            SliderKind::Volume => self.volume = Some(v.clamp(0.0, 1.0)),
            SliderKind::Brightness => self.brightness = Some(v.clamp(0.05, 1.0)),
        }
    }

    /// Apply the dragged slider's value to the system (button release).
    pub fn finish_slider_drag(&mut self) {
        match self.slider_drag.take() {
            Some(SliderKind::Volume) => {
                if let Some(v) = self.volume {
                    set_volume_cmd(v);
                }
            }
            Some(SliderKind::Brightness) => {
                if let Some(v) = self.brightness {
                    write_brightness(v);
                }
            }
            None => {}
        }
    }

}

// ---------------------------------------------------------------------------
// System volume / brightness backends (best-effort subprocess + sysfs)
// ---------------------------------------------------------------------------

pub fn parse_wpctl_volume(out: &str) -> Option<f32> {
    // `wpctl get-volume @DEFAULT_AUDIO_SINK@` -> "Volume: 0.65 [MUTED]"
    let after = out.split("Volume:").nth(1)?;
    let tok = after.split_whitespace().next()?;
    tok.parse::<f32>().ok().map(|v| v.clamp(0.0, 1.0))
}

fn read_volume() -> Option<f32> {
    let out = std::process::Command::new("wpctl")
        .args(["get-volume", "@DEFAULT_AUDIO_SINK@"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_wpctl_volume(&String::from_utf8_lossy(&out.stdout))
}

fn set_volume_cmd(v: f32) {
    let mut cmd = std::process::Command::new("wpctl");
    cmd.args(["set-volume", "@DEFAULT_AUDIO_SINK@", &format!("{v:.2}")]);
    let _ = crate::state::State::spawn_reaped(&mut cmd);
}

fn backlight_device() -> Option<(PathBuf, PathBuf)> {
    for entry in std::fs::read_dir("/sys/class/backlight").ok()? {
        let Ok(entry) = entry else { continue };
        let bright = entry.path().join("brightness");
        let max = entry.path().join("max_brightness");
        if bright.exists() && max.exists() {
            return Some((bright, max));
        }
    }
    None
}

pub fn brightness_percent(current: i64, max: i64) -> f32 {
    if max <= 0 {
        return 0.0;
    }
    (current as f32 / max as f32).clamp(0.0, 1.0)
}

pub fn brightness_value(pct: f32, max: i64) -> i64 {
    ((pct.clamp(0.0, 1.0)) * max as f32).round() as i64
}

fn read_brightness() -> Option<f32> {
    let (bright, max) = backlight_device()?;
    let cur: i64 = std::fs::read_to_string(&bright).ok()?.trim().parse().ok()?;
    let maxv: i64 = std::fs::read_to_string(&max).ok()?.trim().parse().ok()?;
    if maxv <= 0 {
        return None;
    }
    Some(brightness_percent(cur, maxv))
}

fn write_brightness(pct: f32) {
    let Some((bright, max)) = backlight_device() else {
        return;
    };
    let Ok(max_str) = std::fs::read_to_string(&max) else {
        return;
    };
    let Ok(maxv) = max_str.trim().parse::<i64>() else {
        return;
    };
    let value = brightness_value(pct, maxv);
    if std::fs::write(&bright, format!("{value}\n")).is_err() {
        let p = (pct.clamp(0.0, 1.0) * 100.0).round() as i64;
        let mut cmd = std::process::Command::new("brightnessctl");
        cmd.args(["set", &format!("{p}%")]);
        let _ = crate::state::State::spawn_reaped(&mut cmd);
    }
}

// ---------------------------------------------------------------------------
// Local time (no chrono dependency; libc localtime_r)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct LocalTime {
    pub hour12: u32,
    pub minute: u32,
    pub second: u32,
    pub am_pm: &'static str,
    pub weekday_long: &'static str,
    pub weekday_short: &'static str,
    pub month_long: &'static str,
    pub month_short: &'static str,
    pub day: u32,
    pub year: i32,
}

const WEEKDAY_LONG: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const WEEKDAY_SHORT: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTH_LONG: [&str; 12] = [
    "January", "February", "March", "April", "May", "June", "July", "August", "September", "October",
    "November", "December",
];
const MONTH_SHORT: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

pub fn local_now() -> LocalTime {
    let (hour, minute, second, wday, mon, mday, year) = unsafe {
        let mut t: libc::time_t = 0;
        libc::time(&mut t);
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        (
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec,
            tm.tm_wday,
            tm.tm_mon,
            tm.tm_mday,
            tm.tm_year + 1900,
        )
    };
    let hour12 = match hour % 12 {
        0 => 12,
        h => h as u32,
    };
    LocalTime {
        hour12,
        minute: minute as u32,
        second: second as u32,
        am_pm: if hour < 12 { "AM" } else { "PM" },
        weekday_long: WEEKDAY_LONG[(wday as usize) % 7],
        weekday_short: WEEKDAY_SHORT[(wday as usize) % 7],
        month_long: MONTH_LONG[(mon as usize) % 12],
        month_short: MONTH_SHORT[(mon as usize) % 12],
        day: mday as u32,
        year,
    }
}

pub fn clock_pill_text(t: &LocalTime) -> String {
    format!("{:02}:{:02} {} - {}, {} {}", t.hour12, t.minute, t.am_pm, t.weekday_short, t.month_short, t.day)
}

// ---------------------------------------------------------------------------
// Text helpers (atlas cell width + alignment must match RasterText)
// ---------------------------------------------------------------------------

pub fn sanitize_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\u{00B7}' | '\u{2022}' | '\u{2014}' | '\u{2013}' => out.push('-'),
            '\u{25B2}' => out.push('^'),
            '\u{25BC}' => out.push('v'),
            '\u{2715}' | '\u{00D7}' => out.push('x'),
            '\u{229E}' => out.push('+'),
            '\u{2750}' => out.push_str("[]"),
            '\u{2026}' => out.push('.'),
            '\u{201C}' | '\u{201D}' => out.push('"'),
            '\u{2018}' | '\u{2019}' => out.push('\''),
            '\u{2192}' => out.push('>'),
            '\u{2190}' => out.push('<'),
            c if (32..127).contains(&(c as u32)) => out.push(c),
            _ => out.push(' '),
        }
    }
    out
}

pub fn truncate_chars(s: &str, max: usize) -> String {
    let clean = sanitize_text(s);
    if clean.chars().count() <= max {
        return clean;
    }
    if max == 0 {
        return String::new();
    }
    if max == 1 {
        return ".".to_string();
    }
    let mut out: String = clean.chars().take(max - 1).collect();
    out.push('.');
    out
}

/// Pixel width of `s` as rendered (character cells, aligned to 16px like
/// `RasterText`).
pub fn text_pixel_width(s: &str) -> i32 {
    let n = sanitize_text(s).chars().count() as i32 * CHAR_W;
    if n == 0 {
        0
    } else {
        (n + 15) & !15
    }
}

pub fn slider_fraction(track: Rect, x: f64) -> f32 {
    if track.w <= 0 {
        return 0.0;
    }
    (((x - track.x as f64) / track.w as f64).clamp(0.0, 1.0)) as f32
}

// ---------------------------------------------------------------------------
// View snapshot + pure layout
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct BarWindowItem {
    pub id: u64,
    pub label: String,
    pub focused: bool,
    pub minimized: bool,
    /// Themed icon name resolved from the app_id, if one exists.
    pub icon_name: Option<String>,
}

/// Icon-theme lookup candidates for an app_id, in order: the full reversed
/// DNS id (`org.mozilla.firefox`), then its last segment lowercased
/// (`firefox`), which is how most icon files are actually named.
pub fn icon_candidates(app_id: &str) -> Vec<String> {
    let mut out = Vec::new();
    let app = app_id.trim();
    if app.is_empty() {
        return out;
    }
    out.push(app.to_string());
    if let Some(last) = app.rsplit('.').next() {
        let l = last.to_lowercase();
        if !l.is_empty() && l != app {
            out.push(l);
        }
    }
    out
}

fn resolve_icon_name(app_id: &str) -> Option<String> {
    icon_candidates(app_id)
        .into_iter()
        .find(|c| crate::icons::get_icon(c, 24).is_some())
}

#[derive(Clone, Debug)]
pub struct BarView {
    pub active_workspace: usize,
    pub workspace_counts: Vec<usize>,
    pub active_title: Option<String>,
    pub active_window_floating: Option<bool>,
    pub has_active_window: bool,
    pub layout_mode: LayoutMode,
    pub windows: Vec<BarWindowItem>,
    pub clock_text: String,
    pub clock_text_short: String,
    pub cal_weekday: String,
    pub cal_date: String,
    pub cal_time: String,
}

impl BarView {
    pub fn from_state(state: &State) -> Self {
        let snaps = state.workspaces.workspace_snapshots();
        let workspace_counts = snaps.iter().map(|s| s.window_count).collect();
        let active_workspace = state.workspaces.active();
        let layout_mode = state.workspaces.active_layout_mode();

        let window_snaps = state.workspaces.window_snapshots(&state.space);
        let windows = window_snaps
            .iter()
            .map(|w| {
                let label = if !w.app_id.is_empty() {
                    w.app_id.clone()
                } else if !w.title.is_empty() {
                    w.title.clone()
                } else {
                    "App".to_string()
                };
                let icon_name = resolve_icon_name(&w.app_id);
                BarWindowItem {
                    id: w.id,
                    label,
                    focused: w.focused,
                    minimized: w.minimized,
                    icon_name,
                }
            })
            .collect();

        let active_win = window_snaps.iter().find(|w| w.focused);
        let active_title = active_win.map(|w| {
            let t = if !w.title.is_empty() { w.title.clone() } else { w.app_id.clone() };
            truncate_chars(&t, 18)
        });
        let active_window_floating = active_win.map(|w| w.floating);
        let has_active_window = active_win.is_some();

        let now = local_now();
        let clock_text = clock_pill_text(&now);
        let clock_text_short: String = clock_text.chars().take(8).collect();
        Self {
            active_workspace,
            workspace_counts,
            active_title,
            active_window_floating,
            has_active_window,
            layout_mode,
            windows,
            clock_text,
            clock_text_short,
            cal_weekday: now.weekday_long.to_string(),
            cal_date: format!("{} {}, {}", now.month_long, now.day, now.year),
            cal_time: format!("{:02}:{:02}:{:02} {}", now.hour12, now.minute, now.second, now.am_pm),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }
    pub fn right(&self) -> i32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> i32 {
        self.y + self.h
    }
    pub fn center_x(&self) -> i32 {
        self.x + self.w / 2
    }
    pub fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x as f64 && px < self.right() as f64 && py >= self.y as f64 && py < self.bottom() as f64
    }
}

#[derive(Clone, Debug)]
pub struct QsPopupLayout {
    pub outer: Rect,
    pub close_btn: Rect,
    pub tile_mode: Rect,
    pub tile_float: Rect,
    pub tile_snap: Rect,
    pub tile_reload: Rect,
    pub slider_volume: Option<Rect>,
    pub slider_brightness: Option<Rect>,
}

#[derive(Clone, Debug)]
pub struct BarLayout {
    pub top_bar: Rect,
    pub ws_pill: Rect,
    pub ws_chips: Vec<(usize, Rect)>,
    pub title_capsule: Option<Rect>,
    pub clock_pill: Rect,
    pub clock_label: String,
    pub mode_chip: Rect,
    pub qs_pill: Rect,
    pub calendar_popup: Option<Rect>,
    pub qs_popup: Option<QsPopupLayout>,
    pub dock: Rect,
    pub dock_launcher: Rect,
    pub dock_separator: Option<Rect>,
    pub dock_windows: Vec<(u64, Rect)>,
    pub dock_mode_btn: Rect,
}

pub fn compute_layout(
    out_w: i32,
    out_h: i32,
    view: &BarView,
    calendar_open: bool,
    qs_open: bool,
    show_volume: bool,
    show_brightness: bool,
    dock_progress: f32,
) -> BarLayout {
    let top_bar = Rect::new(0, 0, out_w, BAR_TOP_HEIGHT);

    // Left: workspace pill container (4 chips) + active-title capsule.
    let mut chip_rects = Vec::with_capacity(4);
    let mut cx = 10 + 6;
    for i in 0..4 {
        let is_active = i == view.active_workspace;
        let cw = if is_active { 28 } else { 20 };
        chip_rects.push((i, Rect::new(cx, PILL_Y + 4, cw, 18)));
        cx += cw + 4;
    }
    let ws_pill_w = cx - 10 - 4 + 6; // left pad 6, right pad 6 (trailing gap counted once)
    let ws_pill = Rect::new(10, PILL_Y, ws_pill_w, PILL_H);

    // Right: mode chip + Quick Settings pill (computed first: the centered
    // clock must not run into them on narrow outputs).
    let qs_label = if qs_open { "Quick Settings ^" } else { "Quick Settings v" };
    let qs_w = text_pixel_width(qs_label) + 18;
    let qs_pill = Rect::new((out_w - 10 - qs_w).max(0), PILL_Y, qs_w, PILL_H);
    let mode_label = match view.layout_mode {
        LayoutMode::Tiling => "Tiling",
        LayoutMode::Floating => "Floating",
    };
    let mode_w = text_pixel_width(mode_label) + 18;
    let mode_chip = Rect::new((qs_pill.x - 6 - mode_w).max(0), PILL_Y, mode_w, PILL_H);

    // Center clock pill. If the full "hh:mm AP - ddd, MMM d" label would
    // collide with the right group, fall back to the time-only label (the
    // calendar popup still shows the full date).
    let full_clock_w = text_pixel_width(&view.clock_text) + 22;
    let (clock_label, clock_w) = {
        let full_right = (out_w - full_clock_w) / 2 + full_clock_w;
        if full_right > mode_chip.x - 6 {
            let short_w = text_pixel_width(&view.clock_text_short) + 22;
            (view.clock_text_short.clone(), short_w)
        } else {
            (view.clock_text.clone(), full_clock_w)
        }
    };
    let clock_pill = Rect::new(((out_w - clock_w) / 2).max(0), PILL_Y, clock_w, PILL_H);

    // Title capsule only if it fits between the ws pill and the clock pill.
    let title_capsule = view.active_title.as_ref().and_then(|title| {
        if title.is_empty() {
            return None;
        }
        let w = (text_pixel_width(title) + 20).min(260);
        let x = ws_pill.right() + 6;
        if x + w <= clock_pill.x - 6 {
            Some(Rect::new(x, PILL_Y, w, PILL_H))
        } else {
            None
        }
    });

    // Calendar popup under the clock pill.
    let calendar_popup = if calendar_open {
        let w = 280;
        let h = 150;
        let x = (clock_pill.center_x() - w / 2).clamp(0, (out_w - w).max(0));
        Some(Rect::new(x, BAR_TOP_HEIGHT + 6, w, h))
    } else {
        None
    };

    // Quick Settings popup under the QS pill; height follows visible sliders.
    let qs_popup = if qs_open {
        // Wider than the QML's 332px: the 13px bitmap font needs the room.
        let w = 440;
        let pad = 16;
        let grid_x = pad;
        let grid_w = w - 2 * pad;
        let tile_w = (grid_w - 10) / 2;
        let grid_y = pad + 24 + 12;
        let tile_mode = Rect::new(grid_x, grid_y, tile_w, 58);
        let tile_float = Rect::new(grid_x + tile_w + 10, grid_y, tile_w, 58);
        let tile_snap = Rect::new(grid_x, grid_y + 58 + 10, tile_w, 52);
        let tile_reload = Rect::new(grid_x + tile_w + 10, grid_y + 58 + 10, tile_w, 52);
        let mut sy = grid_y + 58 + 10 + 52 + 12;
        let mut slider_volume = None;
        if show_volume {
            slider_volume = Some(Rect::new(grid_x, sy + 32, grid_w, 22));
            sy += 66;
        }
        let mut slider_brightness = None;
        if show_brightness {
            slider_brightness = Some(Rect::new(grid_x, sy + 32, grid_w, 22));
            sy += 66;
        }
        let h = sy + pad;
        let x = (qs_pill.right() - w).clamp(0, (out_w - w).max(0));
        let outer = Rect::new(x, BAR_TOP_HEIGHT + 6, w, h);
        let shift = |r: &Rect| Rect::new(r.x + x, r.y + outer.y, r.w, r.h);
        Some(QsPopupLayout {
            outer,
            close_btn: shift(&Rect::new(w - pad - 24, pad, 24, 24)),
            tile_mode: shift(&tile_mode),
            tile_float: shift(&tile_float),
            tile_snap: shift(&tile_snap),
            tile_reload: shift(&tile_reload),
            slider_volume: slider_volume.map(|r| shift(&r)),
            slider_brightness: slider_brightness.map(|r| shift(&r)),
        })
    } else {
        None
    };

    // Bottom dock: launcher, optional separator, window buttons, mode button.
    let avail_w = (out_w - 16).max(60);
    let has_windows = !view.windows.is_empty();
    // Window button width: icon-only (fixed 50px: 30px icon + padding) when
    // the window has a themed icon, otherwise text + padding (shrunk by the
    // loop below when the dock overflows).
    let win_button_width = |label: &str, has_icon: bool, max_w: i32| -> i32 {
        if has_icon {
            50
        } else {
            (text_pixel_width(label) + 20).clamp(46, max_w.max(46))
        }
    };
    let floor_w = 46;
    let mut max_win_w = 140;
    let dock = loop {
        let mut items_w: i32 = 40 + 36; // launcher + mode button
        if has_windows {
            items_w += 1; // separator
            for win in &view.windows {
                items_w += win_button_width(&win.label, win.icon_name.is_some(), max_win_w);
            }
        }
        // QML Row spacing is 8 between every item.
        let n_items = 2 + view.windows.len() as i32 + if has_windows { 1 } else { 0 };
        let total = 24 + items_w + 8 * (n_items - 1).max(0);
        if total <= avail_w || max_win_w <= floor_w {
            let final_w = if total > avail_w { avail_w.max(60) } else { total };
            break (final_w, max_win_w);
        }
        max_win_w -= 8;
    };
    let (dock_w, max_win_w) = dock;
    let dock_x = ((out_w - dock_w) / 2).max(0);
    let dock_y_final = out_h - BAR_DOCK_MARGIN - BAR_DOCK_HEIGHT;
    // Hover-reveal slide: progress 0 parks the dock just below the bottom
    // edge (fully offscreen), progress 1 is its resting place.
    let dock_y = dock_y_final
        + ((1.0 - dock_progress) * (BAR_DOCK_HEIGHT + BAR_DOCK_MARGIN) as f32).round() as i32;
    let dock_rect = Rect::new(dock_x, dock_y, dock_w, BAR_DOCK_HEIGHT);
    let item_y = dock_y + (BAR_DOCK_HEIGHT - 38) / 2;

    let mut ix = dock_x + 12;
    let dock_launcher = Rect::new(ix, item_y, 40, 38);
    ix += 40 + 8;
    let dock_separator = if has_windows {
        let r = Rect::new(ix, item_y + 6, 1, 26);
        ix += 1 + 8;
        Some(r)
    } else {
        None
    };
    let mut dock_windows = Vec::new();
    for (idx, win) in view.windows.iter().enumerate() {
        let w = win_button_width(&win.label, win.icon_name.is_some(), max_win_w);
        dock_windows.push((win.id, Rect::new(ix, item_y, w, 38)));
        ix += w;
        if idx + 1 < view.windows.len() {
            ix += 8;
        }
    }
    if has_windows {
        ix += 8;
    }
    let dock_mode_btn = Rect::new(ix, item_y, 36, 38);

    BarLayout {
        top_bar,
        ws_pill,
        ws_chips: chip_rects,
        title_capsule,
        clock_pill,
        clock_label,
        mode_chip,
        qs_pill,
        calendar_popup,
        qs_popup,
        dock: dock_rect,
        dock_launcher,
        dock_separator,
        dock_windows,
        dock_mode_btn,
    }
}

// ---------------------------------------------------------------------------
// Hit testing + actions
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarHit {
    Workspace(usize),
    ToggleMode,
    ToggleCalendar,
    ToggleQuickSettings,
    DockTerminal,
    DockWindow(u64),
    DockMode,
    QsClose,
    QsTileMode,
    QsTileFloat,
    QsTileSnap,
    QsTileReload,
    SliderVolume,
    SliderBrightness,
    PopupBackground,
    BarBackground,
}

pub fn hit_test(layout: &BarLayout, px: f64, py: f64) -> Option<BarHit> {
    if let Some(qs) = &layout.qs_popup {
        if qs.close_btn.contains(px, py) {
            return Some(BarHit::QsClose);
        }
        if qs.tile_mode.contains(px, py) {
            return Some(BarHit::QsTileMode);
        }
        if qs.tile_float.contains(px, py) {
            return Some(BarHit::QsTileFloat);
        }
        if qs.tile_snap.contains(px, py) {
            return Some(BarHit::QsTileSnap);
        }
        if qs.tile_reload.contains(px, py) {
            return Some(BarHit::QsTileReload);
        }
        if let Some(r) = qs.slider_volume {
            if r.contains(px, py) {
                return Some(BarHit::SliderVolume);
            }
        }
        if let Some(r) = qs.slider_brightness {
            if r.contains(px, py) {
                return Some(BarHit::SliderBrightness);
            }
        }
        if qs.outer.contains(px, py) {
            return Some(BarHit::PopupBackground);
        }
    }
    if let Some(cal) = layout.calendar_popup {
        if cal.contains(px, py) {
            return Some(BarHit::PopupBackground);
        }
    }
    for (idx, rect) in &layout.ws_chips {
        if rect.contains(px, py) {
            return Some(BarHit::Workspace(*idx));
        }
    }
    if layout.clock_pill.contains(px, py) {
        return Some(BarHit::ToggleCalendar);
    }
    if layout.mode_chip.contains(px, py) {
        return Some(BarHit::ToggleMode);
    }
    if layout.qs_pill.contains(px, py) {
        return Some(BarHit::ToggleQuickSettings);
    }
    if layout.dock_launcher.contains(px, py) {
        return Some(BarHit::DockTerminal);
    }
    for (id, rect) in &layout.dock_windows {
        if rect.contains(px, py) {
            return Some(BarHit::DockWindow(*id));
        }
    }
    if layout.dock_mode_btn.contains(px, py) {
        return Some(BarHit::DockMode);
    }
    if layout.top_bar.contains(px, py) || layout.dock.contains(px, py) {
        return Some(BarHit::BarBackground);
    }
    None
}

fn focus_dock_window(state: &mut State, id: u64) {
    let minimized = state
        .workspaces
        .window_snapshots(&state.space)
        .iter()
        .any(|w| w.id == id && w.minimized);
    if minimized {
        if let Some(w) = state.workspaces.unminimize_window_by_id(id, &mut state.space) {
            state.activate_window(&w);
            state.emit_ipc_event(
                "window",
                "window.minimized",
                serde_json::json!({ "id": id, "minimized": false }),
            );
        }
        return;
    }
    let Some(win) = state.workspaces.find_window_by_id(id) else {
        return;
    };
    let prev_ws = state.workspaces.active();
    if state.workspaces.focus_window(&win, &mut state.space) {
        state.activate_window(&win);
        if state.workspaces.active() != prev_ws {
            let cur = state.workspaces.active();
            let mode = state.workspaces.active_layout_mode();
            state.emit_ipc_event(
                "workspace",
                "workspace.changed",
                serde_json::json!({ "workspace": cur, "mode": mode }),
            );
        }
    }
}

fn apply_hit(state: &mut State, layout: &BarLayout, hit: BarHit, px: f64) {
    // Popup-internal hits act without dismissing; everything else dismisses
    // first (emulating the QML popup grab), then performs its own action.
    match hit {
        BarHit::PopupBackground => return,
        BarHit::QsClose => {
            state.bar.quick_settings_open = false;
            return;
        }
        BarHit::QsTileMode | BarHit::QsTileFloat | BarHit::QsTileSnap | BarHit::QsTileReload => {}
        BarHit::SliderVolume => {
            if let Some(qs) = &layout.qs_popup {
                if let Some(track) = qs.slider_volume {
                    let v = slider_fraction(track, px);
                    state.bar.slider_drag = Some(SliderKind::Volume);
                    state.bar.set_slider_value(SliderKind::Volume, v);
                }
            }
            return;
        }
        BarHit::SliderBrightness => {
            if let Some(qs) = &layout.qs_popup {
                if let Some(track) = qs.slider_brightness {
                    let v = slider_fraction(track, px).max(0.05);
                    state.bar.slider_drag = Some(SliderKind::Brightness);
                    state.bar.set_slider_value(SliderKind::Brightness, v);
                }
            }
            return;
        }
        BarHit::ToggleCalendar => {
            state.bar.toggle_calendar();
            return;
        }
        BarHit::ToggleQuickSettings => {
            state.bar.toggle_quick_settings();
            return;
        }
        _ => state.bar.close_popups(),
    }

    match hit {
        BarHit::Workspace(i) => state.switch_workspace(i),
        BarHit::ToggleMode | BarHit::DockMode | BarHit::QsTileMode => {
            state.dispatch_action(Action::ToggleLayoutMode)
        }
        BarHit::DockTerminal => {
            let term = state.config.terminal.clone();
            state.spawn_command(&term);
        }
        BarHit::DockWindow(id) => focus_dock_window(state, id),
        BarHit::QsTileFloat => state.dispatch_action(Action::ToggleFloat),
        BarHit::QsTileSnap => state.dispatch_action(Action::SnapWindow(SnapTarget::Maximize)),
        BarHit::QsTileReload => state.reload_config(),
        _ => {}
    }
}

fn layout_for_state(state: &State, output: Size<i32, Logical>, dock_progress: f32) -> BarLayout {
    let view = BarView::from_state(state);
    compute_layout(
        output.w,
        output.h,
        &view,
        state.bar.calendar_open,
        state.bar.quick_settings_open,
        state.bar.volume.is_some(),
        state.bar.brightness.is_some(),
        dock_progress,
    )
}

/// Recompute dock hover from the current pointer location: visible while the
/// pointer is inside the dock's resting rect inflated by 8px (which also
/// covers the margin strip below it, so sliding up into the dock keeps it
/// open). Called on pointer motion, on bar presses, and each render.
pub fn update_dock_hover(state: &mut State, output: Size<i32, Logical>) {
    if !state.config.builtin_bar {
        return;
    }
    let layout = layout_for_state(state, output, 1.0);
    let dock = layout.dock;
    let zone = Rect::new(
        (dock.x - 8).max(0),
        (dock.y - 8).max(0),
        dock.w + 16,
        dock.h + 16,
    );
    let vis = zone.contains(state.pointer_location.x, state.pointer_location.y);
    state.bar.set_dock_hover(vis);
}

/// Handle a pointer press against the bar. Returns `true` when the press was
/// consumed (the backend must not forward it to windows/layers). A press
/// outside the bar closes any popup but is *not* consumed.
pub fn pointer_press(state: &mut State, output: Size<i32, Logical>) -> bool {
    if !state.config.builtin_bar {
        return false;
    }
    let px = state.pointer_location.x;
    let py = state.pointer_location.y;
    update_dock_hover(state, output);
    let progress = state.bar.dock_progress();
    let layout = layout_for_state(state, output, progress);
    match hit_test(&layout, px, py) {
        None => {
            if state.bar.any_open() {
                state.bar.close_popups();
                state.render_requested = true;
            }
            false
        }
        Some(hit) => {
            apply_hit(state, &layout, hit, px);
            state.render_requested = true;
            true
        }
    }
}

/// Pointer motion while a QS slider is being dragged. Returns `true` when
/// consumed (backend should skip client/grab handling for this motion).
pub fn pointer_motion(state: &mut State, output: Size<i32, Logical>) -> bool {
    let Some(kind) = state.bar.slider_drag else {
        return false;
    };
    if !state.config.builtin_bar {
        state.bar.slider_drag = None;
        return false;
    }
    let px = state.pointer_location.x;
    let layout = layout_for_state(state, output, state.bar.dock_progress());
    if let Some(qs) = &layout.qs_popup {
        let (track, min) = match kind {
            SliderKind::Volume => (qs.slider_volume, 0.0),
            SliderKind::Brightness => (qs.slider_brightness, 0.05),
        };
        if let Some(track) = track {
            let v = slider_fraction(track, px).max(min);
            state.bar.set_slider_value(kind, v);
        }
    }
    state.render_requested = true;
    true
}

/// Pointer button release: apply a dragged slider's value to the system.
pub fn pointer_release(state: &mut State) {
    if state.bar.slider_drag.is_some() {
        state.bar.finish_slider_drag();
        state.render_requested = true;
    }
}

pub fn logical_output_size(state: &State, fallback: Size<i32, Logical>) -> Size<i32, Logical> {
    use smithay::utils::Scale;
    if let Some(output) = state.space.outputs().next() {
        if let Some(mode) = output.current_mode() {
            let scale = Scale::from(output.current_scale().fractional_scale());
            return mode.size.to_f64().to_logical(scale).to_i32_round();
        }
    }
    fallback
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

struct ThemeColors {
    surface: Color32F,
    surface_container: Color32F,
    surface_container_high: Color32F,
    surface_container_highest: Color32F,
    primary: Color32F,
    primary_rgb: (u8, u8, u8),
    primary_container: Color32F,
    on_primary: (u8, u8, u8),
    on_primary_container: (u8, u8, u8),
    on_surface: (u8, u8, u8),
    on_surface_variant: (u8, u8, u8),
    outline_variant: Color32F,
}

fn theme_colors(state: &State) -> ThemeColors {
    let t = &state.config.theme;
    ThemeColors {
        surface: parse_hex_color32f(&t.surface, 1.0),
        surface_container: parse_hex_color32f(&t.surface_container, 1.0),
        surface_container_high: parse_hex_color32f(&t.surface_container_high, 1.0),
        surface_container_highest: parse_hex_color32f(&t.surface_container_highest, 1.0),
        primary: parse_hex_color32f(&t.primary, 1.0),
        primary_rgb: parse_hex_rgb_tuple(&t.primary),
        primary_container: parse_hex_color32f(&t.primary_container, 1.0),
        on_primary: parse_hex_rgb_tuple(&t.on_primary),
        on_primary_container: parse_hex_rgb_tuple(&t.on_primary_container),
        on_surface: parse_hex_rgb_tuple(&t.on_surface),
        on_surface_variant: parse_hex_rgb_tuple(&t.on_surface_variant),
        outline_variant: parse_hex_color32f(&t.outline_variant, 1.0),
    }
}

fn rounded(
    renderer: &GlesRenderer,
    rect: Rect,
    color: Color32F,
    radius: f32,
) -> MyRenderElement {
    let geo = Rectangle::new((rect.x, rect.y).into(), (rect.w.max(1), rect.h.max(1)).into());
    MyRenderElement::from(RoundedBoxShader::element(renderer, geo, color, radius, 1.0))
}

/// Filled pill with a 1px outline. Smithay takes elements front-to-back
/// (first pushed = on top), so the inset fill is pushed first and the larger
/// border rect behind it — the border peeks out as a 1px ring around the
/// fill. Callers push text before calling this, keeping text frontmost.
fn pill(
    elems: &mut Vec<MyRenderElement>,
    renderer: &GlesRenderer,
    rect: Rect,
    fill: Color32F,
    border: Option<Color32F>,
    radius: f32,
) {
    match border {
        Some(border_color) if rect.w > 4 && rect.h > 4 => {
            let inner = Rect::new(rect.x + 1, rect.y + 1, rect.w - 2, rect.h - 2);
            elems.push(rounded(renderer, inner, fill, (radius - 1.0).max(0.0)));
            elems.push(rounded(renderer, rect, border_color, radius));
        }
        _ => elems.push(rounded(renderer, rect, fill, radius)),
    }
}

fn push_text(
    elems: &mut Vec<MyRenderElement>,
    renderer: &mut GlesRenderer,
    cache: &mut HashMap<(String, (u8, u8, u8)), RasterText>,
    text: &str,
    fg: (u8, u8, u8),
    x: i32,
    y: i32,
) {
    // Route through BarState's cache logic by borrowing a scratch key map is
    // awkward here; rasterize via the shared helper on the cache directly.
    let clean = sanitize_text(text);
    if clean.trim().is_empty() {
        return;
    }
    let key = (clean.clone(), fg);
    let raster = match cache.get(&key) {
        Some(r) => r.clone(),
        None => {
            let Some(r) = RasterText::rasterize(&clean, fg, (0, 0, 0, 0)) else {
                return;
            };
            if cache.len() > 256 {
                cache.clear();
            }
            cache.insert(key, r.clone());
            r
        }
    };
    if let Some(buf) = raster.upload(renderer) {
        elems.push(MyRenderElement::from(TextureRenderElement::from_texture_buffer(
            (x as f64, y as f64),
            &buf,
            None,
            None,
            Some(raster.size),
            Kind::Unspecified,
        )));
    }
}

fn centered_in(
    elems: &mut Vec<MyRenderElement>,
    renderer: &mut GlesRenderer,
    cache: &mut HashMap<(String, (u8, u8, u8)), RasterText>,
    text: &str,
    fg: (u8, u8, u8),
    rect: Rect,
) {
    let w = text_pixel_width(text);
    let x = rect.x + (rect.w - w) / 2;
    let y = rect.y + (rect.h - GLYPH_H) / 2;
    push_text(elems, renderer, cache, text, fg, x, y);
}

/// Draw a themed icon scaled to 30px, centered at `(center_x, center_y)`.
/// The src rect must be the full texture explicitly: with `src: None`
/// smithay samples only a destination-sized corner of the texture, which
/// for large sources (e.g. kitty's 256px PNG) is transparent.
fn push_icon(
    elems: &mut Vec<MyRenderElement>,
    renderer: &mut GlesRenderer,
    name: &str,
    center_x: i32,
    center_y: i32,
) {
    let Some(icon) = crate::icons::get_icon(name, 32) else {
        return;
    };
    let (w, h) = (icon.width as i32, icon.height as i32);
    if w <= 0 || h <= 0 {
        return;
    }
    let Ok(texture) = renderer.import_memory(icon.rgba.as_slice(), Fourcc::Abgr8888, (w, h).into(), false) else {
        return;
    };
    let buf = TextureBuffer::from_texture(renderer, texture, 1, Transform::Normal, None);
    let size = 30;
    let src = Rectangle::new((0.0, 0.0).into(), (w as f64, h as f64).into());
    elems.push(MyRenderElement::from(TextureRenderElement::from_texture_buffer(
        ((center_x - size / 2) as f64, (center_y - size / 2) as f64),
        &buf,
        None,
        Some(src),
        Some(Size::from((size, size))),
        Kind::Unspecified,
    )));
}

thread_local! {
    // Identity-stable solid buffers, keyed by (rect, color). A fresh
    // `SolidColorBuffer` gets a fresh element `Id`, which smithay's damage
    // tracker can only treat as a brand-new element: the whole rectangle is
    // damaged and redrawn every frame. Re-using the buffer keeps the `Id`
    // (and its commit counter) stable, so an unchanged rect reports no damage.
    static SOLID_BUFFERS: std::cell::RefCell<HashMap<(i32, i32, i32, i32, [u32; 4]), SolidColorBuffer>> =
        std::cell::RefCell::new(HashMap::new());
}

fn solid(rect: Rect, color: Color32F) -> MyRenderElement {
    let w = rect.w.max(1);
    let h = rect.h.max(1);
    let buf = if crate::renderer::damage_limit_enabled() {
        let key = (rect.x, rect.y, w, h, color.components().map(f32::to_bits));
        SOLID_BUFFERS.with(|buffers| {
            let mut buffers = buffers.borrow_mut();
            if buffers.len() > 256 {
                buffers.clear();
            }
            buffers
                .entry(key)
                .or_insert_with(|| SolidColorBuffer::new((w, h), color))
                .clone()
        })
    } else {
        SolidColorBuffer::new((w, h), color)
    };
    MyRenderElement::from(SolidColorRenderElement::from_buffer(
        &buf,
        (rect.x, rect.y),
        (1.0, 1.0),
        1.0,
        Kind::Unspecified,
    ))
}

fn tile_texts(
    elems: &mut Vec<MyRenderElement>,
    renderer: &mut GlesRenderer,
    cache: &mut HashMap<(String, (u8, u8, u8)), RasterText>,
    rect: Rect,
    title: &str,
    subtitle: &str,
    fg_title: (u8, u8, u8),
    fg_sub: (u8, u8, u8),
) {
    let max_chars = ((rect.w - 28) / CHAR_W).max(1) as usize;
    let y = rect.y + (rect.h - 2 * GLYPH_H) / 2;
    push_text(elems, renderer, cache, &truncate_chars(title, max_chars), fg_title, rect.x + 14, y);
    push_text(elems, renderer, cache, &truncate_chars(subtitle, max_chars), fg_sub, rect.x + 14, y + GLYPH_H);
}

fn render_popups(
    elems: &mut Vec<MyRenderElement>,
    renderer: &mut GlesRenderer,
    state: &mut State,
    view: &BarView,
    layout: &BarLayout,
    colors: &ThemeColors,
) {
    if let Some(cal) = layout.calendar_popup {
        let x = cal.x + 16;
        push_text(elems, renderer, &mut state.bar.cache, &view.cal_weekday, colors.primary_rgb, x, cal.y + 16);
        push_text(elems, renderer, &mut state.bar.cache, &view.cal_date, colors.on_surface, x, cal.y + 16 + 34);
        push_text(elems, renderer, &mut state.bar.cache, &view.cal_time, colors.on_surface_variant, x, cal.y + 16 + 68);
        pill(elems, renderer, cal, colors.surface_container, Some(colors.outline_variant), 22.0);
    }

    if let Some(qs) = &layout.qs_popup {
        let tiling = view.layout_mode == LayoutMode::Tiling;
        let floating = view.active_window_floating.unwrap_or(false);
        let cache = &mut state.bar.cache;

        push_text(elems, renderer, cache, "System & Layout", colors.on_surface, qs.outer.x + 16, qs.outer.y + 16 + 5);
        centered_in(elems, renderer, cache, "x", colors.on_surface_variant, qs.close_btn);
        pill(elems, renderer, qs.close_btn, colors.surface_container_high, None, 12.0);

        // Tile 1: workspace mode.
        let mode_title = if tiling { "Mode: Tiling" } else { "Mode: Floating" };
        tile_texts(
            elems, renderer, cache, qs.tile_mode, mode_title, if tiling { "Dwindle grid" } else { "Free drag" },
            if tiling { colors.on_primary } else { colors.on_primary_container },
            if tiling { colors.on_primary } else { colors.on_primary_container },
        );
        if tiling {
            pill(elems, renderer, qs.tile_mode, colors.primary, None, 18.0);
        } else {
            pill(elems, renderer, qs.tile_mode, colors.primary_container, None, 18.0);
        }

        // Tile 2: active window float.
        let float_sub = if !view.has_active_window {
            "No active window"
        } else if floating {
            "Floating"
        } else {
            "Tiled"
        };
        tile_texts(
            elems, renderer, cache, qs.tile_float, "Window Float", float_sub,
            if floating { colors.on_primary_container } else { colors.on_surface },
            colors.on_surface_variant,
        );
        if floating {
            pill(elems, renderer, qs.tile_float, colors.primary_container, Some(colors.outline_variant), 18.0);
        } else {
            pill(elems, renderer, qs.tile_float, colors.surface_container_high, Some(colors.outline_variant), 18.0);
        }

        // Tile 3: snap maximize.
        tile_texts(
            elems, renderer, cache, qs.tile_snap, "Snap Maximize", "Fill the area",
            colors.on_surface, colors.on_surface_variant,
        );
        pill(elems, renderer, qs.tile_snap, colors.surface_container_high, Some(colors.outline_variant), 16.0);

        // Tile 4: reload config.
        tile_texts(
            elems, renderer, cache, qs.tile_reload, "Reload Config", "Apply config",
            colors.on_surface, colors.on_surface_variant,
        );
        pill(elems, renderer, qs.tile_reload, colors.surface_container_high, Some(colors.outline_variant), 16.0);

        // Sliders (only when their backend exists).
        let mut draw_slider = |elems: &mut Vec<MyRenderElement>, label: &str, value: f32, track: Rect| {
            let pct = format!("{}%", (value * 100.0).round() as i64);
            push_text(elems, renderer, cache, label, colors.on_surface_variant, track.x, track.y - 32);
            let pw = text_pixel_width(&pct);
            push_text(elems, renderer, cache, &pct, colors.primary_rgb, track.right() - pw, track.y - 32);
            let fill_w = ((track.w as f32 * value).max(22.0)) as i32;
            pill(elems, renderer, Rect::new(track.x, track.y, fill_w.min(track.w), track.h), colors.primary, None, 11.0);
            pill(elems, renderer, track, colors.surface_container_highest, None, 11.0);
        };
        if let (Some(track), Some(v)) = (qs.slider_volume, state.bar.volume) {
            draw_slider(elems, "Volume", v, track);
        }
        if let (Some(track), Some(v)) = (qs.slider_brightness, state.bar.brightness) {
            draw_slider(elems, "Brightness", v, track);
        }

        pill(elems, renderer, qs.outer, colors.surface_container, Some(colors.outline_variant), 24.0);
    }
}

fn render_top_bar(
    elems: &mut Vec<MyRenderElement>,
    renderer: &mut GlesRenderer,
    state: &mut State,
    view: &BarView,
    layout: &BarLayout,
    colors: &ThemeColors,
) {
    let tiling = view.layout_mode == LayoutMode::Tiling;
    let cache = &mut state.bar.cache;

    // Workspace chips.
    for (idx, rect) in &layout.ws_chips {
        let is_active = *idx == view.active_workspace;
        let count = view.workspace_counts.get(*idx).copied().unwrap_or(0);
        let label = (*idx + 1).to_string();
        centered_in(
            elems, renderer, cache, &label,
            if is_active { colors.on_primary } else { colors.on_surface_variant },
            *rect,
        );
        let fill = if is_active {
            colors.primary
        } else if count > 0 {
            colors.surface_container_highest
        } else {
            Color32F::new(0.0, 0.0, 0.0, 0.0)
        };
        pill(elems, renderer, *rect, fill, None, 9.0);
    }
    pill(elems, renderer, layout.ws_pill, colors.surface_container, Some(colors.outline_variant), PILL_R);

    // Active window title capsule.
    if let (Some(rect), Some(title)) = (layout.title_capsule, &view.active_title) {
        centered_in(elems, renderer, cache, title, colors.on_surface, rect);
        pill(elems, renderer, rect, colors.surface_container, None, PILL_R);
    }

    // Clock pill.
    let clock_open = state.bar.calendar_open;
    centered_in(
        elems, renderer, cache, &layout.clock_label,
        if clock_open { colors.on_primary_container } else { colors.on_surface },
        layout.clock_pill,
    );
    pill(
        elems, renderer, layout.clock_pill,
        if clock_open { colors.primary_container } else { colors.surface_container },
        Some(if clock_open { colors.primary } else { colors.outline_variant }),
        PILL_R,
    );

    // Mode chip.
    let mode_label = if tiling { "Tiling" } else { "Floating" };
    centered_in(
        elems, renderer, cache, mode_label,
        if tiling { colors.on_primary_container } else { colors.on_surface },
        layout.mode_chip,
    );
    pill(
        elems, renderer, layout.mode_chip,
        if tiling { colors.primary_container } else { colors.surface_container_high },
        Some(if tiling { colors.primary } else { colors.outline_variant }),
        PILL_R,
    );

    // Quick Settings pill.
    let qs_open = state.bar.quick_settings_open;
    let qs_label = if qs_open { "Quick Settings ^" } else { "Quick Settings v" };
    centered_in(
        elems, renderer, cache, qs_label,
        if qs_open { colors.on_primary_container } else { colors.on_surface },
        layout.qs_pill,
    );
    pill(
        elems, renderer, layout.qs_pill,
        if qs_open { colors.primary_container } else { colors.surface_container_high },
        Some(if qs_open { colors.primary } else { colors.outline_variant }),
        PILL_R,
    );

    // Strip background last (behind every widget), with its 1px bottom rule
    // pushed just before it so the rule stays on top.
    elems.push(solid(Rect::new(0, BAR_TOP_HEIGHT - 1, layout.top_bar.w, 1), colors.outline_variant));
    elems.push(solid(layout.top_bar, colors.surface));
}

fn render_dock(
    elems: &mut Vec<MyRenderElement>,
    renderer: &mut GlesRenderer,
    state: &mut State,
    view: &BarView,
    layout: &BarLayout,
    colors: &ThemeColors,
) {
    let tiling = view.layout_mode == LayoutMode::Tiling;
    let cache = &mut state.bar.cache;

    centered_in(elems, renderer, cache, ">_", colors.on_primary_container, layout.dock_launcher);
    pill(elems, renderer, layout.dock_launcher, colors.primary_container, None, 14.0);

    if let Some(sep) = layout.dock_separator {
        elems.push(solid(sep, colors.outline_variant));
    }

    for (win, (id, rect)) in view.windows.iter().zip(layout.dock_windows.iter()) {
        let _ = id;
        // Running/focused indicator pill (frontmost; sits at the button's
        // bottom edge, over the icon's lower padding).
        let iw = if win.focused { 18 } else if win.minimized { 5 } else { 9 };
        let ind = Rect::new(rect.center_x() - iw / 2, rect.bottom() - 6, iw, 3);
        pill(
            elems, renderer, ind,
            if win.focused { colors.primary } else { colors.surface_container_highest },
            None, 1.5,
        );
        if let Some(icon_name) = &win.icon_name {
            // Icon-only button (no app-name label).
            push_icon(elems, renderer, icon_name, rect.x + rect.w / 2, rect.y + rect.h / 2);
        } else {
            // Fallback for apps without a themed icon: text label.
            let max_chars = ((rect.w - 20) / CHAR_W).max(1) as usize;
            let label = truncate_chars(&win.label, max_chars);
            centered_in(
                elems, renderer, cache, &label,
                if win.focused { colors.on_primary_container } else { colors.on_surface },
                *rect,
            );
        }
        if win.focused {
            pill(elems, renderer, *rect, colors.primary_container, Some(colors.primary), 14.0);
        } else if win.minimized {
            let c = colors.surface;
            pill(elems, renderer, *rect, Color32F::new(c.r(), c.g(), c.b(), 0.68), None, 14.0);
        } else {
            pill(elems, renderer, *rect, colors.surface_container_high, None, 14.0);
        }
    }

    centered_in(
        elems, renderer, cache, if tiling { "+" } else { "[]" },
        colors.primary_rgb, layout.dock_mode_btn,
    );
    pill(elems, renderer, layout.dock_mode_btn, colors.surface_container_high, None, 14.0);

    let c = colors.surface_container;
    pill(
        elems, renderer, layout.dock,
        Color32F::new(c.r(), c.g(), c.b(), 0.94),
        Some(colors.outline_variant),
        22.0,
    );
}

pub fn render_bar(
    renderer: &mut GlesRenderer,
    state: &mut State,
    output: Size<i32, Logical>,
) -> Vec<MyRenderElement> {
    let mut elems: Vec<MyRenderElement> = Vec::new();
    if !state.config.builtin_bar {
        return elems;
    }
    update_dock_hover(state, output);
    let dock_progress = state.bar.dock_progress();
    let view = BarView::from_state(state);
    let layout = compute_layout(
        output.w,
        output.h,
        &view,
        state.bar.calendar_open,
        state.bar.quick_settings_open,
        state.bar.volume.is_some(),
        state.bar.brightness.is_some(),
        dock_progress,
    );
    let colors = theme_colors(state);

    // Front-to-back: popups topmost, then bar widgets, then dock widgets.
    // Widget backgrounds are pushed after their text (also front-to-back),
    // and each container's background is pushed last within its group.
    render_popups(&mut elems, renderer, state, &view, &layout, &colors);
    render_top_bar(&mut elems, renderer, state, &view, &layout, &colors);
    if dock_progress > 0.0 {
        render_dock(&mut elems, renderer, state, &view, &layout, &colors);
    }

    elems
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_view() -> BarView {
        BarView {
            active_workspace: 1,
            workspace_counts: vec![1, 2, 0, 1],
            active_title: Some("Terminal".to_string()),
            active_window_floating: Some(false),
            has_active_window: true,
            layout_mode: LayoutMode::Tiling,
            windows: vec![
                BarWindowItem { id: 42, label: "kitty".to_string(), focused: true, minimized: false, icon_name: None },
                BarWindowItem { id: 43, label: "Firefox".to_string(), focused: false, minimized: true, icon_name: Some("firefox".to_string()) },
            ],
            clock_text: "02:30 PM - Sun, Dec 13".to_string(),
            clock_text_short: "02:30 PM".to_string(),
            cal_weekday: "Sunday".to_string(),
            cal_date: "December 13, 2026".to_string(),
            cal_time: "02:30:45 PM".to_string(),
        }
    }

    fn center(r: &Rect) -> (f64, f64) {
        ((r.x + r.w / 2) as f64, (r.y + r.h / 2) as f64)
    }

    #[test]
    fn test_sanitize_and_truncate() {
        assert_eq!(sanitize_text("a·b▲v✕"), "a-b^vx");
        assert_eq!(sanitize_text("❐"), "[]");
        assert_eq!(sanitize_text("привет"), "      ");
        assert_eq!(truncate_chars("abcdefghij", 4), "abc.");
        assert_eq!(truncate_chars("abc", 4), "abc");
        assert_eq!(truncate_chars("abc", 0), "");
    }

    #[test]
    fn test_text_pixel_width_alignment() {
        assert_eq!(text_pixel_width(""), 0);
        assert_eq!(text_pixel_width("ab"), 32);
        assert_eq!(text_pixel_width("abc"), 48);
        assert_eq!(text_pixel_width("abcd"), 64);
        assert_eq!(text_pixel_width("abcde"), 80);
    }

    #[test]
    fn test_slider_parsers_and_math() {
        assert_eq!(parse_wpctl_volume("Volume: 0.65 [MUTED]"), Some(0.65));
        assert_eq!(parse_wpctl_volume("Volume: 1.40"), Some(1.0));
        assert_eq!(parse_wpctl_volume("garbage"), None);
        assert!((brightness_percent(50, 200) - 0.25).abs() < 1e-6);
        assert_eq!(brightness_percent(1, 0), 0.0);
        assert_eq!(brightness_value(0.5, 255), 128);
        let track = Rect::new(100, 0, 200, 22);
        assert_eq!(slider_fraction(track, 100.0), 0.0);
        assert_eq!(slider_fraction(track, 200.0), 0.5);
        assert_eq!(slider_fraction(track, 999.0), 1.0);
        assert_eq!(slider_fraction(track, -50.0), 0.0);
    }

    #[test]
    fn test_popup_exclusivity_and_slider_clamps() {
        let mut b = BarState::new();
        b.toggle_calendar();
        assert!(b.calendar_open && !b.quick_settings_open);
        b.toggle_quick_settings();
        assert!(b.quick_settings_open && !b.calendar_open);
        b.set_slider_value(SliderKind::Volume, 1.5);
        assert_eq!(b.volume, Some(1.0));
        b.set_slider_value(SliderKind::Brightness, 0.0);
        assert_eq!(b.brightness, Some(0.05));
        b.close_popups();
        assert!(!b.any_open());
    }

    #[test]
    fn test_layout_top_bar() {
        let view = test_view();
        let l = compute_layout(1920, 1080, &view, false, false, false, false, 1.0);
        assert_eq!(l.top_bar, Rect::new(0, 0, 1920, 36));
        // Clock pill is centered.
        assert!((l.clock_pill.center_x() - 960).abs() <= 1);
        // Active workspace (1) chip is wider than inactive ones.
        let widths: Vec<i32> = l.ws_chips.iter().map(|(_, r)| r.w).collect();
        assert_eq!(widths, vec![20, 28, 20, 20]);
        // Title capsule fits at full width.
        assert!(l.title_capsule.is_some());
        // QS pill hugs the right edge with the QML 10px margin.
        assert_eq!(l.qs_pill.right(), 1920 - 10);
        assert!(l.mode_chip.right() <= l.qs_pill.x - 6);
        // No popups when closed.
        assert!(l.calendar_popup.is_none() && l.qs_popup.is_none());
    }

    #[test]
    fn test_title_capsule_hidden_when_narrow() {
        let view = test_view();
        let narrow = compute_layout(560, 800, &view, false, false, false, false, 1.0);
        assert!(narrow.title_capsule.is_none());
    }

    #[test]
    fn test_layout_popups() {
        let view = test_view();
        let l = compute_layout(1920, 1080, &view, true, true, true, false, 1.0);
        let cal = l.calendar_popup.expect("calendar open");
        assert_eq!(cal.y, 42);
        let qs = l.qs_popup.clone().expect("qs open");
        assert_eq!(qs.outer.right(), l.qs_pill.right());
        assert!(qs.slider_volume.is_some());
        assert!(qs.slider_brightness.is_none());
        let (sx, sy) = center(&qs.slider_volume.unwrap());
        assert_eq!(hit_test(&l, sx, sy), Some(BarHit::SliderVolume));
        let (tx, ty) = center(&qs.tile_snap);
        assert_eq!(hit_test(&l, tx, ty), Some(BarHit::QsTileSnap));
        let (cx2, cy2) = center(&qs.close_btn);
        assert_eq!(hit_test(&l, cx2, cy2), Some(BarHit::QsClose));
        assert_eq!(hit_test(&l, (qs.outer.x + 4) as f64, (qs.outer.y + 4) as f64), Some(BarHit::PopupBackground));
    }

    #[test]
    fn test_layout_dock_and_hits() {
        let view = test_view();
        let l = compute_layout(1920, 1080, &view, false, false, false, false, 1.0);
        assert!((l.dock.center_x() - 960).abs() <= 1);
        assert_eq!(l.dock.y, 1080 - BAR_DOCK_MARGIN - BAR_DOCK_HEIGHT);
        assert_eq!(l.dock_launcher.x, l.dock.x + 12);
        assert_eq!(l.dock_mode_btn.right(), l.dock.right() - 12);
        assert!(l.dock_separator.is_some());
        assert_eq!(l.dock_windows.len(), 2);
        // Text-only fallback button: text(80) + 20 pad = 100.
        // Icon button is icon-only fixed-width: 30px icon + padding = 50.
        assert_eq!(l.dock_windows[0].1.w, 100);
        assert_eq!(l.dock_windows[1].1.w, 50);

        let (x, y) = center(&l.ws_chips[2].1);
        assert_eq!(hit_test(&l, x, y), Some(BarHit::Workspace(2)));
        let (x, y) = center(&l.clock_pill);
        assert_eq!(hit_test(&l, x, y), Some(BarHit::ToggleCalendar));
        let (x, y) = center(&l.qs_pill);
        assert_eq!(hit_test(&l, x, y), Some(BarHit::ToggleQuickSettings));
        let (x, y) = center(&l.mode_chip);
        assert_eq!(hit_test(&l, x, y), Some(BarHit::ToggleMode));
        let (x, y) = center(&l.dock_launcher);
        assert_eq!(hit_test(&l, x, y), Some(BarHit::DockTerminal));
        let (x, y) = center(&l.dock_windows[1].1);
        assert_eq!(hit_test(&l, x, y), Some(BarHit::DockWindow(43)));
        let (x, y) = center(&l.dock_mode_btn);
        assert_eq!(hit_test(&l, x, y), Some(BarHit::DockMode));
        // Bare bar strip and outside-the-bar.
        assert_eq!(hit_test(&l, 5.0, 5.0), Some(BarHit::BarBackground));
        assert_eq!(hit_test(&l, 960.0, 500.0), None);
    }

    #[test]
    fn test_icon_candidates() {
        assert_eq!(icon_candidates("org.mozilla.firefox"), vec!["org.mozilla.firefox", "firefox"]);
        assert_eq!(icon_candidates("kitty"), vec!["kitty"]);
        assert_eq!(icon_candidates(""), Vec::<String>::new());
        assert_eq!(icon_candidates("  "), Vec::<String>::new());
    }

    #[test]
    fn test_dock_hover_animation_and_hidden_layout() {
        let mut b = BarState::new();
        assert_eq!(b.dock_progress(), 0.0);
        assert!(!b.dock_animating());
        b.set_dock_hover(true);
        assert!(b.dock_animating());
        // Backdate the animation to beyond its duration: fully revealed.
        b.dock_anim_start = Some(std::time::Instant::now() - std::time::Duration::from_millis(500));
        assert_eq!(b.dock_progress(), 1.0);
        assert!(!b.dock_animating());
        b.set_dock_hover(false);
        b.dock_anim_start = Some(std::time::Instant::now() - std::time::Duration::from_millis(500));
        assert_eq!(b.dock_progress(), 0.0);

        // Hidden dock layout parks the dock below the bottom edge and
        // hit-tests nothing there.
        let view = test_view();
        let hidden = compute_layout(1920, 1080, &view, false, false, false, false, 0.0);
        assert_eq!(hidden.dock.y, 1080);
        assert_eq!(hit_test(&hidden, 960.0, 1050.0), None);
        let mid = compute_layout(1920, 1080, &view, false, false, false, false, 0.5);
        assert!(mid.dock.y > 1018 && mid.dock.y < 1080);
    }

    #[test]
    fn test_clock_text_format() {
        let t = LocalTime {
            hour12: 2,
            minute: 5,
            second: 9,
            am_pm: "PM",
            weekday_long: "Sunday",
            weekday_short: "Sun",
            month_long: "December",
            month_short: "Dec",
            day: 13,
            year: 2026,
        };
        assert_eq!(clock_pill_text(&t), "02:05 PM - Sun, Dec 13");
        // local_now must not panic and must produce sane ranges.
        let now = local_now();
        assert!((1..=12).contains(&now.hour12));
        assert!(now.minute < 60 && now.second < 60);
    }
}
