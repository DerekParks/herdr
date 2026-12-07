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
    /// The session was moved to another machine.
    HandedOff,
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
    /// For `handed_off`, the machine that took the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_to: Option<String>,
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

/// Metadata stored in a handoff checkpoint (`bundle.json` in the meta commit).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentHandoffBundle {
    pub version: u32,
    pub session: AgentSessionInfo,
    /// Agent cwd relative to the repository root ("" for the root itself).
    pub cwd_rel: String,
    /// Absolute paths on the source machine, for display and path mapping.
    pub source_cwd: String,
    pub source_repo_root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_home: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    pub created_at_ms: u64,
    /// Monotonic per session; ownership claims compare against it.
    #[serde(default)]
    pub generation: u64,
    /// Transcript file paths inside the checkpoint, relative to `transcript/`.
    #[serde(default)]
    pub transcript_files: Vec<String>,
    /// The repository has a `sync.md`: its files move by other means, so the
    /// snapshot holds only HEAD and is not applied on import.
    #[serde(default, skip_serializing_if = "super::is_false")]
    pub files_synced_by_agent: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentHandoffPrepareParams {
    /// Agent pane id or agent name.
    pub target: String,
    /// Checkpoint even if the agent is mid-turn.
    #[serde(default)]
    pub force: bool,
}

/// Everything a target machine needs to fetch and resume a checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentHandoffTicket {
    pub pane_id: String,
    pub ref_name: String,
    pub meta_commit: String,
    /// Repository root on the source machine (fetch path for peer transfer).
    pub repo_root: String,
    pub bundle: AgentHandoffBundle,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentHandoffImportParams {
    pub ticket: AgentHandoffTicket,
    /// Git URL this machine can fetch the checkpoint ref from, for example
    /// `desktop:/home/me/projects/app` over SSH.
    pub source: String,
    /// Apply even if the target checkout has uncommitted changes.
    #[serde(default)]
    pub allow_dirty: bool,
    /// Replace a newer or diverged local transcript copy.
    #[serde(default)]
    pub overwrite_transcript: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentHandoffReleaseParams {
    pub pane_id: String,
    /// The checkpoint the session was handed off with; guards against
    /// releasing a pane that started a different session meanwhile.
    pub ref_name: String,
    /// Display name of the receiving machine, recorded in history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentHandoffLaunchParams {
    pub session: AgentSessionInfo,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default = "default_true")]
    pub focus: bool,
    /// Machine the session came from; set for handoffs, so the resumed agent
    /// gets this machine's `sync.md` `After resume` steps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_machine: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentHandoffSyncBeginParams {
    /// Agent pane id or agent name.
    pub target: String,
    /// Display name of the receiving machine, for the agent's prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// Begin even if the agent is mid-turn.
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentHandoffSyncDoneParams {
    pub pane_id: String,
    /// Why the `Before handoff` steps could not be completed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentHandoffSyncStatusParams {
    pub pane_id: String,
    /// Stop waiting: forget the request so a late answer is refused.
    #[serde(default)]
    pub cancel: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentHandoffSyncState {
    Pending,
    Done,
    Failed,
}

/// A session running here that another machine picked up from the mirror
/// while this one slept. The local agent is frozen until resolved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentHandoffConflict {
    /// Session key (also the checkpoint ref name suffix).
    pub key: String,
    pub pane_id: String,
    pub agent: String,
    pub cwd: String,
    pub claimed_by: String,
    pub claimed_at_ms: u64,
    pub frozen: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentHandoffConflictsParams {
    /// Check the mirror for new claims before answering.
    #[serde(default)]
    pub check: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentHandoffResolution {
    /// End the session here; the other machine keeps it.
    End,
    /// Keep running here too; the copies diverge.
    Keep,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentHandoffResolveParams {
    pub key: String,
    pub action: AgentHandoffResolution,
}

/// A checkpoint another machine pushed to the handoff mirror.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentHandoffMirrorEntry {
    pub key: String,
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    pub created_at_ms: u64,
    /// The agent's directory on the machine that pushed it.
    pub source_cwd: String,
    /// The matching checkout on this machine.
    pub repo_root: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentHandoffPickupParams {
    pub key: String,
    /// Checkout on this machine, from `agent.handoff.mirror_list`.
    pub repo_root: String,
    #[serde(default = "default_true")]
    pub focus: bool,
}
