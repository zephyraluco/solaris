//! Inline question panel that takes over the prompt region.
//!
//! Runtime owns request validity and settlement. The panel displays question
//! tabs (plus a review/submit tab for multi-question prompts), bold prompt
//! copy, numbered choices with muted descriptions, and an inline custom-answer
//! editor without opening a modal overlay.

mod render;

use std::ops::Range;
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use solaris_agent::{QuestionAnswer, QuestionRequest, QuestionResponse};
use solaris_runtime::{RuntimeCommand, SessionRuntime};
use solaris_tui::component::{Component, KeyResult, MouseResult};
use solaris_tui::theme::Theme;
use solaris_tui::util::{digit_count, rect_contains};
use tokio::sync::mpsc::UnboundedSender;

use super::dialogs::DialogMessage;

#[derive(Debug, Clone, Copy)]
struct PanelStyles {
    border: Style,
    tab_active: Style,
    tab_inactive: Style,
    tab_done: Style,
    arrow: Style,
    question: Style,
    option_active: Style,
    option_inactive: Style,
    description: Style,
    placeholder: Style,
    hint: Style,
    warning: Style,
}

impl PanelStyles {
    fn from_theme(theme: &Theme) -> Self {
        Self {
            border: Style::default().fg(theme.accent),
            tab_active: Style::default()
                .fg(theme.bg)
                .bg(theme.accent)
                .add_modifier(Modifier::BOLD),
            tab_inactive: Style::default().fg(theme.fg),
            tab_done: Style::default().fg(theme.success),
            arrow: Style::default().fg(theme.dim),
            question: Style::default().fg(theme.fg).add_modifier(Modifier::BOLD),
            option_active: Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
            option_inactive: Style::default().fg(theme.fg),
            description: Style::default().fg(theme.muted),
            placeholder: Style::default().fg(theme.muted),
            hint: Style::default().fg(theme.dim),
            warning: Style::default().fg(theme.warning),
        }
    }
}

struct BodyLayout {
    lines: Vec<Line<'static>>,
    focus: usize,
    targets: Vec<(usize, Range<usize>)>,
    cursor_pos: Option<(usize, usize)>,
}

/// Interactive question panel rendered in place of the prompt editor.
pub struct QuestionPanel {
    request: QuestionRequest,
    session: Arc<SessionRuntime>,
    /// Active tab: `0..questions.len()` for a question, or `questions.len()`
    /// for the review/submit tab when there are multiple questions.
    current: usize,
    cursor: usize,
    answers: Vec<QuestionAnswer>,
    custom_inputs: Vec<String>,
    custom_cursor: usize,
    submitted: bool,
    styles: PanelStyles,
    sender: UnboundedSender<DialogMessage>,
    last_area: Rect,
    tab_area: Rect,
    tab_hits: Vec<(usize, Range<u16>)>,
    content_area: Rect,
    terminal_cursor: Option<(u16, u16)>,
    scroll: u16,
    max_scroll: u16,
    manual_scroll: bool,
    row_targets: Vec<(usize, Range<usize>)>,
    pressed_target: Option<usize>,
    pressed_tab: Option<usize>,
}

impl QuestionPanel {
    pub fn new(
        request: QuestionRequest,
        session: Arc<SessionRuntime>,
        theme: &Theme,
        sender: UnboundedSender<DialogMessage>,
    ) -> Self {
        let answers = request
            .questions
            .iter()
            .map(|q| QuestionAnswer {
                question_id: q.id.clone(),
                selected: Vec::new(),
                custom: None,
            })
            .collect();
        let custom_inputs = vec![String::new(); request.questions.len()];
        Self {
            request,
            session,
            current: 0,
            cursor: 0,
            answers,
            custom_inputs,
            custom_cursor: 0,
            submitted: false,
            styles: PanelStyles::from_theme(theme),
            sender,
            last_area: Rect::default(),
            tab_area: Rect::default(),
            tab_hits: Vec::new(),
            content_area: Rect::default(),
            terminal_cursor: None,
            scroll: 0,
            max_scroll: 0,
            manual_scroll: false,
            row_targets: Vec::new(),
            pressed_target: None,
            pressed_tab: None,
        }
    }

