//! Inline tool-approval panel styled like `InlineFlow` (`/connect`, `/model`).
//!
//! Renders as a peer inside [`BottomDock`](super::bottom_dock::BottomDock)
//! instead of opening a modal overlay dialog.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use solaris_tui::components::inline_select::{InlineSelect, InlineSelectOutcome, InlineStyles};
use solaris_tui::components::select_list::SelectItem;
use solaris_tui::theme::Theme;
use solaris_tui::util::{display_width, truncate_to_width};

/// User decision for a pending tool approval request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ApprovalDecision {
    /// Allow only this call.
    ApproveOnce,
    /// Allow this call and add a session-scoped rule covering matching calls.
    ApproveSession,
    /// Decline without additional guidance.
    Deny,
    /// Decline and forward the user's feedback text directly to the model.
    DenyWithFeedback(String),
}

/// Result of handling a key or mouse event in [`ApprovalPanel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ApprovalOutcome {
    /// Event consumed; the panel stays active.
    Handled,
    /// User chose how to resolve the tool call.
    Decided { id: u64, decision: ApprovalDecision },
}

enum PanelMode {
    Select,
    Feedback,
}

/// Inline confirmation surface for a pending tool call, supporting one-shot
/// approval, session-scoped allow rules, and decline-with-feedback.
pub(crate) struct ApprovalPanel {
    id: u64,
    tool_name: String,
    details: String,
    mode: PanelMode,
    picker: InlineSelect,
    styles: InlineStyles,
    feedback: String,
    last_area: Rect,
    cursor: Option<(u16, u16)>,
}

impl ApprovalPanel {
    pub(crate) fn new(
        id: u64,
        tool_name: &str,
        details: String,
        session_scope: String,
        theme: &Theme,
    ) -> Self {
        let styles = InlineStyles::from_theme(theme);
        let items = vec![
            SelectItem::new("yes", "Yes (y)").description("Allow this call to run"),
            SelectItem::new("always", "Always for session (a)")
                .description(format!("Allow {session_scope} for this session")),
            SelectItem::new("no", "No (n)").description("Decline and skip this call"),
            SelectItem::new("feedback", "No, tell model why… (f)")
                .description("Decline and send guidance to the model"),
        ];
        let mut picker = InlineSelect::new(
            styles,
            format!("Run {tool_name}?"),
            "Allow this tool call?",
            items,
        );
        if !details.trim().is_empty() {
            picker = picker.with_note(details.clone());
        }
        // Default highlight on No so an accidental Enter never approves a tool.
        picker.select_value("no");
        Self {
            id,
            tool_name: tool_name.to_owned(),
            details,
            mode: PanelMode::Select,
            picker,
            styles,
            feedback: String::new(),
            last_area: Rect::default(),
            cursor: None,
        }
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn set_theme(&mut self, theme: &Theme) {
        self.styles = InlineStyles::from_theme(theme);
        self.picker.set_styles(self.styles);
    }

    pub(crate) fn area(&self) -> Rect {
        match self.mode {
            PanelMode::Select => self.picker.area(),
            PanelMode::Feedback => self.last_area,
        }
    }

    pub(crate) fn cursor_position(&self) -> Option<(u16, u16)> {
        match self.mode {
            PanelMode::Select => None,
            PanelMode::Feedback => self.cursor,
        }
    }

    pub(crate) fn desired_height(&self, width: u16) -> u16 {
        match self.mode {
            PanelMode::Select => self.picker.desired_height(width),
            PanelMode::Feedback => {
                // Heading + optional detail line + blank + input line + hint line.
                let detail_rows = u16::from(!self.details.trim().is_empty());
                4 + detail_rows
            }
        }
    }

    pub(crate) fn render(&mut self, buf: &mut Buffer, area: Rect) {
        self.last_area = area;
        self.cursor = None;
        match self.mode {
            PanelMode::Select => self.picker.render(buf, area),
            PanelMode::Feedback => self.render_feedback(buf, area),
        }
    }

    fn render_feedback(&mut self, buf: &mut Buffer, area: Rect) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let width = usize::from(area.width);
        let mut y = area.y;
        let max_y = area.y.saturating_add(area.height);

        let heading = truncate_to_width(
            &format!("Decline {} with feedback", self.tool_name),
            width,
            "…",
        );
        buf.set_line(
            area.x,
            y,
            &Line::from(Span::styled(heading, self.styles.title)),
            area.width,
        );
        y += 1;

        if y < max_y && !self.details.trim().is_empty() {
            let note = truncate_to_width(self.details.trim(), width, "…");
            buf.set_line(
                area.x,
                y,
                &Line::from(Span::styled(note, self.styles.muted)),
                area.width,
            );
            y += 1;
        }

        // Keep the bottom row for hints when there is room.
        let hint_y = max_y.saturating_sub(1);
        if y < hint_y {
            let prompt_prefix = "> ";
            let available = width.saturating_sub(display_width(prompt_prefix) + 1);
            let visible = tail_to_width(&self.feedback, available);
            let input_line = Line::from(vec![
                Span::styled(prompt_prefix, self.styles.tip),
                if visible.is_empty() {
                    Span::styled(
                        truncate_to_width("Tell the model what to do instead…", available, "…"),
                        self.styles.dim,
                    )
                } else {
                    Span::styled(visible.clone(), self.styles.text)
                },
            ]);
            buf.set_line(area.x, y, &input_line, area.width);
            let cursor_col = (display_width(prompt_prefix) + display_width(&visible))
                .min(width.saturating_sub(1)) as u16;
            self.cursor = Some((area.x + cursor_col, y));
        }

        if hint_y >= area.y {
            let hint =
                truncate_to_width("enter send feedback   ctrl+u clear   esc back", width, "…");
            buf.set_line(
                area.x,
                hint_y,
                &Line::from(Span::styled(hint, self.styles.dim)),
                area.width,
            );
        }
    }

