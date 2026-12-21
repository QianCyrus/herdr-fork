//! `dispatch.*` requests: plain-text prompts that reach an agent only while it
//! is ready for input.
//!
//! A send is validated, admitted, and queued, then the queue for that terminal
//! is pumped at once. An idle or done agent therefore receives the prompt in
//! the same request; a working agent receives it from the pump that runs when
//! its state settles. Nothing is ever typed into a blocked agent.

use std::time::{Duration, Instant};

use crate::api::schema::{
    DispatchCancelParams, DispatchInfo, DispatchListParams, DispatchSendParams, ErrorBody,
    ResponseResult,
};
use crate::app::App;
use crate::detect::{Agent, AgentState};
use crate::dispatch::{
    AdmitError, AuditEvent, AuditRecord, CancelError, DispatchEntry, DispatchStatus, NewDispatch,
};
use crate::terminal::TerminalId;

use super::responses::{encode_error, encode_error_body, encode_success};

/// While prompts wait, their targets are rechecked at least this often. State
/// changes normally deliver sooner; the recheck also notices closed terminals
/// and agents that returned to the foreground.
const DISPATCH_RECHECK_INTERVAL: Duration = Duration::from_secs(5);

enum Readiness {
    Ready {
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
        state_change_seq: Option<u64>,
    },
    Wait,
    Gone(&'static str),
}

impl App {
    pub(super) fn handle_dispatch_send(
        &mut self,
        id: String,
        params: DispatchSendParams,
    ) -> String {
        let now = Instant::now();
        let unix_ms = crate::dispatch::current_unix_ms();
        let text = match crate::dispatch::normalize_text(&params.text) {
            Ok(text) => text,
            Err(err) => {
                return self.reject_dispatch(id, &params, "invalid_dispatch_text", err.message())
            }
        };
        let resolved = match self.resolve_agent_target(&params.target) {
            Ok(resolved) => resolved,
            Err(err) => {
                let body = self.agent_target_error_body(err);
                return self.reject_dispatch_body(id, &params, body);
            }
        };
        let origin = params.origin.as_deref().filter(|origin| !origin.is_empty());
        if origin.is_some_and(|origin| {
            self.resolve_terminal_target(origin)
                .is_ok_and(|sender| sender.terminal_id == resolved.terminal_id)
        }) {
            return self.reject_dispatch(
                id,
                &params,
                "dispatch_target_is_origin",
                "a dispatch cannot target the pane that sent it".into(),
            );
        }
        let Some(terminal) = self.state.terminals.get(resolved.terminal_id.as_str()) else {
            let message = format!("agent target {} not found", params.target);
            return self.reject_dispatch(id, &params, "agent_not_found", message);
        };
        let terminal_id = terminal.id.clone();
        let Some(agent) = terminal.effective_known_agent() else {
            let message = format!("{} is not an active agent", params.target);
            return self.reject_dispatch(id, &params, "agent_not_ready", message);
        };
        let rejection = match terminal.state {
            AgentState::Blocked => Some((
                "agent_blocked",
                format!(
                    "agent {} is waiting for an approval or answer; open its pane to respond",
                    params.target
                ),
            )),
            AgentState::Unknown => Some((
                "agent_not_ready",
                format!(
                    "agent {} is in an unknown state; open its pane to check it",
                    params.target
                ),
            )),
            AgentState::Idle | AgentState::Working => {
                terminal.managed_agent_launch_pending().then(|| {
                    (
                        "agent_not_ready",
                        format!("agent {} is still starting", params.target),
                    )
                })
            }
        };
        if let Some((code, message)) = rejection {
            return self.reject_dispatch(id, &params, code, message);
        }
        let in_foreground = self
            .lookup_runtime_sender(resolved.ws_idx, resolved.pane_id)
            .is_some_and(|runtime| super::super::agents::runtime_hosts_agent(runtime, agent));
        if !in_foreground {
            let message = format!(
                "agent {} is not the pane foreground process, so text would reach another program",
                params.target
            );
            return self.reject_dispatch(id, &params, "agent_not_ready", message);
        }
        if let Err(err) = self.state.dispatch_outbox.admit(&terminal_id, now) {
            let (code, message) = match err {
                AdmitError::QueueFull => (
                    "dispatch_queue_full",
                    format!(
                        "{} prompts already wait for {}; cancel one or wait for delivery",
                        crate::dispatch::MAX_QUEUED_PER_TERMINAL,
                        params.target
                    ),
                ),
                AdmitError::RateLimited { retry_after } => (
                    "dispatch_rate_limited",
                    format!(
                        "{} accepted {} prompts in the last minute; retry in {}s",
                        params.target,
                        crate::dispatch::MAX_ACCEPTED_PER_WINDOW,
                        retry_after.as_secs().max(1)
                    ),
                ),
            };
            return self.reject_dispatch(id, &params, code, message);
        }

        let dispatch_id = self.state.dispatch_outbox.enqueue(
            NewDispatch {
                terminal_id: terminal_id.clone(),
                agent,
                target: params.target.clone(),
                text,
                origin: origin.map(str::to_string),
            },
            now,
            unix_ms,
        );
        self.pump_dispatch_terminal(&terminal_id, now);
        let Some(entry) = self.state.dispatch_outbox.get(dispatch_id).cloned() else {
            return encode_error(id, "dispatch_failed", "dispatch record is missing");
        };
        match entry.status {
            DispatchStatus::Queued => {
                let pane_id = self.dispatch_pane_id(&entry);
                self.record_dispatch_audit(&AuditRecord::for_entry(
                    AuditEvent::Queued,
                    &entry,
                    pane_id,
                    unix_ms,
                ));
                if self.dispatch_recheck_at.is_none() {
                    self.dispatch_recheck_at = Some(now + DISPATCH_RECHECK_INTERVAL);
                }
            }
            DispatchStatus::Failed => {
                let reason = entry.reason.as_deref().unwrap_or("delivery failed");
                return encode_error(id, "dispatch_failed", reason.to_string());
            }
            DispatchStatus::Delivered | DispatchStatus::Cancelled | DispatchStatus::Expired => {}
        }
        encode_success(
            id,
            ResponseResult::DispatchSent {
                dispatch: self.dispatch_info(&entry),
            },
        )
    }

