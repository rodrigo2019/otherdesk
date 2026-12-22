//! Windows scancodes ↔ USB HID usages, the key codes on the wire.
//!
//! A scancode names a physical key, not a character, so the computer that
//! receives it types with its own keyboard layout (ABNT2, US, …) just as if
//! that keyboard were plugged into it. Scancodes here are "set 1" as Windows
//! reports them, with `0xE000` added for keys sent with an `E0` prefix.
//! Usages are on the keyboard page (7) unless the high 16 bits name another
//! page: `0x000C_00CD` is play/pause on the consumer page.

/// Consumer-page usages: media keys the keyboard page doesn't have.
const CONSUMER: u32 = 0x000C_0000;

/// (scancode, usage)
const KEYS: &[(u16, u32)] = &[
    (0x01, 0x29), // Escape
    (0x02, 0x1E), // 1
    (0x03, 0x1F),
    (0x04, 0x20),
    (0x05, 0x21),
    (0x06, 0x22),
    (0x07, 0x23),
    (0x08, 0x24),
    (0x09, 0x25),
    (0x0A, 0x26), // 9
    (0x0B, 0x27), // 0
    (0x0C, 0x2D), // -
    (0x0D, 0x2E), // =
    (0x0E, 0x2A), // Backspace
    (0x0F, 0x2B), // Tab
    (0x10, 0x14), // Q
    (0x11, 0x1A), // W
    (0x12, 0x08), // E
    (0x13, 0x15), // R
    (0x14, 0x17), // T
    (0x15, 0x1C), // Y
    (0x16, 0x18), // U
    (0x17, 0x0C), // I
    (0x18, 0x12), // O
    (0x19, 0x13), // P
    (0x1A, 0x2F), // [  (´ on ABNT2)
    (0x1B, 0x30), // ]  ([ on ABNT2)
    (0x1C, 0x28), // Enter
    (0x1D, 0xE0), // Left Ctrl
    (0x1E, 0x04), // A
    (0x1F, 0x16), // S
    (0x20, 0x07), // D
    (0x21, 0x09), // F
    (0x22, 0x0A), // G
    (0x23, 0x0B), // H
    (0x24, 0x0D), // J
    (0x25, 0x0E), // K
    (0x26, 0x0F), // L
    (0x27, 0x33), // ;  (Ç on ABNT2)
    (0x28, 0x34), // '  (~ on ABNT2)
    (0x29, 0x35), // `  (' on ABNT2)
    (0x2A, 0xE1), // Left Shift
    (0x2B, 0x31), // \  (] on ABNT2)
    (0x2C, 0x1D), // Z
    (0x2D, 0x1B), // X
    (0x2E, 0x06), // C
    (0x2F, 0x19), // V
    (0x30, 0x05), // B
    (0x31, 0x11), // N
    (0x32, 0x10), // M
    (0x33, 0x36), // ,
    (0x34, 0x37), // .
    (0x35, 0x38), // /  (; on ABNT2)
    (0x36, 0xE5), // Right Shift
    (0x37, 0x55), // Keypad *
    (0x38, 0xE2), // Left Alt
    (0x39, 0x2C), // Space
    (0x3A, 0x39), // Caps Lock
    (0x3B, 0x3A), // F1
    (0x3C, 0x3B),
    (0x3D, 0x3C),
    (0x3E, 0x3D),
    (0x3F, 0x3E),
    (0x40, 0x3F),
    (0x41, 0x40),
    (0x42, 0x41),
    (0x43, 0x42),
    (0x44, 0x43), // F10
    (0x45, 0x48), // Pause (Windows reports it as 0x45; Num Lock is 0xE045)
    (0x46, 0x47), // Scroll Lock
    (0x47, 0x5F), // Keypad 7
    (0x48, 0x60), // Keypad 8
    (0x49, 0x61), // Keypad 9
    (0x4A, 0x56), // Keypad -
    (0x4B, 0x5C), // Keypad 4
    (0x4C, 0x5D), // Keypad 5
    (0x4D, 0x5E), // Keypad 6
    (0x4E, 0x57), // Keypad +
    (0x4F, 0x59), // Keypad 1
    (0x50, 0x5A), // Keypad 2
    (0x51, 0x5B), // Keypad 3
    (0x52, 0x62), // Keypad 0
    (0x53, 0x63), // Keypad .
    (0x56, 0x64), // The key left of Z on ISO keyboards (\ on ABNT2)
    (0x57, 0x44), // F11
    (0x58, 0x45), // F12
    (0x59, 0x67), // Keypad =
    (0x64, 0x68), // F13
    (0x65, 0x69),
    (0x66, 0x6A),
    (0x67, 0x6B),
    (0x68, 0x6C),
    (0x69, 0x6D),
    (0x6A, 0x6E),
    (0x6B, 0x6F),
    (0x6C, 0x70),
    (0x6D, 0x71),
    (0x6E, 0x72),              // F23
    (0x70, 0x88),              // Katakana/Hiragana
    (0x73, 0x87),              // The key right of . on ABNT2 (/ ?) and JIS (Ro)
    (0x76, 0x73),              // F24
    (0x79, 0x8A),              // Henkan
    (0x7B, 0x8B),              // Muhenkan
    (0x7D, 0x89),              // Yen
    (0x7E, 0x85),              // Keypad . on ABNT2 (the keypad comma usage)
    (0xE010, CONSUMER | 0xB6), // Previous track
    (0xE019, CONSUMER | 0xB5), // Next track
    (0xE01C, 0x58),            // Keypad Enter
    (0xE01D, 0xE4),            // Right Ctrl
    (0xE020, 0x7F),            // Mute
    (0xE022, CONSUMER | 0xCD), // Play/pause
    (0xE024, CONSUMER | 0xB7), // Stop
    (0xE02E, 0x81),            // Volume down
    (0xE030, 0x80),            // Volume up
    (0xE035, 0x54),            // Keypad /
    (0xE037, 0x46),            // Print Screen
    (0xE038, 0xE6),            // Right Alt (AltGr)
    (0xE045, 0x53),            // Num Lock
    (0xE047, 0x4A),            // Home
    (0xE048, 0x52),            // Up
    (0xE049, 0x4B),            // Page Up
    (0xE04B, 0x50),            // Left
    (0xE04D, 0x4F),            // Right
    (0xE04F, 0x4D),            // End
    (0xE050, 0x51),            // Down
    (0xE051, 0x4E),            // Page Down
    (0xE052, 0x49),            // Insert
    (0xE053, 0x4C),            // Delete
    (0xE05B, 0xE3),            // Left Windows
    (0xE05C, 0xE7),            // Right Windows
    (0xE05D, 0x65),            // Menu
];

