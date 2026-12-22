#![cfg_attr(not(windows), allow(dead_code))]

//! Bidirectional translation between Windows virtual keys / hardware scan codes and X11 KeySyms
//! (`u64`), plus Win32 mouse/gamepad wire-protocol polarity helpers.
//!
//! Compiled on all platforms so cross-OS input contracts can be unit-tested on both Linux and
//! Windows.

// Win32 Virtual-Key codes (subset used in bidirectional mapping)
pub const VK_BACK: u16 = 0x08;
pub const VK_TAB: u16 = 0x09;
pub const VK_CLEAR: u16 = 0x0C;
pub const VK_RETURN: u16 = 0x0D;
pub const VK_SHIFT: u16 = 0x10;
pub const VK_CONTROL: u16 = 0x11;
pub const VK_MENU: u16 = 0x12;
pub const VK_PAUSE: u16 = 0x13;
pub const VK_CAPITAL: u16 = 0x14;
pub const VK_ESCAPE: u16 = 0x1B;
pub const VK_SPACE: u16 = 0x20;
pub const VK_PRIOR: u16 = 0x21;
pub const VK_NEXT: u16 = 0x22;
pub const VK_END: u16 = 0x23;
pub const VK_HOME: u16 = 0x24;
pub const VK_LEFT: u16 = 0x25;
pub const VK_UP: u16 = 0x26;
pub const VK_RIGHT: u16 = 0x27;
pub const VK_DOWN: u16 = 0x28;
pub const VK_SELECT: u16 = 0x29;
pub const VK_PRINT: u16 = 0x2A;
pub const VK_EXECUTE: u16 = 0x2B;
pub const VK_SNAPSHOT: u16 = 0x2C;
pub const VK_INSERT: u16 = 0x2D;
pub const VK_DELETE: u16 = 0x2E;
pub const VK_HELP: u16 = 0x2F;
pub const VK_LWIN: u16 = 0x5B;
pub const VK_RWIN: u16 = 0x5C;
pub const VK_APPS: u16 = 0x5D;
pub const VK_NUMPAD0: u16 = 0x60;
pub const VK_NUMPAD9: u16 = 0x69;
pub const VK_MULTIPLY: u16 = 0x6A;
pub const VK_ADD: u16 = 0x6B;
pub const VK_SEPARATOR: u16 = 0x6C;
pub const VK_SUBTRACT: u16 = 0x6D;
pub const VK_DECIMAL: u16 = 0x6E;
pub const VK_DIVIDE: u16 = 0x6F;
pub const VK_F1: u16 = 0x70;
pub const VK_F12: u16 = 0x7B;
pub const VK_F24: u16 = 0x87;
pub const VK_NUMLOCK: u16 = 0x90;
pub const VK_SCROLL: u16 = 0x91;
pub const VK_LSHIFT: u16 = 0xA0;
pub const VK_RSHIFT: u16 = 0xA1;
pub const VK_LCONTROL: u16 = 0xA2;
pub const VK_RCONTROL: u16 = 0xA3;
pub const VK_LMENU: u16 = 0xA4;
pub const VK_RMENU: u16 = 0xA5;
pub const VK_VOLUME_MUTE: u16 = 0xAD;
pub const VK_VOLUME_DOWN: u16 = 0xAE;
pub const VK_VOLUME_UP: u16 = 0xAF;
pub const VK_MEDIA_NEXT_TRACK: u16 = 0xB0;
pub const VK_MEDIA_PREV_TRACK: u16 = 0xB1;
pub const VK_MEDIA_STOP: u16 = 0xB2;
pub const VK_MEDIA_PLAY_PAUSE: u16 = 0xB3;
pub const VK_OEM_1: u16 = 0xBA; // ;:
pub const VK_OEM_PLUS: u16 = 0xBB; // =+
pub const VK_OEM_COMMA: u16 = 0xBC; // ,<
pub const VK_OEM_MINUS: u16 = 0xBD; // -_
pub const VK_OEM_PERIOD: u16 = 0xBE; // .>
pub const VK_OEM_2: u16 = 0xBF; // /?
pub const VK_OEM_3: u16 = 0xC0; // `~
pub const VK_OEM_4: u16 = 0xDB; // [{
pub const VK_OEM_5: u16 = 0xDC; // \|
pub const VK_OEM_6: u16 = 0xDD; // ]}
pub const VK_OEM_7: u16 = 0xDE; // '"

