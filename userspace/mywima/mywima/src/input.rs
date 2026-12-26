use smithay::input::keyboard::{keysyms, Keysym, ModifiersState};
use std::collections::HashMap;

#[derive(PartialEq, Debug, Clone, Copy)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

#[derive(PartialEq, Eq, Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapTarget {
    Left,
    Right,
    Top,
    Bottom,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    Maximize,
}

#[derive(PartialEq, Debug, Clone)]
pub enum Action {
    // Set a specific workspace to be active
    WorkspaceSetActive(usize),
    // Move a window to a workspace
    WindowSetWorkspace(usize),
    // Launch a program
    Spawn(String),
    // Switch virtual terminal (TTY)
    ChangeVt(i32),
    // Close the currently focused window
    CloseWindow,
    // Cycle focus to the next window
    FocusNext,
    // Cycle focus to the previous window
    FocusPrev,
    // Directional window focus
    FocusDirection(Direction),
    // Swap the focused window with the next window in the layout
    SwapNext,
    // Swap the focused window with the previous window in the layout
    SwapPrev,
    // Directional window swap
    SwapDirection(Direction),
    // Resize active tiled window split in direction
    ResizeDirection(Direction),
    // Restore the most recently minimized window on the active workspace
    RestoreMinimized,
    // Toggle active workspace between Tiling and Floating modes
    ToggleLayoutMode,
    // Snap active window to an edge/corner or maximize in usable area
    SnapWindow(SnapTarget),
    // Restore active window from snapped geometry to its pre-snap floating size
    UnsnapWindow,
    // Toggle fullscreen for the focused window
    ToggleFullscreen,
    // Toggle the focused window between tiling and floating
    ToggleFloat,
    // Exit compositor
    Quit,
}

pub fn parse_action(cmd_str: &str) -> Action {
    let trimmed = cmd_str.trim();
    match trimmed.to_lowercase().as_str() {
        "focus left" | "focus_left" | "focus-left" => Action::FocusDirection(Direction::Left),
        "focus right" | "focus_right" | "focus-right" => Action::FocusDirection(Direction::Right),
        "focus up" | "focus_up" | "focus-up" => Action::FocusDirection(Direction::Up),
        "focus down" | "focus_down" | "focus-down" => Action::FocusDirection(Direction::Down),
        "swap left" | "swap_left" | "swap-left" => Action::SwapDirection(Direction::Left),
        "swap right" | "swap_right" | "swap-right" => Action::SwapDirection(Direction::Right),
        "swap up" | "swap_up" | "swap-up" => Action::SwapDirection(Direction::Up),
        "swap down" | "swap_down" | "swap-down" => Action::SwapDirection(Direction::Down),
        "resize left" | "resize_left" | "resize-left" => Action::ResizeDirection(Direction::Left),
        "resize right" | "resize_right" | "resize-right" => Action::ResizeDirection(Direction::Right),
        "resize up" | "resize_up" | "resize-up" => Action::ResizeDirection(Direction::Up),
        "resize down" | "resize_down" | "resize-down" => Action::ResizeDirection(Direction::Down),
        "restore" | "restore_minimized" | "unminimize" => Action::RestoreMinimized,
        "toggle_layout_mode" | "toggle_mode" | "toggle-layout-mode" => Action::ToggleLayoutMode,
        "snap_left" | "snap-left" => Action::SnapWindow(SnapTarget::Left),
        "snap_right" | "snap-right" => Action::SnapWindow(SnapTarget::Right),
        "snap_up" | "snap_top" | "snap-up" => Action::SnapWindow(SnapTarget::Top),
        "snap_down" | "snap_bottom" | "snap-down" => Action::SnapWindow(SnapTarget::Bottom),
        "snap_top_left" => Action::SnapWindow(SnapTarget::TopLeft),
        "snap_top_right" => Action::SnapWindow(SnapTarget::TopRight),
        "snap_bottom_left" => Action::SnapWindow(SnapTarget::BottomLeft),
        "snap_bottom_right" => Action::SnapWindow(SnapTarget::BottomRight),
        "snap_maximize" | "snap-maximize" => Action::SnapWindow(SnapTarget::Maximize),
        "unsnap" => Action::UnsnapWindow,
        "focus next" | "focus_next" => Action::FocusNext,
        "focus prev" | "focus_prev" => Action::FocusPrev,
        "swap next" | "swap_next" => Action::SwapNext,
        "swap prev" | "swap_prev" => Action::SwapPrev,
        "close" | "close_window" | "killactive" => Action::CloseWindow,
        "fullscreen" | "toggle_fullscreen" => Action::ToggleFullscreen,
        "toggle_float" | "togglefloating" => Action::ToggleFloat,
        "quit" | "exit" => Action::Quit,
        _ => Action::Spawn(cmd_str.to_string()),
    }
}

pub fn find_custom_action(
    binds: &HashMap<String, String>,
    modifiers: &ModifiersState,
    keysym: Keysym,
) -> Option<Action> {
    for (bind_str, cmd) in binds {
        if match_keybinding(bind_str, modifiers, keysym) {
            return Some(parse_action(cmd));
        }
    }
    None
}

pub fn find_custom_bind(
    binds: &HashMap<String, String>,
    modifiers: &ModifiersState,
    keysym: Keysym,
) -> Option<String> {
    for (bind_str, cmd) in binds {
        if match_keybinding(bind_str, modifiers, keysym) {
            return Some(cmd.clone());
        }
    }
    None
}

