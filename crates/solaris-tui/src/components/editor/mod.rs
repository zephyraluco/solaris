//! Multi-line prompt editor.
//!
//! Ported from pi-tui's `Editor`: multi-line editing, word navigation, a
//! kill-ring, an undo stack, history, and slash-command completion that is
//! rendered inside the input frame.
//!
//! `Ctrl+U` / `Ctrl+W` delete backwards.

use std::collections::HashMap;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
mod render;
use render::wrap_atoms;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use unicode_width::UnicodeWidthChar;

use crate::component::{Component, KeyResult, MouseResult};
use crate::util::{display_width, rect_contains};

/// Maximum text rows before the editor starts scrolling.
const MAX_TEXT_ROWS: u16 = 8;
/// Maximum completion rows drawn above the text.
const MAX_COMPLETION_ROWS: u16 = 5;
/// Prompt marker drawn before the first display row (2 cells wide).
const PROMPT: &str = "› ";
/// Indent for every other display row — wrapped continuations and additional
/// logical lines alike (2 cells wide).
const CONTINUATION: &str = "  ";
/// Undo depth.
const MAX_UNDO: usize = 200;
/// Maximum number of persisted input history entries.
const MAX_HISTORY: usize = 500;
/// Single-line pastes at or above this character length collapse into a badge.
const PASTE_COLLAPSE_CHAR_THRESHOLD: usize = 800;

/// A slash command offered by the editor's completion popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandHint {
    pub name: String,
    pub description: String,
    pub args: String,
}

impl CommandHint {
    /// A hint for `/name`.
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        args: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            args: args.into(),
        }
    }
}

/// Styles used while drawing the editor.
#[derive(Debug, Clone, Copy)]
pub struct EditorStyles {
    pub border: Style,
    pub border_focused: Style,
    pub prompt: Style,
    pub text: Style,
    pub placeholder: Style,
    pub completion: Style,
    pub completion_selected: Style,
    pub cursor: Style,
    pub pasted: Style,
}

