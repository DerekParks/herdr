//! Locating an agent's transcript on the source and placing it on the target.
//!
//! Claude Code keys transcripts by working directory:
//! `<claude dir>/projects/<cwd with non-alphanumerics as '-'>/<id>.jsonl`,
//! plus an optional `<id>/` directory (subagent transcripts, tool results).
//! `claude --resume <id>` only finds it under the *current* cwd's project
//! directory, so placement on the target must use the target cwd.
//!
//! pi resumes from an absolute session file path, so its file can live
//! anywhere; it is placed under pi's sessions directory for the target cwd so
//! pi's own picker lists it, and the session reference is rewritten.

use std::path::{Path, PathBuf};

use super::checkpoint::{read_transcript_file, HandoffBundle, TranscriptFile};
use super::git::Git;
use crate::agent_resume::AgentSessionRefKind;
use crate::api::schema::AgentSessionInfo;

const MAIN: &str = "main.jsonl";
const AUX_PREFIX: &str = "aux/";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TranscriptDirs {
    pub claude: PathBuf,
    pub pi: PathBuf,
}

impl TranscriptDirs {
    pub(crate) fn from_env() -> Option<Self> {
        let home = home_dir()?;
        Some(Self {
            claude: env_dir("CLAUDE_CONFIG_DIR", &home).unwrap_or_else(|| home.join(".claude")),
            pi: env_dir("PI_CODING_AGENT_DIR", &home)
                .unwrap_or_else(|| home.join(".pi").join("agent")),
        })
    }
}

pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn env_dir(name: &str, home: &Path) -> Option<PathBuf> {
    let value = std::env::var(name).ok().filter(|v| !v.is_empty())?;
    Some(match value.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => PathBuf::from(value),
    })
}

pub(crate) fn claude_project_slug(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

pub(crate) fn pi_session_dir_name(cwd: &Path) -> String {
    let path = cwd.to_string_lossy().replace('\\', "/");
    format!(
        "--{}--",
        path.trim_start_matches('/').replace(['/', ':'], "-")
    )
}

fn is_agent(session: &AgentSessionInfo, agent: &str) -> bool {
    session.agent == agent || session.agent.starts_with(&format!("{agent}:"))
}

/// Files to store for `session`, whose agent last ran in `cwd`.
pub(crate) fn locate(
    session: &AgentSessionInfo,
    cwd: &Path,
    dirs: &TranscriptDirs,
) -> Vec<TranscriptFile> {
    if is_agent(session, "claude") && session.kind == AgentSessionRefKind::Id {
        return locate_claude(&session.value, cwd, &dirs.claude);
    }
    if is_agent(session, "pi") && session.kind == AgentSessionRefKind::Path {
        let path = PathBuf::from(&session.value);
        if path.is_file() {
            return vec![TranscriptFile {
                tree_path: MAIN.into(),
                source: path,
            }];
        }
    }
    Vec::new()
}

fn locate_claude(id: &str, cwd: &Path, claude_dir: &Path) -> Vec<TranscriptFile> {
    let projects = claude_dir.join("projects");
    let file_name = format!("{id}.jsonl");
    // The shell cwd can drift from where claude started; fall back to a scan.
    let project_dir = Some(projects.join(claude_project_slug(cwd)))
        .filter(|dir| dir.join(&file_name).is_file())
        .or_else(|| {
            std::fs::read_dir(&projects)
                .ok()?
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .find(|dir| dir.join(&file_name).is_file())
        });
    let Some(project_dir) = project_dir else {
        return Vec::new();
    };
    let mut files = vec![TranscriptFile {
        tree_path: MAIN.into(),
        source: project_dir.join(&file_name),
    }];
    let aux_root = project_dir.join(id);
    collect_files(&aux_root, &aux_root, &mut files);
    files
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<TranscriptFile>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            collect_files(root, &path, out);
        } else if file_type.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(TranscriptFile {
                    tree_path: format!("{AUX_PREFIX}{}", rel.to_string_lossy().replace('\\', "/")),
                    source: path,
                });
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PlaceError {
    /// The target already has a longer copy of this transcript.
    TargetAhead(PathBuf),
    /// Both copies have content the other lacks.
    Diverged(PathBuf),
    Unsupported(String),
    Io(String),
}

impl std::fmt::Display for PlaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TargetAhead(path) => write!(
                f,
                "{} on this machine is newer than the checkpoint",
                path.display()
            ),
            Self::Diverged(path) => write!(
                f,
                "{} on this machine diverged from the checkpoint",
                path.display()
            ),
            Self::Unsupported(agent) => write!(f, "transcripts for {agent} cannot be moved"),
            Self::Io(message) => f.write_str(message),
        }
    }
}

