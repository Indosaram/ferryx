//! Cell-boundary matching, independent of the terminal FFI so it can be regression-tested.

/// Report the first and last cell index of every match that starts in the first `starts` cells.
pub(super) fn for_each_match(
    cells: &[String],
    starts: usize,
    normalized_query: &str,
    case_sensitive: bool,
    mut on_match: impl FnMut(usize, usize),
) {
    if normalized_query.is_empty() {
        return;
    }
    // Unicode lowercase can depend on the whole candidate (e.g. final sigma), so do not
    // lowercase individual cells or the entire row. Only ASCII has a bytewise fast path.
    let bytewise =
        case_sensitive || (normalized_query.is_ascii() && cells.iter().all(|cell| cell.is_ascii()));
    let query_first_ascii = normalized_query
        .as_bytes()
        .first()
        .copied()
        .filter(u8::is_ascii);
    let mut candidate = String::new();
    for start in 0..starts {
        if bytewise {
            let mut offset = 0;
            for (end, cell) in cells.iter().enumerate().skip(start) {
                let remaining = &normalized_query.as_bytes()[offset..];
                let bytes = cell.as_bytes();
                if bytes.len() > remaining.len() {
                    break;
                }
                let prefix = &remaining[..bytes.len()];
                let equal = if case_sensitive {
                    prefix == bytes
                } else {
                    prefix.eq_ignore_ascii_case(bytes)
                };
                // Once a cell differs, appending more cells cannot make this start match.
                if !equal {
                    break;
                }
                offset += bytes.len();
                if offset == normalized_query.len() {
                    on_match(start, end);
                    break;
                }
            }
        } else {
            // Exact ASCII-first-byte prefilter: ASCII bytes lowercase identically regardless
            // of following context, so a mismatch here can never match normalized_query.
            if let (Some(qf), Some(first)) = (query_first_ascii, cells.get(start)) {
                if first.is_ascii()
                    && !first.is_empty()
                    && first.as_bytes()[0].to_ascii_lowercase() != qf
                {
                    continue;
                }
            }
            candidate.clear();
            for (end, cell) in cells.iter().enumerate().skip(start) {
                candidate.push_str(cell);
                let normalized_candidate = candidate.to_lowercase();
                if normalized_candidate == normalized_query {
                    on_match(start, end);
                    break;
                }
                if normalized_candidate.len() >= normalized_query.len() {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(cells: &[&str], query: &str, sensitive: bool) -> Vec<(u16, u16, u16)> {
        let cells: Vec<_> = cells.iter().map(|s| s.to_string()).collect();
        let query = if sensitive {
            query.to_owned()
        } else {
            query.to_lowercase()
        };
        let mut matches = Vec::new();
        for_each_match(&cells, cells.len(), &query, sensitive, |start, end| {
            matches.push((7, start as u16, end as u16));
        });
        matches
    }

    #[test]
    fn matches_start_only_in_the_requested_cells_and_may_end_after_them() {
        let cells = ["a", "b", "a", "b"].map(str::to_string);
        for sensitive in [true, false] {
            let mut matches = Vec::new();
            for_each_match(&cells, 1, "ab", sensitive, |start, end| {
                matches.push((start, end));
            });
            assert_eq!(matches, vec![(0, 1)]);
        }
    }

    #[test]
    fn overlaps_and_case_preserve_column_bounds() {
        assert_eq!(
            find(&["a", "A", "a", "A"], "aa", false),
            vec![(7, 0, 1), (7, 1, 2), (7, 2, 3)]
        );
        assert_eq!(
            find(&["a", "A", "a", "A"], "aA", true),
            vec![(7, 0, 1), (7, 2, 3)]
        );
    }

    #[test]
    fn matches_only_whole_grapheme_cells() {
        assert_eq!(find(&["é", "e\u{301}", "界", " ", "👩‍💻"], "e", true), vec![]);
        assert_eq!(
            find(&["é", "e\u{301}", "界", " ", "👩‍💻"], "e\u{301}界 ", true),
            vec![(7, 1, 3)]
        );
        assert_eq!(find(&["ab", "c"], "b", true), vec![]);
        assert_eq!(find(&["ab", "c"], "a", true), vec![]);
    }

    #[test]
    fn empty_cells_and_queries_preserve_first_matching_end() {
        assert_eq!(
            find(&["", "a", "", "a"], "a", true),
            vec![(7, 0, 1), (7, 1, 1), (7, 2, 3), (7, 3, 3)]
        );
        assert!(find(&["a"], "", false).is_empty());
        assert!(find(&[], "a", true).is_empty());
        assert!(find(&["a"], "long query", false).is_empty());
    }

    #[test]
    fn unicode_lowercase_keeps_context_and_expansions() {
        assert_eq!(find(&["Ο", "Σ", "Α"], "ος", false), vec![(7, 0, 1)]);
        assert_eq!(find(&["Ο", "Σ", "Α"], "οσα", false), vec![(7, 0, 2)]);
        assert_eq!(find(&["İ", "x"], "i\u{307}", false), vec![(7, 0, 0)]);
        assert_eq!(find(&["K", "k"], "K", false), vec![(7, 0, 0), (7, 1, 1)]);
    }

    fn legacy(cells: &[String], query: &str, sensitive: bool) -> Vec<(u16, u16, u16)> {
        let mut matches = Vec::new();
        for start in 0..cells.len() {
            let mut candidate = String::new();
            for (end, cell) in cells.iter().enumerate().skip(start) {
                candidate.push_str(cell);
                let normalized = if sensitive {
                    candidate.clone()
                } else {
                    candidate.to_lowercase()
                };
                if normalized == query {
                    matches.push((7, start as u16, end as u16));
                    break;
                }
                if normalized.len() >= query.len() {
                    break;
                }
            }
        }
        matches
    }

    #[test]
    fn differential_against_original_for_mixed_cells() {
        let alphabet = [
            "",
            "a",
            "A",
            "ab",
            " ",
            "é",
            "e\u{301}",
            "Σ",
            "Ο",
            "İ",
            "界",
            "👩‍💻",
        ];
        for a in alphabet {
            for b in alphabet {
                for c in alphabet {
                    let cells = vec![a.to_owned(), b.to_owned(), c.to_owned()];
                    for query in [
                        a.to_owned(),
                        format!("{a}{b}"),
                        format!("{b}{c}"),
                        "missing".into(),
                    ] {
                        if query.is_empty() {
                            continue;
                        }
                        for sensitive in [true, false] {
                            let query = if sensitive {
                                query.clone()
                            } else {
                                query.to_lowercase()
                            };
                            let mut actual = Vec::new();
                            for_each_match(&cells, 3, &query, sensitive, |start, end| {
                                actual.push((7, start as u16, end as u16));
                            });
                            assert_eq!(
                                actual,
                                legacy(&cells, &query, sensitive),
                                "cells={cells:?}, query={query:?}, sensitive={sensitive}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn ascii_first_byte_prefilter_preserves_unicode_and_cjk() {
        assert_eq!(
            find(&["한", "글", "T", "o", "k", "e", "n", "🚀"], "token", false),
            vec![(7, 2, 6)]
        );
        assert_eq!(
            find(&["한", "글", "T", "o", "k", "e", "n"], "한글", false),
            vec![(7, 0, 1)]
        );
        assert_eq!(find(&["K", "e", "y"], "key", false), vec![(7, 0, 2)]);
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_search_matching_20k_unicode_rows() {
        let mut cells: Vec<String> = (0..195)
            .map(|i| ((b'a' + (i % 26) as u8) as char).to_string())
            .collect();
        cells.push("한".to_string());
        cells.extend(["t", "o", "k", "e"].into_iter().map(str::to_string));
        let query = "token";
        let start = std::time::Instant::now();
        let mut hits = 0usize;
        for _ in 0..20_000 {
            for_each_match(&cells, cells.len(), query, false, |_, _| hits += 1);
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        println!("10WH_BENCH search_matching_20k_unicode elapsed_ms={elapsed_ms:.2} hits={hits}");
    }
}
