//! Terminal URL span detection for whole-URL selection gestures.
//!
//! Ghostty's word selection splits on `:`, `/` is kept, `?`/`#` are kept, so a
//! double click inside `https://example.com/a?b` only yields `//example.com/a?b`.
//! Terminals are expected to select the *entire* URL on double click, so the
//! selection layer asks this module for the URL span covering the clicked cell.
//!
//! The accepted shape follows `ui/src/lib/linkRouting.ts`, except next to Hangul, Han and
//! kana: Cmd+click opens the whole run, so a page such as `/wiki/C언어` stays reachable, while
//! a selection leaves out text attached to the URL, such as the particle in `/docs에서`.

use std::sync::LazyLock;

use regex::Regex;

/// Regex class body for scripts written without spaces between words and particles
/// (Hangul, CJK, kana, CJK punctuation, fullwidth forms).
pub(super) const WIDE_SCRIPT_CLASS: &str =
    r"\p{Hangul}\p{Han}\p{Hiragana}\p{Katakana}\x{3000}-\x{303F}\x{FF00}-\x{FFEF}";

/// Regex class body for CJK and fullwidth punctuation, which always ends a URL.
const WIDE_PUNCTUATION_CLASS: &str = concat!(
    r"\x{3001}-\x{3003}\x{3008}-\x{3011}\x{3014}-\x{301F}",
    r"\x{FF01}-\x{FF0F}\x{FF1A}-\x{FF20}\x{FF3B}-\x{FF40}\x{FF5B}-\x{FF65}",
);

/// Schemes that are detected in terminal output. Mirrors the UI link router plus
/// the common non-http schemes Ghostty highlights.
static URL_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    let tail = format!(r#"[^\s<>"'`|{WIDE_PUNCTUATION_CLASS}]+"#);
    Regex::new(&format!(
        r"(?i)(?:https?|ftp|file|ssh|git|gemini|gopher|ipfs|ipns)://{tail}|mailto:{tail}"
    ))
    .expect("terminal URL pattern is a valid regex")
});

static WIDE_SCRIPT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!("[{WIDE_SCRIPT_CLASS}]")).expect("wide-script pattern is a valid regex")
});

/// ASCII characters after which wide-script text is still part of the URL.
const WIDE_SCRIPT_LEADS: &str = "/=?&#%-_+~@:.";

/// A last path segment that is only a Korean particle or copula, as in `http://host/에서`.
static PARTICLE_SEGMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"/(?:에|에서|에는|에도|에서는|에서도|으로|로|로는|로도|은|는|이|가|을|를|의|와|과|도|만",
        r"|까지|부터|처럼|보다|라고|이고|이다|입니다)[.,;:!?)\]]*$",
    ))
    .expect("particle pattern is a valid regex")
});

/// Ends the URL before wide-script text attached to an ASCII word or closing mark, such as the
/// particle in `https://host/docs에서`, and before a particle that follows the last slash. Other
/// text after a URL delimiter (`/wiki/한국`) or after non-ASCII text stays, also inside a bracket
/// opened there (`/수도_(도시)`).
fn trim_attached_text(candidate: &str) -> &str {
    for wide in WIDE_SCRIPT.find_iter(candidate) {
        let before = &candidate[..wide.start()];
        let lead = before.strip_suffix(['(', '[']).unwrap_or(before);
        let in_url = lead
            .chars()
            .next_back()
            .is_some_and(|c| !c.is_ascii() || WIDE_SCRIPT_LEADS.contains(c));
        if !in_url {
            return lead;
        }
    }
    PARTICLE_SEGMENT
        .find(candidate)
        .map_or(candidate, |particle| &candidate[..=particle.start()])
}

/// Trailing characters that are almost always sentence punctuation rather than
/// part of the URL.
const TRAILING_PUNCTUATION: [char; 6] = ['.', ',', ';', ':', '!', '?'];

fn trim_trailing(candidate: &str) -> &str {
    let mut end = candidate.len();
    loop {
        let trimmed = &candidate[..end];
        let Some(last) = trimmed.chars().next_back() else {
            return trimmed;
        };

        let drop_last = if TRAILING_PUNCTUATION.contains(&last) {
            true
        } else if last == ')' {
            trimmed.matches('(').count() < trimmed.matches(')').count()
        } else if last == ']' {
            trimmed.matches('[').count() < trimmed.matches(']').count()
        } else {
            false
        };

        if !drop_last {
            return trimmed;
        }
        end -= last.len_utf8();
    }
}

