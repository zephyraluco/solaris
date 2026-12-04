//! The TUI driver: a root component, an overlay stack, and the event loop.
//!
//! This crate owns the event loop (unlike a CLI-owned loop), so an application
//! only has to implement [`Component`] and hand it to [`Tui::set_root`].
//!
//! Input routing is deliberately single-path: while any overlay is visible it
//! captures every key and mouse event, and only the root sees input otherwise.
//!
//! Selection cuts across that path rather than joining it: it observes every
//! pointer event on the way through and paints itself over the finished frame,
//! so any cell the app or an overlay drew can be dragged over and copied.

use std::cell::{Cell, RefCell};
use std::io;
use std::rc::Rc;
use std::time::{Duration, Instant};

use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::widgets::{Clear, Widget};

use crate::component::Component;
use crate::overlay::{self, OverlayOptions};
use crate::paste_burst::{BurstAction, FlushedBurst, PasteBurst};
use crate::selection::{Selection, SelectionHandle};
use crate::terminal::PiTerminal;
use crate::util::rect_contains;

/// Queue of overlays the root component wants opened.
pub type OverlayQueue = Rc<RefCell<Vec<(Box<dyn Component>, OverlayOptions)>>>;

/// Flag the root component raises to leave the event loop.
pub type QuitFlag = Rc<Cell<bool>>;

struct OverlayEntry {
    component: Box<dyn Component>,
    options: OverlayOptions,
    rect: Rect,
}

/// Owns the component tree and drives rendering/input.
pub struct Tui {
    root: Option<Box<dyn Component>>,
    overlays: Vec<OverlayEntry>,
    queue: OverlayQueue,
    quit: QuitFlag,
    overlay_flag: Rc<Cell<bool>>,
    selection: SelectionHandle,
    paste_burst: PasteBurst,
    poll_interval: Duration,
}

impl Default for Tui {
    fn default() -> Self {
        Self::new()
    }
}

impl Tui {
    /// A TUI with no root component yet.
    pub fn new() -> Self {
        Self {
            root: None,
            overlays: Vec::new(),
            queue: Rc::new(RefCell::new(Vec::new())),
            quit: Rc::new(Cell::new(false)),
            overlay_flag: Rc::new(Cell::new(false)),
            selection: Selection::handle(),
            paste_burst: PasteBurst::new(),
            poll_interval: Duration::from_millis(16),
        }
    }

    /// Set the root component, which fills the whole terminal.
    pub fn set_root(&mut self, root: Box<dyn Component>) {
        self.root = Some(root);
    }

    /// Handle used by the root component to open overlays.
    pub fn overlay_queue(&self) -> OverlayQueue {
        Rc::clone(&self.queue)
    }

    /// Handle used by the root component to request exit.
    pub fn quit_flag(&self) -> QuitFlag {
        Rc::clone(&self.quit)
    }

    /// Handle reporting whether an overlay is currently visible.
    ///
    /// The root component reads this to drop focus while a dialog is modal,
    /// even when the dialog is dismissed by a click outside of it.
    pub fn overlay_flag(&self) -> Rc<Cell<bool>> {
        Rc::clone(&self.overlay_flag)
    }

    /// Handle giving the application access to the screen selection.
    ///
    /// The driver tracks the drag and extracts the text; the application sets
    /// the highlight colours and decides what to do with a finished selection.
    pub fn selection(&self) -> SelectionHandle {
        Rc::clone(&self.selection)
    }

