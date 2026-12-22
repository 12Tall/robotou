use std::collections::HashMap;
use std::ops::Range;

// Describe one replacement. Multi-range edits conservatively cover the whole
// intervening span. Endpoints are UTF-8 boundaries, not display columns.
fn change<'a>(base: &str, text: &'a str) -> Option<(Range<usize>, &'a str)> {
    let prefix: usize = base
        .chars()
        .zip(text.chars())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum();
    let suffix: usize = base[prefix..]
        .chars()
        .rev()
        .zip(text[prefix..].chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum();

    // Moving the edit left would produce the same snapshot, so the changed
    // occurrence cannot be identified reliably (for example `abcabc` ->
    // `abc`).
    if prefix > 0
        && base[..base.len() - suffix].chars().next_back()
            == text[..text.len() - suffix].chars().next_back()
    {
        return None;
    }
    Some((
        prefix..base.len() - suffix,
        &text[prefix..text.len() - suffix],
    ))
}

struct LineEdit<'a> {
    removed: Range<usize>,
    inserted: &'a [&'a str],
}

// Unchanged base lines anchor both snapshots. Between two anchors,
// accept replacements in place, or a pure insertion/deletion. Never guess
// which line survived a rewrite that also changed the length of the gap.
fn line_edits<'a>(
    base: &[&str],
    positions: &HashMap<&str, Option<usize>>,
    text: &'a [&'a str],
    edits: &mut Vec<LineEdit<'a>>,
) -> Option<()> {
    // A repeated line is only an anchor if every occurrence survives in
    // order. Match the entire repeated subsequence, including blank lines.
    let mut repeated = base
        .iter()
        .enumerate()
        .filter(|(_, line)| positions[**line].is_none());
    let anchors = text
        .iter()
        .enumerate()
        .filter_map(|(j, line)| positions.get(line).map(|&i| (i, j)));
    let (mut old, mut new) = (0, 0);
    for (position, j) in anchors.chain(std::iter::once((Some(base.len()), text.len()))) {
        let i = match position {
            Some(i) => i,
            None => {
                let (i, &line) = repeated.next()?;
                if line != text[j] {
                    return None;
                }
                i
            }
        };
        // A backward or reused anchor means a move or duplication.
        let removed = base.get(old..i)?;
        let inserted = &text[new..j];
        if removed.len() == inserted.len() {
            for (offset, (before, after)) in removed.iter().zip(inserted).enumerate() {
                change(before, after)?;
                let at = old + offset;
                edits.push(LineEdit {
                    removed: at..at + 1,
                    inserted: &inserted[offset..offset + 1],
                });
            }
        } else if (removed.is_empty() && text.len() > base.len())
            || (inserted.is_empty() && text.len() < base.len())
        {
            // Reject shifts disguised as equal-count changes, and insertions
            // coupled with deletions elsewhere in the same snapshot.
            edits.push(LineEdit {
                removed: old..i,
                inserted,
            });
        } else {
            return None;
        }
        old = i + 1;
        new = j + 1;
    }
    repeated.next().is_none().then_some(())
}

fn merge_lines(base: &str, owner: &str, local: &str) -> Option<String> {
    // Bound temporary line tables even for newline-heavy local IPC documents.
    if [base, owner, local]
        .iter()
        .any(|text| text.split('\n').take(32_769).count() > 32_768)
    {
        return None;
    }
    // Appending to a final line without a terminator must not turn the CR
    // of a newly inserted CRLF into a change to the original line.
    let separator = if [base, owner, local].iter().all(|s| {
        s.split_inclusive('\n')
            .all(|line| !line.ends_with('\n') || line.ends_with("\r\n"))
    }) {
        "\r\n"
    } else {
        "\n"
    };
    let base: Vec<_> = base.split(separator).collect();
    let owner: Vec<_> = owner.split(separator).collect();
    let local: Vec<_> = local.split(separator).collect();
    let mut positions = HashMap::with_capacity(base.len());
    for (i, &line) in base.iter().enumerate() {
        positions
            .entry(line)
            .and_modify(|p| *p = None)
            .or_insert(Some(i));
    }
    let mut edits = Vec::new();
    line_edits(&base, &positions, &owner, &mut edits)?;
    line_edits(&base, &positions, &local, &mut edits)?;

    // Stable order keeps the owner's text first at a shared insertion
    // point. An insertion at the start of a replacement precedes it.
    edits.sort_by_key(|e| (e.removed.start, e.removed.end));
    // The same block may already be present on both sides along with
    // unrelated edits. Include it only once, as for identical snapshots.
    edits.dedup_by(|a, b| {
        a.removed.is_empty() && a.removed == b.removed && a.inserted == b.inserted
    });
    let mut merged = Vec::with_capacity(base.len());
    let mut cursor = 0;
    for edit in edits {
        // A reversed range means two changes overlap, including an
        // insertion strictly inside a block deleted by the other device.
        merged.extend_from_slice(base.get(cursor..edit.removed.start)?);
        merged.extend_from_slice(edit.inserted);
        cursor = edit.removed.end;
    }
    merged.extend_from_slice(&base[cursor..]);
    Some(merged.join(separator))
}

