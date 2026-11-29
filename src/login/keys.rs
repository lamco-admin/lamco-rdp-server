//! Keyboard input for the login screen.
//!
//! RDP clients mostly send scancodes, which only become characters under a
//! keyboard layout. The client's layout (Client Core Data `keyboardLayout`)
//! is compiled into an XKB keymap so a password typed on a German or French
//! keyboard reaches PAM as the user typed it. Unicode events, which clients
//! use for IME input, are taken as-is.

#![expect(
    unsafe_code,
    reason = "xkbcommon's State wraps a raw pointer and is not Send; see KeyTranslator"
)]

use ironrdp_pdu::input::fast_path::SynchronizeFlags;
use ironrdp_server::KeyboardEvent;
use lamco_rdp_input::mapper::ScancodeMapper;
use tracing::{debug, warn};
use xkbcommon::xkb;

/// What a key press means to the login form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyAction {
    Text(String),
    Backspace,
    Submit,
    NextField,
    PreviousField,
    Cancel,
}

pub struct KeyTranslator {
    mapper: ScancodeMapper,
    state: Option<xkb::State>,
    // Unicode events carry UTF-16 code units; a surrogate pair arrives as two.
    pending_high_surrogate: Option<u16>,
}

// Evdev keycodes the form reacts to regardless of layout.
const KEY_ESC: u32 = 1;
const KEY_BACKSPACE: u32 = 14;
const KEY_TAB: u32 = 15;
const KEY_ENTER: u32 = 28;
const KEY_KPENTER: u32 = 96;
// XKB keycodes are evdev keycodes offset by 8.
const EVDEV_TO_XKB: u32 = 8;

// SAFETY: libxkbcommon objects have no thread affinity; they only must not
// be used from two threads at once, and their reference counts are not
// atomic. A KeyTranslator is the sole owner of its State (the Keymap handle
// from `new` is dropped there, leaving the State's reference as the only
// one) and is only reached through the login gate's Mutex, so it is used
// by one thread at a time.
unsafe impl Send for KeyTranslator {}

impl KeyTranslator {
    /// `layout` is an XKB layout name ("us", "de", ...).
    pub fn new(layout: &str) -> Self {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(
            &context,
            "evdev",
            "pc105",
            layout,
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        );
        if keymap.is_none() {
            warn!(
                "Login screen: no XKB keymap for layout {layout:?}; only Unicode input will type"
            );
        }
        Self {
            mapper: ScancodeMapper::new(),
            state: keymap.as_ref().map(xkb::State::new),
            pending_high_surrogate: None,
        }
    }

    pub fn translate(&mut self, event: &KeyboardEvent) -> Option<KeyAction> {
        match *event {
            KeyboardEvent::Pressed { code, extended } => self.key(code, extended, true),
            KeyboardEvent::Released { code, extended } => self.key(code, extended, false),
            KeyboardEvent::UnicodePressed(unit) => self.unicode(unit),
            KeyboardEvent::UnicodeReleased(_) => None,
            KeyboardEvent::Synchronize(flags) => {
                self.synchronize(flags);
                None
            }
        }
    }

    fn key(&mut self, code: u8, extended: bool, pressed: bool) -> Option<KeyAction> {
        let evdev = match self
            .mapper
            .translate_scancode(u32::from(code), extended, false)
        {
            Ok(evdev) => evdev,
            Err(e) => {
                debug!("Login screen: unmapped scancode {code:#04x} (extended {extended}): {e}");
                return None;
            }
        };
        let keycode = xkb::Keycode::new(evdev + EVDEV_TO_XKB);
        let state = self.state.as_mut()?;
        let direction = if pressed {
            xkb::KeyDirection::Down
        } else {
            xkb::KeyDirection::Up
        };
        // Read the symbol before updating, so a modifier's own press is
        // judged with the modifiers that were active when it went down.
        let text = pressed.then(|| state.key_get_utf8(keycode));
        let modifier = state.key_get_one_sym(keycode).is_modifier_key();
        let shift = state.mod_name_is_active(xkb::MOD_NAME_SHIFT, xkb::STATE_MODS_EFFECTIVE);
        state.update_key(keycode, direction);
        let text = text?;

        match evdev {
            KEY_ENTER | KEY_KPENTER => Some(KeyAction::Submit),
            KEY_BACKSPACE => Some(KeyAction::Backspace),
            KEY_TAB if shift => Some(KeyAction::PreviousField),
            KEY_TAB => Some(KeyAction::NextField),
            KEY_ESC => Some(KeyAction::Cancel),
            _ if !text.is_empty() && !text.chars().any(char::is_control) => {
                Some(KeyAction::Text(text))
            }
            _ => {
                if !modifier {
                    // Which key stays out of the log: in the password field
                    // it would give the password away.
                    debug!("Login screen: a key press produced no character");
                }
                None
            }
        }
    }

    fn unicode(&mut self, unit: u16) -> Option<KeyAction> {
        if (0xD800..0xDC00).contains(&unit) {
            self.pending_high_surrogate = Some(unit);
            return None;
        }
        let units: Vec<u16> = match self.pending_high_surrogate.take() {
            Some(high) if (0xDC00..0xE000).contains(&unit) => vec![high, unit],
            _ => vec![unit],
        };
        let text: String = char::decode_utf16(units).filter_map(Result::ok).collect();
        match text.as_str() {
            "\r" | "\n" => Some(KeyAction::Submit),
            "\u{8}" => Some(KeyAction::Backspace),
            "\t" => Some(KeyAction::NextField),
            "\u{1b}" => Some(KeyAction::Cancel),
            _ if !text.is_empty() && !text.chars().any(char::is_control) => {
                Some(KeyAction::Text(text))
            }
            _ => None,
        }
    }

