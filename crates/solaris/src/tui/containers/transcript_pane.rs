//! Main transcript viewport container: scrolling, selection registration, and
//! collapsible / subagent click interaction.

use crossterm::event::MouseEvent;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use solaris_tui::components::collapsible::CollapsibleInteraction;
use solaris_tui::components::welcome::WelcomeData;
use solaris_tui::selection::SelectionHandle;
use solaris_tui::theme::Theme;

use crate::tui::state::SessionState;
use crate::tui::view::transcript::{CollapsibleHeader, TranscriptView};

/// Container owning the main transcript viewport and its mouse interaction state.
pub(crate) struct TranscriptContainer {
    view: TranscriptView,
    last_area: Rect,
    collapsible_mouse: CollapsibleInteraction<(usize, usize, bool)>,
}

/// Shared read-only inputs for rendering the transcript pane.
pub(crate) struct TranscriptRender<'a> {
    pub(crate) theme: &'a Theme,
    pub(crate) spinner: Option<u16>,
    pub(crate) welcome: Option<&'a WelcomeData>,
    pub(crate) selection: &'a SelectionHandle,
}

impl TranscriptContainer {
    pub(crate) fn new() -> Self {
        Self {
            view: TranscriptView::new(),
            last_area: Rect::default(),
            collapsible_mouse: CollapsibleInteraction::default(),
        }
    }

    pub(crate) fn area(&self) -> Rect {
        self.last_area
    }

    pub(crate) fn set_area(&mut self, area: Rect) {
        self.last_area = area;
    }

    pub(crate) fn invalidate(&mut self) {
        self.view.invalidate();
    }

    pub(crate) fn cancel_interactions(&mut self) {
        self.collapsible_mouse.cancel();
        self.view.cancel_subagent_interaction();
    }

    pub(crate) fn cancel_collapsible(&mut self) {
        self.collapsible_mouse.cancel();
    }

    pub(crate) fn collapsible_at(&self, row: usize) -> Option<CollapsibleHeader> {
        self.view.collapsible_at(row)
    }

    pub(crate) fn collapsible_mouse_mut(
        &mut self,
    ) -> &mut CollapsibleInteraction<(usize, usize, bool)> {
        &mut self.collapsible_mouse
    }

    pub(crate) fn handle_subagent_mouse(
        &mut self,
        event: MouseEvent,
        scroll: usize,
        selected: bool,
    ) -> (bool, Option<(usize, usize)>) {
        self.view
            .handle_subagent_mouse(event, self.last_area, scroll, selected)
    }

    pub(crate) fn render(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        session: &mut SessionState,
        ctx: &TranscriptRender<'_>,
    ) {
        self.last_area = area;
        if area.width == 0 || area.height == 0 {
            return;
        }

        ctx.selection.borrow_mut().release_document();
        let lines = self.view.lines_with_optional_welcome(
            session,
            area,
            ctx.theme,
            ctx.spinner,
            ctx.welcome,
        );

        let visible = area.height as usize;
        let max_scroll = lines.len().saturating_sub(visible);

        if session.follow_end {
            session.scroll = max_scroll;
        }
        session.scroll = session.scroll.min(max_scroll);
        // Re-arm following once the view is back at the bottom.
        if session.scroll >= max_scroll {
            session.follow_end = true;
        }

        for (row, line) in lines.iter().skip(session.scroll).take(visible).enumerate() {
            buf.set_line(area.x, area.y + row as u16, line, area.width);
        }
        ctx.selection
            .borrow_mut()
            .set_document(area, session.scroll, self.view.document());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::state::Turn;
    use solaris_tui::selection::Selection;
    use std::sync::Arc;

    #[test]
    fn streaming_reuses_the_viewport_document_until_a_reader_keeps_a_snapshot() {
        let mut pane = TranscriptContainer::new();
        let mut session = SessionState::new();
        session.turns.push(Turn {
            prompt: "history".into(),
            complete: true,
            ..Default::default()
        });
        session.turns.push(Turn {
            prompt: "next".into(),
            ..Default::default()
        });
        let selection = Selection::handle();
        let area = Rect::new(0, 0, 80, 24);
        let theme = Theme::dark();
        let ctx = TranscriptRender {
            theme: &theme,
            spinner: None,
            welcome: None,
            selection: &selection,
        };
        let mut render = |pane: &mut TranscriptContainer, chunk: &str| {
            session.active_turn_mut().unwrap().push_text(chunk);
            session.bump();
            pane.render(&mut Buffer::empty(area), area, &mut session, &ctx);
        };
        render(&mut pane, "alpha");
        let first = Arc::as_ptr(&pane.view.document());
        render(&mut pane, " beta");
        let snapshot = pane.view.document();
        assert_eq!(Arc::as_ptr(&snapshot), first);
        render(&mut pane, " gamma");
        let current = pane.view.document();
        assert!(!Arc::ptr_eq(&snapshot, &current));
        assert!(!snapshot.rows().iter().any(|row| row.text.contains("gamma")));
        assert!(current.rows().iter().any(|row| row.text.contains("gamma")));
    }
}
