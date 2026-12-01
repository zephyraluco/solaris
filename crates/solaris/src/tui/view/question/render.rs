//! Body layout, tab bar, and frame rendering for [`QuestionPanel`].
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use solaris_tui::util::{display_width, truncate_to_width, wrap_text};

use super::{BodyLayout, QuestionPanel, digit_count};

impl QuestionPanel {
    pub(super) fn build_body(&self, width: usize) -> BodyLayout {
        if self.on_submit_tab() {
            return self.build_submit_body(width);
        }
        let q = &self.request.questions[self.current];
        let mut lines = Vec::new();
        let mut targets = Vec::new();

        for line in wrap_text(&q.question, width) {
            lines.push(Line::from(Span::styled(line, self.styles.question)));
        }
        lines.push(Line::default());

        let total_choices = q.options.len() + usize::from(q.allow_custom);
        let number_width = digit_count(total_choices.max(1));
        // "❯ " (2) + number + ". " (2) + optional "[x] " (4)
        let label_indent = 2 + number_width + 2 + if q.multiple { 4 } else { 0 };
        let desc_indent = " ".repeat(label_indent);
        let desc_width = width.saturating_sub(label_indent).max(8);

        let mut focus = lines.len();
        let mut cursor_pos = None;
        for (i, option) in q.options.iter().enumerate() {
            let start = lines.len();
            let focused = i == self.cursor;
            if focused {
                focus = start;
            }
            let selected = self.answers[self.current].selected.contains(&option.id);
            let marker = if focused { "❯ " } else { "  " };
            let number = format!("{:>w$}. ", i + 1, w = number_width);
            let check = if q.multiple {
                if selected { "[x] " } else { "[ ] " }
            } else {
                ""
            };
            let suffix = if !q.multiple && selected { " ✓" } else { "" };
            let prefix = format!("{marker}{number}{check}");
            let prefix_width = display_width(&prefix);
            let label_width = width.saturating_sub(prefix_width).max(1);
            let label_text = format!("{}{suffix}", option.label);
            let row_style = if focused {
                self.styles.option_active
            } else {
                self.styles.option_inactive
            };
            for (seg_idx, seg) in wrap_text(&label_text, label_width).into_iter().enumerate() {
                let row_prefix = if seg_idx == 0 {
                    prefix.clone()
                } else {
                    desc_indent.clone()
                };
                lines.push(Line::from(vec![
                    Span::styled(row_prefix, row_style),
                    Span::styled(seg, row_style),
                ]));
            }
            if !option.description.is_empty() {
                for seg in wrap_text(&option.description, desc_width) {
                    lines.push(Line::from(Span::styled(
                        format!("{desc_indent}{seg}"),
                        self.styles.description,
                    )));
                }
            }
            targets.push((i, start..lines.len()));
        }

        if q.allow_custom {
            let target_index = q.options.len();
            let start = lines.len();
            let focused = self.cursor == target_index;
            if focused {
                focus = start;
            }
            let custom = self.answers[self.current].custom.as_deref();
            let input = &self.custom_inputs[self.current];
            let marker = if focused { "❯ " } else { "  " };
            let number = format!("{:>w$}. ", target_index + 1, w = number_width);
            let check = if q.multiple {
                if custom.is_some() { "[x] " } else { "[ ] " }
            } else {
                ""
            };
            let prefix = format!("{marker}{number}{check}");
            let prefix_width = display_width(&prefix);
            let text_width = width.saturating_sub(prefix_width).max(1);
            let prefix_style = if focused {
                self.styles.option_active
            } else {
                self.styles.option_inactive
            };

            if input.is_empty() {
                let placeholder = truncate_to_width("Type something.", text_width, "…");
                lines.push(Line::from(vec![
                    Span::styled(prefix, prefix_style),
                    Span::styled(placeholder, self.styles.placeholder),
                ]));
                if focused {
                    cursor_pos = Some((start, prefix_width));
                }
            } else {
                let (wrapped, cur_row, cur_col) =
                    wrap_input_with_cursor(input, self.custom_cursor, text_width);
                let last_idx = wrapped.len().saturating_sub(1);
                let suffix = if !focused && !q.multiple && custom.is_some() {
                    " ✓"
                } else {
                    ""
                };
                for (seg_idx, seg) in wrapped.into_iter().enumerate() {
                    let row_prefix = if seg_idx == 0 {
                        prefix.clone()
                    } else {
                        desc_indent.clone()
                    };
                    let mut spans = vec![
                        Span::styled(row_prefix, prefix_style),
                        Span::styled(seg, self.styles.option_inactive),
                    ];
                    if seg_idx == last_idx && !suffix.is_empty() {
                        spans.push(Span::styled(suffix, self.styles.option_inactive));
                    }
                    lines.push(Line::from(spans));
                }
                if focused {
                    let cursor_line = start + cur_row;
                    focus = cursor_line;
                    cursor_pos = Some((cursor_line, prefix_width + cur_col));
                }
            }
            targets.push((target_index, start..lines.len()));
        }

        if q.multiple {
            let target_index = q.options.len() + usize::from(q.allow_custom);
            let start = lines.len();
            let focused = self.cursor == target_index;
            if focused {
                focus = start;
            }
            let marker = if focused { "❯ " } else { "  " };
            let label = if self.has_submit_tab() {
                "Continue"
            } else {
                "Submit"
            };
            let style = if focused {
                self.styles.option_active
            } else {
                self.styles.option_inactive
            };
            lines.push(Line::from(Span::styled(format!("{marker}{label}"), style)));
            targets.push((target_index, start..lines.len()));
        }

        BodyLayout {
            lines,
            focus,
            targets,
            cursor_pos,
        }
    }

