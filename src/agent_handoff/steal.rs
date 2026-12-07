//! Client-side steal orchestration shared by `herdr agent steal` and the TUI.
//!
//! Talks to the source server (a saved SSH machine through its API bridge, or
//! a local socket) and to the destination server, both over the JSON API:
//! prepare (source) → import (destination) → release (source) → launch
//! (destination). Nothing is released until the destination holds the files,
//! and nothing is launched unless the source confirmed the release.
//!
//! When the source checkout has a `sync.md` with `Before handoff` steps, the
//! source agent runs them first (see `agent_sync`); a failure or timeout
//! stops the steal before anything is checkpointed.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::api::client::{ApiClient, ConnectionTarget};
use crate::api::schema::{
    AgentHandoffImportParams, AgentHandoffLaunchParams, AgentHandoffPrepareParams,
    AgentHandoffReleaseParams, AgentHandoffSyncBeginParams, AgentHandoffSyncStatusParams,
    AgentHandoffTicket, AgentPromptParams, AgentSessionInfo, Method, Request,
};

/// Checkpoint and import run git (and possibly an SSH fetch); allow time.
const SLOW_STEP_TIMEOUT: Duration = Duration::from_secs(180);
const FAST_STEP_TIMEOUT: Duration = Duration::from_secs(30);
/// After reporting, the agent still finishes its turn before going idle.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(120);
const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Default wait for an agent's `Before handoff` steps (handoff.toml
/// `sync_timeout_secs` overrides it).
pub(crate) const DEFAULT_SYNC_TIMEOUT: Duration = Duration::from_secs(600);

pub(crate) enum StealSource {
    /// A saved machine profile id or label (`herdr machine list`).
    Machine(String),
    /// A server on this machine, by API socket path.
    Socket(PathBuf),
}

pub(crate) struct StealOptions {
    pub force: bool,
    pub allow_dirty: bool,
    pub overwrite_transcript: bool,
    pub focus: bool,
    /// How long the source agent gets for its `Before handoff` steps.
    pub sync_timeout: Duration,
}

#[derive(Debug, Clone)]
pub(crate) struct StealOutcome {
    pub agent: String,
    pub cwd: String,
    pub tab_id: String,
    pub pane_id: String,
}

#[derive(Debug)]
pub(crate) struct StealError {
    pub step: &'static str,
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for StealError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} failed: {} ({})", self.step, self.message, self.code)
    }
}

struct Connected {
    client: ApiClient,
    label: String,
    git_prefix: GitPrefix,
    _bridge: Option<crate::remote::SavedSshApiBridge>,
}

enum GitPrefix {
    Local,
    Ssh(String),
}

impl GitPrefix {
    fn url(&self, repo_root: &str) -> String {
        match self {
            Self::Local => repo_root.to_string(),
            Self::Ssh(target) => ssh_git_url(target, repo_root),
        }
    }
}

/// Git URL for `repo_root` on an SSH target in herdr's saved-machine syntax.
pub(crate) fn ssh_git_url(target: &str, repo_root: &str) -> String {
    match target.strip_prefix("ssh://") {
        Some(_) => format!("{}{repo_root}", target.trim_end_matches('/')),
        None => format!("{target}:{repo_root}"),
    }
}

fn connect(source: &StealSource) -> Result<Connected, StealError> {
    let fail = |message: String| StealError {
        step: "connect",
        code: "source_unavailable".into(),
        message,
    };
    match source {
        StealSource::Socket(path) => Ok(Connected {
            client: ApiClient::for_target(ConnectionTarget::SocketPath(path.clone())),
            label: path.display().to_string(),
            git_prefix: GitPrefix::Local,
            _bridge: None,
        }),
        StealSource::Machine(selector) => {
            let profiles = crate::client::endpoint::EndpointCatalog::load_profiles()
                .map_err(|err| fail(err.to_string()))?;
            let profile = find_machine(&profiles, selector).map_err(fail)?;
            let bridge = crate::remote::SavedSshApiBridge::start(
                profile.id.as_str(),
                &profile.target,
                &profile.session,
                true,
                true,
            )
            .map_err(|err| fail(format!("machine '{}': {err}", profile.label)))?;
            Ok(Connected {
                client: ApiClient::for_target(ConnectionTarget::SocketPath(
                    bridge.socket_path().to_owned(),
                )),
                label: profile.label.clone(),
                git_prefix: GitPrefix::Ssh(profile.target.clone()),
                _bridge: Some(bridge),
            })
        }
    }
}