    /// Run until the quit flag is raised.
    pub fn run(&mut self, terminal: &mut PiTerminal) -> io::Result<()> {
        let result = self.run_loop(terminal);
        self.shutdown_components(result)
    }
    fn shutdown_components(&mut self, mut result: io::Result<()>) -> io::Result<()> {
        for overlay in &mut self.overlays {
            let cleanup = overlay.component.shutdown();
            if result.is_ok() {
                result = cleanup;
            }
        }
        if let Some(root) = &mut self.root {
            let cleanup = root.shutdown();
            if result.is_ok() {
                result = cleanup;
            }
        }
        result
    }
    fn run_loop(&mut self, terminal: &mut PiTerminal) -> io::Result<()> {
        let mut force_first_frame = true;

        while !self.quit.get() {
            let mut dirty = force_first_frame;
            force_first_frame = false;

            // Overlays requested by the root are promoted during render; a
            // non-empty queue therefore means this frame must be drawn.
            if !self.queue.borrow().is_empty() {
                dirty = true;
            }

            let poll_timeout = self
                .paste_burst
                .poll_timeout(Instant::now())
                .map_or(self.poll_interval, |timeout| {
                    timeout.min(self.poll_interval)
                });

            if event::poll(poll_timeout)? {
                let started = Instant::now();
                let mut processed = 0usize;
                loop {
                    let overlays = self.overlays.len();
                    let ev = event::read()?;
                    let has_more = event::poll(Duration::ZERO)?;
                    dirty |= self.handle_terminal_event(ev, has_more, Instant::now());
                    processed += 1;
                    let limit = if self.paste_burst.is_active() {
                        2048
                    } else {
                        64
                    };
                    if self.quit.get()
                        || overlays != self.overlays.len()
                        || !self.queue.borrow().is_empty()
                        || processed >= limit
                        || (!self.paste_burst.is_active()
                            && started.elapsed() >= Duration::from_millis(2))
                        || !has_more
                    {
                        break;
                    }
                }
            }

            if self.flush_paste_burst_if_due(Instant::now()) {
                dirty = true;
            }

            if self.tick() {
                dirty = true;
            }

            if dirty {
                self.draw(terminal)?;
            }
        }

        Ok(())
    }

    fn dispatch_flushed_burst(&mut self, flushed: FlushedBurst) -> bool {
        match flushed {
            FlushedBurst::Keys(keys) => {
                let any = !keys.is_empty();
                for key in keys {
                    self.handle_key(key);
                }
                any
            }
            FlushedBurst::Paste(text) => {
                self.handle_paste(&text);
                true
            }
        }
    }

    fn flush_paste_burst_if_due(&mut self, now: Instant) -> bool {
        match self.paste_burst.flush_if_due(now) {
            Some(flushed) => self.dispatch_flushed_burst(flushed),
            None => false,
        }
    }

    fn handle_terminal_event(&mut self, event: Event, has_more_queued: bool, now: Instant) -> bool {
        match event {
            Event::Key(key) if key.kind == KeyEventKind::Release => false,
            Event::Key(key) => match self.paste_burst.on_key(key, has_more_queued, now) {
                BurstAction::Buffered => false,
                BurstAction::PassThrough(key) => {
                    self.handle_key(key);
                    true
                }
                BurstAction::Flush { flushed, next_key } => {
                    let mut dirty = self.dispatch_flushed_burst(flushed);
                    if let Some(next) = next_key {
                        self.handle_key(next);
                        dirty = true;
                    }
                    dirty
                }
            },
            Event::Mouse(mouse) => {
                if let Some(flushed) = self.paste_burst.flush() {
                    self.dispatch_flushed_burst(flushed);
                }
                self.handle_mouse(mouse);
                true
            }
            Event::Paste(text) => {
                if let Some(flushed) = self.paste_burst.flush() {
                    self.dispatch_flushed_burst(flushed);
                }
                self.handle_paste(&text);
                true
            }
            Event::Resize(_, _) => true,
            _ => false,
        }
    }

