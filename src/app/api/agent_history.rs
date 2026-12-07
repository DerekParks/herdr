//! Handlers for `agent.history.*` (fork feature; logic lives in `crate::agent_handoff`).

use std::path::{Path, PathBuf};

use bytes::Bytes;

use crate::api::schema::{AgentHistoryRehydrateParams, AgentHistoryTarget, ResponseResult};
use crate::app::App;

use super::responses::{encode_error, encode_success};

impl App {
    pub(super) fn handle_agent_history_list(&mut self, id: String) -> String {
        self.state.sweep_agent_sessions();
        let entries = self
            .state
            .agent_session_history
            .entries()
            .cloned()
            .collect();
        encode_success(id, ResponseResult::AgentHistory { entries })
    }

    pub(super) fn handle_agent_history_forget(
        &mut self,
        id: String,
        target: AgentHistoryTarget,
    ) -> String {
        if !self.state.agent_session_history.forget(&target.id) {
            return history_entry_not_found(id, &target.id);
        }
        self.persist_agent_session_history();
        encode_success(id, ResponseResult::Ok {})
    }

    pub(super) fn handle_agent_history_rehydrate(
        &mut self,
        id: String,
        params: AgentHistoryRehydrateParams,
    ) -> String {
        self.state.sweep_agent_sessions();
        let Some(entry) = self.state.agent_session_history.find(&params.id).cloned() else {
            return history_entry_not_found(id, &params.id);
        };
        if self.state.agent_session_history.is_live(&entry.session) {
            return encode_error(
                id,
                "agent_session_live",
                format!("session {} is already running in another pane", entry.id),
            );
        }
        let labels = crate::agent_handoff::history::LiveObservation {
            session: entry.session.clone(),
            cwd: PathBuf::from(&entry.cwd),
            workspace_label: entry.workspace_label.clone(),
            tab_label: entry.tab_label.clone(),
            agent_name: entry.agent_name.clone(),
            title: entry.title.clone(),
        };
        match self.launch_resumed_session(
            labels,
            params.workspace_id.as_deref(),
            params.focus,
            None,
        ) {
            Ok(launched) => encode_success(
                id,
                ResponseResult::AgentHistoryRehydrated {
                    entry,
                    workspace_id: launched.workspace_id,
                    tab_id: launched.tab_id,
                    pane_id: launched.pane_id,
                },
            ),
            Err((code, message)) => encode_error(id, code, message),
        }
    }

