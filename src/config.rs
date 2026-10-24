use std::fs;

use serde::{Deserialize, Deserializer};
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
    "kitty".to_string()
}

fn default_autostart() -> Vec<String> {
    vec![]
}

pub fn get_config() -> Config {
    let home_path = std::env::var_os("HOME").expect("No HOME variable set.");

    let config_path = format!(
        "{}{}",
        home_path.to_string_lossy(),
        "/.config/mywima/config.toml"
    );
    let toml_string = fs::read_to_string(config_path)
        .expect("Unable to read config.toml file from ~/.config/mwm/config.toml");

    toml::from_str(&toml_string).expect("Unable to parse toml config.")
}

#[cfg(test)]
mod tests {
    use super::*;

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