/// Action emitted when injecting an X11 keysym into Win32 `SendInput`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Win32KeyAction {
    /// Hardware virtual-key + AT Set-1 scan code (+ extended flag).
    VkScan {
        vk: u16,
        scancode: u16,
        extended: bool,
    },
    /// Printable non-ASCII Unicode code unit injected via `KEYEVENTF_UNICODE`.
    Unicode(u16),
}

/// Convert a Win32 virtual key + scan code + modifier state (plus optional `ToUnicodeEx` char)
/// into the X11 KeySym expected by `iroh-view`'s protocol and `crate::hotkeys`.
///
/// When `ctrl_or_alt` is true, printable ASCII keys return their unshifted/lowercase keysym so
/// hotkeys (e.g. `Ctrl+Alt+Shift+F` -> `'f'`, `Ctrl+C` -> `'c'`) and remote shortcuts match X11
/// and Wayland viewers cleanly.
pub fn vk_to_keysym(
    vk: u16,
    scancode: u16,
    extended: bool,
    shift: bool,
    caps: bool,
    ctrl_or_alt: bool,
    unicode_char: Option<char>,
) -> u64 {
    // 1. Disambiguate left/right modifiers first.
    match vk {
        VK_LSHIFT => return 0xffe1,
        VK_RSHIFT => return 0xffe2,
        VK_SHIFT => return if scancode == 0x36 { 0xffe2 } else { 0xffe1 },
        VK_LCONTROL => return 0xffe3,
        VK_RCONTROL => return 0xffe4,
        VK_CONTROL => return if extended { 0xffe4 } else { 0xffe3 },
        VK_LMENU => return 0xffe9,
        VK_RMENU => return 0xffea,
        VK_MENU => return if extended { 0xffea } else { 0xffe9 },
        VK_LWIN => return 0xffeb,
        VK_RWIN => return 0xffec,
        VK_CAPITAL => return 0xffe5,
        VK_NUMLOCK => return 0xff7f,
        VK_SCROLL => return 0xff14,
        _ => {}
    }

    // 2. Non-printable navigation, function, editing, numpad, and media keys.
    match vk {
        VK_BACK => return 0xff08,
        VK_TAB => return if shift && !ctrl_or_alt { 0xfe20 } else { 0xff09 },
        VK_CLEAR => return 0xff0b,
        VK_RETURN => return if extended { 0xff8d } else { 0xff0d },
        VK_PAUSE => return 0xff13,
        VK_ESCAPE => return 0xff1b,
        VK_SPACE => return 0x0020,
        VK_PRIOR => return 0xff55,
        VK_NEXT => return 0xff56,
        VK_END => return 0xff57,
        VK_HOME => return 0xff50,
        VK_LEFT => return 0xff51,
        VK_UP => return 0xff52,
        VK_RIGHT => return 0xff53,
        VK_DOWN => return 0xff54,
        VK_SELECT => return 0xff60,
        VK_PRINT | VK_SNAPSHOT => return 0xff61,
        VK_EXECUTE => return 0xff62,
        VK_INSERT => return 0xff63,
        VK_DELETE => return 0xffff,
        VK_HELP => return 0xff6a,
        VK_APPS => return 0xff67,
        VK_NUMPAD0..=VK_NUMPAD9 => return 0xffb0 + u64::from(vk - VK_NUMPAD0),
        VK_MULTIPLY => return 0xffaa,
        VK_ADD => return 0xffab,
        VK_SEPARATOR => return 0xffac,
        VK_SUBTRACT => return 0xffad,
        VK_DECIMAL => return 0xffae,
        VK_DIVIDE => return 0xffaf,
        VK_F1..=VK_F24 => return 0xffbe + u64::from(vk - VK_F1),
        VK_VOLUME_MUTE => return 0x1008_ff12,
        VK_VOLUME_DOWN => return 0x1008_ff11,
        VK_VOLUME_UP => return 0x1008_ff13,
        VK_MEDIA_NEXT_TRACK => return 0x1008_ff17,
        VK_MEDIA_PREV_TRACK => return 0x1008_ff16,
        VK_MEDIA_STOP => return 0x1008_ff15,
        VK_MEDIA_PLAY_PAUSE => return 0x1008_ff14,
        _ => {}
    }

    // 3. Printable characters: when Ctrl/Alt is held, ToUnicodeEx returns control chars (0x01..0x1f)
    // or nothing; map standard ASCII VKs directly so Ctrl+C / Ctrl+Alt+Shift+F work reliably.
    if !ctrl_or_alt
        && let Some(ch) = unicode_char
        && !ch.is_control()
    {
        return unicode_char_to_keysym(ch);
    }

    // Standard US QWERTY fallback (used for Ctrl/Alt chords and when ToUnicodeEx yields nothing)
    match vk {
        0x41..=0x5A => {
            // 'A'..'Z'
            let upper = !ctrl_or_alt && (shift ^ caps);
            let base = if upper { vk } else { vk + 32 };
            u64::from(base)
        }
        0x30..=0x39 => {
            if !ctrl_or_alt && shift {
                const SHIFTED: [u8; 10] = [b')', b'!', b'@', b'#', b'$', b'%', b'^', b'&', b'*', b'('];
                u64::from(SHIFTED[(vk - 0x30) as usize])
            } else {
                u64::from(vk)
            }
        }
        VK_OEM_1 => u64::from(if !ctrl_or_alt && shift { b':' } else { b';' }),
        VK_OEM_PLUS => u64::from(if !ctrl_or_alt && shift { b'+' } else { b'=' }),
        VK_OEM_COMMA => u64::from(if !ctrl_or_alt && shift { b'<' } else { b',' }),
        VK_OEM_MINUS => u64::from(if !ctrl_or_alt && shift { b'_' } else { b'-' }),
        VK_OEM_PERIOD => u64::from(if !ctrl_or_alt && shift { b'>' } else { b'.' }),
        VK_OEM_2 => u64::from(if !ctrl_or_alt && shift { b'?' } else { b'/' }),
        VK_OEM_3 => u64::from(if !ctrl_or_alt && shift { b'~' } else { b'`' }),
        VK_OEM_4 => u64::from(if !ctrl_or_alt && shift { b'{' } else { b'[' }),
        VK_OEM_5 => u64::from(if !ctrl_or_alt && shift { b'|' } else { b'\\' }),
        VK_OEM_6 => u64::from(if !ctrl_or_alt && shift { b'}' } else { b']' }),
        VK_OEM_7 => u64::from(if !ctrl_or_alt && shift { b'"' } else { b'\'' }),
        _ => {
            if let Some(ch) = unicode_char
                && !ch.is_control()
            {
                unicode_char_to_keysym(ch)
            } else {
                0
            }
        }
    }
}