fn find_machine<'a>(
    profiles: &'a [crate::client::endpoint::SavedSshEndpoint],
    selector: &str,
) -> Result<&'a crate::client::endpoint::SavedSshEndpoint, String> {
    let mut by_label = profiles.iter().filter(|profile| profile.label == selector);
    let profile = profiles
        .iter()
        .find(|profile| profile.id.as_str() == selector)
        .or_else(|| by_label.next())
        .ok_or_else(|| format!("unknown machine '{selector}'; use `herdr machine list`"))?;
    if !profile.enabled {
        return Err(format!("machine '{selector}' is disabled"));
    }
    Ok(profile)
}

fn call(
    client: &ApiClient,
    step: &'static str,
    method: Method,
    timeout: Duration,
) -> Result<serde_json::Value, StealError> {
    let request = Request {
        id: format!("handoff:steal:{step}"),
        method,
    };
    let response = client
        .request_value_with_timeout(&request, timeout)
        .map_err(|err| StealError {
            step,
            code: "request_failed".into(),
            message: err.to_string(),
        })?;
    if let Some(error) = response.get("error") {
        return Err(StealError {
            step,
            code: error["code"].as_str().unwrap_or("error").to_string(),
            message: error["message"]
                .as_str()
                .unwrap_or("unknown error")
                .to_string(),
        });
    }
    Ok(response["result"].clone())
}

fn decode<T: serde::de::DeserializeOwned>(
    value: serde_json::Value,
    step: &'static str,
) -> Result<T, StealError> {
    serde_json::from_value(value).map_err(|err| StealError {
        step,
        code: "bad_response".into(),
        message: err.to_string(),
    })
}

/// Move `agent` from `source` to the server behind `destination`.
pub(crate) fn steal(
    source: &StealSource,
    agent: &str,
    destination: &ApiClient,
    options: &StealOptions,
    progress: &mut dyn FnMut(&str),
) -> Result<StealOutcome, StealError> {
    let source = connect(source)?;

    let synced_pane = agent_sync(&source, agent, options, progress)?;
    progress(&format!("checkpointing {agent} on {}", source.label));
    let target = synced_pane.clone().unwrap_or_else(|| agent.to_string());
    let settle_deadline = Instant::now() + SETTLE_TIMEOUT;
    let prepared = loop {
        let result = call(
            &source.client,
            "checkpoint",
            Method::AgentHandoffPrepare(AgentHandoffPrepareParams {
                target: target.clone(),
                force: options.force,
            }),
            SLOW_STEP_TIMEOUT,
        );
        match result {
            // The agent reported from inside its turn; let the turn end.
            Err(err)
                if err.code == "agent_busy"
                    && synced_pane.is_some()
                    && Instant::now() < settle_deadline =>
            {
                std::thread::sleep(POLL_INTERVAL);
            }
            other => break other?,
        }
    };
    let ticket: AgentHandoffTicket = decode(prepared["ticket"].clone(), "checkpoint")?;
    let files = ticket.bundle.transcript_files.len();
    progress(&format!(
        "{} on {} ({files} transcript file{})",
        ticket.bundle.session.agent,
        ticket.bundle.branch.as_deref().unwrap_or("detached HEAD"),
        if files == 1 { "" } else { "s" }
    ));

    progress("applying checkpoint here");
    let imported = call(
        destination,
        "import",
        Method::AgentHandoffImport(AgentHandoffImportParams {
            source: source.git_prefix.url(&ticket.repo_root),
            ticket: ticket.clone(),
            allow_dirty: options.allow_dirty,
            overwrite_transcript: options.overwrite_transcript,
        }),
        SLOW_STEP_TIMEOUT,
    )?;
    let session: AgentSessionInfo = decode(imported["session"].clone(), "import")?;
    let cwd = imported["cwd"].as_str().unwrap_or_default().to_string();

    progress(&format!("ending the session on {}", source.label));
    call(
        &source.client,
        "release",
        Method::AgentHandoffRelease(AgentHandoffReleaseParams {
            pane_id: ticket.pane_id.clone(),
            ref_name: ticket.ref_name.clone(),
            to: super::machine_name(),
        }),
        FAST_STEP_TIMEOUT,
    )?;

    progress("resuming here");
    let from = ticket.bundle.machine.clone().unwrap_or(source.label);
    launch(destination, session, cwd, options, from)
}