impl Default for EditorStyles {
    fn default() -> Self {
        Self {
            border: Style::default().add_modifier(Modifier::DIM),
            border_focused: Style::default(),
            prompt: Style::default().add_modifier(Modifier::BOLD),
            text: Style::default(),
            placeholder: Style::default().add_modifier(Modifier::DIM),
            completion: Style::default(),
            completion_selected: Style::default().add_modifier(Modifier::BOLD),
            cursor: Style::default().add_modifier(Modifier::REVERSED),
            pasted: Style::default().add_modifier(Modifier::BOLD),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PasteEntry {
    pub(super) number: u64,
    pub(super) content: String,
    pub(super) label: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Atom {
    Char(char),
    Paste(u64),
}

type Snapshot = (Vec<Vec<Atom>>, usize, usize);

pub(super) struct DisplayRun {
    pub(super) text: String,
    pub(super) is_paste: bool,
}

pub(super) struct DisplayLine {
    pub(super) runs: Vec<DisplayRun>,
    pub(super) logical: usize,
    pub(super) start: usize,
    pub(super) end: usize,
}

/// The prompt input widget.
pub struct Editor {
    lines: Vec<Vec<Atom>>,
    pastes: HashMap<u64, PasteEntry>,
    next_paste_id: u64,
    cursor_row: usize,
    cursor_col: usize,
    preferred_col: Option<usize>,
    history: Vec<String>,
    history_cursor: Option<usize>,
    history_stash: Option<Snapshot>,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    submitted: Option<String>,
    placeholder: String,
    hints: Vec<CommandHint>,
    completion_index: usize,
    completion_dismissed: bool,
    focused: bool,
    scroll_row: u16,
    styles: EditorStyles,
    version: u64,
    last_area: Rect,
    last_text_area: Rect,
    last_display: Vec<DisplayLine>,
    last_scroll: u16,
    terminal_cursor: Option<(u16, u16)>,
}

impl Default for Editor {
    fn default() -> Self {
        Self::new()
    }
}

impl Editor {
    /// An empty editor with a default placeholder.
    pub fn new() -> Self {
        Self {
            lines: vec![Vec::new()],
            pastes: HashMap::new(),
            next_paste_id: 1,
            cursor_row: 0,
            cursor_col: 0,
            preferred_col: None,
            history: Vec::new(),
            history_cursor: None,
            history_stash: None,
            undo: Vec::new(),
            redo: Vec::new(),
            submitted: None,
            placeholder: "Ask anything…".to_string(),
            hints: Vec::new(),
            completion_index: 0,
            completion_dismissed: false,
            focused: true,
            scroll_row: 0,
            styles: EditorStyles::default(),
            version: 0,
            last_area: Rect::default(),
            last_text_area: Rect::default(),
            last_display: Vec::new(),
            last_scroll: 0,
            terminal_cursor: None,
        }
    }

    /// Editor with a custom placeholder.
    pub fn with_placeholder(placeholder: impl Into<String>) -> Self {
        let mut editor = Self::new();
        editor.placeholder = placeholder.into();
        editor
    }

    /// Provide the slash commands offered by completion.
    pub fn set_hints(&mut self, hints: Vec<CommandHint>) {
        self.hints = hints;
        self.bump();
    }

    /// Apply drawing styles.
    pub fn set_styles(&mut self, styles: EditorStyles) {
        self.styles = styles;
        self.bump();
    }

    /// Mark the editor as focused (draws the cursor).
    pub fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
    }

    /// The current text, with lines joined by `\n` and collapsed pastes expanded.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for (row_index, line) in self.lines.iter().enumerate() {
            if row_index > 0 {
                out.push('\n');
            }
            for atom in line {
                match atom {
                    Atom::Char(ch) => out.push(*ch),
                    Atom::Paste(id) => {
                        if let Some(entry) = self.pastes.get(id) {
                            out.push_str(&entry.content);
                        }
                    }
                }
            }
        }
        out
    }

    /// Replace the text and move the cursor to the end.
    pub fn set_text(&mut self, text: &str) {
        self.record_undo();
        self.set_text_untracked(text);
    }

    /// Whether the editor is empty.
    pub fn is_empty(&self) -> bool {
        self.lines.len() == 1 && self.lines[0].is_empty()
    }

    /// Take the submitted text, if the user pressed Enter since the last call.
    pub fn take_submitted(&mut self) -> Option<String> {
        self.submitted.take()
    }

    /// Replace the input history (oldest first), deduplicating consecutive entries.
    pub fn set_history(&mut self, entries: Vec<String>) {
        self.history.clear();
        for entry in entries {
            if entry.trim().is_empty() {
                continue;
            }
            if self.history.last().map(String::as_str) != Some(entry.as_str()) {
                self.history.push(entry);
            }
        }
        if self.history.len() > MAX_HISTORY {
            let drop_count = self.history.len() - MAX_HISTORY;
            self.history.drain(0..drop_count);
        }
        self.history_cursor = None;
        self.history_stash = None;
    }

    /// Recorded input history (oldest first).
    pub fn history(&self) -> &[String] {
        &self.history
    }

    /// Add a submitted prompt to the history.
    pub fn push_history(&mut self, entry: impl Into<String>) {
        let entry = entry.into();
        if entry.trim().is_empty() {
            return;
        }
        if self.history.last().map(String::as_str) != Some(entry.as_str()) {
            self.history.push(entry);
            if self.history.len() > MAX_HISTORY {
                let drop_count = self.history.len() - MAX_HISTORY;
                self.history.drain(0..drop_count);
            }
        }
        self.history_cursor = None;
        self.history_stash = None;
    }

    /// Insert pasted text.
    ///
    /// Multi-line pastes and long single-line pastes collapse into a Claude-style
    /// `[Pasted text #1 +N lines]` badge that expands to the full text on submit.
    pub fn insert_paste(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.record_undo();
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let line_count = paste_line_count(&normalized);
        let char_count = normalized.chars().count();
        if line_count >= 2 || char_count >= PASTE_COLLAPSE_CHAR_THRESHOLD {
            let id = self.next_paste_id;
            self.next_paste_id = self.next_paste_id.wrapping_add(1);
            let number = self.next_visible_paste_number();
            let label = format_paste_label(number, line_count);
            self.pastes.insert(
                id,
                PasteEntry {
                    number,
                    content: normalized,
                    label,
                },
            );
            self.lines[self.cursor_row].insert(self.cursor_col, Atom::Paste(id));
            self.cursor_col += 1;
            self.preferred_col = None;
            self.bump();
            return;
        }
        let mut parts = normalized.split('\n');
        if let Some(first) = parts.next() {
            self.insert_str_raw(first);
        }
        for part in parts {
            self.insert_newline_raw();
            self.insert_str_raw(part);
        }
        self.bump();
    }

    /// Clear the text and the cursor.
    pub fn clear(&mut self) {
        self.record_undo();
        self.set_text_untracked("");
    }

    // ---------------------------------------------------------------- internals

    fn bump(&mut self) {
        self.version = self.version.wrapping_add(1);
    }

    fn record_undo(&mut self) {
        self.undo
            .push((self.lines.clone(), self.cursor_row, self.cursor_col));
        if self.undo.len() > MAX_UNDO {
            self.undo.remove(0);
        }
        self.redo.clear();
        self.history_cursor = None;
        self.history_stash = None;
        self.completion_dismissed = false;
        self.bump();
    }

    fn next_visible_paste_number(&self) -> u64 {
        self.lines
            .iter()
            .flatten()
            .filter_map(|atom| match atom {
                Atom::Paste(id) => self.pastes.get(id).map(|entry| entry.number),
                Atom::Char(_) => None,
            })
            .max()
            .unwrap_or(0)
            + 1
    }

    pub(super) fn atom_width(&self, atom: Atom) -> usize {
        match atom {
            Atom::Char(ch) => ch.width().unwrap_or(0),
            Atom::Paste(id) => self
                .pastes
                .get(&id)
                .map_or(0, |entry| display_width(&entry.label)),
        }
    }

    fn set_text_untracked(&mut self, text: &str) {
        self.lines = text
            .split('\n')
            .map(|line| line.chars().map(Atom::Char).collect::<Vec<Atom>>())
            .collect();
        if self.lines.is_empty() {
            self.lines.push(Vec::new());
        }
        self.cursor_row = self.lines.len() - 1;
        self.cursor_col = self.lines[self.cursor_row].len();
        self.preferred_col = None;
        self.scroll_row = 0;
        self.completion_dismissed = false;
        self.bump();
    }

    fn insert_str_raw(&mut self, text: &str) {
        for ch in text.chars() {
            self.lines[self.cursor_row].insert(self.cursor_col, Atom::Char(ch));
            self.cursor_col += 1;
        }
        self.preferred_col = None;
    }

    fn insert_newline_raw(&mut self) {
        let tail = self.lines[self.cursor_row].split_off(self.cursor_col);
        self.lines.insert(self.cursor_row + 1, tail);
        self.cursor_row += 1;
        self.cursor_col = 0;
        self.preferred_col = None;
    }

    fn current_line(&self) -> &[Atom] {
        &self.lines[self.cursor_row]
    }

    fn slash_query(&self) -> Option<String> {
        if self.lines.len() != 1 || self.cursor_row != 0 {
            return None;
        }
        if self.cursor_col != self.lines[0].len() {
            return None;
        }
        let mut text = String::with_capacity(self.lines[0].len());
        for atom in &self.lines[0] {
            match atom {
                Atom::Char(ch) => text.push(*ch),
                Atom::Paste(_) => return None,
            }
        }
        let trimmed = text.trim_start();
        let body = trimmed.strip_prefix('/')?;
        // An empty body means "show every command".
        if body.chars().any(char::is_whitespace) {
            return None;
        }
        Some(body.to_string())
    }

    fn completions(&self) -> Vec<usize> {
        if self.completion_dismissed {
            return Vec::new();
        }
        let Some(query) = self.slash_query() else {
            return Vec::new();
        };
        let query = query.to_lowercase();
        self.hints
            .iter()
            .enumerate()
            .filter(|(_, hint)| hint.name.to_lowercase().starts_with(&query))
            .map(|(index, _)| index)
            .collect()
    }

    /// The rows the popup needs: a row per command it shows, and one more for
    /// the counter when they do not all fit.
    fn completion_rows(&self) -> u16 {
        let matched = self.completions().len();
        let shown = matched.min(MAX_COMPLETION_ROWS as usize);
        (shown + usize::from(matched > shown)) as u16
    }

    fn accept_completion(&mut self) -> bool {
        let completions = self.completions();
        if completions.is_empty() {
            return false;
        }
        // `completions` holds hint indices, so index it by the selected *position*.
        let hint_index = completions[self.completion_index.min(completions.len() - 1)];
        let hint = self.hints[hint_index].clone();
        let mut text = format!("/{}", hint.name);
        if !hint.args.is_empty() {
            text.push(' ');
        }
        self.record_undo();
        self.set_text_untracked(&text);
        self.completion_index = 0;
        true
    }

    fn wrap_width(&self, width: u16) -> usize {
        (width.saturating_sub(2 + PROMPT.chars().count() as u16) as usize).max(1)
    }

    fn display_rows(&self, wrap: usize) -> usize {
        self.lines
            .iter()
            .map(|line| wrap_atoms(line, &self.pastes, wrap).len())
            .sum()
    }

    fn build_display(&self, wrap: usize) -> Vec<DisplayLine> {
        let mut display = Vec::new();
        for (row, line) in self.lines.iter().enumerate() {
            for (start, end) in wrap_atoms(line, &self.pastes, wrap) {
                let mut runs: Vec<DisplayRun> = Vec::new();
                for atom in &line[start..end] {
                    match atom {
                        Atom::Char(ch) => {
                            if let Some(last) = runs.last_mut().filter(|run| !run.is_paste) {
                                last.text.push(*ch);
                            } else {
                                runs.push(DisplayRun {
                                    text: ch.to_string(),
                                    is_paste: false,
                                });
                            }
                        }
                        Atom::Paste(id) => {
                            if let Some(entry) = self.pastes.get(id) {
                                runs.push(DisplayRun {
                                    text: entry.label.clone(),
                                    is_paste: true,
                                });
                            }
                        }
                    }
                }
                display.push(DisplayLine {
                    runs,
                    logical: row,
                    start,
                    end,
                });
            }
        }
        display
    }

    fn cursor_display(&self, display: &[DisplayLine]) -> Option<(usize, usize)> {
        let mut index = None;
        for (i, line) in display.iter().enumerate() {
            if line.logical == self.cursor_row && line.start <= self.cursor_col {
                index = Some(i);
            }
        }
        let i = index?;
        let line = &display[i];
        let atoms = &self.lines[self.cursor_row];
        let end = self.cursor_col.min(line.end).min(atoms.len());
        let cell_col: usize = atoms[line.start..end]
            .iter()
            .map(|atom| self.atom_width(*atom))
            .sum();
        Some((i, cell_col))
    }

    // ------------------------------------------------------------- edit actions

    fn insert_char(&mut self, ch: char) {
        self.record_undo();
        self.lines[self.cursor_row].insert(self.cursor_col, Atom::Char(ch));
        self.cursor_col += 1;
        self.preferred_col = None;
    }

    fn insert_newline(&mut self) {
        self.record_undo();
        self.insert_newline_raw();
    }

    fn backspace(&mut self) {
        if self.cursor_col > 0 {
            self.record_undo();
            self.cursor_col -= 1;
            self.lines[self.cursor_row].remove(self.cursor_col);
        } else if self.cursor_row > 0 {
            self.record_undo();
            let current = self.lines.remove(self.cursor_row);
            self.cursor_row -= 1;
            self.cursor_col = self.lines[self.cursor_row].len();
            self.lines[self.cursor_row].extend(current);
        } else {
            return;
        }
        self.preferred_col = None;
    }

    fn delete_forward(&mut self) {
        if self.cursor_col < self.lines[self.cursor_row].len() {
            self.record_undo();
            self.lines[self.cursor_row].remove(self.cursor_col);
        } else if self.cursor_row + 1 < self.lines.len() {
            self.record_undo();
            let next = self.lines.remove(self.cursor_row + 1);
            self.lines[self.cursor_row].extend(next);
        } else {
            return;
        }
        self.preferred_col = None;
    }

    fn move_left(&mut self) {
        if self.cursor_col > 0 {
            self.cursor_col -= 1;
        } else if self.cursor_row > 0 {
            self.cursor_row -= 1;
            self.cursor_col = self.lines[self.cursor_row].len();
        }
        self.preferred_col = None;
    }

    fn move_right(&mut self) {
        if self.cursor_col < self.lines[self.cursor_row].len() {
            self.cursor_col += 1;
        } else if self.cursor_row + 1 < self.lines.len() {
            self.cursor_row += 1;
            self.cursor_col = 0;
        }
        self.preferred_col = None;
    }

    fn move_vertical(&mut self, delta: i32) {
        let target_row = self.cursor_row as i32 + delta;
        if target_row < 0 || target_row as usize >= self.lines.len() {
            return;
        }
        let preferred = *self.preferred_col.get_or_insert(self.cursor_col);
        self.cursor_row = target_row as usize;
        self.cursor_col = preferred.min(self.lines[self.cursor_row].len());
    }

    fn word_left(&mut self) {
        if self.cursor_col == 0 {
            if self.cursor_row > 0 {
                self.cursor_row -= 1;
                self.cursor_col = self.lines[self.cursor_row].len();
            }
            self.preferred_col = None;
            return;
        }
        let line = &self.lines[self.cursor_row];
        let mut index = self.cursor_col;
        while index > 0 && is_atom_whitespace(line[index - 1]) {
            index -= 1;
        }
        while index > 0 && !is_atom_whitespace(line[index - 1]) {
            index -= 1;
        }
        self.cursor_col = index;
        self.preferred_col = None;
    }

    fn word_right(&mut self) {
        let line = &self.lines[self.cursor_row];
        let len = line.len();
        if self.cursor_col >= len {
            if self.cursor_row + 1 < self.lines.len() {
                self.cursor_row += 1;
                self.cursor_col = 0;
            }
            self.preferred_col = None;
            return;
        }
        let mut index = self.cursor_col;
        while index < len && is_atom_whitespace(line[index]) {
            index += 1;
        }
        while index < len && !is_atom_whitespace(line[index]) {
            index += 1;
        }
        self.cursor_col = index;
        self.preferred_col = None;
    }

    fn kill_to_line_start(&mut self) {
        if self.cursor_col == 0 {
            return;
        }
        self.record_undo();
        self.lines[self.cursor_row].drain(..self.cursor_col);
        self.cursor_col = 0;
        self.preferred_col = None;
    }

    fn kill_word_back(&mut self) {
        if self.cursor_col == 0 {
            return;
        }
        let line = &self.lines[self.cursor_row];
        let mut index = self.cursor_col;
        while index > 0 && is_atom_whitespace(line[index - 1]) {
            index -= 1;
        }
        while index > 0 && !is_atom_whitespace(line[index - 1]) {
            index -= 1;
        }
        let start = index;
        self.record_undo();
        self.lines[self.cursor_row].drain(start..self.cursor_col);
        self.cursor_col = start;
        self.preferred_col = None;
    }

    fn kill_word_forward(&mut self) {
        let line = &self.lines[self.cursor_row];
        let len = line.len();
        if self.cursor_col >= len {
            return;
        }
        let mut index = self.cursor_col;
        while index < len && is_atom_whitespace(line[index]) {
            index += 1;
        }
        while index < len && !is_atom_whitespace(line[index]) {
            index += 1;
        }
        let end = index;
        self.record_undo();
        self.lines[self.cursor_row].drain(self.cursor_col..end);
        self.preferred_col = None;
    }

    fn undo(&mut self) {
        if let Some((lines, row, col)) = self.undo.pop() {
            self.redo
                .push((self.lines.clone(), self.cursor_row, self.cursor_col));
            self.lines = lines;
            self.cursor_row = row.min(self.lines.len().saturating_sub(1));
            self.cursor_col = col.min(self.lines[self.cursor_row].len());
            self.bump();
        }
    }

    fn redo(&mut self) {
        if let Some((lines, row, col)) = self.redo.pop() {
            self.undo
                .push((self.lines.clone(), self.cursor_row, self.cursor_col));
            self.lines = lines;
            self.cursor_row = row.min(self.lines.len().saturating_sub(1));
            self.cursor_col = col.min(self.lines[self.cursor_row].len());
            self.bump();
        }
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let index = match self.history_cursor {
            Some(0) => 0,
            Some(i) => i - 1,
            None => {
                self.history_stash = Some((self.lines.clone(), self.cursor_row, self.cursor_col));
                self.history.len() - 1
            }
        };
        self.history_cursor = Some(index);
        let entry = self.history[index].clone();
        self.set_text_untracked(&entry);
        // Keep Up/Down navigating history even when recalling a `/command`.
        self.completion_dismissed = true;
    }

    fn history_next(&mut self) {
        let Some(current) = self.history_cursor else {
            return;
        };
        if current + 1 < self.history.len() {
            self.history_cursor = Some(current + 1);
            let entry = self.history[current + 1].clone();
            self.set_text_untracked(&entry);
            self.completion_dismissed = true;
        } else {
            self.history_cursor = None;
            if let Some((lines, row, col)) = self.history_stash.take() {
                self.lines = lines;
                self.cursor_row = row.min(self.lines.len().saturating_sub(1));
                self.cursor_col = col.min(self.lines[self.cursor_row].len());
                self.preferred_col = None;
                self.scroll_row = 0;
                self.completion_dismissed = false;
                self.bump();
            } else {
                self.set_text_untracked("");
            }
        }
    }

    fn submit(&mut self) -> KeyResult {
        let text = self.text();
        if text.trim().is_empty() {
            return KeyResult::Ignored;
        }
        self.push_history(text.clone());
        self.submitted = Some(text);
        self.pastes.clear();
        self.next_paste_id = 1;
        self.undo.clear();
        self.redo.clear();
        self.history_stash = None;
        self.set_text_untracked("");
        KeyResult::Handled
    }
}

fn is_atom_whitespace(atom: Atom) -> bool {
    matches!(atom, Atom::Char(ch) if ch.is_whitespace())
}

fn paste_line_count(normalized: &str) -> usize {
    let trimmed = normalized.strip_suffix('\n').unwrap_or(normalized);
    trimmed.matches('\n').count() + 1
}

fn format_paste_label(number: u64, line_count: usize) -> String {
    let extra_lines = line_count.saturating_sub(1);
    match extra_lines {
        0 => format!("[Pasted text #{number}]"),
        1 => format!("[Pasted text #{number} +1 line]"),
        n => format!("[Pasted text #{number} +{n} lines]"),
    }
}

impl Component for Editor {
    fn render(&mut self, buf: &mut Buffer, area: Rect) {
        self.render_frame(buf, area);
    }

