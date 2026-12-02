//! Windows virtual-key codes the Core cares about: the launcher's shortcuts and the keys the
//! overlay's fields use.

use xsemu_overlay::egui::Key;

/// Keys the launcher owns. With a control pipe they go to the launcher as `key` events and never
/// reach the title or the overlay.
pub fn launcher_shortcut(vk: u32) -> Option<&'static str> {
    match vk {
        0x70 => Some("F1"),
        0x72 => Some("F3"),
        0x7a => Some("F11"),
        0x1b => Some("Escape"),
        _ => None,
    }
}

pub fn overlay_key(vk: u32) -> Option<Key> {
    Some(match vk {
        0x08 => Key::Backspace,
        0x09 => Key::Tab,
        0x0d => Key::Enter,
        0x20 => Key::Space,
        0x23 => Key::End,
        0x24 => Key::Home,
        0x25 => Key::ArrowLeft,
        0x26 => Key::ArrowUp,
        0x27 => Key::ArrowRight,
        0x28 => Key::ArrowDown,
        0x2e => Key::Delete,
        0x30..=0x39 => Key::from_name(&char::from(vk as u8).to_string())?,
        0x41..=0x5a => Key::from_name(&char::from(vk as u8).to_string())?,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts_and_overlay_keys_map() {
        assert_eq!(launcher_shortcut(0x72), Some("F3"));
        assert_eq!(launcher_shortcut(0x41), None);
        assert_eq!(overlay_key(0x41), Some(Key::A));
        assert_eq!(overlay_key(0x35), Some(Key::Num5));
        assert_eq!(overlay_key(0x0d), Some(Key::Enter));
        assert_eq!(overlay_key(0x72), None);
    }
}
