//! Off-machine copies of handoff checkpoints (fork feature).
//!
//! Each repository gets a bare mirror at `<remote>/<repo key>.git`, for
//! example `homelab:/srv/herdr-mirror/github.com_me_app.git` over SSH. Only
//! `refs/herdr/*` is ever pushed there; nothing goes to the project's origin.
//! Settings live in `handoff.toml` beside herdr's `config.toml`:
//!
//! ```toml
//! remote = "homelab:/srv/herdr-mirror"   # scp-like SSH target or local path
//! sleep_sync = true                      # checkpoint + push before sleep
//! repo_roots = ["~/projects", "~/src"]   # where to find checkouts by origin
//! ```

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use super::checkpoint::{normalize_remote_url, RepoInfo, REF_PREFIX};
use super::git::Git;

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct HandoffConfig {
    pub remote: Option<String>,
    /// Checkpoint live agents (and push them when `remote` is set) before
    /// the host sleeps. Defaults to on when a remote is configured.
    pub sleep_sync: Option<bool>,
    pub repo_roots: Vec<String>,
}

impl HandoffConfig {
    pub(crate) fn path() -> PathBuf {
        crate::config::config_dir().join("handoff.toml")
    }

    /// Missing file means defaults; a malformed file is logged and ignored.
    pub(crate) fn load() -> Self {
        let path = Self::path();
        match std::fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text).unwrap_or_else(|err| {
                tracing::warn!(path = %path.display(), err = %err, "ignoring invalid handoff config");
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    pub(crate) fn parse(text: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(text)
    }

    pub(crate) fn sleep_sync_enabled(&self) -> bool {
        self.sleep_sync.unwrap_or(self.remote.is_some())
    }

    /// Search roots with `~` expanded; empty means the built-in defaults.
    pub(crate) fn repo_roots(&self, home: &Path) -> Vec<PathBuf> {
        self.repo_roots
            .iter()
            .map(|root| match root.strip_prefix("~/") {
                Some(rest) => home.join(rest),
                None if root == "~" => home.to_path_buf(),
                None => PathBuf::from(root),
            })
            .collect()
    }
}

/// Stable mirror name for a repository: its normalized origin, or the
/// checkout's directory name plus a path hash when it has no origin.
pub(crate) fn repo_key(origin_url: Option<&str>, repo_root: &Path) -> String {
    let base = match origin_url {
        Some(url) => normalize_remote_url(url),
        None => {
            use sha2::Digest;
            let digest = sha2::Sha256::digest(repo_root.to_string_lossy().as_bytes());
            let name = repo_root
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "repo".into());
            format!("local/{name}-{}", hex8(&digest))
        }
    };
    base.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim_matches('_')
        .to_string()
}

fn hex8(bytes: &[u8]) -> String {
    bytes.iter().take(4).map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn mirror_url(remote: &str, key: &str) -> String {
    format!("{}/{key}.git", remote.trim_end_matches('/'))
}

/// `host:path` (not a Windows drive or URL) is an SSH target.
fn ssh_target(remote: &str) -> Option<(&str, &str)> {
    if remote.contains("://") {
        return None;
    }
    let (host, path) = remote.split_once(':')?;
    (host.len() > 1 && !host.contains('/')).then_some((host, path))
}

/// SSH options so a sleeping or unreachable peer fails fast.
const SSH_COMMAND: &str = "ssh -o BatchMode=yes -o ConnectTimeout=3";

fn mirror_git(dir: &Path) -> Git {
    Git::new(dir).with_env("GIT_SSH_COMMAND", SSH_COMMAND)
}

fn create_bare(url: &str) -> Result<(), String> {
    match ssh_target(url) {
        Some((host, path)) => {
            let status = std::process::Command::new("ssh")
                .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=3", host])
                .args(["git", "init", "--bare", "-q", path])
                .stdin(std::process::Stdio::null())
                .output()
                .map_err(|err| err.to_string())?;
            if status.status.success() {
                Ok(())
            } else {
                Err(String::from_utf8_lossy(&status.stderr).trim().to_string())
            }
        }
        None => {
            std::fs::create_dir_all(url).map_err(|err| err.to_string())?;
            Git::new(url)
                .run(&["init", "--bare", "-q"])
                .map(|_| ())
                .map_err(|err| err.to_string())
        }
    }
}

fn looks_missing(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("does not appear to be a git repository")
        || message.contains("not a git repository")
        || message.contains("no such file or directory")
}

/// Push handoff refs of one repository to its mirror, creating the mirror on
/// first use. `refs` are full ref names under `refs/herdr/`.
pub(crate) fn push(remote: &str, repo: &RepoInfo, refs: &[String]) -> Result<String, String> {
    let url = mirror_url(remote, &repo_key(repo.origin_url.as_deref(), &repo.root));
    let mut args = vec!["push", "--quiet", "--force", "--no-verify", url.as_str()];
    let specs: Vec<String> = refs
        .iter()
        .filter(|name| name.starts_with("refs/herdr/"))
        .map(|name| format!("{name}:{name}"))
        .collect();
    if specs.is_empty() {
        return Ok(url);
    }
    args.extend(specs.iter().map(String::as_str));
    let git = mirror_git(&repo.root);
    match git.run(&args) {
        Ok(_) => Ok(url),
        Err(err) if looks_missing(&err.message) => {
            create_bare(&url)?;
            git.run(&args).map(|_| url).map_err(|err| err.to_string())
        }
        Err(err) => Err(err.to_string()),
    }
}

/// A checkpoint found in a mirror, fetched into `refs/herdr/mirror/*`.
#[derive(Debug, Clone)]
pub(crate) struct MirroredCheckpoint {
    pub ref_name: String,
    pub meta_commit: String,
    pub bundle: super::checkpoint::HandoffBundle,
}

pub(crate) const MIRROR_FETCH_PREFIX: &str = "refs/herdr/mirror/";

/// Fetch every handoff checkpoint of `repo_root`'s repository from its
/// mirror without touching local handoff refs, newest first.
pub(crate) fn fetch_checkpoints(
    remote: &str,
    repo_root: &Path,
) -> Result<(String, Vec<MirroredCheckpoint>), String> {
    let repo = super::checkpoint::repo_info(repo_root).map_err(|err| err.to_string())?;
    let url = mirror_url(remote, &repo_key(repo.origin_url.as_deref(), &repo.root));
    let git = mirror_git(&repo.root);
    let _ = git.run(&[
        "for-each-ref",
        "--format=delete %(refname)",
        MIRROR_FETCH_PREFIX,
    ]);
    git.run(&[
        "fetch",
        "--quiet",
        "--no-tags",
        "--prune",
        &url,
        &format!("+{REF_PREFIX}*:{MIRROR_FETCH_PREFIX}*"),
    ])
    .map_err(|err| {
        if looks_missing(&err.message) {
            format!("no checkpoints for this repository in {url}")
        } else {
            err.to_string()
        }
    })?;
    let listing = git
        .run(&[
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            MIRROR_FETCH_PREFIX,
        ])
        .map_err(|err| err.to_string())?;
    let mut found = Vec::new();
    for line in listing.lines() {
        let Some((commit, local_ref)) = line.split_once(' ') else {
            continue;
        };
        let Some(key) = local_ref.strip_prefix(MIRROR_FETCH_PREFIX) else {
            continue;
        };
        match super::checkpoint::read_bundle(&git, commit) {
            Ok(bundle) => found.push(MirroredCheckpoint {
                ref_name: super::checkpoint::ref_name(key),
                meta_commit: commit.to_string(),
                bundle,
            }),
            Err(err) => tracing::debug!(err = %err, local_ref, "skipping unreadable checkpoint"),
        }
    }
    found.sort_by_key(|c| std::cmp::Reverse(c.bundle.created_at_ms));
    Ok((url, found))
}

/// Budget for the pre-sleep job; logind's default delay cap is 5 seconds.
pub(crate) const SLEEP_SYNC_BUDGET: Duration = Duration::from_millis(4500);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_parses_and_defaults_sleep_sync_to_remote_presence() {
        assert_eq!(HandoffConfig::parse("").unwrap(), HandoffConfig::default());
        assert!(!HandoffConfig::default().sleep_sync_enabled());
        let config = HandoffConfig::parse(
            "remote = \"homelab:/srv/m\"\nrepo_roots = [\"~/projects\", \"/opt/src\"]\n",
        )
        .unwrap();
        assert!(config.sleep_sync_enabled());
        assert_eq!(
            config.repo_roots(Path::new("/home/me")),
            vec![
                PathBuf::from("/home/me/projects"),
                PathBuf::from("/opt/src")
            ]
        );
        let off = HandoffConfig::parse("remote = \"x:/m\"\nsleep_sync = false\n").unwrap();
        assert!(!off.sleep_sync_enabled());
        assert!(HandoffConfig::parse("remtoe = \"typo\"").is_err());
    }

    #[test]
    fn repo_keys_are_flat_and_stable() {
        assert_eq!(
            repo_key(Some("git@github.com:Me/app.git"), Path::new("/x")),
            "github.com_Me_app"
        );
        assert_eq!(
            repo_key(Some("https://github.com/Me/app"), Path::new("/y")),
            "github.com_Me_app"
        );
        let local = repo_key(None, Path::new("/home/me/scratch"));
        assert!(local.starts_with("local_scratch-"), "{local}");
        assert_eq!(local, repo_key(None, Path::new("/home/me/scratch")));
        assert_eq!(mirror_url("homelab:/srv/m/", "k"), "homelab:/srv/m/k.git");
    }

    #[test]
    fn ssh_targets_are_distinguished_from_paths() {
        assert_eq!(ssh_target("homelab:/srv/m"), Some(("homelab", "/srv/m")));
        assert_eq!(ssh_target("me@box:mirror"), Some(("me@box", "mirror")));
        assert_eq!(ssh_target("/mnt/mirror"), None);
        assert_eq!(ssh_target("C:/mirror"), None);
        assert_eq!(ssh_target("ssh://box/srv"), None);
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(status.status.success(), "{args:?}: {:?}", status);
    }

    #[test]
    fn push_creates_a_local_mirror_and_fetch_reads_it_back() {
        let root = std::env::temp_dir().join(format!(
            "herdr-mirror-test-{}-{}",
            std::process::id(),
            super::super::now_ms()
        ));
        let source = root.join("source");
        let other = root.join("other");
        let remote = root.join("mirror");
        std::fs::create_dir_all(&source).unwrap();
        git(&source, &["init", "-q", "-b", "main"]);
        git(
            &source,
            &["remote", "add", "origin", "https://example.com/me/app.git"],
        );
        std::fs::write(source.join("a"), "1").unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "-qm", "base"]);
        std::fs::write(source.join("a"), "2").unwrap();

