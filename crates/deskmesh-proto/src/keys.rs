//! Physical key codes. On the wire every key is a USB HID usage from the
//! keyboard page (0x07), which names the key's position, not its character.
//! Each OS translates to and from its own codes here.
//!
//! Sources: USB HID Usage Tables (keyboard page), Microsoft's keyboard
//! scan code specification (scan code set 1) and Apple's virtual key codes.

/// HID usages DeskMesh refers to by name.
pub mod usage {
    pub const ESCAPE: u16 = 0x29;
    pub const SCROLL_LOCK: u16 = 0x47;
    pub const L: u16 = 0x0F;
    pub const CAPS_LOCK: u16 = 0x39;
    pub const LEFT_CTRL: u16 = 0xE0;
    pub const LEFT_SHIFT: u16 = 0xE1;
    pub const LEFT_ALT: u16 = 0xE2;
    pub const LEFT_META: u16 = 0xE3;
    pub const RIGHT_CTRL: u16 = 0xE4;
    pub const RIGHT_SHIFT: u16 = 0xE5;
    pub const RIGHT_ALT: u16 = 0xE6;
    pub const RIGHT_META: u16 = 0xE7;
}

pub fn is_modifier(usage: u16) -> bool {
    (usage::LEFT_CTRL..=usage::RIGHT_META).contains(&usage)
}

/// Swaps Ctrl and Cmd/Windows keys, so a Mac's ⌘C arrives as Ctrl+C on
/// Windows and the other way round.
pub fn swap_ctrl_meta(usage: u16) -> u16 {
    match usage {
        usage::LEFT_CTRL => usage::LEFT_META,
        usage::LEFT_META => usage::LEFT_CTRL,
        usage::RIGHT_CTRL => usage::RIGHT_META,
        usage::RIGHT_META => usage::RIGHT_CTRL,
        other => other,
    }
}

/// Windows codes are set-1 scan codes, with 0xE000 added for extended keys.
/// Keys without a usable scan code are sent as `0x1_0000 | virtual key`.
pub mod windows {
    /// A key Windows only reports by virtual key code.
    pub const VIRTUAL_ONLY: u32 = 0x1_0000;
    const VK_PAUSE: u32 = 0x13;

    pub fn to_hid(code: u32) -> Option<u16> {
        // Low-level hooks report Right Shift with the extended flag on some
        // systems; treat it like plain Right Shift.
        if code == 0xE036 {
            return Some(0xE5);
        }
        if code == VIRTUAL_ONLY | VK_PAUSE {
            return Some(0x48);
        }
        super::lookup_native(TABLE, code)
    }

    pub fn from_hid(usage: u16) -> Option<u32> {
        // Pause has no plain scan code (it is E1 1D 45), so it is sent by
        // virtual key.
        if usage == 0x48 {
            return Some(VIRTUAL_ONLY | VK_PAUSE);
        }
        super::lookup_usage(TABLE, usage)
    }

