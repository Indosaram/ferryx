//! Terminal state carried across eviction so retained history renders coherently.
//!
//! Retention drops the oldest bytes, and those bytes may have been the ones that set the
//! current SGR attributes, DEC private modes, or charset. Replaying only the surviving tail
//! would render it with default state. The recorder folds evicted bytes into a compact
//! state and emits it as a prelude before the retained window.

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const MAX_CSI_PARAMETER_BYTES: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scan {
    Ground,
    Escape,
    Csi,
    String,
    StringEscape,
    Charset,
}

/// DEC private modes whose loss visibly corrupts a reconstructed pane.
const TRACKED_PRIVATE_MODES: [u16; 13] = [
    1, 7, 25, 47, 1000, 1002, 1003, 1004, 1005, 1006, 1047, 1049, 2004,
];

fn is_alt_screen_mode(mode: u16) -> bool {
    matches!(mode, 47 | 1047 | 1049)
}

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct TerminalStatePrelude {
    #[serde(default)]
    sgr: Vec<Vec<u8>>,
    #[serde(default)]
    private_modes: Vec<(u16, bool)>,
    #[serde(default)]
    utf8_charset: bool,
}

impl TerminalStatePrelude {
    pub fn is_empty(&self) -> bool {
        self.sgr.is_empty() && self.private_modes.is_empty() && !self.utf8_charset
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        if self.utf8_charset {
            out.extend_from_slice(b"\x1b%G");
        }
        // Switch screen buffer (47/1047/1049) first so screen-scoped modes such as DECAWM (?7l)
        // apply to the active screen rather than being set before the alternate screen switch.
        for &(mode, enabled) in &self.private_modes {
            if is_alt_screen_mode(mode) {
                out.extend_from_slice(b"\x1b[?");
                out.extend_from_slice(mode.to_string().as_bytes());
                out.push(if enabled { b'h' } else { b'l' });
            }
        }
        for &(mode, enabled) in &self.private_modes {
            if is_alt_screen_mode(mode) {
                continue;
            }
            out.extend_from_slice(b"\x1b[?");
            out.extend_from_slice(mode.to_string().as_bytes());
            out.push(if enabled { b'h' } else { b'l' });
        }
        if !self.sgr.is_empty() {
            out.extend_from_slice(b"\x1b[0m");
            for params in &self.sgr {
                out.extend_from_slice(b"\x1b[");
                out.extend_from_slice(params);
                out.push(b'm');
            }
        }
        out
    }
}

pub struct TerminalStateRecorder {
    scan: Scan,
    params: Vec<u8>,
    csi_ignored: bool,
    private: bool,
    /// Attributes in effect, each under the group a later one of its kind replaces.
    sgr: Vec<(u8, Vec<u8>)>,
    /// Buffers of attributes no longer in effect, reused by the next ones.
    spare: Vec<Vec<u8>>,
    private_modes: Vec<(u16, bool)>,
    utf8_charset: bool,
}

impl Default for TerminalStateRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalStateRecorder {
    pub fn new() -> Self {
        Self {
            scan: Scan::Ground,
            params: Vec::new(),
            csi_ignored: false,
            private: false,
            sgr: Vec::new(),
            spare: Vec::new(),
            private_modes: Vec::new(),
            utf8_charset: false,
        }
    }

    pub fn prelude(&self) -> TerminalStatePrelude {
        TerminalStatePrelude {
            sgr: self.sgr.iter().map(|(_, params)| params.clone()).collect(),
            private_modes: self.private_modes.clone(),
            utf8_charset: self.utf8_charset,
        }
    }

    pub fn clear(&mut self) {
        *self = Self::new();
    }

    /// Restore a previously exported prelude as this recorder's base state so an imported
    /// session rebuilds exactly the state its predecessor had accumulated across evictions.
    /// Future observes layer on top of it, matching a session that never left memory.
    pub fn restore(&mut self, prelude: TerminalStatePrelude) {
        self.scan = Scan::Ground;
        self.params.clear();
        self.csi_ignored = false;
        self.private = false;
        self.sgr = prelude
            .sgr
            .into_iter()
            .filter_map(|params| Some((leading_code(&params).and_then(sgr_group)?, params)))
            .collect();
        self.private_modes = prelude.private_modes;
        self.utf8_charset = prelude.utf8_charset;
    }

