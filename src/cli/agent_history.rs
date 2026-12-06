//! `herdr agent history|rehydrate|forget|steal` (fork feature).

use clap::{Arg, ArgAction, ArgMatches, Command};

use crate::api::client::{ApiClient, ConnectionTarget};
use crate::api::schema::{
    AgentHandoffImportParams, AgentHandoffLaunchParams, AgentHandoffPrepareParams,
    AgentHandoffReleaseParams, AgentHandoffTicket, AgentHistoryEntry, AgentHistoryRehydrateParams,
    AgentHistoryTarget, AgentSessionInfo, EmptyParams, Method, Request,
};

pub(super) const LEAVES: &[&str] = &["history", "rehydrate", "forget", "steal"];

pub(super) fn history_command() -> Command {
    Command::new("history")
        .about("List recently ended agent sessions that can be resumed")
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print the raw JSON response"),
        )
}

pub(super) fn rehydrate_command() -> Command {
    Command::new("rehydrate")
        .about("Resume an ended agent session in a new tab")
        .arg(
            Arg::new("id")
                .value_name("ID")
                .required(true)
                .help("Entry id from `herdr agent history`"),
        )
        .arg(
            Arg::new("workspace")
                .long("workspace")
                .value_name("WORKSPACE_ID")
                .help(
                    "Workspace for the new tab (default: one already in the session's directory)",
                ),
        )
        .arg(
            Arg::new("no-focus")
                .long("no-focus")
                .action(ArgAction::SetTrue)
                .help("Do not switch to the new tab"),
        )
}

pub(super) fn forget_command() -> Command {
    Command::new("forget")
        .about("Remove an ended agent session from history")
        .arg(Arg::new("id").value_name("ID").required(true))
}

pub(super) fn steal_command() -> Command {
    Command::new("steal")
        .about("Move a running agent from another machine to this one")
        .long_about(
            "Checkpoint the agent's worktree and transcript on the source machine, \
             apply them to the matching checkout here, end the source pane (killing its \
             background tasks), and resume the agent in a new tab.",
        )
        .arg(
            Arg::new("target")
                .value_name("MACHINE:AGENT")
                .required(true)
                .help("Saved machine label or id, then the agent's pane id or name (e.g. desktop:w1:p2)"),
        )
        .arg(
            Arg::new("from-socket")
                .long("from-socket")
                .value_name("PATH")
                .help("Take from a server on this machine by API socket; the target is then just AGENT"),
        )
        .arg(flag("force", "Checkpoint even if the agent is mid-turn"))
        .arg(flag("allow-dirty", "Apply even if the local checkout has uncommitted changes"))
        .arg(flag("overwrite-transcript", "Replace a newer or diverged local transcript copy"))
        .arg(flag("no-focus", "Do not switch to the new tab"))
}

fn flag(name: &'static str, help: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .action(ArgAction::SetTrue)
        .help(help)
}

pub(super) fn run(args: &[String]) -> std::io::Result<i32> {
    let Some(leaf) = args.first().map(String::as_str) else {
        return Ok(2);
    };
    let command = match leaf {
        "history" => history_command(),
        "rehydrate" => rehydrate_command(),
        "steal" => steal_command(),
        _ => forget_command(),
    }
    .bin_name(format!("herdr agent {leaf}"));
    let matches = match command.try_get_matches_from(args) {
        Ok(matches) => matches,
        Err(error) => return super::print_clap_error(&error),
    };
    match leaf {
        "history" => history(&matches),
        "rehydrate" => rehydrate(&matches),
        "steal" => steal(&matches),
        _ => forget(&matches),
    }
}

