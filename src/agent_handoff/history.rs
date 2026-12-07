//! Pure bookkeeping for live and recently ended agent sessions.
//!
//! The tracker is fed observations of each terminal's resumable agent session
//! identity. When an identity leaves the live set it becomes a history entry
//! that can be rehydrated later. Observations are cheap and idempotent, so
//! callers may report the same state many times.
//!
//! A record is *confirmed* once the agent itself reported the identity (an
//! integration hook). Restored or rehydrated sessions start unconfirmed: if the
//! resumed agent then reports a different identity, that is the same
//! conversation continuing, so the old identity is dropped instead of being
//! recorded as ended.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;

use sha2::{Digest, Sha256};

use crate::api::schema::{AgentHistoryEndReason, AgentHistoryEntry, AgentSessionInfo};
use crate::terminal::TerminalId;

pub(crate) const HISTORY_CAPACITY: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LiveObservation {
    pub session: AgentSessionInfo,
    pub cwd: PathBuf,
    pub workspace_label: Option<String>,
    pub tab_label: Option<String>,
    pub agent_name: Option<String>,
    pub title: Option<String>,
}

#[derive(Debug, Clone)]
struct LiveRecord {
    observation: LiveObservation,
    started_at_ms: u64,
    confirmed: bool,
}

#[derive(Debug, Default)]
pub(crate) struct AgentSessionHistory {
    live: HashMap<TerminalId, LiveRecord>,
    /// Newest first.
    entries: VecDeque<AgentHistoryEntry>,
    dirty: bool,
    /// Set once the server is stopping; later observations are ignored.
    stopped: bool,
    /// Terminals being released to another machine, with its display name.
    handoffs: HashMap<TerminalId, String>,
    /// Sessions running here that another machine picked up meanwhile.
    pub(crate) conflicts: super::conflict::HandoffConflicts,
    /// Steals waiting on an agent's `Before handoff` steps.
    pub(crate) sync_waits: super::agent_sync::SyncWaits,
}

