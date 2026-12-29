//! Whether a session showed a file path: the evidence a Control device needs before the phone
//! may open a file outside the worktree. Only whole path tokens count, never a prefix or
//! substring of a longer one.
use crate::remote::worktree_file_read::{lexical, paths_equal};
use ferryx_foundation::preview_assets::percent_decoded;
use serde_json::Value;
use std::path::{Path, PathBuf};

const MAX_TOKEN_BYTES: usize = 4096;
const QUOTES: [char; 3] = ['"', '\'', '`'];

/// `~` and `~/…` name the host user's home.
pub fn expand_tilde(raw: &str, home: Option<&Path>) -> PathBuf {
    let Some(home) = home else {
        return PathBuf::from(raw);
    };
    if raw == "~" {
        return home.to_path_buf();
    }
    match raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        Some(rest) => home.join(rest),
        None => PathBuf::from(raw),
    }
}

/// The path one session is asked about, with what its relative mentions resolve against.
pub struct ShownPath {
    target: PathBuf,
    home: Option<PathBuf>,
    cwd: Option<PathBuf>,
}

impl ShownPath {
    /// `None` when `requested` cannot be made absolute.
    pub fn new(requested: &str, home: Option<&Path>, cwd: Option<&Path>) -> Option<Self> {
        let expanded = expand_tilde(requested, home);
        let target = if expanded.is_absolute() {
            expanded
        } else {
            cwd?.join(expanded)
        };
        Some(Self {
            target: lexical(&target),
            home: home.map(Path::to_path_buf),
            cwd: cwd.map(Path::to_path_buf),
        })
    }

    pub fn target(&self) -> &Path {
        &self.target
    }

    /// Plain or Markdown text: bare words, quoted and inline-code spans (which may hold
    /// spaces), Markdown link targets and `file://` URLs.
    pub fn in_text(&self, text: &str) -> bool {
        text.lines().any(|line| {
            line.split(|c: char| c.is_whitespace() || "<>|".contains(c))
                .any(|word| self.word(word))
                || QUOTES.iter().any(|quote| {
                    let mut spans = line.split(*quote);
                    spans.next();
                    let mut spans = spans.peekable();
                    while let Some(span) = spans.next() {
                        // The last piece has no closing quote, so it is not a delimited span.
                        if spans.peek().is_some() && self.token(span) {
                            return true;
                        }
                    }
                    false
                })
                || line.split("](").skip(1).any(|rest| {
                    let angled = rest
                        .strip_prefix('<')
                        .and_then(|rest| rest.split_once('>'))
                        .map(|(target, _)| target);
                    let mut depth = 0usize;
                    let end = rest.find(|c: char| match c {
                        '(' => {
                            depth += 1;
                            false
                        }
                        ')' if depth == 0 => true,
                        ')' => {
                            depth -= 1;
                            false
                        }
                        _ => false,
                    });
                    angled
                        .or_else(|| end.map(|end| &rest[..end]))
                        .is_some_and(|target| self.token(target))
                })
        })
    }

    /// Terminal output: escape sequences removed first, hyperlink targets kept.
    pub fn in_terminal(&self, bytes: &[u8]) -> bool {
        self.in_text(&plain_terminal_text(&String::from_utf8_lossy(bytes)))
    }

    /// Every string inside a transcript page, already JSON-decoded.
    pub fn in_json(&self, value: &Value) -> bool {
        match value {
            Value::String(text) => self.in_text(text),
            Value::Array(items) => items.iter().any(|item| self.in_json(item)),
            Value::Object(map) => map.values().any(|item| self.in_json(item)),
            _ => false,
        }
    }

    /// A word cut at whitespace, with the sentence punctuation and brackets around it removed.
    /// Brackets inside the word stay, so `app/(tabs)/a.ts` is never split into fragments.
    fn word(&self, word: &str) -> bool {
        let trimmed = word
            .trim_start_matches(['(', '[', '{', '*', '"', '\'', '`'])
            .trim_end_matches([
                ')', ']', '}', '*', ',', ';', '.', ':', '!', '?', '"', '\'', '`',
            ]);
        let assigned = trimmed.split_once('=').map(|(_, value)| value);
        self.token(word) || self.token(trimmed) || assigned.is_some_and(|value| self.token(value))
    }

    fn token(&self, token: &str) -> bool {
        let token = token.trim();
        if token.is_empty() || token.len() > MAX_TOKEN_BYTES {
            return false;
        }
        let (token, is_url) = match token.strip_prefix("file://") {
            Some(rest) => {
                let rest = rest.strip_prefix("localhost").unwrap_or(rest);
                // `file:///C:/x` keeps a slash in front of the drive letter.
                let drive = rest.as_bytes().get(2) == Some(&b':');
                (if drive { &rest[1..] } else { rest }, true)
            }
            None => (token, false),
        };
        let unfragmented = token
            .rsplit_once('#')
            .filter(|(_, fragment)| is_url || is_line_fragment(fragment))
            .map(|(path, _)| path);
        [Some(token), unfragmented]
            .into_iter()
            .flatten()
            .flat_map(|path| [path, strip_line_suffix(path)])
            .any(|path| {
                self.names_target(path)
                    || percent_decoded(path).is_some_and(|path| self.names_target(&path))
            })
    }

    fn names_target(&self, path: &str) -> bool {
        let expanded = expand_tilde(path, self.home.as_deref());
        let absolute = if expanded.is_absolute() {
            expanded
        } else {
            match &self.cwd {
                Some(cwd) => cwd.join(expanded),
                None => return false,
            }
        };
        paths_equal(&lexical(&absolute), &self.target)
    }
}

fn is_line_fragment(fragment: &str) -> bool {
    fragment.strip_prefix('L').is_some_and(|rest| {
        rest.starts_with(|c: char| c.is_ascii_digit())
            && rest
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, 'L' | 'C' | '-'))
    })
}

/// `a.rs:12` and `a.rs:12:3` name `a.rs`.
fn strip_line_suffix(token: &str) -> &str {
    let mut path = token;
    for _ in 0..2 {
        match path.rsplit_once(':') {
            Some((head, number))
                if !head.is_empty()
                    && !number.is_empty()
                    && number.bytes().all(|b| b.is_ascii_digit()) =>
            {
                path = head;
            }
            _ => break,
        }
    }
    path
}

/// Terminal bytes as the text a reader saw. A soft wrap is not in the byte stream, so a path
/// wrapped by the terminal stays whole; a cursor movement separates words; styling vanishes.
fn plain_terminal_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                Some('[') => {
                    let last = chars.find(|c| ('\u{40}'..='\u{7e}').contains(c));
                    if last.is_some_and(|c| "ABCDEFGHJKfd".contains(c)) {
                        out.push(' ');
                    }
                }
                Some(']') => {
                    let mut body = String::new();
                    while let Some(c) = chars.next() {
                        match c {
                            '\u{7}' => break,
                            '\u{1b}' => {
                                chars.next();
                                break;
                            }
                            c => body.push(c),
                        }
                    }
                    // OSC 8 `8;params;uri`: the link target is part of what was shown.
                    if let Some(uri) = body.strip_prefix("8;").and_then(|b| b.split_once(';')) {
                        if !uri.1.is_empty() {
                            out.push(' ');
                            out.push_str(uri.1);
                            out.push(' ');
                        }
                    }
                }
                // Character-set designations carry one more byte.
                Some('(' | ')' | '*' | '+' | '#') => {
                    chars.next();
                }
                _ => {}
            },
            '\n' | '\t' => out.push(c),
            '\r' => out.push('\n'),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}