    pub(super) fn handle_dispatch_list(
        &mut self,
        id: String,
        params: DispatchListParams,
    ) -> String {
        let dispatches = self
            .state
            .dispatch_outbox
            .entries(params.all)
            .into_iter()
            .map(|entry| self.dispatch_info(entry))
            .collect();
        encode_success(id, ResponseResult::DispatchList { dispatches })
    }

    pub(super) fn handle_dispatch_cancel(
        &mut self,
        id: String,
        params: DispatchCancelParams,
    ) -> String {
        let not_found = |id: String| {
            encode_error(
                id,
                "dispatch_not_found",
                format!("dispatch {} not found", params.dispatch_id),
            )
        };
        let Some(dispatch_id) = crate::dispatch::parse_public_id(&params.dispatch_id) else {
            return not_found(id);
        };
        let unix_ms = crate::dispatch::current_unix_ms();
        match self.state.dispatch_outbox.cancel(dispatch_id, unix_ms) {
            Ok(entry) => {
                let pane_id = self.dispatch_pane_id(&entry);
                self.record_dispatch_audit(&AuditRecord::for_entry(
                    AuditEvent::Cancelled,
                    &entry,
                    pane_id,
                    unix_ms,
                ));
                encode_success(
                    id,
                    ResponseResult::DispatchCancelled {
                        dispatch: self.dispatch_info(&entry),
                    },
                )
            }
            Err(CancelError::NotFound) => not_found(id),
            Err(CancelError::NotQueued(status)) => encode_error(
                id,
                "dispatch_not_queued",
                format!(
                    "dispatch {} is already {}",
                    params.dispatch_id,
                    status_label(status)
                ),
            ),
        }
    }

    /// Reacts to an agent state change for a terminal that has waiting prompts.
    pub(crate) fn handle_dispatch_state_update(
        &mut self,
        update: &crate::app::actions::PaneStateUpdate,
    ) {
        if !self.state.dispatch_outbox.has_queued() {
            return;
        }
        let Some(terminal_id) = self
            .state
            .workspaces
            .get(update.ws_idx)
            .and_then(|workspace| workspace.terminal_id(update.pane_id))
            .cloned()
        else {
            return;
        };
        if self.state.dispatch_outbox.head(&terminal_id).is_none() {
            return;
        }
        if update.agent_released {
            self.fail_dispatch_terminal(&terminal_id, "agent exited before delivery");
        } else if update.previous_agent_label != update.agent_label {
            self.fail_dispatch_terminal(
                &terminal_id,
                "a different agent took over the terminal before delivery",
            );
        } else {
            self.pump_dispatch_terminal(&terminal_id, Instant::now());
        }
    }