    fn cursor_position(&self) -> Option<(u16, u16)> {
        self.terminal_cursor
    }

    fn handle_key(&mut self, key: KeyEvent) -> KeyResult {
        use KeyCode::*;

        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt_mod = key.modifiers.contains(KeyModifiers::ALT);

        // Completion navigation takes precedence while the popup is open.
        let completions_open = !self.completions().is_empty();

        if completions_open {
            match key.code {
                Up => {
                    self.completion_index = self.completion_index.saturating_sub(1);
                    return KeyResult::Handled;
                }
                Down => {
                    let last = self.completions().len().saturating_sub(1);
                    self.completion_index = (self.completion_index + 1).min(last);
                    return KeyResult::Handled;
                }
                Tab => {
                    if self.accept_completion() {
                        return KeyResult::Handled;
                    }
                    return KeyResult::Ignored;
                }
                // Enter runs the highlighted command instead of sending the
                // partial text: `/` on its own is not a command, and the menu
                // already says what the highlighted one does. `Tab` still just
                // fills it in, so arguments can be typed first.
                Enter if !alt_mod => {
                    if self.accept_completion() {
                        return self.submit();
                    }
                    return KeyResult::Ignored;
                }
                Esc => {
                    self.completion_dismissed = true;
                    return KeyResult::Handled;
                }
                _ => {}
            }
        }

        if control {
            match key.code {
                Char('a') => {
                    self.cursor_col = 0;
                    self.preferred_col = None;
                    return KeyResult::Handled;
                }
                Char('e') => {
                    self.cursor_col = self.current_line().len();
                    self.preferred_col = None;
                    return KeyResult::Handled;
                }
                Char('u') => {
                    self.kill_to_line_start();
                    return KeyResult::Handled;
                }
                Char('w') => {
                    self.kill_word_back();
                    return KeyResult::Handled;
                }
                Char('p') | Up => {
                    self.history_prev();
                    return KeyResult::Handled;
                }
                Char('n') | Down => {
                    self.history_next();
                    return KeyResult::Handled;
                }
                Char('z') => {
                    self.undo();
                    return KeyResult::Handled;
                }
                Char('y') => {
                    self.redo();
                    return KeyResult::Handled;
                }
                Left => {
                    self.word_left();
                    return KeyResult::Handled;
                }
                Right => {
                    self.word_right();
                    return KeyResult::Handled;
                }
                _ => {}
            }
        }

        if alt_mod {
            match key.code {
                Char('d') | Delete => {
                    self.kill_word_forward();
                    return KeyResult::Handled;
                }
                Char('b') | Left => {
                    self.word_left();
                    return KeyResult::Handled;
                }
                Char('f') | Right => {
                    self.word_right();
                    return KeyResult::Handled;
                }
                _ => {}
            }
        }

        if crate::keys::is_newline(&key) {
            self.insert_newline();
            return KeyResult::Handled;
        }
        if crate::keys::is_submit(&key) {
            return self.submit();
        }

        match key.code {
            Backspace => {
                self.backspace();
                KeyResult::Handled
            }
            Delete => {
                self.delete_forward();
                KeyResult::Handled
            }
            Left => {
                self.move_left();
                KeyResult::Handled
            }
            Right => {
                self.move_right();
                KeyResult::Handled
            }
            Up => {
                if self.cursor_row == 0 {
                    self.history_prev();
                } else {
                    self.move_vertical(-1);
                }
                KeyResult::Handled
            }
            Down => {
                if self.cursor_row + 1 == self.lines.len() {
                    self.history_next();
                } else {
                    self.move_vertical(1);
                }
                KeyResult::Handled
            }
            Home => {
                self.cursor_col = 0;
                self.preferred_col = None;
                KeyResult::Handled
            }
            End => {
                self.cursor_col = self.current_line().len();
                self.preferred_col = None;
                KeyResult::Handled
            }
            Char(ch) if !control && !alt_mod => {
                self.insert_char(ch);
                KeyResult::Handled
            }
            _ => KeyResult::Ignored,
        }
    }