    pub(crate) fn handle_paste(&mut self, text: &str) {
        if !matches!(self.mode, PanelMode::Feedback) {
            return;
        }
        let cleaned = text.replace(['\r', '\n'], " ");
        self.feedback.push_str(cleaned.trim_matches('\0'));
    }

    pub(crate) fn on_key(&mut self, key: KeyEvent) -> ApprovalOutcome {
        match self.mode {
            PanelMode::Select => self.on_select_key(key),
            PanelMode::Feedback => self.on_feedback_key(key),
        }
    }

    fn on_select_key(&mut self, key: KeyEvent) -> ApprovalOutcome {
        if key.code == KeyCode::Esc
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            return ApprovalOutcome::Decided {
                id: self.id,
                decision: ApprovalDecision::Deny,
            };
        }
        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::Char('y' | 'Y') => {
                    return ApprovalOutcome::Decided {
                        id: self.id,
                        decision: ApprovalDecision::ApproveOnce,
                    };
                }
                KeyCode::Char('a' | 'A') => {
                    return ApprovalOutcome::Decided {
                        id: self.id,
                        decision: ApprovalDecision::ApproveSession,
                    };
                }
                KeyCode::Char('n' | 'N') => {
                    return ApprovalOutcome::Decided {
                        id: self.id,
                        decision: ApprovalDecision::Deny,
                    };
                }
                KeyCode::Char('f' | 'F') => {
                    self.mode = PanelMode::Feedback;
                    return ApprovalOutcome::Handled;
                }
                _ => {}
            }
        }
        match self.picker.on_key(key) {
            InlineSelectOutcome::Picked(_) => self.picked(),
            InlineSelectOutcome::Handled => ApprovalOutcome::Handled,
        }
    }

    fn on_feedback_key(&mut self, key: KeyEvent) -> ApprovalOutcome {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return ApprovalOutcome::Decided {
                id: self.id,
                decision: ApprovalDecision::Deny,
            };
        }
        if key.code == KeyCode::Char('u') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.feedback.clear();
            return ApprovalOutcome::Handled;
        }
        match key.code {
            KeyCode::Esc => {
                self.mode = PanelMode::Select;
                ApprovalOutcome::Handled
            }
            KeyCode::Enter => {
                let text = self.feedback.trim().to_owned();
                let decision = if text.is_empty() {
                    ApprovalDecision::Deny
                } else {
                    ApprovalDecision::DenyWithFeedback(text)
                };
                ApprovalOutcome::Decided {
                    id: self.id,
                    decision,
                }
            }
            KeyCode::Backspace => {
                self.feedback.pop();
                ApprovalOutcome::Handled
            }
            KeyCode::Char(ch)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.feedback.push(ch);
                ApprovalOutcome::Handled
            }
            _ => ApprovalOutcome::Handled,
        }
    }

    pub(crate) fn on_mouse(&mut self, mouse: MouseEvent) -> ApprovalOutcome {
        match self.mode {
            PanelMode::Select => match self.picker.on_mouse(mouse) {
                InlineSelectOutcome::Picked(_) => self.picked(),
                InlineSelectOutcome::Handled => ApprovalOutcome::Handled,
            },
            PanelMode::Feedback => ApprovalOutcome::Handled,
        }
    }

    fn picked(&mut self) -> ApprovalOutcome {
        match self.picker.selected_value() {
            Some("yes") => ApprovalOutcome::Decided {
                id: self.id,
                decision: ApprovalDecision::ApproveOnce,
            },
            Some("always") => ApprovalOutcome::Decided {
                id: self.id,
                decision: ApprovalDecision::ApproveSession,
            },
            Some("feedback") => {
                self.mode = PanelMode::Feedback;
                ApprovalOutcome::Handled
            }
            _ => ApprovalOutcome::Decided {
                id: self.id,
                decision: ApprovalDecision::Deny,
            },
        }
    }
}

fn tail_to_width(text: &str, max_width: usize) -> String {
    if display_width(text) <= max_width {
        return text.to_owned();
    }
    let mut chars: Vec<char> = text.chars().collect();
    let mut kept = Vec::new();
    let mut width = 0usize;
    while let Some(ch) = chars.pop() {
        let w = display_width(&ch.to_string());
        if width + w > max_width {
            break;
        }
        width += w;
        kept.push(ch);
    }
    kept.reverse();
    kept.into_iter().collect()
}
