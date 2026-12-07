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
            Method::AgentHandoffSync(_) => {
                let id = request.id;
                self.start_handoff_sync(None, move |report| {
                    let _ = respond_to.send(encode_success(
                        id,
                        ResponseResult::AgentHandoffSynced {
                            checkpoints: report.checkpoints,
                            pushed: report.pushed,
                            errors: report.errors,
                        },
                    ));
                });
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
        let Some((ws_idx, pane, terminal_id)) = self.resolve_handoff_target(&params.target) else {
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
        let pane_id = self.public_pane_id(ws_idx, pane).unwrap_or_default();
        let HandoffJob {
            cwd,
            key,
            bundle,
            files,
        } = handoff_job(session, terminal.cwd.clone());
        spawn_named("herdr-handoff-prepare", move || {
            let snapshot = checkpoint::SnapshotFiles::for_cwd(&cwd);
            let response = match create_checkpoint(&cwd, &key, bundle, &files, snapshot) {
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

    /// A pane id is enough: what matters is a resumable session identity,
    /// not whether an agent process is currently detected. Names resolve
    /// through the usual agent lookup.
    fn resolve_handoff_target(
        &self,
        target: &str,
    ) -> Option<(usize, crate::layout::PaneId, String)> {
        let by_pane = self
            .parse_current_public_pane_id(target)
            .and_then(|(ws_idx, pane_id)| {
                let terminal_id = self.state.workspaces[ws_idx]
                    .terminal_id(pane_id)?
                    .as_str()
                    .to_string();
                Some((ws_idx, pane_id, terminal_id))
            });
        by_pane.or_else(|| {
            self.resolve_agent_target(target)
                .ok()
                .map(|t| (t.ws_idx, t.pane_id, t.terminal_id))
        })
    }

    /// Start a steal's agent-managed sync: find the agent's `sync.md` and,
    /// when it has `Before handoff` steps, wait for the agent to report.
    /// The client prompts the agent with the returned text.
    pub(super) fn handle_agent_handoff_sync_begin(
        &mut self,
        id: String,
        params: crate::api::schema::AgentHandoffSyncBeginParams,
    ) -> String {
        let Some((ws_idx, pane, terminal_id)) = self.resolve_handoff_target(&params.target) else {
            return encode_error(
                id,
                "agent_not_found",
                format!("no agent matches {}", params.target),
            );
        };
        let Some((terminal_id, terminal)) =
            self.state.terminals.get_key_value(terminal_id.as_str())
        else {
            return encode_error(id, "agent_not_found", "agent terminal disappeared");
        };
        let terminal_id = terminal_id.clone();
        let sync_file = crate::agent_handoff::agent_sync::for_cwd(&terminal.cwd);
        let prompt = sync_file.as_ref().and_then(|file| {
            file.before_handoff.as_ref().map(|_| {
                crate::agent_handoff::agent_sync::before_handoff_prompt(
                    &file.path,
                    params.to.as_deref(),
                )
            })
        });
        // Typing into an open question would answer it, so even force waits.
        if prompt.is_some() && terminal.state == crate::detect::AgentState::Blocked {
            return encode_error(
                id,
                "agent_blocked",
                "the agent is waiting for an answer; respond to it before handing off",
            );
        }
        if prompt.is_some() && !params.force && terminal.state == crate::detect::AgentState::Working
        {
            return encode_error(
                id,
                "agent_busy",
                "the agent is mid-turn; wait for it to go idle or pass force",
            );
        }
        let sync_waits = &mut self.state.agent_session_history.sync_waits;
        if prompt.is_some() {
            sync_waits.begin(terminal_id);
        } else {
            sync_waits.end(&terminal_id);
        }
        encode_success(
            id,
            ResponseResult::AgentHandoffSyncBegun {
                pane_id: self.public_pane_id(ws_idx, pane).unwrap_or_default(),
                sync_file: sync_file.map(|file| file.path.to_string_lossy().into_owned()),
                prompt,
            },
        )
    }

    fn sync_wait_terminal(&self, pane_id: &str) -> Option<crate::terminal::TerminalId> {
        let (ws_idx, pane) = self.parse_pane_id(pane_id)?;
        self.state.workspaces[ws_idx].terminal_id(pane).cloned()
    }

    pub(super) fn handle_agent_handoff_sync_done(
        &mut self,
        id: String,
        params: crate::api::schema::AgentHandoffSyncDoneParams,
    ) -> String {
        let Some(terminal_id) = self.sync_wait_terminal(&params.pane_id) else {
            return encode_error(
                id,
                "pane_not_found",
                format!("pane {} not found", params.pane_id),
            );
        };
        let failed = params.failed.map(|reason| {
            let reason = reason.trim();
            if reason.is_empty() {
                "the agent reported a failure".to_string()
            } else {
                reason.to_string()
            }
        });
        if self
            .state
            .agent_session_history
            .sync_waits
            .report(&terminal_id, failed)
        {
            encode_success(id, ResponseResult::Ok {})
        } else {
            encode_error(
                id,
                "no_handoff_waiting",
                "no handoff is waiting for this pane to sync",
            )
        }
    }

    pub(super) fn handle_agent_handoff_sync_status(
        &mut self,
        id: String,
        params: crate::api::schema::AgentHandoffSyncStatusParams,
    ) -> String {
        use crate::agent_handoff::agent_sync::SyncState;
        use crate::api::schema::AgentHandoffSyncState;
        let Some(terminal_id) = self.sync_wait_terminal(&params.pane_id) else {
            return encode_error(
                id,
                "pane_not_found",
                format!("pane {} not found", params.pane_id),
            );
        };
        let sync_waits = &mut self.state.agent_session_history.sync_waits;
        let Some(state) = sync_waits.state(&terminal_id).cloned() else {
            return encode_error(
                id,
                "no_handoff_waiting",
                "no handoff is waiting for this pane to sync",
            );
        };
        if params.cancel {
            sync_waits.end(&terminal_id);
        }
        let agent_blocked = self
            .state
            .terminals
            .get(terminal_id.as_str())
            .is_some_and(|terminal| terminal.state == crate::detect::AgentState::Blocked);
        let (state, message) = match state {
            SyncState::Pending => (AgentHandoffSyncState::Pending, None),
            SyncState::Done => (AgentHandoffSyncState::Done, None),
            SyncState::Failed(reason) => (AgentHandoffSyncState::Failed, Some(reason)),
        };
        encode_success(
            id,
            ResponseResult::AgentHandoffSyncStatus {
                state,
                message,
                agent_blocked,
            },
        )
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
        let escaped = self.escaped_background_processes(&terminal_id);
        let closed = self.close_pane(
            id.clone(),
            &PaneTarget {
                pane_id: params.pane_id,
            },
        );
        match closed {
            Ok(()) => {
                reap_processes(escaped);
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
        match self.launch_resumed_session(
            observation,
            params.workspace_id.as_deref(),
            params.focus,
            params.from_machine.as_deref(),
        ) {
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

/// What a checkpoint of one live session needs, captured on the server loop.
pub(crate) struct HandoffJob {
    pub cwd: PathBuf,
    pub key: String,
    pub bundle: HandoffBundle,
    pub files: Vec<checkpoint::TranscriptFile>,
}

pub(crate) fn handoff_job(
    session: crate::api::schema::AgentSessionInfo,
    cwd: PathBuf,
) -> HandoffJob {
    let key = crate::agent_handoff::history::history_entry_id(&session);
    let files = TranscriptDirs::from_env()
        .map(|dirs| transcript::locate(&session, &cwd, &dirs))
        .unwrap_or_default();
    let now = crate::agent_handoff::now_ms();
    let bundle = HandoffBundle {
        version: checkpoint::BUNDLE_VERSION,
        session,
        cwd_rel: String::new(),
        source_cwd: cwd.to_string_lossy().into_owned(),
        source_repo_root: String::new(),
        source_home: transcript::home_dir().map(|h| h.to_string_lossy().into_owned()),
        origin_url: None,
        branch: None,
        head: String::new(),
        machine: crate::agent_handoff::machine_name(),
        created_at_ms: now,
        generation: now,
        transcript_files: Vec::new(),
        files_synced_by_agent: false,
    };
    HandoffJob {
        cwd,
        key,
        bundle,
        files,
    }
}

impl App {
    /// Checkpoint jobs for every pane with a resumable agent session.
    pub(crate) fn live_handoff_jobs(&self) -> Vec<HandoffJob> {
        self.state
            .terminals
            .values()
            .filter_map(|terminal| {
                let session = crate::agent_handoff::terminal_session_identity(terminal)?;
                Some(handoff_job(session, terminal.cwd.clone()))
            })
            .collect()
    }

    /// Checkpoint every live session and push to the configured mirror on a
    /// worker; `done` receives the report (also used before host sleep).
    pub(crate) fn start_handoff_sync(
        &self,
        deadline: Option<std::time::Instant>,
        done: impl FnOnce(SyncReport) + Send + 'static,
    ) {
        let jobs = self.live_handoff_jobs();
        let config = crate::agent_handoff::mirror::HandoffConfig::load();
        spawn_named("herdr-handoff-sync", move || {
            done(run_sync(jobs, config.remote.as_deref(), deadline));
        });
    }
}

#[derive(Debug, Default)]
pub(crate) struct SyncReport {
    pub checkpoints: usize,
    pub pushed: Vec<String>,
    pub errors: Vec<String>,
}

/// Checkpoint each job, then push each repository's refs once. Stops starting
/// new work past `deadline`; finished checkpoints stay local either way.
pub(crate) fn run_sync(
    jobs: Vec<HandoffJob>,
    remote: Option<&str>,
    deadline: Option<std::time::Instant>,
) -> SyncReport {
    let past_deadline = || deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline);
    let mut report = SyncReport::default();
    let mut by_repo: std::collections::BTreeMap<PathBuf, Vec<String>> = Default::default();
    for job in jobs {
        if past_deadline() {
            report
                .errors
                .push("ran out of time before checkpointing every session".into());
            break;
        }
        // Repositories whose files sync by other means still get their
        // transcript checkpointed; there is no time to prompt the agent.
        let snapshot = checkpoint::SnapshotFiles::for_cwd(&job.cwd);
        match create_checkpoint(&job.cwd, &job.key, job.bundle, &job.files, snapshot) {
            Ok(info) => {
                report.checkpoints += 1;
                by_repo
                    .entry(info.repo_root)
                    .or_default()
                    .push(info.ref_name);
            }
            // A session outside git has nothing to checkpoint; not an error.
            Err(checkpoint::CheckpointError::NotARepository(_)) => {}
            Err(err) => report.errors.push(format!("{}: {err}", job.cwd.display())),
        }
    }
    let Some(remote) = remote else {
        return report;
    };
    for (root, refs) in by_repo {
        if past_deadline() {
            report
                .errors
                .push("ran out of time before pushing every repository".into());
            break;
        }
        let pushed = checkpoint::repo_info(&root)
            .map_err(|err| err.to_string())
            .and_then(|repo| crate::agent_handoff::mirror::push(remote, &repo, &refs));
        match pushed {
            Ok(url) => report.pushed.push(url),
            Err(err) => report.errors.push(format!("{}: {err}", root.display())),
        }
    }
    report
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
    let same_checkout = same_machine(ticket.bundle.machine.as_deref())
        && std::fs::canonicalize(&repo_root).ok() == std::fs::canonicalize(&ticket.repo_root).ok();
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
    let applied = if bundle.files_synced_by_agent {
        // The files move by other means (`sync.md`); leave the checkout as
        // it is and let the resumed agent's `After resume` steps catch up.
        let cwd = Some(repo_root.join(&bundle.cwd_rel))
            .filter(|cwd| !bundle.cwd_rel.is_empty() && cwd.is_dir())
            .unwrap_or_else(|| repo_root.clone());
        checkpoint::AppliedCheckpoint {
            branch: bundle.branch.clone(),
            head: bundle.head.clone(),
            cwd,
        }
    } else {
        apply_checkpoint(&repo_root, &fetched, params.allow_dirty)
            .map_err(|err| (err.code(), err.to_string()))?
    };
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

/// Identical paths only mean the same checkout on the same host; machines
/// commonly share a home layout.
fn same_machine(source: Option<&str>) -> bool {
    match (source, crate::agent_handoff::machine_name()) {
        (Some(source), Some(local)) => source.eq_ignore_ascii_case(&local),
        _ => false,
    }
}

/// Where to look for a checkout when the home-relative path does not match.
/// `HERDR_HANDOFF_REPO_ROOTS` (path-list separated) overrides the defaults.
fn repo_search_roots(home: &Path) -> Vec<PathBuf> {
    if let Some(value) = std::env::var_os("HERDR_HANDOFF_REPO_ROOTS") {
        return std::env::split_paths(&value).collect();
    }
    let configured = crate::agent_handoff::mirror::HandoffConfig::load().repo_roots(home);
    if !configured.is_empty() {
        return configured;
    }
    ["projects", "src", "code", "dev", "work", "repos", "git"]
        .iter()
        .map(|dir| home.join(dir))
        .filter(|dir| dir.is_dir())
        .collect()
}

/// Terminate, then kill, processes the pane close did not reach.
fn reap_processes(pids: Vec<u32>) {
    if pids.is_empty() {
        return;
    }
    tracing::info!(
        count = pids.len(),
        "ending background processes left by a handed-off agent"
    );
    spawn_named("herdr-handoff-reap", move || {
        crate::platform::signal_processes(&pids, crate::platform::Signal::Terminate);
        std::thread::sleep(std::time::Duration::from_millis(500));
        crate::platform::signal_processes(&pids, crate::platform::Signal::Kill);
    });
}

fn spawn_named(name: &str, job: impl FnOnce() + Send + 'static) {
    if let Err(err) = std::thread::Builder::new().name(name.into()).spawn(job) {
        tracing::warn!(err = %err, "failed to spawn handoff worker");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SuspendRequest {
    /// Claude suspends on the Ctrl-Z key, not on an external SIGTSTP.
    CtrlZKey,
    /// pi treats an external SIGTSTP like Ctrl-Z.
    Sigtstp,
    /// Unknown agents are stopped outright.
    None,
}

/// How to ask `agent` to suspend itself cleanly, restoring the terminal.
fn suspend_request(agent: Option<&str>) -> SuspendRequest {
    match agent {
        Some("claude") => SuspendRequest::CtrlZKey,
        Some("pi") => SuspendRequest::Sigtstp,
        _ => SuspendRequest::None,
    }
}

/// After asking an agent to suspend: once it stops, its shell holds the
/// terminal again. If that has not happened in time, stop it outright.
fn stop_if_still_running(child: u32, pgid: u32) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        if crate::detect::foreground_process_group_id(child) != Some(pgid) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    tracing::info!(pgid, "agent did not suspend itself; stopping it");
    if let Err(err) = crate::platform::set_process_group_frozen(pgid, true) {
        tracing::warn!(err = %err, pgid, "could not freeze conflicting agent");
    }
}

/// A live session to check for claims: key, terminal, cwd.
pub(crate) type ClaimTarget = (String, crate::terminal::TerminalId, PathBuf);

/// Fetch the claims in each target repository's mirror. Fails when any
/// mirror is unreachable, so callers can retry once the network is back.
pub(crate) fn check_claims(
    remote: &str,
    targets: &[ClaimTarget],
) -> Result<Vec<crate::agent_handoff::mirror::FoundClaim>, String> {
    let mut roots = std::collections::BTreeSet::new();
    for (_, _, cwd) in targets {
        if let Ok(repo) = checkpoint::repo_info(cwd) {
            roots.insert(repo.root);
        }
    }
    let mut found = Vec::new();
    for root in roots {
        found.extend(crate::agent_handoff::mirror::fetch_claims(remote, &root)?);
    }
    Ok(found)
}

impl App {
    pub(crate) fn claim_check_targets(&self) -> Vec<ClaimTarget> {
        self.state
            .terminals
            .iter()
            .filter_map(|(terminal_id, terminal)| {
                let session = crate::agent_handoff::terminal_session_identity(terminal)?;
                Some((
                    crate::agent_handoff::history::history_entry_id(&session),
                    terminal_id.clone(),
                    terminal.cwd.clone(),
                ))
            })
            .collect()
    }

    /// Raise conflicts for claims on sessions still live here and freeze
    /// their agents. Returns whether anything changed.
    pub(crate) fn record_handoff_claims(
        &mut self,
        found: &[crate::agent_handoff::mirror::FoundClaim],
    ) -> bool {
        let Some(me) = crate::agent_handoff::machine_name() else {
            return false;
        };
        let live: Vec<_> = self
            .claim_check_targets()
            .into_iter()
            .map(|(key, terminal_id, _)| (key, terminal_id))
            .collect();
        let raised = self
            .state
            .agent_session_history
            .conflicts
            .detect(&live, found, &me);
        let changed = !raised.is_empty();
        for mut conflict in raised {
            conflict.session = self
                .state
                .terminals
                .get(&conflict.terminal_id)
                .and_then(crate::agent_handoff::terminal_session_identity);
            conflict.frozen_pgid = self.freeze_terminal_agent(&conflict.terminal_id);
            tracing::warn!(
                session = %conflict.key,
                claimed_by = %conflict.claim.machine,
                frozen = conflict.frozen_pgid.is_some(),
                "agent session was picked up by another machine while this one slept"
            );
            self.state.agent_session_history.conflicts.add(conflict);
        }
        changed
    }

    /// Descendants of the pane that left its session (setsid, daemons).
    /// Closing a pane ends its session; these would survive the handoff.
    fn escaped_background_processes(&self, terminal_id: &crate::terminal::TerminalId) -> Vec<u32> {
        let Some(child) = self
            .terminal_runtimes
            .get(terminal_id)
            .and_then(|runtime| runtime.child_pid())
        else {
            return Vec::new();
        };
        let session: std::collections::HashSet<u32> = crate::platform::session_processes(child)
            .into_iter()
            .collect();
        crate::platform::process_descendants(child)
            .into_iter()
            .filter(|pid| !session.contains(pid))
            .collect()
    }

    fn public_pane_of_terminal(&self, terminal_id: &crate::terminal::TerminalId) -> Option<String> {
        self.state
            .workspaces
            .iter()
            .enumerate()
            .find_map(|(ws_idx, ws)| {
                let pane = ws.tabs.iter().find_map(|tab| {
                    tab.panes
                        .iter()
                        .find(|(_, pane)| &pane.attached_terminal_id == terminal_id)
                        .map(|(pane_id, _)| *pane_id)
                })?;
                self.public_pane_id(ws_idx, pane)
            })
    }

    /// Continue a frozen agent in the foreground. A job-control shell
    /// notices the stop and takes the terminal back (as after Ctrl-Z); then
    /// `fg` is what resumes the agent where the user can type to it.
    fn resume_frozen_agent(&self, terminal_id: &crate::terminal::TerminalId, pgid: u32) {
        let runtime = self.terminal_runtimes.get(terminal_id);
        let shell_took_over = runtime
            .and_then(|runtime| runtime.child_pid())
            .is_some_and(|child| crate::detect::foreground_process_group_id(child) == Some(child));
        if shell_took_over {
            if let Some(runtime) = runtime {
                if runtime
                    .try_send_bytes(bytes::Bytes::from_static(b"fg\r"))
                    .is_ok()
                {
                    return;
                }
            }
        }
        if let Err(err) = crate::platform::set_process_group_frozen(pgid, false) {
            tracing::warn!(err = %err, pgid, "could not continue agent");
        }
    }

    fn freeze_terminal_agent(&self, terminal_id: &crate::terminal::TerminalId) -> Option<u32> {
        let child = self.terminal_runtimes.get(terminal_id)?.child_pid()?;
        let pgid = crate::detect::foreground_process_group_id(child)?;
        // Never stop the pane's own shell group: that is not the agent.
        if pgid == child {
            return None;
        }
        // A hard stop leaves the agent's raw mode and keyboard protocol on
        // the terminal, and nothing restores them after `fg`. Agents known
        // to suspend cleanly are asked first, the way Ctrl-Z would.
        let agent = self
            .state
            .terminals
            .get(terminal_id)
            .and_then(crate::agent_handoff::terminal_session_identity)
            .map(|session| session.agent);
        let asked = match suspend_request(agent.as_deref()) {
            SuspendRequest::CtrlZKey => {
                self.terminal_runtimes
                    .get(terminal_id)
                    .is_some_and(|runtime| {
                        runtime
                            .try_send_bytes(bytes::Bytes::from_static(b"\x1a"))
                            .is_ok()
                    })
            }
            SuspendRequest::Sigtstp => crate::platform::suspend_process_group(pgid).is_ok(),
            SuspendRequest::None => false,
        };
        if asked {
            spawn_named("herdr-handoff-freeze", move || {
                stop_if_still_running(child, pgid)
            });
            return Some(pgid);
        }
        match crate::platform::set_process_group_frozen(pgid, true) {
            Ok(()) => Some(pgid),
            Err(err) => {
                tracing::warn!(err = %err, pgid, "could not freeze conflicting agent");
                None
            }
        }
    }

    pub(crate) fn handoff_conflicts_response(&mut self, id: String) -> String {
        let terminals = &self.state.terminals;
        self.state
            .agent_session_history
            .conflicts
            .retain_terminals(|terminal_id| terminals.contains_key(terminal_id));
        let conflicts = self
            .state
            .agent_session_history
            .conflicts
            .pending()
            .iter()
            .map(|conflict| {
                let terminal = self.state.terminals.get(&conflict.terminal_id);
                let pane_id = self
                    .public_pane_of_terminal(&conflict.terminal_id)
                    .unwrap_or_default();
                crate::api::schema::AgentHandoffConflict {
                    key: conflict.key.clone(),
                    pane_id,
                    agent: conflict
                        .session
                        .clone()
                        .or_else(|| {
                            terminal.and_then(crate::agent_handoff::terminal_session_identity)
                        })
                        .map(|session| session.agent)
                        .unwrap_or_default(),
                    cwd: terminal
                        .map(|t| t.cwd.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    claimed_by: conflict.claim.machine.clone(),
                    claimed_at_ms: conflict.claim.taken_at_ms,
                    frozen: conflict.frozen_pgid.is_some(),
                }
            })
            .collect();
        encode_success(id, ResponseResult::AgentHandoffConflicts { conflicts })
    }

    /// Put back the identity a self-suspended agent lost, so the kept
    /// session can still be checkpointed, stolen or resumed.
    fn restore_conflict_session(
        &mut self,
        conflict: &crate::agent_handoff::conflict::PendingConflict,
    ) {
        let Some(session) = &conflict.session else {
            return;
        };
        let Some(terminal) = self.state.terminals.get_mut(&conflict.terminal_id) else {
            return;
        };
        if crate::agent_handoff::terminal_session_identity(terminal).is_none() {
            terminal.set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
                source: session.source.clone(),
                agent: session.agent.clone(),
                session_ref: crate::agent_resume::AgentSessionRef {
                    kind: session.kind,
                    value: session.value.clone(),
                },
            });
        }
    }

    pub(super) fn handle_agent_handoff_resolve(
        &mut self,
        id: String,
        params: crate::api::schema::AgentHandoffResolveParams,
    ) -> String {
        use crate::api::schema::AgentHandoffResolution;
        let keep = params.action == AgentHandoffResolution::Keep;
        let Some(conflict) = self
            .state
            .agent_session_history
            .conflicts
            .take(&params.key, keep)
        else {
            return encode_error(
                id,
                "conflict_not_found",
                format!("no pending handoff conflict for {}", params.key),
            );
        };
        if keep {
            self.restore_conflict_session(&conflict);
        }
        if let Some(pgid) = conflict.frozen_pgid {
            if keep {
                self.resume_frozen_agent(&conflict.terminal_id, pgid);
                return encode_success(id, ResponseResult::Ok {});
            }
            // Continue first: a stopped agent cannot exit cleanly when its pane closes.
            if let Err(err) = crate::platform::set_process_group_frozen(pgid, false) {
                tracing::warn!(err = %err, pgid, "could not continue agent");
            }
        }
        if keep {
            return encode_success(id, ResponseResult::Ok {});
        }
        let Some(pane_id) = self.public_pane_of_terminal(&conflict.terminal_id) else {
            return encode_success(id, ResponseResult::Ok {});
        };
        self.state
            .agent_session_history
            .mark_handed_off(&conflict.terminal_id, conflict.claim.machine.clone());
        let escaped = self.escaped_background_processes(&conflict.terminal_id);
        match self.close_pane(id.clone(), &PaneTarget { pane_id }) {
            Ok(()) => {
                reap_processes(escaped);
                self.flush_agent_session_history();
                encode_success(id, ResponseResult::Ok {})
            }
            Err(response) => response,
        }
    }
}

/// Checkpoints other machines pushed for the repositories in `roots`,
/// newest first, skipping this machine's own.
pub(crate) fn list_mirror(
    remote: &str,
    roots: &[PathBuf],
) -> Result<Vec<crate::api::schema::AgentHandoffMirrorEntry>, String> {
    let me = crate::agent_handoff::machine_name();
    let mut entries = Vec::new();
    let mut errors = Vec::new();
    for root in roots {
        match crate::agent_handoff::mirror::fetch_checkpoints(remote, root) {
            Ok((_, found)) => entries.extend(found.into_iter().filter_map(|checkpoint| {
                let ours = match (&checkpoint.bundle.machine, &me) {
                    (Some(theirs), Some(me)) => theirs.eq_ignore_ascii_case(me),
                    _ => false,
                };
                (!ours).then(|| crate::api::schema::AgentHandoffMirrorEntry {
                    key: checkpoint
                        .ref_name
                        .strip_prefix(checkpoint::REF_PREFIX)
                        .unwrap_or(&checkpoint.ref_name)
                        .to_string(),
                    agent: checkpoint.bundle.session.agent.clone(),
                    machine: checkpoint.bundle.machine.clone(),
                    created_at_ms: checkpoint.bundle.created_at_ms,
                    source_cwd: checkpoint.bundle.source_cwd.clone(),
                    repo_root: root.to_string_lossy().into_owned(),
                })
            })),
            Err(err) if err.starts_with("no checkpoints") => {}
            Err(err) => errors.push(err),
        }
    }
    if entries.is_empty() && !errors.is_empty() {
        return Err(errors.join("; "));
    }
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.created_at_ms));
    Ok(entries)
}

/// Fetch and import mirrored checkpoint `key` into `repo_root`; returns
/// what launching and claiming it need.
pub(crate) fn import_from_mirror(
    remote: &str,
    repo_root: &Path,
    key: &str,
) -> Result<MirrorImport, (&'static str, String)> {
    let (url, found) = crate::agent_handoff::mirror::fetch_checkpoints(remote, repo_root)
        .map_err(|err| ("mirror_unreachable", err))?;
    let checkpoint = found
        .into_iter()
        .find(|c| c.ref_name == checkpoint::ref_name(key))
        .ok_or_else(|| {
            (
                "checkpoint_not_found",
                format!("{key} is no longer in the mirror"),
            )
        })?;
    let params = AgentHandoffImportParams {
        ticket: AgentHandoffTicket {
            pane_id: String::new(),
            ref_name: checkpoint.ref_name.clone(),
            meta_commit: checkpoint.meta_commit.clone(),
            repo_root: checkpoint.bundle.source_repo_root.clone(),
            bundle: checkpoint.bundle.clone(),
        },
        source: url.clone(),
        allow_dirty: false,
        overwrite_transcript: false,
    };
    let (session, cwd, repo_root, _) = import_checkpoint(&params)?;
    Ok(MirrorImport {
        session,
        cwd,
        repo_root,
        mirror_url: url,
        key: key.to_string(),
        from_machine: checkpoint.bundle.machine,
        from_generation: checkpoint.bundle.generation,
    })
}

#[derive(Debug)]
pub(crate) struct MirrorImport {
    pub session: crate::api::schema::AgentSessionInfo,
    pub cwd: PathBuf,
    pub repo_root: PathBuf,
    pub mirror_url: String,
    pub key: String,
    pub from_machine: Option<String>,
    pub from_generation: u64,
}

impl App {
    /// Git checkouts this server has open, for mirror listing.
    pub(crate) fn open_repo_roots(&self) -> Vec<PathBuf> {
        let mut roots = std::collections::BTreeSet::new();
        for terminal in self.state.terminals.values() {
            if let Some(root) = crate::agent_handoff::git::Git::new(&terminal.cwd)
                .probe(&["rev-parse", "--show-toplevel"])
            {
                roots.insert(PathBuf::from(root));
            }
        }
        roots.into_iter().collect()
    }

    /// Launch an imported mirror checkpoint and record the pickup claim.
    pub(crate) fn finish_mirror_pickup(
        &mut self,
        id: String,
        import: MirrorImport,
        focus: bool,
    ) -> String {
        let observation = crate::agent_handoff::history::LiveObservation {
            session: import.session.clone(),
            cwd: import.cwd.clone(),
            workspace_label: None,
            tab_label: None,
            agent_name: None,
            title: None,
        };
        let from = import
            .from_machine
            .clone()
            .unwrap_or_else(|| "another machine".into());
        let launched = match self.launch_resumed_session(observation, None, focus, Some(&from)) {
            Ok(launched) => launched,
            Err((code, message)) => return encode_error(id, code, message),
        };
        let claim = crate::agent_handoff::mirror::Claim {
            machine: crate::agent_handoff::machine_name()
                .unwrap_or_else(|| "another machine".into()),
            from_machine: import.from_machine,
            from_generation: import.from_generation,
            taken_at_ms: crate::agent_handoff::now_ms(),
        };
        spawn_named("herdr-handoff-claim", move || {
            if let Err(err) = crate::agent_handoff::mirror::push_claim(
                &import.repo_root,
                &import.mirror_url,
                &import.key,
                &claim,
            ) {
                tracing::warn!(err = %err, "could not record the pickup in the mirror");
            }
        });
        encode_success(
            id,
            ResponseResult::AgentHandoffLaunched {
                workspace_id: launched.workspace_id,
                tab_id: launched.tab_id,
                pane_id: launched.pane_id,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_agents_are_asked_to_suspend_before_a_hard_stop() {
        assert_eq!(suspend_request(Some("claude")), SuspendRequest::CtrlZKey);
        assert_eq!(suspend_request(Some("pi")), SuspendRequest::Sigtstp);
        assert_eq!(suspend_request(Some("codex")), SuspendRequest::None);
        assert_eq!(suspend_request(None), SuspendRequest::None);
    }
}