    fn draw<W: io::Write>(
        &mut self,
        terminal: &mut ratatui::Terminal<ratatui::backend::CrosstermBackend<W>>,
    ) -> io::Result<()> {
        crate::terminal::draw_frame(terminal, |frame| {
            let area = frame.area();
            self.render(frame.buffer_mut(), area);
            // A modal view without an input anchor must not reuse the root's.
            let cursor = if let Some(entry) = self.overlays.last() {
                entry
                    .component
                    .cursor_position()
                    .filter(|&(x, y)| rect_contains(entry.rect, x, y))
            } else {
                self.root.as_ref().and_then(|root| root.cursor_position())
            };
            cursor.filter(|&(x, y)| rect_contains(area, x, y))
        })
    }

    /// Render the root component and then every overlay, bottom to top.
    pub fn render(&mut self, buf: &mut Buffer, area: Rect) {
        self.selection.borrow_mut().set_area(area);

        // Promote overlays queued by the root since the previous frame, then
        // refresh the visibility flag the root reads to drop focus.
        for (component, options) in self.queue.borrow_mut().drain(..) {
            self.overlays.push(OverlayEntry {
                component,
                options,
                rect: Rect::default(),
            });
        }
        self.overlay_flag.set(!self.overlays.is_empty());

        match self.root.as_mut() {
            Some(root) => root.render(buf, area),
            None => buf.set_style(area, Style::default()),
        }

        let mut last_visible = None;
        for (index, entry) in self.overlays.iter_mut().enumerate() {
            let resolved_width = overlay::resolve_width(area, &entry.options);
            let desired_height = if entry.options.height.is_none() {
                entry.component.desired_height(resolved_width)
            } else {
                None
            };
            let rect = overlay::resolve_with_desired_height(area, &entry.options, desired_height);
            entry.rect = rect;
            if rect.width > 0 && rect.height > 0 {
                last_visible = Some(index);
            }
        }

        for (index, entry) in self.overlays.iter_mut().enumerate() {
            let rect = entry.rect;
            if rect.width > 0 && rect.height > 0 {
                // Dim the entire canvas once right before drawing the topmost
                // visible overlay so stacked modals do not re-scan the buffer.
                if last_visible == Some(index) {
                    for y in area.y..area.bottom() {
                        for x in area.x..area.right() {
                            buf[(x, y)].modifier.insert(Modifier::DIM);
                        }
                    }
                }
                // Opaque overlay: hide whatever is underneath.
                Clear.render(rect, buf);
                entry.component.render(buf, rect);
            }
        }

        // The selection paints over the finished frame, so it covers the root
        // and every overlay, and it records what each row now says.
        let overlay_rects = self
            .overlays
            .iter()
            .map(|entry| entry.rect)
            .filter(|rect| rect.width > 0 && rect.height > 0)
            .collect();
        let mut selection = self.selection.borrow_mut();
        selection.set_overlays(overlay_rects);
        selection.highlight(buf);
    }

    /// Route a key event. Overlays are modal and swallow everything except
    /// `Ctrl+C` while an active text selection is being copied.
    pub fn handle_key(&mut self, key: KeyEvent) {
        if !self.overlays.is_empty()
            && self.selection.borrow().is_active()
            && key.code == KeyCode::Char('c')
            && key.modifiers.contains(KeyModifiers::CONTROL)
        {
            if let Some(root) = self.root.as_mut() {
                root.handle_key(key);
            }
            return;
        }

        if let Some(top) = self.overlays.last_mut() {
            let result = top.component.handle_key(key);
            if result.is_close() || top.component.is_finished() {
                self.pop_top_overlay();
            }
            return;
        }

        if let Some(root) = self.root.as_mut() {
            root.handle_key(key);
        }
    }

    /// Route a mouse event. A left click outside the top overlay closes it.
    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        // The selection watches first: it has to see the whole drag even when a
        // component below consumes the press, and even when the press lands on
        // an overlay.
        self.selection.borrow_mut().handle_mouse(mouse);

