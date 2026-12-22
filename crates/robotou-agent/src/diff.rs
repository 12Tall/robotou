//! Small text diffs for approval cards and edit results. The agent changes one region of a file at
//! a time (an exact replacement, or a whole-file write), so the diff is the region between the
//! common prefix and the common suffix of the two texts. It is exact for that region and needs no
//! diff algorithm.

/// Lines of unchanged text shown above and below a change in a preview.
pub const CONTEXT_LINES: usize = 2;

/// One changed region, as char indices into the old and the new text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// Where the change starts (the same in both texts).
    pub start: usize,
    /// End of the changed part of the old text.
    pub old_end: usize,
    /// End of the changed part of the new text.
    pub new_end: usize,
}

/// The region that differs between `old` and `new`, or `None` when they are equal.
pub fn change(old: &str, new: &str) -> Option<Change> {
    if old == new {
        return None;
    }
    let old_chars: Vec<char> = old.chars().collect();
    let new_chars: Vec<char> = new.chars().collect();
    let shortest = old_chars.len().min(new_chars.len());
    let prefix = (0..shortest)
        .take_while(|&i| old_chars[i] == new_chars[i])
        .count();
    let limit = shortest - prefix;
    let suffix = (0..limit)
        .take_while(|&i| old_chars[old_chars.len() - 1 - i] == new_chars[new_chars.len() - 1 - i])
        .count();
    Some(Change {
        start: prefix,
        old_end: old_chars.len() - suffix,
        new_end: new_chars.len() - suffix,
    })
}

/// The zero-based lines of `new` that the change touches. An insertion or a replacement touches
/// the lines of its new text; a pure deletion marks the line where the text was removed.
pub fn changed_lines(old: &str, new: &str) -> Vec<usize> {
    let Some(change) = change(old, new) else {
        return Vec::new();
    };
    let first = line_of(new, change.start);
    if change.new_end == change.start {
        return vec![first];
    }
    let last = line_of(new, change.new_end - 1);
    (first..=last).collect()
}

/// A preview of the change as whole lines: an `@@ line N @@` header, `-` for removed lines, `+`
/// for added lines and up to [`CONTEXT_LINES`] unchanged lines on each side. Empty when the texts
/// are equal.
pub fn preview(old: &str, new: &str) -> Vec<String> {
    if old == new {
        return Vec::new();
    }
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let shortest = old_lines.len().min(new_lines.len());
    let prefix = (0..shortest)
        .take_while(|&i| old_lines[i] == new_lines[i])
        .count();
    let room = shortest - prefix;
    let suffix = (0..room)
        .take_while(|&i| old_lines[old_lines.len() - 1 - i] == new_lines[new_lines.len() - 1 - i])
        .count();
    let removed = &old_lines[prefix..old_lines.len() - suffix];
    let added = &new_lines[prefix..new_lines.len() - suffix];
    let before = &old_lines[prefix.saturating_sub(CONTEXT_LINES)..prefix];
    let after_start = new_lines.len() - suffix;
    let after = &new_lines[after_start..(after_start + CONTEXT_LINES).min(new_lines.len())];
    let mut out = vec![format!("@@ line {} @@", prefix + 1)];
    out.extend(before.iter().map(|l| format!(" {l}")));
    out.extend(removed.iter().map(|l| format!("-{l}")));
    out.extend(added.iter().map(|l| format!("+{l}")));
    out.extend(after.iter().map(|l| format!(" {l}")));
    out
}

/// Show the final line ending even when line-based comparison would hide it.
pub fn file_preview(old: &str, new: &str) -> Vec<String> {
    let mut lines = preview(old, new);
    if old.ends_with('\n') != new.ends_with('\n') {
        lines.push(if new.ends_with('\n') {
            robotou_core::t!("File ends with a newline")
        } else {
            robotou_core::t!("File has no final newline")
        });
    }
    lines
}

/// Zero-based line of char index `at` in `text`.
fn line_of(text: &str, at: usize) -> usize {
    text.chars().take(at).filter(|c| *c == '\n').count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_texts_have_no_change() {
        assert_eq!(change("a\nb", "a\nb"), None);
        assert!(preview("a", "a").is_empty());
        assert!(changed_lines("a", "a").is_empty());
    }

    #[test]
    fn change_is_the_region_between_common_prefix_and_suffix() {
        let got = change("one\ntwo\nthree\n", "one\nTWO\nthree\n").unwrap();
        assert_eq!(got.start, 4);
        assert_eq!(got.old_end, 7);
        assert_eq!(got.new_end, 7);
        let insert = change("ab", "aXYb").unwrap();
        assert_eq!((insert.start, insert.old_end, insert.new_end), (1, 1, 3));
    }

    #[test]
    fn preview_shows_removed_and_added_lines_with_context() {
        let old = "a\nb\nc\nd\ne\nf\n";
        let new = "a\nb\nc\nX\ne\nf\n";
        assert_eq!(
            preview(old, new),
            vec!["@@ line 4 @@", " b", " c", "-d", "+X", " e", " f"]
        );
    }

    #[test]
    fn a_change_inside_a_line_shows_the_whole_old_line_as_removed() {
        let old = "fn main() {}\n";
        let new = "fn main() {\n    println!(\"hi\");\n}\n";
        assert_eq!(
            preview(old, new),
            vec![
                "@@ line 1 @@",
                "-fn main() {}",
                "+fn main() {",
                "+    println!(\"hi\");",
                "+}"
            ]
        );
    }

    #[test]
    fn preview_of_a_new_file_is_all_additions() {
        assert_eq!(preview("", "x\ny\n"), vec!["@@ line 1 @@", "+x", "+y"]);
    }

    #[test]
    fn changed_lines_of_a_replacement_and_a_deletion() {
        assert_eq!(changed_lines("a\nb\nc\n", "a\nB\nc\n"), vec![1]);
        assert_eq!(changed_lines("a\nb\nc\n", "a\nc\n"), vec![1]);
        assert_eq!(changed_lines("", "x\ny\n"), vec![0, 1]);
    }
}
