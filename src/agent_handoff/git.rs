//! Minimal synchronous git runner for handoff plumbing commands.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[derive(Debug)]
pub(crate) struct GitError {
    pub args: String,
    pub message: String,
}

impl std::fmt::Display for GitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "git {}: {}", self.args, self.message)
    }
}

impl std::error::Error for GitError {}

pub(crate) type GitResult<T> = Result<T, GitError>;

#[derive(Debug, Clone)]
pub(crate) struct Git {
    dir: PathBuf,
    env: Vec<(String, String)>,
}

/// Off-branch handoff commits use a fixed identity so they work without user config.
const IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "herdr handoff"),
    ("GIT_AUTHOR_EMAIL", "handoff@herdr.invalid"),
    ("GIT_COMMITTER_NAME", "herdr handoff"),
    ("GIT_COMMITTER_EMAIL", "handoff@herdr.invalid"),
];

impl Git {
    pub(crate) fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            env: Vec::new(),
        }
    }

    pub(crate) fn with_env(mut self, key: &str, value: impl Into<String>) -> Self {
        self.env.push((key.to_string(), value.into()));
        self
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(&self.dir)
            .args(["-c", "core.quotepath=off"])
            .args(args)
            .stdin(Stdio::null())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE");
        for (key, value) in IDENTITY {
            command.env(key, value);
        }
        for (key, value) in &self.env {
            command.env(key, value);
        }
        command
    }

    fn error(args: &[&str], message: impl Into<String>) -> GitError {
        GitError {
            args: args.join(" "),
            message: message.into(),
        }
    }

    /// Run and return trimmed stdout; non-zero exit is an error carrying stderr.
    pub(crate) fn run(&self, args: &[&str]) -> GitResult<String> {
        self.run_bytes(args)
            .map(|out| String::from_utf8_lossy(&out).trim_end().to_string())
    }

    pub(crate) fn run_bytes(&self, args: &[&str]) -> GitResult<Vec<u8>> {
        let output = self
            .command(args)
            .output()
            .map_err(|err| Self::error(args, err.to_string()))?;
        if output.status.success() {
            Ok(output.stdout)
        } else {
            Err(Self::error(
                args,
                String::from_utf8_lossy(&output.stderr).trim().to_string(),
            ))
        }
    }

    /// Run and report only whether it succeeded (for probes like `symbolic-ref -q`).
    pub(crate) fn probe(&self, args: &[&str]) -> Option<String> {
        self.run(args).ok()
    }

    pub(crate) fn run_with_input(&self, args: &[&str], input: &[u8]) -> GitResult<String> {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| Self::error(args, err.to_string()))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(input)
                .map_err(|err| Self::error(args, err.to_string()))?;
        }
        let output = child
            .wait_with_output()
            .map_err(|err| Self::error(args, err.to_string()))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout)
                .trim_end()
                .to_string())
        } else {
            Err(Self::error(
                args,
                String::from_utf8_lossy(&output.stderr).trim().to_string(),
            ))
        }
    }
}