    /// (scan code, HID usage)
    #[rustfmt::skip]
    const TABLE: &[(u32, u16)] = &[
        (0x1E, 0x04), (0x30, 0x05), (0x2E, 0x06), (0x20, 0x07), (0x12, 0x08), (0x21, 0x09),
        (0x22, 0x0A), (0x23, 0x0B), (0x17, 0x0C), (0x24, 0x0D), (0x25, 0x0E), (0x26, 0x0F),
        (0x32, 0x10), (0x31, 0x11), (0x18, 0x12), (0x19, 0x13), (0x10, 0x14), (0x13, 0x15),
        (0x1F, 0x16), (0x14, 0x17), (0x16, 0x18), (0x2F, 0x19), (0x11, 0x1A), (0x2D, 0x1B),
        (0x15, 0x1C), (0x2C, 0x1D),
        // 1..9, 0
        (0x02, 0x1E), (0x03, 0x1F), (0x04, 0x20), (0x05, 0x21), (0x06, 0x22), (0x07, 0x23),
        (0x08, 0x24), (0x09, 0x25), (0x0A, 0x26), (0x0B, 0x27),
        // Enter, Esc, Backspace, Tab, Space, - = [ ] \ ; ' ` , . /
        (0x1C, 0x28), (0x01, 0x29), (0x0E, 0x2A), (0x0F, 0x2B), (0x39, 0x2C), (0x0C, 0x2D),
        (0x0D, 0x2E), (0x1A, 0x2F), (0x1B, 0x30), (0x2B, 0x31), (0x27, 0x33), (0x28, 0x34),
        (0x29, 0x35), (0x33, 0x36), (0x34, 0x37), (0x35, 0x38),
        // Caps Lock, F1..F12
        (0x3A, 0x39), (0x3B, 0x3A), (0x3C, 0x3B), (0x3D, 0x3C), (0x3E, 0x3D), (0x3F, 0x3E),
        (0x40, 0x3F), (0x41, 0x40), (0x42, 0x41), (0x43, 0x42), (0x44, 0x43), (0x57, 0x44),
        (0x58, 0x45),
        // Print Screen, Scroll Lock, Pause (as hooks report it)
        (0xE037, 0x46), (0x46, 0x47), (0x45, 0x48),
        // Insert, Home, Page Up, Delete, End, Page Down, Right, Left, Down, Up
        (0xE052, 0x49), (0xE047, 0x4A), (0xE049, 0x4B), (0xE053, 0x4C), (0xE04F, 0x4D),
        (0xE051, 0x4E), (0xE04D, 0x4F), (0xE04B, 0x50), (0xE050, 0x51), (0xE048, 0x52),
        // Num Lock (hooks report it as extended), keypad / * - + Enter
        (0xE045, 0x53), (0xE035, 0x54), (0x37, 0x55), (0x4A, 0x56), (0x4E, 0x57), (0xE01C, 0x58),
        // Keypad 1..9, 0, .
        (0x4F, 0x59), (0x50, 0x5A), (0x51, 0x5B), (0x4B, 0x5C), (0x4C, 0x5D), (0x4D, 0x5E),
        (0x47, 0x5F), (0x48, 0x60), (0x49, 0x61), (0x52, 0x62), (0x53, 0x63),
        // ISO extra key (\ next to left Shift), Menu, Power, keypad =
        (0x56, 0x64), (0xE05D, 0x65), (0xE05E, 0x66), (0x59, 0x67),
        // F13..F24
        (0x64, 0x68), (0x65, 0x69), (0x66, 0x6A), (0x67, 0x6B), (0x68, 0x6C), (0x69, 0x6D),
        (0x6A, 0x6E), (0x6B, 0x6F), (0x6C, 0x70), (0x6D, 0x71), (0x6E, 0x72), (0x76, 0x73),
        // Mute, Volume Up, Volume Down
        (0xE020, 0x7F), (0xE030, 0x80), (0xE02E, 0x81),
        // Keypad comma, Ro, Katakana/Hiragana, Yen, Henkan, Muhenkan
        (0x7E, 0x85), (0x73, 0x87), (0x70, 0x88), (0x7D, 0x89), (0x79, 0x8A), (0x7B, 0x8B),
        // Hangul/English, Hanja
        (0xE072, 0x90), (0xE071, 0x91),
        // Left Ctrl, Shift, Alt, Win; right Ctrl, Shift, Alt, Win
        (0x1D, 0xE0), (0x2A, 0xE1), (0x38, 0xE2), (0xE05B, 0xE3), (0xE01D, 0xE4), (0x36, 0xE5),
        (0xE038, 0xE6), (0xE05C, 0xE7),
    ];

    #[cfg(test)]
    pub(super) fn table() -> &'static [(u32, u16)] {
        TABLE
    }
}

/// macOS codes are virtual key codes (`kVK_*`).
pub mod mac {
    pub fn to_hid(code: u32) -> Option<u16> {
        super::lookup_native(TABLE, code)
    }

    pub fn from_hid(usage: u16) -> Option<u32> {
        super::lookup_usage(TABLE, usage)
    }