    pub fn session_id(&self) -> &str {
        &self.request.session_id
    }

    pub fn request_id(&self) -> &str {
        &self.request.request_id
    }

    pub fn area(&self) -> Rect {
        self.last_area
    }

    pub fn set_theme(&mut self, theme: &Theme) {
        self.styles = PanelStyles::from_theme(theme);
    }

    fn has_submit_tab(&self) -> bool {
        self.request.questions.len() > 1
    }

    fn tab_count(&self) -> usize {
        self.request.questions.len() + usize::from(self.has_submit_tab())
    }

    fn on_submit_tab(&self) -> bool {
        self.has_submit_tab() && self.current == self.request.questions.len()
    }

    fn on_custom_option(&self) -> bool {
        !self.on_submit_tab()
            && self.request.questions[self.current].allow_custom
            && self.cursor == self.request.questions[self.current].options.len()
    }

    fn sync_custom_cursor_to_end(&mut self) {
        if !self.on_submit_tab() {
            self.custom_cursor = self.custom_inputs[self.current].chars().count();
        }
    }

    fn sync_custom_answer(&mut self) {
        let trimmed = self.custom_inputs[self.current].trim();
        if trimmed.is_empty() {
            self.answers[self.current].custom = None;
        } else {
            self.answers[self.current].custom = Some(trimmed.to_string());
            if !self.request.questions[self.current].multiple {
                self.answers[self.current].selected.clear();
            }
        }
    }

    fn insert_custom_str(&mut self, text: &str) {
        if self.on_submit_tab() {
            return;
        }
        let cleaned: String = text
            .chars()
            .filter_map(|ch| match ch {
                '\r' | '\n' => Some(' '),
                c if c.is_control() => None,
                c => Some(c),
            })
            .collect();
        if cleaned.is_empty() {
            return;
        }
        let input = &mut self.custom_inputs[self.current];
        let byte_idx = char_to_byte(input, self.custom_cursor);
        input.insert_str(byte_idx, &cleaned);
        self.custom_cursor += cleaned.chars().count();
        self.sync_custom_answer();
    }

    fn custom_backspace(&mut self) {
        if self.on_submit_tab() || self.custom_cursor == 0 {
            return;
        }
        let input = &mut self.custom_inputs[self.current];
        let end = char_to_byte(input, self.custom_cursor);
        let start = char_to_byte(input, self.custom_cursor - 1);
        input.replace_range(start..end, "");
        self.custom_cursor -= 1;
        self.sync_custom_answer();
    }

    fn custom_delete(&mut self) {
        if self.on_submit_tab() {
            return;
        }
        let input = &mut self.custom_inputs[self.current];
        let char_len = input.chars().count();
        if self.custom_cursor >= char_len {
            return;
        }
        let start = char_to_byte(input, self.custom_cursor);
        let end = char_to_byte(input, self.custom_cursor + 1);
        input.replace_range(start..end, "");
        self.sync_custom_answer();
    }

    fn custom_clear(&mut self) {
        if self.on_submit_tab() {
            return;
        }
        self.custom_inputs[self.current].clear();
        self.custom_cursor = 0;
        self.sync_custom_answer();
    }

    fn custom_kill_word_back(&mut self) {
        if self.on_submit_tab() || self.custom_cursor == 0 {
            return;
        }
        let input = &mut self.custom_inputs[self.current];
        let chars: Vec<char> = input.chars().collect();
        let mut new_cursor = self.custom_cursor;
        while new_cursor > 0 && chars[new_cursor - 1].is_whitespace() {
            new_cursor -= 1;
        }
        while new_cursor > 0 && !chars[new_cursor - 1].is_whitespace() {
            new_cursor -= 1;
        }
        let start = char_to_byte(input, new_cursor);
        let end = char_to_byte(input, self.custom_cursor);
        input.replace_range(start..end, "");
        self.custom_cursor = new_cursor;
        self.sync_custom_answer();
    }