    /// Apply the client's Caps Lock and Num Lock state, which it reports on
    /// connect and whenever its window regains focus.
    fn synchronize(&mut self, flags: SynchronizeFlags) {
        let Some(state) = self.state.as_mut() else {
            return;
        };
        let keymap = state.get_keymap();
        let mut locked: xkb::ModMask = 0;
        for (flag, name) in [
            (SynchronizeFlags::CAPS_LOCK, xkb::MOD_NAME_CAPS),
            (SynchronizeFlags::NUM_LOCK, xkb::MOD_NAME_NUM),
        ] {
            let index = keymap.mod_get_index(name);
            if flags.contains(flag) && index != xkb::MOD_INVALID {
                locked |= 1 << index;
            }
        }
        let depressed = state.serialize_mods(xkb::STATE_MODS_DEPRESSED);
        let latched = state.serialize_mods(xkb::STATE_MODS_LATCHED);
        state.update_mask(depressed, latched, locked, 0, 0, 0);
    }
}

/// XKB layout name for a client keyboard layout identifier (the low word of
/// a Windows locale id, MS-RDPBCGR 2.2.1.3.2 `keyboardLayout`).
pub fn xkb_layout_for_klid(klid: u32) -> &'static str {
    match klid & 0xFFFF {
        0x0809 => "gb",
        0x0407 | 0x0807 => "de",
        0x040c => "fr",
        0x080c => "be",
        0x100c => "ch",
        0x0410 => "it",
        0x040a | 0x0c0a => "es",
        0x0816 => "pt",
        0x0416 => "br",
        0x0413 => "nl",
        0x041d => "se",
        0x0414 => "no",
        0x0406 => "dk",
        0x040b => "fi",
        0x0415 => "pl",
        0x0405 => "cz",
        0x0419 => "ru",
        0x0411 => "jp",
        _ => "us",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(translator: &mut KeyTranslator, code: u8) -> Option<KeyAction> {
        let action = translator.translate(&KeyboardEvent::Pressed {
            code,
            extended: false,
        });
        translator.translate(&KeyboardEvent::Released {
            code,
            extended: false,
        });
        action
    }

    #[test]
    fn us_and_german_layouts_differ_where_the_keys_do() {
        let mut us = KeyTranslator::new("us");
        let mut de = KeyTranslator::new("de");
        if us.state.is_none() || de.state.is_none() {
            // No XKB data on this machine.
            return;
        }
        // Scancode 0x15 is Y on a US keyboard and Z on a German one.
        assert_eq!(press(&mut us, 0x15), Some(KeyAction::Text("y".into())));
        assert_eq!(press(&mut de, 0x15), Some(KeyAction::Text("z".into())));

        // Shift applies while held.
        us.translate(&KeyboardEvent::Pressed {
            code: 0x2a,
            extended: false,
        });
        assert_eq!(press(&mut us, 0x1e), Some(KeyAction::Text("A".into())));
        assert_eq!(press(&mut us, 0x0f), Some(KeyAction::PreviousField));
        us.translate(&KeyboardEvent::Released {
            code: 0x2a,
            extended: false,
        });
        assert_eq!(press(&mut us, 0x1e), Some(KeyAction::Text("a".into())));

        // Caps Lock from a Synchronize event.
        us.translate(&KeyboardEvent::Synchronize(SynchronizeFlags::CAPS_LOCK));
        assert_eq!(press(&mut us, 0x1e), Some(KeyAction::Text("A".into())));
    }

    #[test]
    fn keypad_digits_follow_num_lock() {
        let mut t = KeyTranslator::new("us");
        if t.state.is_none() {
            return;
        }
        // Scancode 0x4b is keypad 4.
        assert_eq!(press(&mut t, 0x4b), None);
        t.translate(&KeyboardEvent::Synchronize(SynchronizeFlags::NUM_LOCK));
        assert_eq!(press(&mut t, 0x4b), Some(KeyAction::Text("4".into())));
    }

    #[test]
    fn control_keys_become_form_actions() {
        let mut us = KeyTranslator::new("us");
        if us.state.is_none() {
            return;
        }
        assert_eq!(press(&mut us, 0x1c), Some(KeyAction::Submit));
        assert_eq!(press(&mut us, 0x0e), Some(KeyAction::Backspace));
        assert_eq!(press(&mut us, 0x0f), Some(KeyAction::NextField));
        assert_eq!(press(&mut us, 0x01), Some(KeyAction::Cancel));
    }

    #[test]
    fn unicode_events_type_directly_including_surrogate_pairs() {
        let mut t = KeyTranslator::new("us");
        assert_eq!(
            t.translate(&KeyboardEvent::UnicodePressed(0x00e9)),
            Some(KeyAction::Text("é".into()))
        );
        assert_eq!(t.translate(&KeyboardEvent::UnicodePressed(0xD83D)), None);
        assert_eq!(
            t.translate(&KeyboardEvent::UnicodePressed(0xDE00)),
            Some(KeyAction::Text("😀".into()))
        );
        assert_eq!(
            t.translate(&KeyboardEvent::UnicodePressed(0x000d)),
            Some(KeyAction::Submit)
        );
    }
}
