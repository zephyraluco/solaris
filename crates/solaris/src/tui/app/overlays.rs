use super::*;

impl App {
    pub(super) fn on_dialog_message(&mut self, message: DialogMessage) {
        match message {
            DialogMessage::Question {
                session_id,
                request_id,
                response,
            } => {
                self.sessions
                    .answer_question(&session_id, request_id, response);
            }
            DialogMessage::Cancelled => {}
            DialogMessage::Theme(name) => self.set_theme(&name),
            DialogMessage::Session(id) => self.switch_session(&id, false),
            DialogMessage::Undo(id) => self.apply_undo(&id),
            DialogMessage::Confirm {
                action: ConfirmAction::RunTool(id),
                accepted,
            } => self.resolve_approval(
                id,
                if accepted {
                    crate::tui::containers::ApprovalDecision::ApproveOnce
                } else {
                    crate::tui::containers::ApprovalDecision::Deny
                },
            ),
            DialogMessage::Confirm {
                action: ConfirmAction::ClearTranscript,
                accepted: true,
            } => {
                self.sessions.dispatch_clear();
            }

            DialogMessage::Confirm {
                accepted: false, ..
            } => {}
        }
    }

    // ----------------------------------------------------------------- dialogs

    pub(super) fn push_overlay(&mut self, component: Box<dyn Component>, options: OverlayOptions) {
        self.overlay_queue.borrow_mut().push((component, options));
    }

    pub(super) fn resolve_approval(
        &mut self,
        id: u64,
        decision: crate::tui::containers::ApprovalDecision,
    ) {
        use crate::tui::containers::ApprovalDecision;
        self.session_page.bottom.remove_approval(id);
        // The loop is still waiting on this answer, so it is sent even when
        // the prompt was dismissed: a denial is a real answer.
        let Some(pending) = self.pending_approvals.remove(&id) else {
            return;
        };
        match decision {
            ApprovalDecision::ApproveOnce => {
                let _ = pending.reply.send(Approval::Approved);
            }
            ApprovalDecision::ApproveSession => {
                let rule = solaris_agent::SessionAllowRule::for_call(&pending.call);
                let label = rule.label();
                if let Some(session_approver) = &self.session_approver {
                    session_approver.allow(rule.clone());
                }
                let _ = pending.reply.send(Approval::Approved);
                // Auto-approve any other queued calls covered by the new rule.
                let matching_ids: Vec<u64> = self
                    .pending_approvals
                    .iter()
                    .filter(|(_, queued)| rule.matches(&queued.call))
                    .map(|(queued_id, _)| *queued_id)
                    .collect();
                for queued_id in matching_ids {
                    self.session_page.bottom.remove_approval(queued_id);
                    if let Some(queued) = self.pending_approvals.remove(&queued_id) {
                        let _ = queued.reply.send(Approval::Approved);
                    }
                }
                self.notifications
                    .info(format!("allowed for session: {label}"));
            }
            ApprovalDecision::Deny => {
                let _ = pending.reply.send(Approval::Denied);
            }
            ApprovalDecision::DenyWithFeedback(reason) => {
                let _ = pending.reply.send(Approval::DeniedWithReason(reason));
            }
        }
    }

    /// Answer a call the loop is waiting on.
    ///
    /// The policy layer has already decided this call needs confirmation,
    /// including read-only calls covered by an explicit ask rule.
    pub(super) fn request_approval(&mut self, request: ApprovalRequest) {
        let ApprovalRequest { call, reply } = request;
        if self
            .session_approver
            .as_ref()
            .is_some_and(|session| session.matches(&call))
        {
            let _ = reply.send(Approval::Approved);
            return;
        }

        let id = self.next_approval_id;
        self.next_approval_id = self.next_approval_id.wrapping_add(1);
        let scope_label = solaris_agent::SessionAllowRule::for_call(&call).label();
        let panel = crate::tui::containers::ApprovalPanel::new(
            id,
            &call.name,
            describe_call(&call),
            scope_label,
            &self.theme,
        );
        self.pending_approvals
            .insert(id, PendingApproval { call, reply });
        self.session_page.bottom.push_approval(panel);
    }

    pub(super) fn open_help(&mut self) {
        let lines = help_lines(&self.theme, crate::tui::commands::PROMPT_SLASH_COMMANDS);
        let dialog = TextDialog::new(
            "Help",
            "↑↓ scroll · enter or esc closes",
            lines,
            &self.theme,
            self.dialog_tx.clone(),
        );
        self.push_overlay(
            Box::new(dialog),
            OverlayOptions::centered()
                .width(SizeValue::Percent(74))
                .max_height(SizeValue::Percent(85)),
        );
    }

