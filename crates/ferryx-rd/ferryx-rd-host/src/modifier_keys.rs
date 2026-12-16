//! Side-aware modifier key state shared by every host injector.
//!
//! The wire carries modifier *bits*, plus the physical key (macOS key code) of
//! the modifier that changed on `FlagsChanged`. Collapsing that to bits loses
//! which side is held, so Right Alt (AltGr, the Korean Han/Eng key) turned into
//! Left Alt, releasing one Shift while the other was held left a key stuck, and
//! Caps Lock was held down instead of tapped. This tracker keeps the physical
//! keys and emits the presses and releases that move the host to the wire state.

use ferryx_rd_proto::Modifiers;

const CAPS_LOCK: u16 = 57;

/// `(modifier bit, left key, right key)` in macOS key codes.
const SIDES: [(Modifiers, u16, u16); 4] = [
    (Modifiers::SHIFT, 56, 60),
    (Modifiers::CONTROL, 59, 62),
    (Modifiers::OPTION, 58, 61),
    (Modifiers::COMMAND, 55, 54),
];

/// A physical key transition, in macOS key codes, for the platform to inject.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    Press(u16),
    Release(u16),
    /// Press then release: Caps Lock toggles on the press.
    Tap(u16),
}

fn modifier_bit(key_code: u16) -> Option<Modifiers> {
    SIDES
        .iter()
        .find(|(_, left, right)| key_code == *left || key_code == *right)
        .map(|(bit, _, _)| *bit)
}

/// Whether `key_code` is a modifier or Caps Lock, i.e. owned by this tracker.
pub fn is_modifier_key(key_code: u16) -> bool {
    key_code == CAPS_LOCK || modifier_bit(key_code).is_some()
}

#[derive(Debug, Default)]
pub struct ModifierKeys {
    held: Vec<u16>,
    caps_lock: bool,
}

impl ModifierKeys {
    /// Physical modifier key codes currently held (macOS key codes).
    pub fn held_keys(&self) -> &[u16] {
        &self.held
    }

