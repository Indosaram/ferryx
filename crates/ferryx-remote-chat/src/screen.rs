//! Pure FNV-1a screen revision digest for reference chat snapshots.

use std::borrow::Cow;

/// FNV-1a 64-bit offset basis. The revision digest is hand-rolled so a screen revision stays
/// stable across processes, platforms and dependency upgrades; a randomised hasher would let
/// two identical screens disagree between two reads of the same pane.
const FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

/// FNV-1a 64-bit prime.
const FNV1A_PRIME: u64 = 0x0000_0100_0000_01b3;

/// The revision an answer names, so a stale card can be refused.
///
/// It changes whenever the visible screen content changes. The cursor is deliberately
/// **excluded**: a blinking cursor changes pixels without changing what the pane is asking, and
/// folding it in would let a blink invalidate a card the user is still reading. The same holds
/// for a spinner still turning above an open OmO dialog (a tool call waits for its permission
/// with its spinner running), so there every braille frame reads as one.
pub fn reference_screen_revision(cols: u16, rows: u16, text: &str) -> String {
    let spinner = |ch: char| ('\u{2800}'..='\u{28ff}').contains(&ch);
    let text = if text.contains(spinner) && crate::prompt_omo::omo_dialog_on_screen(text) {
        Cow::Owned(text.replace(spinner, "\u{28ff}"))
    } else {
        Cow::Borrowed(text)
    };
    let mut hash = FNV1A_OFFSET_BASIS;
    absorb_fnv1a(&mut hash, &cols.to_le_bytes());
    absorb_fnv1a(&mut hash, &rows.to_le_bytes());
    absorb_fnv1a(&mut hash, &(text.len() as u64).to_le_bytes());
    absorb_fnv1a(&mut hash, text.as_bytes());
    format!("v1-{hash:016x}")
}

fn absorb_fnv1a(hash: &mut u64, bytes: &[u8]) {
    for &byte in bytes {
        *hash ^= u64::from(byte);
        *hash = hash.wrapping_mul(FNV1A_PRIME);
    }
}
