//! Text measured as the terminal draws it: a Chinese or Japanese character takes two cells, a
//! combining one none.

use std::{cell::Cell, ops::Range};

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

thread_local! {
    // Kept at the measurement boundary so tests in dependent crates can detect callers that
    // accidentally remeasure prefixes. Disabled outside an explicitly measured test section.
    static MEASUREMENT_ENABLED: Cell<bool> = const { Cell::new(false) };
    static MEASUREMENT_WORK: Cell<usize> = const { Cell::new(0) };
    #[cfg(test)]
    static DISABLED_ACCOUNTING_PROBE: Cell<bool> = const { Cell::new(false) };
    #[cfg(test)]
    static DISABLED_ACCOUNTING_WORK: Cell<usize> = const { Cell::new(0) };
}

fn accounting_unit(work: &mut usize) {
    *work = work.saturating_add(1);
    #[cfg(test)]
    DISABLED_ACCOUNTING_PROBE.with(|enabled| {
        if enabled.get() {
            DISABLED_ACCOUNTING_WORK
                .with(|observed| observed.set(observed.get().saturating_add(1)));
        }
    });
}

fn text_accounting_units(text: &str) -> usize {
    let mut work = 1usize;
    for _ in UnicodeSegmentation::graphemes(text, true) {
        accounting_unit(&mut work);
    }
    work
}

fn count_measurement(units: impl FnOnce() -> usize) {
    MEASUREMENT_ENABLED.with(|enabled| {
        if enabled.get() {
            let units = units();
            MEASUREMENT_WORK.with(|work| work.set(work.get().saturating_add(units)));
        }
    });
}

fn measurement_enabled() -> bool {
    MEASUREMENT_ENABLED.with(Cell::get)
}

fn add_measurement(units: usize) {
    MEASUREMENT_WORK.with(|work| work.set(work.get().saturating_add(units)));
}

/// Start counting cell-measurement work on this thread. Intended for deterministic tests.
#[doc(hidden)]
pub fn begin_measurement_count() {
    MEASUREMENT_WORK.with(|work| work.set(0));
    MEASUREMENT_ENABLED.with(|enabled| enabled.set(true));
}

/// Stop counting and return cell-measurement work on this thread.
#[doc(hidden)]
pub fn end_measurement_count() -> usize {
    MEASUREMENT_ENABLED.with(|enabled| enabled.set(false));
    MEASUREMENT_WORK.with(Cell::get)
}

/// A grapheme cluster painted by [`fit`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PaintedCluster {
    /// The grapheme painted in the first cell of `cells`.
    pub text: String,
    /// Byte range in the input. `None` identifies the clipping ellipsis.
    pub source: Option<Range<usize>>,
    /// Cell range occupied by the cluster.
    pub cells: Range<usize>,
}

/// Text clipped exactly as ratatui paints grapheme clusters.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FittedText {
    pub text: String,
    pub clusters: Vec<PaintedCluster>,
    pub width: usize,
}

const BOUNDARY_SUBSTITUTE: &str = "\u{fffc}";