/// Merge edits made independently from `base`.
///
/// The usual case is handled as two byte-range replacements. If those ranges
/// overlap only because one side changed several separated regions, a bounded
/// line-wise fallback accepts independently anchored changes to whole lines.
pub(super) fn merge(base: &str, owner: &str, local: &str) -> Option<String> {
    if owner == base || local == owner {
        return Some(local.into());
    }
    if local == base {
        return Some(owner.into());
    }

    if let (Some((a, first)), Some((b, second))) = (change(base, owner), change(base, local)) {
        // At the same byte a new heading and a word prefix can both be
        // insertions. Keep the prefix on its line, regardless of arrival order.
        if a.is_empty() && a == b && first.contains('\n') != second.contains('\n') {
            if let Some(merged) = merge_lines(base, owner, local) {
                return Some(merged);
            }
        }
        // A single replacement can hide a whole line between two insertions.
        // Even a prefix shared with the new heading is no proof that typing
        // at the start of the original line belongs in that heading.
        let multiline = |r: &Range<usize>, value: &str| {
            !r.is_empty() && (value.contains('\n') || base[r.clone()].contains('\n'))
        };
        if multiline(&a, first) || multiline(&b, second) {
            // Two blocks can insert at the same line break even when their
            // byte ranges leave the original newline between them.
            let gap = a.end.min(b.end)..a.start.max(b.start);
            if (first.contains('\n') && second.contains('\n'))
                || !base.get(gap).is_some_and(|s| s.contains('\n'))
            {
                return merge_lines(base, owner, local);
            }
        }
        let mut merged = base.to_owned();
        if a.end <= b.start {
            // At a shared insertion point the owner's accepted text comes
            // first.
            merged.replace_range(b, second);
            merged.replace_range(a, first);
            return Some(merged);
        }
        if b.end <= a.start {
            merged.replace_range(a, first);
            merged.replace_range(b, second);
            return Some(merged);
        }
    }

    merge_lines(base, owner, local)
}

#[cfg(test)]
mod tests {
    use super::merge;

    #[test]
    fn merges_separate_changes_and_unicode_same_point_insertions() {
        assert_eq!(merge("ab", "a中b", "a🚀b").as_deref(), Some("a中🚀b"));
        assert_eq!(merge("a中b", "a文b", "a中b!").as_deref(), Some("a文b!"));
        assert_eq!(merge("a中b", "a中b!", "a文b").as_deref(), Some("a文b!"));
    }

    #[test]
    fn refuses_overlaps_and_ambiguous_occurrences() {
        assert_eq!(merge("ab", "aX", "aY"), None);
        assert_eq!(merge("abcabc", "abc", "Xbcabc"), None);
        assert_eq!(merge("abcabc", "Xbcabc", "abc"), None);
        assert_eq!(merge("中中", "中", "中!中"), None);
    }

    #[test]
    fn merges_interleaved_changes_to_distinct_lines() {
        let base = "one\ntwo\nthree\nfour";
        let owner = "ONE\ntwo\nTHREE\nfour";
        let local = "one\nTWO\nthree\nFOUR";
        assert_eq!(
            merge(base, owner, local).as_deref(),
            Some("ONE\nTWO\nTHREE\nFOUR")
        );
    }