    fn is_answered(&self, index: usize) -> bool {
        self.answers
            .get(index)
            .is_some_and(|answer| !answer.selected.is_empty() || answer.custom.is_some())
    }

    fn all_answered(&self) -> bool {
        (0..self.request.questions.len()).all(|index| self.is_answered(index))
    }

    fn first_unanswered(&self) -> Option<usize> {
        (0..self.request.questions.len()).find(|&index| !self.is_answered(index))
    }

    fn switch_tab(&mut self, tab: usize) {
        let clamped = tab.min(self.tab_count().saturating_sub(1));
        if clamped != self.current {
            self.current = clamped;
            self.cursor = 0;
            self.scroll = 0;
            self.manual_scroll = false;
            self.sync_custom_cursor_to_end();
        }
    }

    fn finish(&mut self, response: QuestionResponse) -> KeyResult {
        self.submitted = true;
        let _ = self.sender.send(DialogMessage::Question {
            session_id: self.request.session_id.clone(),
            request_id: self.request.request_id.clone(),
            response,
        });
        KeyResult::Confirmed
    }

    fn submit_if_ready(&mut self) -> KeyResult {
        if let Some(missing) = self.first_unanswered() {
            self.switch_tab(missing);
            return KeyResult::Handled;
        }
        self.finish(QuestionResponse::Answered {
            answers: self.answers.clone(),
        })
    }

    fn advance(&mut self) -> KeyResult {
        if !self.is_answered(self.current) {
            return KeyResult::Handled;
        }
        if self.has_submit_tab() {
            self.switch_tab(self.current + 1);
            KeyResult::Handled
        } else {
            self.submit_if_ready()
        }
    }

    fn item_count(&self) -> usize {
        if self.on_submit_tab() {
            return 2;
        }
        let q = &self.request.questions[self.current];
        let needs_continue = q.multiple;
        q.options.len() + usize::from(q.allow_custom) + usize::from(needs_continue)
    }

    fn activate_cursor(&mut self, toggle: bool) -> KeyResult {
        if self.on_submit_tab() {
            return match self.cursor {
                0 => self.submit_if_ready(),
                _ => self.finish(QuestionResponse::Dismissed),
            };
        }

        let q = &self.request.questions[self.current];
        if self.cursor == q.options.len() && q.allow_custom {
            self.sync_custom_cursor_to_end();
            if !toggle {
                return self.advance();
            }
        } else if q.multiple && self.cursor == q.options.len() + usize::from(q.allow_custom) {
            return self.advance();
        } else if let Some(option) = q.options.get(self.cursor) {
            let answer = &mut self.answers[self.current];
            if !q.multiple {
                answer.selected = vec![option.id.clone()];
                answer.custom = None;
                self.custom_inputs[self.current].clear();
                self.custom_cursor = 0;
                return self.advance();
            }
            if toggle {
                if answer.selected.contains(&option.id) {
                    answer.selected.retain(|id| id != &option.id);
                } else {
                    answer.selected.push(option.id.clone());
                }
            } else {
                return self.advance();
            }
        }
        KeyResult::Handled
    }

    fn hit_target(&self, column: u16, row: u16) -> Option<usize> {
        if !rect_contains(self.content_area, column, row) {
            return None;
        }
        let line = usize::from(self.scroll) + usize::from(row.saturating_sub(self.content_area.y));
        self.row_targets
            .iter()
            .find(|(_, range)| range.contains(&line))
            .map(|(target, _)| *target)
    }

    fn hit_tab(&self, column: u16, row: u16) -> Option<usize> {
        if !rect_contains(self.tab_area, column, row) {
            return None;
        }
        self.tab_hits
            .iter()
            .find(|(_, cols)| cols.contains(&column))
            .map(|(tab, _)| *tab)
    }
}

impl Component for QuestionPanel {
    fn is_finished(&self) -> bool {
        self.submitted || !self.session.is_question_pending(&self.request.request_id)
    }