    pub fn observe(&mut self, bytes: &[u8]) {
        let mut index = 0;
        while index < bytes.len() {
            // Text and string bodies cannot change the state, so skip to the next byte that can.
            let skip = match self.scan {
                Scan::Ground => memchr::memchr(ESC, &bytes[index..]),
                Scan::String => memchr::memchr2(ESC, BEL, &bytes[index..]),
                _ => Some(0),
            };
            let Some(skip) = skip else {
                return;
            };
            let byte = bytes[index + skip];
            index += skip + 1;
            match self.scan {
                Scan::Ground => self.scan = Scan::Escape,
                Scan::Escape => match byte {
                    b'[' if self.observe_whole_csi(bytes, &mut index) => {}
                    b'[' => {
                        self.params.clear();
                        self.csi_ignored = false;
                        self.private = false;
                        self.scan = Scan::Csi;
                    }
                    b'_' | b'P' | b']' | b'^' | b'X' => self.scan = Scan::String,
                    b'%' => self.scan = Scan::Charset,
                    b'c' => {
                        let restart = Self::new();
                        self.sgr = restart.sgr;
                        self.private_modes = restart.private_modes;
                        self.utf8_charset = restart.utf8_charset;
                        self.scan = Scan::Ground;
                    }
                    ESC => {}
                    _ => self.scan = Scan::Ground,
                },
                Scan::Csi => {
                    if byte == b'?' && self.params.is_empty() && !self.private && !self.csi_ignored
                    {
                        self.private = true;
                    } else if byte.is_ascii_digit() || byte == b';' || byte == b':' {
                        if self.params.len() < MAX_CSI_PARAMETER_BYTES {
                            self.params.push(byte);
                        } else {
                            self.csi_ignored = true;
                        }
                    } else if (0x40..=0x7e).contains(&byte) {
                        if !self.csi_ignored {
                            self.dispatch_csi(byte);
                        }
                        self.scan = Scan::Ground;
                    } else if byte == ESC {
                        self.scan = Scan::Escape;
                    } else if (0x20..=0x3f).contains(&byte) {
                        // Private parameter prefixes (<, =, >, duplicate ?) and CSI intermediates
                        // (e.g. `\x1b[>4;2m` XTMODKEYS or `\x1b[?7$p`) are distinct sequences and
                        // must not dispatch to standard SGR or DECSET.
                        self.csi_ignored = true;
                    }
                }
                Scan::String => match byte {
                    ESC => self.scan = Scan::StringEscape,
                    BEL => self.scan = Scan::Ground,
                    _ => {}
                },
                Scan::StringEscape => {
                    self.scan = if byte == b'\\' {
                        Scan::Ground
                    } else {
                        Scan::String
                    };
                }
                Scan::Charset => {
                    if byte == b'G' {
                        self.utf8_charset = true;
                    }
                    self.scan = Scan::Ground;
                }
            }
        }
    }

    /// Applies a CSI sequence that is complete in `bytes` from `index` on, just past its `[`.
    /// Returns false, leaving everything untouched, when it is split across chunks or holds
    /// anything but plain parameters; the byte-wise scan handles those.
    fn observe_whole_csi(&mut self, bytes: &[u8], index: &mut usize) -> bool {
        let private = bytes.get(*index) == Some(&b'?');
        let start = *index + usize::from(private);
        let window = &bytes[start..bytes.len().min(start + MAX_CSI_PARAMETER_BYTES + 1)];
        let Some(len) = window
            .iter()
            .position(|byte| !matches!(byte, b'0'..=b'9' | b';' | b':'))
        else {
            return false;
        };
        let final_byte = window[len];
        if !(0x40..=0x7e).contains(&final_byte) {
            return false;
        }
        match (final_byte, private) {
            (b'm', false) => self.apply_sgr_params(&window[..len]),
            (b'h' | b'l', true) => {
                self.params.clear();
                self.params.extend_from_slice(&window[..len]);
                self.apply_private_mode(final_byte == b'h');
            }
            _ => {}
        }
        *index = start + len + 1;
        self.scan = Scan::Ground;
        true
    }

    fn dispatch_csi(&mut self, final_byte: u8) {
        match (final_byte, self.private) {
            (b'm', false) => self.apply_sgr(),
            (b'h', true) | (b'l', true) => self.apply_private_mode(final_byte == b'h'),
            _ => {}
        }
    }

    fn apply_sgr(&mut self) {
        let mut params = std::mem::take(&mut self.params);
        self.apply_sgr_params(&params);
        // Hand the buffer back so the next sequence does not allocate one.
        params.clear();
        self.params = params;
    }

    fn clear_sgr(&mut self) {
        self.spare
            .extend(self.sgr.drain(..).map(|(_, params)| params));
    }

