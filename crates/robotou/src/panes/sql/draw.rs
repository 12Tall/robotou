use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Clear, Paragraph, Widget, Wrap},
};
use robotou_core::i18n::tr;
use robotou_core::t;
use robotou_core::Pane;
use robotou_sql::{Cell, OpenMode};
use unicode_width::UnicodeWidthStr;

use super::SqlPane;

pub(super) fn display_cell(cell: &Cell) -> String {
    match cell {
        Cell::Null => "NULL".into(),
        Cell::Integer(n) => n.to_string(),
        Cell::Real(n) => n.to_string(),
        Cell::Text { text, truncated } => {
            // Quote strings to distinguish literal "NULL", empty strings and real NULL.
            let text: String = text
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            format!("\"{text}\"{}", if *truncated { "…" } else { "" })
        }
        Cell::Blob { bytes } => format!("[BLOB: {}]", t!("{bytes} bytes", bytes)),
    }
}

impl SqlPane {
    pub(super) fn draw(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        focused: bool,
        scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
        // The db panel is its tree, over the whole pane.
        if self.panel {
            self.tree.focus = true;
            self.tree.area = Rect::new(0, 0, area.width, area.height);
            self.draw_tree(area, buf, focused, scrollbars);
            return;
        }
        let mode = if self.conns[self.active].mode == OpenMode::ReadOnly {
            tr("READ ONLY")
        } else {
            tr("WRITABLE!")
        };
        let state = if self.conns[self.active].opening {
            tr("opening")
        } else if self.conns[self.active].connected {
            tr("connected")
        } else {
            tr("disconnected")
        };
        let path = self.conns[self.active]
            .path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| t!("no database"));
        let header = Style::default().fg(if self.conns[self.active].mode == OpenMode::ReadOnly {
            Color::Cyan
        } else {
            Color::Yellow
        });
        let transaction = if self.conns[self.active].tx_open {
            format!(
                " | ● {}",
                t!(
                    "TRANSACTION, {changes} (sql commit / sql rollback)",
                    changes = super::changes(self.conns[self.active].tx_changes)
                )
            )
        } else {
            String::new()
        };
        // With several databases: which one this is, and how many others hold a transaction.
        let which = if self.conns.len() > 1 {
            let others = self
                .conns
                .iter()
                .enumerate()
                .filter(|(i, c)| *i != self.active && c.tx_open)
                .count();
            format!(
                " {}/{}{}",
                self.active + 1,
                self.conns.len(),
                if others > 0 {
                    format!(" (+{})", t!("{others} open transaction", others))
                } else {
                    String::new()
                }
            )
        } else {
            String::new()
        };
        Paragraph::new(format!("SQL{which} [{mode}] {state}{transaction} | {path}"))
            .style(header)
            .render(
                Rect::new(area.x, area.y, area.width, area.height.min(1)),
                buf,
            );
        if self.confirm_write {
            self.draw_decision(
                area,
                buf,
                tr("Enable writable mode"),
                vec![Line::raw(tr(
                    "SQL may permanently change or delete data. Cancellation is not undo.",
                ))],
                tr("Enable writable mode"),
            );
            return;
        }
        if let Some(form) = &mut self.params {
            form.draw(
                Rect::new(
                    area.x,
                    area.y.saturating_add(1),
                    area.width,
                    area.height.saturating_sub(1),
                ),
                buf,
            );
            self.editor_area = Rect::default();
            self.result_area = Rect::default();
            self.tree.area = Rect::default();
            return;
        }
        if let Some(form) = &mut self.wizard {
            form.draw(
                Rect::new(
                    area.x,
                    area.y.saturating_add(1),
                    area.width,
                    area.height.saturating_sub(1),
                ),
                buf,
            );
            self.editor_area = Rect::default();
            self.result_area = Rect::default();
            self.tree.area = Rect::default();
            return;
        }
        if let Some(statements) = &self.confirm_save {
            let mut lines = vec![Line::raw(if statements.len() == 1 {
                t!("Save 1 change? It runs in a savepoint; a failure undoes it.")
            } else {
                t!(
                    "Save {n} changes? They run in a savepoint; the first failure undoes them all.",
                    n = statements.len()
                )
            })];
            lines.push(Line::raw(tr("PageUp/PageDown: review changes")));
            lines.push(Line::raw(""));
            lines.extend(
                statements
                    .iter()
                    .map(|sql| Line::styled(sql.clone(), Style::default().fg(Color::Gray))),
            );
            self.draw_decision(area, buf, tr("Save changes"), lines, tr("Save changes"));
            return;
        }
        Paragraph::new(self.message.as_str()).render(
            Rect::new(
                area.x,
                area.y.saturating_add(1),
                area.width,
                area.height.saturating_sub(1).min(1),
            ),
            buf,
        );
        // The log strip: the last entry, or the last few when open. Never more than a third.
        let log_height = if area.height < 8 {
            0
        } else if self.log_open {
            (super::log::LOG_LINES.min(self.log.len().max(1)) as u16).min(area.height / 3)
        } else {
            1
        };
        if log_height > 0 {
            self.draw_log(
                Rect::new(area.x, area.bottom() - log_height, area.width, log_height),
                buf,
            );
        }
        let content_height = area.height.saturating_sub(2 + log_height);
        // The tree on the left, when shown and there is room; the draft and results beside it.
        let tree_width = if self.tree.open && area.width >= 60 {
            (area.width / 4).clamp(22, 36)
        } else {
            0
        };
        self.tree.area = Rect::new(0, 2, tree_width, content_height);
        if tree_width > 0 {
            self.draw_tree(
                Rect::new(area.x, area.y + 2, tree_width, content_height),
                buf,
                focused,
                scrollbars,
            );
        } else {
            self.tree.focus = false;
        }
        let width = area.width - tree_width;
        let editor_height = content_height / 2;
        self.editor_area = Rect::new(tree_width, 2, width, editor_height);
        self.result_area = Rect::new(
            tree_width,
            2 + editor_height,
            width,
            content_height - editor_height,
        );
        let mut editor_bars = Vec::new();
        self.editor.render(
            Rect::new(
                area.x + tree_width,
                area.y.saturating_add(2),
                width,
                editor_height,
            ),
            buf,
            focused && !self.results_focus && !self.tree.focus,
            &mut editor_bars,
        );
        for mut region in editor_bars {
            if region.part == robotou_core::ScrollbarPart::Editor {
                region.part = robotou_core::ScrollbarPart::SqlDraft;
            }
            scrollbars.push(region);
        }
        let results = Rect::new(
            area.x + self.result_area.x,
            area.y.saturating_add(self.result_area.y),
            self.result_area.width,
            self.result_area.height,
        );
        if results.height == 0 {
            return;
        }
        let label = if self.results_focus {
            tr("Results [focused] | F6: query | arrows: rows/columns | Enter: inspect table")
        } else {
            tr("Results | F6: focus results")
        };
        Paragraph::new(label)
            .style(Style::default().fg(Color::Cyan))
            .render(Rect::new(results.x, results.y, results.width, 1), buf);
        if self.result.is_none() {
            Paragraph::new(tr(
                "No results. sql tables lists tables; Ctrl+Enter runs the statement at the cursor.",
            ))
            .wrap(Wrap { trim: false })
            .render(
                Rect::new(
                    results.x,
                    results.y.saturating_add(1),
                    results.width,
                    results.height.saturating_sub(1),
                ),
                buf,
            );
            return;
        }
        if results.height < 2 {
            return;
        }
        let visible_rows = results.height.saturating_sub(2) as usize;
        let total_rows = self.row_count();
        let scroll_area = Rect::new(
            results.x,
            results.y.saturating_add(2),
            results.width,
            results.height.saturating_sub(2),
        );
        let position = robotou_core::ScrollPosition::new(total_rows, visible_rows, self.top);
        let result_content =
            robotou_core::scrollbar::content_area(scroll_area, position.total > position.shown);
        self.result_area.width = result_content.width;
        if self.selected < self.top {
            self.top = self.selected;
        }
        if visible_rows > 0 && self.selected >= self.top + visible_rows {
            self.top = self.selected + 1 - visible_rows;
        }
        // The columns shown follow the cell cursor.
        self.follow_column();
        let slots = self.column_slots();
        let Some(result) = &self.result else {
            return;
        };
        // The data view's edits, when its table can be edited: rows of the page by key, then
        // the new rows after them.
        let edits = self
            .edits
            .as_ref()
            .filter(|_| self.result_kind == super::ResultKind::Data);
        let new_rows = edits.map_or(0, |e| e.new_rows());
        let shown: Vec<(usize, Option<super::RowRef>)> = (self.top
            ..(result.rows.len() + new_rows).min(self.top + visible_rows))
            .map(|index| {
                let row = match result.rows.get(index) {
                    Some(row) => edits
                        .and_then(|e| e.row_key(&result.columns, row).ok())
                        .map(super::RowRef::Existing),
                    None => Some(super::RowRef::New(index - result.rows.len())),
                };
                (index, row)
            })
            .collect();
        let pending_text = |value: &robotou_sql::edits::Value| match value {
            robotou_sql::edits::Value::Null => "NULL".to_string(),
            robotou_sql::edits::Value::Text(t) => display_cell(&Cell::Text {
                text: t.clone(),
                truncated: false,
            }),
        };
        for &(column, at, width) in &slots {
            let x = area.x.saturating_add(at);
            let cell_width = width
                .saturating_sub(1)
                .max(1)
                .min(result_content.right().saturating_sub(x));
            let marker = match (&self.result_kind, &self.data) {
                (super::ResultKind::Data, Some(view)) => match &view.sort {
                    Some((name, true)) if *name == result.columns[column] => " ▲",
                    Some((name, false)) if *name == result.columns[column] => " ▼",
                    _ => "",
                },
                _ => "",
            };
            let name = &result.columns[column];
            Paragraph::new(format!("{name}{marker}"))
                .style(Style::default().add_modifier(Modifier::BOLD))
                .render(Rect::new(x, results.y + 1, cell_width, 1), buf);
            for (offset, (index, row)) in shown.iter().enumerate() {
                let selected = *index == self.selected;
                let active = focused && self.results_focus;
                let mut style = if active && selected {
                    Style::default().bg(Color::DarkGray)
                } else {
                    Style::default()
                };
                let mut text = match result.rows.get(*index) {
                    Some(cells) => display_cell(&cells[column]),
                    None => "DEFAULT".into(),
                };
                match (edits, row) {
                    (Some(edits), Some(super::RowRef::Existing(key))) => {
                        if edits.is_deleted(key) {
                            style = style.fg(Color::Red).add_modifier(Modifier::CROSSED_OUT);
                        } else if let Some(value) = edits.pending(key, name) {
                            style = style.fg(Color::Yellow);
                            text = pending_text(value);
                        }
                    }
                    (Some(edits), Some(super::RowRef::New(i))) => {
                        style = style.fg(Color::Green);
                        match edits.new_value(*i, name) {
                            Some(value) => text = pending_text(value),
                            None => style = style.add_modifier(Modifier::DIM),
                        }
                    }
                    _ => {}
                }
                if active && selected && column == self.col {
                    style = style.add_modifier(Modifier::REVERSED);
                }
                if let Some(edit) = self
                    .cell_edit
                    .as_ref()
                    .filter(|e| selected && column == self.col && Some(&e.row) == row.as_ref())
                {
                    style = Style::default().fg(Color::Black).bg(Color::Yellow);
                    // The end of the text, so the cursor stays in view.
                    let chars: Vec<char> = edit
                        .text
                        .chars()
                        .map(|c| if c.is_control() { ' ' } else { c })
                        .collect();
                    let room = usize::from(cell_width).saturating_sub(1);
                    let mut start = chars.len().saturating_sub(room);
                    let width = |from: usize| {
                        robotou_core::cells::width(&chars[from..].iter().collect::<String>())
                    };
                    while start < chars.len() && width(start) > room {
                        start += 1;
                    }
                    let end: String = chars[start..].iter().collect();
                    let line = Line::from(vec![
                        ratatui::text::Span::raw(end),
                        robotou_core::caret::bar(style),
                    ]);
                    Paragraph::new(line).style(style).render(
                        Rect::new(x, results.y + 2 + offset as u16, cell_width, 1),
                        buf,
                    );
                    continue;
                }
                Paragraph::new(text).style(style).render(
                    Rect::new(x, results.y + 2 + offset as u16, cell_width, 1),
                    buf,
                );
            }
        }
        if let Some(region) = robotou_core::scrollbar::draw(
            scroll_area,
            robotou_core::ScrollPosition::new(total_rows, visible_rows, self.top),
            robotou_core::ScrollbarPart::SqlResult,
            self.result_content.get(),
            focused && self.results_focus,
            buf,
        ) {
            scrollbars.push(region);
        }
    }

    /// A panel-local risky decision. Buttons stay fixed while the explanation and SQL scroll.
    fn draw_decision(
        &mut self,
        pane: Rect,
        buf: &mut Buffer,
        title: &str,
        lines: Vec<Line<'static>>,
        affirmative: &str,
    ) {
        self.editor_area = Rect::default();
        self.result_area = Rect::default();
        self.tree.area = Rect::default();
        let screen = Rect::new(
            pane.x,
            pane.y.saturating_add(1),
            pane.width,
            pane.height.saturating_sub(1),
        );
        if screen.is_empty() {
            self.decision.reset();
            return;
        }

        let area = crate::confirm::dialog_area(screen);
        Clear.render(area, buf);
        let block = crate::confirm::dialog_block(title.to_string(), false);
        let inner = block.inner(area);
        block.render(area, buf);

        let labels = [
            (false, tr("Cancel").to_string()),
            (true, affirmative.to_string()),
        ];
        let (buttons, button_rows) = crate::confirm::decision_layout(inner, &labels);
        if inner.height <= button_rows + 1
            || labels
                .iter()
                .any(|(_, label)| label.width() > usize::from(inner.width))
        {
            self.decision.reset();
            Paragraph::new(format!("Esc: {}", tr("Cancel"))).render(inner, buf);
            return;
        }
        let cancel = buttons[0].2;
        let affirm = buttons[1].2;
        let text = Rect::new(
            inner.x.saturating_add(1),
            inner.y,
            inner.width.saturating_sub(2),
            inner.height.saturating_sub(button_rows + 1),
        );
        let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
        let text_rows = paragraph
            .line_count(text.width.max(1))
            .min(usize::from(u16::MAX)) as u16;
        self.decision.viewport = text.height;
        self.decision.max_scroll = text_rows.saturating_sub(text.height);
        self.decision.scroll = self.decision.scroll.min(self.decision.max_scroll);
        paragraph
            .scroll((self.decision.scroll, 0))
            .render(text, buf);

        let cancel_style = if self.decision.affirmative {
            Style::default()
        } else {
            crate::confirm::selected_style()
        };
        let affirm_style = if self.decision.affirmative {
            crate::confirm::selected_style().fg(Color::Red)
        } else {
            Style::default().fg(Color::Red)
        };
        Paragraph::new(Span::styled(tr("Cancel"), cancel_style))
            .centered()
            .render(cancel, buf);
        Paragraph::new(Span::styled(affirmative, affirm_style))
            .centered()
            .render(affirm, buf);

        let local = |rect: Rect| {
            Rect::new(
                rect.x.saturating_sub(pane.x),
                rect.y.saturating_sub(pane.y),
                rect.width,
                rect.height,
            )
        };
        self.decision.area = local(area);
        self.decision.cancel = local(cancel);
        self.decision.affirm = local(affirm);
    }
}

impl SqlPane {
    fn draw_log(&self, area: Rect, buf: &mut Buffer) {
        let style = |error: bool| {
            if error {
                Style::default().fg(Color::Red)
            } else {
                Style::default().fg(Color::DarkGray)
            }
        };
        if !self.log_open {
            let (text, error) = match self.log.back() {
                Some(entry) => (format!("log ▸ {}", entry.line()), entry.error),
                None => (
                    format!("log ▸ {}", tr("nothing run yet (Alt+L opens)")),
                    false,
                ),
            };
            Paragraph::new(text).style(style(error)).render(area, buf);
            return;
        }
        let shown = usize::from(area.height);
        let start = self.log.len().saturating_sub(shown);
        if self.log.is_empty() {
            Paragraph::new(format!("log ▾ {}", tr("nothing run yet (Alt+L closes)")))
                .style(style(false))
                .render(area, buf);
        }
        for (i, entry) in self.log.iter().skip(start).enumerate() {
            Paragraph::new(entry.line())
                .style(style(entry.error))
                .render(Rect::new(area.x, area.y + i as u16, area.width, 1), buf);
        }
    }
}
