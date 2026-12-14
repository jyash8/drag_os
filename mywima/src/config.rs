use std::fs;

use serde::{Deserialize, Deserializer, Serialize};
use smithay::backend::renderer::Color32F;
use smithay::input::keyboard::ModifiersState;

#[derive(Clone, Debug)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub logo: bool,
}

impl Modifiers {
    pub fn matches(&self, other: &ModifiersState) -> bool {
        self.ctrl == other.ctrl
            && self.alt == other.alt
            && self.shift == other.shift
            && self.logo == other.logo
    }
}

impl PartialEq<ModifiersState> for Modifiers {
    fn eq(&self, other: &ModifiersState) -> bool {
        self.matches(other)
    }
}

impl PartialEq<&ModifiersState> for Modifiers {
    fn eq(&self, other: &&ModifiersState) -> bool {
        self.matches(other)
    }
}

#[allow(non_snake_case)]
fn deserialize_Modifiers<'de, D>(deserializer: D) -> Result<Modifiers, D::Error>
where
    D: Deserializer<'de>,
{
    let modifiers = Vec::<String>::deserialize(deserializer)?;

    Ok(Modifiers {
        ctrl: modifiers.contains(&"Ctrl".to_string()) || modifiers.contains(&"Control".to_string()),
        alt: modifiers.contains(&"Alt".to_string()) || modifiers.contains(&"Mod1".to_string()),
        shift: modifiers.contains(&"Shift".to_string()),
        logo: modifiers.contains(&"Logo".to_string())
            || modifiers.contains(&"Super".to_string())
            || modifiers.contains(&"Mod4".to_string())
            || modifiers.contains(&"Win".to_string()),
    })
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct KeyboardConfig {
    pub rules: String,
    pub model: String,
    pub layout: String,
    pub variant: String,
    pub options: Option<String>,
    pub repeat_delay_ms: u64,
    pub repeat_rate_ms: u64,
}

impl Default for KeyboardConfig {
    fn default() -> Self {
        Self {
            rules: String::new(),
            model: String::new(),
            layout: String::new(),
            variant: String::new(),
            options: None,
            repeat_delay_ms: 400,
            repeat_rate_ms: 40,
        }
    }
}

#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum LayoutMode {
    #[default]
    Tiling,
    Floating,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct ThemeConfig {
    pub surface: String,
    pub surface_container: String,
    pub surface_container_high: String,
    pub surface_container_highest: String,
    pub primary: String,
    pub primary_container: String,
    pub on_primary_container: String,
    pub outline_variant: String,
    pub error: String,
    pub on_primary: String,
    pub on_surface: String,
    pub on_surface_variant: String,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            surface: "#141218".to_string(),
            surface_container: "#211F26".to_string(),
            surface_container_high: "#2B2930".to_string(),
            surface_container_highest: "#36343B".to_string(),
            primary: "#D0BCFF".to_string(),
            primary_container: "#4F378B".to_string(),
            on_primary_container: "#EADDFF".to_string(),
            outline_variant: "#49454F".to_string(),
            error: "#D32F2F".to_string(),
            on_primary: "#381E72".to_string(),
            on_surface: "#E6E0E9".to_string(),
            on_surface_variant: "#CAC4D0".to_string(),
        }
    }
}

pub fn parse_hex_color32f(hex: &str, alpha: f32) -> Color32F {
    let clean = hex.trim().trim_start_matches('#');
    if clean.len() >= 6 {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&clean[0..2], 16),
            u8::from_str_radix(&clean[2..4], 16),
            u8::from_str_radix(&clean[4..6], 16),
        ) {
            return Color32F::new(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, alpha);
        }
    }
    Color32F::new(0.13, 0.12, 0.15, alpha)
}

pub fn parse_hex_rgb_tuple(hex: &str) -> (u8, u8, u8) {
    let clean = hex.trim().trim_start_matches('#');
    if clean.len() >= 6 {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&clean[0..2], 16),
            u8::from_str_radix(&clean[2..4], 16),
            u8::from_str_radix(&clean[4..6], 16),
        ) {
            return (r, g, b);
        }
    }
    (224, 224, 224)
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
#[serde(default)]
pub struct WindowRule {
    pub app_id: Option<String>,
    pub title: Option<String>,
    pub floating: Option<bool>,
    pub workspace: Option<usize>,
}