    /// The next time waiting prompts need attention.
    pub(crate) fn dispatch_deadline(&self, now: Instant) -> Option<Instant> {
        if !self.state.dispatch_outbox.has_queued() {
            return None;
        }
        [
            self.state.dispatch_outbox.next_deadline(now),
            self.dispatch_recheck_at,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Expires stale prompts and delivers any whose agent is ready. Returns the expired prompts.
    pub(crate) fn run_dispatch_tasks(&mut self, now: Instant) -> Vec<DispatchEntry> {
        let unix_ms = crate::dispatch::current_unix_ms();
        let expired = self.state.dispatch_outbox.expire_due(now, unix_ms);
        for entry in &expired {
            let pane_id = self.dispatch_pane_id(entry);
            self.record_dispatch_audit(&AuditRecord::for_entry(
                AuditEvent::Expired,
                entry,
                pane_id,
                unix_ms,
            ));
        }
        for terminal_id in self.state.dispatch_outbox.queued_terminals() {
            self.pump_dispatch_terminal(&terminal_id, now);
        }
        self.state.dispatch_outbox.prune(now);
        self.dispatch_recheck_at = self
            .state
            .dispatch_outbox
            .has_queued()
            .then(|| now + DISPATCH_RECHECK_INTERVAL);
        expired
    }

    /// Records a terminal write that failed after a prompt was handed to the PTY.
    pub(crate) fn handle_dispatch_delivery_failed(&mut self, dispatch_id: u64, error: String) {
        let unix_ms = crate::dispatch::current_unix_ms();
        if let Some(entry) = self
            .state
            .dispatch_outbox
            .fail_delivered(dispatch_id, error, unix_ms)
        {
            let pane_id = self.dispatch_pane_id(&entry);
            self.record_dispatch_audit(&AuditRecord::for_entry(
                AuditEvent::Failed,
                &entry,
                pane_id,
                unix_ms,
            ));
        }
    }

    /// Delivers the next prompt for `terminal_id` when its agent is ready for input.
    fn pump_dispatch_terminal(&mut self, terminal_id: &TerminalId, now: Instant) {
        let Some(head) = self.state.dispatch_outbox.head(terminal_id) else {
            return;
        };
        let (dispatch_id, agent) = (head.id, head.agent);
        match self.dispatch_readiness(terminal_id, agent, now) {
            Readiness::Ready {
                ws_idx,
                pane_id,
                state_change_seq,
            } => self.deliver_dispatch(dispatch_id, ws_idx, pane_id, state_change_seq, now),
            Readiness::Wait => {}
            Readiness::Gone(reason) => self.fail_dispatch_terminal(terminal_id, reason),
        }
    }

    /// A prompt may be typed only into a settled, idle agent that owns the pane foreground.
    fn dispatch_readiness(
        &self,
        terminal_id: &TerminalId,
        agent: Agent,
        now: Instant,
    ) -> Readiness {
        let Ok(target) = self.resolve_terminal_target(terminal_id.as_str()) else {
            return Readiness::Gone("target terminal closed before delivery");
        };
        let Some(terminal) = self.state.terminals.get(terminal_id) else {
            return Readiness::Gone("target terminal closed before delivery");
        };
        // Identity changes fail the queue from the state update that reports them;
        // anything else that is not plainly ready waits.
        if terminal.effective_known_agent() != Some(agent)
            || terminal.state != AgentState::Idle
            || terminal.managed_agent_launch_pending()
            || !self.state.dispatch_outbox.settled(
                terminal_id,
                terminal.last_agent_state_change_seq,
                now,
            )
        {
            return Readiness::Wait;
        }
        let in_foreground = self
            .lookup_runtime_sender(target.ws_idx, target.pane_id)
            .is_some_and(|runtime| super::super::agents::runtime_hosts_agent(runtime, agent));
        if !in_foreground {
            return Readiness::Wait;
        }
        Readiness::Ready {
            ws_idx: target.ws_idx,
            pane_id: target.pane_id,
            state_change_seq: terminal.last_agent_state_change_seq,
        }
    }

    fn deliver_dispatch(
        &mut self,
        dispatch_id: u64,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
        state_change_seq: Option<u64>,
        now: Instant,
    ) {
        let Some(entry) = self.state.dispatch_outbox.get(dispatch_id).cloned() else {
            return;
        };
        let unix_ms = crate::dispatch::current_unix_ms();
        let submission = match self.lookup_runtime_sender(ws_idx, pane_id) {
            None => Err("terminal runtime unavailable; nothing was sent".to_string()),
            Some(runtime)
                if crate::dispatch::needs_bracketed_paste(&entry.text)
                    && !runtime.bracketed_paste_enabled() =>
            {
                Err("the agent terminal has bracketed paste off, so multi-line text would be submitted line by line; nothing was sent".to_string())
            }
            Some(runtime) => {
                super::agents::queue_agent_text_submission(runtime, entry.agent, &entry.text, None)
            }
        };
        let public_pane_id = self.public_pane_id(ws_idx, pane_id);
        match submission {
            Ok(completion) => {
                if let Some(entry) = self.state.dispatch_outbox.mark_delivered(
                    dispatch_id,
                    state_change_seq,
                    now,
                    unix_ms,
                ) {
                    self.record_dispatch_audit(&AuditRecord::for_entry(
                        AuditEvent::Delivered,
                        &entry,
                        public_pane_id,
                        unix_ms,
                    ));
                }
                self.watch_dispatch_delivery(dispatch_id, completion);
            }
            Err(reason) => {
                if let Some(entry) =
                    self.state
                        .dispatch_outbox
                        .fail_queued(dispatch_id, reason, unix_ms)
                {
                    self.record_dispatch_audit(&AuditRecord::for_entry(
                        AuditEvent::Failed,
                        &entry,
                        public_pane_id,
                        unix_ms,
                    ));
                }
            }
        }
    }

    /// Reports a failed terminal write back to the app as `DispatchDeliveryFailed`.
    fn watch_dispatch_delivery(
        &self,
        dispatch_id: u64,
        completion: std::sync::mpsc::Receiver<std::io::Result<()>>,
    ) {
        let event_tx = self.event_tx.clone();
        let spawned = crate::thread_spawn::spawn_named("herdr-dispatch-delivery", move || {
            let error = match completion.recv() {
                Ok(Ok(())) => return,
                Ok(Err(err)) => err.to_string(),
                Err(_) => "terminal closed before the prompt was written".to_string(),
            };
            let _ = event_tx.blocking_send(crate::events::AppEvent::DispatchDeliveryFailed {
                dispatch_id,
                error,
            });
        });
        if let Err(err) = spawned {
            tracing::warn!(err = %err, dispatch_id, "failed to watch dispatch delivery");
        }
    }

    fn fail_dispatch_terminal(&mut self, terminal_id: &TerminalId, reason: &str) {
        let unix_ms = crate::dispatch::current_unix_ms();
        let failed = self
            .state
            .dispatch_outbox
            .fail_terminal(terminal_id, reason, unix_ms);
        for entry in &failed {
            let pane_id = self.dispatch_pane_id(entry);
            self.record_dispatch_audit(&AuditRecord::for_entry(
                AuditEvent::Failed,
                entry,
                pane_id,
                unix_ms,
            ));
        }
    }

    fn reject_dispatch(
        &self,
        id: String,
        params: &DispatchSendParams,
        code: &str,
        message: String,
    ) -> String {
        self.reject_dispatch_body(
            id,
            params,
            ErrorBody {
                code: code.to_string(),
                message,
            },
        )
    }

    fn reject_dispatch_body(
        &self,
        id: String,
        params: &DispatchSendParams,
        body: ErrorBody,
    ) -> String {
        self.record_dispatch_audit(&AuditRecord::rejected(
            &params.target,
            &params.text,
            params.origin.as_deref(),
            &body.code,
            &body.message,
            crate::dispatch::current_unix_ms(),
        ));
        encode_error_body(id, body)
    }

    fn record_dispatch_audit(&self, record: &AuditRecord) {
        let Some(path) = self.dispatch_audit_path.as_deref() else {
            return;
        };
        if let Err(err) = crate::dispatch::append_audit_record(path, record) {
            tracing::warn!(err = %err, path = %path.display(), "failed to append dispatch audit record");
        }
    }

    fn dispatch_pane_id(&self, entry: &DispatchEntry) -> Option<String> {
        let target = self
            .resolve_terminal_target(entry.terminal_id.as_str())
            .ok()?;
        self.public_pane_id(target.ws_idx, target.pane_id)
    }

    fn dispatch_info(&self, entry: &DispatchEntry) -> DispatchInfo {
        let queued = entry.status == DispatchStatus::Queued;
        DispatchInfo {
            dispatch_id: entry.public_id(),
            status: api_status(entry.status),
            target: entry.target.clone(),
            terminal_id: entry.terminal_id.to_string(),
            pane_id: self.dispatch_pane_id(entry),
            agent: crate::detect::agent_label(entry.agent).to_string(),
            agent_name: self
                .state
                .terminals
                .get(&entry.terminal_id)
                .and_then(|terminal| terminal.agent_name.clone()),
            text: entry.text.clone(),
            origin: entry.origin.clone(),
            queue_position: self
                .state
                .dispatch_outbox
                .queue_position(entry.id)
                .and_then(|position| u32::try_from(position).ok()),
            reason: entry.reason.clone(),
            created_unix_ms: entry.created_unix_ms,
            updated_unix_ms: entry.updated_unix_ms,
            expires_unix_ms: queued.then(|| {
                let ttl_ms =
                    u64::try_from(crate::dispatch::QUEUE_TTL.as_millis()).unwrap_or(u64::MAX);
                entry.created_unix_ms.saturating_add(ttl_ms)
            }),
        }
    }
}

fn api_status(status: DispatchStatus) -> crate::api::schema::DispatchStatus {
    match status {
        DispatchStatus::Queued => crate::api::schema::DispatchStatus::Queued,
        DispatchStatus::Delivered => crate::api::schema::DispatchStatus::Delivered,
        DispatchStatus::Cancelled => crate::api::schema::DispatchStatus::Cancelled,
        DispatchStatus::Expired => crate::api::schema::DispatchStatus::Expired,
        DispatchStatus::Failed => crate::api::schema::DispatchStatus::Failed,
    }
}

fn status_label(status: DispatchStatus) -> &'static str {
    match status {
        DispatchStatus::Queued => "queued",
        DispatchStatus::Delivered => "delivered",
        DispatchStatus::Cancelled => "cancelled",
        DispatchStatus::Expired => "expired",
        DispatchStatus::Failed => "failed",
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;
    use crate::api::schema::{ErrorResponse, SuccessResponse};
    use crate::events::AppEvent;
    use crate::workspace::Workspace;

    const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

    struct Harness {
        app: App,
        agent_pane: crate::layout::PaneId,
        agent_pane_id: String,
        sender_pane_id: String,
        writes: tokio::sync::mpsc::Receiver<Bytes>,
    }

    fn harness(state: AgentState, bracketed_paste: bool) -> Harness {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![
            Workspace::test_new("agents"),
            Workspace::test_new("dispatch"),
        ];
        app.state.ensure_test_terminals();
        app.state.active = Some(0);
        app.state.selected = 0;
        app.state.mode = crate::app::Mode::Terminal;
        let agent_pane = app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = app.state.workspaces[0].tabs[0].panes[&agent_pane]
            .attached_terminal_id
            .clone();
        let terminal = app.state.terminals.get_mut(&terminal_id).unwrap();
        terminal.set_agent_name("worker".into());
        terminal.set_detected_state(Some(Agent::Pi), state);
        let (runtime, writes) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
        if bracketed_paste {
            runtime.test_process_pty_bytes(b"\x1b[?2004h");
        }
        app.state.insert_test_runtime(agent_pane, runtime);
        let agent_pane_id = app.public_pane_id(0, agent_pane).unwrap();
        let sender_pane = app.state.workspaces[1].tabs[0].root_pane;
        let sender_pane_id = app.public_pane_id(1, sender_pane).unwrap();
        assert_ne!(agent_pane_id, sender_pane_id);
        Harness {
            app,
            agent_pane,
            agent_pane_id,
            sender_pane_id,
            writes,
        }
    }

    fn parse_dispatch(response: &str) -> Result<DispatchInfo, ErrorBody> {
        if let Ok(error) = serde_json::from_str::<ErrorResponse>(response) {
            return Err(error.error);
        }
        let success: SuccessResponse = serde_json::from_str(response).unwrap();
        match success.result {
            ResponseResult::DispatchSent { dispatch }
            | ResponseResult::DispatchCancelled { dispatch } => Ok(dispatch),
            other => panic!("unexpected dispatch result {other:?}"),
        }
    }

    impl Harness {
        fn send_from(
            &mut self,
            origin: Option<String>,
            target: &str,
            text: &str,
        ) -> Result<DispatchInfo, ErrorBody> {
            let response = self.app.handle_dispatch_send(
                "req".into(),
                DispatchSendParams {
                    target: target.into(),
                    text: text.into(),
                    origin,
                },
            );
            parse_dispatch(&response)
        }

        fn send(&mut self, text: &str) -> Result<DispatchInfo, ErrorBody> {
            self.send_from(Some(self.sender_pane_id.clone()), "worker", text)
        }

        fn list(&mut self, all: bool) -> Vec<DispatchInfo> {
            let response = self
                .app
                .handle_dispatch_list("req".into(), DispatchListParams { all });
            let success: SuccessResponse = serde_json::from_str(&response).unwrap();
            let ResponseResult::DispatchList { dispatches } = success.result else {
                panic!("expected dispatch list");
            };
            dispatches
        }

        fn observe(&mut self, agent: Option<Agent>, state: AgentState, process_exited: bool) {
            self.app.handle_internal_event(AppEvent::StateChanged {
                pane_id: self.agent_pane,
                agent,
                state,
                visible_blocker: state == AgentState::Blocked,
                visible_working: state == AgentState::Working,
                process_exited,
                observed_at: Instant::now(),
            });
        }

        fn set_state(&mut self, state: AgentState) {
            self.observe(Some(Agent::Pi), state, false);
        }

        async fn next_write(&mut self) -> Bytes {
            tokio::time::timeout(WRITE_TIMEOUT, self.writes.recv())
                .await
                .expect("terminal write within the timeout")
                .expect("terminal channel stays open")
        }

        async fn expect_submission(&mut self, text: &str) {
            assert_eq!(
                self.next_write().await,
                Bytes::from(format!("\x1b[200~{text}\x1b[201~"))
            );
            assert_eq!(self.next_write().await, Bytes::from_static(b"\r"));
        }

        fn assert_nothing_written(&mut self) {
            std::thread::sleep(Duration::from_millis(50));
            assert!(
                self.writes.try_recv().is_err(),
                "nothing may reach the agent"
            );
        }
    }

    #[tokio::test]
    async fn idle_agent_receives_the_prompt_at_once_as_bracketed_paste_then_enter() {
        let mut harness = harness(AgentState::Idle, true);

        let dispatch = harness.send("fix the login button\nkeep contrast").unwrap();

        assert_eq!(
            dispatch.status,
            crate::api::schema::DispatchStatus::Delivered
        );
        assert_eq!(dispatch.dispatch_id, "d1");
        assert_eq!(dispatch.agent, "pi");
        assert_eq!(dispatch.agent_name.as_deref(), Some("worker"));
        assert_eq!(
            dispatch.pane_id.as_deref(),
            Some(harness.agent_pane_id.as_str())
        );
        assert_eq!(
            dispatch.origin.as_deref(),
            Some(harness.sender_pane_id.as_str())
        );
        assert_eq!(dispatch.queue_position, None);
        harness
            .expect_submission("fix the login button\nkeep contrast")
            .await;
    }

    #[tokio::test]
    async fn working_agent_gets_the_prompt_only_after_its_turn_settles() {
        let mut harness = harness(AgentState::Working, true);

        let dispatch = harness.send("add a concurrency test").unwrap();

        assert_eq!(dispatch.status, crate::api::schema::DispatchStatus::Queued);
        assert_eq!(dispatch.queue_position, Some(1));
        assert!(dispatch.expires_unix_ms.is_some());
        harness.assert_nothing_written();
        assert!(harness.app.dispatch_deadline(Instant::now()).is_some());

        harness.set_state(AgentState::Idle);

        harness.expect_submission("add a concurrency test").await;
        let listed = harness.list(true);
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed[0].status,
            crate::api::schema::DispatchStatus::Delivered
        );
        assert!(harness.list(false).is_empty());
        assert_eq!(harness.app.dispatch_deadline(Instant::now()), None);
    }

    #[tokio::test]
    async fn a_second_prompt_waits_for_the_turn_started_by_the_first() {
        let mut harness = harness(AgentState::Idle, true);
        harness.send("first").unwrap();
        harness.expect_submission("first").await;

        // Detection has not seen the agent start working yet.
        let second = harness.send("second").unwrap();
        assert_eq!(second.status, crate::api::schema::DispatchStatus::Queued);
        harness.assert_nothing_written();

        harness.set_state(AgentState::Working);
        harness.assert_nothing_written();
        harness.set_state(AgentState::Idle);
        harness.expect_submission("second").await;
    }

    #[tokio::test]
    async fn queued_prompt_is_never_typed_into_a_blocked_agent() {
        let mut harness = harness(AgentState::Working, true);
        harness.send("continue").unwrap();

        harness.set_state(AgentState::Blocked);
        harness.assert_nothing_written();
        assert_eq!(harness.list(false).len(), 1);

        harness.set_state(AgentState::Idle);
        harness.expect_submission("continue").await;
    }

    #[tokio::test]
    async fn blocked_unknown_and_shell_targets_are_rejected_before_any_input() {
        let mut blocked = harness(AgentState::Blocked, true);
        assert_eq!(blocked.send("yes").unwrap_err().code, "agent_blocked");
        blocked.assert_nothing_written();

        let mut unknown = harness(AgentState::Unknown, true);
        assert_eq!(unknown.send("hello").unwrap_err().code, "agent_not_ready");
        unknown.assert_nothing_written();

        let mut shell = harness(AgentState::Idle, true);
        let sender = shell.sender_pane_id.clone();
        let error = shell.send_from(None, &sender, "ls -la").unwrap_err();
        assert_eq!(error.code, "agent_not_found");
        assert!(shell.list(true).is_empty());
    }

    #[tokio::test]
    async fn a_dispatch_to_the_sender_pane_is_rejected() {
        let mut harness = harness(AgentState::Idle, true);
        let own_pane = harness.agent_pane_id.clone();

        let error = harness
            .send_from(Some(own_pane.clone()), &own_pane, "loop forever")
            .unwrap_err();

        assert_eq!(error.code, "dispatch_target_is_origin");
        harness.assert_nothing_written();
    }

    #[tokio::test]
    async fn invalid_text_is_rejected_and_never_reaches_the_terminal() {
        let mut harness = harness(AgentState::Idle, true);
        for text in [
            "stop\u{1b}[201~\u{3}",
            "",
            "x".repeat(crate::dispatch::MAX_TEXT_CHARS + 1).as_str(),
        ] {
            assert_eq!(
                harness.send(text).unwrap_err().code,
                "invalid_dispatch_text"
            );
        }
        harness.assert_nothing_written();
        assert!(harness.list(true).is_empty());
    }

    #[tokio::test]
    async fn multiline_text_is_not_delivered_without_bracketed_paste() {
        let mut harness = harness(AgentState::Idle, false);

        let error = harness.send("line one\nline two").unwrap_err();

        assert_eq!(error.code, "dispatch_failed");
        assert!(error.message.contains("bracketed paste"));
        harness.assert_nothing_written();
        assert_eq!(
            harness.list(true)[0].status,
            crate::api::schema::DispatchStatus::Failed
        );
        // One line needs no paste brackets.
        harness.send("single line").unwrap();
        assert_eq!(
            harness.next_write().await,
            Bytes::from_static(b"single line")
        );
    }

    #[tokio::test]
    async fn queued_prompts_fail_when_the_agent_exits() {
        let mut harness = harness(AgentState::Working, true);
        harness.send("one").unwrap();
        harness.send("two").unwrap();

        harness.observe(None, AgentState::Idle, true);

        harness.assert_nothing_written();
        let listed = harness.list(true);
        assert_eq!(listed.len(), 2);
        for dispatch in &listed {
            assert_eq!(dispatch.status, crate::api::schema::DispatchStatus::Failed);
            assert!(dispatch.reason.is_some());
        }
    }

    #[tokio::test]
    async fn cancel_withdraws_a_queued_prompt_only() {
        let mut harness = harness(AgentState::Working, true);
        let queued = harness.send("maybe later").unwrap();

        let cancelled = parse_dispatch(&harness.app.handle_dispatch_cancel(
            "req".into(),
            DispatchCancelParams {
                dispatch_id: queued.dispatch_id.clone(),
            },
        ))
        .unwrap();
        assert_eq!(
            cancelled.status,
            crate::api::schema::DispatchStatus::Cancelled
        );
        let again = parse_dispatch(&harness.app.handle_dispatch_cancel(
            "req".into(),
            DispatchCancelParams {
                dispatch_id: queued.dispatch_id,
            },
        ))
        .unwrap_err();
        assert_eq!(again.code, "dispatch_not_queued");
        let missing = parse_dispatch(&harness.app.handle_dispatch_cancel(
            "req".into(),
            DispatchCancelParams {
                dispatch_id: "d99".into(),
            },
        ))
        .unwrap_err();
        assert_eq!(missing.code, "dispatch_not_found");

        harness.set_state(AgentState::Idle);
        harness.assert_nothing_written();
    }

    #[tokio::test]
    async fn queue_and_rate_limits_reject_floods() {
        let mut harness = harness(AgentState::Working, true);
        for index in 0..crate::dispatch::MAX_ACCEPTED_PER_WINDOW {
            harness.send(&format!("prompt {index}")).unwrap();
        }

        let error = harness.send("one too many").unwrap_err();

        assert_eq!(error.code, "dispatch_rate_limited");
        assert_eq!(
            harness.list(false).len(),
            crate::dispatch::MAX_ACCEPTED_PER_WINDOW
        );
    }

    #[tokio::test]
    async fn dispatch_tasks_expire_old_prompts_and_report_them() {
        let mut harness = harness(AgentState::Working, true);
        harness.send("stale").unwrap();

        assert!(harness
            .app
            .run_dispatch_tasks(Instant::now() + Duration::from_secs(60))
            .is_empty());
        let expired = harness
            .app
            .run_dispatch_tasks(Instant::now() + crate::dispatch::QUEUE_TTL);

        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].public_id(), "d1");
        assert_eq!(
            harness.list(true)[0].status,
            crate::api::schema::DispatchStatus::Expired
        );
        assert_eq!(harness.app.dispatch_deadline(Instant::now()), None);
        harness.set_state(AgentState::Idle);
        harness.assert_nothing_written();
    }

