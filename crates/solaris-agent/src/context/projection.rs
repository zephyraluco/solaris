//! Request views and token anchors delegated to rig-memory. Never a message author.
use rig_core::{completion::ToolDefinition, conversation::Conversation, message::Message};
use serde::Serialize;
use sha2::{Digest, Sha256};
use solaris_backend::{ContextUsage, Usage};
use solaris_types::ToolSpec;
use std::sync::{Arc, OnceLock};

#[derive(Debug, Clone)]
pub(crate) struct Header {
    pub base_id: String,
    pub request_id: String,
    system: Arc<str>,
    tools: Arc<[ToolDefinition]>,
    tokens: Arc<OnceLock<u64>>,
}
fn digest(value: &impl Serialize) -> String {
    serde_json::to_vec(value)
        .map(|bytes| format!("{:x}", Sha256::digest(bytes)))
        .unwrap_or_default()
}
impl Header {
    pub fn tools(&self) -> impl Iterator<Item = &ToolDefinition> {
        self.tools.iter()
    }

    pub fn new(model: &str, system: &str, tools: &[ToolSpec]) -> Self {
        let request_id = digest(&(model, system, tools));
        Self {
            base_id: request_id.clone(),
            request_id,
            system: system.into(),
            tokens: Arc::default(),
            tools: tools
                .iter()
                .filter_map(|tool| {
                    let name = rig_core::message::ToolName::new(&tool.name).ok()?;
                    Some(ToolDefinition::new(
                        name,
                        &tool.description,
                        tool.parameters.clone(),
                    ))
                })
                .collect(),
        }
    }
}

fn estimate_messages(messages: &[Arc<Message>]) -> u64 {
    let counter = rig_memory::HeuristicTokenCounter::default();
    messages
        .iter()
        .map(|message| counter.count(message) as u64)
        .fold(0, u64::saturating_add)
}

fn header_tokens(header: &Header) -> u64 {
    *header.tokens.get_or_init(|| {
        let counter = rig_memory::HeuristicTokenCounter::default();
        let prompt = if header.system.is_empty() {
            0
        } else {
            counter.count(&Message::system(header.system.as_ref()))
        };
        let tools = header
            .tools()
            .map(|tool| counter.count_tool(tool))
            .fold(0, usize::saturating_add);
        prompt.saturating_add(tools) as u64
    })
}

// A projection only grows between resets. Reuse the estimate for the same
// range start, counting only newly appended messages on the next refresh.
#[derive(Default)]
struct Estimate {
    start: usize,
    end: usize,
    tokens: u64,
}

impl Estimate {
    fn count(&mut self, history: &[Arc<Message>], start: usize) -> u64 {
        if self.start != start {
            *self = Self {
                start,
                end: start,
                tokens: 0,
            };
        }
        if self.end < history.len() {
            self.tokens = self
                .tokens
                .saturating_add(estimate_messages(&history[self.end..]));
            self.end = history.len();
        }
        self.tokens
    }
}

struct Request {
    header: String,
    len: usize,
    pending: Option<rig_core::completion::Usage>,
}