    /// Open the inline `/skills` picker in `BottomDock`.
    pub(super) fn open_skills(&mut self) {
        if self.resources.skills.is_empty() {
            self.notifications
                .info("no skills found — a skill is a directory holding a SKILL.md".to_string());
            return;
        }

        let picker = crate::tui::skill::SkillPicker::new(&self.theme, &self.resources.skills);
        self.session_page
            .bottom
            .set_inline(Some(Inline::Skill(picker)));
        self.notifications.clear();
    }

    pub(super) fn open_stats(&mut self) {
        let snapshot = self.sessions.agent.snapshot();
        self.session.billing = snapshot.billing.or(self.session.billing);
        self.session.context = snapshot.context(self.config.mode);
        let backend = snapshot.label;
        let model = if snapshot.model.is_empty() {
            "(none yet)".to_string()
        } else {
            snapshot.model
        };
        let lines = stats_lines(
            &self.theme,
            &self.session,
            &model,
            &backend,
            self.config.mode,
            u64::from(
                snapshot
                    .capabilities
                    .context_window
                    .unwrap_or(DEFAULT_CONTEXT_WINDOW),
            ),
            snapshot.capabilities.price_known,
        );
        let dialog = TextDialog::new(
            "Stats",
            "enter or esc closes",
            lines,
            &self.theme,
            self.dialog_tx.clone(),
        );
        self.push_overlay(
            Box::new(dialog),
            OverlayOptions::centered().width(SizeValue::Percent(60)),
        );
    }

    /// `/context [full|system|<turn>]` inspects the active model context window.
    pub(super) fn open_context(&mut self, args: &str) {
        let view = match ContextViewMode::parse(args) {
            Ok(view) => view,
            Err(error) => {
                self.notifications.error(error);
                return;
            }
        };

        let inspection = self.sessions.agent.inspect_context(self.config.mode);
        self.session.context = inspection.usage;

        if let ContextViewMode::Turn(turn) = view {
            let total_turns = inspection.turn_count();
            if total_turns == 0 {
                self.notifications.warning("no turns in active context yet");
                return;
            }
            if turn > total_turns {
                let plural = if total_turns == 1 { "" } else { "s" };
                self.notifications.warning(format!(
                    "turn #{turn} not found — active context has {total_turns} turn{plural}"
                ));
                return;
            }
        }

        let theme = self.theme.clone();
        let title = view.title();
        let dialog = TextDialog::reflowable(
            title,
            "↑↓ / PgUp PgDn scroll · /context full | system | <turn> · esc closes",
            &self.theme,
            move |width| context_lines(&inspection, view, width, &theme),
            self.dialog_tx.clone(),
        );
        self.push_overlay(
            Box::new(dialog),
            OverlayOptions::centered()
                .width(SizeValue::Percent(84))
                .max_height(SizeValue::Percent(88)),
        );
    }

    /// `/buddy` shows the companion; `/buddy name <name>` names it.
    pub(super) fn open_buddy(&mut self, args: &str) {
        if let Some(name) = args.strip_prefix("name") {
            self.name_buddy(name.trim());
            return;
        }

        let lines = buddy_lines(&self.buddy, &self.theme);
        let dialog = TextDialog::new(
            "Buddy",
            "↑↓ scroll · enter or esc closes",
            lines,
            &self.theme,
            self.dialog_tx.clone(),
        );
        self.push_overlay(
            Box::new(dialog),
            OverlayOptions::centered().width(SizeValue::Percent(60)),
        );
    }

    /// Give the companion a name and remember it.
    fn name_buddy(&mut self, name: &str) {
        if name.is_empty() {
            self.notifications
                .error("usage: /buddy name <name>".to_string());
            return;
        }

        let name = name.chars().take(24).collect::<String>();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or(0);
        self.buddy.soul = Some(Soul::new(
            name.clone(),
            self.buddy
                .soul
                .as_ref()
                .map(|soul| soul.personality.clone())
                .unwrap_or_default(),
            now_ms,
        ));
        self.persist_buddy();
        self.notifications.info(format!(
            "buddy: {name} the {}",
            self.buddy.bones.species.as_str()
        ));
    }

