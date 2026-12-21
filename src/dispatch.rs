//! Plain-text prompt dispatch to coding agents.
//!
//! A dispatch is one prompt addressed to one agent terminal. Herdr delivers it
//! only while that agent is ready for input: a ready agent receives it at once,
//! a working agent receives it after its current turn settles, and a blocked
//! agent is never typed into. This module owns the outbox as pure data; `App`
//! resolves terminals, checks live agent state, and performs delivery.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::detect::Agent;
use crate::terminal::TerminalId;

/// Longest accepted prompt, counted in Unicode scalar values.
pub(crate) const MAX_TEXT_CHARS: usize = 4000;
/// Prompts that may wait for one terminal at the same time.
pub(crate) const MAX_QUEUED_PER_TERMINAL: usize = 5;
/// Accepted prompts per terminal inside [`ACCEPT_WINDOW`].
pub(crate) const MAX_ACCEPTED_PER_WINDOW: usize = 3;
pub(crate) const ACCEPT_WINDOW: Duration = Duration::from_secs(60);
/// A queued prompt that cannot be delivered within this time expires.
pub(crate) const QUEUE_TTL: Duration = Duration::from_secs(2 * 60 * 60);
/// After a delivery, the next prompt waits until the agent's state changes.
/// When no change arrives within this window the agent never started a turn,
/// so the next prompt cannot interrupt one.
pub(crate) const SETTLE_TIMEOUT: Duration = Duration::from_secs(15);
/// Finished dispatches kept for listing; the audit log keeps the full record.
const FINISHED_HISTORY_LIMIT: usize = 50;

