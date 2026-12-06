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
        let Some(plan) = crate::agent_handoff::resume_plan(&entry.session) else {
            return encode_error(
                id,
                "agent_session_not_resumable",
                format!(
                    "{} sessions from {} cannot be resumed",
                    entry.session.agent, entry.session.source
                ),
            );
        };
        let Some(command) = crate::app::agent_resume::shell_command_from_argv(&plan.argv) else {
            return encode_error(id, "agent_session_not_resumable", "empty resume command");
        };
        let cwd = PathBuf::from(&entry.cwd);
        if !cwd.is_dir() {
            return encode_error(
                id,
                "cwd_unavailable",
                format!("directory {} does not exist on this machine", entry.cwd),
            );
        }
        let target_ws = match params.workspace_id.as_deref() {
            Some(workspace_id) => match self.parse_workspace_id(workspace_id) {
                Some(ws_idx) => Some(ws_idx),
                None => {
                    return encode_error(
                        id,
                        "workspace_not_found",
                        format!("workspace {workspace_id} not found"),
                    )
                }
            },
            None => self.workspace_for_cwd(&cwd),
        };
        let created = match target_ws {
            Some(ws_idx) => self.create_rehydrate_tab(ws_idx, cwd),
            None => self
                .create_workspace_with_launch_env(cwd, false, Vec::new())
                .map(|ws_idx| (ws_idx, 0, true)),
        };
        let (ws_idx, tab_idx, new_workspace) = match created {
            Ok(created) => created,
            Err(err) => return encode_error(id, "tab_create_failed", err.to_string()),
        };
        let root_pane = self.state.workspaces[ws_idx].tabs[tab_idx].root_pane;
        let Some(terminal_id) = self.state.workspaces[ws_idx]
            .terminal_id(root_pane)
            .cloned()
        else {
            return encode_error(id, "tab_create_failed", "new pane has no terminal");
        };

        let mut input = command;
        input.push('\r');
        let sent = self
            .terminal_runtimes
            .get(&terminal_id)
            .ok_or_else(|| "new pane has no running shell".to_string())
            .and_then(|runtime| {
                runtime
                    .try_send_bytes(Bytes::from(input))
                    .map_err(|err| err.to_string())
            });
        if let Err(err) = sent {
            // Leave the shell open in the right directory so the user can retry by hand.
            return encode_error(id, "input_failed", err);
        }

        if let Some(terminal) = self.state.terminals.get_mut(&terminal_id) {
            terminal.set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
                source: entry.session.source.clone(),
                agent: entry.session.agent.clone(),
                session_ref: crate::agent_resume::AgentSessionRef {
                    kind: entry.session.kind,
                    value: entry.session.value.clone(),
                },
            });
        }
        self.state.agent_session_history.seed(
            terminal_id,
            crate::agent_handoff::history::LiveObservation {
                session: entry.session.clone(),
                cwd: PathBuf::from(&entry.cwd),
                workspace_label: entry.workspace_label.clone(),
                tab_label: entry.tab_label.clone(),
                agent_name: entry.agent_name.clone(),
                title: entry.title.clone(),
            },
            crate::agent_handoff::now_ms(),
        );
        if params.focus {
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

        let workspace_id = self.public_workspace_id(ws_idx);
        let tab_id = self.public_tab_id(ws_idx, tab_idx).unwrap_or_default();
        let pane_id = self.public_pane_id(ws_idx, root_pane).unwrap_or_default();
        encode_success(
            id,
            ResponseResult::AgentHistoryRehydrated {
                entry,
                workspace_id,
                tab_id,
                pane_id,
            },
        )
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

fn history_entry_not_found(id: String, entry_id: &str) -> String {
    encode_error(
        id,
        "history_entry_not_found",
        format!("no ended agent session with id {entry_id}"),
    )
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
