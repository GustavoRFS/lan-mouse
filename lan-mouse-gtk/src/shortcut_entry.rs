use gtk::{Entry, EventControllerKey, PropagationPhase, gdk, glib, prelude::*};

/// Turns an entry into a shortcut recorder. Clicking the entry and pressing a
/// key chord stores it immediately; Backspace or Delete without modifiers
/// clears the binding.
pub(crate) fn install<F>(entry: &Entry, on_change: F)
where
    F: Fn(String) + 'static,
{
    let controller = EventControllerKey::new();
    controller.set_propagation_phase(PropagationPhase::Capture);

    let entry_for_capture = entry.clone();
    controller.connect_key_pressed(move |_, key, _, state| {
        let modifiers = shortcut_modifiers(state);
        let Some(key_name) = key.name() else {
            return glib::Propagation::Stop;
        };
        let key_name = key_name.as_str();

        if is_modifier_key(key_name) {
            return glib::Propagation::Stop;
        }

        let key = normalize_key_name(key_name, key);
        let Some(key) = key else {
            return glib::Propagation::Stop;
        };

        let shortcut = if modifiers.is_empty() {
            if matches!(key.as_str(), "Backspace" | "Delete") {
                String::new()
            } else {
                return glib::Propagation::Stop;
            }
        } else {
            format!("{}+{key}", modifiers.join("+"))
        };

        entry_for_capture.set_text(&shortcut);
        on_change(shortcut);
        glib::Propagation::Stop
    });

    entry.add_controller(controller);
}

fn shortcut_modifiers(state: gdk::ModifierType) -> Vec<&'static str> {
    let mut modifiers = Vec::new();
    if state.contains(gdk::ModifierType::CONTROL_MASK) {
        modifiers.push("Ctrl");
    }
    if state.contains(gdk::ModifierType::ALT_MASK) {
        modifiers.push("Alt");
    }
    if state.contains(gdk::ModifierType::SHIFT_MASK) {
        modifiers.push("Shift");
    }
    if state.intersects(gdk::ModifierType::SUPER_MASK | gdk::ModifierType::META_MASK) {
        modifiers.push("Super");
    }
    modifiers
}

fn is_modifier_key(key: &str) -> bool {
    matches!(
        key,
        "Shift_L"
            | "Shift_R"
            | "Control_L"
            | "Control_R"
            | "Alt_L"
            | "Alt_R"
            | "Meta_L"
            | "Meta_R"
            | "Super_L"
            | "Super_R"
            | "Hyper_L"
            | "Hyper_R"
            | "Caps_Lock"
    )
}

fn normalize_key_name(name: &str, key: gdk::Key) -> Option<String> {
    let upper = name.to_ascii_uppercase();
    let named = match upper.as_str() {
        "LEFT" | "RIGHT" | "UP" | "DOWN" => Some(name.to_owned()),
        "RETURN" | "KP_ENTER" => Some("Enter".to_owned()),
        "ENTER" => Some("Enter".to_owned()),
        "ESC" | "ESCAPE" => Some("Escape".to_owned()),
        "SPACE" => Some("Space".to_owned()),
        "TAB" | "KP_TAB" => Some("Tab".to_owned()),
        "BACKSPACE" => Some("Backspace".to_owned()),
        "DELETE" | "KP_DELETE" => Some("Delete".to_owned()),
        "HOME" => Some("Home".to_owned()),
        "END" => Some("End".to_owned()),
        "PAGE_UP" => Some("PageUp".to_owned()),
        "PAGE_DOWN" => Some("PageDown".to_owned()),
        "INSERT" => Some("Insert".to_owned()),
        "PLUS" | "KP_ADD" => Some("Plus".to_owned()),
        _ if (1..=12).any(|n| upper == format!("F{n}")) => Some(upper),
        _ => None,
    };
    if named.is_some() {
        return named;
    }

    let character = key.to_unicode()?;
    if character.is_control() {
        return None;
    }
    if character == '+' {
        Some("Plus".to_owned())
    } else {
        Some(character.to_lowercase().to_string())
    }
}