/// Write the checkpoint's transcript for an agent that will run in
/// `target_cwd`; returns the session reference to resume on this machine.
pub(crate) fn place(
    git: &Git,
    meta_rev: &str,
    bundle: &HandoffBundle,
    target_cwd: &Path,
    dirs: &TranscriptDirs,
    overwrite: bool,
) -> Result<AgentSessionInfo, PlaceError> {
    let session = &bundle.session;
    if bundle.transcript_files.is_empty() {
        // Nothing stored (for example the transcript was missing); the
        // resume may still work if this machine already has it.
        return Ok(session.clone());
    }
    let read = |tree_path: &str| {
        read_transcript_file(git, meta_rev, tree_path)
            .map_err(|err| PlaceError::Io(err.to_string()))
    };

    if is_agent(session, "claude") {
        let project_dir = dirs
            .claude
            .join("projects")
            .join(claude_project_slug(target_cwd));
        let main = project_dir.join(format!("{}.jsonl", session.value));
        write_checked(&main, &read(MAIN)?, overwrite)?;
        for tree_path in &bundle.transcript_files {
            if let Some(rel) = tree_path.strip_prefix(AUX_PREFIX) {
                let dest = project_dir.join(&session.value).join(rel);
                write_file(&dest, &read(tree_path)?)?;
            }
        }
        return Ok(session.clone());
    }

    if is_agent(session, "pi") {
        let file_name = Path::new(&session.value)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("{}.jsonl", super::history::history_entry_id(session)));
        let dest = dirs
            .pi
            .join("sessions")
            .join(pi_session_dir_name(target_cwd))
            .join(file_name);
        write_checked(&dest, &read(MAIN)?, overwrite)?;
        let mut moved = session.clone();
        moved.kind = AgentSessionRefKind::Path;
        moved.value = dest.to_string_lossy().into_owned();
        return Ok(moved);
    }

    Err(PlaceError::Unsupported(session.agent.clone()))
}

fn write_checked(dest: &Path, incoming: &[u8], overwrite: bool) -> Result<(), PlaceError> {
    if let Ok(existing) = std::fs::read(dest) {
        if existing == incoming || incoming.starts_with(&existing) {
            // Identical, or this machine is behind: safe to replace.
        } else if overwrite {
            tracing::warn!(path = %dest.display(), "overwriting newer or diverged transcript");
        } else if existing.starts_with(incoming) {
            return Err(PlaceError::TargetAhead(dest.to_path_buf()));
        } else {
            return Err(PlaceError::Diverged(dest.to_path_buf()));
        }
    }
    write_file(dest, incoming)
}

fn write_file(dest: &Path, bytes: &[u8]) -> Result<(), PlaceError> {
    let io = |err: std::io::Error| PlaceError::Io(format!("{}: {err}", dest.display()));
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(io)?;
    }
    let tmp = dest.with_extension("herdr-tmp");
    std::fs::write(&tmp, bytes).map_err(io)?;
    std::fs::rename(&tmp, dest).map_err(io)
}

#[cfg(test)]
mod tests {
    use super::super::checkpoint::{create_checkpoint, read_bundle, SnapshotFiles};
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "herdr-transcript-{name}-{}-{}",
            std::process::id(),
            super::super::now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn session(agent: &str, kind: AgentSessionRefKind, value: &str) -> AgentSessionInfo {
        AgentSessionInfo {
            source: format!("herdr:{agent}"),
            agent: agent.into(),
            kind,
            value: value.into(),
        }
    }

    fn repo(dir: &Path) {
        let git = Git::new(dir);
        git.run(&["init", "-q"]).unwrap();
        std::fs::write(dir.join("f"), "x").unwrap();
        git.run(&["add", "."]).unwrap();
        git.run(&["commit", "-q", "-m", "base"]).unwrap();
    }

    fn bundle(session: AgentSessionInfo) -> HandoffBundle {
        HandoffBundle {
            version: 0,
            session,
            cwd_rel: String::new(),
            source_cwd: String::new(),
            source_repo_root: String::new(),
            source_home: None,
            origin_url: None,
            branch: None,
            head: String::new(),
            machine: None,
            created_at_ms: 0,
            generation: 0,
            transcript_files: Vec::new(),
            files_synced_by_agent: false,
        }
    }

    #[test]
    fn slugs_match_agent_conventions() {
        assert_eq!(
            claude_project_slug(Path::new("/home/me/projects/my.app_x")),
            "-home-me-projects-my-app-x"
        );
        assert_eq!(
            pi_session_dir_name(Path::new("/home/me/projects/inbox")),
            "--home-me-projects-inbox--"
        );
    }

