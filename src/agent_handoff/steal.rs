//! Client-side steal orchestration shared by `herdr agent steal` and the TUI.
//!
//! Talks to the source server (a saved SSH machine through its API bridge, or
//! a local socket) and to the destination server, both over the JSON API:
//! prepare (source) → import (destination) → release (source) → launch
//! (destination). Nothing is released until the destination holds the files,
//! and nothing is launched unless the source confirmed the release.

use std::path::PathBuf;
use std::time::Duration;

use crate::api::client::{ApiClient, ConnectionTarget};
use crate::api::schema::{
    AgentHandoffImportParams, AgentHandoffLaunchParams, AgentHandoffPrepareParams,
    AgentHandoffReleaseParams, AgentHandoffTicket, AgentSessionInfo, Method, Request,
};

/// Checkpoint and import run git (and possibly an SSH fetch); allow time.
const SLOW_STEP_TIMEOUT: Duration = Duration::from_secs(180);
const FAST_STEP_TIMEOUT: Duration = Duration::from_secs(30);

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

    progress(&format!("checkpointing {agent} on {}", source.label));
    let prepared = call(
        &source.client,
        "checkpoint",
        Method::AgentHandoffPrepare(AgentHandoffPrepareParams {
            target: agent.to_string(),
            force: options.force,
        }),
        SLOW_STEP_TIMEOUT,
    )?;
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
    launch(destination, session, cwd, options)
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
    let outcome = launch(destination, session, cwd, options)?;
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