/// Returns the character range `[start, end)` of the URL covering `char_index`,
/// or `None` when the clicked character is not inside a URL.
pub fn url_span_at(text: &str, char_index: usize) -> Option<(usize, usize)> {
    let mut from = 0;
    while let Some(candidate) = URL_PATTERN.find_at(text, from) {
        // Trimming never reaches into the scheme, so every round moves forward.
        let matched = trim_trailing(trim_attached_text(candidate.as_str()));
        // Trimmed text can hold the next URL: `https://a/x和https://b/y`.
        from = candidate.start() + matched.len();
        let start_char = text[..candidate.start()].chars().count();
        let end_char = start_char + matched.chars().count();
        if char_index >= start_char && char_index < end_char {
            return Some((start_char, end_char));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::url_span_at;

    fn span_text(line: &str, char_index: usize) -> Option<String> {
        let (start, end) = url_span_at(line, char_index)?;
        Some(line.chars().skip(start).take(end - start).collect())
    }

    #[test]
    fn url_span_covers_scheme_host_and_path_from_any_click_position() {
        let line = "Visit https://ferryx.dev/docs?tab=a#b now";
        let url = "https://ferryx.dev/docs?tab=a#b";
        let start = line.find(url).expect("url present");
        for offset in 0..url.chars().count() {
            assert_eq!(
                span_text(line, start + offset).as_deref(),
                Some(url),
                "click offset {offset} must resolve the whole URL"
            );
        }
    }

    #[test]
    fn url_span_is_none_outside_the_url() {
        let line = "Visit https://ferryx.dev/docs now";
        assert_eq!(span_text(line, 0), None);
        assert_eq!(span_text(line, line.chars().count() - 1), None);
    }

    #[test]
    fn url_span_drops_sentence_punctuation_and_unbalanced_brackets() {
        assert_eq!(
            span_text("see https://ferryx.dev/docs.", 10).as_deref(),
            Some("https://ferryx.dev/docs"),
        );
        assert_eq!(
            span_text("(https://ferryx.dev/docs)", 5).as_deref(),
            Some("https://ferryx.dev/docs"),
        );
        assert_eq!(
            span_text("see https://en.wikipedia.org/wiki/Rust_(game) ok", 10).as_deref(),
            Some("https://en.wikipedia.org/wiki/Rust_(game)"),
        );
    }

    #[test]
    fn url_span_stops_before_an_attached_particle() {
        let line = "https://ferryx.dev/docs에서 확인";
        assert_eq!(
            span_text(line, 10).as_deref(),
            Some("https://ferryx.dev/docs")
        );
        let particle = line.chars().position(|c| c == '에').expect("particle");
        assert_eq!(span_text(line, particle), None);
    }

    #[test]
    fn url_span_keeps_wide_script_that_belongs_to_the_url() {
        for url in [
            "https://ko.wikipedia.org/wiki/한국",
            "https://ko.wikipedia.org/wiki/분류:대한민국",
            "https://ko.wikipedia.org/wiki/수도_(도시)",
            "https://ja.wikipedia.org/wiki/サーバー",
            "https://ferryx.dev/search?q=서울+날씨&lang=ko",
            "https://www.한국.kr/소개",
        ] {
            let line = format!("{url} 확인");
            assert_eq!(span_text(&line, 10).as_deref(), Some(url));
        }
    }

    #[test]
    fn url_span_ends_before_attached_wide_script_and_punctuation() {
        for (line, url) in [
            ("http://localhost:3000입니다", "http://localhost:3000"),
            ("http://localhost:3000/에서", "http://localhost:3000/"),
            ("http://localhost:3000/입니다.", "http://localhost:3000/"),
            ("https://ferryx.dev/docs(참고)", "https://ferryx.dev/docs"),
            ("https://ferryx.dev/docs/，然后", "https://ferryx.dev/docs/"),
            ("(https://ferryx.dev/한국)는", "https://ferryx.dev/한국"),
        ] {
            assert_eq!(span_text(line, 10).as_deref(), Some(url));
        }
    }

    #[test]
    fn url_span_finds_a_url_joined_to_another_by_unspaced_text() {
        let line = "见https://a.com/x和https://b.com/y";
        assert_eq!(span_text(line, 3).as_deref(), Some("https://a.com/x"));
        assert_eq!(span_text(line, 16), None);
        assert_eq!(span_text(line, 20).as_deref(), Some("https://b.com/y"));
    }

    #[test]
    fn url_span_handles_non_http_schemes_and_char_indices_after_wide_text() {
        assert_eq!(
            span_text("run ssh://host.example/repo end", 8).as_deref(),
            Some("ssh://host.example/repo"),
        );
        let line = "한글 https://ferryx.dev/ko end";
        let click = line.chars().position(|c| c == 'f').expect("host char");
        assert_eq!(
            span_text(line, click).as_deref(),
            Some("https://ferryx.dev/ko")
        );
    }
}