    fn handle_mouse(&mut self, event: MouseEvent) -> MouseResult {
        if !rect_contains(self.last_area, event.column, event.row) {
            return MouseResult::Ignored;
        }
        if matches!(event.kind, MouseEventKind::Down(MouseButton::Left))
            && rect_contains(self.last_text_area, event.column, event.row)
        {
            let row_index =
                self.last_scroll as usize + (event.row - self.last_text_area.y) as usize;
            if let Some(line) = self.last_display.get(row_index) {
                let cells = event.column.saturating_sub(self.last_text_area.x + 2) as usize;
                let logical = line.logical;
                let start = line.start;
                let line_len = self.lines[logical].len();
                let end = line.end.min(line_len);
                let offset = self.atoms_for_cells(&self.lines[logical][start..end], cells);
                self.cursor_row = logical;
                self.cursor_col = (start + offset).min(line_len);
                self.preferred_col = None;
                return MouseResult::Handled;
            }
        }
        MouseResult::Ignored
    }

    fn handle_paste(&mut self, text: &str) -> KeyResult {
        self.insert_paste(text);
        KeyResult::Handled
    }

    fn desired_height(&mut self, width: u16) -> Option<u16> {
        let wrap = self.wrap_width(width);
        let rows = self.display_rows(wrap).clamp(1, MAX_TEXT_ROWS as usize) as u16;
        Some(2 + self.completion_rows() + rows)
    }