/// Run the source checkout's `sync.md` `Before handoff` steps through the
/// agent. Returns the agent's pane id when it synced, `None` when there was
/// nothing to run.
fn agent_sync(
    source: &Connected,
    agent: &str,
    options: &StealOptions,
    progress: &mut dyn FnMut(&str),
) -> Result<Option<String>, StealError> {
    // Errors here (no such agent, busy) read as the checkpoint step's.
    let begun = call(
        &source.client,
        "checkpoint",
        Method::AgentHandoffSyncBegin(AgentHandoffSyncBeginParams {
            target: agent.to_string(),
            to: super::machine_name(),
            force: options.force,
        }),
        FAST_STEP_TIMEOUT,
    )?;
    let Some(prompt) = begun["prompt"].as_str() else {
        if let Some(file) = begun["sync_file"].as_str() {
            progress(&format!(
                "{file} has no \"Before handoff\" steps; moving the transcript only"
            ));
        }
        return Ok(None);
    };
    let pane_id = begun["pane_id"].as_str().unwrap_or(agent).to_string();
    progress(&format!(
        "asking {agent} on {} to run its \"Before handoff\" steps ({})",
        source.label,
        begun["sync_file"].as_str().unwrap_or("sync.md")
    ));
    call(
        &source.client,
        "sync",
        Method::AgentPrompt(AgentPromptParams {
            target: pane_id.clone(),
            text: prompt.to_string(),
            wait: None,
        }),
        FAST_STEP_TIMEOUT,
    )?;
    let status = |cancel: bool| {
        call(
            &source.client,
            "sync",
            Method::AgentHandoffSyncStatus(AgentHandoffSyncStatusParams {
                pane_id: pane_id.clone(),
                cancel,
            }),
            FAST_STEP_TIMEOUT,
        )
    };
    let deadline = Instant::now() + options.sync_timeout;
    let mut told_blocked = false;
    loop {
        std::thread::sleep(POLL_INTERVAL);
        let current = status(false)?;
        let blocked = current["agent_blocked"].as_bool().unwrap_or(false);
        if blocked != told_blocked {
            told_blocked = blocked;
            progress(&if blocked {
                format!(
                    "{agent} on {} is waiting for an answer (likely a permission prompt); \
                     respond there and the handoff continues",
                    source.label
                )
            } else {
                "answered; waiting for the agent to finish its steps".to_string()
            });
        }
        match current["state"].as_str() {
            Some("done") => {
                progress("the agent finished syncing");
                return Ok(Some(pane_id));
            }
            Some("failed") => {
                return Err(StealError {
                    step: "sync",
                    code: "sync_failed".into(),
                    message: current["message"]
                        .as_str()
                        .unwrap_or("the agent reported a failure")
                        .to_string(),
                })
            }
            _ if Instant::now() >= deadline => {
                // Refuse a late report, so it cannot be mistaken for the next steal's.
                let _ = status(true);
                return Err(StealError {
                    step: "sync",
                    code: "sync_timeout".into(),
                    message: format!(
                        "the agent did not run `herdr agent sync-done` within {}s",
                        options.sync_timeout.as_secs()
                    ),
                });
            }
            _ => {}
        }
    }
}

