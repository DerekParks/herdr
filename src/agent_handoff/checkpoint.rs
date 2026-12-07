//! Off-branch git checkpoints of an agent's worktree plus its transcript.
//!
//! A checkpoint is one ref, `refs/herdr/handoff/<key>`, pointing at a *meta*
//! commit whose tree holds `bundle.json` and `transcript/...`. Its parent is
//! the *snapshot* commit: the full worktree (tracked changes and untracked,
//! non-ignored files) on top of HEAD. Fetching the one ref brings everything.
//! The user's branch, index and working tree are never modified on the source.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::git::{Git, GitError};

pub(crate) const REF_PREFIX: &str = "refs/herdr/handoff/";
pub(crate) const BUNDLE_VERSION: u32 = 1;
const TRANSCRIPT_DIR: &str = "transcript";

pub(crate) use crate::api::schema::AgentHandoffBundle as HandoffBundle;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CheckpointInfo {
    pub ref_name: String,
    pub meta_commit: String,
    pub snapshot_commit: String,
    pub repo_root: PathBuf,
    /// False when the worktree and transcript matched the existing checkpoint.
    pub changed: bool,
}

#[derive(Debug)]
pub(crate) enum CheckpointError {
    NotARepository(PathBuf),
    NoCommits(PathBuf),
    /// Target checkout has local changes; listed paths are a sample.
    Dirty(Vec<String>),
    /// Target branch has commits the checkpoint does not contain.
    BranchDiverged(String),
    Git(GitError),
    Io(std::io::Error),
}

impl std::fmt::Display for CheckpointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotARepository(path) => {
                write!(f, "{} is not inside a git repository", path.display())
            }
            Self::NoCommits(path) => {
                write!(f, "repository at {} has no commits yet", path.display())
            }
            Self::Dirty(paths) => write!(
                f,
                "target checkout has uncommitted changes: {}",
                paths.join(", ")
            ),
            Self::BranchDiverged(branch) => write!(
                f,
                "local branch {branch} has commits that are not in the checkpoint"
            ),
            Self::Git(err) => err.fmt(f),
            Self::Io(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for CheckpointError {}

impl CheckpointError {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::NotARepository(_) => "not_a_repository",
            Self::NoCommits(_) => "no_commits",
            Self::Dirty(_) => "target_dirty",
            Self::BranchDiverged(_) => "branch_diverged",
            Self::Git(_) => "git_failed",
            Self::Io(_) => "io_failed",
        }
    }
}

impl From<GitError> for CheckpointError {
    fn from(err: GitError) -> Self {
        Self::Git(err)
    }
}

impl From<std::io::Error> for CheckpointError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

pub(crate) type CheckpointResult<T> = Result<T, CheckpointError>;

pub(crate) fn ref_name(session_key: &str) -> String {
    format!("{REF_PREFIX}{session_key}")
}

#[derive(Debug, Clone)]
pub(crate) struct RepoInfo {
    pub root: PathBuf,
    pub git_dir: PathBuf,
    pub head: String,
    pub branch: Option<String>,
    pub origin_url: Option<String>,
}

pub(crate) fn repo_info(cwd: &Path) -> CheckpointResult<RepoInfo> {
    let git = Git::new(cwd);
    let root = git
        .run(&["rev-parse", "--show-toplevel"])
        .map_err(|_| CheckpointError::NotARepository(cwd.to_path_buf()))?;
    let root = PathBuf::from(root);
    let git = Git::new(&root);
    let git_dir = PathBuf::from(git.run(&["rev-parse", "--absolute-git-dir"])?);
    let head = git
        .run(&["rev-parse", "--verify", "-q", "HEAD^{commit}"])
        .map_err(|_| CheckpointError::NoCommits(root.clone()))?;
    let branch = git.probe(&["symbolic-ref", "--quiet", "--short", "HEAD"]);
    let origin_url = git.probe(&["remote", "get-url", "origin"]);
    Ok(RepoInfo {
        root,
        git_dir,
        head,
        branch,
        origin_url,
    })
}

