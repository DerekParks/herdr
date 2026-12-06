//! `herdr agent history|rehydrate|forget|steal` (fork feature).

use clap::{Arg, ArgAction, ArgMatches, Command};

use crate::api::schema::{
    AgentHistoryEntry, AgentHistoryRehydrateParams, AgentHistoryTarget, EmptyParams, Method,
    Request,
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