/// Resume a checkpoint found in the mirror (its machine may be asleep, so
/// there is nothing to release): import it here, then launch.
pub(crate) fn pickup(
    checkpoint: &super::mirror::MirroredCheckpoint,
    mirror_url: &str,
    destination: &ApiClient,
    options: &StealOptions,
    progress: &mut dyn FnMut(&str),
) -> Result<StealOutcome, StealError> {
    let ticket = AgentHandoffTicket {
        pane_id: String::new(),
        ref_name: checkpoint.ref_name.clone(),
        meta_commit: checkpoint.meta_commit.clone(),
        repo_root: checkpoint.bundle.source_repo_root.clone(),
        bundle: checkpoint.bundle.clone(),
    };
    progress("applying checkpoint here");
    let imported = call(
        destination,
        "import",
        Method::AgentHandoffImport(AgentHandoffImportParams {
            source: mirror_url.to_string(),
            ticket,
            allow_dirty: options.allow_dirty,
            overwrite_transcript: options.overwrite_transcript,
        }),
        SLOW_STEP_TIMEOUT,
    )?;
    let session: AgentSessionInfo = decode(imported["session"].clone(), "import")?;
    let cwd = imported["cwd"].as_str().unwrap_or_default().to_string();
    let repo_root = imported["repo_root"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    progress("resuming here");
    let from = checkpoint
        .bundle
        .machine
        .clone()
        .unwrap_or_else(|| "another machine".into());
    let outcome = launch(destination, session, cwd, options, from)?;
    // The source may still be running this session when it wakes; the claim
    // lets it notice and ask its user what to do.
    let claim = super::mirror::Claim {
        machine: super::machine_name().unwrap_or_else(|| "another machine".into()),
        from_machine: checkpoint.bundle.machine.clone(),
        from_generation: checkpoint.bundle.generation,
        taken_at_ms: super::now_ms(),
    };
    let key = checkpoint
        .ref_name
        .strip_prefix(super::checkpoint::REF_PREFIX)
        .unwrap_or(&checkpoint.ref_name);
    if let Err(err) =
        super::mirror::push_claim(std::path::Path::new(&repo_root), mirror_url, key, &claim)
    {
        progress(&format!(
            "warning: could not record the pickup in the mirror ({err}); the source will not be warned when it wakes"
        ));
    }
    Ok(outcome)
}

fn launch(
    destination: &ApiClient,
    session: AgentSessionInfo,
    cwd: String,
    options: &StealOptions,
    from_machine: String,
) -> Result<StealOutcome, StealError> {
    let agent = session.agent.clone();
    let launched = call(
        destination,
        "launch",
        Method::AgentHandoffLaunch(AgentHandoffLaunchParams {
            session,
            cwd: cwd.clone(),
            workspace_id: None,
            focus: options.focus,
            from_machine: Some(from_machine),
        }),
        FAST_STEP_TIMEOUT,
    )?;
    let field = |name: &str| launched[name].as_str().unwrap_or_default().to_string();
    Ok(StealOutcome {
        agent,
        cwd,
        tab_id: field("tab_id"),
        pane_id: field("pane_id"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_git_urls_follow_target_syntax() {
        assert_eq!(
            ssh_git_url("desktop", "/home/me/app"),
            "desktop:/home/me/app"
        );
        assert_eq!(ssh_git_url("me@box", "/srv/app"), "me@box:/srv/app");
        assert_eq!(
            ssh_git_url("ssh://me@box:2222", "/srv/app"),
            "ssh://me@box:2222/srv/app"
        );
        assert_eq!(
            ssh_git_url("ssh://me@box:2222/", "/srv/app"),
            "ssh://me@box:2222/srv/app"
        );
    }
}
