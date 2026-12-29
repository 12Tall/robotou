use super::alloc::{
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};
use super::{MAX_COLS, MAX_ROWS, Result, Value, rounded, text};

include!("cells.rs");
fn width(line: &str) -> usize {
    line.chars().map(|c| cell(c).1).sum()
}

pub(super) fn panel(title: &str, body: &str, w: usize, h: usize, focus: bool) -> String {
    let edge = if focus { '=' } else { '-' };
    let mut rows = vec![format!("+{}+", fit(&format!(" {title} "), w - 2, edge))];
    let mut lines = body.split('\n');
    for _ in 2..h {
        rows.push(format!("|{}|", fit(lines.next().unwrap_or(""), w - 2, ' ')));
    }
    rows.push(format!("+{}+", edge.to_string().repeat(w - 2)));
    rows.join("\n")
}

pub(super) fn beside(a: &str, b: &str, gap: usize) -> Result<String> {
    let lines = |s: &str| s.split('\n').count();
    let h = lines(a).max(lines(b));
    let cols = |s: &str| s.split('\n').map(width).max().unwrap_or(0);
    let (left, right) = (cols(a), cols(b));
    if h > MAX_ROWS || left + right + gap > MAX_COLS {
        return Err("layout exceeds 240x100 cells");
    }
    let mut a = a.split('\n');
    let mut b = b.split('\n');
    Ok((0..h)
        .map(|_| {
            fit(a.next().unwrap_or(""), left + gap, ' ') + &fit(b.next().unwrap_or(""), right, ' ')
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

pub(super) fn menu(items: &[Value], selected: usize, w: usize) -> Result<String> {
    items
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let mark = if i == selected { "> " } else { "  " };
            Ok(format!("{mark}{}", fit(text(v)?, w - 2, ' ')))
        })
        .collect::<Result<Vec<_>>>()
        .map(|rows| rows.join("\n"))
}

pub(super) fn gauge(f: f64, w: usize) -> Result<String> {
    if !(0.0..=1.0).contains(&f) {
        return Err("expected ratio in 0..1");
    }
    let n = w - 7;
    let done = rounded(n as f64 * f);
    // Preserve the original fixed-point display (ties to even and signed
    // zero) without linking a general float formatter into every widget.
    let pct = 100.0 * f;
    let whole = pct as usize;
    let frac = pct - whole as f64;
    let percent = whole + usize::from(frac > 0.5 || (frac == 0.5 && whole & 1 != 0));
    let label = if pct.is_sign_negative() {
        "-0".into()
    } else {
        percent.to_string()
    };
    Ok(format!(
        "[{}{}] {label:>3}%",
        "#".repeat(done),
        "-".repeat(n - done)
    ))
}