    fn version(&self) -> u64 {
        self.version
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn type_text(editor: &mut Editor, text: &str) {
        for ch in text.chars() {
            editor.handle_key(key(KeyCode::Char(ch), KeyModifiers::empty()));
        }
    }

    fn buffer_text(buffer: &Buffer) -> String {
        let mut out = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    /// Mirrors the real command table, where `clear` sits at index 4.
    fn hints() -> Vec<CommandHint> {
        vec![
            CommandHint::new("help", "show help", ""),
            CommandHint::new("theme", "switch theme", "[dark|light]"),
            CommandHint::new("model", "switch model", "[name]"),
            CommandHint::new("mode", "toggle mode", ""),
            CommandHint::new("clear", "clear transcript", ""),
            CommandHint::new("stats", "show stats", ""),
            CommandHint::new("quit", "exit", ""),
        ]
    }

    #[test]
    fn ime_cursor_tracks_wide_text_and_disappears_without_focus() {
        let mut editor = Editor::new();
        editor.set_focused(true);
        let area = Rect::new(2, 5, 30, 5);
        let mut buf = Buffer::empty(Rect::new(0, 0, 40, 15));
        editor.set_text("中文");
        editor.render(&mut buf, area);
        let end = editor.cursor_position().expect("focused caret");
        editor.set_text("");
        editor.render(&mut buf, area);
        let start = editor.cursor_position().expect("empty caret");
        assert_eq!(end, (start.0 + 4, start.1));
        editor.set_focused(false);
        editor.render(&mut buf, area);
        assert_eq!(editor.cursor_position(), None);
    }

    #[test]
    fn rendering_one_filtered_completion_shows_that_command() {
        // Regression: the popup indexed the filtered index list with a hint
        // index, so a filter leaving fewer matches than the match's position
        // panicked (`len is 1 but the index is 4` for `/c` → `clear`).
        let mut editor = Editor::new();
        editor.set_hints(hints());
        type_text(&mut editor, "/c");
        assert_eq!(editor.completions(), vec![4]);

        let area = Rect::new(0, 0, 60, 12);
        let mut buf = Buffer::empty(area);
        editor.render(&mut buf, area);

        let text = buffer_text(&buf);
        assert!(text.contains("/clear"), "{text}");
        assert!(!text.contains("/theme"), "popup not filtered:\n{text}");
    }

    #[test]
    fn rendering_several_filtered_completions_shows_each_command() {
        let mut editor = Editor::new();
        editor.set_hints(hints());
        type_text(&mut editor, "/m");
        assert_eq!(editor.completions(), vec![2, 3]);

        let area = Rect::new(0, 0, 60, 12);
        let mut buf = Buffer::empty(area);
        editor.render(&mut buf, area);

        let text = buffer_text(&buf);
        assert!(text.contains("/model"), "{text}");
        assert!(text.contains("/mode"), "{text}");
        assert!(!text.contains("/clear"), "popup not filtered:\n{text}");

        // Completion rows appear above the bordered input box.
        let lines: Vec<&str> = text.lines().collect();
        let completion_row = lines
            .iter()
            .position(|line| line.contains("/model"))
            .expect("completion row");
        let box_top_row = lines
            .iter()
            .position(|line| line.contains('╭'))
            .expect("input box top border");
        assert!(
            completion_row < box_top_row,
            "completions must render above the input box:\n{text}"
        );
    }

    #[test]
    fn completion_rows_separate_the_command_from_its_description() {
        let mut editor = Editor::new();
        editor.set_hints(hints());
        type_text(&mut editor, "/h");

        let area = Rect::new(0, 0, 60, 12);
        let mut buf = Buffer::empty(area);
        editor.render(&mut buf, area);

        // The description column used to start where `/help` ended, running the
        // two together as `/helpShow keyboard shortcuts`.
        let text = buffer_text(&buf);
        assert!(text.contains("/help show help"), "{text}");
        assert!(!text.contains("/helpShow"), "{text}");
    }

    #[test]
    fn completion_descriptions_start_in_one_column() {
        let mut editor = Editor::new();
        editor.set_hints(vec![
            CommandHint::new("help", "show help", ""),
            CommandHint::new("model", "switch model", ""),
        ]);
        type_text(&mut editor, "/");

        let area = Rect::new(0, 0, 60, 12);
        let mut buf = Buffer::empty(area);
        editor.render(&mut buf, area);

        // Descriptions used to start wherever each name happened to end, which
        // left a short name's description out of line with a long one's. The
        // column is counted in characters: the selected row's `›` is three bytes
        // but one cell.
        let text = buffer_text(&buf);
        let column = |line: &str, needle: &str| {
            let byte = line.find(needle).expect("the description");
            line[..byte].chars().count()
        };
        let first = text.lines().next().expect("the first row");
        let second = text.lines().nth(1).expect("the second row");
        let one = column(first, "show help");
        let two = column(second, "switch model");

        assert_eq!(
            one,
            two,
            "the descriptions start in different columns ({one} vs {two}):\n{}",
            text.replace(' ', "·")
        );
        assert!(one > 2 + "/model".len(), "behind the widest name: {text}");
    }

    #[test]
    fn a_list_longer_than_the_popup_says_which_of_them_is_highlighted() {
        let mut editor = Editor::new();
        editor.set_hints(
            (0..12)
                .map(|index| CommandHint::new(format!("cmd{index:02}"), "does something", ""))
                .collect(),
        );
        type_text(&mut editor, "/");

        assert_eq!(
            editor.completion_rows(),
            MAX_COMPLETION_ROWS + 1,
            "the matches, capped, plus a row for the counter"
        );
        assert_eq!(
            editor.desired_height(60),
            Some(2 + MAX_COMPLETION_ROWS + 1 + 1)
        );

        let area = Rect::new(0, 0, 60, 20);
        let mut buf = Buffer::empty(area);
        editor.render(&mut buf, area);

        let text = buffer_text(&buf);
        assert!(text.contains("(1/12)"), "{text}");
    }

    #[test]
    fn the_list_follows_the_highlight_past_the_last_row() {
        let mut editor = Editor::new();
        editor.set_hints(
            (0..12)
                .map(|index| CommandHint::new(format!("cmd{index:02}"), "does something", ""))
                .collect(),
        );
        type_text(&mut editor, "/");
        for _ in 0..7 {
            editor.handle_key(key(KeyCode::Down, KeyModifiers::empty()));
        }

        let area = Rect::new(0, 0, 60, 20);
        let mut buf = Buffer::empty(area);
        editor.render(&mut buf, area);

        // The highlight used to walk off the bottom of a list that stayed put,
        // leaving nothing marked on screen.
        let text = buffer_text(&buf);
        assert!(text.contains("(8/12)"), "{text}");
        assert!(
            text.contains("› /cmd07"),
            "the highlighted command is on screen: {text}"
        );
        assert!(
            !text.contains("/cmd00"),
            "and the list has moved past its first rows: {text}"
        );
    }

    #[test]
    fn the_completion_list_is_drawn_above_the_frame() {
        let mut editor = Editor::new();
        editor.set_hints(hints());
        type_text(&mut editor, "/");

        let area = Rect::new(0, 0, 60, 8);
        let mut buf = Buffer::empty(area);
        editor.render(&mut buf, area);

        let text = buffer_text(&buf);
        let lines: Vec<&str> = text.lines().collect();
        // The list sits above the frame, outside the borders.
        assert!(lines[0].starts_with("› /help"), "{text}");
        assert!(lines[1].starts_with("  /theme"), "{text}");
        assert!(!text.contains("│› /help"), "{text}");
        // Frame rows sit below the list: top border, input, bottom border.
        assert!(lines[5].starts_with('╭'), "{text}");
        assert!(lines[6].starts_with("│› /"), "{text}");
        assert!(lines[7].starts_with('╰'), "{text}");
    }

    #[test]
    fn completion_popup_never_draws_over_the_input_line() {
        let mut editor = Editor::new();
        editor.set_hints(hints());
        type_text(&mut editor, "/");

        // The area is shorter than the popup wants; the frame keeps its borders
        // and one text row, and the list takes whatever row is left above it.
        let area = Rect::new(0, 0, 40, 4);
        let mut buf = Buffer::empty(area);
        editor.render(&mut buf, area);

        let text = buffer_text(&buf);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].contains("/help"), "{text}");
        assert!(lines[1].starts_with('╭'), "{text}");
        assert!(lines[2].starts_with("│› /"), "{text}");
        assert!(lines[3].starts_with('╰'), "{text}");
    }

