//! `herdr agent handoff-check` (fork feature): reports whether this machine
//! is set up for session handoff, one line per check, so a new machine can
//! be brought up without reading logs.

use std::path::{Path, PathBuf};

use clap::{ArgMatches, Command};

use crate::agent_handoff::{agent_sync, checkpoint, mirror};
use crate::api::schema::{AgentHandoffConflictsParams, IntegrationTarget, Method, Request};
use crate::integration::IntegrationStatusKind;

/// Allow rule that lets Claude report `sync.md` steps without asking.
const CLAUDE_SYNC_DONE_RULE: &str = "Bash(herdr agent sync-done:*)";

pub(crate) fn handoff_check_command() -> Command {
    Command::new("handoff-check")
        .about("Check this machine's session handoff setup")
        .long_about(
            "Checks the handoff config, machine name, running server, mirror, sleep hook, \
             agent integrations, and the current repository's sync.md. Exits 1 if a check \
             fails; warnings do not fail.",
        )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Ok,
    Warn,
    Fail,
}

#[derive(Default)]
struct Report {
    failed: bool,
}

impl Report {
    fn line(&mut self, level: Level, topic: &str, text: impl AsRef<str>) {
        let tag = match level {
            Level::Ok => "ok  ",
            Level::Warn => "warn",
            Level::Fail => {
                self.failed = true;
                "FAIL"
            }
        };
        println!("{tag}  {topic:<12} {}", text.as_ref());
    }

    fn hint(&self, text: impl AsRef<str>) {
        println!("      {:<12} {}", "", text.as_ref());
    }
}

pub(super) fn handoff_check(_matches: &ArgMatches) -> std::io::Result<i32> {
    crate::platform::begin_cli_output();
    let mut report = Report::default();
    let config = check_config(&mut report);
    check_machine(&mut report);
    check_server(&mut report);
    check_mirror(&mut report, &config);
    check_sleep(&mut report, &config);
    check_integrations(&mut report);
    let cwd = std::env::current_dir().unwrap_or_default();
    check_repo(&mut report, &config, &cwd);
    check_machines(&mut report);
    Ok(i32::from(report.failed))
}

fn check_config(report: &mut Report) -> mirror::HandoffConfig {
    let path = mirror::HandoffConfig::path();
    match std::fs::read_to_string(&path) {
        Ok(text) => match mirror::HandoffConfig::parse(&text) {
            Ok(config) => {
                report.line(Level::Ok, "config", path.display().to_string());
                config
            }
            Err(err) => {
                report.line(
                    Level::Fail,
                    "config",
                    format!("{} is invalid and ignored: {err}", path.display()),
                );
                mirror::HandoffConfig::default()
            }
        },
        Err(_) => {
            report.line(
                Level::Warn,
                "config",
                format!(
                    "no {}; steal works, but there is no mirror for sleep sync or pickup",
                    path.display()
                ),
            );
            mirror::HandoffConfig::default()
        }
    }
}

fn check_machine(report: &mut Report) {
    match crate::agent_handoff::machine_name() {
        Some(name) => report.line(Level::Ok, "machine", name),
        None => report.line(
            Level::Fail,
            "machine",
            "no machine name; set `machine` in handoff.toml",
        ),
    }
}

fn check_server(report: &mut Report) {
    let request = Request {
        id: "cli:agent:handoff-check".into(),
        method: Method::AgentHandoffConflicts(AgentHandoffConflictsParams { check: false }),
    };
    match super::send_request_unchecked(&request) {
        Err(_) => report.line(
            Level::Warn,
            "server",
            "no herdr server running; sleep sync and conflict checks need one (run `herdr`)",
        ),
        Ok(response) => match response.get("error") {
            None => report.line(Level::Ok, "server", "running with session handoff"),
            Some(error) => {
                let message = error["message"].as_str().unwrap_or("unknown error");
                if message.contains("unknown variant") {
                    report.line(
                        Level::Fail,
                        "server",
                        "the running server has no session handoff (an upstream build?)",
                    );
                    report.hint("restart it on this binary: `herdr server stop`, then `herdr`");
                } else {
                    report.line(Level::Fail, "server", message);
                }
            }
        },
    }
}

fn check_mirror(report: &mut Report, config: &mirror::HandoffConfig) {
    let Some(remote) = config.remote.as_deref() else {
        report.line(
            Level::Warn,
            "mirror",
            "no `remote`; sleep sync stays local and `herdr agent pickup` is unavailable",
        );
        return;
    };
    match mirror::check_remote(remote) {
        Ok(detail) => report.line(Level::Ok, "mirror", format!("{remote}: {detail}")),
        Err(err) => report.line(Level::Fail, "mirror", format!("{remote}: {err}")),
    }
}

fn check_sleep(report: &mut Report, config: &mirror::HandoffConfig) {
    if !config.sleep_sync_enabled() {
        report.line(
            Level::Warn,
            "sleep sync",
            "off (set `remote`, or `sleep_sync = true`)",
        );
        return;
    }
    if cfg!(any(target_os = "linux", target_os = "macos")) {
        report.line(
            Level::Ok,
            "sleep sync",
            "on: agents are checkpointed and pushed before the host sleeps",
        );
    } else {
        report.line(
            Level::Warn,
            "sleep sync",
            "on, but this platform has no sleep hook yet",
        );
    }
}