/// Prefix of public dispatch IDs such as `d3`.
pub(crate) const PUBLIC_ID_PREFIX: char = 'd';

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DispatchStatus {
    Queued,
    Delivered,
    Cancelled,
    Expired,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DispatchEntry {
    pub(crate) id: u64,
    pub(crate) terminal_id: TerminalId,
    pub(crate) agent: Agent,
    /// The target as the sender wrote it, kept for the record.
    pub(crate) target: String,
    pub(crate) text: String,
    pub(crate) origin: Option<String>,
    pub(crate) status: DispatchStatus,
    pub(crate) reason: Option<String>,
    pub(crate) queued_at: Instant,
    pub(crate) created_unix_ms: u64,
    pub(crate) updated_unix_ms: u64,
}

impl DispatchEntry {
    pub(crate) fn public_id(&self) -> String {
        public_id(self.id)
    }

    pub(crate) fn expires_at(&self) -> Instant {
        self.queued_at
            .checked_add(QUEUE_TTL)
            .unwrap_or(self.queued_at)
    }
}

pub(crate) fn current_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

pub(crate) fn public_id(id: u64) -> String {
    format!("{PUBLIC_ID_PREFIX}{id}")
}

/// Accepts `d3` and the bare number `3`.
pub(crate) fn parse_public_id(value: &str) -> Option<u64> {
    let digits = value.strip_prefix(PUBLIC_ID_PREFIX).unwrap_or(value);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

pub(crate) struct NewDispatch {
    pub(crate) terminal_id: TerminalId,
    pub(crate) agent: Agent,
    pub(crate) target: String,
    pub(crate) text: String,
    pub(crate) origin: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdmitError {
    QueueFull,
    RateLimited { retry_after: Duration },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CancelError {
    NotFound,
    NotQueued(DispatchStatus),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DeliveryMark {
    dispatch_id: u64,
    delivered_at: Instant,
    state_change_seq: Option<u64>,
}

#[derive(Debug, Default)]
pub(crate) struct DispatchOutbox {
    next_id: u64,
    /// Waiting prompts in acceptance order; each terminal's prompts keep FIFO order.
    queued: VecDeque<DispatchEntry>,
    /// Recently finished prompts, oldest first.
    finished: VecDeque<DispatchEntry>,
    accepted: HashMap<TerminalId, VecDeque<Instant>>,
    deliveries: HashMap<TerminalId, DeliveryMark>,
}

impl DispatchOutbox {
    /// Checks whether one more prompt for `terminal_id` fits the queue and rate limits.
    pub(crate) fn admit(&self, terminal_id: &TerminalId, now: Instant) -> Result<(), AdmitError> {
        if self.queued_count(terminal_id) >= MAX_QUEUED_PER_TERMINAL {
            return Err(AdmitError::QueueFull);
        }
        let Some(accepted) = self.accepted.get(terminal_id) else {
            return Ok(());
        };
        let mut recent = accepted
            .iter()
            .filter(|at| now.saturating_duration_since(**at) < ACCEPT_WINDOW);
        let Some(oldest) = recent.next() else {
            return Ok(());
        };
        if recent.count() + 1 < MAX_ACCEPTED_PER_WINDOW {
            return Ok(());
        }
        Err(AdmitError::RateLimited {
            retry_after: ACCEPT_WINDOW.saturating_sub(now.saturating_duration_since(*oldest)),
        })
    }

    /// Queues an admitted prompt and counts it against the terminal's rate limit.
    pub(crate) fn enqueue(&mut self, dispatch: NewDispatch, now: Instant, unix_ms: u64) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.accepted
            .entry(dispatch.terminal_id.clone())
            .or_default()
            .push_back(now);
        self.queued.push_back(DispatchEntry {
            id,
            terminal_id: dispatch.terminal_id,
            agent: dispatch.agent,
            target: dispatch.target,
            text: dispatch.text,
            origin: dispatch.origin,
            status: DispatchStatus::Queued,
            reason: None,
            queued_at: now,
            created_unix_ms: unix_ms,
            updated_unix_ms: unix_ms,
        });
        id
    }

    pub(crate) fn get(&self, id: u64) -> Option<&DispatchEntry> {
        self.queued
            .iter()
            .chain(self.finished.iter())
            .find(|entry| entry.id == id)
    }

    /// The next prompt for `terminal_id`.
    pub(crate) fn head(&self, terminal_id: &TerminalId) -> Option<&DispatchEntry> {
        self.queued
            .iter()
            .find(|entry| &entry.terminal_id == terminal_id)
    }

    pub(crate) fn has_queued(&self) -> bool {
        !self.queued.is_empty()
    }

    pub(crate) fn queued_count(&self, terminal_id: &TerminalId) -> usize {
        self.queued
            .iter()
            .filter(|entry| &entry.terminal_id == terminal_id)
            .count()
    }

    /// One-based position of a waiting prompt within its terminal's queue.
    pub(crate) fn queue_position(&self, id: u64) -> Option<usize> {
        let entry = self.queued.iter().find(|entry| entry.id == id)?;
        Some(
            self.queued
                .iter()
                .take_while(|candidate| candidate.id != id)
                .filter(|candidate| candidate.terminal_id == entry.terminal_id)
                .count()
                + 1,
        )
    }

    /// Terminals with waiting prompts, in the order their oldest prompt arrived.
    pub(crate) fn queued_terminals(&self) -> Vec<TerminalId> {
        let mut terminals: Vec<TerminalId> = Vec::new();
        for entry in &self.queued {
            if !terminals.contains(&entry.terminal_id) {
                terminals.push(entry.terminal_id.clone());
            }
        }
        terminals
    }

    /// Whether a new prompt may follow the previous delivery to `terminal_id`.
    ///
    /// `state_change_seq` is the terminal's current agent state sequence. A
    /// different sequence means the agent changed state after the delivery.
    pub(crate) fn settled(
        &self,
        terminal_id: &TerminalId,
        state_change_seq: Option<u64>,
        now: Instant,
    ) -> bool {
        self.deliveries.get(terminal_id).is_none_or(|mark| {
            mark.state_change_seq != state_change_seq
                || now.saturating_duration_since(mark.delivered_at) >= SETTLE_TIMEOUT
        })
    }

    /// Moves a waiting prompt to the finished history as delivered.
    pub(crate) fn mark_delivered(
        &mut self,
        id: u64,
        state_change_seq: Option<u64>,
        now: Instant,
        unix_ms: u64,
    ) -> Option<DispatchEntry> {
        let entry = self.finish_queued(id, DispatchStatus::Delivered, None, unix_ms)?;
        self.deliveries.insert(
            entry.terminal_id.clone(),
            DeliveryMark {
                dispatch_id: id,
                delivered_at: now,
                state_change_seq,
            },
        );
        Some(entry)
    }

    /// Marks a delivered prompt as failed after its terminal write failed.
    pub(crate) fn fail_delivered(
        &mut self,
        id: u64,
        reason: String,
        unix_ms: u64,
    ) -> Option<DispatchEntry> {
        let entry = self
            .finished
            .iter_mut()
            .find(|entry| entry.id == id && entry.status == DispatchStatus::Delivered)?;
        entry.status = DispatchStatus::Failed;
        entry.reason = Some(reason);
        entry.updated_unix_ms = unix_ms;
        let entry = entry.clone();
        // Nothing reached the agent, so the next prompt need not wait for a turn.
        if self
            .deliveries
            .get(&entry.terminal_id)
            .is_some_and(|mark| mark.dispatch_id == id)
        {
            self.deliveries.remove(&entry.terminal_id);
        }
        Some(entry)
    }

    pub(crate) fn fail_queued(
        &mut self,
        id: u64,
        reason: impl Into<String>,
        unix_ms: u64,
    ) -> Option<DispatchEntry> {
        self.finish_queued(id, DispatchStatus::Failed, Some(reason.into()), unix_ms)
    }

    /// Fails every waiting prompt for `terminal_id`, for example after its agent exits.
    pub(crate) fn fail_terminal(
        &mut self,
        terminal_id: &TerminalId,
        reason: &str,
        unix_ms: u64,
    ) -> Vec<DispatchEntry> {
        let ids: Vec<u64> = self
            .queued
            .iter()
            .filter(|entry| &entry.terminal_id == terminal_id)
            .map(|entry| entry.id)
            .collect();
        ids.into_iter()
            .filter_map(|id| self.fail_queued(id, reason, unix_ms))
            .collect()
    }

    pub(crate) fn cancel(&mut self, id: u64, unix_ms: u64) -> Result<DispatchEntry, CancelError> {
        if let Some(entry) = self.finish_queued(id, DispatchStatus::Cancelled, None, unix_ms) {
            return Ok(entry);
        }
        match self.finished.iter().find(|entry| entry.id == id) {
            Some(entry) => Err(CancelError::NotQueued(entry.status)),
            None => Err(CancelError::NotFound),
        }
    }

    /// Expires waiting prompts older than [`QUEUE_TTL`].
    pub(crate) fn expire_due(&mut self, now: Instant, unix_ms: u64) -> Vec<DispatchEntry> {
        let due: Vec<u64> = self
            .queued
            .iter()
            .filter(|entry| now >= entry.expires_at())
            .map(|entry| entry.id)
            .collect();
        due.into_iter()
            .filter_map(|id| {
                self.finish_queued(
                    id,
                    DispatchStatus::Expired,
                    Some("not delivered within 2 hours".into()),
                    unix_ms,
                )
            })
            .collect()
    }

    /// Drops rate-limit and settle bookkeeping that can no longer affect a decision.
    pub(crate) fn prune(&mut self, now: Instant) {
        self.accepted.retain(|_, accepted| {
            while accepted
                .front()
                .is_some_and(|at| now.saturating_duration_since(*at) >= ACCEPT_WINDOW)
            {
                accepted.pop_front();
            }
            !accepted.is_empty()
        });
        self.deliveries
            .retain(|_, mark| now.saturating_duration_since(mark.delivered_at) < SETTLE_TIMEOUT);
    }

    /// The next time a waiting prompt expires or a settle window closes.
    pub(crate) fn next_deadline(&self, now: Instant) -> Option<Instant> {
        self.queued
            .iter()
            .map(|entry| {
                let expiry = entry.expires_at();
                self.deliveries
                    .get(&entry.terminal_id)
                    .and_then(|mark| mark.delivered_at.checked_add(SETTLE_TIMEOUT))
                    .filter(|settled_at| *settled_at > now)
                    .map_or(expiry, |settled_at| settled_at.min(expiry))
            })
            .min()
    }

    /// Waiting prompts followed by finished ones, in acceptance order.
    pub(crate) fn entries(&self, include_finished: bool) -> Vec<&DispatchEntry> {
        let mut entries: Vec<&DispatchEntry> = self.queued.iter().collect();
        if include_finished {
            entries.extend(self.finished.iter());
        }
        entries.sort_by_key(|entry| entry.id);
        entries
    }

    fn finish_queued(
        &mut self,
        id: u64,
        status: DispatchStatus,
        reason: Option<String>,
        unix_ms: u64,
    ) -> Option<DispatchEntry> {
        let index = self.queued.iter().position(|entry| entry.id == id)?;
        let mut entry = self.queued.remove(index)?;
        entry.status = status;
        entry.reason = reason;
        entry.updated_unix_ms = unix_ms;
        self.finished.push_back(entry.clone());
        while self.finished.len() > FINISHED_HISTORY_LIMIT {
            self.finished.pop_front();
        }
        Some(entry)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DispatchTextError {
    Empty,
    TooLong { chars: usize },
    ControlCharacter { position: usize, codepoint: u32 },
}

impl DispatchTextError {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Empty => "dispatch text must not be empty".into(),
            Self::TooLong { chars } => format!(
                "dispatch text has {chars} characters; the limit is {MAX_TEXT_CHARS}"
            ),
            Self::ControlCharacter {
                position,
                codepoint,
            } => format!(
                "dispatch text contains control character U+{codepoint:04X} at character {position}; \
                 only plain text, newlines, and tabs are delivered"
            ),
        }
    }
}

/// Returns the text Herdr delivers for `text`.
///
/// CRLF and lone CR become LF. Every other control character, including ESC
/// and Ctrl-C, is rejected rather than stripped, so the delivered prompt is
/// exactly the text the sender approved. Bidirectional override and isolate
/// characters are rejected too because they can reorder what an approver sees.
pub(crate) fn normalize_text(text: &str) -> Result<String, DispatchTextError> {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    for (position, ch) in normalized.chars().enumerate() {
        if matches!(ch, '\n' | '\t') {
            continue;
        }
        if ch.is_control() || is_bidi_control(ch) {
            return Err(DispatchTextError::ControlCharacter {
                position,
                codepoint: u32::from(ch),
            });
        }
    }
    if normalized.trim().is_empty() {
        return Err(DispatchTextError::Empty);
    }
    let chars = normalized.chars().count();
    if chars > MAX_TEXT_CHARS {
        return Err(DispatchTextError::TooLong { chars });
    }
    Ok(normalized)
}

fn is_bidi_control(ch: char) -> bool {
    matches!(ch, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// Whether delivering `text` relies on bracketed paste to stay one prompt.
pub(crate) fn needs_bracketed_paste(text: &str) -> bool {
    text.contains(['\n', '\t'])
}

const AUDIT_LOG_FILE: &str = "dispatch-audit.jsonl";

/// Append-only JSON Lines record of every dispatch decision in this session.
pub(crate) fn audit_log_path() -> PathBuf {
    crate::session::data_dir().join(AUDIT_LOG_FILE)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AuditEvent {
    Queued,
    Delivered,
    Rejected,
    Cancelled,
    Expired,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct AuditRecord {
    pub(crate) unix_ms: u64,
    pub(crate) event: AuditEvent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) dispatch_id: Option<String>,
    pub(crate) target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pane_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) terminal_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) origin: Option<String>,
    pub(crate) text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
}

impl AuditRecord {
    pub(crate) fn for_entry(
        event: AuditEvent,
        entry: &DispatchEntry,
        pane_id: Option<String>,
        unix_ms: u64,
    ) -> Self {
        Self {
            unix_ms,
            event,
            dispatch_id: Some(entry.public_id()),
            target: entry.target.clone(),
            pane_id,
            terminal_id: Some(entry.terminal_id.to_string()),
            agent: Some(crate::detect::agent_label(entry.agent).to_string()),
            origin: entry.origin.clone(),
            text: entry.text.clone(),
            code: None,
            reason: entry.reason.clone(),
        }
    }

    /// A send that never entered the outbox. Oversized text is cut to the limit.
    pub(crate) fn rejected(
        target: &str,
        text: &str,
        origin: Option<&str>,
        code: &str,
        reason: &str,
        unix_ms: u64,
    ) -> Self {
        Self {
            unix_ms,
            event: AuditEvent::Rejected,
            dispatch_id: None,
            target: target.to_string(),
            pane_id: None,
            terminal_id: None,
            agent: None,
            origin: origin.map(str::to_string),
            text: text.chars().take(MAX_TEXT_CHARS).collect(),
            code: Some(code.to_string()),
            reason: Some(reason.to_string()),
        }
    }
}

pub(crate) fn append_audit_record(path: &Path, record: &AuditRecord) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut line = serde_json::to_string(record).map_err(std::io::Error::other)?;
    line.push('\n');
    // One write per record keeps each line intact in the append-only file.
    crate::platform::open_private_append_file(path)?.write_all(line.as_bytes())
}

/// The last `limit` lines of the audit log, oldest first.
pub(crate) fn read_audit_tail(path: &Path, limit: usize) -> std::io::Result<Vec<String>> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut lines = VecDeque::with_capacity(limit.min(1024));
    for line in std::io::BufReader::new(file).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if lines.len() == limit {
            lines.pop_front();
        }
        if limit > 0 {
            lines.push_back(line);
        }
    }
    Ok(lines.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dispatch(terminal_id: &TerminalId, text: &str) -> NewDispatch {
        NewDispatch {
            terminal_id: terminal_id.clone(),
            agent: Agent::Claude,
            target: "reviewer".into(),
            text: text.into(),
            origin: Some("w1:p1".into()),
        }
    }

    fn admit_and_enqueue(
        outbox: &mut DispatchOutbox,
        terminal_id: &TerminalId,
        now: Instant,
    ) -> Result<u64, AdmitError> {
        outbox.admit(terminal_id, now)?;
        Ok(outbox.enqueue(dispatch(terminal_id, "prompt"), now, 1))
    }

    #[test]
    fn plain_text_is_delivered_verbatim_and_line_endings_are_normalized() {
        assert_eq!(
            normalize_text("fix the login button").unwrap(),
            "fix the login button"
        );
        assert_eq!(
            normalize_text("登录页按钮也纳入暗色主题").unwrap(),
            "登录页按钮也纳入暗色主题"
        );
        assert_eq!(normalize_text("a\r\nb\rc\td").unwrap(), "a\nb\nc\td");
    }

    #[test]
    fn control_and_reordering_characters_are_rejected_not_stripped() {
        for (text, position, codepoint) in [
            ("stop\u{1b}[201~now", 4, 0x1b),
            ("\u{3}", 0, 0x03),
            ("a\u{0}b", 1, 0x00),
            ("del\u{7f}", 3, 0x7f),
            ("csi\u{9b}2J", 3, 0x9b),
            ("ok \u{202e}txt.exe", 3, 0x202e),
            ("ok \u{2066}x", 3, 0x2066),
        ] {
            assert_eq!(
                normalize_text(text),
                Err(DispatchTextError::ControlCharacter {
                    position,
                    codepoint
                }),
                "{text:?}"
            );
        }
        assert!(DispatchTextError::ControlCharacter {
            position: 4,
            codepoint: 0x1b
        }
        .message()
        .contains("U+001B"));
    }

    #[test]
    fn empty_and_oversized_text_is_rejected_by_character_count() {
        assert_eq!(normalize_text(""), Err(DispatchTextError::Empty));
        assert_eq!(normalize_text(" \n\t "), Err(DispatchTextError::Empty));
        assert!(normalize_text(&"字".repeat(MAX_TEXT_CHARS)).is_ok());
        assert_eq!(
            normalize_text(&"字".repeat(MAX_TEXT_CHARS + 1)),
            Err(DispatchTextError::TooLong {
                chars: MAX_TEXT_CHARS + 1
            })
        );
    }

    #[test]
    fn multiline_and_tabbed_text_needs_bracketed_paste() {
        assert!(!needs_bracketed_paste("one line"));
        assert!(needs_bracketed_paste("one\ntwo"));
        assert!(needs_bracketed_paste("a\tb"));
    }

    #[test]
    fn public_ids_round_trip_and_reject_other_shapes() {
        assert_eq!(public_id(12), "d12");
        assert_eq!(parse_public_id("d12"), Some(12));
        assert_eq!(parse_public_id("12"), Some(12));
        for value in ["", "d", "dx", "d-1", "w1:p1", "d1 "] {
            assert_eq!(parse_public_id(value), None, "{value:?}");
        }
    }

    #[test]
    fn rate_limit_counts_accepted_prompts_per_terminal_in_a_sliding_window() {
        let mut outbox = DispatchOutbox::default();
        let first = TerminalId::alloc();
        let other = TerminalId::alloc();
        let start = Instant::now();
        for offset in 0..3 {
            admit_and_enqueue(&mut outbox, &first, start + Duration::from_secs(offset)).unwrap();
            // Delivery frees queue space without refunding the rate limit.
            let id = outbox.head(&first).unwrap().id;
            outbox.mark_delivered(id, Some(offset), start, 2).unwrap();
        }

        assert_eq!(
            outbox.admit(&first, start + Duration::from_secs(10)),
            Err(AdmitError::RateLimited {
                retry_after: Duration::from_secs(50)
            })
        );
        assert_eq!(
            outbox.admit(&other, start + Duration::from_secs(10)),
            Ok(())
        );
        assert_eq!(outbox.admit(&first, start + ACCEPT_WINDOW), Ok(()));
    }

    #[test]
    fn queue_holds_at_most_five_prompts_per_terminal() {
        let mut outbox = DispatchOutbox::default();
        let first = TerminalId::alloc();
        let start = Instant::now();
        for index in 0..MAX_QUEUED_PER_TERMINAL {
            // Spread arrivals so only the queue limit applies.
            let now = start + ACCEPT_WINDOW * index as u32;
            admit_and_enqueue(&mut outbox, &first, now).unwrap();
        }
        let later = start + ACCEPT_WINDOW * 10;
        assert_eq!(outbox.admit(&first, later), Err(AdmitError::QueueFull));
        assert_eq!(outbox.admit(&TerminalId::alloc(), later), Ok(()));
    }

    #[test]
    fn each_terminal_keeps_fifo_order_and_positions() {
        let mut outbox = DispatchOutbox::default();
        let first = TerminalId::alloc();
        let other = TerminalId::alloc();
        let now = Instant::now();
        let a1 = outbox.enqueue(dispatch(&first, "a1"), now, 1);
        let b1 = outbox.enqueue(dispatch(&other, "b1"), now, 1);
        let a2 = outbox.enqueue(dispatch(&first, "a2"), now, 1);

        assert_eq!(outbox.head(&first).map(|entry| entry.id), Some(a1));
        assert_eq!(outbox.head(&other).map(|entry| entry.id), Some(b1));
        assert_eq!(outbox.queue_position(a2), Some(2));
        assert_eq!(outbox.queue_position(b1), Some(1));
        assert_eq!(
            outbox.queued_terminals(),
            vec![first.clone(), other.clone()]
        );

        outbox.mark_delivered(a1, Some(4), now, 2).unwrap();
        assert_eq!(outbox.head(&first).map(|entry| entry.id), Some(a2));
        assert_eq!(outbox.queue_position(a2), Some(1));
        assert_eq!(outbox.queue_position(a1), None);
    }

    #[test]
    fn next_prompt_waits_for_a_state_change_or_the_settle_timeout() {
        let mut outbox = DispatchOutbox::default();
        let first = TerminalId::alloc();
        let now = Instant::now();
        assert!(outbox.settled(&first, Some(7), now));

        let id = outbox.enqueue(dispatch(&first, "first"), now, 1);
        outbox.mark_delivered(id, Some(7), now, 2).unwrap();

        assert!(!outbox.settled(&first, Some(7), now + Duration::from_secs(1)));
        assert!(outbox.settled(&first, Some(8), now + Duration::from_secs(1)));
        assert!(outbox.settled(&first, Some(7), now + SETTLE_TIMEOUT));
        assert!(outbox.settled(&TerminalId::alloc(), Some(7), now));
    }

    #[test]
    fn failed_write_releases_the_settle_wait_and_records_the_reason() {
        let mut outbox = DispatchOutbox::default();
        let first = TerminalId::alloc();
        let now = Instant::now();
        let id = outbox.enqueue(dispatch(&first, "first"), now, 1);
        outbox.mark_delivered(id, Some(7), now, 2).unwrap();

        let failed = outbox.fail_delivered(id, "pty closed".into(), 3).unwrap();

        assert_eq!(failed.status, DispatchStatus::Failed);
        assert_eq!(failed.reason.as_deref(), Some("pty closed"));
        assert_eq!(failed.updated_unix_ms, 3);
        assert!(outbox.settled(&first, Some(7), now));
        assert!(outbox.fail_delivered(id, "again".into(), 4).is_none());
    }

    #[test]
    fn only_waiting_prompts_can_be_cancelled() {
        let mut outbox = DispatchOutbox::default();
        let first = TerminalId::alloc();
        let now = Instant::now();
        let waiting = outbox.enqueue(dispatch(&first, "waiting"), now, 1);
        let delivered = outbox.enqueue(dispatch(&first, "delivered"), now, 1);
        outbox.mark_delivered(delivered, None, now, 2).unwrap();

        let cancelled = outbox.cancel(waiting, 3).unwrap();
        assert_eq!(cancelled.status, DispatchStatus::Cancelled);
        assert_eq!(
            outbox.cancel(waiting, 4),
            Err(CancelError::NotQueued(DispatchStatus::Cancelled))
        );
        assert_eq!(
            outbox.cancel(delivered, 4),
            Err(CancelError::NotQueued(DispatchStatus::Delivered))
        );
        assert_eq!(outbox.cancel(99, 4), Err(CancelError::NotFound));
        assert!(!outbox.has_queued());
    }

    #[test]
    fn waiting_prompts_expire_after_the_queue_ttl() {
        let mut outbox = DispatchOutbox::default();
        let first = TerminalId::alloc();
        let now = Instant::now();
        let id = outbox.enqueue(dispatch(&first, "late"), now, 1);

        assert!(outbox
            .expire_due(now + QUEUE_TTL - Duration::from_secs(1), 2)
            .is_empty());
        let expired = outbox.expire_due(now + QUEUE_TTL, 3);

        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].id, id);
        assert_eq!(expired[0].status, DispatchStatus::Expired);
        assert_eq!(
            outbox.get(id).map(|entry| entry.status),
            Some(DispatchStatus::Expired)
        );
    }

    #[test]
    fn agent_exit_fails_only_that_terminals_waiting_prompts() {
        let mut outbox = DispatchOutbox::default();
        let first = TerminalId::alloc();
        let other = TerminalId::alloc();
        let now = Instant::now();
        outbox.enqueue(dispatch(&first, "a1"), now, 1);
        outbox.enqueue(dispatch(&first, "a2"), now, 1);
        let kept = outbox.enqueue(dispatch(&other, "b1"), now, 1);

        let failed = outbox.fail_terminal(&first, "agent exited", 2);

        assert_eq!(failed.len(), 2);
        assert!(failed
            .iter()
            .all(|entry| entry.reason.as_deref() == Some("agent exited")));
        assert_eq!(
            outbox
                .entries(false)
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            vec![kept]
        );
    }

    #[test]
    fn next_deadline_covers_expiry_and_open_settle_windows_only() {
        let mut outbox = DispatchOutbox::default();
        let first = TerminalId::alloc();
        let now = Instant::now();
        assert_eq!(outbox.next_deadline(now), None);

        let delivered = outbox.enqueue(dispatch(&first, "first"), now, 1);
        outbox.mark_delivered(delivered, Some(1), now, 2).unwrap();
        let waiting = outbox.enqueue(dispatch(&first, "second"), now, 1);
        let waiting_expiry = outbox.get(waiting).unwrap().expires_at();

        assert_eq!(outbox.next_deadline(now), Some(now + SETTLE_TIMEOUT));
        // A settle window that already closed must not schedule an immediate wake-up.
        assert_eq!(
            outbox.next_deadline(now + SETTLE_TIMEOUT + Duration::from_secs(1)),
            Some(waiting_expiry)
        );
    }

    #[test]
    fn finished_history_is_bounded_and_listing_is_chronological() {
        let mut outbox = DispatchOutbox::default();
        let first = TerminalId::alloc();
        let now = Instant::now();
        for index in 0..(FINISHED_HISTORY_LIMIT + 5) {
            let id = outbox.enqueue(dispatch(&first, "prompt"), now, index as u64);
            outbox.cancel(id, index as u64).unwrap();
        }
        let waiting = outbox.enqueue(dispatch(&first, "waiting"), now, 0);

        let all = outbox.entries(true);
        assert_eq!(all.len(), FINISHED_HISTORY_LIMIT + 1);
        assert!(all.windows(2).all(|pair| pair[0].id < pair[1].id));
        assert_eq!(all.last().map(|entry| entry.id), Some(waiting));
        assert_eq!(outbox.entries(false).len(), 1);
    }

    fn audit_test_path(name: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!(
                "herdr-dispatch-audit-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ))
            .join(AUDIT_LOG_FILE)
    }

    #[test]
    fn audit_log_appends_one_json_line_per_record_and_reads_the_tail() {
        let path = audit_test_path("tail");
        let first = TerminalId::alloc();
        let mut outbox = DispatchOutbox::default();
        let id = outbox.enqueue(dispatch(&first, "line one\nline two"), Instant::now(), 10);
        let entry = outbox.get(id).unwrap().clone();

        append_audit_record(
            &path,
            &AuditRecord::for_entry(AuditEvent::Queued, &entry, Some("w1:p2".into()), 11),
        )
        .unwrap();
        append_audit_record(
            &path,
            &AuditRecord::rejected(
                "w1:p3",
                "\u{1b}[2J",
                Some("w1:p1"),
                "invalid_dispatch_text",
                "control",
                12,
            ),
        )
        .unwrap();

        let lines = read_audit_tail(&path, 10).unwrap();
        assert_eq!(lines.len(), 2);
        let queued: AuditRecord = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(queued.event, AuditEvent::Queued);
        assert_eq!(queued.dispatch_id.as_deref(), Some("d1"));
        assert_eq!(queued.text, "line one\nline two");
        assert_eq!(queued.agent.as_deref(), Some("claude"));
        // Control characters stay escaped inside the JSON line.
        assert!(lines[1].contains("\\u001b[2J"));
        assert_eq!(read_audit_tail(&path, 1).unwrap(), vec![lines[1].clone()]);
        assert!(read_audit_tail(&path, 0).unwrap().is_empty());
        assert!(read_audit_tail(&path.with_file_name("missing.jsonl"), 5)
            .unwrap()
            .is_empty());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn rejected_audit_records_cap_oversized_text() {
        let record = AuditRecord::rejected(
            "reviewer",
            &"x".repeat(MAX_TEXT_CHARS * 2),
            None,
            "invalid_dispatch_text",
            "too long",
            1,
        );
        assert_eq!(record.text.chars().count(), MAX_TEXT_CHARS);
    }

    #[test]
    fn prune_drops_bookkeeping_that_no_longer_limits_anything() {
        let mut outbox = DispatchOutbox::default();
        let first = TerminalId::alloc();
        let now = Instant::now();
        let id = outbox.enqueue(dispatch(&first, "first"), now, 1);
        outbox.mark_delivered(id, Some(1), now, 2).unwrap();

        outbox.prune(now + ACCEPT_WINDOW);

        assert!(outbox.accepted.is_empty());
        assert!(outbox.deliveries.is_empty());
    }
}