        if let Some(top) = self.overlays.last_mut() {
            let inside = rect_contains(top.rect, mouse.column, mouse.row);
            if !inside {
                if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
                    self.pop_top_overlay();
                }
                return;
            }
            top.component.handle_mouse(mouse);
            if top.component.is_finished() {
                self.pop_top_overlay();
            }
            return;
        }

        if let Some(root) = self.root.as_mut() {
            root.handle_mouse(mouse);
        }
    }

    /// Route a paste payload to the overlay or the root.
    pub fn handle_paste(&mut self, text: &str) {
        if let Some(top) = self.overlays.last_mut() {
            let result = top.component.handle_paste(text);
            if result.is_close() || top.component.is_finished() {
                self.pop_top_overlay();
            }
            return;
        }

        if let Some(root) = self.root.as_mut() {
            root.handle_paste(text);
        }
    }

    /// Tick the tree; returns whether a redraw is needed.
    pub fn tick(&mut self) -> bool {
        let mut dirty = false;
        if let Some(root) = self.root.as_mut()
            && root.tick()
        {
            dirty = true;
        }
        for entry in self.overlays.iter_mut() {
            if entry.component.tick() {
                dirty = true;
            }
        }
        let before = self.overlays.len();
        let mut kept = Vec::with_capacity(before);
        for mut entry in self.overlays.drain(..) {
            if entry.component.is_finished() {
                let _ = entry.component.shutdown();
            } else {
                kept.push(entry);
            }
        }
        self.overlays = kept;
        if self.overlays.len() != before {
            self.overlay_flag.set(!self.overlays.is_empty());
            dirty = true;
        }
        dirty
    }

    fn pop_top_overlay(&mut self) {
        if let Some(mut entry) = self.overlays.pop() {
            let _ = entry.component.shutdown();
        }
        self.overlay_flag.set(!self.overlays.is_empty());
    }
}

/// Marker component used by tests and applications that need an inert root.
pub struct EmptyComponent;

