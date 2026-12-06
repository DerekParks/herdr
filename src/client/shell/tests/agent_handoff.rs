//! Fork: "resume agent" picker and "Take agent here" menu gating.

use super::*;

fn history_entry(id: &str, title: &str) -> crate::api::schema::AgentHistoryEntry {
    crate::api::schema::AgentHistoryEntry {
        id: id.into(),
        session: crate::api::schema::AgentSessionInfo {
            source: "herdr:claude".into(),
            agent: "claude".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Id,
            value: format!("{id}-session"),
        },
        cwd: format!("/work/{id}"),
        workspace_label: None,
        tab_label: None,
        agent_name: None,
        title: Some(title.into()),
        started_at_ms: 0,
        ended_at_ms: crate::agent_handoff::now_ms().saturating_sub(120_000),
        reason: crate::api::schema::AgentHistoryEndReason::HandedOff,
        moved_to: Some("laptop".into()),
    }
}

fn screen_text(state: &mut ClientShellState) -> String {
    let frame = state.compose(106, 30).expect("frame");
    frame
        .cells
        .chunks(frame.width as usize)
        .map(|row| {
            row.iter()
                .map(|cell| cell.symbol.as_str())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn open_resume_picker(state: &mut ClientShellState) -> String {
    let index = global_menu::global_menu_items(state.snapshot.as_deref().expect("snapshot"))
        .iter()
        .position(|(_, action)| *action == global_menu::ClientGlobalMenuAction::ResumeAgent)
        .expect("resume agent menu item");
    state.toggle_global_menu();
    let mut outcome = ClientShellInput::default();
    state.activate_global_menu_item(index, &mut outcome);
    let [ClientShellAction::Endpoint { request, .. }] = &outcome.actions[..] else {
        panic!("resume agent should list history through the endpoint API");
    };
    assert!(matches!(
        request.method,
        crate::api::schema::Method::AgentHistoryList(_)
    ));
    request.id.clone()
}

#[test]
fn resume_agent_picker_lists_history_and_rehydrates_the_selection() {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    state.set_snapshot(Box::new(snapshot()));
    state.set_pane_surface(surface());
    let request_id = open_resume_picker(&mut state);
    state.handle_endpoint_result(
        "boot-1",
        &request_id,
        Ok(crate::api::schema::ResponseResult::AgentHistory {
            entries: vec![
                history_entry("claude-aaaa", "fix flaky test"),
                history_entry("claude-bbbb", "write docs"),
            ],
        }),
    );
    let text = screen_text(&mut state);
    assert!(text.contains("resume agent"));
    assert!(text.contains("claude · fix flaky test"));
    assert!(text.contains("moved to laptop · 2m ago"));
    assert!(text.contains("2 sessions"));

    let submit = state.handle_input_bytes(b"\x1b[B\r");
    let [ClientShellAction::Endpoint { request, .. }] = &submit.actions[..] else {
        panic!("picker should rehydrate through the endpoint API");
    };
    assert!(matches!(
        &request.method,
        crate::api::schema::Method::AgentHistoryRehydrate(params)
            if params.id == "claude-bbbb" && params.workspace_id.is_none() && !params.focus
    ));

    let request_id = request.id.clone();
    let (_, actions) = state.handle_endpoint_result(
        "boot-1",
        &request_id,
        Err(ClientShellEndpointError {
            code: Some("cwd_unavailable".into()),
            message: "directory /work/claude-bbbb does not exist on this machine".into(),
        }),
    );
    assert!(actions.is_empty());
    let Some(ClientShellOverlay::WorktreeOpen(open)) = &state.overlay else {
        panic!("a failed resume keeps the picker open");
    };
    assert!(!open.opening);
    assert!(open
        .error
        .as_deref()
        .is_some_and(|e| e.contains("does not exist")));

    let retry = state.handle_input_bytes(b"\r");
    let [ClientShellAction::Endpoint { request, .. }] = &retry.actions[..] else {
        panic!("retry should rehydrate again");
    };
    let request_id = request.id.clone();
    let (_, actions) = state.handle_endpoint_result(
        "boot-1",
        &request_id,
        Ok(crate::api::schema::ResponseResult::AgentHistoryRehydrated {
            entry: history_entry("claude-bbbb", "write docs"),
            workspace_id: "w1".into(),
            tab_id: "w1:t3".into(),
            pane_id: "w1:p7".into(),
        }),
    );
    assert!(state.overlay.is_none());
    let [ClientShellAction::Endpoint { request, .. }] = &actions[..] else {
        panic!("a resumed session's tab is focused");
    };
    assert!(matches!(
        &request.method,
        crate::api::schema::Method::TabFocus(target) if target.tab_id == "w1:t3"
    ));
}

#[test]
fn resume_agent_with_empty_history_reports_instead_of_opening() {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    state.set_snapshot(Box::new(snapshot()));
    state.set_pane_surface(surface());
    let request_id = open_resume_picker(&mut state);
    let (_, actions) = state.handle_endpoint_result(
        "boot-1",
        &request_id,
        Ok(crate::api::schema::ResponseResult::AgentHistory {
            entries: Vec::new(),
        }),
    );
    let [ClientShellAction::Endpoint { request, .. }] = &actions[..] else {
        panic!("mirror listing");
    };
    let request_id = request.id.clone();
    state.handle_endpoint_result(
        "boot-1",
        &request_id,
        Err(ClientShellEndpointError {
            code: Some("mirror_not_configured".into()),
            message: "no handoff mirror configured".into(),
        }),
    );
    assert!(state.overlay.is_none());
}

#[test]
fn take_agent_here_needs_a_remote_agent_pane_and_a_local_client() {
    use super::super::context_menu::take_agent_source;
    let remote = ClientEndpointId::Ssh(crate::client::endpoint::ProfileId::generate());
    let profile = match &remote {
        ClientEndpointId::Ssh(profile) => profile.as_str().to_string(),
        ClientEndpointId::Local => unreachable!(),
    };
    assert_eq!(
        take_agent_source(&remote, "desktop", true, true),
        Some((profile, "desktop".to_string()))
    );
    assert_eq!(take_agent_source(&remote, "desktop", false, true), None);
    assert_eq!(take_agent_source(&remote, "desktop", true, false), None);
    assert_eq!(
        take_agent_source(&ClientEndpointId::Local, "local", true, true),
        None
    );
}

fn conflict(key: &str) -> crate::api::schema::AgentHandoffConflict {
    crate::api::schema::AgentHandoffConflict {
        key: key.into(),
        pane_id: "w1:p1".into(),
        agent: "claude".into(),
        cwd: "/work/app".into(),
        claimed_by: "laptop".into(),
        claimed_at_ms: 1,
        frozen: true,
    }
}

#[test]
fn handoff_conflict_prompts_and_resolves_then_checks_for_more() {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    state.set_snapshot(Box::new(snapshot()));
    state.set_pane_surface(surface());
    state.compose(106, 30);
    let mut poll = ClientShellInput::default();
    state.request_handoff_conflicts(&mut poll);
    let [ClientShellAction::Endpoint { request, .. }] = &poll.actions[..] else {
        panic!("conflicts are polled through the endpoint API");
    };
    assert!(matches!(
        &request.method,
        crate::api::schema::Method::AgentHandoffConflicts(params) if !params.check
    ));
    let request_id = request.id.clone();
    state.handle_endpoint_result(
        "boot-1",
        &request_id,
        Ok(crate::api::schema::ResponseResult::AgentHandoffConflicts {
            conflicts: vec![conflict("claude-aaaa")],
        }),
    );
    let text = screen_text(&mut state);
    assert!(text.contains("claude was picked up by laptop"), "{text}");
    assert!(text.contains("End here"));
    assert!(text.contains("Keep running here"));

    // A prompt is never stacked over another modal.
    let mut again = ClientShellInput::default();
    state.request_handoff_conflicts(&mut again);
    assert!(again.actions.is_empty());

    let keep = state.handle_input_bytes(b"\x1b[B\r");
    let [ClientShellAction::Endpoint { request, .. }] = &keep.actions[..] else {
        panic!("choosing resolves through the endpoint API");
    };
    assert!(matches!(
        &request.method,
        crate::api::schema::Method::AgentHandoffResolve(params)
            if params.key == "claude-aaaa"
                && params.action == crate::api::schema::AgentHandoffResolution::Keep
    ));
    let request_id = request.id.clone();
    let (_, actions) = state.handle_endpoint_result(
        "boot-1",
        &request_id,
        Ok(crate::api::schema::ResponseResult::Ok {}),
    );
    assert!(state.overlay.is_none());
    let [ClientShellAction::Endpoint { request, .. }] = &actions[..] else {
        panic!("resolving checks for further conflicts");
    };
    assert!(matches!(
        request.method,
        crate::api::schema::Method::AgentHandoffConflicts(_)
    ));
}

#[test]
fn no_conflicts_means_no_prompt() {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    state.set_snapshot(Box::new(snapshot()));
    state.set_pane_surface(surface());
    let mut poll = ClientShellInput::default();
    state.request_handoff_conflicts(&mut poll);
    let [ClientShellAction::Endpoint { request, .. }] = &poll.actions[..] else {
        panic!("poll");
    };
    let request_id = request.id.clone();
    state.handle_endpoint_result(
        "boot-1",
        &request_id,
        Ok(crate::api::schema::ResponseResult::AgentHandoffConflicts {
            conflicts: Vec::new(),
        }),
    );
    assert!(state.overlay.is_none());
}

#[test]
fn resume_picker_appends_mirrored_sessions_and_picks_them_up() {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    state.set_snapshot(Box::new(snapshot()));
    state.set_pane_surface(surface());
    let request_id = open_resume_picker(&mut state);
    let (_, actions) = state.handle_endpoint_result(
        "boot-1",
        &request_id,
        Ok(crate::api::schema::ResponseResult::AgentHistory {
            entries: Vec::new(),
        }),
    );
    assert!(
        state.overlay.is_none(),
        "empty history waits for the mirror"
    );
    let [ClientShellAction::Endpoint { request, .. }] = &actions[..] else {
        panic!("history is followed by a mirror listing");
    };
    assert!(matches!(
        request.method,
        crate::api::schema::Method::AgentHandoffMirrorList(_)
    ));
    let request_id = request.id.clone();
    state.handle_endpoint_result(
        "boot-1",
        &request_id,
        Ok(crate::api::schema::ResponseResult::AgentHandoffMirror {
            entries: vec![crate::api::schema::AgentHandoffMirrorEntry {
                key: "claude-cccc".into(),
                agent: "claude".into(),
                machine: Some("desktop".into()),
                created_at_ms: crate::agent_handoff::now_ms().saturating_sub(300_000),
                source_cwd: "/home/me/projects/app".into(),
                repo_root: "/home/me/projects/app".into(),
            }],
        }),
    );
    let text = screen_text(&mut state);
    assert!(text.contains("claude · from desktop"), "{text}");
    assert!(text.contains("desktop · 5m ago"));

    let pick = state.handle_input_bytes(b"\r");
    let [ClientShellAction::Endpoint { request, .. }] = &pick.actions[..] else {
        panic!("a mirrored session is picked up through the endpoint API");
    };
    assert!(matches!(
        &request.method,
        crate::api::schema::Method::AgentHandoffPickup(params)
            if params.key == "claude-cccc" && params.repo_root == "/home/me/projects/app" && !params.focus
    ));
    let request_id = request.id.clone();
    let (_, actions) = state.handle_endpoint_result(
        "boot-1",
        &request_id,
        Ok(crate::api::schema::ResponseResult::AgentHandoffLaunched {
            workspace_id: "w1".into(),
            tab_id: "w1:t9".into(),
            pane_id: "w1:p9".into(),
        }),
    );
    assert!(state.overlay.is_none());
    assert!(matches!(
        &actions[..],
        [ClientShellAction::Endpoint { request, .. }]
            if matches!(&request.method, crate::api::schema::Method::TabFocus(t) if t.tab_id == "w1:t9")
    ));
}