    fn apply_sgr_params(&mut self, params: &[u8]) {
        // `\x1b[m` and `\x1b[0m` both reset, which makes every earlier attribute irrelevant.
        if params.iter().all(|byte| matches!(byte, b'0' | b';')) {
            self.clear_sgr();
            return;
        }
        let field_end = |start: usize| {
            memchr::memchr(b';', &params[start..]).map_or(params.len(), |offset| start + offset)
        };
        let mut start = 0;
        while start <= params.len() {
            let mut end = field_end(start);
            let field = &params[start..end];
            let code = leading_code(field).unwrap_or(0);
            if code == 0 {
                self.clear_sgr();
                start = end + 1;
                continue;
            }
            if matches!(code, 38 | 48 | 58) && !field.contains(&b':') && end < params.len() {
                let extra = match &params[end + 1..field_end(end + 1)] {
                    b"5" => 2,
                    b"2" => 4,
                    _ => 0,
                };
                for _ in 0..extra {
                    if end < params.len() {
                        end = field_end(end + 1);
                    }
                }
            }
            if let Some(group) = sgr_group(code) {
                let prior = self.sgr.iter().position(|(prior, _)| *prior == group);
                let mut entry = match prior {
                    Some(prior) => self.sgr.remove(prior).1,
                    None => self.spare.pop().unwrap_or_default(),
                };
                if code == 22 {
                    self.sgr.retain(|(_, prior)| prior != b"2");
                }
                entry.clear();
                entry.extend_from_slice(&params[start..end]);
                self.sgr.push((group, entry));
            }
            start = end + 1;
        }
    }

    fn apply_private_mode(&mut self, enabled: bool) {
        let params = std::mem::take(&mut self.params);
        for part in params.split(|b| *b == b';') {
            let Ok(text) = std::str::from_utf8(part) else {
                continue;
            };
            let Ok(mode) = text.parse::<u16>() else {
                continue;
            };
            if !TRACKED_PRIVATE_MODES.contains(&mode) {
                continue;
            }
            if is_alt_screen_mode(mode) {
                self.private_modes.retain(|(m, _)| !is_alt_screen_mode(*m));
                self.private_modes.push((mode, enabled));
            } else {
                match self.private_modes.iter_mut().find(|(m, _)| *m == mode) {
                    Some(entry) => entry.1 = enabled,
                    None => self.private_modes.push((mode, enabled)),
                }
            }
        }
    }
}

/// The number a parameter starts with, or `None` when it is empty or out of range.
fn leading_code(field: &[u8]) -> Option<u16> {
    let mut digits = field.iter().take_while(|byte| byte.is_ascii_digit());
    let first = u16::from(digits.next()? - b'0');
    digits.try_fold(first, |code, digit| {
        code.checked_mul(10)?.checked_add(u16::from(digit - b'0'))
    })
}