    pub(super) fn open_theme_dialog(&mut self) {
        let current = self.config.theme.clone();
        let items = Theme::NAMES
            .iter()
            .map(|name| SelectItem::new(*name, *name).description(theme_description(name)))
            .collect::<Vec<_>>();
        let dialog = SelectDialog::new(
            "Theme",
            HINT_SELECT,
            items,
            &self.theme,
            self.dialog_tx.clone(),
            |value| DialogMessage::Theme(value.to_string()),
        )
        .label("Select a theme:")
        .selected(&current);
        self.push_overlay(
            Box::new(dialog),
            OverlayOptions::centered().width(SizeValue::Percent(50)),
        );
    }

    pub(super) fn open_clear_confirm(&mut self) {
        let body = "This removes every turn from the transcript. It cannot be undone.";
        let dialog = ConfirmDialog::new(
            "Clear transcript",
            body,
            ConfirmAction::ClearTranscript,
            &self.theme,
            self.dialog_tx.clone(),
        );
        self.push_overlay(
            Box::new(dialog),
            OverlayOptions::centered().width(SizeValue::Percent(50)),
        );
    }

    pub(super) fn changes_artifact_dir(&self) -> PathBuf {
        self.sessions
            .agent
            .journal()
            .map(|journal| journal.store().artifact_dir())
            .unwrap_or_else(std::env::temp_dir)
    }

    /// `/undo [last|<change-id>]` restores a recorded file edit or opens a picker.
    pub(super) fn open_undo(&mut self, args: &str) {
        let arg = args.trim();
        let artifact_dir = self.changes_artifact_dir();

        if !arg.is_empty() && arg != "last" {
            self.apply_undo(arg);
            return;
        }

        let canonical_cwd = std::fs::canonicalize(&self.cwd).unwrap_or_else(|_| self.cwd.clone());
        let changes = match solaris_tools::changes::list_recent(&artifact_dir) {
            Ok(all) => all
                .into_iter()
                .filter(|change| change.path.starts_with(&canonical_cwd))
                .collect::<Vec<_>>(),
            Err(error) => {
                self.notifications
                    .error(format!("could not read recorded changes: {error}"));
                return;
            }
        };

        if changes.is_empty() {
            self.notifications
                .info("no recorded file changes in this workspace".to_string());
            return;
        }

        if arg == "last" {
            let latest_id = changes[0].id.clone();
            self.apply_undo(&latest_id);
            return;
        }

        let items: Vec<SelectItem> = changes
            .iter()
            .take(50)
            .map(|change| {
                let display = change
                    .path
                    .strip_prefix(&canonical_cwd)
                    .map(|rel| rel.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| change.path.display().to_string());
                let summary = describe_change_patch(change);
                SelectItem::new(&change.id, display)
                    .description(format!("{summary} · {}", change.id))
            })
            .collect();

        let dialog = SelectDialog::new(
            "Undo File Change",
            HINT_SELECT,
            items,
            &self.theme,
            self.dialog_tx.clone(),
            |id| DialogMessage::Undo(id.to_string()),
        )
        .label("Select a file change to restore (newest first):");

        self.push_overlay(
            Box::new(dialog),
            OverlayOptions::centered()
                .width(SizeValue::Percent(76))
                .max_height(SizeValue::Percent(80)),
        );
    }

    pub(super) fn apply_undo(&mut self, id: &str) {
        let artifact_dir = self.changes_artifact_dir();
        match solaris_tools::changes::undo(&artifact_dir, id) {
            Ok(change) => {
                let canonical_cwd =
                    std::fs::canonicalize(&self.cwd).unwrap_or_else(|_| self.cwd.clone());
                let display = change
                    .path
                    .strip_prefix(&canonical_cwd)
                    .map(|rel| rel.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| change.path.display().to_string());
                let verb = if change.before_hash.is_some() {
                    "restored"
                } else {
                    "removed created file"
                };
                self.notifications
                    .info(format!("{verb} {display} ({})", change.id));
            }
            Err(error) => {
                self.notifications
                    .error(format!("undo failed for {id}: {error}"));
            }
        }
    }

    // ----------------------------------------------------------------- connect
}

fn describe_change_patch(change: &solaris_tools::changes::FileChange) -> String {
    if change.before_hash.is_none() {
        return "new file".into();
    }
    let mut added = 0usize;
    let mut removed = 0usize;
    for line in change.patch.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            added += 1;
        } else if line.starts_with('-') {
            removed += 1;
        }
    }
    format!("+{added}/-{removed}")
}
