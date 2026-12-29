// Keep the frame a set of printable cells. Terminal commands are emitted
// by the terminal backends. Use a conservative width for CJK and emoji.
fn cell(c: char) -> (char, usize) {
    match c {
        '\u{0300}'..='\u{036f}'
        | '\u{200b}'..='\u{200f}'
        | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}'
        | '\u{fe00}'..='\u{fe0f}'
        | '\u{feff}' => (' ', 0),
        '\u{1100}'..='\u{115f}'
        | '\u{2e80}'..='\u{a4cf}'
        | '\u{ac00}'..='\u{d7a3}'
        | '\u{f900}'..='\u{faff}'
        | '\u{fe10}'..='\u{fe6f}'
        | '\u{ff01}'..='\u{ff60}'
        | '\u{1f300}'..='\u{1faff}'
        | '\u{20000}'..='\u{3fffd}' => (c, 2),
        _ if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') => (' ', 1),
        _ => (c, 1),
    }
}
pub(crate) fn fit(line: &str, cols: usize, pad: char) -> String {
    let mut left = cols;
    let mut s = String::new();
    for c in line.chars() {
        let (c, n) = cell(c);
        if n > left {
            break;
        }
        if n > 0 {
            s.push(c);
            left -= n
        }
    }
    s.extend(core::iter::repeat_n(pad, left));
    s
}