/// Fit `text` in `width` cells, clipping at grapheme boundaries and adding `…` when clipped.
///
/// Ratatui skips control-containing and zero-width graphemes. Such a source grapheme is represented
/// by a visible, one-cell substitute in the returned cluster map. Callers must paint `clusters`
/// individually at their recorded cell ranges; `text` is a convenient concatenation, not a promise
/// that re-segmenting it reproduces the map.
pub fn fit(text: &str, width: usize) -> FittedText {
    let counting = measurement_enabled();
    let mut measured = 0usize;
    let mut measure = |symbol: &str| {
        if counting {
            accounting_unit(&mut measured);
        }
        UnicodeWidthStr::width(symbol)
    };
    let mut fitted = FittedText {
        text: String::new(),
        clusters: Vec::new(),
        width: 0,
    };
    let mut clipped = false;
    for (start, original) in UnicodeSegmentation::grapheme_indices(text, true) {
        let original_width = measure(original);
        let symbol = if original.contains(char::is_control) || original_width == 0 {
            BOUNDARY_SUBSTITUTE
        } else {
            original
        };
        let cluster_width = if symbol == original {
            original_width
        } else {
            measure(symbol)
        };
        if fitted.width.saturating_add(cluster_width) > width {
            clipped = true;
            break;
        }
        let cell_start = fitted.width;
        fitted.text.push_str(symbol);
        fitted.width += cluster_width;
        fitted.clusters.push(PaintedCluster {
            text: symbol.to_owned(),
            source: Some(start..start + original.len()),
            cells: cell_start..fitted.width,
        });
    }
    if clipped {
        let ellipsis_width = measure("…");
        let budget = width.saturating_sub(ellipsis_width);
        while fitted.width > budget {
            let Some(cluster) = fitted.clusters.pop() else {
                break;
            };
            fitted.width = cluster.cells.start;
        }
        fitted.text.clear();
        for cluster in &fitted.clusters {
            fitted.text.push_str(&cluster.text);
        }
        if ellipsis_width <= width {
            let start = fitted.width;
            fitted.text.push('…');
            fitted.width += ellipsis_width;
            fitted.clusters.push(PaintedCluster {
                text: "…".into(),
                source: None,
                cells: start..fitted.width,
            });
        }
    }
    if counting {
        add_measurement(measured);
    }
    fitted
}

/// The cells `text` takes.
pub fn width(text: &str) -> usize {
    // Accounting is deliberately lazy: when disabled, this performs exactly the width traversal
    // that existed before SSH workbench instrumentation, with no segmentation pass.
    count_measurement(|| text_accounting_units(text));
    UnicodeWidthStr::width(text)
}

/// `text` cut to `width` cells, with `…` when cut.
pub fn cut(text: &str, width: usize) -> String {
    if self::width(text) <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let end = char_at(text, width - 1);
    format!("{}…", text.chars().take(end).collect::<String>())
}

/// `text` (one line) in rows of at most `width` cells, as char ranges; a character wider than that
/// has a row of its own. One empty row for an empty text.
pub fn rows(text: &str, width: usize) -> Vec<std::ops::Range<usize>> {
    if measurement_enabled() {
        let mut measured = 0usize;
        let mut rows = Vec::new();
        let (mut start, mut used, mut end) = (0, 0, 0);
        for c in text.chars() {
            accounting_unit(&mut measured);
            let w = c.width().unwrap_or(0);
            if used + w > width && end > start {
                rows.push(start..end);
                (start, used) = (end, 0);
            }
            used += w;
            end += 1;
        }
        rows.push(start..end);
        add_measurement(measured);
        return rows;
    }

    // Keep the disabled path byte-for-byte equivalent in shape to main's original loop: no
    // accounting variable or accounting operation is present in this scalar traversal.
    let mut rows = Vec::new();
    let (mut start, mut used, mut end) = (0, 0, 0);
    for c in text.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > width && end > start {
            rows.push(start..end);
            (start, used) = (end, 0);
        }
        used += w;
        end += 1;
    }
    rows.push(start..end);
    rows
}

