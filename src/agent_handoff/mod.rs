//! Agent session handoff: history of ended sessions and rehydration.
//!
//! Fork feature. Kept in its own module so upstream files only carry small
//! hook calls into it.

pub(crate) mod agent_sync;
pub(crate) mod checkpoint;
pub(crate) mod conflict;
pub(crate) mod git;
pub(crate) mod history;
pub(crate) mod mirror;
pub(crate) mod steal;
pub(crate) mod transcript;

/// This machine's name in checkpoints and claims: `HERDR_HANDOFF_MACHINE`,
/// then handoff.toml `machine`, then the hostname.
pub(crate) fn machine_name() -> Option<String> {
    std::env::var("HERDR_HANDOFF_MACHINE")
        .ok()
        .or_else(|| mirror::HandoffConfig::load().machine)
        .filter(|name| !name.trim().is_empty())
        .or_else(crate::platform::hostname)
}

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::api::schema::{AgentHistoryEntry, AgentSessionInfo};
use crate::app::state::AppState;
use crate::terminal::{TerminalId, TerminalState};
use history::LiveObservation;

pub(crate) use history::AgentSessionHistory;

const HISTORY_FILE_VERSION: u32 = 1;

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The resumable session identity a terminal currently carries, if any.
pub(crate) fn terminal_session_identity(terminal: &TerminalState) -> Option<AgentSessionInfo> {
    let info = terminal
        .hook_authority
        .as_ref()
        .and_then(|authority| {
            authority
                .session_ref
                .as_ref()
                .map(|session_ref| AgentSessionInfo {
                    source: authority.source.clone(),
                    agent: authority.agent_label.clone(),
                    kind: session_ref.kind,
                    value: session_ref.value.clone(),
                })
        })
        .or_else(|| {
            terminal
                .persisted_agent_session
                .as_ref()
                .map(|session| AgentSessionInfo {
                    source: session.source.clone(),
                    agent: session.agent.clone(),
                    kind: session.session_ref.kind,
                    value: session.session_ref.value.clone(),
                })
        })?;
    resume_plan(&info).map(|_| info)
}

pub(crate) fn resume_plan(info: &AgentSessionInfo) -> Option<crate::agent_resume::AgentResumePlan> {
    crate::agent_resume::plan(
        &info.source,
        &info.agent,
        &crate::agent_resume::AgentSessionRef {
            kind: info.kind,
            value: info.value.clone(),
        },
    )
}

impl AppState {
    fn agent_session_observation(&self, terminal_id: &TerminalId) -> Option<LiveObservation> {
        let terminal = self.terminals.get(terminal_id)?;
        let session = terminal_session_identity(terminal)?;
        let (workspace_label, tab_label) = self
            .workspaces
            .iter()
            .find_map(|ws| {
                ws.tabs.iter().enumerate().find_map(|(tab_idx, tab)| {
                    tab.panes
                        .values()
                        .any(|pane| &pane.attached_terminal_id == terminal_id)
                        .then(|| {
                            (
                                Some(ws.display_name_from_terminals(&self.terminals)),
                                ws.tab_display_name(tab_idx),
                            )
                        })
                })
            })
            .unwrap_or((None, None));
        Some(LiveObservation {
            session,
            cwd: terminal.cwd.clone(),
            workspace_label,
            tab_label,
            agent_name: terminal.agent_name.clone(),
            title: terminal.effective_presentation().title,
        })
    }

    pub(crate) fn observe_agent_session_terminal(
        &mut self,
        terminal_id: &TerminalId,
        reported: bool,
    ) {
        let observation = self.agent_session_observation(terminal_id);
        self.agent_session_history
            .observe(terminal_id, observation, reported, now_ms());
    }

    pub(crate) fn observe_agent_session_pane(
        &mut self,
        pane_id: crate::layout::PaneId,
        reported: bool,
    ) {
        let terminal_id = self
            .workspaces
            .iter()
            .find_map(|ws| ws.terminal_id(pane_id).cloned());
        if let Some(terminal_id) = terminal_id {
            self.observe_agent_session_terminal(&terminal_id, reported);
        }
    }

    pub(crate) fn agent_session_terminal_removed(&mut self, terminal_id: &TerminalId) {
        if self.terminals.contains_key(terminal_id) {
            // Capture the final labels before the terminal disappears.
            self.observe_agent_session_terminal(terminal_id, false);
        }
        self.agent_session_history
            .terminal_removed(terminal_id, now_ms());
    }