pub(crate) fn history_entry_id(session: &AgentSessionInfo) -> String {
    let mut hasher = Sha256::new();
    for part in [
        session.source.as_str(),
        session.agent.as_str(),
        match session.kind {
            crate::agent_resume::AgentSessionRefKind::Id => "id",
            crate::agent_resume::AgentSessionRefKind::Path => "path",
        },
        session.value.as_str(),
    ] {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    let digest = hasher.finalize();
    let short: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("{}-{short}", session.agent)
}

impl AgentSessionHistory {
    pub(crate) fn with_entries(entries: Vec<AgentHistoryEntry>) -> Self {
        let mut history = Self::default();
        for entry in entries.into_iter().take(HISTORY_CAPACITY) {
            if !history.entries.iter().any(|e| e.id == entry.id) {
                history.entries.push_back(entry);
            }
        }
        history
    }

    /// Report the current resumable identity of one terminal.
    ///
    /// `reported` is true when this observation directly follows the agent's
    /// own identity report, which confirms the record.
    pub(crate) fn observe(
        &mut self,
        terminal_id: &TerminalId,
        observation: Option<LiveObservation>,
        reported: bool,
        now_ms: u64,
    ) {
        if self.stopped {
            return;
        }
        // A frozen agent that suspended itself looks exited until the
        // conflict is resolved; keep its session live meanwhile.
        if observation.is_none() && self.conflicts.is_pending_terminal(terminal_id) {
            return;
        }
        match (self.live.get_mut(terminal_id), observation) {
            (None, None) => {}
            (None, Some(observation)) => {
                self.start_live(terminal_id.clone(), observation, reported, now_ms);
            }
            (Some(record), Some(observation))
                if record.observation.session == observation.session =>
            {
                record.observation = observation;
                record.confirmed |= reported;
            }
            (Some(_), Some(observation)) => {
                if let Some(old) = self.live.remove(terminal_id) {
                    if old.confirmed {
                        self.push_ended(old, AgentHistoryEndReason::Replaced, None, now_ms);
                    }
                }
                self.start_live(terminal_id.clone(), observation, reported, now_ms);
            }
            (Some(_), None) => {
                if let Some(old) = self.live.remove(terminal_id) {
                    // An unconfirmed record that exits is a resume that never
                    // took hold; returning it to history keeps it recoverable.
                    let (reason, moved_to) =
                        self.end_reason(terminal_id, AgentHistoryEndReason::Exited);
                    self.push_ended(old, reason, moved_to, now_ms);
                }
            }
        }
    }

    pub(crate) fn terminal_removed(&mut self, terminal_id: &TerminalId, now_ms: u64) {
        if self.stopped {
            return;
        }
        if let Some(old) = self.live.remove(terminal_id) {
            let (reason, moved_to) =
                self.end_reason(terminal_id, AgentHistoryEndReason::PaneClosed);
            self.push_ended(old, reason, moved_to, now_ms);
        }
        self.handoffs.remove(terminal_id);
        self.sync_waits.end(terminal_id);
    }

    /// The next end of this terminal's session is a handoff to `to`.
    pub(crate) fn mark_handed_off(&mut self, terminal_id: &TerminalId, to: String) {
        self.handoffs.insert(terminal_id.clone(), to);
    }

    fn end_reason(
        &mut self,
        terminal_id: &TerminalId,
        default: AgentHistoryEndReason,
    ) -> (AgentHistoryEndReason, Option<String>) {
        match self.handoffs.remove(terminal_id) {
            Some(to) => (AgentHistoryEndReason::HandedOff, Some(to)),
            None => (default, None),
        }
    }

    /// Record live sessions whose terminal no longer exists as closed. Covers
    /// removal paths that bypassed `terminal_removed`.
    pub(crate) fn close_missing_terminals(
        &mut self,
        exists: impl Fn(&TerminalId) -> bool,
        now_ms: u64,
    ) {
        let missing: Vec<TerminalId> = self
            .live
            .keys()
            .filter(|terminal_id| !exists(terminal_id))
            .cloned()
            .collect();
        for terminal_id in missing {
            self.terminal_removed(&terminal_id, now_ms);
        }
    }

    /// Record every live session as ended because the server is stopping.
    pub(crate) fn server_stopping(&mut self, now_ms: u64) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        let live: Vec<_> = self.live.drain().map(|(_, record)| record).collect();
        // Recorded while live is empty, so `push_ended` cannot skip them.
        for record in live {
            self.push_ended(record, AgentHistoryEndReason::ServerStopped, None, now_ms);
        }
    }

    /// Mark a terminal as resuming `observation` before the agent confirms it.
    pub(crate) fn seed(
        &mut self,
        terminal_id: TerminalId,
        observation: LiveObservation,
        now_ms: u64,
    ) {
        self.live.remove(&terminal_id);
        self.start_live(terminal_id, observation, false, now_ms);
    }

    pub(crate) fn entries(&self) -> impl Iterator<Item = &AgentHistoryEntry> {
        self.entries.iter()
    }

    pub(crate) fn find(&self, id: &str) -> Option<&AgentHistoryEntry> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    pub(crate) fn forget(&mut self, id: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.id != id);
        let removed = self.entries.len() != before;
        self.dirty |= removed;
        removed
    }

    pub(crate) fn is_live(&self, session: &AgentSessionInfo) -> bool {
        self.live
            .values()
            .any(|record| &record.observation.session == session)
    }

    /// Returns a snapshot of entries to persist when anything changed.
    pub(crate) fn take_dirty(&mut self) -> Option<Vec<AgentHistoryEntry>> {
        if !self.dirty {
            return None;
        }
        self.dirty = false;
        Some(self.entries.iter().cloned().collect())
    }

    fn start_live(
        &mut self,
        terminal_id: TerminalId,
        observation: LiveObservation,
        confirmed: bool,
        now_ms: u64,
    ) {
        let id = history_entry_id(&observation.session);
        self.remove_entry(&id);
        self.live.insert(
            terminal_id,
            LiveRecord {
                observation,
                started_at_ms: now_ms,
                confirmed,
            },
        );
    }

    fn remove_entry(&mut self, id: &str) {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.id != id);
        self.dirty |= self.entries.len() != before;
    }

    fn push_ended(
        &mut self,
        record: LiveRecord,
        reason: AgentHistoryEndReason,
        moved_to: Option<String>,
        now_ms: u64,
    ) {
        // The same session may already be live in another pane; it has not ended.
        if self.is_live(&record.observation.session) {
            return;
        }
        let LiveObservation {
            session,
            cwd,
            workspace_label,
            tab_label,
            agent_name,
            title,
        } = record.observation;
        let id = history_entry_id(&session);
        self.remove_entry(&id);
        self.entries.push_front(AgentHistoryEntry {
            id,
            session,
            cwd: cwd.to_string_lossy().into_owned(),
            workspace_label,
            tab_label,
            agent_name,
            title,
            started_at_ms: record.started_at_ms,
            ended_at_ms: now_ms,
            reason,
            moved_to,
        });
        self.entries.truncate(HISTORY_CAPACITY);
        self.dirty = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_resume::AgentSessionRefKind;

    fn session(value: &str) -> AgentSessionInfo {
        AgentSessionInfo {
            source: "herdr:claude".into(),
            agent: "claude".into(),
            kind: AgentSessionRefKind::Id,
            value: value.into(),
        }
    }

    fn observation(value: &str) -> LiveObservation {
        LiveObservation {
            session: session(value),
            cwd: PathBuf::from("/work/repo"),
            workspace_label: Some("repo".into()),
            tab_label: None,
            agent_name: None,
            title: Some("fix tests".into()),
        }
    }

    fn terminal(id: &str) -> TerminalId {
        thread_local! {
            static IDS: std::cell::RefCell<HashMap<String, TerminalId>> = Default::default();
        }
        IDS.with(|ids| {
            ids.borrow_mut()
                .entry(id.to_string())
                .or_insert_with(TerminalId::alloc)
                .clone()
        })
    }

    fn ids(history: &AgentSessionHistory) -> Vec<String> {
        history.entries().map(|e| e.session.value.clone()).collect()
    }

    #[test]
    fn frozen_conflict_keeps_session_live_until_resolved_as_handed_off() {
        let mut history = AgentSessionHistory::default();
        let t = terminal("frozen");
        history.observe(&t, Some(observation("a")), true, 10);
        history
            .conflicts
            .add(super::super::conflict::PendingConflict {
                key: "claude-a".into(),
                terminal_id: t.clone(),
                claim_commit: "c1".into(),
                claim: super::super::mirror::Claim {
                    machine: "laptop".into(),
                    from_machine: Some("desktop".into()),
                    from_generation: 1,
                    taken_at_ms: 5,
                },
                frozen_pgid: Some(42),
                session: Some(session("a")),
            });

        // The agent suspended itself: its shell owns the pane again.
        history.observe(&t, None, false, 20);
        assert!(ids(&history).is_empty(), "still live while unresolved");

        history.conflicts.take("claude-a", false);
        history.mark_handed_off(&t, "laptop".into());
        history.terminal_removed(&t, 30);
        let entry = history.entries().next().expect("entry");
        assert_eq!(entry.reason, AgentHistoryEndReason::HandedOff);
        assert_eq!(entry.moved_to.as_deref(), Some("laptop"));
    }

    #[test]
    fn exit_records_entry_and_relaunch_removes_it() {
        let mut history = AgentSessionHistory::default();
        let t = terminal("t1");
        history.observe(&t, Some(observation("a")), true, 10);
        assert!(history.take_dirty().is_none());

        history.observe(&t, None, false, 20);
        let entry = history.entries().next().expect("entry");
        assert_eq!(entry.reason, AgentHistoryEndReason::Exited);
        assert_eq!((entry.started_at_ms, entry.ended_at_ms), (10, 20));
        assert_eq!(entry.title.as_deref(), Some("fix tests"));
        assert!(history.take_dirty().is_some());

        history.observe(&t, Some(observation("a")), true, 30);
        assert!(ids(&history).is_empty());
    }

    #[test]
    fn repeated_observations_are_idempotent() {
        let mut history = AgentSessionHistory::default();
        let t = terminal("t1");
        for now in 0..5 {
            history.observe(&t, Some(observation("a")), now == 0, now);
        }
        history.observe(&t, None, false, 9);
        history.observe(&t, None, false, 10);
        assert_eq!(ids(&history), vec!["a"]);
        assert_eq!(history.entries().next().map(|e| e.started_at_ms), Some(0));
    }

    #[test]
    fn confirmed_replacement_records_previous_session() {
        let mut history = AgentSessionHistory::default();
        let t = terminal("t1");
        history.observe(&t, Some(observation("a")), true, 1);
        history.observe(&t, Some(observation("b")), true, 2);
        assert_eq!(ids(&history), vec!["a"]);
        assert_eq!(
            history.entries().next().map(|e| e.reason),
            Some(AgentHistoryEndReason::Replaced)
        );
    }

    #[test]
    fn unconfirmed_replacement_is_a_resume_continuation() {
        let mut history = AgentSessionHistory::default();
        let t = terminal("t1");
        // Restored from session.json, observed by a sweep.
        history.observe(&t, Some(observation("a")), false, 1);
        // The resumed agent reports a fresh id for the same conversation.
        history.observe(&t, Some(observation("b")), true, 2);
        assert!(ids(&history).is_empty());
    }

    #[test]
    fn report_of_same_identity_confirms_record() {
        let mut history = AgentSessionHistory::default();
        let t = terminal("t1");
        history.observe(&t, Some(observation("a")), false, 1);
        history.observe(&t, Some(observation("a")), true, 2);
        history.observe(&t, Some(observation("b")), true, 3);
        assert_eq!(ids(&history), vec!["a"]);
    }

    #[test]
    fn seeded_resume_that_exits_returns_to_history() {
        let mut history = AgentSessionHistory::with_entries(Vec::new());
        let t = terminal("t1");
        history.observe(&t, Some(observation("a")), true, 1);
        history.terminal_removed(&t, 2);
        assert_eq!(ids(&history), vec!["a"]);

        let t2 = terminal("t2");
        history.seed(t2.clone(), observation("a"), 3);
        assert!(ids(&history).is_empty(), "rehydrating removes the entry");
        history.observe(&t2, None, false, 4);
        assert_eq!(ids(&history), vec!["a"], "failed resume is recoverable");
    }

    #[test]
    fn pane_close_and_server_stop_reasons() {
        let mut history = AgentSessionHistory::default();
        history.observe(&terminal("t1"), Some(observation("a")), true, 1);
        history.observe(&terminal("t2"), Some(observation("b")), true, 1);
        history.terminal_removed(&terminal("t1"), 2);
        history.server_stopping(3);
        let reasons: Vec<_> = history
            .entries()
            .map(|e| (e.session.value.clone(), e.reason))
            .collect();
        assert_eq!(
            reasons,
            vec![
                ("b".into(), AgentHistoryEndReason::ServerStopped),
                ("a".into(), AgentHistoryEndReason::PaneClosed),
            ]
        );
    }

    #[test]
    fn sweep_closes_terminals_that_disappeared() {
        let mut history = AgentSessionHistory::default();
        let kept = terminal("t1");
        history.observe(&kept, Some(observation("a")), true, 1);
        history.observe(&terminal("t2"), Some(observation("b")), true, 1);
        history.close_missing_terminals(|id| id == &kept, 2);
        assert_eq!(ids(&history), vec!["b"]);
    }

    #[test]
    fn observations_after_server_stop_are_ignored() {
        let mut history = AgentSessionHistory::default();
        let t = terminal("t1");
        history.observe(&t, Some(observation("a")), true, 1);
        history.server_stopping(2);
        // A final session save sweeps terminals that still exist.
        history.observe(&t, Some(observation("a")), false, 3);
        history.terminal_removed(&t, 4);
        history.server_stopping(5);
        let reasons: Vec<_> = history.entries().map(|e| e.reason).collect();
        assert_eq!(reasons, vec![AgentHistoryEndReason::ServerStopped]);
    }

    #[test]
    fn handed_off_sessions_record_destination_on_exit_or_close() {
        let mut history = AgentSessionHistory::default();
        let a = terminal("t1");
        let b = terminal("t2");
        history.observe(&a, Some(observation("a")), true, 1);
        history.observe(&b, Some(observation("b")), true, 1);
        history.mark_handed_off(&a, "laptop".into());
        history.mark_handed_off(&b, "homelab".into());
        history.observe(&a, None, false, 2); // agent killed first
        history.terminal_removed(&a, 3);
        history.terminal_removed(&b, 3); // pane closed first
        let got: Vec<_> = history
            .entries()
            .map(|e| (e.session.value.clone(), e.reason, e.moved_to.clone()))
            .collect();
        assert_eq!(
            got,
            vec![
                (
                    "b".into(),
                    AgentHistoryEndReason::HandedOff,
                    Some("homelab".into())
                ),
                (
                    "a".into(),
                    AgentHistoryEndReason::HandedOff,
                    Some("laptop".into())
                ),
            ]
        );
    }

    #[test]
    fn session_live_in_another_pane_is_not_ended() {
        let mut history = AgentSessionHistory::default();
        history.observe(&terminal("t1"), Some(observation("a")), true, 1);
        history.observe(&terminal("t2"), Some(observation("a")), true, 1);
        history.terminal_removed(&terminal("t1"), 2);
        assert!(ids(&history).is_empty());
    }

    #[test]
    fn history_is_capped_newest_first() {
        let mut history = AgentSessionHistory::default();
        let t = terminal("t1");
        for i in 0..(HISTORY_CAPACITY + 5) {
            history.observe(&t, Some(observation(&format!("s{i}"))), true, i as u64);
        }
        history.observe(&t, None, false, 999);
        assert_eq!(history.entries().count(), HISTORY_CAPACITY);
        assert_eq!(
            history.entries().next().map(|e| e.session.value.as_str()),
            Some(format!("s{}", HISTORY_CAPACITY + 4).as_str())
        );
    }

    #[test]
    fn forget_removes_entry_and_marks_dirty() {
        let mut history = AgentSessionHistory::default();
        let t = terminal("t1");
        history.observe(&t, Some(observation("a")), true, 1);
        history.observe(&t, None, false, 2);
        let _ = history.take_dirty();
        let id = history.entries().next().unwrap().id.clone();
        assert!(history.find(&id).is_some());
        assert!(history.forget(&id));
        assert!(!history.forget(&id));
        assert!(history.take_dirty().is_some());
    }

    #[test]
    fn entry_ids_are_stable_and_distinct() {
        assert_eq!(
            history_entry_id(&session("a")),
            history_entry_id(&session("a"))
        );
        assert_ne!(
            history_entry_id(&session("a")),
            history_entry_id(&session("b"))
        );
        assert!(history_entry_id(&session("a")).starts_with("claude-"));
    }
}
