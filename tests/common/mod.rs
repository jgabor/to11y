//! A sandbox for running the built binary: its own home and cache
//! directories, a cleared environment, and the committed fixtures in place
//! of logins and the network.

#![allow(dead_code)]

use std::path::{Path, PathBuf};

pub const BIN: &str = env!("CARGO_BIN_EXE_to11y");
pub const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");
/// The time the fixtures were captured at.
pub const NOW: &str = "2026-11-23T14:31:10Z";

pub struct Sandbox {
    root: PathBuf,
    fixtures: PathBuf,
    claude_session: Option<String>,
    now: String,
    extra: Vec<(String, PathBuf)>,
}

impl Sandbox {
    pub fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("to11y-it-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).unwrap();
        Sandbox {
            root,
            fixtures: PathBuf::from(FIXTURES),
            claude_session: None,
            now: NOW.to_owned(),
            extra: Vec::new(),
        }
    }

    /// Puts the fixture logs for all four harnesses in the home directory,
    /// and runs as Claude Code session `session`.
    pub fn with_logs(mut self, session: &str) -> Self {
        copy_dir(
            &Path::new(FIXTURES).join("logs/home"),
            &self.root.join("home"),
        );
        self.claude_session = Some(session.to_owned());
        self
    }

    /// Serves fixtures from a copy that the test can change.
    pub fn own_fixtures(mut self) -> Self {
        let dir = self.root.join("fixtures");
        std::fs::create_dir_all(&dir).unwrap();
        for entry in std::fs::read_dir(FIXTURES).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                std::fs::copy(entry.path(), dir.join(entry.file_name())).unwrap();
            }
        }
        self.fixtures = dir;
        self
    }

    /// Runs the binary at `now`, an RFC 3339 time, instead of `NOW`.
    pub fn at(mut self, now: &str) -> Self {
        self.now = now.to_owned();
        self
    }

    /// Sets an additional environment variable for the binary.
    pub fn env(mut self, key: &str, value: impl Into<PathBuf>) -> Self {
        self.extra.push((key.to_owned(), value.into()));
        self
    }

    /// Writes `text` at `relative` under `self.root`, creating parent folders.
    pub fn write(&self, relative: &str, text: &str) -> PathBuf {
        let path = self.root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, text).unwrap();
        path
    }

    /// Writes an executable shell script at `relative` under `self.root`.
    pub fn script(&self, relative: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = self.write(relative, &format!("#!/bin/sh\n{body}\n"));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    pub fn fixture(&self, name: &str, text: &str) {
        std::fs::write(self.fixtures.join(name), text).unwrap();
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The environment the binary runs with, and nothing else.
    pub fn vars(&self) -> Vec<(String, PathBuf)> {
        let mut vars = vec![
            ("HOME".to_owned(), self.root.join("home")),
            ("XDG_CACHE_HOME".to_owned(), self.root.join("cache")),
            ("TO11Y_FIXTURES".to_owned(), self.fixtures.clone()),
            ("TO11Y_NOW".to_owned(), PathBuf::from(&self.now)),
            // No Keychain: on macOS the binary would read the real one.
            ("TO11Y_SECURITY".to_owned(), PathBuf::from("none")),
        ];
        if let Some(session) = &self.claude_session {
            vars.push(("CLAUDE_CODE_SESSION_ID".to_owned(), PathBuf::from(session)));
        }
        vars.extend(self.extra.iter().cloned());
        vars
    }

    pub fn std_command(&self) -> std::process::Command {
        let mut command = std::process::Command::new(BIN);
        command.env_clear().envs(self.vars());
        command
    }

    pub fn tokio_command(&self) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(BIN);
        command.env_clear().envs(self.vars());
        command
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
