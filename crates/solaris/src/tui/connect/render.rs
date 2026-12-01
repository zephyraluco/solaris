//! Rendering and text-field layout helpers for [`ConnectFlow`].
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use solaris_provider::mask_secret;

use super::{ConnectFlow, ConnectStep, FOOTER_ROWS, RowMap};

impl ConnectFlow {
    pub(super) fn title(&self) -> String {
        format!("Connect {}", self.provider_name)
    }

    fn question(&self) -> String {
        match self.step {
            ConnectStep::ApiKey => "Paste your API key:".to_string(),
            _ => String::new(),
        }
    }

    fn hint_line(&self) -> Line<'static> {
        // The list steps draw their own hint inside the selector.
        if matches!(self.step, ConnectStep::Provider | ConnectStep::Model) {
            return Line::from("");
        }

        let hints: Vec<&str> = match self.step {
            ConnectStep::ApiKey => vec!["enter confirm", "ctrl+u clear"],
            ConnectStep::BrowserAuth => vec!["c copy URL"],
            ConnectStep::CustomProvider => {
                vec!["tab switch field", "enter confirm", "ctrl+u clear"]
            }
            ConnectStep::Provider | ConnectStep::Model => Vec::new(),
        };

        let mut spans: Vec<Span<'static>> = Vec::new();
        for hint in hints {
            if !spans.is_empty() {
                spans.push(Span::styled("   ", self.styles.dim));
            }
            spans.push(Span::styled(hint.to_string(), self.styles.dim));
        }

        // Esc always cancels.
        if !spans.is_empty() {
            spans.push(Span::styled("   ", self.styles.dim));
        }
        spans.push(Span::styled("esc cancel", self.styles.dim));

        Line::from(spans)
    }

    /// Draw the wizard into `area` (the prompt region of the layout).
    pub fn render(&mut self, buf: &mut Buffer, area: Rect) {
        self.terminal_cursor = None;
        self.last_area = area;
        self.field_rows.clear();

        if area.width == 0 || area.height < 2 {
            return;
        }

        match self.step {
            ConnectStep::Provider => {
                self.providers.render(buf, area);
                return;
            }
            ConnectStep::Model => {
                self.models.render(buf, area);
                return;
            }
            _ => {}
        }

        let width = area.width;
        // The hint row is pinned to the bottom so a squeezed layout still tells
        // the user how to get out.
        let body_area = Rect {
            height: area.height - FOOTER_ROWS,
            ..area
        };
        let hint_area = Rect {
            y: area.y + area.height - FOOTER_ROWS,
            height: FOOTER_ROWS,
            ..area
        };

        let (mut lines, field_rows) = self.field_block(width);
        for &(row, field) in &field_rows {
            if field == self.field
                && let Some(line) = lines.get_mut(row)
            {
                let text: String = line
                    .spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect();
                let clipped = field_tail(&text, usize::from(width));
                *line = Line::from(Span::styled(clipped, self.styles.text));
                let column = line
                    .width()
                    .saturating_sub(1)
                    .min(usize::from(width.saturating_sub(1))) as u16;
                if row < usize::from(body_area.height) {
                    self.terminal_cursor = Some((body_area.x + column, body_area.y + row as u16));
                }
            }
        }
        for (row, line) in lines.iter().take(body_area.height as usize).enumerate() {
            buf.set_line(body_area.x, body_area.y + row as u16, line, body_area.width);
        }
        buf.set_line(hint_area.x, hint_area.y, &self.hint_line(), hint_area.width);

        // Hit-testing works on absolute rows, so translate what the block
        // recorded.
        self.field_rows = field_rows
            .into_iter()
            .map(|(row, index)| (body_area.y.saturating_add(row as u16), index))
            .collect();
    }

    /// The block the field steps draw, with row indices relative to its first
    /// line. The list steps are drawn by their selector instead.
    pub(super) fn field_block(&self, width: u16) -> (Vec<Line<'static>>, RowMap) {
        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut field_rows: RowMap = Vec::new();

        lines.push(Line::from(Span::styled(self.title(), self.styles.title)));

        match self.step {
            ConnectStep::BrowserAuth => {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    "Open this URL to sign in to OpenAI / ChatGPT:",
                    self.styles.text,
                )));
                // Wrap even a long query string without dropping characters.
                let chars: Vec<char> = self.input.chars().collect();
                for chunk in chars.chunks(usize::from(width.max(1))) {
                    lines.push(Line::from(Span::styled(
                        chunk.iter().collect::<String>(),
                        self.styles.text,
                    )));
                }
                lines.push(Line::from("Waiting for browser authorization…"));
            }
            ConnectStep::ApiKey => {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(self.question(), self.styles.text)));
                lines.push(Line::from(""));
                field_rows.push((lines.len(), 0));
                lines.push(self.secret_line(&self.input, true));
            }
            ConnectStep::CustomProvider => {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled("Endpoint URL:", self.styles.text)));
                field_rows.push((lines.len(), 0));
                lines.push(self.plain_field_line(&self.input, self.field == 0));
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    "API key (optional):",
                    self.styles.text,
                )));
                field_rows.push((lines.len(), 1));
                lines.push(self.secret_line(&self.input2, self.field == 1));
            }
            // The list steps never reach here.
            ConnectStep::Provider | ConnectStep::Model => {}
        }

        (lines, field_rows)
    }

    /// A masked text field with a `_` cursor while it is active.
    fn secret_line(&self, value: &str, active: bool) -> Line<'static> {
        let (text, style) = if value.is_empty() {
            ("paste your API key here…".to_string(), self.styles.dim)
        } else {
            (
                mask_secret(value),
                if active {
                    self.styles.text.add_modifier(Modifier::BOLD)
                } else {
                    self.styles.text
                },
            )
        };
        let mut spans = vec![
            Span::styled("  ", Style::default()),
            Span::styled(text, style),
        ];
        if active {
            spans.push(Span::styled("_", self.styles.title));
        }
        Line::from(spans)
    }

    /// An unmasked text field with a `_` cursor while it is active.
    fn plain_field_line(&self, value: &str, active: bool) -> Line<'static> {
        let (text, style) = if value.is_empty() {
            (
                "https://your-openai-compatible-endpoint/v1".to_string(),
                self.styles.dim,
            )
        } else {
            (
                value.to_string(),
                if active {
                    self.styles.text.add_modifier(Modifier::BOLD)
                } else {
                    self.styles.text
                },
            )
        };
        let mut spans = vec![
            Span::styled("  ", Style::default()),
            Span::styled(text, style),
        ];
        if active {
            spans.push(Span::styled("_", self.styles.title));
        }
        Line::from(spans)
    }
}

pub(super) fn field_tail(text: &str, width: usize) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    if solaris_tui::util::display_width(text) <= width {
        return text.to_string();
    }
    let budget = width.saturating_sub(1);
    let mut kept = Vec::new();
    let mut used = 0;
    for grapheme in text.graphemes(true).rev() {
        let cells = solaris_tui::util::display_width(grapheme);
        if used + cells > budget {
            break;
        }
        used += cells;
        kept.push(grapheme);
    }
    kept.reverse();
    format!("…{}", kept.concat())
}
