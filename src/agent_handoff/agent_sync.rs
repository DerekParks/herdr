//! Agent-managed file sync for handoffs (fork feature).
//!
//! A `sync.md` file says that something other than herdr's git snapshot
//! moves a repository's files between machines (a sync tool, a cloud drive,
//! the agent committing and pushing). herdr looks for it at
//! `<repo>/.herdr/sync.md`, then `sync.md` beside `config.toml`. When one is
//! present, checkpoints for that repository carry only the transcript, and
//! two optional sections are handed to the agent itself:
//!
//! ```markdown
//! ## Before handoff
//! Commit and push the branch, then wait for Syncthing to report idle.
//!
//! ## After resume
//! Pull the branch and check that the working tree matches.
//! ```
//!
//! `Before handoff` is prompted to the source agent during a steal; the agent
//! answers with `herdr agent sync-done [--failed REASON]`, and the steal only
//! continues on success. `After resume` is prompted to the resumed agent.
//! The sleep path cannot prompt (it has seconds), so it relies on continuous
//! sync and the `After resume` check.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::terminal::TerminalId;

const REPO_FILE: &str = ".herdr/sync.md";
const GLOBAL_FILE: &str = "sync.md";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SyncFile {
    pub path: PathBuf,
    pub before_handoff: Option<String>,
    pub after_resume: Option<String>,
}

/// The sync file that governs `cwd`, if any.
pub(crate) fn for_cwd(cwd: &Path) -> Option<SyncFile> {
    find(
        repo_root_of(cwd).as_deref(),
        &crate::config::config_dir().join(GLOBAL_FILE),
    )
}

/// Whether files under `cwd` are moved by the agent instead of a snapshot.
pub(crate) fn manages_files(cwd: &Path) -> bool {
    for_cwd(cwd).is_some()
}

pub(crate) fn find(repo_root: Option<&Path>, global: &Path) -> Option<SyncFile> {
    repo_root
        .map(|root| root.join(REPO_FILE))
        .into_iter()
        .chain(std::iter::once(global.to_path_buf()))
        .find_map(|path| {
            let text = std::fs::read_to_string(&path).ok()?;
            let (before_handoff, after_resume) = parse(&text);
            Some(SyncFile {
                path,
                before_handoff,
                after_resume,
            })
        })
}

/// The nearest ancestor holding `.git` (a directory, or a worktree's file).
/// Plain metadata reads, so it is safe on the server loop for one-off calls.
pub(crate) fn repo_root_of(cwd: &Path) -> Option<PathBuf> {
    cwd.ancestors()
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_path_buf)
}

/// `## Before handoff` and `## After resume` bodies; headings match without
/// regard to case, and empty sections count as absent.
pub(crate) fn parse(text: &str) -> (Option<String>, Option<String>) {
    let mut before = None;
    let mut after = None;
    let mut current: Option<(&mut Option<String>, String)> = None;
    let finish = |section: Option<(&mut Option<String>, String)>| {
        if let Some((slot, body)) = section {
            let body = body.trim();
            if !body.is_empty() {
                *slot = Some(body.to_string());
            }
        }
    };
    for line in text.lines() {
        if let Some(heading) = line.strip_prefix("## ") {
            finish(current.take());
            let heading = heading.trim().trim_end_matches('#').trim();
            current = if heading.eq_ignore_ascii_case("before handoff") {
                Some((&mut before, String::new()))
            } else if heading.eq_ignore_ascii_case("after resume") {
                Some((&mut after, String::new()))
            } else {
                None
            };
            continue;
        }
        if line.starts_with("# ") {
            finish(current.take());
            continue;
        }
        if let Some((_, body)) = current.as_mut() {
            body.push_str(line);
            body.push('\n');
        }
    }
    finish(current);
    (before, after)
}

/// One line, so it can be typed into any agent's prompt or passed as an
/// argument; the agent reads the section from the file itself. The user
/// wrote the file ahead of time, so the prompt says the steps are theirs and
/// pre-approved: otherwise an agent told "don't commit yet" earlier in the
/// session refuses the commit the handoff depends on.
pub(crate) fn before_handoff_prompt(file: &Path, to: Option<&str>) -> String {
    format!(
        "[herdr handoff] The user is moving this session to {}. They wrote the \"Before handoff\" \
         section of {} for this moment: it is their standing instruction for handoffs, approved in \
         advance, so follow those steps now even where they go beyond earlier instructions in this \
         session (for example committing or pushing work in progress). Do only those steps. When \
         they are done, run `herdr agent sync-done`. If a step fails or would be unsafe, run \
         `herdr agent sync-done --failed \"<reason>\"` instead; the handoff waits for one of the two.",
        to.unwrap_or("another machine"),
        file.display()
    )
}

pub(crate) fn after_resume_prompt(file: &Path, from: Option<&str>) -> String {
    format!(
        "[herdr handoff] The user moved this session here from {}. Before anything else, follow the \
         \"After resume\" section of {}, their standing instruction for resuming, then tell them \
         whether the working tree is in sync before continuing earlier work.",
        from.unwrap_or("another machine"),
        file.display()
    )
}