    fn render(&mut self, buf: &mut Buffer, area: Rect) {
        self.render_panel(buf, area);
    }

    fn handle_key(&mut self, key: KeyEvent) -> KeyResult {
        self.pressed_target = None;
        self.pressed_tab = None;
        if self.is_finished() {
            return KeyResult::Cancelled;
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            let _ = self.session.dispatch(RuntimeCommand::Cancel);
            return KeyResult::Cancelled;
        }

        let count = self.item_count();
        if self.on_custom_option() {
            let control = key.modifiers.contains(KeyModifiers::CONTROL);
            let alt = key.modifiers.contains(KeyModifiers::ALT);
            match key.code {
                KeyCode::Esc => return self.finish(QuestionResponse::Dismissed),
                KeyCode::Up => {
                    self.cursor = self.cursor.saturating_sub(1);
                    self.manual_scroll = false;
                }
                KeyCode::Down => {
                    self.cursor = (self.cursor + 1).min(count.saturating_sub(1));
                    self.manual_scroll = false;
                }
                KeyCode::BackTab if self.current > 0 => {
                    self.switch_tab(self.current - 1);
                }
                KeyCode::Tab if self.current + 1 < self.tab_count() => {
                    self.switch_tab(self.current + 1);
                }
                KeyCode::Left => {
                    if self.custom_inputs[self.current].is_empty() && self.current > 0 {
                        self.switch_tab(self.current - 1);
                    } else {
                        self.custom_cursor = self.custom_cursor.saturating_sub(1);
                    }
                }
                KeyCode::Right => {
                    if self.custom_inputs[self.current].is_empty()
                        && self.current + 1 < self.tab_count()
                    {
                        self.switch_tab(self.current + 1);
                    } else {
                        let max = self.custom_inputs[self.current].chars().count();
                        self.custom_cursor = (self.custom_cursor + 1).min(max);
                    }
                }
                KeyCode::Home => self.custom_cursor = 0,
                KeyCode::End => self.sync_custom_cursor_to_end(),
                KeyCode::Char('a') if control => self.custom_cursor = 0,
                KeyCode::Char('e') if control => self.sync_custom_cursor_to_end(),
                KeyCode::Char('u') if control => self.custom_clear(),
                KeyCode::Char('w') if control => self.custom_kill_word_back(),
                KeyCode::Backspace => self.custom_backspace(),
                KeyCode::Delete => self.custom_delete(),
                KeyCode::Enter => return self.advance(),
                KeyCode::Char(ch) if !control && !alt => {
                    let mut buf = [0u8; 4];
                    self.insert_custom_str(ch.encode_utf8(&mut buf));
                }
                _ => {}
            }
            return KeyResult::Handled;
        }

        match key.code {
            KeyCode::Esc => return self.finish(QuestionResponse::Dismissed),
            KeyCode::Up => {
                self.cursor = self.cursor.saturating_sub(1);
                self.manual_scroll = false;
                if self.on_custom_option() {
                    self.sync_custom_cursor_to_end();
                }
            }
            KeyCode::Down => {
                self.cursor = (self.cursor + 1).min(count.saturating_sub(1));
                self.manual_scroll = false;
                if self.on_custom_option() {
                    self.sync_custom_cursor_to_end();
                }
            }
            KeyCode::Left | KeyCode::BackTab if self.current > 0 => {
                self.switch_tab(self.current - 1);
            }
            KeyCode::Right | KeyCode::Tab if self.current + 1 < self.tab_count() => {
                self.switch_tab(self.current + 1);
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                return self.activate_cursor(key.code == KeyCode::Char(' '));
            }
            _ => {}
        }
        KeyResult::Handled
    }