#[derive(Default)]
pub(crate) struct Projection {
    history: Conversation,
    initialized: bool,
    anchor: Option<rig_memory::Anchor>,
    request: Option<Request>,
    estimate: Estimate,
}
impl Projection {
    pub fn initialized(&self) -> bool {
        self.initialized
    }
    /// Keep shared native messages stable while the SDK extends its history.
    /// Any edit, replacement or rollback invalidates the process-local anchor.
    pub fn sync<'a>(&mut self, messages: impl IntoIterator<Item = &'a Arc<Message>> + Clone) {
        // Consume borrowed references through the common prefix. Only new
        // entries need an owned Arc, including when the prompt is chained on.
        let mut remaining = messages.clone().into_iter();
        let unchanged = self.history.messages().iter().all(|old| {
            remaining
                .next()
                .is_some_and(|next| Arc::ptr_eq(old, next) || old == next)
        });
        if !unchanged {
            *self = Self::default();
            remaining = messages.into_iter();
        }
        self.initialized = true;
        self.history.extend(remaining.cloned());
        if let Some(request) = &mut self.request
            && let Some(usage) = request.pending.take()
        {
            let through = if matches!(
                self.history.messages().get(request.len).map(AsRef::as_ref),
                Some(Message::Assistant(_))
            ) {
                self.history.id(request.len)
            } else {
                request
                    .len
                    .checked_sub(1)
                    .and_then(|at| self.history.id(at))
            };
            self.anchor = through.map(|through| rig_memory::Anchor { usage, through });
        }
    }
    pub fn observe(&mut self, usage: Usage) {
        let Some(request) = self.request.as_mut().filter(|_| !usage.estimated) else {
            self.anchor = None;
            self.request = None;
            return;
        };
        let mut measured = rig_core::completion::Usage::new();
        measured.input_tokens = Some(
            u64::from(usage.input_tokens)
                + u64::from(usage.cache_read_tokens)
                + u64::from(usage.cache_write_tokens),
        );
        measured.output_tokens = Some(u64::from(usage.output_tokens));
        measured.cached_input_tokens = Some(u64::from(usage.cache_read_tokens));
        measured.cache_creation_input_tokens = Some(u64::from(usage.cache_write_tokens));
        request.pending = Some(measured);
    }
    pub fn context(&mut self, header: &Header, sent: bool) -> ContextUsage {
        if !sent && self.history.messages().is_empty() {
            return ContextUsage {
                tokens: Some(0),
                window: 0,
                estimated: false,
            };
        }
        let history = self.history.messages();
        let measured = self
            .request
            .as_ref()
            .filter(|request| request.header == header.request_id)
            .and_then(|request| {
                let anchor = self.anchor.as_ref()?;
                // A measurement ends at the reply or at the last input.
                let end = if self.history.id(request.len) == Some(anchor.through) {
                    request.len + 1
                } else if self.history.id(request.len.checked_sub(1)?) == Some(anchor.through) {
                    request.len
                } else {
                    return None;
                };
                Some((anchor.usage.context_tokens()?, end))
            });
        let (base, start) = measured.unwrap_or_else(|| (header_tokens(header), 0));
        let tokens = base.saturating_add(self.estimate.count(history, start));
        if sent {
            // Never relabel an old measurement with a newly sent request's header.
            if measured.is_none() {
                self.anchor = None;
            }
            self.request = Some(Request {
                header: header.request_id.clone(),
                len: history.len(),
                pending: None,
            });
        }
        ContextUsage {
            tokens: Some(u32::try_from(tokens).unwrap_or(u32::MAX)),
            window: 0,
            estimated: measured.is_none() || start < history.len(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn messages(text: &str) -> Vec<Arc<Message>> {
        vec![Arc::new(Message::user(text))]
    }
    #[test]
    fn anchors_include_cache_traffic_once_and_estimate_only_the_tail() {
        let header = Header::new("model", "system", &[]);
        let mut projection = Projection::default();
        let mut history = messages("question");
        projection.sync(&history);
        projection.context(&header, true);
        projection.observe(Usage::new(100, 20).with_cache(1000, 0));
        history.push(Arc::new(Message::assistant("answer")));
        projection.sync(&history);
        assert_eq!(
            projection.context(&header, false),
            ContextUsage {
                tokens: Some(1120),
                window: 0,
                estimated: false
            }
        );
        history.push(Arc::new(Message::user("tail")));
        projection.sync(&history);
        let expected_tail = rig_memory::HeuristicTokenCounter::default().count(&history[2]);
        assert_eq!(
            projection.context(&header, false).tokens,
            Some(1120 + expected_tail as u32)
        );
    }
    #[test]
    fn request_changes_and_replacements_invalidate_measurements() {
        let header = Header::new("model", "system", &[]);
        let mut projection = Projection::default();
        let mut history = messages("question");
        projection.sync(&history);
        projection.context(&header, true);
        projection.observe(Usage::new(10000, 20));
        history.push(Arc::new(Message::assistant("reply")));
        projection.sync(&history);
        assert!(!projection.context(&header, false).estimated);
        let changed = Header::new(
            "model",
            "system",
            &[ToolSpec::new(
                "read",
                "Read",
                serde_json::json!({"type":"object"}),
            )],
        );
        assert!(projection.context(&changed, false).estimated);
        projection.sync(&messages("summary"));
        let context = projection.context(&header, false);
        assert!(context.estimated && context.tokens.unwrap() < 1000);
    }
    #[test]
    fn sending_a_changed_request_cannot_relabel_an_old_measurement() {
        let first = Header::new("model", "first", &[]);
        let next = Header::new("model", "next", &[]);
        let mut projection = Projection::default();
        let history = messages("question");
        projection.sync(&history);
        projection.context(&first, true);
        projection.observe(Usage::new(10000, 20));
        projection.sync(&history);
        assert!(!projection.context(&first, false).estimated);
        let estimate = projection.context(&next, true);
        assert!(estimate.estimated);
        assert_eq!(projection.context(&next, false), estimate);
    }

    #[test]
    fn incremental_estimates_match_fresh_views_after_edits_and_rollbacks() {
        let header = Header::new("model", "system", &[]);
        let mut projection = Projection::default();
        let mut history = messages("start");
        for i in 0..16 {
            history.push(Arc::new(Message::user("more ".repeat(i + 1))));
            projection.sync(&history);
            assert_eq!(
                projection.context(&header, false).tokens,
                Some((header_tokens(&header) + estimate_messages(&history)) as u32)
            );
        }
        history[1] = Arc::new(Message::user("replacement ".repeat(100)));
        for len in [history.len(), 3, 1] {
            projection.sync(&history[..len]);
            let mut fresh = Projection::default();
            fresh.sync(&history[..len]);
            assert_eq!(
                projection.context(&header, false),
                fresh.context(&header, false)
            );
        }
    }

    #[test]
    fn restored_views_estimate_instead_of_reusing_process_local_anchors() {
        let header = Header::new("model", "system", &[]);
        let mut projection = Projection::default();
        projection.sync(&messages("restored"));
        assert!(projection.context(&header, false).estimated);
    }
    #[test]
    fn empty_unsent_history_reports_zero_context_tokens() {
        let header = Header::new(
            "model",
            &"system prompt ".repeat(500),
            &[ToolSpec::new(
                "read",
                "Read a file",
                serde_json::json!({"type":"object","properties":{"path":{"type":"string"}}}),
            )],
        );
        let mut projection = Projection::default();
        projection.sync(&[]);
        assert_eq!(
            projection.context(&header, false),
            ContextUsage {
                tokens: Some(0),
                window: 0,
                estimated: false,
            }
        );

        projection.sync(&messages("hello"));
        let active = projection.context(&header, false);
        assert!(active.estimated);
        assert!(active.tokens.unwrap_or(0) > 1000);
    }
}