    #[tokio::test]
    async fn failed_terminal_write_marks_the_delivery_failed() {
        let mut harness = harness(AgentState::Idle, true);
        harness.send("hello").unwrap();
        harness.expect_submission("hello").await;

        harness
            .app
            .handle_internal_event(AppEvent::DispatchDeliveryFailed {
                dispatch_id: 1,
                error: "pty closed".into(),
            });

        let listed = harness.list(true);
        assert_eq!(listed[0].status, crate::api::schema::DispatchStatus::Failed);
        assert_eq!(listed[0].reason.as_deref(), Some("pty closed"));
    }

    #[tokio::test]
    async fn every_decision_is_appended_to_the_audit_log() {
        let mut harness = harness(AgentState::Working, true);
        let path = std::env::temp_dir()
            .join(format!(
                "herdr-dispatch-app-audit-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ))
            .join("dispatch-audit.jsonl");
        harness.app.dispatch_audit_path = Some(path.clone());

        harness.send("queued prompt").unwrap();
        harness.send("bad \u{1b}").unwrap_err();
        harness.set_state(AgentState::Idle);
        harness.expect_submission("queued prompt").await;

        let events: Vec<(String, Option<String>)> = crate::dispatch::read_audit_tail(&path, 10)
            .unwrap()
            .iter()
            .map(|line| {
                let record: crate::dispatch::AuditRecord = serde_json::from_str(line).unwrap();
                (
                    serde_json::to_value(record.event)
                        .unwrap()
                        .as_str()
                        .unwrap()
                        .to_string(),
                    record.code,
                )
            })
            .collect();
        assert_eq!(
            events,
            vec![
                ("queued".to_string(), None),
                (
                    "rejected".to_string(),
                    Some("invalid_dispatch_text".to_string())
                ),
                ("delivered".to_string(), None),
            ]
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