    /// Reconcile every terminal; cheap enough to run at session-save cadence.
    pub(crate) fn sweep_agent_sessions(&mut self) {
        let terminal_ids: Vec<TerminalId> = self.terminals.keys().cloned().collect();
        for terminal_id in &terminal_ids {
            self.observe_agent_session_terminal(terminal_id, false);
        }
        let terminals = &self.terminals;
        self.agent_session_history
            .close_missing_terminals(|id| terminals.contains_key(id), now_ms());
    }
}

impl crate::app::App {
    pub(crate) fn load_agent_session_history(&mut self) {
        if !self.policy.persist_session {
            return;
        }
        self.state.agent_session_history =
            AgentSessionHistory::with_entries(load_history(&history_path()));
    }

    /// Reconcile and write history if it changed. Runs alongside session saves.
    pub(crate) fn persist_agent_session_history(&mut self) {
        self.state.sweep_agent_sessions();
        self.flush_agent_session_history();
    }

    /// Write history only if an entry changed; a flag check otherwise, so it
    /// is safe to call once per server loop iteration.
    pub(crate) fn flush_agent_session_history(&mut self) {
        let Some(entries) = self.state.agent_session_history.take_dirty() else {
            return;
        };
        if !self.policy.persist_session {
            return;
        }
        if let Err(err) = save_history(&history_path(), &entries) {
            tracing::warn!(err = %err, "failed to save agent session history");
        }
    }

    pub(crate) fn persist_agent_session_history_on_shutdown(&mut self) {
        self.state.sweep_agent_sessions();
        self.state.agent_session_history.server_stopping(now_ms());
        // The tracker ignores later sweeps (for example the session save that
        // follows), which would otherwise see the still-present terminals as live.
        self.flush_agent_session_history();
    }
}

pub(crate) fn history_path() -> PathBuf {
    crate::session::data_dir().join("agent-history.json")
}

#[derive(serde::Serialize, serde::Deserialize)]
struct HistoryFile {
    version: u32,
    #[serde(default)]
    entries: Vec<AgentHistoryEntry>,
}

pub(crate) fn load_history(path: &Path) -> Vec<AgentHistoryEntry> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            tracing::warn!(path = %path.display(), err = %err, "failed to read agent session history");
            return Vec::new();
        }
    };
    match serde_json::from_slice::<HistoryFile>(&bytes) {
        Ok(file) if file.version <= HISTORY_FILE_VERSION => file.entries,
        Ok(file) => {
            tracing::warn!(
                version = file.version,
                "agent session history is from a newer herdr; ignoring"
            );
            Vec::new()
        }
        Err(err) => {
            tracing::warn!(path = %path.display(), err = %err, "failed to parse agent session history");
            Vec::new()
        }
    }
}

pub(crate) fn save_history(path: &Path, entries: &[AgentHistoryEntry]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_vec_pretty(&HistoryFile {
        version: HISTORY_FILE_VERSION,
        entries: entries.to_vec(),
    })?;
    let tmp = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(&json)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_resume::AgentSessionRefKind;
    use crate::api::schema::AgentHistoryEndReason;

    #[test]
    fn history_file_round_trips_and_tolerates_missing_or_corrupt_files() {
        let dir = std::env::temp_dir().join(format!("herdr-agent-history-{}", now_ms()));
        let path = dir.join("agent-history.json");
        assert!(load_history(&path).is_empty());

        let entry = AgentHistoryEntry {
            id: "claude-00000000".into(),
            session: AgentSessionInfo {
                source: "herdr:claude".into(),
                agent: "claude".into(),
                kind: AgentSessionRefKind::Id,
                value: "abc".into(),
            },
            cwd: "/work".into(),
            workspace_label: None,
            tab_label: None,
            agent_name: None,
            title: None,
            started_at_ms: 1,
            ended_at_ms: 2,
            reason: AgentHistoryEndReason::Exited,
            moved_to: None,
        };
        save_history(&path, std::slice::from_ref(&entry)).unwrap();
        assert_eq!(load_history(&path), vec![entry]);

        std::fs::write(&path, b"{not json").unwrap();
        assert!(load_history(&path).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
