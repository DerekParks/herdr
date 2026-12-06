//! Handlers for `agent.handoff.*` (fork feature).
//!
//! A steal is four calls orchestrated by the client:
//! `prepare` (source: checkpoint) → `import` (target: fetch, apply, place
//! transcript) → `release` (source: end the pane) → `launch` (target: resume).
//! Checkpoint and import run git off the server loop and answer later.

use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

use crate::agent_handoff::checkpoint::{
    self, apply_checkpoint, create_checkpoint, read_bundle, resolve_target_repo, HandoffBundle,
};
use crate::agent_handoff::git::Git;
use crate::agent_handoff::transcript::{self, TranscriptDirs};
use crate::api::schema::{
    AgentHandoffImportParams, AgentHandoffLaunchParams, AgentHandoffPrepareParams,
    AgentHandoffReleaseParams, AgentHandoffTicket, Method, PaneTarget, Request, ResponseResult,
};
use crate::app::App;

use super::responses::{encode_error, encode_success};

impl App {
    /// Start a handoff request that answers on `respond_to` later. Returns
    /// false for methods this handler does not own.
    pub(crate) fn handle_deferred_handoff_api_request(
        &mut self,
        request: Request,
        respond_to: Sender<String>,
    ) -> bool {
        match request.method {
            Method::AgentHandoffPrepare(params) => {
                self.start_handoff_prepare(request.id, params, respond_to);
                true
            }
            Method::AgentHandoffImport(params) => {
                start_handoff_import(request.id, params, respond_to);
                true
            }
            _ => false,
        }
    }

    fn start_handoff_prepare(
        &mut self,
        id: String,
        params: AgentHandoffPrepareParams,
        respond_to: Sender<String>,
    ) {
        let reply = |response: String| {
            let _ = respond_to.send(response);
        };
        // A pane id is enough: what matters is a resumable session identity,
        // not whether an agent process is currently detected. Names resolve
        // through the usual agent lookup.
        let by_pane =
            self.parse_current_public_pane_id(&params.target)
                .and_then(|(ws_idx, pane_id)| {
                    let terminal_id = self.state.workspaces[ws_idx]
                        .terminal_id(pane_id)?
                        .as_str()
                        .to_string();
                    Some((ws_idx, pane_id, terminal_id))
                });
        let resolved = by_pane.or_else(|| {
            self.resolve_agent_target(&params.target)
                .ok()
                .map(|t| (t.ws_idx, t.pane_id, t.terminal_id))
        });
        let Some((ws_idx, pane, terminal_id)) = resolved else {
            return reply(encode_error(
                id,
                "agent_not_found",
                format!("no agent matches {}", params.target),
            ));
        };
        let Some(terminal) = self.state.terminals.get(terminal_id.as_str()) else {
            return reply(encode_error(
                id,
                "agent_not_found",
                "agent terminal disappeared",
            ));
        };
        let Some(session) = crate::agent_handoff::terminal_session_identity(terminal) else {
            return reply(encode_error(
                id,
                "agent_session_unknown",
                "the agent has not reported a resumable session (is its herdr integration installed?)",
            ));
        };
        if !params.force && terminal.state == crate::detect::AgentState::Working {
            return reply(encode_error(
                id,
                "agent_busy",
                "the agent is mid-turn; wait for it to go idle or pass force",
            ));
        }
        let cwd = terminal.cwd.clone();
        let pane_id = self.public_pane_id(ws_idx, pane).unwrap_or_default();
        let key = crate::agent_handoff::history::history_entry_id(&session);
        let home = transcript::home_dir();
        let files = TranscriptDirs::from_env()
            .map(|dirs| transcript::locate(&session, &cwd, &dirs))
            .unwrap_or_default();
        let bundle = HandoffBundle {
            version: checkpoint::BUNDLE_VERSION,
            session,
            cwd_rel: String::new(),
            source_cwd: cwd.to_string_lossy().into_owned(),
            source_repo_root: String::new(),
            source_home: home.map(|h| h.to_string_lossy().into_owned()),
            origin_url: None,
            branch: None,
            head: String::new(),
            machine: crate::platform::hostname(),
            created_at_ms: crate::agent_handoff::now_ms(),
            generation: crate::agent_handoff::now_ms(),
            transcript_files: Vec::new(),
        };
        spawn_named("herdr-handoff-prepare", move || {
            let response = match create_checkpoint(&cwd, &key, bundle, &files) {
                Ok(info) => match read_bundle(&Git::new(&info.repo_root), &info.meta_commit) {
                    Ok(bundle) => encode_success(
                        id,
                        ResponseResult::AgentHandoffPrepared {
                            ticket: AgentHandoffTicket {
                                pane_id,
                                ref_name: info.ref_name,
                                meta_commit: info.meta_commit,
                                repo_root: info.repo_root.to_string_lossy().into_owned(),
                                bundle,
                            },
                        },
                    ),
                    Err(err) => encode_error(id, err.code(), err.to_string()),
                },
                Err(err) => encode_error(id, err.code(), err.to_string()),
            };
            let _ = respond_to.send(response);
        });
    }

