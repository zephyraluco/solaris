//! Top-level session page container: vertical split of [`TranscriptContainer`]
//! (top) and [`BottomDock`] (bottom).

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use solaris_tui::components::editor::Editor;
use solaris_tui::components::welcome::WelcomeData;
use solaris_tui::layout::{self, Axis, Entry};
use solaris_tui::selection::SelectionHandle;
use solaris_tui::theme::Theme;

use super::bottom_dock::BottomDock;
use super::transcript_pane::TranscriptContainer;
use solaris_tui::util::truncate_to_width;

use crate::tui::state::{NoticeKind, SessionState};

/// Main session screen composed from two containers: transcript + bottom dock.
pub(crate) struct SessionContainer {
    pub(crate) transcript: TranscriptContainer,
    pub(crate) bottom: BottomDock,
}

impl SessionContainer {
    pub(crate) fn new(editor: Editor, theme: &Theme) -> Self {
        Self {
            transcript: TranscriptContainer::new(),
            bottom: BottomDock::new(editor, theme),
        }
    }

    pub(crate) fn set_theme(&mut self, theme: &Theme) {
        self.transcript.invalidate();
        self.bottom.set_theme(theme);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        session: &mut SessionState,
        theme: &Theme,
        spinner: Option<u16>,
        welcome: Option<&WelcomeData>,
        selection: &SelectionHandle,
        notice: Option<(NoticeKind, &str)>,
    ) {
        if area.width < 12 || area.height < 4 {
            self.transcript.set_area(Rect::default());
            self.transcript.cancel_interactions();
            return;
        }

        let notice_height = u16::from(notice.is_some());
        let max_bottom = area.height - 1 - notice_height;
        let bottom_height = self
            .bottom
            .desired_height(area.width)
            .clamp(3.min(max_bottom), max_bottom);
        let rows = layout::split(
            area,
            Axis::Vertical,
            &[
                Entry::auto().grow(1).min(1),
                Entry::px(notice_height),
                Entry::px(bottom_height),
            ],
        );

        self.transcript
            .render(buf, rows[0], session, theme, spinner, welcome, selection);
        if let Some((kind, text)) = notice {
            let style = match kind {
                NoticeKind::Error => Style::default()
                    .fg(theme.error)
                    .add_modifier(Modifier::BOLD),
                NoticeKind::Warning => Style::default().fg(theme.warning),
                NoticeKind::Info => Style::default().fg(theme.muted),
            };
            let text = format!(" {} {text}", kind.marker());
            buf.set_string(
                rows[1].x,
                rows[1].y,
                truncate_to_width(&text, usize::from(rows[1].width), "…"),
                style,
            );
        }
        self.bottom.render(buf, rows[2]);
    }
}
