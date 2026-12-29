//! End-to-end smoke tests.
//!
//! These drive the real stack — `Tui` event routing, the `App` component, the
//! framework components and a scripted test backend — and render into a ratatui
//! `TestBackend`, so the whole UI path is exercised without needing a terminal.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use solaris::{App, AppOptions, Clipboard, Config};
use solaris_agent::test_support::{self, TurnRequest, messages::MessageFixture};
use solaris_agent::{AgentEvent, AgentEventStream, BackendError, ModelConnector, ToolCall, Usage};
use solaris_provider::BackendOptions;
use solaris_tui::{Theme, Tui};

const WIDTH: u16 = 90;
const HEIGHT: u16 = 26;
/// Row of the transcript's last visible line (above the editor and footer).
const BOTTOM: usize = 21;
/// The status footer, the last row of the frame.
const FOOTER: u16 = HEIGHT - 1;

/// A backend that streams a prompt-echoing markdown reply, so the whole UI path
/// can be driven without a provider and without a network.
struct FakeBackend;

#[async_trait::async_trait]
impl ModelConnector for FakeBackend {
    async fn model_client(
        self: std::sync::Arc<Self>,
    ) -> Result<solaris_agent::ModelClient, solaris_agent::BackendError> {
        Ok(test_support::client(self.capabilities(), move |request| {
            let fixture = std::sync::Arc::clone(&self);
            async move { fixture.respond(request).await }
        }))
    }

