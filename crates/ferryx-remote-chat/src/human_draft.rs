//! RAM-only shadow input. Cells retain classification, never typed text, and have no serializer.
//! Escape is ambiguous in a byte stream: callers expire it after their escape timeout, or use
//! `observe_key_frame` for an explicit Escape key. No timer is needed by this model.

const CELL_LIMIT: usize = 16_384;
const SEQUENCE_LIMIT: usize = 4_096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftCell {
    Whitespace,
    NonWhitespace,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftUnknownReason {
    HistoryRecall,
    SequenceOverflow,
    CapacityExceeded,
    InvalidUtf8,
    UnsupportedSequence,
    IncompleteInput,
    /// A chat message was typed and whether it was submitted is unknown.
    UnconfirmedSend,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum DraftState {
    #[default]
    Empty,
    Editing,
    Unknown {
        reason: DraftUnknownReason,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftDisposition {
    Empty,
    HasDraft { non_ws_cells: usize },
    Unknown { reason: DraftUnknownReason },
}

#[derive(Debug, Default, Clone, Copy)]
enum Sequence {
    #[default]
    Ground,
    Escape,
    Csi {
        number: usize,
        count: usize,
        complex: bool,
    },
    Ss3,
    Absorb {
        count: usize,
        escape: bool,
        osc: bool,
    },
}

#[derive(Debug, Default)]
pub struct HumanDraft {
    cells: Vec<DraftCell>,
    cursor: usize,
    state: DraftState,
    bracketed_paste: bool,
    sequence: Sequence,
    // Only an incomplete scalar is accumulated; completed scalars are immediately classified.
    utf8_value: u32,
    utf8_min: u32,
    utf8_remaining: u8,
}

impl HumanDraft {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn disposition(&self) -> DraftDisposition {
        if let DraftState::Unknown { reason } = self.state {
            return DraftDisposition::Unknown { reason };
        }
        if self.utf8_remaining != 0 || !matches!(self.sequence, Sequence::Ground) {
            return DraftDisposition::Unknown {
                reason: DraftUnknownReason::IncompleteInput,
            };
        }
        let non_ws_cells = self
            .cells
            .iter()
            .filter(|cell| **cell != DraftCell::Whitespace)
            .count();
        if non_ws_cells == 0 {
            DraftDisposition::Empty
        } else {
            DraftDisposition::HasDraft { non_ws_cells }
        }
    }

    /// The input box may still hold a chat message whose submit was not confirmed.
    pub fn mark_unconfirmed_send(&mut self) {
        self.unknown(DraftUnknownReason::UnconfirmedSend);
    }

    pub fn expire_escape(&mut self) {
        if matches!(self.sequence, Sequence::Escape) {
            self.clear();
        }
    }

    pub fn observe_key_frame(&mut self, bytes: &[u8]) {
        if bytes == b"\x1b" {
            self.clear();
        } else {
            self.observe(bytes);
        }
    }

    pub fn observe(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.byte(byte);
        }
    }

    fn unknown(&mut self, reason: DraftUnknownReason) {
        // Unknown is sticky until a deliberate clearing key or operator override.
        if !matches!(self.state, DraftState::Unknown { .. }) {
            self.state = DraftState::Unknown { reason };
        }
        self.cells.clear();
        self.cursor = 0;
        self.utf8_value = 0;
        self.utf8_remaining = 0;
    }

    fn insert(&mut self, cell: DraftCell) {
        if matches!(self.state, DraftState::Unknown { .. }) {
            return;
        }
        if self.cells.len() == CELL_LIMIT {
            self.unknown(DraftUnknownReason::CapacityExceeded);
            return;
        }
        self.cells.insert(self.cursor, cell);
        self.cursor += 1;
        self.state = DraftState::Editing;
    }

    fn byte(&mut self, byte: u8) {
        match self.sequence {
            Sequence::Absorb { count, escape, osc } => {
                if (osc && byte == 7) || (escape && byte == b'\\') {
                    self.sequence = Sequence::Ground;
                } else if count == SEQUENCE_LIMIT {
                    self.sequence = Sequence::Ground;
                    self.unknown(DraftUnknownReason::SequenceOverflow);
                } else {
                    self.sequence = Sequence::Absorb {
                        count: count + 1,
                        escape: byte == 27,
                        osc,
                    };
                }
                return;
            }
            Sequence::Escape => {
                self.sequence = match byte {
                    b'[' => Sequence::Csi {
                        number: 0,
                        count: 0,
                        complex: false,
                    },
                    b'O' => Sequence::Ss3,
                    b']' | b'P' | b'_' => Sequence::Absorb {
                        count: 0,
                        escape: false,
                        osc: byte == b']',
                    },
                    _ if self.bracketed_paste => {
                        self.sequence = Sequence::Ground;
                        self.insert(DraftCell::Unknown);
                        self.byte(byte);
                        Sequence::Ground
                    }
                    _ => {
                        // A Meta/Alt chord (e.g. Alt+Backspace, Alt+b) edits the line in ways the
                        // shadow cannot model; only an explicit Escape frame or timeout clears.
                        self.unknown(DraftUnknownReason::UnsupportedSequence);
                        Sequence::Ground
                    }
                };
                return;
            }
            Sequence::Csi {
                number,
                count,
                complex,
            } => {
                if count == SEQUENCE_LIMIT {
                    self.sequence = Sequence::Ground;
                    self.unknown(DraftUnknownReason::SequenceOverflow);
                } else if byte.is_ascii_digit() {
                    self.sequence = Sequence::Csi {
                        number: number
                            .saturating_mul(10)
                            .saturating_add(usize::from(byte - b'0')),
                        count: count + 1,
                        complex,
                    };
                } else if (0x40..=0x7e).contains(&byte) {
                    self.sequence = Sequence::Ground;
                    self.key(byte, number, complex);
                } else {
                    self.sequence = Sequence::Csi {
                        number,
                        count: count + 1,
                        complex: true,
                    };
                }
                return;
            }
            Sequence::Ss3 => {
                self.sequence = Sequence::Ground;
                self.key(byte, 0, false);
                return;
            }
            Sequence::Ground => {}
        }

        if byte == 27 {
            self.sequence = Sequence::Escape;
            return;
        }
        if !self.bracketed_paste && matches!(byte, b'\r' | b'\n' | 3 | 4 | 21) {
            self.clear();
            return;
        }
        if self.utf8_remaining != 0 {
            if byte & 0xc0 == 0x80 {
                self.utf8_value = (self.utf8_value << 6) | u32::from(byte & 0x3f);
                self.utf8_remaining -= 1;
                if self.utf8_remaining == 0 {
                    let value = self.utf8_value;
                    self.utf8_value = 0;
                    if value < self.utf8_min {
                        self.unknown(DraftUnknownReason::InvalidUtf8);
                    } else if let Some(scalar) = char::from_u32(value) {
                        self.insert(if scalar.is_whitespace() {
                            DraftCell::Whitespace
                        } else {
                            DraftCell::NonWhitespace
                        });
                    } else {
                        self.unknown(DraftUnknownReason::InvalidUtf8);
                    }
                }
                return;
            }
            self.unknown(DraftUnknownReason::InvalidUtf8);
        }
        if self.bracketed_paste && byte < 0x80 {
            self.insert(if byte.is_ascii_whitespace() {
                DraftCell::Whitespace
            } else {
                DraftCell::NonWhitespace
            });
            return;
        }
        match byte {
            1 => self.cursor = 0,
            5 => self.cursor = self.cells.len(),
            8 | 127 => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                    self.cells.remove(self.cursor);
                }
            }
            b'\t' | b' '..=b'~' => self.insert(if byte.is_ascii_whitespace() {
                DraftCell::Whitespace
            } else {
                DraftCell::NonWhitespace
            }),
            0xc2..=0xdf => {
                self.utf8_value = u32::from(byte & 0x1f);
                self.utf8_min = 0x80;
                self.utf8_remaining = 1;
            }
            0xe0..=0xef => {
                self.utf8_value = u32::from(byte & 0x0f);
                self.utf8_min = 0x800;
                self.utf8_remaining = 2;
            }
            0xf0..=0xf4 => {
                self.utf8_value = u32::from(byte & 7);
                self.utf8_min = 0x10000;
                self.utf8_remaining = 3;
            }
            _ => self.unknown(DraftUnknownReason::InvalidUtf8),
        }
    }

    fn key(&mut self, key: u8, number: usize, complex: bool) {
        if key == b'~' && !complex && matches!(number, 200 | 201) {
            self.bracketed_paste = number == 200;
            return;
        }
        if self.bracketed_paste {
            self.insert(DraftCell::Unknown);
            return;
        }
        if complex {
            self.unknown(DraftUnknownReason::UnsupportedSequence);
            return;
        }
        let distance = number.max(1);
        match key {
            b'A' | b'B' => self.unknown(DraftUnknownReason::HistoryRecall),
            b'D' => self.cursor = self.cursor.saturating_sub(distance),
            b'C' => self.cursor = self.cursor.saturating_add(distance).min(self.cells.len()),
            b'H' => self.cursor = 0,
            b'F' => self.cursor = self.cells.len(),
            b'~' if number == 3 => {
                if self.cursor < self.cells.len() {
                    self.cells.remove(self.cursor);
                }
            }
            _ => self.unknown(DraftUnknownReason::UnsupportedSequence),
        }
    }
}

/// Borrowed chunks for Unix non-bracketed pastes exceeding 255 bytes. Keep writes at most
/// 240 bytes, matching the canonical-mode concern in daemon/server.rs's paste path (9046+).
/// Chunking preserves UTF-8 boundaries when possible and never copies the caller's text.
pub fn split_canonical_paste_chunks(bytes: &[u8], max_chunk: usize) -> Vec<&[u8]> {
    let limit = max_chunk.clamp(1, 240);
    let mut remaining = bytes;
    let mut chunks = Vec::new();
    while !remaining.is_empty() {
        let mut end = remaining.len().min(limit);
        while end < remaining.len() && end > 0 && remaining[end] & 0xc0 == 0x80 {
            end -= 1;
        }
        if end == 0 {
            end = remaining.len().min(limit);
        }
        chunks.push(&remaining[..end]);
        remaining = &remaining[end..];
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_tracks_cells_and_cursor() {
        for left in [b"\x1b[D".as_slice(), b"\x1bOD"] {
            let mut draft = HumanDraft::default();
            draft.observe(b"a b");
            draft.observe(left);
            draft.observe(b"\x7f\x1b[3~\x08");
            assert_eq!(draft.disposition(), DraftDisposition::Empty);
        }
        for home in [b"\x01".as_slice(), b"\x1b[H", b"\x1bOH"] {
            for end in [b"\x05".as_slice(), b"\x1b[F", b"\x1bOF"] {
                let mut draft = HumanDraft::default();
                draft.observe(b"ab");
                draft.observe(home);
                draft.observe(b"\x1b[3~");
                draft.observe(end);
                draft.observe(b"\x7f");
                assert_eq!(draft.disposition(), DraftDisposition::Empty);
            }
        }
        for right in [b"\x1b[C".as_slice(), b"\x1bOC"] {
            let mut draft = HumanDraft::default();
            draft.observe(b"ab\x01");
            draft.observe(right);
            draft.observe(b"\x08\x1b[3~");
            assert_eq!(draft.disposition(), DraftDisposition::Empty);
        }
    }

    #[test]
    fn clearing_keys_and_whitespace_release_draft() {
        for key in [b"\r".as_slice(), b"\n", b"\x03", b"\x04", b"\x15", b"\x1b"] {
            let mut draft = HumanDraft::default();
            draft.observe(b"text");
            draft.observe_key_frame(key);
            assert_eq!(draft.disposition(), DraftDisposition::Empty);
        }
        let mut draft = HumanDraft::default();
        draft.observe(b" \t ");
        assert_eq!(draft.disposition(), DraftDisposition::Empty);
        draft.observe(b"x\x1b");
        draft.expire_escape();
        assert_eq!(draft.disposition(), DraftDisposition::Empty);
    }

    #[test]
    fn paste_newlines_wait_for_outer_enter_and_markers_can_be_fragmented() {
        let mut draft = HumanDraft::default();
        for byte in b"\x1b[200~a\r\nb\x1b[201~" {
            draft.observe(&[*byte]);
        }
        assert_eq!(
            draft.disposition(),
            DraftDisposition::HasDraft { non_ws_cells: 2 }
        );
        draft.observe(b"\r");
        assert_eq!(draft.disposition(), DraftDisposition::Empty);
    }

    #[test]
    fn unicode_scalars_are_classified_across_input_frames() {
        let mut draft = HumanDraft::default();
        for byte in "\u{d55c}\u{ae00}\u{4e2d}\u{3000}".as_bytes() {
            draft.observe(&[*byte]);
        }
        assert_eq!(
            draft.disposition(),
            DraftDisposition::HasDraft { non_ws_cells: 3 }
        );
        draft.observe(b"\x7f\x7f\x7f\x7f");
        assert_eq!(draft.disposition(), DraftDisposition::Empty);
    }

    #[test]
    fn history_and_overflows_are_sticky_until_explicit_clear() {
        for key in [b"\x1b[A".as_slice(), b"\x1b[B", b"\x1bOA", b"\x1bOB"] {
            let mut draft = HumanDraft::default();
            draft.observe(key);
            draft.observe(b"x\x7f");
            assert_eq!(
                draft.disposition(),
                DraftDisposition::Unknown {
                    reason: DraftUnknownReason::HistoryRecall
                }
            );
            draft.clear();
            assert_eq!(draft.disposition(), DraftDisposition::Empty);
        }
        let mut draft = HumanDraft::default();
        draft.observe(&vec![b'x'; CELL_LIMIT + 1]);
        assert_eq!(
            draft.disposition(),
            DraftDisposition::Unknown {
                reason: DraftUnknownReason::CapacityExceeded
            }
        );
    }

    #[test]
    fn string_absorbers_are_bounded_and_do_not_retain_payloads() {
        for prefix in [b"\x1b]".as_slice(), b"\x1bP", b"\x1b_"] {
            let mut draft = HumanDraft::default();
            draft.observe(prefix);
            draft.observe(&vec![b'x'; 5 * 1024]);
            assert_eq!(
                draft.disposition(),
                DraftDisposition::Unknown {
                    reason: DraftUnknownReason::SequenceOverflow
                }
            );
            draft.observe(b"\r");
            assert_eq!(draft.disposition(), DraftDisposition::Empty);
        }
        for sequence in [
            b"\x1b]ignored\x07".as_slice(),
            b"\x1bPignored\x1b\\",
            b"\x1b_ignored\x1b\\",
        ] {
            let mut draft = HumanDraft::default();
            draft.observe(sequence);
            assert_eq!(draft.disposition(), DraftDisposition::Empty);
        }
    }

    #[test]
    fn invalid_or_partial_utf8_and_unknown_sequences_hold_injection() {
        for bytes in [
            b"\xe0\x80\x80".as_slice(),
            b"\xff",
            b"\xed\xa0\x80",
            b"\xf4\x90\x80\x80",
        ] {
            let mut draft = HumanDraft::default();
            draft.observe(bytes);
            assert_eq!(
                draft.disposition(),
                DraftDisposition::Unknown {
                    reason: DraftUnknownReason::InvalidUtf8
                }
            );
        }
        let mut draft = HumanDraft::default();
        draft.observe(b"\xe3");
        assert_eq!(
            draft.disposition(),
            DraftDisposition::Unknown {
                reason: DraftUnknownReason::IncompleteInput
            }
        );
        draft.clear();
        draft.observe(b"\x1b[1;5D");
        assert_eq!(
            draft.disposition(),
            DraftDisposition::Unknown {
                reason: DraftUnknownReason::UnsupportedSequence
            }
        );
    }

    #[test]
    fn meta_chords_hold_injection_instead_of_clearing() {
        let unsupported = DraftDisposition::Unknown {
            reason: DraftUnknownReason::UnsupportedSequence,
        };
        let mut draft = HumanDraft::default();
        draft.observe(b"hello world");
        draft.observe(b"\x1b\x7f");
        assert_eq!(draft.disposition(), unsupported);

        let mut draft = HumanDraft::default();
        draft.observe(b"hello");
        draft.observe(b"\x1bb");
        draft.observe(b"\x7f");
        assert_eq!(draft.disposition(), unsupported);

        let mut draft = HumanDraft::default();
        for byte in b"hello\x1bf" {
            draft.observe(&[*byte]);
        }
        assert_eq!(draft.disposition(), unsupported);
        draft.observe_key_frame(b"\x1b");
        assert_eq!(draft.disposition(), DraftDisposition::Empty);
    }

    #[test]
    fn canonical_chunks_are_bounded_without_losing_bytes() {
        let bytes = "\u{d55c}".repeat(200).into_bytes();
        let chunks = split_canonical_paste_chunks(&bytes, 240);
        assert!(chunks
            .iter()
            .all(|chunk| chunk.len() <= 240 && std::str::from_utf8(chunk).is_ok()));
        assert_eq!(chunks.concat(), bytes);
        assert!(split_canonical_paste_chunks(b"", 0).is_empty());
        assert_eq!(
            split_canonical_paste_chunks(b"ab", 0),
            vec![b"a".as_slice(), b"b".as_slice()]
        );
    }
}