pub fn unicode_char_to_keysym(ch: char) -> u64 {
    let cp = ch as u32;
    if (0x20..=0x7e).contains(&cp) || (0xa0..=0xff).contains(&cp) {
        u64::from(cp)
    } else {
        0x0100_0000 | u64::from(cp)
    }
}

/// Convert an X11 KeySym (`u64`) received over the protocol into a Win32 `SendInput` action.
///
/// Uses AT Set-1 hardware scan codes for all standard US-layout keys, modifiers, function keys,
/// navigation keys, and numpad keys so games, shortcuts (`Ctrl+C`, `Alt+Tab`, `Win+R`), and
/// desktop apps all work identically to a physical keyboard. Non-ASCII Unicode keysyms fall back
/// to `Win32KeyAction::Unicode`.
pub fn keysym_to_win32(keysym: u64) -> Option<Win32KeyAction> {
    let scan = |vk: u16, scancode: u16, extended: bool| {
        Some(Win32KeyAction::VkScan {
            vk,
            scancode,
            extended,
        })
    };

    // Modifiers & special keys
    match keysym {
        0xffe1 => return scan(VK_LSHIFT, 0x2A, false),
        0xffe2 => return scan(VK_RSHIFT, 0x36, false),
        0xffe3 => return scan(VK_LCONTROL, 0x1D, false),
        0xffe4 => return scan(VK_RCONTROL, 0x1D, true),
        0xffe9 => return scan(VK_LMENU, 0x38, false),
        0xffea | 0xfe03 => return scan(VK_RMENU, 0x38, true), // Alt_R / ISO_Level3_Shift
        0xffeb => return scan(VK_LWIN, 0x5B, true),
        0xffec => return scan(VK_RWIN, 0x5C, true),
        0xffe5 => return scan(VK_CAPITAL, 0x3A, false),
        0xff7f => return scan(VK_NUMLOCK, 0x45, true),
        0xff14 => return scan(VK_SCROLL, 0x46, false),

        0xff08 => return scan(VK_BACK, 0x0E, false),
        0xff09 | 0xfe20 => return scan(VK_TAB, 0x0F, false),
        0xff0d => return scan(VK_RETURN, 0x1C, false),
        0xff8d => return scan(VK_RETURN, 0x1C, true), // KP_Enter
        0xff1b => return scan(VK_ESCAPE, 0x01, false),
        0xff13 => return scan(VK_PAUSE, 0x45, false),
        0xff61 => return scan(VK_SNAPSHOT, 0x37, true),
        0xff67 => return scan(VK_APPS, 0x5D, true),

        0xff50 => return scan(VK_HOME, 0x47, true),
        0xff51 => return scan(VK_LEFT, 0x4B, true),
        0xff52 => return scan(VK_UP, 0x48, true),
        0xff53 => return scan(VK_RIGHT, 0x4D, true),
        0xff54 => return scan(VK_DOWN, 0x50, true),
        0xff55 => return scan(VK_PRIOR, 0x49, true),
        0xff56 => return scan(VK_NEXT, 0x51, true),
        0xff57 => return scan(VK_END, 0x4F, true),
        0xff63 => return scan(VK_INSERT, 0x52, true),
        0xffff => return scan(VK_DELETE, 0x53, true),

        // Function keys F1..F12
        0xffbe => return scan(VK_F1, 0x3B, false),
        0xffbf => return scan(VK_F1 + 1, 0x3C, false),
        0xffc0 => return scan(VK_F1 + 2, 0x3D, false),
        0xffc1 => return scan(VK_F1 + 3, 0x3E, false),
        0xffc2 => return scan(VK_F1 + 4, 0x3F, false),
        0xffc3 => return scan(VK_F1 + 5, 0x40, false),
        0xffc4 => return scan(VK_F1 + 6, 0x41, false),
        0xffc5 => return scan(VK_F1 + 7, 0x42, false),
        0xffc6 => return scan(VK_F1 + 8, 0x43, false),
        0xffc7 => return scan(VK_F1 + 9, 0x44, false),
        0xffc8 => return scan(VK_F1 + 10, 0x57, false),
        0xffc9 => return scan(VK_F12, 0x58, false),
        0xffca..=0xffd5 => {
            let n = (keysym - 0xffbe) as u16;
            return scan(VK_F1 + n, 0, false);
        }

        // Numpad
        0xffb0 | 0xff9e => return scan(VK_NUMPAD0, 0x52, false),
        0xffb1 | 0xff9c => return scan(VK_NUMPAD0 + 1, 0x4F, false),
        0xffb2 | 0xff99 => return scan(VK_NUMPAD0 + 2, 0x50, false),
        0xffb3 | 0xff9b => return scan(VK_NUMPAD0 + 3, 0x51, false),
        0xffb4 | 0xff96 => return scan(VK_NUMPAD0 + 4, 0x4B, false),
        0xffb5 | 0xff9d => return scan(VK_NUMPAD0 + 5, 0x4C, false),
        0xffb6 | 0xff98 => return scan(VK_NUMPAD0 + 6, 0x4D, false),
        0xffb7 | 0xff95 => return scan(VK_NUMPAD0 + 7, 0x47, false),
        0xffb8 | 0xff97 => return scan(VK_NUMPAD0 + 8, 0x48, false),
        0xffb9 | 0xff9a => return scan(VK_NUMPAD0 + 9, 0x49, false),
        0xffaa => return scan(VK_MULTIPLY, 0x37, false),
        0xffab => return scan(VK_ADD, 0x4E, false),
        0xffad => return scan(VK_SUBTRACT, 0x4A, false),
        0xffae | 0xff9f => return scan(VK_DECIMAL, 0x53, false),
        0xffaf => return scan(VK_DIVIDE, 0x35, true),

        // Media keys
        0x1008_ff12 => return scan(VK_VOLUME_MUTE, 0x20, true),
        0x1008_ff11 => return scan(VK_VOLUME_DOWN, 0x2E, true),
        0x1008_ff13 => return scan(VK_VOLUME_UP, 0x30, true),
        0x1008_ff17 => return scan(VK_MEDIA_NEXT_TRACK, 0x19, true),
        0x1008_ff16 => return scan(VK_MEDIA_PREV_TRACK, 0x10, true),
        0x1008_ff15 => return scan(VK_MEDIA_STOP, 0x24, true),
        0x1008_ff14 => return scan(VK_MEDIA_PLAY_PAUSE, 0x22, true),
        _ => {}
    }

    // Printable ASCII -> hardware US-layout VK + AT Set-1 scan code
    if (0x20..=0x7e).contains(&keysym) {
        let ch = keysym as u8;
        let (vk, sc) = match ch {
            b' ' => (VK_SPACE, 0x39),
            b'a' | b'A' => (0x41, 0x1E),
            b'b' | b'B' => (0x42, 0x30),
            b'c' | b'C' => (0x43, 0x2E),
            b'd' | b'D' => (0x44, 0x20),
            b'e' | b'E' => (0x45, 0x12),
            b'f' | b'F' => (0x46, 0x21),
            b'g' | b'G' => (0x47, 0x22),
            b'h' | b'H' => (0x48, 0x23),
            b'i' | b'I' => (0x49, 0x17),
            b'j' | b'J' => (0x4A, 0x24),
            b'k' | b'K' => (0x4B, 0x25),
            b'l' | b'L' => (0x4C, 0x26),
            b'm' | b'M' => (0x4D, 0x32),
            b'n' | b'N' => (0x4E, 0x31),
            b'o' | b'O' => (0x4F, 0x18),
            b'p' | b'P' => (0x50, 0x19),
            b'q' | b'Q' => (0x51, 0x10),
            b'r' | b'R' => (0x52, 0x13),
            b's' | b'S' => (0x53, 0x1F),
            b't' | b'T' => (0x54, 0x14),
            b'u' | b'U' => (0x55, 0x16),
            b'v' | b'V' => (0x56, 0x2F),
            b'w' | b'W' => (0x57, 0x11),
            b'x' | b'X' => (0x58, 0x2D),
            b'y' | b'Y' => (0x59, 0x15),
            b'z' | b'Z' => (0x5A, 0x2C),
            b'1' | b'!' => (0x31, 0x02),
            b'2' | b'@' => (0x32, 0x03),
            b'3' | b'#' => (0x33, 0x04),
            b'4' | b'$' => (0x34, 0x05),
            b'5' | b'%' => (0x35, 0x06),
            b'6' | b'^' => (0x36, 0x07),
            b'7' | b'&' => (0x37, 0x08),
            b'8' | b'*' => (0x38, 0x09),
            b'9' | b'(' => (0x39, 0x0A),
            b'0' | b')' => (0x30, 0x0B),
            b'-' | b'_' => (VK_OEM_MINUS, 0x0C),
            b'=' | b'+' => (VK_OEM_PLUS, 0x0D),
            b'[' | b'{' => (VK_OEM_4, 0x1A),
            b']' | b'}' => (VK_OEM_6, 0x1B),
            b'\\' | b'|' => (VK_OEM_5, 0x2B),
            b';' | b':' => (VK_OEM_1, 0x27),
            b'\'' | b'"' => (VK_OEM_7, 0x28),
            b'`' | b'~' => (VK_OEM_3, 0x29),
            b',' | b'<' => (VK_OEM_COMMA, 0x33),
            b'.' | b'>' => (VK_OEM_PERIOD, 0x34),
            b'/' | b'?' => (VK_OEM_2, 0x35),
            _ => return None,
        };
        return scan(vk, sc, false);
    }

    // Latin-1 (0xa0..=0xff) or explicit X11 Unicode keysym (0x0100_0000 | codepoint)
    let cp = if (0xa0..=0xff).contains(&keysym) {
        keysym as u32
    } else if keysym >= 0x0100_0000 && keysym <= 0x0110_ffff {
        (keysym & 0x00ff_ffff) as u32
    } else {
        return None;
    };
    let ch = char::from_u32(cp)?;
    if ch as u32 <= 0xffff {
        Some(Win32KeyAction::Unicode(ch as u16))
    } else {
        None
    }
}