    fn handle_mouse(&mut self, event: MouseEvent) -> MouseResult {
        if self.is_finished() {
            return MouseResult::Ignored;
        }
        match event.kind {
            MouseEventKind::ScrollUp
                if rect_contains(self.content_area, event.column, event.row) =>
            {
                self.scroll = self.scroll.saturating_sub(3);
                self.manual_scroll = true;
                MouseResult::Handled
            }
            MouseEventKind::ScrollDown
                if rect_contains(self.content_area, event.column, event.row) =>
            {
                self.scroll = self.scroll.saturating_add(3).min(self.max_scroll);
                self.manual_scroll = true;
                MouseResult::Handled
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(tab) = self.hit_tab(event.column, event.row) {
                    self.pressed_tab = Some(tab);
                    self.pressed_target = None;
                    return MouseResult::Handled;
                }
                if let Some(target) = self.hit_target(event.column, event.row) {
                    self.cursor = target;
                    if self.on_custom_option() {
                        self.sync_custom_cursor_to_end();
                    }
                    self.pressed_target = Some(target);
                    self.pressed_tab = None;
                    self.manual_scroll = false;
                    return MouseResult::Handled;
                }
                self.pressed_target = None;
                self.pressed_tab = None;
                MouseResult::Ignored
            }
            MouseEventKind::Drag(_) => {
                self.pressed_target = None;
                self.pressed_tab = None;
                MouseResult::Ignored
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(tab) = self.pressed_tab.take()
                    && self.hit_tab(event.column, event.row) == Some(tab)
                {
                    self.switch_tab(tab);
                    return MouseResult::Handled;
                }
                if let Some(target) = self.pressed_target.take()
                    && self.hit_target(event.column, event.row) == Some(target)
                {
                    self.cursor = target;
                    if self.on_custom_option() {
                        self.sync_custom_cursor_to_end();
                        return MouseResult::Handled;
                    }
                    let toggle = if self.on_submit_tab() {
                        false
                    } else {
                        let q = &self.request.questions[self.current];
                        let is_continue =
                            q.multiple && target == q.options.len() + usize::from(q.allow_custom);
                        q.multiple && !is_continue
                    };
                    let _ = self.activate_cursor(toggle);
                    return MouseResult::Handled;
                }
                MouseResult::Ignored
            }
            _ => MouseResult::Ignored,
        }
    }

    fn cursor_position(&self) -> Option<(u16, u16)> {
        self.terminal_cursor
    }

    fn handle_paste(&mut self, text: &str) -> KeyResult {
        if self.on_custom_option() {
            self.insert_custom_str(text);
        }
        KeyResult::Handled
    }

    fn desired_height(&mut self, width: u16) -> Option<u16> {
        let built = self.build_body(width.max(8) as usize);
        // divider (1) + tabs (1) + blank (1) + body + blank (1) + hint (1) = +5
        Some((built.lines.len().max(1) as u16).saturating_add(5))
    }
}

fn char_to_byte(text: &str, char_idx: usize) -> usize {
    text.char_indices()
        .nth(char_idx)
        .map_or(text.len(), |(byte_idx, _)| byte_idx)
}

