use smithay::input::keyboard::{Keysym, ModifiersState};
use std::collections::HashMap;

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
    // Swap the focused window with the next window in the layout
    SwapNext,
    // Swap the focused window with the previous window in the layout
    SwapPrev,
    // Toggle fullscreen for the focused window
    ToggleFullscreen,
    // Toggle the focused window between tiling and floating
    ToggleFloat,
    // Exit compositor
    Quit,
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
}
