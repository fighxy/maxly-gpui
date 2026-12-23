//! Query matching, snippet cutting and match highlighting for local search.

use std::ops::Range;

use gpui_kit::{FontWeight, HighlightStyle, Hsla, StyledText};

use crate::backend::{MessageRow, one_line};

/// Normalized query text used for case-insensitive local matching.
pub(crate) fn folded_query(query: &str) -> String {
    query.trim().to_lowercase()
}

/// Whether `text` contains an already folded (trimmed, lowercased) query. An empty
/// needle never matches, so whitespace-only input never selects everything.
pub(crate) fn contains_folded(text: &str, needle_lower: &str) -> bool {
    !needle_lower.is_empty() && text.to_lowercase().contains(needle_lower)
}

/// Text of a message that local search inspects: body text, or the media label
/// when the body is empty.
pub(crate) fn message_haystack(m: &MessageRow) -> String {
    if m.text.trim().is_empty() {
        m.preview()
    } else {
        m.text.clone()
    }
}

/// Byte ranges of `text` where `query` occurs, ignoring case and outer whitespace.
///
/// Lowercasing can change byte lengths (`İ` -> `i\u{307}`, `ẞ` -> `ß`), so match
/// offsets in the lowered string are mapped back to original character boundaries.
pub(crate) fn query_ranges(text: &str, query: &str) -> Vec<Range<usize>> {
    let needle = folded_query(query);
    if needle.is_empty() || text.is_empty() {
        return Vec::new();
    }

    let mut lower = String::new();
    let mut map = vec![0usize];
    for (orig_start, ch) in text.char_indices() {
        let orig_end = orig_start + ch.len_utf8();
        let piece: String = ch.to_lowercase().collect();
        let piece_start = lower.len();
        lower.push_str(&piece);
        map.resize(lower.len() + 1, orig_end);
        for (local_offset, _) in piece.char_indices().skip(1) {
            map[piece_start + local_offset] = orig_end;
        }
    }

    let mut ranges = Vec::new();
    let mut from = 0;
    while from < lower.len() {
        let Some(found) = lower[from..].find(&needle) else {
            break;
        };
        let l_start = from + found;
        let l_end = l_start + needle.len();
        let start = map[l_start];
        let end = map[l_end];
        if start < end && ranges.last().is_none_or(|r: &Range<usize>| r.end <= start) {
            ranges.push(start..end);
        }
        from = l_end;
    }
    ranges
}

/// `text` on one line, cut to at most `max` characters around the first match of `query`.
/// Ellipses count towards `max`; `max == 0` returns an empty string.
pub(crate) fn search_snippet(text: &str, query: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let line = one_line(text);
    let chars: Vec<char> = line.chars().collect();
    let total = chars.len();
    if total <= max {
        return line;
    }

    let match_char = query_ranges(&line, query)
        .first()
        .map(|r| line[..r.start].chars().count())
        .unwrap_or(0);

    if max <= 2 {
        let start = match_char
            .saturating_sub(max / 2)
            .min(total.saturating_sub(max));
        return chars[start..start + max].iter().collect();
    }

    let mut room = max;
    for _ in 0..4 {
        let start = match_char
            .saturating_sub(room / 3)
            .min(total.saturating_sub(room));
        let left = usize::from(start > 0);
        let right = usize::from(start + room < total);
        let next = max.saturating_sub(left + right).max(1);
        if next == room {
            let mut out = String::new();
            if left > 0 {
                out.push('…');
            }
            out.extend(chars[start..start + room].iter());
            if right > 0 {
                out.push('…');
            }
            return out;
        }
        room = next;
    }

    // Small budgets can alternate between a trailing ellipsis and one more char.
    // Prefer a deterministic window whose budget is already reserved.
    let room = max - 1;
    let start = match_char
        .saturating_sub(room / 3)
        .min(total.saturating_sub(room))
        .min(total - max + 1);
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(chars[start..start + room].iter());
    out
}

/// `text` with every occurrence of `query` highlighted in `bg`.
pub(crate) fn highlighted_text(text: &str, query: &str, bg: Hsla, color: Hsla) -> StyledText {
    let highlights: Vec<(Range<usize>, HighlightStyle)> = query_ranges(text, query)
        .into_iter()
        .map(|range| {
            (
                range,
                HighlightStyle {
                    color: Some(color),
                    font_weight: Some(FontWeight::BOLD),
                    background_color: Some(bg),
                    ..HighlightStyle::default()
                },
            )
        })
        .collect();
    StyledText::new(text.to_string()).with_highlights(highlights)
}

#[cfg(test)]
mod tests {
    use super::{contains_folded, folded_query, query_ranges, search_snippet};

    #[test]
    fn ranges_ignore_case_and_trim_query() {
        assert_eq!(
            query_ranges("Привет, ПРИВЕТ", " привет "),
            vec![0..12, 14..26]
        );
        assert!(query_ranges("abc", "   ").is_empty());
        assert!(query_ranges("abc", "").is_empty());
    }

    #[test]
    fn ranges_survive_lowercase_length_changes() {
        // 'ẞ' (3 bytes) lowercases to 'ß' (2 bytes): match on 'a' used to be dropped.
        assert_eq!(query_ranges("ẞa", "a"), vec![3..4]);
        assert_eq!(query_ranges("aẞ", "a"), vec![0..1]);
        // 'İ' (2 bytes) expands to three bytes: a following match maps back exactly.
        assert_eq!(query_ranges("İx", "x"), vec![2..3]);
        assert_eq!(query_ranges("İx", "i"), vec![0..2]);
    }

    #[test]
    fn snippet_never_exceeds_budget() {
        let text = "слово ".repeat(40);
        for max in 0..25 {
            let snippet = search_snippet(&text, "слово", max);
            assert!(
                snippet.chars().count() <= max,
                "max={max}, got {} chars: {snippet:?}",
                snippet.chars().count()
            );
        }
        assert_eq!(search_snippet("текст", "текст", 0), "");
        assert_eq!(search_snippet("коротко", "коротко", 20), "коротко");
    }

    #[test]
    fn snippet_finds_match_after_unicode_expansion() {
        let text = format!("{} цель", "ẞ".repeat(100));
        let snippet = search_snippet(&text, "ЦЕЛЬ", 24);
        assert!(snippet.chars().count() <= 24);
        assert!(snippet.contains("цель"));
    }

    #[test]
    fn contains_folded_rejects_empty_needles() {
        let needle = folded_query("  Анна ");
        assert!(contains_folded("анна иванова", &needle));
        assert!(!contains_folded("привет", &needle));
        assert!(!contains_folded("anything", ""));
    }
}
