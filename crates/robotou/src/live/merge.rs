use std::collections::HashSet;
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

fn merge_lines(base: &str, owner: &str, local: &str) -> Option<String> {
    // Bound temporary line tables even for newline-heavy local IPC documents.
    if [base, owner, local]
        .iter()
        .any(|text| text.split('\n').take(32_769).count() > 32_768)
    {
        return None;
    }
    let base: Vec<_> = base.split('\n').collect();
    let owner: Vec<_> = owner.split('\n').collect();
    let local: Vec<_> = local.split('\n').collect();
    if owner.len() != base.len() || local.len() != base.len() {
        return None;
    }

    // Equal line counts alone are insufficient: inserting a line and deleting
    // another can look like a series of replacements. Reject snapshots that
    // place any existing base line at a changed index. This is linear and
    // deliberately conservative in the presence of duplicate lines.
    let base_lines: HashSet<_> = base.iter().copied().collect();
    // Deleting the first copy and inserting a new line after the second
    // can hide a shift even if one duplicate appears not to have moved.
    if base_lines.len() != base.len() {
        return None;
    }
    for text in [&owner, &local] {
        for (index, line) in text.iter().enumerate() {
            if *line != base[index] {
                change(base[index], line)?;
                if base_lines.contains(line) {
                    return None;
                }
            }
        }
    }

    let mut merged = Vec::with_capacity(base.len());
    for index in 0..base.len() {
        let owner_changed = owner[index] != base[index];
        let local_changed = local[index] != base[index];
        match (owner_changed, local_changed) {
            (true, true) => return None,
            (true, false) => merged.push(owner[index]),
            (false, true) => merged.push(local[index]),
            (false, false) => merged.push(base[index]),
        }
    }
    Some(merged.join("\n"))
}

/// Merge edits made independently from `base`.
///
/// The usual case is handled as two byte-range replacements. If those ranges
/// overlap only because one side changed several separated regions, a bounded
/// line-wise fallback accepts distinct line modifications without attempting
/// ambiguous line insertion, deletion, or movement.
pub(super) fn merge(base: &str, owner: &str, local: &str) -> Option<String> {
    if owner == base || local == owner {
        return Some(local.into());
    }

    if let (Some((a, first)), Some((b, second))) = (change(base, owner), change(base, local)) {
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
    fn line_fallback_refuses_conflicts_and_disguised_line_edits() {
        assert_eq!(merge("a\nb\nc", "A\nb\nc", "X\nb\nc"), None);

        assert_eq!(merge("a\nb\nb", "A\nb\nX", "a\nB\nb"), None);
        assert_eq!(merge("a\nb\nb", "a\nB\nb", "A\nb\nX"), None);

        // Equal counts, but the owner inserted `x` and shifted existing lines.
        assert_eq!(merge("a\nb\nc\nd", "x\na\nb\nc", "a\nb\nC\nd"), None);
    }
}