pub(crate) fn usage_of(scancode: u16) -> Option<u32> {
    KEYS.iter().find(|&&(s, _)| s == scancode).map(|&(_, u)| u)
}

pub(crate) fn scancode_of(usage: u32) -> Option<u16> {
    KEYS.iter().find(|&&(_, u)| u == usage).map(|&(s, _)| s)
}

/// Usages Otherdesk itself looks at.
pub(crate) mod usage {
    pub const LEFT_CTRL: u32 = 0xE0;
    pub const RIGHT_CTRL: u32 = 0xE4;
    pub const LEFT_WIN: u32 = 0xE3;
    pub const RIGHT_WIN: u32 = 0xE7;
    pub const LEFT_ALT: u32 = 0xE2;
    pub const RIGHT_ALT: u32 = 0xE6;
    pub const LEFT_SHIFT: u32 = 0xE1;
    pub const RIGHT_SHIFT: u32 = 0xE5;
    pub const CAPS_LOCK: u32 = 0x39;
    pub const F8: u32 = 0x41;
    pub const LEFT: u32 = 0x50;
    pub const RIGHT: u32 = 0x4F;

    /// Ctrl, Shift, Alt or Win, or Caps Lock.
    pub fn is_modifier(usage: u32) -> bool {
        matches!(usage, LEFT_CTRL..=RIGHT_WIN | CAPS_LOCK)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_maps_both_ways_once() {
        for &(scan, usage) in KEYS {
            assert_eq!(usage_of(scan), Some(usage), "{scan:#x}");
            assert_eq!(scancode_of(usage), Some(scan), "{usage:#x}");
        }
    }

    #[test]
    fn letters_and_arrows() {
        assert_eq!(usage_of(0x1E), Some(0x04)); // A
        assert_eq!(usage_of(0x2C), Some(0x1D)); // Z
        assert_eq!(usage_of(0xE04B), Some(usage::LEFT));
        assert_eq!(usage_of(0xE05B), Some(usage::LEFT_WIN));
        assert_eq!(usage_of(0x4B), Some(0x5C), "keypad 4 is not Left");
    }
}
