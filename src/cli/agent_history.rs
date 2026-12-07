//! `herdr agent history|rehydrate|forget|steal` (fork feature).

use clap::{Arg, ArgAction, ArgMatches, Command};

use crate::api::schema::{
    AgentHistoryEntry, AgentHistoryRehydrateParams, AgentHistoryTarget, EmptyParams, Method,
    Request,
};

pub(super) const LEAVES: &[&str] = &[
    "history",
    "rehydrate",
    "forget",
    "steal",
    "pickup",
    "sync",
    "conflicts",
    "resolve",
    "sync-done",
    "handoff-check",
];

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
        .arg(
            Arg::new("sync-timeout")
                .long("sync-timeout")
                .value_name("SECS")
                .value_parser(clap::value_parser!(u64))
                .help("How long the source agent gets for its sync.md \"Before handoff\" steps (default: handoff.toml sync_timeout_secs, else 600)"),
        )
}

pub(super) fn sync_done_command() -> Command {
    Command::new("sync-done")
        .about("Report that this agent finished its sync.md \"Before handoff\" steps")
        .long_about(
            "Run by an agent when herdr asks it to follow the \"Before handoff\" steps in \
             sync.md during a steal. Without --failed the steal continues; with --failed it \
             stops and the agent keeps running on this machine.",
        )
        .arg(
            Arg::new("failed")
                .long("failed")
                .value_name("REASON")
                .help("The steps could not be completed; stop the steal"),
        )
        .arg(
            Arg::new("pane")
                .long("pane")
                .value_name("PANE_ID")
                .help("Pane the agent runs in (default: $HERDR_PANE_ID)"),
        )
}

pub(super) fn pickup_command() -> Command {
    Command::new("pickup")
        .about("Resume an agent checkpointed to the handoff mirror by another machine")
        .long_about(
            "Lists the checkpoints in the handoff mirror (handoff.toml `remote`) for the \
             repository in the current directory. With an ID (or --latest), applies that \
             checkpoint to this checkout and resumes the agent here. Use it when the \
             source machine is asleep; when it is awake, `herdr agent steal` also ends \
             the source copy.",
        )
        .arg(
            Arg::new("id")
                .value_name("ID")
                .help("Checkpoint id from the listing"),
        )
        .arg(flag("latest", "Pick the newest checkpoint"))
        .arg(
            Arg::new("repo")
                .long("repo")
                .value_name("PATH")
                .help("Repository checkout to use instead of the current directory"),
        )
        .arg(flag(
            "allow-dirty",
            "Apply even if the local checkout has uncommitted changes",
        ))
        .arg(flag(
            "overwrite-transcript",
            "Replace a newer or diverged local transcript copy",
        ))
        .arg(flag("no-focus", "Do not switch to the new tab"))
}

pub(super) fn conflicts_command() -> Command {
    Command::new("conflicts")
        .about("List sessions here that another machine picked up while this one slept")
        .arg(flag(
            "check",
            "Check the handoff mirror for new pickups first",
        ))
        .arg(flag("json", "Print the raw JSON response"))
}

pub(super) fn resolve_command() -> Command {
    Command::new("resolve")
        .about("Resolve a handoff conflict: end the session here, or keep both copies")
        .arg(Arg::new("key").value_name("ID").required(true))
        .arg(
            Arg::new("action")
                .value_name("ACTION")
                .required(true)
                .value_parser(["end", "keep"])
                .help("end: close it here (the other machine keeps it); keep: unfreeze and keep running here too"),
        )
}

pub(super) fn sync_command() -> Command {
    Command::new("sync").about("Checkpoint every live agent now and push to the handoff mirror")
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
        "pickup" => pickup_command(),
        "sync" => sync_command(),
        "conflicts" => conflicts_command(),
        "resolve" => resolve_command(),
        "sync-done" => sync_done_command(),
        "handoff-check" => super::handoff_check::handoff_check_command(),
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
        "pickup" => pickup(&matches),
        "sync" => sync(),
        "conflicts" => conflicts(&matches),
        "resolve" => resolve(&matches),
        "sync-done" => sync_done(&matches),
        "handoff-check" => super::handoff_check::handoff_check(&matches),
        _ => forget(&matches),
    }
}