/// One transcript file to store: path inside `transcript/`, and its source.
#[derive(Debug, Clone)]
pub(crate) struct TranscriptFile {
    pub tree_path: String,
    pub source: PathBuf,
}

/// Snapshot `cwd`'s repository and `transcript` under `refs/herdr/handoff/<key>`.
///
/// `bundle` is completed with repository facts (root-relative cwd, head,
/// branch, origin) before it is written.
pub(crate) fn create_checkpoint(
    cwd: &Path,
    session_key: &str,
    mut bundle: HandoffBundle,
    transcript: &[TranscriptFile],
    files: SnapshotFiles,
) -> CheckpointResult<CheckpointInfo> {
    let repo = repo_info(cwd)?;
    let git = Git::new(&repo.root);
    let snapshot_tree = match files {
        SnapshotFiles::Worktree => worktree_tree(&repo, session_key)?,
        SnapshotFiles::HeadOnly => git.run(&["rev-parse", &format!("{}^{{tree}}", repo.head)])?,
    };

    bundle.files_synced_by_agent = files == SnapshotFiles::HeadOnly;
    bundle.version = BUNDLE_VERSION;
    bundle.cwd_rel = relative_path(&repo.root, cwd);
    bundle.source_repo_root = repo.root.to_string_lossy().into_owned();
    bundle.head = repo.head.clone();
    bundle.branch = repo.branch.clone();
    bundle.origin_url = repo.origin_url.clone();
    bundle.transcript_files = transcript.iter().map(|f| f.tree_path.clone()).collect();

    let mut transcript_entries = BTreeMap::new();
    for file in transcript {
        let blob = git.run(&["hash-object", "-w", "--", &file.source.to_string_lossy()])?;
        transcript_entries.insert(file.tree_path.clone(), blob);
    }
    let transcript_tree = if transcript_entries.is_empty() {
        None
    } else {
        Some(write_tree(&git, &transcript_entries)?)
    };

    let ref_name = ref_name(session_key);
    if let Some(existing) = git.probe(&[
        "rev-parse",
        "--verify",
        "-q",
        &format!("{ref_name}^{{commit}}"),
    ]) {
        let same_snapshot = git
            .probe(&["rev-parse", &format!("{existing}^1^{{tree}}")])
            .is_some_and(|tree| tree == snapshot_tree);
        let same_base = git
            .probe(&["rev-parse", &format!("{existing}^1^1")])
            .is_some_and(|base| base == repo.head);
        let existing_transcript =
            git.probe(&["rev-parse", &format!("{existing}:{TRANSCRIPT_DIR}")]);
        let same_mode = read_bundle(&git, &existing)
            .is_ok_and(|old| old.files_synced_by_agent == bundle.files_synced_by_agent);
        if same_snapshot && same_base && same_mode && existing_transcript == transcript_tree {
            return Ok(CheckpointInfo {
                ref_name,
                snapshot_commit: git.run(&["rev-parse", &format!("{existing}^1")])?,
                meta_commit: existing,
                repo_root: repo.root,
                changed: false,
            });
        }
    }

    let snapshot_commit = git.run(&[
        "commit-tree",
        &snapshot_tree,
        "-p",
        &repo.head,
        "-m",
        &format!("herdr handoff snapshot ({session_key})"),
    ])?;

    let bundle_json = serde_json::to_vec_pretty(&bundle)
        .map_err(|err| CheckpointError::Io(std::io::Error::other(err)))?;
    let bundle_blob = git.run_with_input(&["hash-object", "-w", "--stdin"], &bundle_json)?;
    let mut meta_entries = vec![format!("100644 blob {bundle_blob}\tbundle.json")];
    if let Some(tree) = &transcript_tree {
        meta_entries.push(format!("040000 tree {tree}\t{TRANSCRIPT_DIR}"));
    }
    let meta_tree = git.run_with_input(&["mktree"], (meta_entries.join("\n") + "\n").as_bytes())?;
    let meta_commit = git.run(&[
        "commit-tree",
        &meta_tree,
        "-p",
        &snapshot_commit,
        "-m",
        &format!("herdr handoff {session_key}"),
    ])?;
    git.run(&["update-ref", &ref_name, &meta_commit])?;
    Ok(CheckpointInfo {
        ref_name,
        meta_commit,
        snapshot_commit,
        repo_root: repo.root,
        changed: true,
    })
}