    #[test]
    fn enter_on_the_menu_runs_the_highlighted_command() {
        // `/c` leaves one match, and Enter must run it rather than sending the
        // two characters `/c` as a prompt.
        let mut editor = Editor::new();
        editor.set_hints(hints());
        type_text(&mut editor, "/c");

        assert_eq!(
            editor.handle_key(key(KeyCode::Enter, KeyModifiers::empty())),
            KeyResult::Handled
        );
        assert_eq!(editor.take_submitted().as_deref(), Some("/clear"));
        assert!(editor.is_empty(), "the input should be consumed");
    }

    #[test]
    fn enter_on_the_menu_runs_the_highlighted_match() {
        let mut editor = Editor::new();
        editor.set_hints(hints());
        type_text(&mut editor, "/m");
        assert_eq!(editor.completions(), vec![2, 3]);

        // The first match is `/model`; Down moves to `/mode`.
        editor.handle_key(key(KeyCode::Down, KeyModifiers::empty()));
        editor.handle_key(key(KeyCode::Enter, KeyModifiers::empty()));
        assert_eq!(editor.take_submitted().as_deref(), Some("/mode"));
    }

    #[test]
    fn enter_with_arguments_typed_sends_them_as_written() {
        let mut editor = Editor::new();
        editor.set_hints(hints());
        // A space closes the menu, so Enter goes back to sending the text.
        type_text(&mut editor, "/theme light");
        assert!(editor.completions().is_empty());

        editor.handle_key(key(KeyCode::Enter, KeyModifiers::empty()));
        assert_eq!(editor.take_submitted().as_deref(), Some("/theme light"));
    }

    #[test]
    fn tab_fills_the_command_in_without_running_it() {
        let mut editor = Editor::new();
        editor.set_hints(hints());
        type_text(&mut editor, "/t");

        editor.handle_key(key(KeyCode::Tab, KeyModifiers::empty()));
        assert_eq!(editor.text(), "/theme ", "arguments stay typeable");
        assert_eq!(editor.take_submitted(), None, "Tab must not run it");
    }

    #[test]
    fn alt_enter_still_inserts_a_newline_while_the_menu_is_open() {
        let mut editor = Editor::new();
        editor.set_hints(hints());
        type_text(&mut editor, "/t");

        editor.handle_key(key(KeyCode::Enter, KeyModifiers::ALT));
        assert_eq!(editor.take_submitted(), None);
        assert!(editor.completions().is_empty(), "the menu closes");
    }