    fn build_submit_body(&self, width: usize) -> BodyLayout {
        let mut lines = Vec::new();
        let mut targets = Vec::new();

        lines.push(Line::from(Span::styled(
            "Review your answers",
            self.styles.question,
        )));
        lines.push(Line::default());

        for (index, question) in self.request.questions.iter().enumerate() {
            let answer = &self.answers[index];
            let mut summary: Vec<String> = answer
                .selected
                .iter()
                .filter_map(|id| {
                    question
                        .options
                        .iter()
                        .find(|opt| &opt.id == id)
                        .map(|opt| opt.label.clone())
                })
                .collect();
            if let Some(custom) = &answer.custom {
                summary.push(custom.clone());
            }
            let answered = !summary.is_empty();
            let value_text = if answered {
                summary.join(", ")
            } else {
                "(unanswered)".to_string()
            };
            let prefix = format!("  {}: ", question.header);
            let value_style = if answered {
                self.styles.option_inactive
            } else {
                self.styles.warning
            };
            let prefix_str = truncate_to_width(&prefix, width, "…");
            let remaining = width.saturating_sub(display_width(&prefix_str));
            let value_str = truncate_to_width(&value_text, remaining, "…");
            lines.push(Line::from(vec![
                Span::styled(prefix_str, self.styles.description),
                Span::styled(value_str, value_style),
            ]));
        }

        lines.push(Line::default());
        let mut focus = lines.len();

        let actions = [
            if self.all_answered() {
                "Submit answers"
            } else {
                "Jump to unanswered question"
            },
            "Cancel",
        ];
        for (i, label) in actions.iter().enumerate() {
            let start = lines.len();
            let focused = self.cursor == i;
            if focused {
                focus = start;
            }
            let marker = if focused { "❯ " } else { "  " };
            let style = if focused {
                self.styles.option_active
            } else {
                self.styles.option_inactive
            };
            lines.push(Line::from(Span::styled(
                format!("{marker}{}. {label}", i + 1),
                style,
            )));
            targets.push((i, start..lines.len()));
        }

        BodyLayout {
            lines,
            focus,
            targets,
            cursor_pos: None,
        }
    }