    #[test]
    fn claude_transcript_moves_to_target_cwd_project_dir() {
        let source_claude = temp_dir("src-claude");
        let repo_dir = temp_dir("repo");
        repo(&repo_dir);
        let source_cwd = PathBuf::from("/home/me/projects/app");
        let project = source_claude
            .join("projects")
            .join(claude_project_slug(&source_cwd));
        std::fs::create_dir_all(project.join("sess-1/subagents")).unwrap();
        std::fs::write(project.join("sess-1.jsonl"), "{\"a\":1}\n").unwrap();
        std::fs::write(project.join("sess-1/subagents/agent-x.jsonl"), "{}\n").unwrap();
        let dirs = TranscriptDirs {
            claude: source_claude.clone(),
            pi: temp_dir("src-pi"),
        };
        let claude = session("claude", AgentSessionRefKind::Id, "sess-1");

        let files = locate(&claude, &source_cwd, &dirs);
        let paths: Vec<_> = files.iter().map(|f| f.tree_path.as_str()).collect();
        assert_eq!(paths, vec!["main.jsonl", "aux/subagents/agent-x.jsonl"]);
        // A drifted shell cwd still finds the transcript by scanning.
        assert_eq!(locate(&claude, Path::new("/elsewhere"), &dirs).len(), 2);

        let info = create_checkpoint(
            &repo_dir,
            "claude-t",
            bundle(claude.clone()),
            &files,
            SnapshotFiles::Worktree,
        )
        .unwrap();
        let git = Git::new(&repo_dir);
        let stored = read_bundle(&git, &info.ref_name).unwrap();
        let target_dirs = TranscriptDirs {
            claude: temp_dir("dst-claude"),
            pi: temp_dir("dst-pi"),
        };
        let target_cwd = PathBuf::from("/Users/me/code/app");
        let resumed = place(
            &git,
            &info.ref_name,
            &stored,
            &target_cwd,
            &target_dirs,
            false,
        )
        .unwrap();
        assert_eq!(resumed, claude);
        let dest = target_dirs
            .claude
            .join("projects")
            .join(claude_project_slug(&target_cwd));
        assert_eq!(
            std::fs::read(dest.join("sess-1.jsonl")).unwrap(),
            b"{\"a\":1}\n"
        );
        assert_eq!(
            std::fs::read(dest.join("sess-1/subagents/agent-x.jsonl")).unwrap(),
            b"{}\n"
        );

        // Re-placing the same content is fine; a longer local copy is protected.
        place(
            &git,
            &info.ref_name,
            &stored,
            &target_cwd,
            &target_dirs,
            false,
        )
        .unwrap();
        std::fs::write(dest.join("sess-1.jsonl"), "{\"a\":1}\n{\"b\":2}\n").unwrap();
        assert!(matches!(
            place(
                &git,
                &info.ref_name,
                &stored,
                &target_cwd,
                &target_dirs,
                false
            ),
            Err(PlaceError::TargetAhead(_))
        ));
        std::fs::write(dest.join("sess-1.jsonl"), "{\"z\":0}\n").unwrap();
        assert!(matches!(
            place(
                &git,
                &info.ref_name,
                &stored,
                &target_cwd,
                &target_dirs,
                false
            ),
            Err(PlaceError::Diverged(_))
        ));
        place(
            &git,
            &info.ref_name,
            &stored,
            &target_cwd,
            &target_dirs,
            true,
        )
        .unwrap();
    }

    #[test]
    fn pi_session_path_is_rewritten_for_target() {
        let repo_dir = temp_dir("pi-repo");
        repo(&repo_dir);
        let source_file = temp_dir("pi-src").join("2026-01-01T00-00-00_abc.jsonl");
        std::fs::write(&source_file, "{\"pi\":1}\n").unwrap();
        let pi = session(
            "pi",
            AgentSessionRefKind::Path,
            &source_file.to_string_lossy(),
        );
        let dirs = TranscriptDirs {
            claude: temp_dir("unused"),
            pi: temp_dir("unused-pi"),
        };
        let files = locate(&pi, Path::new("/x"), &dirs);
        assert_eq!(files.len(), 1);
        let info = create_checkpoint(
            &repo_dir,
            "pi-t",
            bundle(pi.clone()),
            &files,
            SnapshotFiles::Worktree,
        )
        .unwrap();
        let git = Git::new(&repo_dir);
        let stored = read_bundle(&git, &info.ref_name).unwrap();
        let target_dirs = TranscriptDirs {
            claude: temp_dir("dst-unused"),
            pi: temp_dir("dst-pi"),
        };
        let resumed = place(
            &git,
            &info.ref_name,
            &stored,
            Path::new("/home/u/app"),
            &target_dirs,
            false,
        )
        .unwrap();
        let expected = target_dirs
            .pi
            .join("sessions/--home-u-app--/2026-01-01T00-00-00_abc.jsonl");
        assert_eq!(resumed.value, expected.to_string_lossy());
        assert_eq!(std::fs::read(expected).unwrap(), b"{\"pi\":1}\n");
    }
}