    /// (virtual key code, HID usage)
    #[rustfmt::skip]
    const TABLE: &[(u32, u16)] = &[
        (0x00, 0x04), (0x0B, 0x05), (0x08, 0x06), (0x02, 0x07), (0x0E, 0x08), (0x03, 0x09),
        (0x05, 0x0A), (0x04, 0x0B), (0x22, 0x0C), (0x26, 0x0D), (0x28, 0x0E), (0x25, 0x0F),
        (0x2E, 0x10), (0x2D, 0x11), (0x1F, 0x12), (0x23, 0x13), (0x0C, 0x14), (0x0F, 0x15),
        (0x01, 0x16), (0x11, 0x17), (0x20, 0x18), (0x09, 0x19), (0x0D, 0x1A), (0x07, 0x1B),
        (0x10, 0x1C), (0x06, 0x1D),
        // 1..9, 0
        (0x12, 0x1E), (0x13, 0x1F), (0x14, 0x20), (0x15, 0x21), (0x17, 0x22), (0x16, 0x23),
        (0x1A, 0x24), (0x1C, 0x25), (0x19, 0x26), (0x1D, 0x27),
        // Return, Esc, Delete (Backspace), Tab, Space, - = [ ] \ ; ' ` , . /
        (0x24, 0x28), (0x35, 0x29), (0x33, 0x2A), (0x30, 0x2B), (0x31, 0x2C), (0x1B, 0x2D),
        (0x18, 0x2E), (0x21, 0x2F), (0x1E, 0x30), (0x2A, 0x31), (0x29, 0x33), (0x27, 0x34),
        (0x32, 0x35), (0x2B, 0x36), (0x2F, 0x37), (0x2C, 0x38),
        // Caps Lock, F1..F12
        (0x39, 0x39), (0x7A, 0x3A), (0x78, 0x3B), (0x63, 0x3C), (0x76, 0x3D), (0x60, 0x3E),
        (0x61, 0x3F), (0x62, 0x40), (0x64, 0x41), (0x65, 0x42), (0x6D, 0x43), (0x67, 0x44),
        (0x6F, 0x45),
        // Help/Insert, Home, Page Up, Forward Delete, End, Page Down, Right, Left, Down, Up
        (0x72, 0x49), (0x73, 0x4A), (0x74, 0x4B), (0x75, 0x4C), (0x77, 0x4D), (0x79, 0x4E),
        (0x7C, 0x4F), (0x7B, 0x50), (0x7D, 0x51), (0x7E, 0x52),
        // Keypad Clear (Num Lock), / * - + Enter
        (0x47, 0x53), (0x4B, 0x54), (0x43, 0x55), (0x4E, 0x56), (0x45, 0x57), (0x4C, 0x58),
        // Keypad 1..9, 0, .
        (0x53, 0x59), (0x54, 0x5A), (0x55, 0x5B), (0x56, 0x5C), (0x57, 0x5D), (0x58, 0x5E),
        (0x59, 0x5F), (0x5B, 0x60), (0x5C, 0x61), (0x52, 0x62), (0x41, 0x63),
        // ISO section key, context menu, keypad =
        (0x0A, 0x64), (0x6E, 0x65), (0x51, 0x67),
        // F13..F20
        (0x69, 0x68), (0x6B, 0x69), (0x71, 0x6A), (0x6A, 0x6B), (0x40, 0x6C), (0x4F, 0x6D),
        (0x50, 0x6E), (0x5A, 0x6F),
        // Mute, Volume Up, Volume Down
        (0x4A, 0x7F), (0x48, 0x80), (0x49, 0x81),
        // JIS keypad comma, underscore (Ro), Yen, Kana, Eisu
        (0x5F, 0x85), (0x5E, 0x87), (0x5D, 0x89), (0x68, 0x90), (0x66, 0x91),
        // Left Control, Shift, Option, Command; right Control, Shift, Option, Command
        (0x3B, 0xE0), (0x38, 0xE1), (0x3A, 0xE2), (0x37, 0xE3), (0x3E, 0xE4), (0x3C, 0xE5),
        (0x3D, 0xE6), (0x36, 0xE7),
    ];