fn steal(matches: &ArgMatches) -> std::io::Result<i32> {
    use crate::agent_handoff::steal::{steal, StealOptions, StealSource};
    crate::platform::begin_cli_output();
    let target = matches
        .get_one::<String>("target")
        .cloned()
        .unwrap_or_default();
    let (source, agent) = match matches.get_one::<String>("from-socket") {
        Some(socket) => (StealSource::Socket(socket.into()), target),
        None => {
            match target.split_once(':') {
                Some((machine, agent)) => (StealSource::Machine(machine.into()), agent.to_string()),
                None => {
                    eprintln!("steal: expected MACHINE:AGENT, for example desktop:w1:p2 or desktop:reviewer");
                    return Ok(2);
                }
            }
        }
    };
    let destination = super::target::api_client()?;
    let options = StealOptions {
        force: matches.get_flag("force"),
        allow_dirty: matches.get_flag("allow-dirty"),
        overwrite_transcript: matches.get_flag("overwrite-transcript"),
        focus: !matches.get_flag("no-focus"),
        sync_timeout: matches
            .get_one::<u64>("sync-timeout")
            .map(|secs| std::time::Duration::from_secs(*secs))
            .unwrap_or_else(|| crate::agent_handoff::mirror::HandoffConfig::load().sync_timeout()),
    };
    match steal(&source, &agent, &destination, &options, &mut |step| {
        eprintln!("{step}…")
    }) {
        Ok(outcome) => {
            println!(
                "{} resumed in {} (pane {})",
                outcome.agent, outcome.cwd, outcome.pane_id
            );
            Ok(0)
        }
        Err(err) => {
            eprintln!("steal: {err}");
            if err.step == "import" {
                eprintln!("steal: the agent is still running on the source");
            } else if err.step == "release" {
                eprintln!(
                    "steal: files are applied here, but the agent may still be running on the \
                     source; not launching to avoid two live copies"
                );
            }
            Ok(1)
        }
    }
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

fn conflicts(matches: &ArgMatches) -> std::io::Result<i32> {
    let response = super::send_request(&Request {
        id: "cli:agent:conflicts".into(),
        method: Method::AgentHandoffConflicts(crate::api::schema::AgentHandoffConflictsParams {
            check: matches.get_flag("check"),
        }),
    })?;
    if matches.get_flag("json") || response.get("error").is_some() {
        return super::print_response(&response);
    }
    let conflicts = response["result"]["conflicts"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if conflicts.is_empty() {
        println!("no handoff conflicts");
        return Ok(0);
    }
    for conflict in conflicts {
        println!(
            "{:<18} {:<8} picked up by {:<12} {}{}",
            conflict["key"].as_str().unwrap_or_default(),
            conflict["pane_id"].as_str().unwrap_or_default(),
            conflict["claimed_by"].as_str().unwrap_or_default(),
            conflict["cwd"].as_str().unwrap_or_default(),
            if conflict["frozen"].as_bool() == Some(true) {
                "  (frozen)"
            } else {
                ""
            }
        );
    }
    println!("resolve with `herdr agent resolve <ID> end|keep`");
    Ok(0)
}

fn resolve(matches: &ArgMatches) -> std::io::Result<i32> {
    use crate::api::schema::{AgentHandoffResolution, AgentHandoffResolveParams};
    let action = match matches.get_one::<String>("action").map(String::as_str) {
        Some("keep") => AgentHandoffResolution::Keep,
        _ => AgentHandoffResolution::End,
    };
    super::print_response(&super::send_request(&Request {
        id: "cli:agent:resolve".into(),
        method: Method::AgentHandoffResolve(AgentHandoffResolveParams {
            key: matches
                .get_one::<String>("key")
                .cloned()
                .unwrap_or_default(),
            action,
        }),
    })?)
}

fn sync_done(matches: &ArgMatches) -> std::io::Result<i32> {
    let Some(pane_id) = matches
        .get_one::<String>("pane")
        .cloned()
        .or_else(super::target::caller_pane_id)
    else {
        eprintln!("sync-done: not inside a herdr pane; pass --pane");
        return Ok(2);
    };
    super::print_response(&super::send_request(&Request {
        id: "cli:agent:sync-done".into(),
        method: Method::AgentHandoffSyncDone(crate::api::schema::AgentHandoffSyncDoneParams {
            pane_id,
            failed: matches.get_one::<String>("failed").cloned(),
        }),
    })?)
}

fn sync() -> std::io::Result<i32> {
    let response = super::send_request(&Request {
        id: "cli:agent:sync".into(),
        method: Method::AgentHandoffSync(EmptyParams::default()),
    })?;
    if response.get("error").is_some() {
        return super::print_response(&response);
    }
    let result = &response["result"];
    println!(
        "checkpointed {} session(s)",
        result["checkpoints"].as_u64().unwrap_or(0)
    );
    for url in result["pushed"].as_array().into_iter().flatten() {
        println!("pushed {}", url.as_str().unwrap_or_default());
    }
    let errors: Vec<_> = result["errors"].as_array().into_iter().flatten().collect();
    for error in &errors {
        eprintln!("error: {}", error.as_str().unwrap_or_default());
    }
    Ok(i32::from(!errors.is_empty()))
}

fn pickup(matches: &ArgMatches) -> std::io::Result<i32> {
    use crate::agent_handoff::mirror::{fetch_checkpoints, HandoffConfig};
    use crate::agent_handoff::steal::{pickup, StealOptions};
    crate::platform::begin_cli_output();
    let config = HandoffConfig::load();
    let Some(remote) = config.remote.as_deref() else {
        eprintln!(
            "pickup: no handoff mirror configured; set `remote` in {}",
            HandoffConfig::path().display()
        );
        return Ok(2);
    };
    let repo = match matches.get_one::<String>("repo") {
        Some(path) => std::path::PathBuf::from(path),
        None => std::env::current_dir()?,
    };
    let (url, found) = match fetch_checkpoints(remote, &repo) {
        Ok(found) => found,
        Err(err) => {
            eprintln!("pickup: {err}");
            return Ok(1);
        }
    };
    let key_of = |ref_name: &str| {
        ref_name
            .strip_prefix(crate::agent_handoff::checkpoint::REF_PREFIX)
            .unwrap_or(ref_name)
            .to_string()
    };
    let wanted = matches.get_one::<String>("id");
    let chosen = if matches.get_flag("latest") {
        found.first()
    } else if let Some(id) = wanted {
        found.iter().find(|c| &key_of(&c.ref_name) == id)
    } else {
        None
    };
    let Some(checkpoint) = chosen else {
        if let Some(id) = wanted {
            eprintln!("pickup: no checkpoint {id} in {url}");
            return Ok(1);
        }
        if found.is_empty() {
            println!("no checkpoints in {url}");
            return Ok(0);
        }
        let now = crate::agent_handoff::now_ms();
        for c in &found {
            println!(
                "{:<18} {:>6}  {:<12} {:<10} {}",
                key_of(&c.ref_name),
                format_age(now.saturating_sub(c.bundle.created_at_ms)),
                c.bundle.machine.as_deref().unwrap_or("?"),
                c.bundle.session.agent,
                c.bundle.source_cwd
            );
        }
        return Ok(0);
    };
    let destination = super::target::api_client()?;
    let options = StealOptions {
        force: false,
        allow_dirty: matches.get_flag("allow-dirty"),
        overwrite_transcript: matches.get_flag("overwrite-transcript"),
        focus: !matches.get_flag("no-focus"),
        // A pickup has no live source agent to sync.
        sync_timeout: std::time::Duration::ZERO,
    };
    match pickup(checkpoint, &url, &destination, &options, &mut |step| {
        eprintln!("{step}…")
    }) {
        Ok(outcome) => {
            println!(
                "{} resumed in {} (pane {})",
                outcome.agent, outcome.cwd, outcome.pane_id
            );
            Ok(0)
        }
        Err(err) => {
            eprintln!("pickup: {err}");
            Ok(1)
        }
    }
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