fn match_keybinding(bind_str: &str, modifiers: &ModifiersState, keysym: Keysym) -> bool {
    let parts: Vec<&str> = bind_str.split('+').map(|s| s.trim()).collect();
    if parts.is_empty() {
        return false;
    }

    let mut req_ctrl = false;
    let mut req_alt = false;
    let mut req_shift = false;
    let mut req_super = false;
    let mut key_name = "";

    for (i, part) in parts.iter().enumerate() {
        if i == parts.len() - 1 {
            key_name = part;
        } else {
            match part.to_lowercase().as_str() {
                "super" | "logo" | "mod4" | "win" => req_super = true,
                "ctrl" | "control" => req_ctrl = true,
                "alt" | "mod1" => req_alt = true,
                "shift" => req_shift = true,
                _ => {}
            }
        }
    }

    if modifiers.ctrl != req_ctrl
        || modifiers.alt != req_alt
        || modifiers.shift != req_shift
        || modifiers.logo != req_super
    {
        return false;
    }

    let key_lower = key_name.to_lowercase();
    match key_lower.as_str() {
        "return" | "enter" => keysym == Keysym::Return,
        "space" => keysym == Keysym::space,
        "tab" => keysym == Keysym::Tab,
        "backspace" => keysym == Keysym::BackSpace,
        "escape" | "esc" => keysym == Keysym::Escape,
        "delete" => keysym == Keysym::Delete,
        "left" => keysym == Keysym::Left,
        "right" => keysym == Keysym::Right,
        "up" => keysym == Keysym::Up,
        "down" => keysym == Keysym::Down,
        "xf86audiolowervolume" => keysym.raw() == keysyms::KEY_XF86AudioLowerVolume,
        "xf86audiomute" => keysym.raw() == keysyms::KEY_XF86AudioMute,
        "xf86audioraisevolume" => keysym.raw() == keysyms::KEY_XF86AudioRaiseVolume,
        "xf86audioplay" => keysym.raw() == keysyms::KEY_XF86AudioPlay,
        "xf86audiostop" => keysym.raw() == keysyms::KEY_XF86AudioStop,
        "xf86audioprev" => keysym.raw() == keysyms::KEY_XF86AudioPrev,
        "xf86audionext" => keysym.raw() == keysyms::KEY_XF86AudioNext,
        "xf86monbrightnessup" => keysym.raw() == keysyms::KEY_XF86MonBrightnessUp,
        "xf86monbrightnessdown" => keysym.raw() == keysyms::KEY_XF86MonBrightnessDown,
        s if s.len() == 1 => {
            let ch = s.chars().next().unwrap();
            let raw = keysym.raw();
            raw == ch as u32
                || raw == ch.to_ascii_uppercase() as u32
                || raw == ch.to_ascii_lowercase() as u32
        }
        s if s.starts_with('f') && s[1..].parse::<u32>().is_ok() => {
            let num: u32 = s[1..].parse().unwrap();
            if num >= 1 && num <= 12 {
                keysym.raw() == (Keysym::F1.raw() + num - 1)
            } else {
                false
            }
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_custom_bind_matching() {
        let mut binds = HashMap::new();
        binds.insert("Super+D".to_string(), "wofi --show drun".to_string());
        binds.insert("Super+Shift+Return".to_string(), "kitty".to_string());

        let mut mods = ModifiersState::default();
        mods.logo = true;
        mods.num_lock = true;
        mods.caps_lock = true;

        assert_eq!(
            find_custom_bind(&binds, &mods, Keysym::d),
            Some("wofi --show drun".to_string())
        );

        mods.shift = true;
        assert_eq!(
            find_custom_bind(&binds, &mods, Keysym::Return),
            Some("kitty".to_string())
        );
    }

    #[test]
    fn test_directional_binds() {
        let mut binds = HashMap::new();
        binds.insert("Super+Left".to_string(), "focus_left".to_string());
        binds.insert("Super+Shift+Right".to_string(), "swap_right".to_string());

        let mut mods = ModifiersState::default();
        mods.logo = true;

        assert_eq!(
            find_custom_action(&binds, &mods, Keysym::Left),
            Some(Action::FocusDirection(Direction::Left))
        );

        mods.shift = true;
        assert_eq!(
            find_custom_action(&binds, &mods, Keysym::Right),
            Some(Action::SwapDirection(Direction::Right))
        );
    }

    #[test]
    fn test_media_and_resize_restore_binds() {
        let mut binds = HashMap::new();
        binds.insert("XF86AudioRaiseVolume".to_string(), "wpctl set-volume @DEFAULT_AUDIO_SINK@ 5%+".to_string());
        binds.insert("Super+Ctrl+Left".to_string(), "resize_left".to_string());
        binds.insert("Super+U".to_string(), "restore_minimized".to_string());

        let mut mods = ModifiersState::default();
        assert_eq!(
            find_custom_action(&binds, &mods, Keysym::from(keysyms::KEY_XF86AudioRaiseVolume)),
            Some(Action::Spawn("wpctl set-volume @DEFAULT_AUDIO_SINK@ 5%+".to_string()))
        );

        mods.logo = true;
        assert_eq!(
            find_custom_action(&binds, &mods, Keysym::u),
            Some(Action::RestoreMinimized)
        );

        mods.ctrl = true;
        assert_eq!(
            find_custom_action(&binds, &mods, Keysym::Left),
            Some(Action::ResizeDirection(Direction::Left))
        );
    }
}