/// What a checkpoint's snapshot commit holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SnapshotFiles {
    /// The full worktree: tracked changes and untracked, non-ignored files.
    Worktree,
    /// HEAD's tree only; something else (see `agent_sync`) moves the files.
    HeadOnly,
}

impl SnapshotFiles {
    pub(crate) fn for_cwd(cwd: &Path) -> Self {
        if super::agent_sync::manages_files(cwd) {
            Self::HeadOnly
        } else {
            Self::Worktree
        }
    }
}

/// Build the worktree's tree in a private index seeded from the real one, so
/// unchanged files keep their stat cache and nothing the user staged moves.
fn worktree_tree(repo: &RepoInfo, session_key: &str) -> CheckpointResult<String> {
    let index_path = repo.git_dir.join(format!(
        "herdr-handoff-{}-{}.index",
        sanitize(session_key),
        std::process::id()
    ));
    let real_index = repo.git_dir.join("index");
    let _cleanup = RemoveOnDrop(index_path.clone());
    let indexed = Git::new(&repo.root).with_env("GIT_INDEX_FILE", index_path.to_string_lossy());
    if real_index.exists() {
        std::fs::copy(&real_index, &index_path)?;
    } else {
        indexed.run(&["read-tree", &repo.head])?;
    }
    indexed.run(&["add", "--all", "--", "."])?;
    Ok(indexed.run(&["write-tree"])?)
}

/// Write a nested tree from `path -> blob id` entries; returns the tree id.
fn write_tree(git: &Git, entries: &BTreeMap<String, String>) -> CheckpointResult<String> {
    let mut files = Vec::new();
    let mut dirs: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (path, blob) in entries {
        match path.split_once('/') {
            Some((dir, rest)) => {
                dirs.entry(dir.to_string())
                    .or_default()
                    .insert(rest.to_string(), blob.clone());
            }
            None => files.push(format!("100644 blob {blob}\t{path}")),
        }
    }
    for (dir, children) in dirs {
        let tree = write_tree(git, &children)?;
        files.push(format!("040000 tree {tree}\t{dir}"));
    }
    Ok(git.run_with_input(&["mktree"], (files.join("\n") + "\n").as_bytes())?)
}

pub(crate) fn read_bundle(git: &Git, meta_rev: &str) -> CheckpointResult<HandoffBundle> {
    let bytes = git.run_bytes(&["cat-file", "blob", &format!("{meta_rev}:bundle.json")])?;
    serde_json::from_slice(&bytes).map_err(|err| CheckpointError::Io(std::io::Error::other(err)))
}