/// The index of the character drawn at cell `column` of `text`; the number of characters when the
/// text ends before it. So many characters also fit in `column` cells.
pub fn char_at(text: &str, column: usize) -> usize {
    if measurement_enabled() {
        let mut measured = 0usize;
        let mut used = 0;
        let count = text
            .chars()
            .take_while(|c| {
                accounting_unit(&mut measured);
                used += c.width().unwrap_or(0);
                used <= column
            })
            .count();
        add_measurement(measured);
        return count;
    }

    // As in main, the disabled path only performs the character-width traversal.
    let mut used = 0;
    text.chars()
        .take_while(|c| {
            used += c.width().unwrap_or(0);
            used <= column
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_fit(text: &str, width: usize) -> FittedText {
        let fitted = fit(text, width);
        assert!(fitted.width <= width);
        for cluster in &fitted.clusters {
            assert!(cluster.cells.end <= width);
        }
        fitted
    }

    type ExpectedCluster<'a> = (&'a str, Option<Range<usize>>, Range<usize>);

    fn assert_cluster_map(
        text: &str,
        budget: usize,
        expected_text: &str,
        expected: &[ExpectedCluster<'_>],
    ) {
        let fitted = fit(text, budget);
        assert_eq!(fitted.text, expected_text, "concatenated text");
        assert_eq!(fitted.clusters.len(), expected.len(), "cluster count");

        let mut next_cell = 0;
        let mut summed_width = 0;
        for (index, (actual, (cluster_text, source, cells))) in
            fitted.clusters.iter().zip(expected).enumerate()
        {
            assert_eq!(&actual.text, cluster_text, "cluster {index} text");
            assert_eq!(&actual.source, source, "cluster {index} source");
            assert_eq!(
                actual.cells.start, cells.start,
                "cluster {index} cell start"
            );
            assert_eq!(actual.cells.end, cells.end, "cluster {index} cell end");
            assert_eq!(actual.cells.start, next_cell, "cluster {index} contiguity");
            summed_width += actual.cells.end - actual.cells.start;
            next_cell = actual.cells.end;
        }
        assert_eq!(summed_width, fitted.width, "cluster width sum");
        assert_eq!(next_cell, fitted.width, "cluster map end");
        assert!(fitted.width <= budget, "fitted width exceeds budget");
    }

    #[test]
    fn fit_returns_the_authoritative_cluster_map() {
        assert_cluster_map(
            "abc",
            3,
            "abc",
            &[
                ("a", Some(0..1), 0..1),
                ("b", Some(1..2), 1..2),
                ("c", Some(2..3), 2..3),
            ],
        );
        assert_cluster_map(
            "é界",
            3,
            "é界",
            &[("é", Some(0..2), 0..1), ("界", Some(2..5), 1..3)],
        );
        assert_cluster_map(
            "e\u{301}b",
            2,
            "e\u{301}b",
            &[("e\u{301}", Some(0..3), 0..1), ("b", Some(3..4), 1..2)],
        );
        assert_cluster_map(
            "a\tb",
            3,
            "a\u{fffc}b",
            &[
                ("a", Some(0..1), 0..1),
                ("\u{fffc}", Some(1..2), 1..2),
                ("b", Some(2..3), 2..3),
            ],
        );
        assert_cluster_map(
            "中文",
            3,
            "中…",
            &[("中", Some(0..3), 0..2), ("…", None, 2..3)],
        );
        assert_cluster_map("a", 0, "", &[]);
    }

    #[test]
    fn fit_matches_the_buffer_for_the_sequence_corpus() {
        for text in [
            "لالالالا",
            "❤\u{fe0f}❤\u{fe0f}",
            "👨‍👩‍👧‍👦",
            "👩\u{200d}\u{200b}💻",
            "\u{301}",
            "中文",
            "a\tb",
            "a\u{202e}b\u{2066}c",
        ] {
            let fitted = assert_fit(text, 64);
            assert!(!fitted.text.is_empty(), "{text:?}");
        }
    }

    #[test]
    fn fit_matches_ratatui_for_vs16() {
        assert_eq!(assert_fit("❤\u{fe0f}b", 3).text, "❤\u{fe0f}b");
        assert_eq!(assert_fit("❤\u{fe0f}b", 2).text, "…");
    }

    #[test]
    fn fit_matches_ratatui_for_zwj() {
        assert_eq!(assert_fit("👩‍💻x", 3).text, "👩‍💻x");
        assert_eq!(assert_fit("👩‍💻x", 2).text, "…");
    }

    #[test]
    fn fit_matches_ratatui_for_cjk() {
        assert_eq!(assert_fit("中文", 3).text, "中…");
    }

    #[test]
    fn fit_matches_ratatui_for_combining_sequences() {
        assert_eq!(assert_fit("e\u{301}b", 1).text, "…");
        assert_eq!(assert_fit("e\u{301}b", 2).text, "e\u{301}b");
    }

    #[test]
    fn fit_handles_ellipsis_edges() {
        assert_eq!(assert_fit("abc", 1).text, "…");
        assert_eq!(assert_fit("abc", 0).text, "");
        assert_eq!(assert_fit("a", 1).text, "a");
    }

    #[test]
    fn fit_only_counts_widths_while_measurement_is_enabled() {
        // The control needs a substitute, and the next cluster forces an ellipsis.
        let text = "\t界";
        DISABLED_ACCOUNTING_WORK.with(|work| work.set(0));
        DISABLED_ACCOUNTING_PROBE.with(|enabled| enabled.set(true));
        let disabled = fit(text, 1);
        DISABLED_ACCOUNTING_PROBE.with(|enabled| enabled.set(false));
        assert_eq!(DISABLED_ACCOUNTING_WORK.with(Cell::get), 0);

        begin_measurement_count();
        let enabled = fit(text, 1);
        let measured = end_measurement_count();
        assert_eq!(enabled, disabled);
        assert_eq!(measured, 4);
    }

    #[test]
    fn disabled_scalar_paths_do_no_accounting_work() {
        DISABLED_ACCOUNTING_WORK.with(|work| work.set(0));
        DISABLED_ACCOUNTING_PROBE.with(|enabled| enabled.set(true));

        assert_eq!(width("a界e\u{301}"), 4);
        assert_eq!(rows("a界e\u{301}", 2), [0..1, 1..2, 2..4]);
        assert_eq!(char_at("a界e\u{301}", 3), 2);

        DISABLED_ACCOUNTING_PROBE.with(|enabled| enabled.set(false));
        assert_eq!(DISABLED_ACCOUNTING_WORK.with(Cell::get), 0);
    }

    #[test]
    fn enabled_and_disabled_scalar_paths_are_identical() {
        let mut corpus = vec![
            String::new(),
            "لالالالا".into(),
            "❤\u{fe0f}❤\u{fe0f}".into(),
            "👨‍👩‍👧‍👦".into(),
            "👩\u{200d}\u{200b}💻".into(),
            "\u{301}".into(),
            "中文".into(),
            "a\tb".into(),
            "a\u{202e}b\u{2066}c".into(),
        ];
        let alphabet = ['a', '界', '\u{301}', '\u{200b}', '\t', 'ل', '❤'];
        let mut seed = 0x5eed_u64;
        for _ in 0..128 {
            let len = (seed as usize) % 48;
            let mut text = String::new();
            for _ in 0..len {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                text.push(alphabet[(seed as usize) % alphabet.len()]);
            }
            corpus.push(text);
        }

        for text in corpus {
            for budget in 0..=12 {
                let disabled_rows = rows(&text, budget);
                let disabled_char = char_at(&text, budget);
                begin_measurement_count();
                let enabled_rows = rows(&text, budget);
                let enabled_char = char_at(&text, budget);
                let _ = end_measurement_count();
                assert_eq!(enabled_rows, disabled_rows, "rows {text:?} {budget}");
                assert_eq!(enabled_char, disabled_char, "char_at {text:?} {budget}");
            }
        }
    }

    #[test]
    fn wide_characters_take_two_cells() {
        assert_eq!(width("a中b"), 4);
        assert_eq!(cut("中文字", 6), "中文字");
        assert_eq!(cut("中文字", 5), "中文…");
        assert_eq!(cut("中文字", 4), "中…");
        assert_eq!(cut("中文字", 0), "");
        assert_eq!(rows("a中文b", 3), [0..2, 2..4]);
        assert_eq!(rows("中文", 1), [0..1, 1..2]);
        assert_eq!(rows("", 4), vec![std::ops::Range { start: 0, end: 0 }]);
        // Cells:  a0 中1-2 b3, then past the end.
        let at: Vec<usize> = (0..6).map(|c| char_at("a中b", c)).collect();
        assert_eq!(at, [0, 1, 1, 2, 3, 3]);
    }
}