    /// Open a shell in `observation.cwd` (a tab in a workspace already there,
    /// or a new workspace) and run the agent's resume command in it.
    pub(super) fn launch_resumed_session(
        &mut self,
        observation: crate::agent_handoff::history::LiveObservation,
        workspace_id: Option<&str>,
        focus: bool,
        handed_off_from: Option<&str>,
    ) -> Result<LaunchedSession, (&'static str, String)> {
        let session = observation.session.clone();
        let plan = crate::agent_handoff::resume_plan(&session).ok_or_else(|| {
            (
                "agent_session_not_resumable",
                format!(
                    "{} sessions from {} cannot be resumed",
                    session.agent, session.source
                ),
            )
        })?;
        let cwd = observation.cwd.clone();
        let argv = match handed_off_from {
            Some(from) => after_resume_argv(&session.agent, plan.argv, &cwd, from),
            None => plan.argv,
        };
        let command = crate::app::agent_resume::shell_command_from_argv(&argv).ok_or((
            "agent_session_not_resumable",
            "empty resume command".to_string(),
        ))?;
        if !cwd.is_dir() {
            return Err((
                "cwd_unavailable",
                format!("directory {} does not exist on this machine", cwd.display()),
            ));
        }
        let target_ws = match workspace_id {
            Some(workspace_id) => Some(self.parse_workspace_id(workspace_id).ok_or_else(|| {
                (
                    "workspace_not_found",
                    format!("workspace {workspace_id} not found"),
                )
            })?),
            None => self.workspace_for_cwd(&cwd),
        };
        let created = match target_ws {
            Some(ws_idx) => self.create_rehydrate_tab(ws_idx, cwd),
            None => self
                .create_workspace_with_launch_env(cwd, false, Vec::new())
                .map(|ws_idx| (ws_idx, 0, true)),
        };
        let (ws_idx, tab_idx, new_workspace) =
            created.map_err(|err| ("tab_create_failed", err.to_string()))?;
        let root_pane = self.state.workspaces[ws_idx].tabs[tab_idx].root_pane;
        let terminal_id = self.state.workspaces[ws_idx]
            .terminal_id(root_pane)
            .cloned()
            .ok_or(("tab_create_failed", "new pane has no terminal".to_string()))?;

        let mut input = command;
        input.push('\r');
        self.terminal_runtimes
            .get(&terminal_id)
            .ok_or_else(|| "new pane has no running shell".to_string())
            .and_then(|runtime| {
                runtime
                    .try_send_bytes(Bytes::from(input))
                    .map_err(|err| err.to_string())
            })
            // Leave the shell open in the right directory so the user can retry by hand.
            .map_err(|err| ("input_failed", err))?;

        if let Some(terminal) = self.state.terminals.get_mut(&terminal_id) {
            terminal.set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
                source: session.source.clone(),
                agent: session.agent.clone(),
                session_ref: crate::agent_resume::AgentSessionRef {
                    kind: session.kind,
                    value: session.value.clone(),
                },
            });
        }
        self.state.agent_session_history.seed(
            terminal_id,
            observation,
            crate::agent_handoff::now_ms(),
        );
        if focus {
            self.state.switch_workspace_tab(ws_idx, tab_idx);
            self.state.mode = crate::app::state::Mode::Terminal;
        }
        self.state.mark_session_dirty();
        self.schedule_session_save();
        self.flush_agent_session_history();
        if new_workspace {
            self.emit_workspace_open_events(ws_idx);
        } else {
            self.emit_tab_created_events(ws_idx, tab_idx);
        }
        Ok(LaunchedSession {
            workspace_id: self.public_workspace_id(ws_idx),
            tab_id: self.public_tab_id(ws_idx, tab_idx).unwrap_or_default(),
            pane_id: self.public_pane_id(ws_idx, root_pane).unwrap_or_default(),
        })
    }

    /// Open a new tab running a shell in `cwd`. Returns (ws, tab, new_workspace).
    fn create_rehydrate_tab(
        &mut self,
        ws_idx: usize,
        cwd: PathBuf,
    ) -> std::io::Result<(usize, usize, bool)> {
        let (rows, cols) = self.state.new_pane_size(crate::ui::NewPanePlacement::Alone);
        let default_shell = self.state.default_shell.clone();
        let shell_mode = self.state.shell_mode;
        let scrollback_limit_bytes = self.state.pane_scrollback_limit_bytes;
        let host_terminal_theme = self.state.host_terminal_theme;
        let host_terminal_appearance = self.pane_host_terminal_appearance();
        let (tab_idx, terminal, runtime) = self
            .state
            .workspaces
            .get_mut(ws_idx)
            .ok_or_else(|| std::io::Error::other("workspace disappeared"))?
            .create_tab(
                rows,
                cols,
                cwd,
                scrollback_limit_bytes,
                host_terminal_theme,
                host_terminal_appearance,
                crate::pane::PaneShellConfig::new(&default_shell, shell_mode),
                Vec::new(),
            )?;
        self.terminal_runtimes.insert(terminal.id.clone(), runtime);
        self.state.terminals.insert(terminal.id.clone(), terminal);
        let root_pane = self.state.workspaces[ws_idx].tabs[tab_idx].root_pane;
        self.state.remove_alias_shadowed_by_new_pane(root_pane);
        Ok((ws_idx, tab_idx, false))
    }

    /// A workspace already working in `cwd`, preferring an exact pane match,
    /// then the workspace whose identity directory contains it.
    fn workspace_for_cwd(&self, cwd: &Path) -> Option<usize> {
        let exact = self.state.workspaces.iter().position(|ws| {
            ws.tabs.iter().any(|tab| {
                tab.panes.values().any(|pane| {
                    self.state
                        .terminals
                        .get(&pane.attached_terminal_id)
                        .is_some_and(|terminal| terminal.cwd == cwd)
                })
            })
        });
        exact.or_else(|| {
            self.state
                .workspaces
                .iter()
                .enumerate()
                .filter(|(_, ws)| cwd.starts_with(&ws.identity_cwd))
                .max_by_key(|(_, ws)| ws.identity_cwd.components().count())
                .map(|(ws_idx, _)| ws_idx)
        })
    }
}

pub(super) struct LaunchedSession {
    pub workspace_id: String,
    pub tab_id: String,
    pub pane_id: String,
}

fn history_entry_not_found(id: String, entry_id: &str) -> String {
    encode_error(
        id,
        "history_entry_not_found",
        format!("no ended agent session with id {entry_id}"),
    )
}