    #[test]
    fn only_the_first_row_carries_the_prompt_marker() {
        // Alt+Enter makes a second logical line, which must be indented rather
        // than marked, the way the transcript echoes a multi-line prompt.
        let mut editor = Editor::new();
        type_text(&mut editor, "one");
        editor.handle_key(key(KeyCode::Enter, KeyModifiers::ALT));
        type_text(&mut editor, "two");

        let area = Rect::new(0, 0, 40, 8);
        let mut buf = Buffer::empty(area);
        editor.render(&mut buf, area);

        let text = buffer_text(&buf);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[1].starts_with("│› one"), "{text}");
        assert!(lines[2].starts_with("│  two"), "{text}");
        assert!(!text.contains("› two"), "the second line is marked: {text}");

        // A wrapped row is indented the same way.
        let mut long = Editor::new();
        type_text(&mut long, &"word ".repeat(30));
        let area = Rect::new(0, 0, 30, 8);
        let mut buf = Buffer::empty(area);
        long.render(&mut buf, area);

        let text = buffer_text(&buf);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[1].starts_with("│› word"), "{text}");
        assert!(lines[2].starts_with("│  word"), "{text}");
        assert_eq!(text.matches('›').count(), 1, "{text}");
    }

    #[test]
    fn a_scrolled_prompt_drops_the_marker() {
        // The marker belongs to the first row of the input; once that row has
        // scrolled out of the frame, no visible row may claim it.
        let mut editor = Editor::new();
        for index in 0..12 {
            type_text(&mut editor, "line");
            if index < 11 {
                editor.handle_key(key(KeyCode::Enter, KeyModifiers::ALT));
            }
        }
        assert_eq!(editor.lines.len(), 12);

        let area = Rect::new(0, 0, 40, 6);
        let mut buf = Buffer::empty(area);
        editor.render(&mut buf, area);

        let text = buffer_text(&buf);
        assert!(text.contains("line"), "{text}");
        assert!(!text.contains('›'), "{text}");
    }

    #[test]
    fn typing_and_submitting() {
        let mut editor = Editor::new();
        type_text(&mut editor, "hello");
        assert_eq!(editor.text(), "hello");

        assert_eq!(
            editor.handle_key(key(KeyCode::Enter, KeyModifiers::empty())),
            KeyResult::Handled
        );
        assert_eq!(editor.take_submitted().as_deref(), Some("hello"));
        assert!(editor.is_empty());
        assert_eq!(editor.take_submitted(), None);
    }

    #[test]
    fn empty_submit_is_ignored() {
        let mut editor = Editor::new();
        assert_eq!(
            editor.handle_key(key(KeyCode::Enter, KeyModifiers::empty())),
            KeyResult::Ignored
        );
    }

    #[test]
    fn alt_enter_inserts_a_newline() {
        let mut editor = Editor::new();
        type_text(&mut editor, "a");
        editor.handle_key(key(KeyCode::Enter, KeyModifiers::ALT));
        type_text(&mut editor, "b");
        assert_eq!(editor.text(), "a\nb");
        assert_eq!(editor.lines.len(), 2);
    }

    #[test]
    fn backspace_joins_lines() {
        let mut editor = Editor::new();
        type_text(&mut editor, "a");
        editor.handle_key(key(KeyCode::Enter, KeyModifiers::ALT));
        type_text(&mut editor, "b");
        editor.handle_key(key(KeyCode::Home, KeyModifiers::empty()));
        editor.handle_key(key(KeyCode::Backspace, KeyModifiers::empty()));
        assert_eq!(editor.text(), "ab");
    }

    #[test]
    fn history_round_trip() {
        let mut editor = Editor::new();
        editor.push_history("first");
        editor.push_history("second");

        editor.handle_key(key(KeyCode::Up, KeyModifiers::empty()));
        assert_eq!(editor.text(), "second");
        editor.handle_key(key(KeyCode::Up, KeyModifiers::empty()));
        assert_eq!(editor.text(), "first");
        editor.handle_key(key(KeyCode::Down, KeyModifiers::empty()));
        assert_eq!(editor.text(), "second");
        editor.handle_key(key(KeyCode::Down, KeyModifiers::empty()));
        assert_eq!(editor.text(), "");
    }

    #[test]
    fn undo_and_redo_step_through_edits() {
        let mut editor = Editor::new();
        type_text(&mut editor, "abc");
        editor.handle_key(key(KeyCode::Char('z'), KeyModifiers::CONTROL));
        assert_eq!(editor.text(), "ab");
        editor.handle_key(key(KeyCode::Char('y'), KeyModifiers::CONTROL));
        assert_eq!(editor.text(), "abc");
    }

    #[test]
    fn kill_word_back_removes_one_word() {
        let mut editor = Editor::new();
        type_text(&mut editor, "hello world");
        editor.handle_key(key(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(editor.text(), "hello ");
    }

    #[test]
    fn kill_to_line_start_removes_prefix() {
        let mut editor = Editor::new();
        type_text(&mut editor, "hello");
        editor.handle_key(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(editor.text(), "");
    }

    #[test]
    fn completion_appears_and_tab_accepts() {
        let mut editor = Editor::new();
        editor.set_hints(vec![
            CommandHint::new("help", "show help", ""),
            CommandHint::new("theme", "switch theme", "[dark|light]"),
        ]);

        type_text(&mut editor, "/");
        assert_eq!(editor.completions().len(), 2);

        type_text(&mut editor, "th");
        assert_eq!(editor.completions().len(), 1);

        assert_eq!(
            editor.handle_key(key(KeyCode::Tab, KeyModifiers::empty())),
            KeyResult::Handled
        );
        assert_eq!(editor.text(), "/theme ");
    }

    #[test]
    fn escape_dismisses_completions() {
        let mut editor = Editor::new();
        editor.set_hints(vec![CommandHint::new("help", "show help", "")]);
        type_text(&mut editor, "/");
        assert_eq!(editor.completions().len(), 1);
        editor.handle_key(key(KeyCode::Esc, KeyModifiers::empty()));
        assert!(editor.completions().is_empty());
    }

    #[test]
    fn paste_collapses_multiline_into_claude_badge_and_expands_on_submit() {
        let mut editor = Editor::new();
        let ten_lines = (1..=10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        editor.insert_paste(&ten_lines);

        let area = Rect::new(0, 0, 50, 5);
        let mut buf = Buffer::empty(area);
        editor.render(&mut buf, area);
        let rendered = buffer_text(&buf);
        assert!(
            rendered.contains("[Pasted text #1 +9 lines]"),
            "expected Claude-style badge:\n{rendered}"
        );
        assert_eq!(editor.lines.len(), 1);
        assert_eq!(editor.text(), ten_lines);

        editor.handle_key(key(KeyCode::Enter, KeyModifiers::empty()));
        assert_eq!(editor.take_submitted().as_deref(), Some(ten_lines.as_str()));
        assert!(editor.is_empty());
    }

    #[test]
    fn paste_badges_handle_singular_trailing_newline_and_long_single_line() {
        let mut editor = Editor::new();
        editor.insert_paste("line one\nline two\n");
        let area = Rect::new(0, 0, 60, 5);
        let mut buf = Buffer::empty(area);
        editor.render(&mut buf, area);
        let rendered = buffer_text(&buf);
        assert!(
            rendered.contains("[Pasted text #1 +1 line]"),
            "expected singular +1 line:\n{rendered}"
        );
        assert_eq!(editor.text(), "line one\nline two\n");

        // Short single-line paste stays inline without a badge.
        let mut inline = Editor::new();
        inline.insert_paste("short paste");
        let mut buf = Buffer::empty(area);
        inline.render(&mut buf, area);
        let rendered = buffer_text(&buf);
        assert!(rendered.contains("short paste"), "{rendered}");
        assert!(!rendered.contains("[Pasted text"), "{rendered}");

        // Long single-line paste collapses without a `+N lines` suffix.
        let mut long = Editor::new();
        let payload = "x".repeat(PASTE_COLLAPSE_CHAR_THRESHOLD);
        long.insert_paste(&payload);
        let mut buf = Buffer::empty(area);
        long.render(&mut buf, area);
        let rendered = buffer_text(&buf);
        assert!(rendered.contains("[Pasted text #1]"), "{rendered}");
        assert_eq!(long.text(), payload);
    }

    #[test]
    fn paste_badge_edits_atomically_supports_multiple_pastes_and_undo() {
        let mut editor = Editor::new();
        type_text(&mut editor, "before ");
        editor.insert_paste("a1\na2");
        type_text(&mut editor, " mid ");
        editor.insert_paste("b1\nb2\nb3");
        type_text(&mut editor, " after");

        let area = Rect::new(0, 0, 80, 6);
        let mut buf = Buffer::empty(area);
        editor.render(&mut buf, area);
        let rendered = buffer_text(&buf);
        assert!(rendered.contains("[Pasted text #1 +1 line]"), "{rendered}");
        assert!(rendered.contains("[Pasted text #2 +2 lines]"), "{rendered}");
        assert_eq!(editor.text(), "before a1\na2 mid b1\nb2\nb3 after");

        // Move back past " after" and delete the second badge in one Backspace.
        for _ in 0.." after".len() {
            editor.handle_key(key(KeyCode::Left, KeyModifiers::empty()));
        }
        editor.handle_key(key(KeyCode::Backspace, KeyModifiers::empty()));
        assert_eq!(editor.text(), "before a1\na2 mid  after");

        // Undo restores the deleted badge with its full original payload.
        editor.handle_key(key(KeyCode::Char('z'), KeyModifiers::CONTROL));
        assert_eq!(editor.text(), "before a1\na2 mid b1\nb2\nb3 after");

        // Submitting resets paste numbering back to #1 for the next prompt.
        editor.handle_key(key(KeyCode::Enter, KeyModifiers::empty()));
        assert_eq!(
            editor.take_submitted().as_deref(),
            Some("before a1\na2 mid b1\nb2\nb3 after")
        );
        editor.insert_paste("c1\nc2");
        let mut buf = Buffer::empty(area);
        editor.render(&mut buf, area);
        assert!(buffer_text(&buf).contains("[Pasted text #1 +1 line]"));
    }

    #[test]
    fn history_round_trip_preserves_stashed_paste_badge() {
        let mut editor = Editor::new();
        editor.push_history("previous prompt");
        editor.insert_paste("draft1\ndraft2");

        editor.handle_key(key(KeyCode::Up, KeyModifiers::empty()));
        assert_eq!(editor.text(), "previous prompt");
        editor.handle_key(key(KeyCode::Down, KeyModifiers::empty()));
        assert_eq!(editor.text(), "draft1\ndraft2");

        let area = Rect::new(0, 0, 50, 5);
        let mut buf = Buffer::empty(area);
        editor.render(&mut buf, area);
        assert!(buffer_text(&buf).contains("[Pasted text #1 +1 line]"));
    }

    #[test]
    fn narrow_terminal_renders_paste_badge_without_panicking() {
        let mut editor = Editor::new();
        editor.insert_paste("l1\nl2\nl3");
        let area = Rect::new(0, 0, 12, 5);
        let mut buf = Buffer::empty(area);
        editor.render(&mut buf, area);
        let rendered = buffer_text(&buf);
        assert!(rendered.contains("[Pasted"), "{rendered}");
    }

    #[test]
    fn desired_height_grows_with_wrapping_then_caps() {
        let mut editor = Editor::new();
        type_text(&mut editor, "short");
        assert_eq!(editor.desired_height(40), Some(3));

        let mut long = Editor::new();
        type_text(&mut long, &"word ".repeat(60));
        let height = long.desired_height(40).unwrap();
        assert_eq!(height, 2 + MAX_TEXT_ROWS);
    }

    #[test]
    fn completion_rows_are_included_in_height() {
        let mut editor = Editor::new();
        editor.set_hints(vec![
            CommandHint::new("help", "a", ""),
            CommandHint::new("model", "b", ""),
        ]);
        type_text(&mut editor, "/");
        assert_eq!(editor.desired_height(40), Some(2 + 2 + 1));
    }

    #[test]
    fn wraps_long_logical_lines() {
        let atoms: Vec<Atom> = "one two three four five".chars().map(Atom::Char).collect();
        let pastes = HashMap::new();
        let segments = wrap_atoms(&atoms, &pastes, 10);
        assert!(segments.len() >= 3);
        for (start, end) in &segments {
            assert!(start <= end);
            let text: String = atoms[*start..*end]
                .iter()
                .map(|atom| match atom {
                    Atom::Char(ch) => *ch,
                    Atom::Paste(_) => unreachable!(),
                })
                .collect();
            assert!(display_width(&text) <= 10);
        }
    }

    #[test]
    fn wrap_covers_every_character_exactly_once() {
        let atoms: Vec<Atom> = "alpha beta gamma".chars().map(Atom::Char).collect();
        let pastes = HashMap::new();
        let segments = wrap_atoms(&atoms, &pastes, 7);
        let rebuilt: String = segments
            .iter()
            .flat_map(|&(start, end)| &atoms[start..end])
            .map(|atom| match atom {
                Atom::Char(ch) => *ch,
                Atom::Paste(_) => unreachable!(),
            })
            .collect();
        assert_eq!(rebuilt, "alpha beta gamma");
    }
}