pub(crate) fn read_transcript_file(
    git: &Git,
    meta_rev: &str,
    tree_path: &str,
) -> CheckpointResult<Vec<u8>> {
    Ok(git.run_bytes(&[
        "cat-file",
        "blob",
        &format!("{meta_rev}:{TRANSCRIPT_DIR}/{tree_path}"),
    ])?)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AppliedCheckpoint {
    pub branch: Option<String>,
    pub head: String,
    pub cwd: PathBuf,
}

/// Make `target_root` match a checkpoint already present in its object store:
/// the checkpoint's branch at its base commit, with the snapshot's changes
/// left uncommitted in the working tree.
pub(crate) fn apply_checkpoint(
    target_root: &Path,
    meta_rev: &str,
    allow_dirty: bool,
) -> CheckpointResult<AppliedCheckpoint> {
    let git = Git::new(target_root);
    let bundle = read_bundle(&git, meta_rev)?;
    let snapshot = git.run(&["rev-parse", &format!("{meta_rev}^1")])?;
    let base = git.run(&["rev-parse", &format!("{snapshot}^1")])?;

    if !allow_dirty {
        let status = git.run(&["status", "--porcelain", "--untracked-files=normal"])?;
        let dirty: Vec<String> = status
            .lines()
            .take(5)
            .map(|line| line.get(3..).unwrap_or(line).to_string())
            .collect();
        if !dirty.is_empty() {
            return Err(CheckpointError::Dirty(dirty));
        }
    }

    match &bundle.branch {
        Some(branch) => {
            let local = git.probe(&[
                "rev-parse",
                "--verify",
                "-q",
                &format!("refs/heads/{branch}"),
            ]);
            match local {
                None => {
                    git.run(&["checkout", "-q", "-b", branch, &base])?;
                }
                Some(local) if local == base => {
                    git.run(&["checkout", "-q", branch])?;
                }
                Some(local) => {
                    let fast_forward = git
                        .run(&["merge-base", "--is-ancestor", &local, &base])
                        .is_ok();
                    if !fast_forward {
                        return Err(CheckpointError::BranchDiverged(branch.clone()));
                    }
                    git.run(&["checkout", "-q", branch])?;
                    git.run(&["reset", "-q", "--keep", &base])?;
                }
            }
        }
        None => {
            git.run(&["checkout", "-q", "--detach", &base])?;
        }
    }

    // Worktree := snapshot (removing files the snapshot deleted), then index
    // back to HEAD so the changes show as uncommitted, as on the source.
    git.run(&["read-tree", "-u", "--reset", &snapshot])?;
    git.run(&["reset", "-q"])?;

    Ok(AppliedCheckpoint {
        branch: bundle.branch.clone(),
        head: base,
        cwd: if bundle.cwd_rel.is_empty() {
            target_root.to_path_buf()
        } else {
            target_root.join(&bundle.cwd_rel)
        },
    })
}

fn relative_path(root: &Path, path: &Path) -> String {
    let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let canonical_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canonical_path
        .strip_prefix(&canonical_root)
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default()
}

fn sanitize(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Normalize a git remote URL to `host/owner/repo` for cross-machine matching.
pub(crate) fn normalize_remote_url(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    let url = url.strip_suffix(".git").unwrap_or(url);
    let rest = match url.split_once("://") {
        Some((_, rest)) => rest.to_string(),
        // scp-like: user@host:owner/repo
        None => url.replacen(':', "/", 1),
    };
    let rest = rest.rsplit_once('@').map_or(rest.as_str(), |(_, r)| r);
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.split(':').next().unwrap_or(host).to_ascii_lowercase();
    format!("{host}/{path}")
}

/// Find the checkout on this machine for `bundle`: the same home-relative
/// path when its origin matches, otherwise a matching checkout under `roots`.
pub(crate) fn resolve_target_repo(
    bundle: &HandoffBundle,
    home: &Path,
    roots: &[PathBuf],
) -> Option<PathBuf> {
    let wanted = bundle.origin_url.as_deref().map(normalize_remote_url);
    let matches = |dir: &Path| -> bool {
        if !dir.join(".git").exists() {
            return false;
        }
        let origin = Git::new(dir).probe(&["remote", "get-url", "origin"]);
        match (&wanted, origin) {
            (Some(wanted), Some(origin)) => &normalize_remote_url(&origin) == wanted,
            (None, _) => true,
            (Some(_), None) => false,
        }
    };

    let mirrored = bundle.source_home.as_deref().and_then(|source_home| {
        Path::new(&bundle.source_repo_root)
            .strip_prefix(source_home)
            .ok()
            .map(|rel| home.join(rel))
    });
    let exact = Path::new(&bundle.source_repo_root).to_path_buf();
    for candidate in mirrored.into_iter().chain(std::iter::once(exact)) {
        if candidate.is_dir() && matches(&candidate) {
            return Some(candidate);
        }
    }
    wanted.as_ref()?;
    for root in roots {
        if let Some(found) = search_repo(root, 3, &matches) {
            return Some(found);
        }
    }
    None
}

fn search_repo(dir: &Path, depth: usize, matches: &impl Fn(&Path) -> bool) -> Option<PathBuf> {
    if matches(dir) {
        return Some(dir.to_path_buf());
    }
    if depth == 0 || dir.join(".git").exists() {
        return None;
    }
    let mut children: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| !n.starts_with('.') && n != "node_modules" && n != "target")
        })
        .collect();
    children.sort();
    children
        .iter()
        .find_map(|child| search_repo(child, depth - 1, matches))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_resume::AgentSessionRefKind;
    use crate::api::schema::AgentSessionInfo;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "herdr-checkpoint-{name}-{}-{}",
            std::process::id(),
            super::super::now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        Git::new(dir)
            .run(args)
            .unwrap_or_else(|err| panic!("{err}"))
    }

    fn repo(name: &str) -> PathBuf {
        let dir = temp_dir(name);
        git(&dir, &["init", "-q", "-b", "main"]);
        git(
            &dir,
            &["remote", "add", "origin", "git@github.com:owner/repo.git"],
        );
        std::fs::write(dir.join("kept.txt"), "kept\n").unwrap();
        std::fs::write(dir.join("doomed.txt"), "doomed\n").unwrap();
        std::fs::write(dir.join(".gitignore"), "secret.env\n").unwrap();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/a.rs"), "fn a() {}\n").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "base"]);
        dir
    }

    fn bundle() -> HandoffBundle {
        HandoffBundle {
            version: 0,
            session: AgentSessionInfo {
                source: "herdr:claude".into(),
                agent: "claude".into(),
                kind: AgentSessionRefKind::Id,
                value: "abc".into(),
            },
            cwd_rel: String::new(),
            source_cwd: String::new(),
            source_repo_root: String::new(),
            source_home: None,
            origin_url: None,
            branch: None,
            head: String::new(),
            machine: Some("desktop".into()),
            created_at_ms: 1,
            generation: 1,
            transcript_files: Vec::new(),
            files_synced_by_agent: false,
        }
    }

    fn dirty_source(dir: &Path) {
        std::fs::write(dir.join("kept.txt"), "kept\nedited\n").unwrap();
        std::fs::remove_file(dir.join("doomed.txt")).unwrap();
        std::fs::write(dir.join("new.txt"), "untracked\n").unwrap();
        std::fs::write(dir.join("secret.env"), "TOKEN=1\n").unwrap();
        git(dir, &["add", "kept.txt"]); // a staged change must survive untouched
    }

    #[test]
    fn checkpoint_leaves_source_untouched_and_round_trips_to_a_clone() {
        let source = repo("source");
        let transcript_dir = temp_dir("transcript");
        std::fs::write(transcript_dir.join("main.jsonl"), "{\"turn\":1}\n").unwrap();
        std::fs::create_dir_all(transcript_dir.join("aux/subagents")).unwrap();
        std::fs::write(transcript_dir.join("aux/subagents/x.jsonl"), "{}\n").unwrap();
        let target = temp_dir("target");
        git(&target, &["clone", "-q", source.to_str().unwrap(), "."]);
        dirty_source(&source);
        let status_before = git(&source, &["status", "--porcelain"]);

        let info = create_checkpoint(
            &source.join("sub"),
            "claude-1234",
            bundle(),
            &[
                TranscriptFile {
                    tree_path: "main.jsonl".into(),
                    source: transcript_dir.join("main.jsonl"),
                },
                TranscriptFile {
                    tree_path: "aux/subagents/x.jsonl".into(),
                    source: transcript_dir.join("aux/subagents/x.jsonl"),
                },
            ],
            SnapshotFiles::Worktree,
        )
        .unwrap();
        assert!(info.changed);
        assert_eq!(git(&source, &["status", "--porcelain"]), status_before);
        assert_eq!(
            git(&source, &["log", "--oneline", "main"]).lines().count(),
            1
        );

        let stored = read_bundle(&Git::new(&source), &info.ref_name).unwrap();
        assert_eq!(stored.cwd_rel, "sub");
        assert_eq!(stored.branch.as_deref(), Some("main"));
        assert_eq!(stored.version, BUNDLE_VERSION);
        assert_eq!(stored.transcript_files.len(), 2);

        // Peer-to-peer fetch of the single ref brings snapshot and base.
        git(
            &target,
            &[
                "fetch",
                "-q",
                source.to_str().unwrap(),
                &format!("+{0}:{0}", info.ref_name),
            ],
        );
        let applied = apply_checkpoint(&target, &info.ref_name, false).unwrap();
        assert_eq!(applied.cwd, target.join("sub"));
        assert_eq!(applied.branch.as_deref(), Some("main"));
        assert_eq!(
            std::fs::read_to_string(target.join("kept.txt")).unwrap(),
            "kept\nedited\n"
        );
        assert!(!target.join("doomed.txt").exists(), "deletion carried over");
        assert_eq!(
            std::fs::read_to_string(target.join("new.txt")).unwrap(),
            "untracked\n"
        );
        assert!(
            !target.join("secret.env").exists(),
            "ignored files never move"
        );
        let status = git(&target, &["status", "--porcelain"]);
        assert!(status.contains(" M kept.txt"), "{status}");
        assert!(status.contains(" D doomed.txt"), "{status}");
        assert!(status.contains("?? new.txt"), "{status}");
        assert_eq!(
            git(&target, &["log", "--oneline"]).lines().count(),
            1,
            "no wip commit on branch"
        );

        let aux = read_transcript_file(&Git::new(&target), &info.ref_name, "aux/subagents/x.jsonl")
            .unwrap();
        assert_eq!(aux, b"{}\n");
    }

    #[test]
    fn unchanged_checkpoint_is_reused() {
        let source = repo("reuse");
        dirty_source(&source);
        let first =
            create_checkpoint(&source, "pi-1", bundle(), &[], SnapshotFiles::Worktree).unwrap();
        let mut later = bundle();
        later.created_at_ms = 99;
        let second =
            create_checkpoint(&source, "pi-1", later, &[], SnapshotFiles::Worktree).unwrap();
        assert!(!second.changed);
        assert_eq!(first.meta_commit, second.meta_commit);
        std::fs::write(source.join("new.txt"), "changed\n").unwrap();
        let third =
            create_checkpoint(&source, "pi-1", bundle(), &[], SnapshotFiles::Worktree).unwrap();
        assert!(third.changed);
    }

    #[test]
    fn head_only_checkpoint_leaves_files_out_and_marks_the_bundle() {
        let source = repo("head-only");
        let head = git(&source, &["rev-parse", "HEAD"]);
        let info =
            create_checkpoint(&source, "claude-h", bundle(), &[], SnapshotFiles::HeadOnly).unwrap();
        assert_eq!(
            git(
                &source,
                &["rev-parse", &format!("{}^{{tree}}", info.snapshot_commit)]
            ),
            git(&source, &["rev-parse", "HEAD^{tree}"])
        );
        assert_eq!(
            git(
                &source,
                &["rev-parse", &format!("{}^1", info.snapshot_commit)]
            ),
            head
        );
        let stored = read_bundle(&Git::new(&source), &info.meta_commit).unwrap();
        assert!(stored.files_synced_by_agent);

        let full =
            create_checkpoint(&source, "claude-h", bundle(), &[], SnapshotFiles::Worktree).unwrap();
        assert!(
            full.changed,
            "switching modes writes a new checkpoint, even when clean"
        );
        assert!(
            !read_bundle(&Git::new(&source), &full.meta_commit)
                .unwrap()
                .files_synced_by_agent
        );
    }

    #[test]
    fn apply_refuses_dirty_target_and_diverged_branch() {
        let source = repo("refuse-src");
        let target = temp_dir("refuse-dst");
        git(&target, &["clone", "-q", source.to_str().unwrap(), "."]);
        dirty_source(&source);
        let info =
            create_checkpoint(&source, "claude-9", bundle(), &[], SnapshotFiles::Worktree).unwrap();
        git(
            &target,
            &[
                "fetch",
                "-q",
                source.to_str().unwrap(),
                &format!("+{0}:{0}", info.ref_name),
            ],
        );

        std::fs::write(target.join("local.txt"), "mine\n").unwrap();
        assert!(matches!(
            apply_checkpoint(&target, &info.ref_name, false),
            Err(CheckpointError::Dirty(_))
        ));
        std::fs::remove_file(target.join("local.txt")).unwrap();

        std::fs::write(target.join("other.txt"), "x\n").unwrap();
        git(&target, &["add", "other.txt"]);
        git(&target, &["commit", "-q", "-m", "local only"]);
        assert!(matches!(
            apply_checkpoint(&target, &info.ref_name, false),
            Err(CheckpointError::BranchDiverged(branch)) if branch == "main"
        ));
    }

    #[test]
    fn apply_fast_forwards_a_behind_branch() {
        let source = repo("ff-src");
        let target = temp_dir("ff-dst");
        git(&target, &["clone", "-q", source.to_str().unwrap(), "."]);
        std::fs::write(source.join("later.txt"), "later\n").unwrap();
        git(&source, &["add", "later.txt"]);
        git(&source, &["commit", "-q", "-m", "later"]);
        let head = git(&source, &["rev-parse", "HEAD"]);
        let info = create_checkpoint(&source, "claude-ff", bundle(), &[], SnapshotFiles::Worktree)
            .unwrap();
        git(
            &target,
            &[
                "fetch",
                "-q",
                source.to_str().unwrap(),
                &format!("+{0}:{0}", info.ref_name),
            ],
        );
        let applied = apply_checkpoint(&target, &info.ref_name, false).unwrap();
        assert_eq!(applied.head, head);
        assert_eq!(git(&target, &["rev-parse", "main"]), head);
    }

    #[test]
    fn checkpoint_reports_missing_repo_and_unborn_head() {
        let plain = temp_dir("plain");
        assert!(matches!(
            create_checkpoint(&plain, "x", bundle(), &[], SnapshotFiles::Worktree),
            Err(CheckpointError::NotARepository(_))
        ));
        git(&plain, &["init", "-q"]);
        assert!(matches!(
            create_checkpoint(&plain, "x", bundle(), &[], SnapshotFiles::Worktree),
            Err(CheckpointError::NoCommits(_))
        ));
    }

    #[test]
    fn remote_urls_normalize_across_forms() {
        let expected = "github.com/owner/repo";
        for url in [
            "git@github.com:owner/repo.git",
            "https://github.com/owner/repo",
            "https://user@GitHub.com/owner/repo.git/",
            "ssh://git@github.com:22/owner/repo.git",
        ] {
            assert_eq!(normalize_remote_url(url), expected, "{url}");
        }
    }

    #[test]
    fn target_repo_resolves_by_home_relative_path_then_origin_search() {
        let source = repo("resolve-src");
        let mut b = bundle();
        b.origin_url = Some("https://github.com/owner/repo".into());
        let fake_home = temp_dir("home");
        b.source_home = Some(fake_home.to_string_lossy().into_owned());
        b.source_repo_root = fake_home
            .join("projects/repo")
            .to_string_lossy()
            .into_owned();

        // Not at the mirrored path on this "machine": found by searching roots.
        let other_home = temp_dir("home2");
        let search_root = temp_dir("search-root");
        let nested = search_root.join("work/repo");
        std::fs::create_dir_all(&nested).unwrap();
        git(&nested, &["clone", "-q", source.to_str().unwrap(), "."]);
        git(
            &nested,
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/owner/repo.git",
            ],
        );
        let unrelated = search_root.join("aaa-unrelated");
        std::fs::create_dir_all(&unrelated).unwrap();
        git(&unrelated, &["init", "-q"]);
        let roots = vec![search_root];
        assert_eq!(resolve_target_repo(&b, &other_home, &roots), Some(nested));

        // A checkout at the mirrored path wins.
        let mirrored = other_home.join("projects/repo");
        std::fs::create_dir_all(&mirrored).unwrap();
        git(&mirrored, &["clone", "-q", source.to_str().unwrap(), "."]);
        git(
            &mirrored,
            &[
                "remote",
                "set-url",
                "origin",
                "git@github.com:owner/repo.git",
            ],
        );
        assert_eq!(resolve_target_repo(&b, &other_home, &roots), Some(mirrored));

        b.origin_url = Some("https://github.com/someone/else".into());
        assert_eq!(resolve_target_repo(&b, &other_home, &[]), None);
    }
}