    #[test]
    fn merges_whole_line_edits_around_an_independent_change() {
        for (base, outer, inner, want) in [
            ("start", "head\nstart", "-start", "head\n-start"),
            ("end", "end\ntail", "end!", "end!\ntail"),
            (
                "start",
                "section\nstart\ntail",
                "-start",
                "section\n-start\ntail",
            ),
            (
                "start\n",
                "head\nstart\ntail\n",
                "local-start\n",
                "head\nlocal-start\ntail\n",
            ),
            ("end", "head\nend\ntail", "end!", "head\nend!\ntail"),
            (
                "甲\n乙\n丙\n",
                "开头\n甲\n乙\n丙\n结尾\n",
                "甲\n乙🚀\n丙\n",
                "开头\n甲\n乙🚀\n丙\n结尾\n",
            ),
            ("a\nb\nc\nd\ne", "b\nc\nd", "a\nb\nC\nd\ne", "b\nC\nd"),
            (
                "a\r\nb\r\nc\r\n",
                "x\r\na\r\nb\r\nc\r\ny\r\n",
                "a\r\nB\r\nc\r\n",
                "x\r\na\r\nB\r\nc\r\ny\r\n",
            ),
            ("a\nb\nc\nd", "x\na\nb\nc\nd\ny", "a\nc\nd", "x\na\nc\nd\ny"),
        ] {
            assert_eq!(merge(base, outer, inner).as_deref(), Some(want));
            assert_eq!(merge(base, inner, outer).as_deref(), Some(want));
        }
    }

    #[test]
    fn unchanged_repeated_lines_can_anchor_independent_edits() {
        for (base, outer, inner, want) in [
            (
                "a\n}\n\nb\n}\n\nc",
                "A\n}\n\nb\n}\n\nC",
                "a\n}\n\nB\n}\n\nc",
                "A\n}\n\nB\n}\n\nC",
            ),
            (
                "甲\r\n\r\n乙\r\n\r\n丙",
                "头\r\n甲\r\n\r\n乙\r\n\r\n丙\r\n尾",
                "甲\r\n\r\n乙🚀\r\n\r\n丙",
                "头\r\n甲\r\n\r\n乙🚀\r\n\r\n丙\r\n尾",
            ),
        ] {
            assert_eq!(merge(base, outer, inner).as_deref(), Some(want));
            assert_eq!(merge(base, inner, outer).as_deref(), Some(want));
        }
    }

    #[test]
    fn repeated_anchors_must_survive_in_order_and_in_full() {
        let base = "a\nx\ny\nb\nx\ny\nc";
        let outer = "A\nx\ny\nb\nx\ny\nC";
        for ambiguous in [
            "a\nx\ny\nb\nx\nc",
            "a\nx\ny\nb\nx\ny\ny\nc",
            "a\ny\nx\nb\nx\ny\nc",
            "a\nx\ny\nb\ny\nx\nc",
            "a\nx\ny\nb\nx\nY\nc",
        ] {
            assert_eq!(merge(base, outer, ambiguous), None);
            assert_eq!(merge(base, ambiguous, outer), None);
        }
    }

    #[test]
    fn orders_shared_line_insertions_and_keeps_an_identical_block_once() {
        let base = "a\nb\nc";
        let owner = "first\na\nb\nc\ntail";
        assert_eq!(
            merge(base, owner, "second\na\nb\nc\ntail").as_deref(),
            Some("first\nsecond\na\nb\nc\ntail")
        );
        assert_eq!(
            merge(base, "a\nfirst\nb\nend\nc", "head\na\nsecond\nb\nc").as_deref(),
            Some("head\na\nfirst\nsecond\nb\nend\nc")
        );
    }

    #[test]
    fn keeps_ambiguous_line_changes_out_of_the_merge() {
        for (base, a, b) in [
            ("a\nb\nc\nd", "a\nd", "a\nB\nc\nd"),
            ("a\nb\nc\nd", "a\nd", "a\nb\nx\nc\nd"),
            ("a\nb\nc", "x\nb\na\nc\ny", "a\nB\nc"),
            ("a\nb\nc", "x\na\nb\nb\nc\ny", "a\nB\nc"),
            ("a\nb\nc", "a\nx\ny\nc", "a\nB\nc"),
            ("a\nb\nb\nc", "x\na\nb\nb\nc\ny", "a\nB\nb\nc"),
        ] {
            assert_eq!(merge(base, a, b), None);
            assert_eq!(merge(base, b, a), None);
        }
    }

    #[test]
    fn line_fallback_refuses_conflicts_and_disguised_line_edits() {
        assert_eq!(merge("a\nb\nc", "A\nb\nc", "X\nb\nc"), None);

        assert_eq!(merge("a\nb\nb", "A\nb\nX", "a\nB\nb"), None);
        assert_eq!(merge("a\nb\nb", "a\nB\nb", "A\nb\nX"), None);

        // Equal counts, but the owner inserted `x` and shifted existing lines.
        assert_eq!(merge("a\nb\nc\nd", "x\na\nb\nc", "a\nb\nC\nd"), None);
    }
}