    fn label(&self) -> &str {
        "fake"
    }
}
impl FakeBackend {
    async fn respond(&self, request: TurnRequest) -> Result<AgentEventStream, BackendError> {
        let reply = format!(
            "You said: {}\n\n## Reply\n\n- streamed chunk by chunk\n",
            request.last_user_text()
        );
        let events = vec![
            AgentEvent::ThinkingDelta("thinking ".to_string()),
            AgentEvent::TextDelta(reply),
            AgentEvent::TurnComplete {
                usage: Usage::new(4, 2),
                cost_usd: 0.0,
            },
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

/// A backend that asks for a tool this session does not have, then answers.
///
/// It proves the loop is wired in without running anything: a call for a tool
/// that was never declared is refused inside the loop, so no file and no command
/// is touched.
#[derive(Default)]
struct ToolBackend {
    round: AtomicUsize,
}

#[async_trait::async_trait]
impl ModelConnector for ToolBackend {
    async fn model_client(
        self: std::sync::Arc<Self>,
    ) -> Result<solaris_agent::ModelClient, solaris_agent::BackendError> {
        Ok(test_support::client(self.capabilities(), move |request| {
            let fixture = std::sync::Arc::clone(&self);
            async move { fixture.respond(request).await }
        }))
    }

    fn label(&self) -> &str {
        "tool"
    }
}
impl ToolBackend {
    async fn respond(&self, _request: TurnRequest) -> Result<AgentEventStream, BackendError> {
        let round = self.round.fetch_add(1, Ordering::Relaxed);
        let events = if round == 0 {
            vec![
                AgentEvent::ToolCall(ToolCall::new(
                    "call-1",
                    "teleport",
                    serde_json::json!({ "to": "mars" }),
                )),
                AgentEvent::TurnComplete {
                    usage: Usage::new(2, 1),
                    cost_usd: 0.0,
                },
            ]
        } else {
            vec![
                AgentEvent::TextDelta("nowhere to go".to_string()),
                AgentEvent::TurnComplete {
                    usage: Usage::new(3, 1),
                    cost_usd: 0.0,
                },
            ]
        };
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

struct Harness {
    tui: Tui,
    terminal: Terminal<TestBackend>,
    runtime: Option<tokio::runtime::Runtime>,
}

struct DelegatingBackend {
    background: bool,
}

/// Real read and shell calls, with deterministic local inputs and no network.
struct InspectingBackend;

#[async_trait::async_trait]
impl ModelConnector for InspectingBackend {
    async fn model_client(
        self: std::sync::Arc<Self>,
    ) -> Result<solaris_agent::ModelClient, solaris_agent::BackendError> {
        Ok(test_support::client(self.capabilities(), move |request| {
            let fixture = std::sync::Arc::clone(&self);
            async move { fixture.respond(request).await }
        }))
    }

    fn label(&self) -> &str {
        "inspecting"
    }
}
impl InspectingBackend {
    async fn respond(&self, request: TurnRequest) -> Result<AgentEventStream, BackendError> {
        let answered = request
            .history
            .iter()
            .any(|message| message.tool_results().next().is_some());
        let mut events = if answered {
            vec![AgentEvent::TextDelta("Inspection finished.".into())]
        } else {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs");
            let read = |id| {
                AgentEvent::ToolCall(ToolCall::new(
                    id,
                    "read",
                    serde_json::json!({"path":path,"offset":1,"limit":1}),
                ))
            };
            vec![
                read("first"),
                read("second"),
                AgentEvent::ToolCall(ToolCall::new(
                    "command",
                    solaris_agent::default_shell_tool(),
                    serde_json::json!({"command":"echo solaris-shell-output"}),
                )),
                read("third"),
            ]
        };
        events.push(AgentEvent::TurnComplete {
            usage: Usage::new(2, 1),
            cost_usd: 0.0,
        });
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

#[async_trait::async_trait]
impl ModelConnector for DelegatingBackend {
    async fn model_client(
        self: std::sync::Arc<Self>,
    ) -> Result<solaris_agent::ModelClient, solaris_agent::BackendError> {
        Ok(test_support::client(self.capabilities(), move |request| {
            let fixture = std::sync::Arc::clone(&self);
            async move { fixture.respond(request).await }
        }))
    }

    fn label(&self) -> &str {
        "delegating"
    }
}
impl DelegatingBackend {
    async fn respond(&self, request: TurnRequest) -> Result<AgentEventStream, BackendError> {
        let child = request.last_user_text().starts_with("You are an isolated");
        let answered = request
            .history
            .iter()
            .any(|message| message.tool_results().next().is_some());
        let event = if child && !answered {
            AgentEvent::ToolCall(ToolCall::new(
                "child-read",
                "read",
                serde_json::json!({
                    "path": std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs"),
                    "offset": 1, "limit": 4,
                }),
            ))
        } else if child {
            AgentEvent::TextDelta("delegated finding".into())
        } else if self.background
            && request.history.iter().any(|message| {
                let text = message.text();
                text.starts_with("Background subagent notification ")
                    && text.contains("delegated finding")
            })
        {
            AgentEvent::TextDelta("Parent integrated the background result.".into())
        } else if answered && self.background {
            AgentEvent::TextDelta("Parent is continuing independent work.".into())
        } else if answered {
            assert!(
                request
                    .history
                    .iter()
                    .flat_map(|message| message.tool_results())
                    .any(|result| result.output == "delegated finding" && !result.is_error)
            );
            AgentEvent::TextDelta("Parent integrated the subagent result.".into())
        } else {
            assert!(request.tools.iter().any(|tool| tool.name == "subagent"));
            AgentEvent::ToolCall(ToolCall::new(
                "delegate-1",
                "subagent",
                serde_json::json!({"agent":"explore","name":"Investigate the task","prompt":"Investigate the task and report.","background":self.background}),
            ))
        };
        Ok(Box::pin(futures::stream::iter(vec![
            event,
            AgentEvent::TurnComplete {
                usage: Usage::new(2, 1),
                cost_usd: 0.0,
            },
        ])))
    }
}

#[tokio::test]
async fn a_subagent_task_runs_and_returns_its_result_through_the_tui() {
    let mut harness = Harness::with_backend(Arc::new(DelegatingBackend { background: false }));
    harness.type_str("Delegate a focused investigation.");
    harness.key(KeyCode::Enter);
    let text = harness
        .settle_turn("Parent integrated the subagent result.")
        .await;
    assert!(
        text.contains("Parent integrated the subagent result."),
        "{text}"
    );
    assert!(text.contains("SubAgent:"), "{text}");
    assert!(text.contains("SubAgent: Investigate the task"), "{text}");
    assert!(
        !text.contains("Read "),
        "child calls belong to their own terminal: {text}"
    );
    let row = text
        .lines()
        .position(|line| line.contains("SubAgent:"))
        .unwrap() as u16;
    harness.mouse(MouseEventKind::Down(MouseButton::Left), 2, row);
    harness.mouse(MouseEventKind::Up(MouseButton::Left), 2, row);
    let terminal = harness.draw();
    assert!(terminal.contains("Subagent 1/1"), "{terminal}");
    let expanded = harness.toggle_disclosure("→ Explored:");
    assert!(expanded.contains("Subagent 1/1"), "{expanded}");
    assert!(
        expanded.contains("→ Read ") && expanded.contains("lib.rs:1-4"),
        "{expanded}"
    );
    harness.key(KeyCode::Esc);
    let collapsed = harness.draw();
    assert!(
        collapsed.contains("SubAgent: Investigate the task"),
        "{collapsed}"
    );
    assert!(!collapsed.contains("→ Read "), "{collapsed}");
    assert!(!text.contains("generating"), "{text}");
}

#[tokio::test]
async fn a_background_subagent_notifies_and_returns_its_report_through_the_tui() {
    let mut harness = Harness::with_backend(Arc::new(DelegatingBackend { background: true }));
    harness.type_str("Delegate an investigation in the background.");
    harness.key(KeyCode::Enter);
    let text = harness
        .settle_turn("Parent integrated the background result.")
        .await;
    assert!(
        text.contains("Parent integrated the background result."),
        "{text}"
    );
    assert_eq!(text.matches("SubAgent:").count(), 1, "{text}");
    assert!(text.contains("SubAgent: Investigate the task"), "{text}");
    let row = text
        .lines()
        .position(|line| line.contains("SubAgent:"))
        .unwrap() as u16;
    harness.mouse(MouseEventKind::Down(MouseButton::Left), 2, row);
    harness.mouse(MouseEventKind::Up(MouseButton::Left), 2, row);
    let terminal = harness.draw();
    assert!(terminal.contains("Subagent 1/1"), "{terminal}");
    let expanded = harness.toggle_disclosure("→ Explored:");
    assert!(expanded.contains("Subagent 1/1"), "{expanded}");
    assert!(expanded.contains("→ Read "), "{expanded}");
    assert!(!text.contains("generating"), "{text}");
}

#[tokio::test]
async fn dragging_and_copying_a_subagent_title_does_not_expand_it() {
    let (clipboard, copied) = clipboard_for(None);
    let mut harness = Harness::with_backend_and_clipboard(
        Arc::new(DelegatingBackend { background: false }),
        clipboard,
    );
    harness.type_str("Delegate the investigation.");
    harness.key(KeyCode::Enter);
    let text = harness
        .settle_turn("Parent integrated the subagent result.")
        .await;
    let row = text
        .lines()
        .position(|line| line.contains("SubAgent:"))
        .unwrap() as u16;
    harness.mouse(MouseEventKind::Down(MouseButton::Left), 5, row);
    harness.mouse(MouseEventKind::Drag(MouseButton::Left), 12, row);
    harness.mouse(MouseEventKind::Up(MouseButton::Left), 12, row);
    let selected = harness.draw();
    assert!(
        selected.contains("SubAgent:") && !selected.contains("→ SubAgent:"),
        "{selected}"
    );
    harness.ctrl('c');
    assert_eq!(copied.borrow().last().map(String::as_str), Some("SubAgent"));
}

#[tokio::test]
async fn ordinary_tool_groups_and_shell_outputs_expand_independently_through_the_tui() {
    let mut harness = Harness::with_backend(Arc::new(InspectingBackend));
    harness.type_str("Inspect the project.");
    harness.key(KeyCode::Enter);
    let text = harness.settle_turn("Inspection finished.").await;
    assert!(text.contains("→ Explored: 2 reads"), "{text}");
    assert!(
        text.contains("→ Shell: echo solaris-shell-output"),
        "{text}"
    );
    assert!(text.contains("→ Explored: 1 read"), "{text}");
    assert!(!text.contains("→ Read "), "{text}");
    assert!(
        !text
            .lines()
            .any(|line| line.trim() == "solaris-shell-output"),
        "{text}"
    );

    let expanded = harness.toggle_disclosure("→ Explored: 2 reads");
    assert!(expanded.contains("↓ Explored: 2 reads"), "{expanded}");
    assert_eq!(expanded.matches("→ Read ").count(), 2, "{expanded}");
    assert!(expanded.contains("lib.rs:1-1"), "{expanded}");

    let expanded = harness.toggle_disclosure("→ Shell:");
    assert!(
        expanded.contains("↓ Shell: echo solaris-shell-output"),
        "{expanded}"
    );
    assert!(
        expanded
            .lines()
            .any(|line| line.trim() == "solaris-shell-output"),
        "{expanded}"
    );

    let collapsed = harness.toggle_disclosure("↓ Explored: 2 reads");
    assert!(collapsed.contains("→ Explored: 2 reads"), "{collapsed}");
    assert!(!collapsed.contains("→ Read "), "{collapsed}");
    assert!(collapsed.contains("↓ Shell:"), "{collapsed}");
    assert!(
        collapsed
            .lines()
            .any(|line| line.trim() == "solaris-shell-output"),
        "{collapsed}"
    );
    let collapsed = harness.toggle_disclosure("↓ Shell:");
    assert!(
        !collapsed
            .lines()
            .any(|line| line.trim() == "solaris-shell-output"),
        "{collapsed}"
    );
}

#[tokio::test]
async fn dragging_and_copying_ordinary_group_and_shell_titles_does_not_expand_them() {
    for (title, word) in [("→ Explored: 2 reads", "Explored"), ("→ Shell:", "Shell")] {
        let (clipboard, copied) = clipboard_for(None);
        let mut harness =
            Harness::with_backend_and_clipboard(Arc::new(InspectingBackend), clipboard);
        harness.type_str("Inspect.");
        harness.key(KeyCode::Enter);
        let text = harness.settle_turn("Inspection finished.").await;
        let row = text.lines().position(|line| line.contains(title)).unwrap() as u16;
        let end = 4 + word.len() as u16 - 1;
        harness.mouse(MouseEventKind::Down(MouseButton::Left), 4, row);
        harness.mouse(MouseEventKind::Drag(MouseButton::Left), end, row);
        harness.mouse(MouseEventKind::Up(MouseButton::Left), end, row);
        let selected = harness.draw();
        assert!(
            selected.contains(title) && !selected.contains('↓'),
            "{selected}"
        );
        harness.ctrl('c');
        assert_eq!(copied.borrow().last().map(String::as_str), Some(word));
    }
}

/// A clipboard that records whatever is copied to it and hands back `paste`
/// when asked, so tests never touch the machine's real one.
fn clipboard_for(paste: Option<&str>) -> (Clipboard, Rc<RefCell<Vec<String>>>) {
    let copied: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let log = Rc::clone(&copied);
    let pasted = paste.map(str::to_string);

    let clipboard = Clipboard {
        background: false,
        write: Rc::new(move |text: &str| {
            log.borrow_mut().push(text.to_string());
            true
        }),
        read: Rc::new(move || pasted.clone()),
    };
    (clipboard, copied)
}

impl Harness {
    /// A harness whose clipboard starts empty and drops whatever is copied to
    /// it, so tests never touch the machine's real one.
    fn new() -> Self {
        let (clipboard, _) = clipboard_for(None);
        Self::with_clipboard(clipboard)
    }

    fn with_clipboard(clipboard: Clipboard) -> Self {
        Self::with_backend_and_clipboard(Arc::new(FakeBackend), clipboard)
    }

    /// A harness driven by `backend` rather than the echoing fake.
    fn with_backend(backend: Arc<dyn ModelConnector>) -> Self {
        let (clipboard, _) = clipboard_for(None);
        Self::with_backend_and_clipboard(backend, clipboard)
    }

    fn with_backend_and_clipboard(backend: Arc<dyn ModelConnector>, clipboard: Clipboard) -> Self {
        let runtime = if tokio::runtime::Handle::try_current().is_err() {
            Some(
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap(),
            )
        } else {
            None
        };
        let guard = runtime.as_ref().map(|runtime| runtime.enter());
        let fallback = Arc::clone(&backend);
        let mut tui = Tui::new();
        let mut options = AppOptions::new(
            backend,
            Config::default(),
            tui.quit_flag(),
            tui.overlay_queue(),
            tui.overlay_flag(),
        );
        // The app only sees a selection when it shares the driver's handle,
        // which is exactly what `main` wires up.
        options.selection = tui.selection();
        options.clipboard = clipboard;
        // Resolve backends from the credentials the way the binary does, so the
        // footer reports what a real session would. No test has credentials and
        // the network is off limits, so an unresolved choice is filled in with
        // the fake — the UI path under test is the same either way.
        options.backend_factory = Arc::new(move |auth, model| {
            let mut choice = solaris_provider::choose_backend(
                auth,
                model,
                BackendOptions {
                    environment: solaris_provider::empty_environment(),
                    ..Default::default()
                },
            );
            if choice.provider_id.is_none() {
                choice.backend = Arc::clone(&fallback);
            }
            choice
        });
        tui.set_root(Box::new(App::new(options)));

        let terminal = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).expect("test terminal");
        drop(guard);
        Self {
            tui,
            terminal,
            runtime,
        }
    }

    /// Draw one frame and return the visible text.
    fn draw(&mut self) -> String {
        if let Some(runtime) = &self.runtime {
            runtime.block_on(async {
                tokio::task::yield_now().await;
            });
            self.tui.tick();
        }
        let Self { tui, terminal, .. } = self;
        terminal
            .draw(|frame| {
                let area = frame.area();
                tui.render(frame.buffer_mut(), area);
            })
            .expect("draw");
        buffer_text(terminal)
    }

    fn key(&mut self, code: KeyCode) {
        let _guard = self.runtime.as_ref().map(|runtime| runtime.enter());
        self.tui
            .handle_key(KeyEvent::new(code, KeyModifiers::empty()));
    }

    fn ctrl(&mut self, c: char) {
        let _guard = self.runtime.as_ref().map(|runtime| runtime.enter());
        self.tui
            .handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    }

    /// Send a mouse event through the driver, the way the event loop does.
    fn mouse(&mut self, kind: MouseEventKind, column: u16, row: u16) {
        self.tui.handle_mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::empty(),
        });
    }

    fn toggle_disclosure(&mut self, title: &str) -> String {
        let text = self.draw();
        let row = text
            .lines()
            .position(|line| line.contains(title))
            .expect(title) as u16;
        self.mouse(MouseEventKind::Down(MouseButton::Left), 2, row);
        self.mouse(MouseEventKind::Up(MouseButton::Left), 2, row);
        self.draw()
    }

    fn type_str(&mut self, text: &str) {
        for ch in text.chars() {
            self.key(KeyCode::Char(ch));
        }
    }

    /// Tick and redraw until `needle` appears, or give up.
    async fn settle_on(&mut self, needle: &str) -> String {
        let mut text = self.draw();
        for _ in 0..500 {
            self.tui.tick();
            tokio::time::sleep(Duration::from_millis(1)).await;
            text = self.draw();
            if text.contains(needle) {
                break;
            }
        }
        text
    }

    /// Tick and redraw until `needle` appears *and* nothing is still streaming.
    ///
    /// A test that types its next prompt while a turn is running steers that
    /// turn rather than starting a new one, so the next prompt has to wait for
    /// this one to finish: the spinner is what says it has.
    async fn settle_turn(&mut self, needle: &str) -> String {
        let mut text = self.draw();
        for _ in 0..500 {
            self.tui.tick();
            tokio::time::sleep(Duration::from_millis(1)).await;
            text = self.draw();
            if text.contains(needle) && !text.contains("generating") {
                break;
            }
        }
        text
    }
}

fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
    let buffer = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            out.push_str(buffer[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

#[test]
fn the_first_frame_is_the_terminal_ready_for_input() {
    // No welcome screen: the app opens on the transcript with the editor and
    // status footer already in place, and the welcome box leading the
    // transcript until the first turn arrives.
    let mut harness = Harness::new();
    let text = harness.draw();

    assert!(!text.contains("press enter to start"), "{text}");
    assert!(
        text.contains("Welcome back"),
        "welcome box missing:\n{text}"
    );
    assert!(
        text.contains("Tips for getting started"),
        "tips missing:\n{text}"
    );
    assert!(text.contains("Ask anything"), "{text}");
    assert!(text.contains("DEFAULT"), "{text}");
    // The footer names the backend that would answer, which under test is the
    // stand-in rather than a provider.
    assert!(text.contains("fake"), "{text}");

    // Typing works immediately, with no key press needed to "enter".
    harness.type_str("hi");
    let text = harness.draw();
    assert!(text.contains("hi"), "{text}");
}

#[test]
fn enter_on_the_slash_menu_runs_the_highlighted_command() {
    let mut harness = Harness::new();
    harness.type_str("/he");
    harness.key(KeyCode::Enter);

    // `/help` opened instead of the two characters being sent as a prompt.
    let text = harness.draw();
    assert!(text.contains("Keyboard"), "help did not open:\n{text}");
    assert!(!text.contains("You said: /he"), "{text}");

    // Escape closes it, leaving an empty prompt behind.
    harness.key(KeyCode::Esc);
    let text = harness.draw();
    assert!(!text.contains("Keyboard"), "{text}");
}

#[test]
fn tab_on_the_slash_menu_fills_the_command_in() {
    let mut harness = Harness::new();
    harness.type_str("/th");
    harness.key(KeyCode::Tab);

    // The command is typed in but not run, so arguments can follow.
    let text = harness.draw();
    assert!(text.contains("/theme"), "{text}");
    assert!(!text.contains("Select a theme:"), "Tab ran it:\n{text}");

    harness.type_str(" light");
    harness.key(KeyCode::Enter);
    harness.tui.tick();
    let text = harness.draw();
    assert!(!text.contains("/theme light"), "{text}");
    assert_eq!(
        harness.terminal.backend().buffer()[(1, FOOTER)].fg,
        Theme::light().muted
    );
}

#[tokio::test]
async fn the_welcome_box_scrolls_away_with_the_first_turn() {
    let mut harness = Harness::new();
    assert!(harness.draw().contains("Welcome back"));

    harness.type_str("hello");
    harness.key(KeyCode::Enter);
    let text = harness.settle_on("You said: hello").await;

    assert!(!text.contains("Welcome back"), "box still up:\n{text}");
    assert!(!text.contains("Tips for getting started"), "{text}");
}

#[test]
fn the_buddy_command_opens_the_card() {
    let mut harness = Harness::new();
    harness.type_str("/buddy");
    harness.key(KeyCode::Enter);

    let text = harness.draw();
    assert!(text.contains("Buddy"), "{text}");
    assert!(text.contains("species:"), "{text}");
    assert!(text.contains("stats:"), "{text}");
}

#[test]
fn slash_completion_popup_lists_commands() {
    let mut harness = Harness::new();
    harness.key(KeyCode::Char('/'));
    let text = harness.draw();

    // `/theme` is only ever rendered by the completion popup.
    assert!(text.contains("/theme"), "{text}");
    assert!(text.contains("/model"), "{text}");
}

#[test]
fn filtering_the_slash_completion_popup_renders_the_single_match() {
    // Regression: typing `/c` left one match at hint index 4, which the popup
    // used to index the filtered list with, panicking on `cargo run`.
    let mut harness = Harness::new();
    harness.type_str("/c");
    let text = harness.draw();

    assert!(text.contains("/clear"), "{text}");
    assert!(!text.contains("/theme"), "popup not filtered:\n{text}");
}

#[test]
fn theme_picker_applies_the_highlighted_theme() {
    let mut harness = Harness::new();
    harness.type_str("/theme");
    harness.key(KeyCode::Enter);

    let text = harness.draw();
    assert!(text.contains("Select a theme:"), "{text}");
    assert!(text.contains("❯ 1. dark · dark background"), "{text}");
    assert!(text.contains("2. light · light background"), "{text}");
    assert!(text.contains("Enter to select · Esc to cancel"), "{text}");

    // Move to "light" and confirm: the dialog closes and the theme is applied.
    harness.key(KeyCode::Down);
    harness.key(KeyCode::Enter);
    harness.tui.tick();
    let text = harness.draw();

    assert!(!text.contains("Select a theme:"), "{text}");
    assert_eq!(
        harness.terminal.backend().buffer()[(1, FOOTER)].fg,
        Theme::light().muted
    );
}

#[test]
fn help_overlay_opens_and_closes() {
    let mut harness = Harness::new();
    harness.key(KeyCode::F(1));

    let text = harness.draw();
    assert!(text.contains("Keyboard"), "{text}");
    assert!(text.contains("ctrl+t"), "{text}");
    assert!(!text.contains("ctrl+k"), "{text}");

    harness.key(KeyCode::Esc);
    let text = harness.draw();
    assert!(!text.contains("Keyboard"), "{text}");
}

#[test]
fn theme_command_applies_immediately() {
    let mut harness = Harness::new();

    // `/theme light` applies without opening a dialog.
    harness.type_str("/theme light");
    harness.key(KeyCode::Enter);
    let text = harness.draw();
    assert!(!text.contains("Select a theme:"), "{text}");
    assert_eq!(
        harness.terminal.backend().buffer()[(1, FOOTER)].fg,
        Theme::light().muted
    );
}

#[tokio::test]
async fn prompt_streams_a_reply_rendered_as_markdown() {
    let mut harness = Harness::new();
    harness.type_str("hello");
    harness.key(KeyCode::Enter);

    let text = harness.settle_on("You said: hello").await;

    assert!(text.contains("hello"), "prompt missing:\n{text}");
    // Markdown headings lose their `##` marker when rendered.
    assert!(text.contains("Reply"), "reply missing:\n{text}");
    assert!(!text.contains("## Reply"), "raw markdown leaked:\n{text}");
    assert!(!text.contains("generating"), "spinner stuck:\n{text}");
    // Completed turn displays working duration, completion timestamp, and model/backend info.
    assert!(
        text.lines()
            .any(|line| line.trim_start().starts_with("✓ ") && line.contains("fake")),
        "completion footer missing:\n{text}"
    );
    // The footer reports context usage via a percentage Gauge.
    assert!(text.contains('%'), "context gauge missing:\n{text}");
}

#[tokio::test]
async fn a_tool_call_and_its_answer_are_shown_in_the_transcript() {
    let mut harness = Harness::with_backend(Arc::new(ToolBackend::default()));
    harness.type_str("go");
    harness.key(KeyCode::Enter);

    let text = harness.settle_turn("nowhere to go").await;

    assert!(text.contains("→ Explored: 1 tool call"), "{text}");
    assert!(
        !text.contains("teleport"),
        "a collapsed failure only changes colour:\n{text}"
    );
    let row = text
        .lines()
        .position(|line| line.contains("→ Explored:"))
        .unwrap() as u16;
    assert_eq!(
        harness.terminal.backend().buffer()[(2, row)].fg,
        Theme::dark().error
    );
    let expanded = harness.toggle_disclosure("→ Explored:");
    assert!(
        expanded.contains("teleport") && expanded.contains("mars"),
        "{expanded}"
    );
    assert!(
        text.contains("nowhere to go"),
        "the model's answer follows:\n{text}"
    );
}

#[tokio::test]
async fn mouse_wheel_scrolls_a_transcript_that_overflows() {
    let mut harness = Harness::new();

    // Three turns is more than the viewport can show. Each one is waited out
    // before the next is typed: a prompt sent mid-turn steers that turn rather
    // than starting another, so submitting in a burst would leave one turn here.
    for (prompt, reply) in [
        ("hello", "You said: hello"),
        ("again", "You said: again"),
        ("third", "You said: third"),
    ] {
        harness.type_str(prompt);
        harness.key(KeyCode::Enter);
        let _ = harness.settle_turn(reply).await;
    }
    let at_bottom = harness.draw();
    assert!(at_bottom.contains("You said: third"), "{at_bottom}");

    // Wheel up detaches the view from the end. One turn already fills the
    // viewport, so three turns guarantee the transcript overflows.
    for _ in 0..5 {
        harness.tui.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 10,
            row: 3,
            modifiers: KeyModifiers::empty(),
        });
    }
    let scrolled = harness.draw();
    assert_ne!(
        at_bottom, scrolled,
        "scrolling up should change the visible window"
    );

    // The window moved up, so the newest turn's opening line is no longer the
    // last thing on screen; the bottom-most content differs.
    let bottom_last_line = at_bottom.lines().nth(BOTTOM).unwrap_or("");
    let scrolled_last_line = scrolled.lines().nth(BOTTOM).unwrap_or("");
    assert_ne!(
        bottom_last_line, scrolled_last_line,
        "the bottom row should show older content after scrolling up"
    );

    // Wheeling back past the end re-arms following and reproduces the bottom.
    for _ in 0..60 {
        harness.tui.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 10,
            row: 3,
            modifiers: KeyModifiers::empty(),
        });
    }
    assert_eq!(
        at_bottom,
        harness.draw(),
        "scrolling back to the end should restore the followed view"
    );
}

#[tokio::test]
async fn the_model_command_needs_a_provider_then_lists_its_models() {
    let mut harness = Harness::new();

    // With nothing connected there is no model list to choose from, so the
    // command does not open an empty picker.
    harness.type_str("/model");
    harness.key(KeyCode::Enter);
    let frame = harness.draw();
    assert!(!frame.contains("Select a model:"), "{frame}");
    assert!(
        frame.contains(solaris::tui::keymap::FOOTER_HINT),
        "footer hint missing:\n{frame}"
    );

    // Connect a provider by API key; the wizard's own model step takes the
    // first model it offers.
    harness.type_str("/connect");
    harness.key(KeyCode::Enter);
    harness.key(KeyCode::Enter); // pick Anthropic
    harness.type_str("sk-live-1234");
    harness.key(KeyCode::Enter); // confirm the key
    harness.key(KeyCode::Enter); // take the model the wizard offers
    // Connection replacement is accepted by the session actor asynchronously.
    for _ in 0..10 {
        tokio::task::yield_now().await;
        harness.tui.tick();
    }

    // Now the picker lists that provider's models, in the prompt region.
    harness.type_str("/model");
    harness.key(KeyCode::Enter);
    assert!(harness.tui.overlay_queue().borrow().is_empty());
    let frame = harness.draw();
    assert!(frame.contains("Select a model:"), "{frame}");
    assert!(
        frame.contains(&solaris_provider::ProviderConfig::default().models("anthropic")[1].0),
        "{frame}"
    );

    let chosen = solaris_provider::ProviderConfig::default().models("anthropic")[1]
        .0
        .clone();
    harness.key(KeyCode::Down);
    harness.key(KeyCode::Enter);
    for _ in 0..10 {
        tokio::task::yield_now().await;
        harness.tui.tick();
    }

    let after = harness.draw();
    assert!(!after.contains("Select a model:"), "the picker stayed up");
    assert!(
        after.contains(&chosen),
        "the footer did not adopt {chosen}:\n{after}"
    );
}

#[tokio::test]
async fn ctrl_v_pastes_the_clipboard_into_the_prompt() {
    let (clipboard, _) = clipboard_for(Some("pasted into the prompt"));
    let mut harness = Harness::with_clipboard(clipboard);
    let _ = harness.draw();

    harness.ctrl('v');

    let text = harness.draw();
    assert!(text.contains("pasted into the prompt"), "{text}");
}

#[tokio::test]
async fn dragging_the_footer_then_ctrl_c_copies_what_it_shows() {
    let (clipboard, copied) = clipboard_for(None);
    let mut harness = Harness::with_clipboard(clipboard);

    // The footer names the backend and the mode, so it has known content
    // whatever the transcript above it happens to be showing.
    let frame = harness.draw();
    let footer: Vec<char> = frame
        .lines()
        .nth(FOOTER as usize)
        .expect("a footer row")
        .chars()
        .collect();
    let expected: String = footer[1..=16].iter().collect();
    assert!(
        expected.contains("fake") && expected.contains("DEFAULT"),
        "unexpected footer: {expected:?}"
    );

    harness.mouse(MouseEventKind::Down(MouseButton::Left), 1, FOOTER);
    harness.mouse(MouseEventKind::Drag(MouseButton::Left), 16, FOOTER);
    let _ = harness.draw();
    harness.mouse(MouseEventKind::Up(MouseButton::Left), 16, FOOTER);
    harness.tui.tick();

    assert!(
        copied.borrow().is_empty(),
        "dragging copied to the clipboard by itself"
    );

    let quit = harness.tui.quit_flag();
    harness.ctrl('c');
    harness.tui.tick();

    assert_eq!(copied.borrow().as_slice(), [expected]);
    assert!(!quit.get(), "copying a selection quit the app");
}

#[tokio::test]
async fn the_dragged_range_stays_highlighted_after_the_release() {
    let mut harness = Harness::new();
    let _ = harness.draw();

    harness.mouse(MouseEventKind::Down(MouseButton::Left), 1, FOOTER);
    harness.mouse(MouseEventKind::Drag(MouseButton::Left), 6, FOOTER);
    harness.mouse(MouseEventKind::Up(MouseButton::Left), 6, FOOTER);
    let _ = harness.draw();

    let highlight = Theme::dark().selection_bg;
    let buffer = harness.terminal.backend().buffer();
    for column in 1..=6 {
        assert_eq!(buffer[(column, FOOTER)].bg, highlight, "column {column}");
    }
    assert_ne!(buffer[(0, FOOTER)].bg, highlight, "before the anchor");
    assert_ne!(buffer[(7, FOOTER)].bg, highlight, "after the focus");

    // A press somewhere else starts a new range, so the old one goes away.
    harness.mouse(MouseEventKind::Down(MouseButton::Left), 20, FOOTER);
    let _ = harness.draw();
    let buffer = harness.terminal.backend().buffer();
    assert_ne!(buffer[(1, FOOTER)].bg, highlight);
}

#[tokio::test]
async fn cells_inside_a_dialog_are_selectable_too() {
    let mut harness = Harness::new();
    harness.key(KeyCode::F(1));

    let frame = harness.draw();
    let row = frame
        .lines()
        .position(|line| line.contains("Keyboard"))
        .expect("the help dialog never opened") as u16;

    // "Keyboard" is the dialog's first content line, one cell in from its left
    // edge — so this drag has to take the dialog's own cells, not the welcome
    // box showing through beside it.
    harness.mouse(MouseEventKind::Down(MouseButton::Left), 13, row);
    harness.mouse(MouseEventKind::Drag(MouseButton::Left), 30, row);
    harness.mouse(MouseEventKind::Up(MouseButton::Left), 30, row);
    let _ = harness.draw();

    let highlight = Theme::dark().selection_bg;
    let buffer = harness.terminal.backend().buffer();
    assert_eq!(buffer[(13, row)].bg, highlight, "inside the dialog");
    assert_eq!(buffer[(20, row)].bg, highlight, "inside the dialog");
    assert_ne!(buffer[(12, row)].bg, highlight, "outside the dialog");

    // Escape closes the dialog without taking the selection with it.
    harness.key(KeyCode::Esc);
    let _ = harness.draw();
    assert_eq!(harness.terminal.backend().buffer()[(20, row)].bg, highlight);
}

#[tokio::test]
async fn ctrl_c_copies_selected_text_inside_a_dialog_without_closing_it() {
    let (clipboard, copied) = clipboard_for(None);
    let mut harness = Harness::with_clipboard(clipboard);
    harness.key(KeyCode::F(1));

    let frame = harness.draw();
    let row = frame
        .lines()
        .position(|line| line.contains("Keyboard"))
        .expect("help dialog") as u16;
    let line = frame.lines().nth(row as usize).unwrap();
    let byte = line.find("Keyboard").unwrap();
    let col = line[..byte].chars().count() as u16;
    let end = col + "Keyboard".len() as u16 - 1;

    harness.mouse(MouseEventKind::Down(MouseButton::Left), col, row);
    harness.mouse(MouseEventKind::Drag(MouseButton::Left), end, row);
    harness.mouse(MouseEventKind::Up(MouseButton::Left), end, row);
    let _ = harness.draw();

    harness.ctrl('c');
    harness.tui.tick();
    let after = harness.draw();

    assert_eq!(copied.borrow().as_slice(), ["Keyboard"]);
    assert!(
        after.contains("Keyboard"),
        "copying must keep the dialog open:\n{after}"
    );
}

#[tokio::test]
async fn mode_toggle_repaints_the_footer() {
    let mut harness = Harness::new();
    assert!(harness.draw().contains("DEFAULT"));

    harness.key(KeyCode::Tab);
    let text = harness.draw();
    assert!(text.contains("PLAN"), "{text}");
    assert!(!text.contains("DEFAULT"), "{text}");

    harness.key(KeyCode::Tab);
    let text = harness.draw();
    assert!(text.contains("AUTO"), "{text}");
    assert!(!text.contains("PLAN"), "{text}");

    harness.key(KeyCode::Tab);
    let text = harness.draw();
    assert!(text.contains("ASK"), "{text}");
    assert!(!text.contains("AUTO"), "{text}");

    harness.key(KeyCode::Tab);
    let text = harness.draw();
    assert!(text.contains("DEFAULT"), "{text}");
    assert!(!text.contains("ASK"), "{text}");
}

#[tokio::test]
async fn a_single_cell_drag_copies_that_cell() {
    let (clipboard, copied) = clipboard_for(None);
    let mut harness = Harness::with_clipboard(clipboard);

    // The footer opens with a space, so its second cell holds the first
    // character of the model name whatever else is on screen.
    let frame = harness.draw();
    let expected: String = frame
        .lines()
        .nth(FOOTER as usize)
        .expect("a footer row")
        .chars()
        .nth(1)
        .expect("a footer cell")
        .to_string();
    assert_ne!(expected, " ", "the footer moved");

    harness.mouse(MouseEventKind::Down(MouseButton::Left), 1, FOOTER);
    harness.mouse(MouseEventKind::Drag(MouseButton::Left), 1, FOOTER);
    harness.mouse(MouseEventKind::Up(MouseButton::Left), 1, FOOTER);
    let _ = harness.draw();

    let quit = harness.tui.quit_flag();
    harness.ctrl('c');
    harness.tui.tick();

    assert_eq!(copied.borrow().as_slice(), [expected]);
    assert!(!quit.get(), "a one-cell selection asked to quit");
}

#[tokio::test]
async fn a_drag_over_blank_cells_copies_the_blanks() {
    let (clipboard, copied) = clipboard_for(None);
    let mut harness = Harness::with_clipboard(clipboard);

    // Take a run of blank cells from wherever this layout keeps them, so the
    // drag does not depend on any one row's wording.
    let frame = harness.draw();
    let (column, row) = frame
        .lines()
        .enumerate()
        .find_map(|(row, line)| {
            let cells: Vec<char> = line.chars().collect();
            (0..cells.len().saturating_sub(10))
                .find(|start| cells[*start..*start + 10].iter().all(|cell| *cell == ' '))
                .map(|column| (column as u16, row as u16))
        })
        .expect("no row has a blank run");
    let last = column + 9;

    harness.mouse(MouseEventKind::Down(MouseButton::Left), column, row);
    harness.mouse(MouseEventKind::Drag(MouseButton::Left), last, row);
    harness.mouse(MouseEventKind::Up(MouseButton::Left), last, row);
    let _ = harness.draw();

    let quit = harness.tui.quit_flag();
    harness.ctrl('c');
    harness.tui.tick();

    assert_eq!(copied.borrow().as_slice(), [" ".repeat(10)]);
    assert!(!quit.get(), "a blank selection asked to quit");
}

#[tokio::test]
async fn two_ctrl_c_presses_quit_while_one_only_asks() {
    let mut harness = Harness::new();
    let quit = harness.tui.quit_flag();
    let _ = harness.draw();

    harness.ctrl('c');
    let asked = harness.draw();
    assert!(!quit.get(), "one press must not quit");
    assert!(
        asked.contains(solaris::tui::keymap::FOOTER_HINT),
        "footer hint should stay visible:\n{asked}"
    );

    harness.ctrl('c');
    assert!(quit.get());
}

#[tokio::test]
async fn ctrl_c_stops_the_turn_that_is_streaming() {
    let mut harness = Harness::new();
    harness.type_str("hello");
    harness.key(KeyCode::Enter);
    let streaming = harness.draw();
    assert!(streaming.contains("generating"), "{streaming}");

    harness.ctrl('c');
    let stopped = harness.draw();

    assert!(!stopped.contains("generating"), "{stopped}");
    assert!(stopped.contains("hello"), "the prompt stays:\n{stopped}");
    assert!(
        stopped.contains(solaris::tui::keymap::FOOTER_HINT),
        "footer hint should stay visible:\n{stopped}"
    );
}

// --------------------------------------------------------------- /connect

#[test]
fn connect_wizard_renders_inline_in_the_prompt_region() {
    let mut harness = Harness::new();
    harness.type_str("/connect");
    harness.key(KeyCode::Enter);

    let text = harness.draw();
    assert!(text.contains("Connect"), "{text}");
    assert!(text.contains("Select a provider:"), "{text}");
    assert!(
        text.contains("❯ 1. Anthropic · Claude models — API key"),
        "{text}"
    );
    assert!(text.contains("esc cancel"), "{text}");
    // It is inline, not an overlay: it replaces the input line.
    assert!(!text.contains("Ask anything"), "{text}");
}

#[test]
fn connect_wizard_steps_through_the_custom_endpoint_fields() {
    let mut harness = Harness::new();
    harness.type_str("/connect");
    harness.key(KeyCode::Enter);
    harness.type_str("8"); // the custom endpoint row

    let text = harness.draw();
    assert!(text.contains("Connect Custom endpoint"), "{text}");
    assert!(text.contains("Endpoint URL:"), "{text}");
    assert!(text.contains("API key (optional):"), "{text}");
    assert!(text.contains("tab switch field"), "{text}");
}

#[test]
fn connecting_an_api_key_flows_into_the_model_picker() {
    let mut harness = Harness::new();
    harness.type_str("/connect");
    harness.key(KeyCode::Enter);
    harness.key(KeyCode::Enter); // pick Anthropic
    harness.type_str("sk-live-1234");
    harness.key(KeyCode::Enter); // confirm the key

    let text = harness.draw();
    assert!(text.contains("Select a model:"), "{text}");
    assert!(
        text.contains(&solaris_provider::ProviderConfig::default().models("anthropic")[0].0),
        "{text}"
    );

    harness.key(KeyCode::Enter); // pick the first model
    let text = harness.draw();
    assert!(!text.contains("Select a model:"), "{text}");
    assert!(
        text.contains("anthropic")
            && text.contains(&solaris_provider::ProviderConfig::default().models("anthropic")[0].0),
        "the footer should report the connection:\n{text}"
    );
}

#[test]
fn the_second_provider_row_opens_its_api_key_step() {
    let mut harness = Harness::new();
    harness.type_str("/connect");
    harness.key(KeyCode::Enter);
    harness.key(KeyCode::Down); // the second row — OpenCode Go
    harness.key(KeyCode::Enter);

    let text = harness.draw();
    assert!(text.contains("Connect OpenCode Go"), "{text}");
    assert!(text.contains("Paste your API key:"), "{text}");
}

struct QuestionBackend;

#[async_trait::async_trait]
impl ModelConnector for QuestionBackend {
    async fn model_client(
        self: std::sync::Arc<Self>,
    ) -> Result<solaris_agent::ModelClient, solaris_agent::BackendError> {
        Ok(test_support::client(self.capabilities(), move |request| {
            let fixture = std::sync::Arc::clone(&self);
            async move { fixture.respond(request).await }
        }))
    }

    fn label(&self) -> &str {
        "question"
    }
}

impl QuestionBackend {
    async fn respond(&self, request: TurnRequest) -> Result<AgentEventStream, BackendError> {
        let answered = request
            .history
            .iter()
            .any(|message| message.tool_results().next().is_some());
        let event = if answered {
            AgentEvent::TextDelta("Got your project goal.".into())
        } else {
            AgentEvent::ToolCall(ToolCall::new(
                "ask-1",
                "question",
                serde_json::json!({
                    "questions": [{
                        "id": "goal",
                        "header": "Project Goal",
                        "question": "What is the main goal for this project?",
                        "options": [
                            {"id": "daily", "label": "Personal daily use", "description": "Fast startup and ergonomics."},
                            {"id": "oss", "label": "Open source release", "description": "Cross-platform docs and polish."}
                        ],
                        "multiple": false,
                        "allow_custom": true
                    }]
                }),
            ))
        };
        Ok(Box::pin(futures::stream::iter(vec![
            event,
            AgentEvent::TurnComplete {
                usage: Usage::new(2, 1),
                cost_usd: 0.0,
            },
        ])))
    }
}

#[tokio::test]
async fn question_panel_replaces_the_editor_without_opening_an_overlay() {
    let mut harness = Harness::with_backend(Arc::new(QuestionBackend));
    harness.type_str("plan");
    harness.key(KeyCode::Enter);

    let text = harness.settle_on("Personal daily use").await;
    assert!(
        !harness.tui.overlay_flag().get(),
        "questions must not open a modal overlay"
    );
    assert!(text.contains("Project Goal"), "{text}");
    assert!(text.contains("1. Personal daily use"), "{text}");
    assert!(text.contains("3. Type something."), "{text}");
    assert!(
        !text.contains("Ask anything"),
        "question panel must replace the prompt editor:\n{text}"
    );
    assert!(
        !text.contains("DEFAULT") && !text.contains("上下文"),
        "question panel must also hide the status footer:\n{text}"
    );

    harness.key(KeyCode::Enter);
    let done = harness.settle_turn("Got your project goal.").await;
    assert!(done.contains("Got your project goal."), "{done}");
    assert!(
        !done.contains("Type something."),
        "panel should close:\n{done}"
    );
    assert!(
        done.contains("Ask anything") && done.contains("DEFAULT"),
        "editor and footer should return once the question is answered:\n{done}"
    );
}