    pub(super) fn handle_agent_handoff_release(
        &mut self,
        id: String,
        params: AgentHandoffReleaseParams,
    ) -> String {
        let Some((ws_idx, pane_id)) = self.parse_pane_id(&params.pane_id) else {
            return encode_error(
                id,
                "pane_not_found",
                format!("pane {} not found", params.pane_id),
            );
        };
        let Some(terminal_id) = self.state.workspaces[ws_idx].terminal_id(pane_id).cloned() else {
            return encode_error(
                id,
                "pane_not_found",
                format!("pane {} not found", params.pane_id),
            );
        };
        // Refuse if the pane now hosts a different session than the one handed off.
        let current = self
            .state
            .terminals
            .get(&terminal_id)
            .and_then(crate::agent_handoff::terminal_session_identity);
        if let Some(current) = current {
            let expected =
                checkpoint::ref_name(&crate::agent_handoff::history::history_entry_id(&current));
            if expected != params.ref_name {
                return encode_error(
                    id,
                    "session_changed",
                    "the pane is running a different session than the one handed off",
                );
            }
        }
        self.state.agent_session_history.mark_handed_off(
            &terminal_id,
            params
                .to
                .clone()
                .unwrap_or_else(|| "another machine".into()),
        );
        match self.close_pane(
            id.clone(),
            &PaneTarget {
                pane_id: params.pane_id,
            },
        ) {
            Ok(()) => {
                self.flush_agent_session_history();
                encode_success(id, ResponseResult::Ok {})
            }
            Err(response) => response,
        }
    }

    pub(super) fn handle_agent_handoff_launch(
        &mut self,
        id: String,
        params: AgentHandoffLaunchParams,
    ) -> String {
        let observation = crate::agent_handoff::history::LiveObservation {
            session: params.session,
            cwd: PathBuf::from(&params.cwd),
            workspace_label: None,
            tab_label: None,
            agent_name: None,
            title: None,
        };
        match self.launch_resumed_session(observation, params.workspace_id.as_deref(), params.focus)
        {
            Ok(launched) => encode_success(
                id,
                ResponseResult::AgentHandoffLaunched {
                    workspace_id: launched.workspace_id,
                    tab_id: launched.tab_id,
                    pane_id: launched.pane_id,
                },
            ),
            Err((code, message)) => encode_error(id, code, message),
        }
    }
}

fn start_handoff_import(id: String, params: AgentHandoffImportParams, respond_to: Sender<String>) {
    spawn_named("herdr-handoff-import", move || {
        let response = match import_checkpoint(&params) {
            Ok((session, cwd, repo_root, branch)) => encode_success(
                id,
                ResponseResult::AgentHandoffImported {
                    session,
                    cwd: cwd.to_string_lossy().into_owned(),
                    repo_root: repo_root.to_string_lossy().into_owned(),
                    branch,
                },
            ),
            Err((code, message)) => encode_error(id, code, message),
        };
        let _ = respond_to.send(response);
    });
}