fn sgr_group(code: u16) -> Option<u8> {
    Some(match code {
        1 | 22 => 1,
        2 => 2,
        3 | 20 | 23 => 3,
        4 | 21 | 24 => 4,
        5 | 6 | 25 => 5,
        7 | 27 => 7,
        8 | 28 => 8,
        9 | 29 => 9,
        10..=19 => 10,
        30..=39 | 90..=97 => 30,
        40..=49 | 100..=107 => 40,
        51 | 52 | 54 => 51,
        53 | 55 => 53,
        58 | 59 => 58,
        60..=65 => 60,
        73..=75 => 73,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prelude_of(bytes: &[u8]) -> Vec<u8> {
        let mut recorder = TerminalStateRecorder::new();
        recorder.observe(bytes);
        recorder.prelude().encode()
    }

    #[test]
    fn evicted_sgr_attributes_are_restored_before_retained_history() {
        // Given: colour set in bytes that retention later evicts.
        let prelude = prelude_of(b"\x1b[1;38;5;196mred text");

        // Then: the prelude re-establishes that colour for the surviving tail.
        assert_eq!(prelude, b"\x1b[0m\x1b[1m\x1b[38;5;196m");
    }

    #[test]
    fn sgr_reset_discards_earlier_attributes() {
        assert!(prelude_of(b"\x1b[31m\x1b[0m").is_empty());
        assert!(prelude_of(b"\x1b[31m\x1b[m").is_empty());
    }

    #[test]
    fn repeated_color_changes_have_bounded_reconstruction_state() {
        let mut recorder = TerminalStateRecorder::new();
        recorder.observe(b"\x1b[1m");
        for value in 0..10000 {
            recorder.observe(format!("\x1b[38;5;{}m", value % 256).as_bytes());
        }
        let prelude = recorder.prelude().encode();
        assert!(
            prelude.len() < 128,
            "SGR history grew to {} bytes",
            prelude.len()
        );
        assert!(prelude.windows(4).any(|bytes| bytes == b"\x1b[1m"));
        assert!(prelude.windows(10).any(|bytes| bytes == b"\x1b[38;5;15m"));
    }

    #[test]
    fn oversized_csi_and_colon_sgr_cannot_expand_saved_state() {
        let mut recorder = TerminalStateRecorder::new();
        recorder.observe(b"\x1b[32m\x1b[38:");
        for _ in 0..1000 {
            recorder.observe(&[b'1'; 128]);
        }
        assert!(recorder.params.len() <= 1024);
        recorder.observe(b"m");
        assert_eq!(recorder.prelude().encode(), b"\x1b[0m\x1b[32m");
        recorder.observe(b"\x1b[34m");
        assert_eq!(recorder.prelude().encode(), b"\x1b[0m\x1b[34m");
    }

    #[test]
    fn tracked_private_modes_survive_eviction_with_latest_value() {
        // Given: bracketed paste and alt-screen toggled in evicted output.
        let prelude = prelude_of(b"\x1b[?2004h\x1b[?25l\x1b[?2004l\x1b[?2004h");

        // Then: each mode appears once, carrying its final state.
        assert_eq!(prelude, b"\x1b[?2004h\x1b[?25l");
    }

    #[test]
    fn untracked_modes_and_non_private_modes_are_ignored() {
        assert!(prelude_of(b"\x1b[?9999h\x1b[4h").is_empty());
    }

    #[test]
    fn utf8_charset_designation_is_preserved() {
        assert_eq!(prelude_of(b"\x1b%Gtext"), b"\x1b%G");
    }

    #[test]
    fn full_reset_clears_recorded_state() {
        assert!(prelude_of(b"\x1b[31m\x1b[?2004h\x1bc").is_empty());
    }

    #[test]
    fn sgr_inside_a_graphics_payload_is_not_recorded() {
        // Given: an escape-looking byte pattern inside an APC payload.
        let prelude = prelude_of(b"\x1b_Ga=T;AA\x1b[31mAA\x1b\\");

        // Then: string payloads are opaque, so no phantom attribute is restored.
        assert!(prelude.is_empty());
    }

    #[test]
    fn prelude_orders_charset_then_modes_then_attributes() {
        let prelude = prelude_of(b"\x1b%G\x1b[?7l\x1b[33m");
        let charset = prelude.windows(3).position(|w| w == b"\x1b%G").unwrap();
        let mode = prelude.windows(3).position(|w| w == b"\x1b[?").unwrap();
        let sgr = prelude.windows(4).position(|w| w == b"\x1b[0m").unwrap();
        assert!(charset < mode && mode < sgr);
    }

    #[test]
    fn state_does_not_depend_on_where_chunks_split() {
        let bytes: &[u8] = b"text\x1b[1;38;5;12mred\x1b[?2004h\x1b[4:3;48;2;1;2;3m\x1b[?25;1006l\
            \x1b[>4;2m\x1b[38;5m\x1b[22;2m\x1b[12;40H\x1b]0;title\x1b[0m\x07\x1b[ q\x1b[39mend";
        let whole = prelude_of(bytes);
        for split in 1..bytes.len() {
            let mut recorder = TerminalStateRecorder::new();
            recorder.observe(&bytes[..split]);
            recorder.observe(&bytes[split..]);
            assert_eq!(recorder.prelude().encode(), whole, "split at {split}");
        }
        let mut bytewise = TerminalStateRecorder::new();
        bytes.chunks(1).for_each(|byte| bytewise.observe(byte));
        assert_eq!(bytewise.prelude().encode(), whole);
    }

    #[test]
    fn alt_screen_mode_is_emitted_before_other_private_modes() {
        let prelude = prelude_of(b"\x1b[?7h\x1b[?1049h\x1b[?7l");
        assert_eq!(prelude, b"\x1b[?1049h\x1b[?7l");
    }

    #[test]
    fn alt_screen_modes_47_1047_1049_replace_each_other_and_emit_first() {
        assert_eq!(
            prelude_of(b"\x1b[?7h\x1b[?1047h\x1b[?7l"),
            b"\x1b[?1047h\x1b[?7l"
        );
        assert_eq!(
            prelude_of(b"\x1b[?7h\x1b[?47h\x1b[?7l"),
            b"\x1b[?47h\x1b[?7l"
        );
        assert_eq!(prelude_of(b"\x1b[?1049h\x1b[?47l"), b"\x1b[?47l");
        assert_eq!(prelude_of(b"\x1b[?47h\x1b[?1047l"), b"\x1b[?1047l");
        assert_eq!(prelude_of(b"\x1b[?1047h\x1b[?1049l"), b"\x1b[?1049l");
    }

    #[test]
    fn csi_with_prefix_or_intermediate_bytes_is_not_misparsed_as_sgr_or_decset() {
        assert!(prelude_of(b"\x1b[>4;2m\x1b[>4m\x1b[<1m\x1b[=1m\x1b[1$m\x1b[?7$l").is_empty());
        assert_eq!(
            prelude_of(b"\x1b[32m\x1b[>4;2m\x1b[?7l"),
            b"\x1b[?7l\x1b[0m\x1b[32m"
        );
    }
}