    fn render_tabs(&mut self, buf: &mut Buffer, area: Rect) {
        self.tab_area = area;
        self.tab_hits.clear();
        if area.width == 0 || area.height == 0 {
            return;
        }

        // Build tab labels: each question header plus a trailing Submit tab when >1 question.
        let mut tabs: Vec<(usize, String, bool)> = self
            .request
            .questions
            .iter()
            .enumerate()
            .map(|(index, q)| {
                let done = self.is_answered(index);
                let glyph = if done { "☑" } else { "□" };
                (index, format!(" {glyph} {} ", q.header), done)
            })
            .collect();
        if self.has_submit_tab() {
            tabs.push((self.request.questions.len(), " ✓ Submit ".to_string(), true));
        }

        let show_arrows = tabs.len() > 1;
        let left_arrow = if show_arrows { "← " } else { "" };
        let right_arrow = if show_arrows { " →" } else { "" };
        let arrow_left_w = display_width(left_arrow) as u16;
        let arrow_right_w = display_width(right_arrow) as u16;
        let available = area
            .width
            .saturating_sub(arrow_left_w.saturating_add(arrow_right_w));

        // Choose a contiguous slice of tabs containing `self.current` that fits `available`.
        let widths: Vec<u16> = tabs
            .iter()
            .map(|(_, label, _)| display_width(label) as u16)
            .collect();
        let mut start = 0usize;
        let mut end = tabs.len();
        let total: u16 = widths.iter().sum::<u16>() + tabs.len().saturating_sub(1) as u16;
        if total > available && available > 0 {
            start = self.current;
            end = self.current + 1;
            let mut used = widths[self.current];
            loop {
                let mut grew = false;
                if end < tabs.len() {
                    let next_w = widths[end] + 1;
                    if used + next_w <= available {
                        used += next_w;
                        end += 1;
                        grew = true;
                    }
                }
                if start > 0 {
                    let prev_w = widths[start - 1] + 1;
                    if used + prev_w <= available {
                        used += prev_w;
                        start -= 1;
                        grew = true;
                    }
                }
                if !grew {
                    break;
                }
            }
        }

        let mut x = area.x;
        if show_arrows && x < area.right() {
            let style = if self.current > 0 {
                self.styles.option_inactive
            } else {
                self.styles.arrow
            };
            buf.set_string(x, area.y, left_arrow, style);
            x = x.saturating_add(arrow_left_w);
        }

        for (idx, label, done) in &tabs[start..end] {
            if x >= area.right().saturating_sub(arrow_right_w) {
                break;
            }
            let budget = area.right().saturating_sub(arrow_right_w).saturating_sub(x) as usize;
            let rendered = truncate_to_width(label, budget, "…");
            let w = display_width(&rendered) as u16;
            let style = if *idx == self.current {
                self.styles.tab_active
            } else if *done && *idx < self.request.questions.len() {
                self.styles.tab_done
            } else {
                self.styles.tab_inactive
            };
            buf.set_string(x, area.y, &rendered, style);
            self.tab_hits.push((*idx, x..x.saturating_add(w)));
            x = x.saturating_add(w).saturating_add(1);
        }

        if show_arrows && x <= area.right().saturating_sub(arrow_right_w) {
            let style = if self.current + 1 < tabs.len() {
                self.styles.option_inactive
            } else {
                self.styles.arrow
            };
            buf.set_string(x.saturating_sub(1), area.y, right_arrow, style);
        }
    }