/// Invert Y axis between Windows XInput (`+32767 = UP`, `-32768 = DOWN`) and `iroh-view`'s
/// Linux/evdev wire convention (`-32768 = UP`, `+32767 = DOWN`).
#[inline]
pub fn invert_gamepad_y(v: i16) -> i16 {
    v.saturating_neg()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vk_keysym_roundtrip_core_keys() {
        let cases = [
            (0x41u16, 0x1Eu16, false, false, 0x61u64), // 'a'
            (0x5Au16, 0x2Cu16, false, false, 0x7au64), // 'z'
            (0x30u16, 0x0Bu16, false, false, 0x30u64), // '0'
            (VK_RETURN, 0x1C, false, false, 0xff0d),
            (VK_ESCAPE, 0x01, false, false, 0xff1b),
            (VK_TAB, 0x0F, false, false, 0xff09),
            (VK_BACK, 0x0E, false, false, 0xff08),
            (VK_SPACE, 0x39, false, false, 0x0020),
            (VK_LSHIFT, 0x2A, false, false, 0xffe1),
            (VK_RSHIFT, 0x36, false, false, 0xffe2),
            (VK_LCONTROL, 0x1D, false, false, 0xffe3),
            (VK_RCONTROL, 0x1D, true, false, 0xffe4),
            (VK_LMENU, 0x38, false, false, 0xffe9),
            (VK_RMENU, 0x38, true, false, 0xffea),
            (VK_LWIN, 0x5B, true, false, 0xffeb),
            (VK_RWIN, 0x5C, true, false, 0xffec),
            (VK_LEFT, 0x4B, true, false, 0xff51),
            (VK_UP, 0x48, true, false, 0xff52),
            (VK_RIGHT, 0x4D, true, false, 0xff53),
            (VK_DOWN, 0x50, true, false, 0xff54),
            (VK_HOME, 0x47, true, false, 0xff50),
            (VK_END, 0x4F, true, false, 0xff57),
            (VK_DELETE, 0x53, true, false, 0xffff),
            (VK_F1, 0x3B, false, false, 0xffbe),
            (VK_F12, 0x58, false, false, 0xffc9),
            (VK_SCROLL, 0x46, false, false, 0xff14),
        ];
        for (vk, sc, ext, shift, expected_sym) in cases {
            let sym = vk_to_keysym(vk, sc, ext, shift, false, false, None);
            assert_eq!(sym, expected_sym, "vk=0x{vk:x} sc=0x{sc:x} ext={ext}");
            let back = keysym_to_win32(sym).expect("roundtrip back to win32");
            assert_eq!(
                back,
                Win32KeyAction::VkScan {
                    vk,
                    scancode: sc,
                    extended: ext,
                },
                "sym=0x{sym:x}"
            );
        }
    }

    #[test]
    fn ctrl_alt_shift_chords_produce_lowercase_keysym_for_hotkeys() {
        // Ctrl+Alt+Shift+F must produce 'f' (0x66) so hotkeys.rs matches regardless of Shift.
        assert_eq!(vk_to_keysym(0x46, 0x21, false, true, false, true, Some('\x06')), b'f' as u64);
        assert_eq!(vk_to_keysym(VK_OEM_2, 0x35, false, true, false, true, None), b'/' as u64);
        assert_eq!(vk_to_keysym(0x31, 0x02, false, true, false, true, None), b'1' as u64);
    }

    #[test]
    fn unicode_keysym_roundtrip() {
        let sym = vk_to_keysym(0, 0, false, false, false, false, Some('€'));
        assert_eq!(sym, 0x0100_20ac);
        assert_eq!(keysym_to_win32(sym), Some(Win32KeyAction::Unicode('€' as u16)));
    }

    #[test]
    fn gamepad_y_inversion_preserves_zero_and_saturates_min() {
        for v in [-32767i16, -1234, 0, 1234, 32766, i16::MAX] {
            assert_eq!(invert_gamepad_y(invert_gamepad_y(v)), v);
        }
        assert_eq!(invert_gamepad_y(0), 0);
        assert_eq!(invert_gamepad_y(i16::MIN), i16::MAX);
        assert_eq!(invert_gamepad_y(i16::MAX), -32767);
    }
}