impl Component for EmptyComponent {
    fn render(&mut self, _buf: &mut Buffer, _area: Rect) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_os = "windows"))]
    struct SharedEditor(Rc<RefCell<crate::components::Editor>>);

    #[cfg(not(target_os = "windows"))]
    impl Component for SharedEditor {
        fn render(&mut self, buf: &mut Buffer, area: Rect) {
            self.0.borrow_mut().render(buf, area);
            if let Some(position) = self.cursor_position() {
                assert!(
                    buf[position]
                        .modifier
                        .contains(ratatui::style::Modifier::REVERSED)
                );
            }
        }

        fn cursor_position(&self) -> Option<(u16, u16)> {
            self.0.borrow().cursor_position()
        }
    }

    #[test]
    fn shutdown_runs_even_after_an_error_and_preserves_the_primary_failure() {
        struct Probe(Rc<Cell<bool>>);
        impl Component for Probe {
            fn render(&mut self, _: &mut Buffer, _: Rect) {}
            fn shutdown(&mut self) -> io::Result<()> {
                self.0.set(true);
                Err(io::Error::other("save failed"))
            }
        }
        let called = Rc::new(Cell::new(false));
        let mut tui = Tui::new();
        tui.set_root(Box::new(Probe(called.clone())));
        let error = tui
            .shutdown_components(Err(io::Error::other("draw failed")))
            .unwrap_err();
        assert!(called.get());
        assert_eq!(error.to_string(), "draw failed");
        assert_eq!(
            tui.shutdown_components(Ok(())).unwrap_err().to_string(),
            "save failed"
        );
    }

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn drawing_tracks_editor_resize_focus_and_modal_anchors() {
        use crate::terminal::tests::{terminal, terminal_with_area};
        let editor = Rc::new(RefCell::new(crate::components::Editor::new()));
        let mut tui = Tui::new();
        tui.set_root(Box::new(SharedEditor(editor.clone())));

        for (width, text) in [(40, "中"), (25, "中文"), (50, "中文 streaming")] {
            // Fixed-viewport resize still queries the host terminal size. Build
            // the capture viewport directly so this test also works without a TTY.
            let (mut terminal, capture) = terminal_with_area(Rect::new(0, 0, width, 10));
            editor.borrow_mut().set_text(text);
            for _ in 0..3 {
                capture.clear();
                tui.draw(&mut terminal).unwrap();
                let (x, y) = editor.borrow().cursor_position().unwrap();
                assert!(capture.output().ends_with(&format!(
                    "\x1b[{};{}H\x1b[?2026l",
                    y + 1,
                    x + 1
                )));
                assert!(!capture.output().contains("\x1b[?25h"));
            }
        }
        let (mut terminal, capture) = terminal();
        // A modal view without an anchor suppresses the underlying editor.
        let modal = Rc::new(RefCell::new(crate::components::Editor::new()));
        modal.borrow_mut().set_focused(false);
        tui.queue.borrow_mut().push((
            Box::new(SharedEditor(modal.clone())),
            OverlayOptions::default(),
        ));
        for focused in [false, true, false] {
            modal.borrow_mut().set_focused(focused);
            capture.clear();
            tui.draw(&mut terminal).unwrap();
            if focused {
                let (x, y) = modal.borrow().cursor_position().unwrap();
                assert!(capture.output().ends_with(&format!(
                    "\x1b[{};{}H\x1b[?2026l",
                    y + 1,
                    x + 1
                )));
            } else {
                assert!(capture.output().ends_with("\x1b[?25l\x1b[?2026l"));
            }
            assert!(!capture.output().contains("\x1b[?25h"));
        }
        // A now-invisible overlay must not reuse its last rendered anchor.
        modal.borrow_mut().set_focused(true);
        tui.draw(&mut terminal).unwrap();
        tui.overlays.last_mut().unwrap().options.width = Some(crate::overlay::SizeValue::Cells(0));
        tui.overlays.last_mut().unwrap().options.min_width = 0;
        capture.clear();
        tui.draw(&mut terminal).unwrap();
        assert!(capture.output().ends_with("\x1b[?25l\x1b[?2026l"));
        tui.overlays.clear();
        editor.borrow_mut().set_focused(false);
        capture.clear();
        tui.draw(&mut terminal).unwrap();
        assert!(capture.output().ends_with("\x1b[?25l\x1b[?2026l"));
        editor.borrow_mut().set_focused(true);
        capture.clear();
        tui.draw(&mut terminal).unwrap();
        let (x, y) = editor.borrow().cursor_position().unwrap();
        assert!(
            capture
                .output()
                .ends_with(&format!("\x1b[{};{}H\x1b[?2026l", y + 1, x + 1))
        );
    }

    #[test]
    fn rect_hit_testing_handles_edges() {
        let rect = Rect::new(2, 3, 4, 2);
        assert!(rect_contains(rect, 2, 3));
        assert!(rect_contains(rect, 5, 4));
        assert!(!rect_contains(rect, 6, 4));
        assert!(!rect_contains(rect, 2, 5));
        assert!(!rect_contains(Rect::new(0, 0, 0, 0), 0, 0));
    }

    #[test]
    fn overlay_uses_desired_height_dims_backdrop_and_keeps_flag_while_stacked() {
        struct FixedOverlay(u16);
        impl Component for FixedOverlay {
            fn render(&mut self, buf: &mut Buffer, area: Rect) {
                buf.set_string(area.x, area.y, "modal", Style::default());
            }
            fn desired_height(&mut self, _width: u16) -> Option<u16> {
                Some(self.0)
            }
        }

        let mut tui = Tui::new();
        tui.set_root(Box::new(EmptyComponent));
        tui.overlay_queue().borrow_mut().push((
            Box::new(FixedOverlay(6)),
            OverlayOptions::centered().width(crate::overlay::SizeValue::Cells(30)),
        ));
        tui.overlay_queue().borrow_mut().push((
            Box::new(FixedOverlay(4)),
            OverlayOptions::centered().width(crate::overlay::SizeValue::Cells(20)),
        ));

        let area = Rect::new(0, 0, 80, 30);
        let mut buf = Buffer::empty(area);
        tui.render(&mut buf, area);

        assert_eq!(tui.overlays[0].rect.height, 6);
        assert_eq!(tui.overlays[1].rect.height, 4);
        assert!(
            buf[(0, 0)].modifier.contains(Modifier::DIM),
            "backdrop outside overlay should be dimmed"
        );
        assert!(
            !buf[(tui.overlays[1].rect.x, tui.overlays[1].rect.y)]
                .modifier
                .contains(Modifier::DIM),
            "top overlay cells should stay bright"
        );

        // Clicking outside the top overlay pops only the top one; flag stays true.
        tui.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::empty(),
        });
        assert_eq!(tui.overlays.len(), 1);
        assert!(tui.overlay_flag().get());

        // Clicking outside again pops the last overlay; flag becomes false.
        tui.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::empty(),
        });
        assert!(tui.overlays.is_empty());
        assert!(!tui.overlay_flag().get());
    }

    #[test]
    fn rapid_multiline_key_stream_coalesces_into_one_editor_paste_and_single_submit() {
        struct EditorHost(Rc<RefCell<crate::components::Editor>>);
        impl Component for EditorHost {
            fn render(&mut self, buf: &mut Buffer, area: Rect) {
                self.0.borrow_mut().render(buf, area);
            }
            fn handle_key(&mut self, key: KeyEvent) -> crate::component::KeyResult {
                self.0.borrow_mut().handle_key(key)
            }
            fn handle_paste(&mut self, text: &str) -> crate::component::KeyResult {
                self.0.borrow_mut().handle_paste(text)
            }
        }

        let editor = Rc::new(RefCell::new(crate::components::Editor::new()));
        let mut tui = Tui::new();
        tui.set_root(Box::new(EditorHost(Rc::clone(&editor))));

        let ten_lines = (1..=10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let start = Instant::now();
        let mut now = start;
        let chars: Vec<char> = ten_lines.chars().collect();
        for (i, ch) in chars.iter().copied().enumerate() {
            let code = if ch == '\n' {
                KeyCode::Enter
            } else {
                KeyCode::Char(ch)
            };
            let press = KeyEvent::new(code, KeyModifiers::empty());
            let release =
                KeyEvent::new_with_kind(code, KeyModifiers::empty(), KeyEventKind::Release);
            let has_more = i + 1 < chars.len();
            tui.handle_terminal_event(Event::Key(press), true, now);
            tui.handle_terminal_event(Event::Key(release), has_more, now);
            // Nothing may submit prematurely while the pasted lines stream in.
            assert_eq!(editor.borrow_mut().take_submitted(), None);
            now += Duration::from_micros(500);
        }

        // Flush once the paste burst settles.
        assert!(tui.flush_paste_burst_if_due(now + Duration::from_millis(50)));
        assert_eq!(editor.borrow_mut().take_submitted(), None);
        assert_eq!(editor.borrow().text(), ten_lines);

        // Editor renders the Claude-style collapsed placeholder badge.
        let area = Rect::new(0, 0, 50, 5);
        let mut buf = Buffer::empty(area);
        tui.render(&mut buf, area);
        let mut rendered = String::new();
        for y in 0..area.height {
            for x in 0..area.width {
                rendered.push_str(buf[(x, y)].symbol());
            }
            rendered.push('\n');
        }
        assert!(
            rendered.contains("[Pasted text #1 +9 lines]"),
            "expected collapsed paste badge:\n{rendered}"
        );

        // Pressing Enter now submits all 10 lines together in one shot.
        tui.handle_terminal_event(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::empty())),
            false,
            now + Duration::from_millis(200),
        );
        assert_eq!(
            editor.borrow_mut().take_submitted().as_deref(),
            Some(ten_lines.as_str())
        );
    }
}
