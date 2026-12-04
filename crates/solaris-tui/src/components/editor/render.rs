//! Display wrapping, slash-completion list, and frame rendering for [`Editor`].
use std::collections::HashMap;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Widget};
use unicode_width::UnicodeWidthChar;

use crate::util::{display_width, truncate_to_width, window_start};

use super::{Atom, CONTINUATION, Editor, MAX_TEXT_ROWS, PROMPT, PasteEntry};

impl Editor {
    /// Draw the slash-command completion list above the prompt box.
    ///
    /// Every description starts in the same column so a list of names reads as a
    /// table rather than as a ragged paragraph, and when more commands match than
    /// fit, the row under them says which of them the highlight is on.
    pub(super) fn render_completions(&self, buf: &mut Buffer, area: Rect, completions: &[usize]) {
        if area.height == 0 || area.width < 6 {
            return;
        }

        // Two cells of marker, then the column, then a space, then at least four
        // cells of description.
        let widest = area.width.saturating_sub(7).max(1) as usize;
        // Measured over every match rather than over the rows on screen: a column
        // that moved while scrolling would be worse than none.
        let name_column = completions
            .iter()
            .map(|index| display_width(&self.hints[*index].name) + 1)
            .max()
            .unwrap_or(1)
            .clamp(1, widest);
        let description_x = area.x + 2 + name_column as u16 + 1;
        let remaining = area.width.saturating_sub(description_x - area.x);

        // The counter is the last row, so it costs a command row — not worth a
        // row that is not there.
        let total = completions.len();
        if total == 0 {
            return;
        }
        let mut rows = total.min(area.height as usize);
        let counter = total > rows && rows > 1;
        if counter {
            rows -= 1;
        }

        // A selection that the window does not show is not a selection. There is
        // no offset to remember here — a command list is short enough that
        // recomputing the window each frame is what reads best.
        let highlighted = self.completion_index.min(total - 1);
        let start = window_start(total, rows, highlighted, 0);

        for (row, hint_index) in completions.iter().skip(start).take(rows).enumerate() {
            let y = area.y + row as u16;
            let selected = start + row == highlighted;
            let style = if selected {
                self.styles.completion_selected
            } else {
                self.styles.completion
            };
            let marker = if selected { "› " } else { "  " };
            buf.set_string(area.x, y, marker, style);

            // `hint_index` is an index into `self.hints`; `row` is the position
            // in the filtered list. Indexing `completions` with the former was
            // the bug that panicked whenever a filter left fewer matches than
            // the matched command's position.
            let hint = &self.hints[*hint_index];
            let label = truncate_to_width(&format!("/{}", hint.name), name_column, "…");
            buf.set_string(area.x + 2, y, &label, style);

            if remaining >= 4 {
                let description = truncate_to_width(&hint.description, remaining as usize, "…");
                buf.set_string(description_x, y, description, self.styles.placeholder);
            }
        }

        if counter {
            let position = highlighted + 1;
            buf.set_string(
                area.x + 2,
                area.y + rows as u16,
                format!("({position}/{total})"),
                self.styles.placeholder,
            );
        }
    }

    pub(super) fn atoms_for_cells(&self, atoms: &[Atom], cells: usize) -> usize {
        let mut used = 0usize;
        let mut count = 0usize;
        for atom in atoms {
            let width = self.atom_width(*atom);
            if used + width > cells {
                if matches!(atom, Atom::Paste(_)) && cells >= used + width / 2 {
                    count += 1;
                }
                break;
            }
            used += width;
            count += 1;
        }
        count
    }