    /// Whether any physical modifier key is currently held.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn has_held(&self) -> bool {
        !self.held.is_empty()
    }

    /// Modifier bits the host currently holds.
    #[cfg(test)]
    pub fn modifiers(&self) -> Modifiers {
        let mut modifiers = Modifiers::empty();
        for key in &self.held {
            if let Some(bit) = modifier_bit(*key) {
                modifiers |= bit;
            }
        }
        if self.caps_lock {
            modifiers |= Modifiers::CAPS_LOCK;
        }
        modifiers
    }

    /// `FlagsChanged` for `key_code`, whose resulting state is `target`.
    ///
    /// A known modifier key toggles that physical key (the wire sends one
    /// `FlagsChanged` per transition); its bit being absent from `target` is
    /// always a release. Other bits are then brought in line with `target`.
    pub fn flags_changed(&mut self, key_code: u16, target: Modifiers) -> Vec<KeyAction> {
        let mut actions = Vec::new();
        if key_code == CAPS_LOCK {
            actions.push(KeyAction::Tap(CAPS_LOCK));
            self.caps_lock = target.contains(Modifiers::CAPS_LOCK);
        } else if let Some(bit) = modifier_bit(key_code) {
            let held = self.held.contains(&key_code);
            if target.contains(bit) && !held {
                self.held.push(key_code);
                actions.push(KeyAction::Press(key_code));
            } else if held {
                self.held.retain(|key| *key != key_code);
                actions.push(KeyAction::Release(key_code));
            }
        }
        actions.extend(self.sync(target));
        actions
    }

    /// `KeyDown`/`KeyUp` for a modifier or Caps Lock, from clients that send
    /// modifiers as ordinary keys rather than `FlagsChanged`.
    pub fn key_changed(&mut self, key_code: u16, down: bool) -> Vec<KeyAction> {
        if key_code == CAPS_LOCK {
            if down {
                self.caps_lock = !self.caps_lock;
                return vec![KeyAction::Tap(CAPS_LOCK)];
            }
            return Vec::new();
        }
        let held = self.held.contains(&key_code);
        if down && !held {
            self.held.push(key_code);
            vec![KeyAction::Press(key_code)]
        } else if !down && held {
            self.held.retain(|key| *key != key_code);
            vec![KeyAction::Release(key_code)]
        } else {
            Vec::new()
        }
    }

    /// Presses or releases modifiers so the host matches `target`. A bit that
    /// is already satisfied by either side is left alone, so a held Right Alt
    /// is never swapped for Left Alt.
    pub fn sync(&mut self, target: Modifiers) -> Vec<KeyAction> {
        let mut actions = Vec::new();
        for (bit, left, right) in SIDES {
            let held = self.held.contains(&left) || self.held.contains(&right);
            if target.contains(bit) && !held {
                self.held.push(left);
                actions.push(KeyAction::Press(left));
            } else if !target.contains(bit) && held {
                for key in [left, right] {
                    if self.held.contains(&key) {
                        actions.push(KeyAction::Release(key));
                    }
                }
                self.held.retain(|key| *key != left && *key != right);
            }
        }
        let caps = target.contains(Modifiers::CAPS_LOCK);
        if caps != self.caps_lock {
            self.caps_lock = caps;
            actions.push(KeyAction::Tap(CAPS_LOCK));
        }
        actions
    }

    /// Releases every held modifier. Caps Lock is a toggle, not a hold, so its
    /// state is forgotten without tapping it.
    pub fn release_all(&mut self) -> Vec<KeyAction> {
        self.caps_lock = false;
        self.held.drain(..).map(KeyAction::Release).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn right_side_modifiers_keep_their_side() {
        let mut keys = ModifierKeys::default();
        assert_eq!(
            keys.flags_changed(61, Modifiers::OPTION),
            [KeyAction::Press(61)]
        );
        // A key typed while AltGr is held must not add a Left Alt.
        assert!(keys.sync(Modifiers::OPTION).is_empty());
        assert_eq!(
            keys.flags_changed(61, Modifiers::empty()),
            [KeyAction::Release(61)]
        );
    }

    #[test]
    fn releasing_one_shift_while_the_other_is_held() {
        let mut keys = ModifierKeys::default();
        keys.flags_changed(56, Modifiers::SHIFT);
        keys.flags_changed(60, Modifiers::SHIFT);
        // The bit stays set, but the left key itself was released.
        assert_eq!(
            keys.flags_changed(56, Modifiers::SHIFT),
            [KeyAction::Release(56)]
        );
        assert_eq!(keys.modifiers(), Modifiers::SHIFT);
        assert_eq!(
            keys.flags_changed(60, Modifiers::empty()),
            [KeyAction::Release(60)]
        );
        assert_eq!(keys.modifiers(), Modifiers::empty());
    }

    #[test]
    fn caps_lock_taps_and_reset_releases_every_side() {
        let mut keys = ModifierKeys::default();
        assert_eq!(
            keys.flags_changed(57, Modifiers::CAPS_LOCK),
            [KeyAction::Tap(57)]
        );
        assert!(keys.sync(Modifiers::CAPS_LOCK).is_empty());
        assert_eq!(
            keys.flags_changed(57, Modifiers::empty()),
            [KeyAction::Tap(57)]
        );
        keys.flags_changed(62, Modifiers::CONTROL);
        keys.flags_changed(54, Modifiers::CONTROL | Modifiers::COMMAND);
        let mut released = keys.release_all();
        released.sort_by_key(|action| match action {
            KeyAction::Press(key) | KeyAction::Release(key) | KeyAction::Tap(key) => *key,
        });
        assert_eq!(released, [KeyAction::Release(54), KeyAction::Release(62)]);
        assert!(keys.release_all().is_empty());
    }

    #[test]
    fn sync_presses_left_side_for_bits_without_a_key() {
        let mut keys = ModifierKeys::default();
        assert_eq!(
            keys.sync(Modifiers::CONTROL | Modifiers::SHIFT),
            [KeyAction::Press(56), KeyAction::Press(59)]
        );
        assert_eq!(
            keys.sync(Modifiers::empty()),
            [KeyAction::Release(56), KeyAction::Release(59)]
        );
        assert!(is_modifier_key(54) && is_modifier_key(57) && !is_modifier_key(0));
        assert_eq!(keys.key_changed(61, true), [KeyAction::Press(61)]);
        assert!(keys.key_changed(61, true).is_empty());
        assert_eq!(keys.key_changed(61, false), [KeyAction::Release(61)]);
        assert_eq!(keys.key_changed(57, true), [KeyAction::Tap(57)]);
        assert!(keys.key_changed(57, false).is_empty());
        assert_eq!(keys.modifiers(), Modifiers::CAPS_LOCK);
    }
}