impl Drop for QuestionPanel {
    fn drop(&mut self) {
        if !self.submitted && !self.is_finished() {
            let _ = self.sender.send(DialogMessage::Question {
                session_id: self.request.session_id.clone(),
                request_id: self.request.request_id.clone(),
                response: QuestionResponse::Dismissed,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use solaris_agent::{
        Agent, AgentEvent, AgentEventStream, AgentOptions, BackendError, ConnectionConfig, Mode,
        ModelClient, ModelConnector, Questions, ToolCall, ToolRegistry, Usage,
    };
    use solaris_tui::util::display_width;

    struct Model(Vec<solaris_agent::Question>);
    #[async_trait::async_trait]
    impl ModelConnector for Model {
        async fn model_client(self: Arc<Self>) -> Result<ModelClient, BackendError> {
            Ok(solaris_agent::test_support::client(
                Default::default(),
                move |_| {
                    let questions = self.0.clone();
                    async move {
                        Ok(Box::pin(futures::stream::iter([
                            AgentEvent::ToolCall(ToolCall::new(
                                "ask",
                                "question",
                                serde_json::json!({"questions": questions}),
                            )),
                            AgentEvent::TurnComplete {
                                usage: Usage::new(1, 1),
                                cost_usd: 0.0,
                            },
                        ])) as AgentEventStream)
                    }
                },
            ))
        }
    }

    fn question(multiple: bool) -> solaris_agent::Question {
        serde_json::from_value(serde_json::json!({
            "id": "q",
            "header": "Storage",
            "question": "选择存储方式？",
            "options": [
                {"id": "a", "label": "SQLite", "description": "本地"},
                {"id": "b", "label": "PostgreSQL", "description": "共享"}
            ],
            "multiple": multiple,
            "allow_custom": true
        }))
        .unwrap()
    }

    async fn panel(
        questions: Vec<solaris_agent::Question>,
    ) -> (
        QuestionPanel,
        tokio::sync::mpsc::UnboundedReceiver<DialogMessage>,
        solaris_runtime::RuntimeEventStream,
    ) {
        let options = AgentOptions {
            questions: Some(Questions::default()),
            ..AgentOptions::default().with_subagents(false)
        };
        let session = Arc::new(SessionRuntime::new(Agent::new(
            ConnectionConfig {
                backend: Arc::new(Model(questions)),
                model: "fixture".into(),
                provider_id: None,
                fallback_context_window: 128_000,
                instructions: None,
            },
            Arc::new(ToolRegistry::with_tools(vec![])),
            options,
        )));
        let mut stream = session
            .execute(RuntimeCommand::Prompt {
                text: "ask".into(),
                mode: Mode::Default,
            })
            .await
            .unwrap();
        let request = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let AgentEvent::QuestionRequested(q) = stream.next().await.unwrap().event {
                    break q;
                }
            }
        })
        .await
        .unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (
            QuestionPanel::new(request, session, &Theme::dark(), tx),
            rx,
            stream,
        )
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn render_lines(panel: &mut QuestionPanel, width: u16, height: u16) -> (Buffer, Vec<String>) {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        panel.render(&mut buf, area);
        let lines = (0..area.height)
            .map(|y| {
                let mut row = String::new();
                let mut x = 0;
                while x < area.width {
                    let sym = buf[(x, y)].symbol();
                    row.push_str(sym);
                    x = x.saturating_add(display_width(sym).max(1) as u16);
                }
                row
            })
            .collect();
        (buf, lines)
    }

    #[tokio::test]
    async fn initial_focus_is_not_an_answer_and_single_choice_uses_option_id() {
        let (mut view, mut rx, _stream) = panel(vec![question(false)]).await;
        let _ = render_lines(&mut view, 60, 16);
        assert!(rx.try_recv().is_err());
        view.handle_key(key(KeyCode::Down));
        assert_eq!(view.handle_key(key(KeyCode::Enter)), KeyResult::Confirmed);
        let DialogMessage::Question {
            response: QuestionResponse::Answered { answers },
            ..
        } = rx.try_recv().unwrap()
        else {
            panic!("answer");
        };
        assert_eq!(answers[0].selected, ["b"]);
        drop(view);
        assert!(rx.try_recv().is_err(), "no dismissal after submission");
    }

    #[tokio::test]
    async fn multiple_questions_use_tabs_and_submit_review_tab() {
        let first = question(false);
        let mut second = question(true);
        second.id = "second".into();
        second.header = "Extras".into();
        let (mut view, mut rx, _stream) = panel(vec![first, second]).await;

        let (_, lines) = render_lines(&mut view, 80, 16);
        assert!(lines[0].starts_with("────"), "top divider: {}", lines[0]);
        assert!(
            lines[1].contains("Storage")
                && lines[1].contains("Extras")
                && lines[1].contains("Submit"),
            "tabs row: {}",
            lines[1]
        );

        // Answer question 0 -> advances to question 1.
        assert_eq!(view.handle_key(key(KeyCode::Enter)), KeyResult::Handled);
        assert_eq!(view.current, 1);

        // Select both options + type custom answer directly on the custom row (no Enter needed).
        view.handle_key(key(KeyCode::Char(' ')));
        view.handle_key(key(KeyCode::Down));
        view.handle_key(key(KeyCode::Char(' ')));
        view.handle_key(key(KeyCode::Down));
        assert!(view.on_custom_option());
        let _ = render_lines(&mut view, 40, 16);
        assert!(
            view.cursor_position().is_some(),
            "focusing custom row immediately shows inline cursor"
        );
        view.handle_paste("自定义数据库");
        let _ = render_lines(&mut view, 40, 16);
        assert!(view.cursor_position().is_some());
        assert_eq!(view.answers[1].custom.as_deref(), Some("自定义数据库"));

        // Navigate back to tab 0 via BackTab, then forward via Right.
        view.handle_key(key(KeyCode::BackTab));
        assert_eq!(view.current, 0);
        view.handle_key(key(KeyCode::Right));
        assert_eq!(view.current, 1);

        // Continue advances to Submit review tab.
        view.handle_key(key(KeyCode::Down));
        view.handle_key(key(KeyCode::Down));
        view.handle_key(key(KeyCode::Down));
        assert_eq!(view.handle_key(key(KeyCode::Enter)), KeyResult::Handled);
        assert!(view.on_submit_tab());

        let (_, review) = render_lines(&mut view, 80, 16);
        let review_text = review.join("\n");
        assert!(review_text.contains("Review your answers"), "{review_text}");
        assert!(review_text.contains("SQLite"), "{review_text}");
        assert!(review_text.contains("自定义数据库"), "{review_text}");

        // Confirm on Submit tab sends all answers.
        assert_eq!(view.handle_key(key(KeyCode::Enter)), KeyResult::Confirmed);
        let DialogMessage::Question {
            response: QuestionResponse::Answered { answers },
            ..
        } = rx.try_recv().unwrap()
        else {
            panic!("answer");
        };
        assert_eq!(answers[0].selected, ["a"]);
        assert_eq!(answers[1].selected, ["a", "b"]);
        assert_eq!(answers[1].custom.as_deref(), Some("自定义数据库"));
    }

    #[tokio::test]
    async fn custom_option_supports_direct_typing_and_escape_dismisses() {
        let (mut view, mut rx, _stream) = panel(vec![question(false)]).await;
        view.handle_key(key(KeyCode::Down));
        view.handle_key(key(KeyCode::Down));
        assert!(view.on_custom_option());
        let (buf, _) = render_lines(&mut view, 60, 16);
        let (cx, cy) = view.cursor_position().expect("inline cursor");
        assert!(
            buf[(cx, cy)].modifier.contains(Modifier::REVERSED),
            "cursor cell must be visually highlighted"
        );

        // Type directly without pressing Enter first.
        for ch in "hi ".chars() {
            view.handle_key(key(KeyCode::Char(ch)));
        }
        view.handle_key(key(KeyCode::Char('!')));
        assert_eq!(view.answers[0].custom.as_deref(), Some("hi !"));

        // Esc dismisses the question panel cleanly.
        assert_eq!(view.handle_key(key(KeyCode::Esc)), KeyResult::Confirmed);
        assert!(matches!(
            rx.try_recv(),
            Ok(DialogMessage::Question {
                response: QuestionResponse::Dismissed,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn cancellation_marks_panel_finished_without_dismissal_reply() {
        let (view, mut rx, _stream) = panel(vec![question(false)]).await;
        let session = view.session.clone();
        assert!(!view.is_finished());
        session
            .dispatch(RuntimeCommand::Cancel)
            .unwrap()
            .accepted()
            .await
            .unwrap();
        assert!(view.is_finished());
        drop(view);
        assert!(
            rx.try_recv().is_err(),
            "task cancellation does not send a dismissal reply"
        );
    }

    #[tokio::test]
    async fn free_text_only_multiselect_can_clear_custom_answer_and_submit() {
        let mut q = question(true);
        q.options.clear();
        let (mut view, mut rx, _stream) = panel(vec![q]).await;
        assert!(view.on_custom_option());
        view.handle_paste("first");
        assert_eq!(view.answers[0].custom.as_deref(), Some("first"));
        view.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert!(view.answers[0].custom.is_none());
        view.handle_key(key(KeyCode::Down));
        assert_eq!(view.handle_key(key(KeyCode::Enter)), KeyResult::Handled);
        view.handle_key(key(KeyCode::Up));
        view.handle_paste("final");
        view.handle_key(key(KeyCode::Down));
        assert_eq!(view.handle_key(key(KeyCode::Enter)), KeyResult::Confirmed);
        let DialogMessage::Question {
            response: QuestionResponse::Answered { answers },
            ..
        } = rx.try_recv().unwrap()
        else {
            panic!("answer");
        };
        assert_eq!(answers[0].custom.as_deref(), Some("final"));
    }

    #[tokio::test]
    async fn narrow_and_zero_sized_terminals_render_without_panicking() {
        let (mut view, _rx, _stream) = panel(vec![question(true)]).await;
        for (width, height) in [(0, 0), (1, 1), (3, 3), (8, 5), (25, 10)] {
            let area = Rect::new(0, 0, width, height);
            view.render(&mut Buffer::empty(area), area);
        }
    }

    #[tokio::test]
    async fn inline_question_supports_tab_and_option_mouse_clicks() {
        let first = question(false);
        let mut second = question(false);
        second.id = "second".into();
        second.header = "Region".into();
        let (mut view, mut rx, _stream) = panel(vec![first, second]).await;
        let height = view.desired_height(70).unwrap();
        let (buf, lines) = render_lines(&mut view, 70, height);

        // All option numbers (including the custom row) align at the exact same column.
        let opt1_row = lines
            .iter()
            .position(|row| row.contains("SQLite"))
            .expect("option 1 row");
        let opt2_row = lines
            .iter()
            .position(|row| row.contains("PostgreSQL"))
            .expect("option 2 row");
        let custom_row = lines
            .iter()
            .position(|row| row.contains("Type something."))
            .expect("custom row");
        let col_of = |row: usize, needle: &str| {
            let byte = lines[row].find(needle).unwrap();
            display_width(&lines[row][..byte])
        };
        assert_eq!(col_of(opt1_row, "1."), col_of(opt2_row, "2."));
        assert_eq!(col_of(opt2_row, "2."), col_of(custom_row, "3."));
        assert_eq!(col_of(opt1_row, "SQLite"), col_of(opt2_row, "PostgreSQL"));
        assert_eq!(
            col_of(opt2_row, "PostgreSQL"),
            col_of(custom_row, "Type something.")
        );

        // Unfocused placeholder "Type something." uses muted styling, not accent.
        let custom_col = col_of(custom_row, "Type something.") as u16;
        assert_eq!(buf[(custom_col, custom_row as u16)].fg, Theme::dark().muted);

        // Clicking the "Region" tab switches directly to tab 1.
        let region_byte = lines[1].find("Region").unwrap();
        let region_col = lines[1][..region_byte].chars().count() as u16;
        view.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: region_col,
            row: 1,
            modifiers: KeyModifiers::NONE,
        });
        view.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: region_col,
            row: 1,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(view.current, 1);

        // Click back to tab 0, click PostgreSQL -> advances to tab 1, click SQLite -> Submit tab.
        view.switch_tab(0);
        let (_, lines) = render_lines(&mut view, 70, height);
        let pg_row = lines
            .iter()
            .position(|row| row.contains("PostgreSQL"))
            .unwrap() as u16;
        let pg_byte = lines[pg_row as usize].find("PostgreSQL").unwrap();
        let pg_col = lines[pg_row as usize][..pg_byte].chars().count() as u16;
        view.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: pg_col,
            row: pg_row,
            modifiers: KeyModifiers::NONE,
        });
        view.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: pg_col,
            row: pg_row,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(view.current, 1);
        assert_eq!(view.answers[0].selected, ["b"]);
        assert!(rx.try_recv().is_err());
    }
}