/// The resume argv, carrying this machine's `sync.md` `After resume` steps
/// as the agent's first message when there are any.
fn after_resume_argv(
    agent: &str,
    argv: Vec<String>,
    cwd: &std::path::Path,
    from: &str,
) -> Vec<String> {
    use crate::agent_handoff::agent_sync;
    let Some(file) = agent_sync::for_cwd(cwd).filter(|file| file.after_resume.is_some()) else {
        return argv;
    };
    let prompt = agent_sync::after_resume_prompt(&file.path, Some(from));
    match agent_sync::resume_argv_with_prompt(agent, argv.clone(), &prompt) {
        Some(argv) => argv,
        None => {
            tracing::warn!(
                agent,
                sync_file = %file.path.display(),
                "this agent's resume command cannot carry the After resume steps; skipping them"
            );
            argv
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::api::schema::{
        AgentHistoryEndReason, AgentHistoryRehydrateParams, EmptyParams, Method, Request,
    };
    use crate::app::App;
    use crate::events::AppEvent;

    fn app_with_claude_session(cwd: &std::path::Path) -> (App, crate::layout::PaneId) {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.default_shell = idle_test_shell();
        let mut workspace = crate::workspace::Workspace::test_new("history");
        workspace.identity_cwd = cwd.to_path_buf();
        let pane_id = workspace.tabs[0].root_pane;
        app.state.workspaces = vec![workspace];
        app.state.ensure_test_terminals();
        app.state.active = Some(0);
        let terminal_id = app.state.workspaces[0]
            .terminal_id(pane_id)
            .cloned()
            .unwrap();
        app.state.terminals.get_mut(&terminal_id).unwrap().cwd = cwd.to_path_buf();
        app.handle_internal_event(AppEvent::AgentSessionReported {
            pane_id,
            source: "herdr:claude".into(),
            agent_label: "claude".into(),
            seq: Some(1),
            session_ref: crate::agent_resume::AgentSessionRef::id("0b9f3c2e-session"),
            session_start_source: Some("startup".into()),
        });
        (app, pane_id)
    }

    /// A shell that stays alive and ignores input, so sending the resume
    /// command never races process exit and never runs a real agent.
    #[cfg(unix)]
    fn idle_test_shell() -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!(
            "herdr-idle-shell-{}-{}",
            std::process::id(),
            crate::agent_handoff::now_ms()
        ));
        std::fs::write(&path, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[cfg(not(unix))]
    fn idle_test_shell() -> String {
        super::super::test_support::exiting_test_command().into()
    }

    fn request(app: &mut App, method: Method) -> serde_json::Value {
        serde_json::from_str(&app.handle_api_request(Request {
            id: "t".into(),
            method,
        }))
        .unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn before_handoff_sync_waits_for_the_agent_to_report() {
        use crate::api::schema::{
            AgentHandoffSyncBeginParams, AgentHandoffSyncDoneParams, AgentHandoffSyncStatusParams,
        };
        let repo = std::env::temp_dir().join(format!(
            "herdr-sync-begin-{}-{}",
            std::process::id(),
            crate::agent_handoff::now_ms()
        ));
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join(".herdr")).unwrap();
        std::fs::write(
            repo.join(".herdr/sync.md"),
            "## Before handoff\ncommit and push\n",
        )
        .unwrap();
        let (mut app, pane_id) = app_with_claude_session(&repo);
        let pane = app.public_pane_id(0, pane_id).unwrap();
        let status = |app: &mut App, cancel: bool| {
            request(
                app,
                Method::AgentHandoffSyncStatus(AgentHandoffSyncStatusParams {
                    pane_id: pane.clone(),
                    cancel,
                }),
            )
        };
        let done = |app: &mut App, failed: Option<&str>| {
            request(
                app,
                Method::AgentHandoffSyncDone(AgentHandoffSyncDoneParams {
                    pane_id: pane.clone(),
                    failed: failed.map(str::to_owned),
                }),
            )
        };

        assert_eq!(
            done(&mut app, None)["error"]["code"],
            "no_handoff_waiting",
            "a report without a waiting steal is refused"
        );

        let begun = request(
            &mut app,
            Method::AgentHandoffSyncBegin(AgentHandoffSyncBeginParams {
                target: pane.clone(),
                to: Some("laptop".into()),
                force: false,
            }),
        );
        let result = &begun["result"];
        assert_eq!(result["pane_id"], pane.as_str(), "{begun}");
        let prompt = result["prompt"]
            .as_str()
            .expect("prompt for Before handoff");
        assert!(prompt.contains("laptop") && prompt.contains("herdr agent sync-done"));
        assert!(prompt.contains(&repo.join(".herdr/sync.md").display().to_string()));
        assert_eq!(status(&mut app, false)["result"]["state"], "pending");
        assert_eq!(
            status(&mut app, false)["result"]["agent_blocked"],
            serde_json::Value::Null
        );

        let terminal_id = app.state.workspaces[0]
            .terminal_id(pane_id)
            .unwrap()
            .clone();
        let set_state = |app: &mut App, state| {
            app.state
                .terminals
                .get_mut(terminal_id.as_str())
                .unwrap()
                .state = state;
        };
        set_state(&mut app, crate::detect::AgentState::Blocked);
        assert_eq!(status(&mut app, false)["result"]["agent_blocked"], true);
        let refused = request(
            &mut app,
            Method::AgentHandoffSyncBegin(AgentHandoffSyncBeginParams {
                target: pane.clone(),
                to: None,
                force: true,
            }),
        );
        assert_eq!(
            refused["error"]["code"], "agent_blocked",
            "never type the prompt into an open question, even with force"
        );
        set_state(&mut app, crate::detect::AgentState::Idle);

        assert_eq!(done(&mut app, Some("  "))["result"]["type"], "ok");
        let failed = status(&mut app, false);
        assert_eq!(failed["result"]["state"], "failed");
        assert_eq!(failed["result"]["message"], "the agent reported a failure");

        assert_eq!(done(&mut app, None)["result"]["type"], "ok");
        assert_eq!(status(&mut app, true)["result"]["state"], "done");
        assert_eq!(
            status(&mut app, false)["error"]["code"],
            "no_handoff_waiting",
            "cancel forgets the wait"
        );
        let _ = std::fs::remove_dir_all(repo);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn closed_pane_session_appears_in_history_and_rehydrates() {
        let cwd = std::env::temp_dir();
        let (mut app, pane_id) = app_with_claude_session(&cwd);

        let listed = request(&mut app, Method::AgentHistoryList(EmptyParams::default()));
        assert_eq!(
            listed["result"]["entries"],
            serde_json::json!([]),
            "live sessions are not history"
        );

        let terminal_id = app.state.workspaces[0]
            .terminal_id(pane_id)
            .cloned()
            .unwrap();
        app.state
            .remove_unattached_terminal_ids([terminal_id.clone()]);
        // The terminal is still attached, so nothing is recorded yet.
        assert_eq!(app.state.agent_session_history.entries().count(), 0);

        app.state.workspaces[0].tabs[0].panes.clear();
        app.state.remove_unattached_terminal_ids([terminal_id]);
        let entry = app
            .state
            .agent_session_history
            .entries()
            .next()
            .cloned()
            .expect("closed session recorded");
        assert_eq!(entry.reason, AgentHistoryEndReason::PaneClosed);
        assert_eq!(entry.session.value, "0b9f3c2e-session");
        assert_eq!(std::path::Path::new(&entry.cwd), cwd.as_path());

        let rehydrated = request(
            &mut app,
            Method::AgentHistoryRehydrate(AgentHistoryRehydrateParams {
                id: entry.id.clone(),
                workspace_id: None,
                focus: false,
            }),
        );
        assert_eq!(
            rehydrated["result"]["type"], "agent_history_rehydrated",
            "{rehydrated}"
        );
        assert_eq!(app.state.agent_session_history.entries().count(), 0);
        let new_pane = app.state.workspaces[0]
            .tabs
            .last()
            .map(|tab| tab.root_pane)
            .unwrap();
        let new_terminal = app.state.workspaces[0]
            .terminal_id(new_pane)
            .cloned()
            .unwrap();
        let seeded = app.state.terminals[&new_terminal]
            .persisted_agent_session
            .clone()
            .expect("identity seeded");
        assert_eq!(seeded.session_ref.value, "0b9f3c2e-session");

        let again = request(
            &mut app,
            Method::AgentHistoryRehydrate(AgentHistoryRehydrateParams {
                id: entry.id,
                workspace_id: None,
                focus: false,
            }),
        );
        assert_eq!(again["error"]["code"], "history_entry_not_found");
        super::super::test_support::shutdown_test_runtimes(&mut app);
    }

    #[tokio::test]
    async fn rehydrate_rejects_missing_directory() {
        let cwd = std::env::temp_dir();
        let (mut app, pane_id) = app_with_claude_session(&cwd);
        let terminal_id = app.state.workspaces[0]
            .terminal_id(pane_id)
            .cloned()
            .unwrap();
        app.state.terminals.get_mut(&terminal_id).unwrap().cwd =
            std::path::PathBuf::from("/nonexistent/herdr-history-test");
        app.state
            .observe_agent_session_terminal(&terminal_id, false);
        app.state.workspaces[0].tabs[0].panes.clear();
        app.state.remove_unattached_terminal_ids([terminal_id]);
        let id = app
            .state
            .agent_session_history
            .entries()
            .next()
            .unwrap()
            .id
            .clone();
        let response = request(
            &mut app,
            Method::AgentHistoryRehydrate(AgentHistoryRehydrateParams {
                id,
                workspace_id: None,
                focus: false,
            }),
        );
        assert_eq!(response["error"]["code"], "cwd_unavailable");
        super::super::test_support::shutdown_test_runtimes(&mut app);
    }
}
