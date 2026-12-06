//! `herdr agent history|rehydrate|forget` (fork feature).

use clap::{Arg, ArgAction, ArgMatches, Command};

use crate::api::schema::{
    AgentHistoryEntry, AgentHistoryRehydrateParams, AgentHistoryTarget, EmptyParams, Method,
    Request,
};

pub(super) const LEAVES: &[&str] = &["history", "rehydrate", "forget"];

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

pub(super) fn run(args: &[String]) -> std::io::Result<i32> {
    let Some(leaf) = args.first().map(String::as_str) else {
        return Ok(2);
    };
    let command = match leaf {
        "history" => history_command(),
        "rehydrate" => rehydrate_command(),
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
        _ => forget(&matches),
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
        println!(
            "{:<18} {:>6}  {:<14} {}  {}",
            entry.id,
            format_age(now.saturating_sub(entry.ended_at_ms)),
            format!("{:?}", entry.reason).to_lowercase(),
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