    pub(super) fn render_frame(&mut self, buf: &mut Buffer, area: Rect) {
        self.terminal_cursor = None;
        self.last_area = area;
        if area.width < 6 || area.height < 3 {
            return;
        }

        let completion_rows = self.completion_rows();
        // The command list sits above the input frame so the prompt stays
        // anchored above the status bar. When the area is too short the list
        // gives up rows first, then the frame shrinks down to its borders and
        // a single text row.
        let wrap = self.wrap_width(area.width);
        let display = self.build_display(wrap);
        let wanted_text = display.len().clamp(1, MAX_TEXT_ROWS as usize) as u16;
        let mut list_rows = completion_rows;
        let mut box_height = 2 + wanted_text;
        while box_height + list_rows > area.height {
            if list_rows > 0 {
                list_rows -= 1;
            } else if box_height > 3 {
                box_height -= 1;
            } else {
                break;
            }
        }

        let list_area = Rect {
            x: area.x,
            y: area.y,
            width: area.width,
            height: list_rows,
        };
        let box_area = Rect {
            x: area.x,
            y: area.y + list_rows,
            width: area.width,
            height: box_height,
        };

        let border_style = if self.focused {
            self.styles.border_focused
        } else {
            self.styles.border
        };
        let mut block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(border_style);
        if let Some(index) = self.history_cursor {
            let label = format!(" History {}/{} ", index + 1, self.history.len());
            block = block.title(Line::from(Span::styled(label, self.styles.placeholder)));
        }
        let inner = block.inner(box_area);
        block.render(box_area, buf);

        if inner.width < 4 || inner.height == 0 {
            return;
        }

        let completions = self.completions();
        self.render_completions(buf, list_area, &completions);

        let text_area = inner;
        self.last_text_area = text_area;
        if text_area.width < 4 || text_area.height == 0 {
            return;
        }

        if self.is_empty() {
            buf.set_string(text_area.x, text_area.y, PROMPT, self.styles.prompt);
            let placeholder = truncate_to_width(
                &self.placeholder,
                text_area.width.saturating_sub(2) as usize,
                "…",
            );
            buf.set_string(
                text_area.x + 2,
                text_area.y,
                placeholder,
                self.styles.placeholder,
            );
        }

        let cursor = self.cursor_display(&display);

        let visible = text_area.height as usize;
        if let Some((index, _)) = cursor {
            if index < self.scroll_row as usize {
                self.scroll_row = index as u16;
            } else if index >= self.scroll_row as usize + visible {
                self.scroll_row = (index + 1 - visible) as u16;
            }
        }
        let max_scroll = display.len().saturating_sub(visible) as u16;
        self.scroll_row = self.scroll_row.min(max_scroll);
        self.last_scroll = self.scroll_row;

        for (index, line) in display
            .iter()
            .enumerate()
            .skip(self.scroll_row as usize)
            .take(visible)
        {
            let y = text_area.y + (index - self.scroll_row as usize) as u16;
            // Only the first row of the whole prompt carries the marker; every
            // continuation row — a wrap or a new line — is indented, the way
            // the transcript echoes a sent prompt.
            let marker = if index == 0 { PROMPT } else { CONTINUATION };
            buf.set_string(text_area.x, y, marker, self.styles.prompt);
            let max_cells = text_area.width.saturating_sub(2) as usize;
            let mut col = 0usize;
            for run in &line.runs {
                if col >= max_cells {
                    break;
                }
                let shown = truncate_to_width(&run.text, max_cells - col, "");
                let style = if run.is_paste {
                    self.styles.pasted
                } else {
                    self.styles.text
                };
                buf.set_string(text_area.x + 2 + col as u16, y, &shown, style);
                col += display_width(&shown);
            }
        }

        if self.focused
            && let Some((index, cell_col)) = cursor
            && index >= self.scroll_row as usize
            && index < self.scroll_row as usize + visible
        {
            let y = text_area.y + (index - self.scroll_row as usize) as u16;
            let x = text_area.x + 2 + cell_col as u16;
            if x < text_area.x + text_area.width && y < text_area.y + text_area.height {
                self.terminal_cursor = Some((x, y));
                let style = buf[(x, y)].style().patch(self.styles.cursor);
                buf[(x, y)].set_style(style);
            }
        }

        self.last_display = display;
    }
}

/// Wrap a logical line of atoms into `(start, end)` index ranges of at most `width` cells.
pub(super) fn wrap_atoms(
    atoms: &[Atom],
    pastes: &HashMap<u64, PasteEntry>,
    width: usize,
) -> Vec<(usize, usize)> {
    if width == 0 {
        return vec![(0, atoms.len())];
    }
    if atoms.is_empty() {
        return vec![(0, 0)];
    }

    let mut segments = Vec::new();
    let mut start = 0usize;
    let mut index = 0usize;
    let mut line_width = 0usize;
    let mut last_space: Option<usize> = None;

    while index < atoms.len() {
        let atom = atoms[index];
        let atom_width = match atom {
            Atom::Char(ch) => ch.width().unwrap_or(0),
            Atom::Paste(id) => pastes
                .get(&id)
                .map_or(0, |entry| display_width(&entry.label)),
        };

        if line_width + atom_width > width {
            let break_at = if index == start {
                // A single atom (such as a paste badge on a narrow terminal)
                // exceeds `width`; place it on its own row to avoid stalling.
                start + 1
            } else {
                match last_space {
                    Some(space) if space >= start => space + 1,
                    _ => index.max(start + 1),
                }
            }
            .min(atoms.len());

            segments.push((start, break_at));
            start = break_at;
            index = break_at;
            line_width = 0;
            last_space = None;
            continue;
        }

        // Record the break opportunity only for characters that fit, so an
        // overflowing space never gets pulled onto the previous line.
        if matches!(atom, Atom::Char(' ')) {
            last_space = Some(index);
        }
        line_width += atom_width;
        index += 1;
    }

    if start < atoms.len() || segments.is_empty() {
        segments.push((start, atoms.len()));
    }
    segments
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{Atom, wrap_atoms};

    #[test]
    fn wrap_atoms_without_spaces_never_exceeds_width_or_drops_characters() {
        let atoms: Vec<Atom> = "abcdefghij".chars().map(Atom::Char).collect();
        let pastes = HashMap::new();
        let segments = wrap_atoms(&atoms, &pastes, 4);
        let texts: Vec<String> = segments
            .iter()
            .map(|&(start, end)| {
                atoms[start..end]
                    .iter()
                    .map(|atom| match atom {
                        Atom::Char(ch) => *ch,
                        Atom::Paste(_) => unreachable!(),
                    })
                    .collect()
            })
            .collect();
        assert_eq!(texts, vec!["abcd", "efgh", "ij"]);
    }
}