fn check_integrations(report: &mut Report) {
    let statuses = crate::integration::installed_integration_statuses();
    for target in [IntegrationTarget::Claude, IntegrationTarget::Pi] {
        let name = format!("{target:?}").to_ascii_lowercase();
        let Some(status) = statuses.iter().find(|status| status.target == target) else {
            continue;
        };
        match status.state {
            IntegrationStatusKind::Current => report.line(
                Level::Ok,
                &name,
                "integration installed: sessions are tracked",
            ),
            IntegrationStatusKind::Outdated => {
                report.line(Level::Warn, &name, "integration outdated");
                report.hint(format!("run `herdr integration install {name}`"));
            }
            IntegrationStatusKind::NotInstalled => {
                report.line(
                    Level::Warn,
                    &name,
                    "integration not installed: its sessions cannot be handed off",
                );
                report.hint(format!("run `herdr integration install {name}`"));
            }
        }
    }
}

fn check_repo(report: &mut Report, config: &mirror::HandoffConfig, cwd: &Path) {
    let Ok(repo) = checkpoint::repo_info(cwd) else {
        report.line(
            Level::Ok,
            "repository",
            "not in a git repository (run this inside one to check its sync.md)",
        );
        return;
    };
    let key = mirror::repo_key(repo.origin_url.as_deref(), &repo.root);
    match (&repo.origin_url, config.remote.as_deref()) {
        (Some(_), Some(remote)) => report.line(
            Level::Ok,
            "repository",
            format!(
                "{} → mirror {}",
                repo.root.display(),
                mirror::mirror_url(remote, &key)
            ),
        ),
        (Some(_), None) => report.line(Level::Ok, "repository", repo.root.display().to_string()),
        (None, _) => report.line(
            Level::Warn,
            "repository",
            format!(
                "{} has no origin: other machines can only find it at the same path",
                repo.root.display()
            ),
        ),
    }
    let Some(file) = agent_sync::for_cwd(cwd) else {
        report.line(
            Level::Ok,
            "sync.md",
            "none: handoffs move uncommitted files with a git snapshot",
        );
        return;
    };
    let sections = [
        file.before_handoff.as_ref().map(|_| "Before handoff"),
        file.after_resume.as_ref().map(|_| "After resume"),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    report.line(
        Level::Ok,
        "sync.md",
        format!(
            "{} ({}); handoffs move the transcript only",
            file.path.display(),
            if sections.is_empty() {
                "no sections".to_string()
            } else {
                sections.join(", ")
            }
        ),
    );
    if file.before_handoff.is_some() && !claude_allows_sync_done(&repo.root) {
        report.line(
            Level::Warn,
            "sync.md",
            "Claude will ask permission before running `herdr agent sync-done`",
        );
        report.hint(format!(
            "to skip that, add \"{CLAUDE_SYNC_DONE_RULE}\" to permissions.allow in \
             ~/.claude/settings.json"
        ));
    }
}

/// Whether a Claude settings file that applies here allows `sync-done`.
fn claude_allows_sync_done(repo_root: &Path) -> bool {
    let mut files: Vec<PathBuf> = vec![
        repo_root.join(".claude/settings.json"),
        repo_root.join(".claude/settings.local.json"),
    ];
    if let Ok(dir) = crate::integration::claude_dir() {
        files.push(dir.join("settings.json"));
        files.push(dir.join("settings.local.json"));
    }
    files.iter().any(|path| {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .is_some_and(|settings| allows_sync_done(&settings))
    })
}

fn allows_sync_done(settings: &serde_json::Value) -> bool {
    settings["permissions"]["allow"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .any(|rule| {
            let rule = rule.trim();
            rule == "Bash"
                || rule
                    .strip_prefix("Bash(")
                    .and_then(|rest| rest.strip_suffix(')'))
                    .is_some_and(|pattern| {
                        let pattern = pattern.trim_end_matches(":*").trim_end_matches('*');
                        "herdr agent sync-done".starts_with(pattern.trim_end())
                    })
        })
}

fn check_machines(report: &mut Report) {
    let profiles = match crate::client::endpoint::EndpointCatalog::load_profiles() {
        Ok(profiles) => profiles,
        Err(err) => {
            report.line(
                Level::Warn,
                "machines",
                format!("cannot read saved machines: {err}"),
            );
            return;
        }
    };
    let labels = profiles
        .iter()
        .filter(|profile| profile.enabled)
        .map(|profile| profile.label.as_str())
        .collect::<Vec<_>>();
    if labels.is_empty() {
        report.line(
            Level::Warn,
            "machines",
            "no saved SSH machines to steal from (`herdr machine add`)",
        );
    } else {
        report.line(
            Level::Ok,
            "machines",
            format!("can steal from: {}", labels.join(", ")),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::allows_sync_done;
    use serde_json::json;

    #[test]
    fn sync_done_allow_rules_match_claude_prefix_patterns() {
        let allows = |rule: &str| allows_sync_done(&json!({"permissions": {"allow": [rule]}}));
        assert!(allows("Bash(herdr agent sync-done:*)"));
        assert!(allows("Bash(herdr agent sync-done*)"));
        assert!(allows("Bash(herdr agent:*)"));
        assert!(allows("Bash(herdr:*)"));
        assert!(allows("Bash"));
        assert!(!allows("Bash(git commit:*)"));
        assert!(!allows("Bash(herdr agent steal:*)"));
        assert!(!allows_sync_done(&json!({"permissions": {}})));
    }
}