    #[cfg(test)]
    pub(super) fn table() -> &'static [(u32, u16)] {
        TABLE
    }
}

/// X11 keycodes, which are Linux input event codes plus 8.
pub mod linux {
    const X11_OFFSET: u32 = 8;

    pub fn to_hid(code: u32) -> Option<u16> {
        super::lookup_native(TABLE, code.checked_sub(X11_OFFSET)?)
    }

    pub fn from_hid(usage: u16) -> Option<u32> {
        super::lookup_usage(TABLE, usage).map(|code| code + X11_OFFSET)
    }

    /// (input event code, HID usage), from the Linux kernel's input event codes.
    #[rustfmt::skip]
    const TABLE: &[(u32, u16)] = &[
        // A..Z
        (30, 0x04), (48, 0x05), (46, 0x06), (32, 0x07), (18, 0x08), (33, 0x09),
        (34, 0x0A), (35, 0x0B), (23, 0x0C), (36, 0x0D), (37, 0x0E), (38, 0x0F),
        (50, 0x10), (49, 0x11), (24, 0x12), (25, 0x13), (16, 0x14), (19, 0x15),
        (31, 0x16), (20, 0x17), (22, 0x18), (47, 0x19), (17, 0x1A), (45, 0x1B),
        (21, 0x1C), (44, 0x1D),
        // 1..9, 0
        (2, 0x1E), (3, 0x1F), (4, 0x20), (5, 0x21), (6, 0x22), (7, 0x23),
        (8, 0x24), (9, 0x25), (10, 0x26), (11, 0x27),
        // Enter, Esc, Backspace, Tab, Space, - = [ ] \ ; ' ` , . /
        (28, 0x28), (1, 0x29), (14, 0x2A), (15, 0x2B), (57, 0x2C), (12, 0x2D),
        (13, 0x2E), (26, 0x2F), (27, 0x30), (43, 0x31), (39, 0x33), (40, 0x34),
        (41, 0x35), (51, 0x36), (52, 0x37), (53, 0x38),
        // Caps Lock, F1..F12
        (58, 0x39), (59, 0x3A), (60, 0x3B), (61, 0x3C), (62, 0x3D), (63, 0x3E),
        (64, 0x3F), (65, 0x40), (66, 0x41), (67, 0x42), (68, 0x43), (87, 0x44),
        (88, 0x45),
        // Print Screen, Scroll Lock, Pause, Insert, Home, Page Up, Delete, End,
        // Page Down, Right, Left, Down, Up
        (99, 0x46), (70, 0x47), (119, 0x48), (110, 0x49), (102, 0x4A), (104, 0x4B),
        (111, 0x4C), (107, 0x4D), (109, 0x4E), (106, 0x4F), (105, 0x50), (108, 0x51),
        (103, 0x52),
        // Num Lock, keypad / * - + Enter
        (69, 0x53), (98, 0x54), (55, 0x55), (74, 0x56), (78, 0x57), (96, 0x58),
        // Keypad 1..9, 0, .
        (79, 0x59), (80, 0x5A), (81, 0x5B), (75, 0x5C), (76, 0x5D), (77, 0x5E),
        (71, 0x5F), (72, 0x60), (73, 0x61), (82, 0x62), (83, 0x63),
        // ISO extra key, Menu, Power, keypad =
        (86, 0x64), (127, 0x65), (116, 0x66), (117, 0x67),
        // F13..F24
        (183, 0x68), (184, 0x69), (185, 0x6A), (186, 0x6B), (187, 0x6C), (188, 0x6D),
        (189, 0x6E), (190, 0x6F), (191, 0x70), (192, 0x71), (193, 0x72), (194, 0x73),
        // Mute, Volume Up, Volume Down
        (113, 0x7F), (115, 0x80), (114, 0x81),
        // Left Ctrl, Shift, Alt, Meta; right Ctrl, Shift, Alt, Meta
        (29, 0xE0), (42, 0xE1), (56, 0xE2), (125, 0xE3), (97, 0xE4), (54, 0xE5),
        (100, 0xE6), (126, 0xE7),
    ];

