//! Recently ended agent sessions that can be resumed ("rehydrated").

use serde::{Deserialize, Serialize};

use super::AgentSessionInfo;

/// Why a tracked agent session left the live set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentHistoryEndReason {
    /// The agent process exited while its pane stayed open.
    Exited,
    /// The pane started a different session (for example after `/clear`).
    Replaced,
    /// The pane or its tab/workspace was closed.
    PaneClosed,
    /// The server stopped while the session was live.
    ServerStopped,
    /// A reason written by a newer server.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentHistoryEntry {
    /// Stable id derived from the session identity; pass it to rehydrate or forget.
    pub id: String,
    pub session: AgentSessionInfo,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Unix milliseconds when this server first saw the session live.
    pub started_at_ms: u64,
    /// Unix milliseconds when the session left the live set.
    pub ended_at_ms: u64,
    pub reason: AgentHistoryEndReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentHistoryTarget {
    pub id: String,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentHistoryRehydrateParams {
    pub id: String,
    /// Workspace for the new tab. Defaults to a workspace already containing
    /// the session's directory, then the active workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default = "default_true")]
    pub focus: bool,
}