/// The server being taken from: a client plus the git URL its repo is
/// reachable at from here. The bridge must outlive every request.
struct Source {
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
fn ssh_git_url(target: &str, repo_root: &str) -> String {
    match target.strip_prefix("ssh://") {
        Some(_) => format!("{}{repo_root}", target.trim_end_matches('/')),
        None => format!("{target}:{repo_root}"),
    }
}

fn connect_source(matches: &ArgMatches) -> std::io::Result<(Source, String)> {
    let target = matches
        .get_one::<String>("target")
        .cloned()
        .unwrap_or_default();
    if let Some(socket) = matches.get_one::<String>("from-socket") {
        return Ok((
            Source {
                client: ApiClient::for_target(ConnectionTarget::SocketPath(socket.into())),
                label: socket.clone(),
                git_prefix: GitPrefix::Local,
                _bridge: None,
            },
            target,
        ));
    }
    let Some((machine, agent)) = target.split_once(':') else {
        return Err(std::io::Error::other(
            "expected MACHINE:AGENT, for example desktop:w1:p2 or desktop:reviewer",
        ));
    };
    let profiles =
        crate::client::endpoint::EndpointCatalog::load_profiles().map_err(std::io::Error::other)?;
    let profile = super::target::resolve_machine(&profiles, machine)
        .map_err(std::io::Error::other)?
        .clone();
    let bridge = crate::remote::SavedSshApiBridge::start(
        profile.id.as_str(),
        &profile.target,
        &profile.session,
        true,
        true,
    )
    .map_err(|err| {
        std::io::Error::new(err.kind(), format!("machine '{}': {err}", profile.label))
    })?;
    let client = ApiClient::for_target(ConnectionTarget::SocketPath(
        bridge.socket_path().to_owned(),
    ));
    Ok((
        Source {
            client,
            label: profile.label.clone(),
            git_prefix: GitPrefix::Ssh(profile.target.clone()),
            _bridge: Some(bridge),
        },
        agent.to_string(),
    ))
}

fn call(client: &ApiClient, id: &str, method: Method) -> std::io::Result<serde_json::Value> {
    client
        .request_value(&Request {
            id: id.into(),
            method,
        })
        .map_err(|err| std::io::Error::other(err.to_string()))
}

fn result_or_report(response: serde_json::Value, step: &str) -> Option<serde_json::Value> {
    if let Some(error) = response.get("error") {
        eprintln!(
            "steal: {step} failed: {} ({})",
            error["message"].as_str().unwrap_or("unknown error"),
            error["code"].as_str().unwrap_or("error")
        );
        return None;
    }
    Some(response["result"].clone())
}

fn steal(matches: &ArgMatches) -> std::io::Result<i32> {
    crate::platform::begin_cli_output();
    let (source, agent) = match connect_source(matches) {
        Ok(source) => source,
        Err(err) => {
            eprintln!("steal: {err}");
            return Ok(2);
        }
    };

    eprintln!("checkpointing {agent} on {}…", source.label);
    let prepared = call(
        &source.client,
        "cli:agent:steal:prepare",
        Method::AgentHandoffPrepare(AgentHandoffPrepareParams {
            target: agent,
            force: matches.get_flag("force"),
        }),
    )?;
    let Some(result) = result_or_report(prepared, "checkpoint") else {
        return Ok(1);
    };
    let ticket: AgentHandoffTicket = serde_json::from_value(result["ticket"].clone())
        .map_err(|err| std::io::Error::other(format!("bad checkpoint ticket: {err}")))?;
    eprintln!(
        "  {} on {} ({} transcript file{})",
        ticket.bundle.session.agent,
        ticket.bundle.branch.as_deref().unwrap_or("detached HEAD"),
        ticket.bundle.transcript_files.len(),
        if ticket.bundle.transcript_files.len() == 1 {
            ""
        } else {
            "s"
        }
    );

    eprintln!("applying checkpoint here…");
    let imported = super::send_request(&Request {
        id: "cli:agent:steal:import".into(),
        method: Method::AgentHandoffImport(AgentHandoffImportParams {
            source: source.git_prefix.url(&ticket.repo_root),
            ticket: ticket.clone(),
            allow_dirty: matches.get_flag("allow-dirty"),
            overwrite_transcript: matches.get_flag("overwrite-transcript"),
        }),
    })?;
    let Some(imported) = result_or_report(imported, "import") else {
        eprintln!("steal: the agent is still running on {}", source.label);
        return Ok(1);
    };
    let session: AgentSessionInfo = serde_json::from_value(imported["session"].clone())
        .map_err(|err| std::io::Error::other(format!("bad import result: {err}")))?;
    let cwd = imported["cwd"].as_str().unwrap_or_default().to_string();
    eprintln!("  {cwd}");

    eprintln!("ending the session on {}…", source.label);
    let released = call(
        &source.client,
        "cli:agent:steal:release",
        Method::AgentHandoffRelease(AgentHandoffReleaseParams {
            pane_id: ticket.pane_id.clone(),
            ref_name: ticket.ref_name.clone(),
            to: crate::platform::hostname(),
        }),
    )?;
    if result_or_report(released, "release").is_none() {
        eprintln!(
            "steal: files are applied here, but the agent may still be running on {}; \
             not launching to avoid two live copies",
            source.label
        );
        return Ok(1);
    }

    let launched = super::send_request(&Request {
        id: "cli:agent:steal:launch".into(),
        method: Method::AgentHandoffLaunch(AgentHandoffLaunchParams {
            session,
            cwd,
            workspace_id: None,
            focus: !matches.get_flag("no-focus"),
        }),
    })?;
    super::print_response(&launched)
}

fn history(matches: &ArgMatches) -> std::io::Result<i32> {
    let response = super::send_request(&Request {
        id: "cli:agent:history".into(),
        method: Method::AgentHistoryList(EmptyParams::default()),
    })?;
    if matches.get_flag("json") || response.get("error").is_some() {
        return super::print_response(&response);
    }
    let entries: Vec<AgentHistoryEntry> =
        serde_json::from_value(response["result"]["entries"].clone()).unwrap_or_default();
    crate::platform::begin_cli_output();
    if entries.is_empty() {
        println!("no ended agent sessions");
        return Ok(0);
    }
    let now = crate::agent_handoff::now_ms();
    for entry in &entries {
        let label = entry
            .title
            .as_deref()
            .or(entry.agent_name.as_deref())
            .or(entry.tab_label.as_deref())
            .unwrap_or("");
        let mut reason = serde_json::to_value(entry.reason)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default();
        if let Some(to) = &entry.moved_to {
            reason = format!("{reason} → {to}");
        }
        println!(
            "{:<18} {:>6}  {:<22} {}  {}",
            entry.id,
            format_age(now.saturating_sub(entry.ended_at_ms)),
            reason,
            entry.cwd,
            label
        );
    }
    Ok(0)
}

fn rehydrate(matches: &ArgMatches) -> std::io::Result<i32> {
    let params = AgentHistoryRehydrateParams {
        id: matches.get_one::<String>("id").cloned().unwrap_or_default(),
        workspace_id: matches.get_one::<String>("workspace").cloned(),
        focus: !matches.get_flag("no-focus"),
    };
    super::print_response(&super::send_request(&Request {
        id: "cli:agent:rehydrate".into(),
        method: Method::AgentHistoryRehydrate(params),
    })?)
}

fn forget(matches: &ArgMatches) -> std::io::Result<i32> {
    let target = AgentHistoryTarget {
        id: matches.get_one::<String>("id").cloned().unwrap_or_default(),
    };
    super::print_response(&super::send_request(&Request {
        id: "cli:agent:forget".into(),
        method: Method::AgentHistoryForget(target),
    })?)
}

fn format_age(ms: u64) -> String {
    let secs = ms / 1000;
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86_399 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_are_compact() {
        assert_eq!(format_age(5_000), "5s");
        assert_eq!(format_age(120_000), "2m");
        assert_eq!(format_age(7_200_000), "2h");
        assert_eq!(format_age(172_800_000), "2d");
    }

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

    #[test]
    fn commands_parse() {
        let m = rehydrate_command()
            .try_get_matches_from(["rehydrate", "claude-1234", "--no-focus"])
            .unwrap();
        assert_eq!(
            m.get_one::<String>("id").map(String::as_str),
            Some("claude-1234")
        );
        assert!(m.get_flag("no-focus"));
        assert!(history_command()
            .try_get_matches_from(["history", "--json"])
            .is_ok());
        assert!(forget_command().try_get_matches_from(["forget"]).is_err());
    }
}