        let session = crate::api::schema::AgentSessionInfo {
            source: "herdr:claude".into(),
            agent: "claude".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Id,
            value: "s1".into(),
        };
        let bundle = crate::api::schema::AgentHandoffBundle {
            version: super::super::checkpoint::BUNDLE_VERSION,
            session,
            cwd_rel: String::new(),
            source_cwd: source.to_string_lossy().into_owned(),
            source_repo_root: String::new(),
            source_home: None,
            origin_url: None,
            branch: None,
            head: String::new(),
            machine: Some("desk".into()),
            created_at_ms: 7,
            generation: 7,
            transcript_files: Vec::new(),
        };
        let info =
            super::super::checkpoint::create_checkpoint(&source, "claude-1", bundle, &[]).unwrap();
        let repo = super::super::checkpoint::repo_info(&source).unwrap();
        let remote_str = remote.to_string_lossy().into_owned();
        let url = push(&remote_str, &repo, std::slice::from_ref(&info.ref_name)).unwrap();
        assert!(url.ends_with("example.com_me_app.git"), "{url}");

        git(&root, &["clone", "-q", source.to_str().unwrap(), "other"]);
        git(
            &other,
            &["remote", "set-url", "origin", "git@example.com:me/app.git"],
        );
        let (fetched_url, found) = fetch_checkpoints(&remote_str, &other).unwrap();
        assert_eq!(fetched_url, url);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].ref_name, info.ref_name);
        assert_eq!(found[0].meta_commit, info.meta_commit);
        assert_eq!(found[0].bundle.machine.as_deref(), Some("desk"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
