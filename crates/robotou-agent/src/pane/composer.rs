//! Layout of the composer footer: `+ permission target      model effort ⋯ ↑`.

use robotou_core::cells::{cut, width as cells};

const ADD: &str = "+";
const MORE: &str = "⋯";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Action {
    Add,
    Model,
    Effort,
    Permission,
    Target,
    Submit,
    Stop,
    More,
}

struct Item<'a> {
    text: &'a str,
    action: Action,
    natural: usize,
    size: usize,
}

/// The footer controls that fit in `width` cells, as `(start column, label, action)`, left to right.
pub(super) fn controls(
    width: usize,
    model: &str,
    effort: &str,
    permission: &str,
    target: &str,
    streaming: bool,
) -> Vec<(usize, String, Action)> {
    let pill = width >= 24;
    let (send, send_action) = match (streaming, pill) {
        (true, true) => (" ■ ", Action::Stop),
        (true, false) => ("■", Action::Stop),
        (false, true) => (" ↑ ", Action::Submit),
        (false, false) => ("↑", Action::Submit),
    };
    let add = if pill { " + " } else { ADD };
    let Some(mut right) = width.checked_sub(cells(send)) else {
        return Vec::new();
    };
    let mut out = vec![(right, send.to_string(), send_action)];
    if streaming && pill {
        let submit = " ↑ ";
        right -= cells(submit) + 1;
        out.push((right, submit.into(), Action::Submit));
    } else if streaming && right >= 6 {
        right -= 2;
        out.push((right, "↑".into(), Action::Submit));
    }
    if right < cells(add) {
        return out;
    }
    out.push((0, add.to_string(), Action::Add));

    // Every control in the middle costs its size plus one gap; one more gap closes the row.
    let gap = if width < 48 { 1 } else { 2 };
    let room = right.saturating_sub(cells(add) + gap);

    // Highest priority first, each starting at its smallest readable size.
    let mut items: Vec<Item> = [
        (permission, Action::Permission, 5),
        (model, Action::Model, 6),
        (effort, Action::Effort, 4),
        (target, Action::Target, 5),
    ]
    .into_iter()
    .map(|(text, action, min)| {
        let text = text.trim();
        let natural = cells(text);
        Item {
            text,
            action,
            natural,
            size: natural.min(min),
        }
    })
    .filter(|item| item.natural > 0)
    .collect();

    let mut more = false;
    let mut spare = loop {
        let used = items.iter().map(|item| item.size + gap).sum::<usize>()
            + if more { cells(MORE) + gap } else { 0 };
        if let Some(spare) = room.checked_sub(used) {
            break spare;
        }
        more = items.pop().is_some();
    };

    // Permission grows first, then the narrowest truncated label gets each remaining cell.
    while spare > 0 {
        let next = items
            .iter_mut()
            .filter(|item| item.size < item.natural)
            .min_by_key(|item| (item.action != Action::Permission, item.size));
        let Some(item) = next else { break };
        item.size += 1;
        spare -= 1;
    }

    if more {
        right -= gap + cells(MORE);
        out.push((right, MORE.to_string(), Action::More));
    }
    let mut left = cells(add) + gap;
    for action in [
        Action::Permission,
        Action::Target,
        Action::Effort,
        Action::Model,
    ] {
        let Some(item) = items.iter().find(|item| item.action == action) else {
            continue;
        };
        let label = fit(item.text, item.size);
        let size = cells(&label);
        if matches!(action, Action::Permission | Action::Target) {
            out.push((left, label, action));
            left += size + gap;
        } else {
            right -= gap + size;
            out.push((right, label, action));
        }
    }
    out.sort_by_key(|control| control.0);
    out
}

/// `text` within `max` cells, ending in a single `…` when shortened.
fn fit(text: &str, max: usize) -> String {
    if cells(text) <= max {
        return text.to_string();
    }
    let head = cut(text, max.saturating_sub(cells("…")));
    format!("{}…", head.trim_end_matches('…').trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_fit_without_overlap_for_cjk_and_compact_widths() {
        for w in 1..160 {
            for busy in [true, false] {
                let controls = controls(
                    w,
                    "推理模型-0123456789",
                    "medium",
                    "全部允许",
                    "SSH 工作区",
                    busy,
                );
                let mut end = 0;
                for (start, label, _) in &controls {
                    assert!(*start >= end);
                    end = start + cells(label);
                    assert!(end <= w);
                }
                assert_eq!(
                    controls.last().unwrap().2,
                    if busy { Action::Stop } else { Action::Submit }
                );
            }
        }
    }
}