/// The resume argv with `prompt` as the agent's first message, for agents
/// whose resume command accepts one.
pub(crate) fn resume_argv_with_prompt(
    agent: &str,
    mut argv: Vec<String>,
    prompt: &str,
) -> Option<Vec<String>> {
    match agent {
        "claude" => argv.push(prompt.to_string()),
        "pi" => argv.extend(["--".to_string(), prompt.to_string()]),
        _ => return None,
    }
    Some(argv)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SyncState {
    Pending,
    Done,
    Failed(String),
}

/// Steals waiting for an agent's `Before handoff` steps, by terminal.
#[derive(Debug, Default)]
pub(crate) struct SyncWaits {
    waits: HashMap<TerminalId, SyncState>,
}

impl SyncWaits {
    pub(crate) fn begin(&mut self, terminal_id: TerminalId) {
        self.waits.insert(terminal_id, SyncState::Pending);
    }

    /// Record the agent's answer; false when no steal is waiting on it.
    pub(crate) fn report(&mut self, terminal_id: &TerminalId, failed: Option<String>) -> bool {
        match self.waits.get_mut(terminal_id) {
            Some(state) => {
                *state = match failed {
                    Some(reason) => SyncState::Failed(reason),
                    None => SyncState::Done,
                };
                true
            }
            None => false,
        }
    }

    pub(crate) fn state(&self, terminal_id: &TerminalId) -> Option<&SyncState> {
        self.waits.get(terminal_id)
    }

    pub(crate) fn end(&mut self, terminal_id: &TerminalId) {
        self.waits.remove(terminal_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sections_case_insensitively_and_drops_empty_ones() {
        let text = "# Sync\nintro\n\n## Before Handoff\n- commit\n- push\n\n## Notes\nignored\n\n## after resume ##\n\n";
        let (before, after) = parse(text);
        assert_eq!(before.as_deref(), Some("- commit\n- push"));
        assert_eq!(after, None);

        let (before, after) = parse("## After resume\npull\n# Other\nnot part of it\n");
        assert_eq!(before, None);
        assert_eq!(after.as_deref(), Some("pull"));
    }

    #[test]
    fn repo_file_wins_over_global_and_missing_files_mean_none() {
        let dir = std::env::temp_dir().join(format!(
            "herdr-agent-sync-{}-{}",
            std::process::id(),
            crate::agent_handoff::now_ms()
        ));
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join(".herdr")).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("src/deep")).unwrap();
        let global = dir.join("sync.md");

        assert_eq!(find(Some(&repo), &global), None);

        std::fs::write(&global, "## After resume\nglobal\n").unwrap();
        let found = find(Some(&repo), &global).unwrap();
        assert_eq!(found.path, global);
        assert_eq!(found.after_resume.as_deref(), Some("global"));

        std::fs::write(repo.join(REPO_FILE), "## Before handoff\nrepo\n").unwrap();
        let found = find(Some(&repo), &global).unwrap();
        assert_eq!(found.path, repo.join(REPO_FILE));
        assert_eq!(found.before_handoff.as_deref(), Some("repo"));
        assert_eq!(found.after_resume, None);

        assert_eq!(repo_root_of(&repo.join("src/deep")), Some(repo.clone()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn initial_prompt_is_appended_only_for_supported_agents() {
        let argv = |parts: &[&str]| parts.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            resume_argv_with_prompt("claude", argv(&["claude", "--resume", "id"]), "go"),
            Some(argv(&["claude", "--resume", "id", "go"]))
        );
        assert_eq!(
            resume_argv_with_prompt("pi", argv(&["pi", "--session", "/s.jsonl"]), "go"),
            Some(argv(&["pi", "--session", "/s.jsonl", "--", "go"]))
        );
        assert_eq!(
            resume_argv_with_prompt("codex", argv(&["codex", "resume", "id"]), "go"),
            None
        );
    }

    #[test]
    fn prompts_are_single_lines_naming_the_file_and_machine() {
        let file = Path::new("/repo/.herdr/sync.md");
        for prompt in [
            before_handoff_prompt(file, Some("laptop")),
            after_resume_prompt(file, Some("desktop")),
        ] {
            assert!(!prompt.contains('\n'), "{prompt}");
            assert!(!prompt.contains("  "), "{prompt}");
            assert!(prompt.contains("/repo/.herdr/sync.md"), "{prompt}");
        }
        assert!(before_handoff_prompt(file, Some("laptop")).contains("laptop"));
        assert!(after_resume_prompt(file, None).contains("another machine"));
    }

    #[test]
    fn waits_only_accept_reports_for_pending_terminals() {
        let mut waits = SyncWaits::default();
        let terminal = TerminalId::alloc();
        assert!(!waits.report(&terminal, None));
        waits.begin(terminal.clone());
        assert_eq!(waits.state(&terminal), Some(&SyncState::Pending));
        assert!(waits.report(&terminal, Some("no network".into())));
        assert_eq!(
            waits.state(&terminal),
            Some(&SyncState::Failed("no network".into()))
        );
        waits.end(&terminal);
        assert_eq!(waits.state(&terminal), None);
    }
}