    #[cfg(test)]
    pub(super) fn table() -> &'static [(u32, u16)] {
        TABLE
    }
}

fn lookup_native(table: &[(u32, u16)], code: u32) -> Option<u16> {
    table
        .iter()
        .find(|(native, _)| *native == code)
        .map(|(_, usage)| *usage)
}

fn lookup_usage(table: &[(u32, u16)], usage: u16) -> Option<u32> {
    table
        .iter()
        .find(|(_, u)| *u == usage)
        .map(|(native, _)| *native)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn no_duplicates(table: &[(u32, u16)]) {
        let natives: HashSet<_> = table.iter().map(|(n, _)| n).collect();
        let usages: HashSet<_> = table.iter().map(|(_, u)| u).collect();
        assert_eq!(natives.len(), table.len(), "a native code appears twice");
        assert_eq!(usages.len(), table.len(), "a HID usage appears twice");
    }

    #[test]
    fn tables_have_no_duplicates() {
        no_duplicates(windows::table());
        no_duplicates(mac::table());
    }

    #[test]
    fn every_key_round_trips() {
        for &(code, usage) in windows::table() {
            assert_eq!(windows::to_hid(code), Some(usage));
            if usage != 0x48 {
                assert_eq!(windows::from_hid(usage), Some(code));
            }
        }
        for &(code, usage) in mac::table() {
            assert_eq!(mac::to_hid(code), Some(usage));
            assert_eq!(mac::from_hid(usage), Some(code));
        }
    }

    #[test]
    fn same_physical_keys_agree_across_systems() {
        // Letters, digits, punctuation and modifiers exist on both; each
        // must reach the other side as the same physical key.
        let shared: Vec<u16> = (0x04..=0x38)
            .filter(|u| *u != 0x32)
            .chain(0xE0..=0xE7)
            .collect();
        for usage in shared {
            let win = windows::from_hid(usage).expect("Windows has the key");
            let mac = mac::from_hid(usage).expect("Mac has the key");
            assert_eq!(
                windows::to_hid(win),
                mac::to_hid(mac),
                "usage 0x{usage:02X}"
            );
        }
    }

    #[test]
    fn known_keys() {
        // A, Left arrow, Left Shift, Command/Windows key
        assert_eq!(windows::to_hid(0x1E), Some(0x04));
        assert_eq!(mac::to_hid(0x00), Some(0x04));
        assert_eq!(windows::to_hid(0xE04B), mac::to_hid(123));
        assert_eq!(windows::to_hid(0x2A), mac::to_hid(56));
        assert_eq!(windows::to_hid(0xE05B), mac::to_hid(55));
        assert_eq!(windows::from_hid(0x48), Some(windows::VIRTUAL_ONLY | 0x13));
    }

    #[test]
    fn linux_table_has_no_duplicates_and_matches_the_others() {
        no_duplicates(linux::table());
        // X11 keycodes: A is 38, Left Shift 50, Left Meta 133, Esc 9.
        assert_eq!(linux::to_hid(38), mac::to_hid(0));
        assert_eq!(linux::to_hid(50), windows::to_hid(0x2A));
        assert_eq!(linux::to_hid(133), windows::to_hid(0xE05B));
        assert_eq!(linux::from_hid(usage::ESCAPE), Some(9));
        assert_eq!(linux::to_hid(3), None, "below the first keycode");
    }

    #[test]
    fn ctrl_and_meta_swap() {
        assert_eq!(swap_ctrl_meta(usage::LEFT_META), usage::LEFT_CTRL);
        assert_eq!(swap_ctrl_meta(usage::RIGHT_CTRL), usage::RIGHT_META);
        assert_eq!(swap_ctrl_meta(0x04), 0x04);
    }
}