type ImportOutcome = (
    crate::api::schema::AgentSessionInfo,
    PathBuf,
    PathBuf,
    Option<String>,
);

fn import_checkpoint(
    params: &AgentHandoffImportParams,
) -> Result<ImportOutcome, (&'static str, String)> {
    let ticket = &params.ticket;
    if !ticket.ref_name.starts_with(checkpoint::REF_PREFIX) {
        return Err((
            "invalid_request",
            format!("{} is not a handoff ref", ticket.ref_name),
        ));
    }
    let home = transcript::home_dir().ok_or(("io_failed", "no home directory".to_string()))?;
    let repo_root = resolve_target_repo(&ticket.bundle, &home, &repo_search_roots(&home)).ok_or_else(|| {
        (
            "repo_not_found",
            format!(
                "no checkout of {} found on this machine; clone it (for example under ~/projects) and retry",
                ticket.bundle.origin_url.as_deref().unwrap_or(&ticket.bundle.source_repo_root)
            ),
        )
    })?;
    let same_checkout =
        std::fs::canonicalize(&repo_root).ok() == std::fs::canonicalize(&ticket.repo_root).ok();
    if same_checkout {
        // Moving between servers on one machine: files are already in place.
        let cwd = if ticket.bundle.cwd_rel.is_empty() {
            repo_root.clone()
        } else {
            repo_root.join(&ticket.bundle.cwd_rel)
        };
        return Ok((
            ticket.bundle.session.clone(),
            cwd,
            repo_root,
            ticket.bundle.branch.clone(),
        ));
    }
    let git = Git::new(&repo_root);
    git.run(&[
        "fetch",
        "--quiet",
        "--no-tags",
        &params.source,
        &format!("+{0}:{0}", ticket.ref_name),
    ])
    .map_err(|err| ("fetch_failed", err.to_string()))?;
    let fetched = git
        .run(&["rev-parse", &ticket.ref_name])
        .map_err(|err| ("fetch_failed", err.to_string()))?;
    if fetched != ticket.meta_commit {
        return Err((
            "checkpoint_changed",
            "the source checkpoint changed after it was prepared; prepare again".to_string(),
        ));
    }
    let bundle = read_bundle(&git, &fetched).map_err(|err| (err.code(), err.to_string()))?;
    let applied = apply_checkpoint(&repo_root, &fetched, params.allow_dirty)
        .map_err(|err| (err.code(), err.to_string()))?;
    let dirs = TranscriptDirs::from_env().ok_or(("io_failed", "no home directory".to_string()))?;
    let session = transcript::place(
        &git,
        &fetched,
        &bundle,
        &applied.cwd,
        &dirs,
        params.overwrite_transcript,
    )
    .map_err(|err| ("transcript_conflict", err.to_string()))?;
    Ok((session, applied.cwd, repo_root, applied.branch))
}

/// Where to look for a checkout when the home-relative path does not match.
/// `HERDR_HANDOFF_REPO_ROOTS` (path-list separated) overrides the defaults.
fn repo_search_roots(home: &Path) -> Vec<PathBuf> {
    if let Some(value) = std::env::var_os("HERDR_HANDOFF_REPO_ROOTS") {
        return std::env::split_paths(&value).collect();
    }
    ["projects", "src", "code", "dev", "work", "repos", "git"]
        .iter()
        .map(|dir| home.join(dir))
        .filter(|dir| dir.is_dir())
        .collect()
}

fn spawn_named(name: &str, job: impl FnOnce() + Send + 'static) {
    if let Err(err) = std::thread::Builder::new().name(name.into()).spawn(job) {
        tracing::warn!(err = %err, "failed to spawn handoff worker");
    }
}
