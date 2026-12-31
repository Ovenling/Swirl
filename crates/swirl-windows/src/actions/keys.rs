//! Keep TOML shortcut names independent of a user's keyboard language.
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;

/// Symbols produced by the editor retain their XKB names. On a US keyboard
/// these are shifted variants of the matching OEM or number keys.
#[must_use]
pub fn shifted_key(name: &str) -> Option<u16> {
    Some(match name.to_ascii_lowercase().as_str() {
        "exclam" => VK_1,
        "at" => VK_2,
        "numbersign" => VK_3,
        "dollar" => VK_4,
        "percent" => VK_5,
        "asciicircum" => VK_6,
        "ampersand" => VK_7,
        "asterisk" => VK_8,
        "parenleft" => VK_9,
        "parenright" => VK_0,
        "underscore" => VK_OEM_MINUS,
        "plus" => VK_OEM_PLUS,
        "less" => VK_OEM_COMMA,
        "greater" => VK_OEM_PERIOD,
        "question" => VK_OEM_2,
        "bar" => VK_OEM_5,
        "asciitilde" => VK_OEM_3,
        "quotedbl" => VK_OEM_7,
        "colon" => VK_OEM_1,
        "braceleft" => VK_OEM_4,
        "braceright" => VK_OEM_6,
        _ => return None,
    })
}

/// Resolve an already normalized Swirl key to a Win32 virtual key.
#[must_use]
pub fn virtual_key(name: &str) -> Option<u16> {
    if name.len() == 1 && name.as_bytes()[0].is_ascii_alphanumeric() {
        return Some(u16::from(name.as_bytes()[0].to_ascii_uppercase()));
    }
    let key = name.to_ascii_lowercase();
    if let Some(number) = key.strip_prefix('f').and_then(|s| s.parse::<u16>().ok()) {
        return (1..=24).contains(&number).then(|| VK_F1 + (number - 1));
    }
    if let Some(digit) = key
        .strip_prefix("kp_")
        .or_else(|| key.strip_prefix("numpad"))
        && let [d @ b'0'..=b'9'] = digit.as_bytes()
    {
        return Some(VK_NUMPAD0 + u16::from(*d - b'0'));
    }
    Some(match key.as_str() {
        "ctrl" | "control" => VK_CONTROL,
        "alt" => VK_MENU,
        "shift" => VK_SHIFT,
        "logo" | "win" | "super" | "meta" => VK_LWIN,
        "return" | "enter" => VK_RETURN,
        "escape" | "esc" => VK_ESCAPE,
        "backspace" | "back" => VK_BACK,
        "tab" => VK_TAB,
        "space" => VK_SPACE,
        "home" => VK_HOME,
        "end" => VK_END,
        "page_up" | "pageup" | "prior" => VK_PRIOR,
        "page_down" | "pagedown" | "next" => VK_NEXT,
        "left" | "arrowleft" => VK_LEFT,
        "right" | "arrowright" => VK_RIGHT,
        "up" | "arrowup" => VK_UP,
        "down" | "arrowdown" => VK_DOWN,
        "insert" => VK_INSERT,
        "delete" | "del" => VK_DELETE,
        "caps_lock" | "capslock" => VK_CAPITAL,
        "scroll_lock" | "scrolllock" => VK_SCROLL,
        "num_lock" | "numlock" => VK_NUMLOCK,
        "pause" => VK_PAUSE,
        "print" | "printscreen" => VK_SNAPSHOT,
        "menu" | "apps" => VK_APPS,
        "minus" => VK_OEM_MINUS,
        "equal" => VK_OEM_PLUS,
        "comma" => VK_OEM_COMMA,
        "period" => VK_OEM_PERIOD,
        "slash" => VK_OEM_2,
        "backslash" => VK_OEM_5,
        "grave" => VK_OEM_3,
        "apostrophe" => VK_OEM_7,
        "semicolon" => VK_OEM_1,
        "bracketleft" => VK_OEM_4,
        "bracketright" => VK_OEM_6,
        "kp_add" => VK_ADD,
        "kp_subtract" => VK_SUBTRACT,
        "kp_multiply" => VK_MULTIPLY,
        "kp_divide" => VK_DIVIDE,
        "kp_decimal" => VK_DECIMAL,
        "xf86audioplay" | "xf86audiopause" | "mediaplaypause" => VK_MEDIA_PLAY_PAUSE,
        "xf86audionext" | "medianexttrack" => VK_MEDIA_NEXT_TRACK,
        "xf86audioprev" | "mediaprevtrack" => VK_MEDIA_PREV_TRACK,
        "xf86audiostop" | "mediastop" => VK_MEDIA_STOP,
        "xf86audiomute" | "volumemute" => VK_VOLUME_MUTE,
        "xf86audioraisevolume" | "volumeup" => VK_VOLUME_UP,
        "xf86audiolowervolume" | "volumedown" => VK_VOLUME_DOWN,
        "xf86back" | "browserback" => VK_BROWSER_BACK,
        "xf86forward" | "browserforward" => VK_BROWSER_FORWARD,
        _ => return None,
    })
}

#[must_use]
pub fn key_is_down(code: u16) -> bool {
    // SAFETY: only the current high bit of the requested key is inspected.
    unsafe { GetAsyncKeyState(i32::from(code)) < 0 }
}

#[must_use]
pub fn modifiers_active() -> bool {
    [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN]
        .into_iter()
        .any(key_is_down)
}

/// Send an individual transition, reporting blocked events (such as UIPI).
pub fn key_event(code: u16, down: bool) -> bool {
    let mut flags = if down { 0 } else { KEYEVENTF_KEYUP };
    if matches!(
        code,
        VK_HOME
            | VK_END
            | VK_PRIOR
            | VK_NEXT
            | VK_LEFT
            | VK_RIGHT
            | VK_UP
            | VK_DOWN
            | VK_INSERT
            | VK_DELETE
            | VK_NUMLOCK
            | VK_SNAPSHOT
            | VK_APPS
            | VK_LWIN
            | VK_RWIN
            | VK_DIVIDE
            | VK_BROWSER_BACK..=VK_LAUNCH_APP2
    ) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    let event = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: code,
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    // SAFETY: one fully initialized keyboard INPUT with the ABI's byte size.
    unsafe { SendInput(1, &event, size_of::<INPUT>() as i32) == 1 }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn aliases_and_boundaries() {
        assert_eq!(virtual_key("A"), virtual_key("a"));
        assert_eq!(virtual_key("Ctrl"), Some(VK_CONTROL));
        assert_eq!(virtual_key("Alt"), Some(VK_MENU));
        assert_eq!(virtual_key("Space"), Some(VK_SPACE));
        assert_eq!(shifted_key("plus"), virtual_key("equal"));
        assert_eq!(virtual_key("Prior"), virtual_key("Page_Up"));
        assert_eq!(virtual_key("F24"), Some(VK_F24));
        assert_eq!(virtual_key("F25"), None);
        assert_eq!(virtual_key("F0"), None);
        assert_eq!(virtual_key("XF86AudioPlay"), Some(VK_MEDIA_PLAY_PAUSE));
        assert_eq!(virtual_key("Bogus"), None);
    }
}