    pub(super) fn render_panel(&mut self, buf: &mut Buffer, area: Rect) {
        self.last_area = area;
        self.content_area = Rect::default();
        self.tab_area = Rect::default();
        self.terminal_cursor = None;
        self.tab_hits.clear();
        self.row_targets.clear();
        if area.width < 4 || area.height < 3 {
            return;
        }

        // Row 0: top horizontal divider above the inline question block.
        buf.set_string(
            area.x,
            area.y,
            "─".repeat(area.width as usize),
            self.styles.border,
        );

        // Row 1: header / tab bar.
        let tab_rect = Rect::new(area.x, area.y + 1, area.width, 1);
        self.render_tabs(buf, tab_rect);

        // Last row: dim hint line.
        let hint_y = area.y + area.height - 1;
        let hint = if self.on_submit_tab() {
            "Enter submit · ←/→ switch tab · Esc cancel"
        } else if self.on_custom_option() {
            if self.has_submit_tab() {
                "Type answer · ↑↓ move · Enter next · Tab tabs · Esc cancel"
            } else {
                "Type answer · ↑↓ move · Enter submit · Esc cancel"
            }
        } else if self.request.questions[self.current].multiple {
            if self.has_submit_tab() {
                "↑↓ move · Space toggle · Enter next · ←/→ tabs · Esc cancel"
            } else {
                "↑↓ move · Space toggle · Enter submit · Esc cancel"
            }
        } else if self.has_submit_tab() {
            "↑↓ move · Enter select · ←/→ tabs · Esc cancel"
        } else {
            "↑↓ move · Enter select · Esc cancel"
        };
        buf.set_string(
            area.x,
            hint_y,
            truncate_to_width(hint, area.width as usize, "…"),
            self.styles.hint,
        );

        // Body region between the blank row after tabs (y + 3) and the hint row.
        let body_top = area.y.saturating_add(3);
        let body_bottom = hint_y.saturating_sub(1);
        if body_top >= body_bottom {
            return;
        }
        let body_area = Rect::new(area.x, body_top, area.width, body_bottom - body_top);
        let BodyLayout {
            lines,
            focus,
            targets,
            cursor_pos,
        } = self.build_body(body_area.width.max(1) as usize);
        self.row_targets = targets;

        self.content_area = body_area;
        self.max_scroll = (lines.len() as u16).saturating_sub(body_area.height);
        if self.manual_scroll {
            self.scroll = self.scroll.min(self.max_scroll);
        } else {
            self.scroll = focus
                .saturating_sub(body_area.height.saturating_sub(1) as usize)
                .min(self.max_scroll as usize) as u16;
        }
        if body_area.height > 0 {
            Paragraph::new(lines)
                .scroll((self.scroll, 0))
                .render(self.content_area, buf);
        }
        if let Some((line_idx, col)) = cursor_pos {
            let scroll = usize::from(self.scroll);
            if line_idx >= scroll && line_idx < scroll + usize::from(body_area.height) {
                let y = body_area.y.saturating_add((line_idx - scroll) as u16);
                let x = body_area
                    .x
                    .saturating_add((col as u16).min(body_area.width.saturating_sub(1)));
                self.terminal_cursor = Some((x, y));
                let style = buf[(x, y)].style().add_modifier(Modifier::REVERSED);
                buf[(x, y)].set_style(style);
            }
        }
    }
}

fn wrap_input_with_cursor(
    text: &str,
    cursor_char: usize,
    max_width: usize,
) -> (Vec<String>, usize, usize) {
    let limit = max_width.max(1);
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_width = 0usize;
    let mut cursor_pos = None;

    for (idx, ch) in text.chars().enumerate() {
        let ch_width = display_width(ch.encode_utf8(&mut [0u8; 4])).max(1);
        if !current.is_empty() && current_width + ch_width > limit {
            if idx == cursor_char {
                cursor_pos = Some((lines.len(), current_width));
            }
            lines.push(std::mem::take(&mut current));
            current_width = 0;
        }
        if idx == cursor_char && cursor_pos.is_none() {
            cursor_pos = Some((lines.len(), current_width));
        }
        current.push(ch);
        current_width += ch_width;
    }

    let (cur_row, cur_col) = cursor_pos.unwrap_or((lines.len(), current_width));
    lines.push(current);
    (lines, cur_row, cur_col)
}