#[derive(Deserialize)]
pub struct Config {
    pub border_thickness: i32,
    #[serde(default = "default_border_radius")]
    pub border_radius: i32,
    #[serde(default = "default_border_gap")]
    pub border_gap: i32,
    pub active_border: u32,
    pub inactive_border: u32,
    #[serde(deserialize_with = "deserialize_Modifiers")]
    pub workspace_modifier: Modifiers,
    #[serde(deserialize_with = "deserialize_Modifiers")]
    pub workspace_move_window_modifier: Modifiers,
    #[serde(default)]
    pub wallpaper: Option<String>,
    #[serde(default = "default_terminal")]
    pub terminal: String,
    #[serde(default)]
    pub binds: std::collections::HashMap<String, String>,
    #[serde(default = "default_autostart")]
    pub autostart: Vec<String>,
    /// How long a window takes to move (and resize) to its new place when
    /// the layout changes, in milliseconds. Set it to 0 to switch the
    /// animations off.
    #[serde(default = "default_animation_duration_ms")]
    pub animation_duration_ms: u32,
    #[serde(default)]
    pub keyboard: KeyboardConfig,
    /// Built-in compositor bar (Material 3 top bar + bottom dock, see `bar.rs`).
    /// True by default; set false to disable it entirely (external layer-shell
    /// bars still reserve their exclusive zones).
    #[serde(default = "default_builtin_bar")]
    pub builtin_bar: bool,
    /// Default layout mode for new workspaces ("tiling" or "floating").
    #[serde(default)]
    pub default_layout_mode: LayoutMode,
    /// Material 3 color tokens shared with IPC consumers (e.g., Quickshell).
    #[serde(default)]
    pub theme: ThemeConfig,
    /// Optional window placement rules (`[[window_rules]]`).
    #[serde(default)]
    pub window_rules: Vec<WindowRule>,
}

fn default_builtin_bar() -> bool {
    true
}

fn default_border_radius() -> i32 {
    8
}

fn default_border_gap() -> i32 {
    10
}

/// The default length of a window animation. Short enough to feel
/// responsive, long enough to see what happened.
fn default_animation_duration_ms() -> u32 {
    180
}

fn default_terminal() -> String {
    "foot".to_string()
}

fn default_autostart() -> Vec<String> {
    vec![]
}

impl Default for Config {
    fn default() -> Self {
        Self {
            border_thickness: 2,
            border_radius: default_border_radius(),
            border_gap: default_border_gap(),
            active_border: 0xFF55FF55,
            inactive_border: 0xFF444444,
            workspace_modifier: Modifiers {
                ctrl: false,
                alt: false,
                shift: false,
                logo: true,
            },
            workspace_move_window_modifier: Modifiers {
                ctrl: false,
                alt: false,
                shift: true,
                logo: true,
            },
            wallpaper: None,
            terminal: default_terminal(),
            binds: std::collections::HashMap::new(),
            autostart: default_autostart(),
            animation_duration_ms: default_animation_duration_ms(),
            keyboard: KeyboardConfig::default(),
            builtin_bar: default_builtin_bar(),
            default_layout_mode: LayoutMode::default(),
            theme: ThemeConfig::default(),
            window_rules: Vec::new(),
        }
    }
}

pub fn get_config() -> Config {
    let Some(home_path) = std::env::var_os("HOME") else {
        eprintln!("[config] HOME not set, using built-in defaults");
        return Config::default();
    };

    let config_path = format!(
        "{}{}",
        home_path.to_string_lossy(),
        "/.config/mywima/config.toml"
    );
    match fs::read_to_string(&config_path) {
        Ok(toml_string) => match toml::from_str(&toml_string) {
            Ok(cfg) => cfg,
            Err(err) => {
                eprintln!("[config] Failed to parse {}: {}; using defaults", config_path, err);
                Config::default()
            }
        },
        Err(err) => {
            eprintln!("[config] Could not read {}: {}; using defaults", config_path, err);
            Config::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_theme_partial_defaults() {
        // Existing config.toml files only set some theme tokens; the rest
        // must fall back to the Material 3 defaults (incl. the new fields).
        let theme: ThemeConfig = toml::from_str("surface = \"#000000\"\n").unwrap();
        assert_eq!(theme.surface, "#000000");
        assert_eq!(theme.on_primary, "#381E72");
        assert_eq!(theme.on_surface, "#E6E0E9");
        assert_eq!(theme.on_surface_variant, "#CAC4D0");
    }

    #[test]
    fn test_load_config() {
        let config = get_config();
        assert_eq!(config.border_thickness, 2);
        assert_eq!(config.border_gap, 10);
        assert_eq!(config.active_border, 0xFF55FF55);
        assert_eq!(config.inactive_border, 0xFF444444);
    }

    #[test]
    fn test_modifiers_numlock_capslock_robustness() {
        let config_mod = Modifiers {
            ctrl: false,
            alt: false,
            shift: false,
            logo: true,
        };

        let mut actual_state = ModifiersState::default();
        actual_state.logo = true;
        actual_state.num_lock = true;
        actual_state.caps_lock = true;

        assert_eq!(config_mod, actual_state);
        assert_eq!(config_mod, &actual_state);
    }
}
