//! The environment, read once at startup so the rest of to11y is a function
//! of it.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::creds::KeychainState;
use crate::model::Harness;
use crate::time;

#[derive(Clone, Debug, Default)]
pub struct Env {
    pub home: Option<PathBuf>,
    pub xdg_cache_home: Option<PathBuf>,
    pub claude_config_dir: Option<PathBuf>,
    pub codex_home: Option<PathBuf>,
    /// `FACTORY_HOME`: the Factory folder in place of `~/.factory`.
    pub factory_home: Option<PathBuf>,
    /// `GEMINI_HOME`: the Gemini folder in place of `~/.gemini`. T3 Code
    /// sets it for the agy it runs, and agy's children inherit it.
    pub gemini_home: Option<PathBuf>,
    /// `TO11Y_PROFILES`: explicit account profiles, as comma-separated
    /// `<harness>:<label>=<abs_path>` entries.
    pub profiles: Option<String>,
    pub dbus_address: Option<String>,
    /// The program that reads the macOS Keychain: `/usr/bin/security` on
    /// macOS, nothing elsewhere. In debug builds `TO11Y_SECURITY` names it
    /// instead, and a value that isn't an absolute path means no Keychain,
    /// so tests never reach the real one.
    pub security: Option<PathBuf>,
    /// Whether the Keychain is unlocked and the session can show a dialog,
    /// in place of asking the Security framework. Only debug builds read
    /// it, from `TO11Y_KEYCHAIN_STATE`, and only beside a `TO11Y_SECURITY`
    /// stand-in, so the real `security` always follows the framework.
    pub keychain_state: Option<KeychainState>,
    /// `USER`: the login name, which Claude Code files its Keychain item
    /// under.
    pub user: Option<String>,
    pub path: Option<OsString>,
    /// Set in the environment of the `agy` that to11y starts, so a to11y
    /// started by that `agy` doesn't start another.
    pub no_agy: bool,
    /// `TO11Y_HARNESS`: the harness tools default to, over detection.
    pub harness: Option<String>,
    /// `TO11Y_NOW`, read only in debug builds.
    pub now: Option<i64>,
    /// `TO11Y_FIXTURES`, read only in debug builds.
    pub fixtures: Option<PathBuf>,
    /// `CLAUDE_CODE_SESSION_ID`, which Claude Code gives its MCP servers.
    /// Other harnesses started from inside Claude Code inherit it, so it
    /// only means something when Claude Code is the one calling.
    pub claude_session_id: Option<String>,
    /// The working directory to11y was started in. Codex and agy start
    /// their MCP servers in the session's directory.
    pub cwd: Option<PathBuf>,
    /// `TMPDIR`, grouped with `/tmp` when naming projects.
    pub tmpdir: Option<PathBuf>,
    /// When to11y started, in Unix seconds.
    pub started: Option<i64>,
    /// to11y's process id, and where the processes are listed (`/proc`).
    /// The session tool walks up from it to the Claude Code that started
    /// to11y.
    pub pid: Option<u32>,
    pub proc_dir: Option<PathBuf>,
    /// Whether to11y runs one tool from the command line, so no harness
    /// started it.
    pub cli: bool,
}

impl Env {
    pub fn from_process() -> Self {
        let mut env = Self::from_vars(|name| std::env::var_os(name));
        let replaced = cfg!(debug_assertions) && std::env::var_os("TO11Y_SECURITY").is_some();
        if cfg!(target_os = "macos") && !replaced {
            env.security = Some(PathBuf::from("/usr/bin/security"));
            env.keychain_state = None;
        }
        env.cwd = std::env::current_dir().ok();
        env.started = Some(env.now());
        env.pid = Some(std::process::id());
        env.proc_dir = Some(PathBuf::from("/proc"));
        env
    }

    /// Unset and empty variables are the same. Relative paths are ignored,
    /// as the XDG spec says.
    pub fn from_vars(var: impl Fn(&str) -> Option<OsString>) -> Self {
        let text = |name: &str| {
            var(name)
                .filter(|value| !value.is_empty())
                .and_then(|value| value.into_string().ok())
        };
        let dir = |name: &str| {
            var(name)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        };
        let mut env = Env {
            home: dir("HOME"),
            xdg_cache_home: dir("XDG_CACHE_HOME"),
            claude_config_dir: dir("CLAUDE_CONFIG_DIR"),
            codex_home: dir("CODEX_HOME"),
            factory_home: dir("FACTORY_HOME"),
            gemini_home: dir("GEMINI_HOME"),
            profiles: text("TO11Y_PROFILES"),
            dbus_address: text("DBUS_SESSION_BUS_ADDRESS"),
            security: None,
            keychain_state: None,
            user: text("USER"),
            path: var("PATH").filter(|value| !value.is_empty()),
            no_agy: var("TO11Y_NO_AGY").is_some_and(|value| !value.is_empty()),
            harness: text("TO11Y_HARNESS"),
            now: None,
            fixtures: None,
            claude_session_id: text("CLAUDE_CODE_SESSION_ID"),
            cwd: None,
            tmpdir: dir("TMPDIR"),
            started: None,
            pid: None,
            proc_dir: None,
            cli: false,
        };
        if cfg!(debug_assertions) {
            env.now = text("TO11Y_NOW").and_then(|value| time::parse(&value));
            env.fixtures = dir("TO11Y_FIXTURES");
            env.security = dir("TO11Y_SECURITY");
            env.keychain_state =
                text("TO11Y_KEYCHAIN_STATE").and_then(|value| KeychainState::parse(&value));
        }
        env
    }

    pub fn now(&self) -> i64 {
        self.now.unwrap_or_else(time::now)
    }

    fn in_home(&self, relative: &str) -> Option<PathBuf> {
        self.home.as_ref().map(|home| home.join(relative))
    }

    pub fn claude_dir(&self) -> Option<PathBuf> {
        self.claude_config_dir
            .clone()
            .or_else(|| self.in_home(".claude"))
    }

    /// Claude Code's settings file, which also holds its last usage
    /// reading: in `$CLAUDE_CONFIG_DIR` when that is set, else in the home
    /// directory, not in `~/.claude`.
    pub fn claude_json(&self) -> Option<PathBuf> {
        match &self.claude_config_dir {
            Some(dir) => Some(dir.join(".claude.json")),
            None => self.in_home(".claude.json"),
        }
    }

    pub fn codex_dir(&self) -> Option<PathBuf> {
        self.codex_home.clone().or_else(|| self.in_home(".codex"))
    }

    pub fn factory_dir(&self) -> Option<PathBuf> {
        self.factory_home
            .clone()
            .or_else(|| self.in_home(".factory"))
    }

    pub fn gemini_dir(&self) -> Option<PathBuf> {
        self.gemini_home.clone().or_else(|| self.in_home(".gemini"))
    }

    pub fn antigravity_dir(&self) -> Option<PathBuf> {
        self.gemini_dir().map(|dir| dir.join("antigravity"))
    }

    /// Whether Antigravity is pointed at a `GEMINI_HOME` other than
    /// `~/.gemini`, isolating it from the standalone sign-in, keyring,
    /// and logs.
    pub fn antigravity_isolated(&self) -> bool {
        self.gemini_home.as_ref().is_some_and(|dir| {
            self.in_home(".gemini")
                .is_none_or(|default| normalize_path(dir) != normalize_path(&default))
        })
    }

    /// Where the Antigravity CLI keeps its conversations, and its sign-in
    /// when it doesn't use the keyring: `antigravity-cli`, and
    /// `antigravity-acp` for agy run as an ACP agent, as T3 Code runs it.
    /// Uses `GEMINI_HOME` when set, else `~/.gemini`.
    pub fn antigravity_cli_dirs(&self) -> Vec<PathBuf> {
        let Some(gemini) = self.gemini_dir() else {
            return Vec::new();
        };
        ["antigravity-cli", "antigravity-acp"]
            .into_iter()
            .map(|app| gemini.join(app))
            .collect()
    }

    /// The profile folder for `harness`.
    pub fn profile_dir(&self, harness: Harness) -> Option<PathBuf> {
        match harness {
            Harness::ClaudeCode => self.claude_dir(),
            Harness::Codex => self.codex_dir(),
            Harness::Droid => self.factory_dir(),
            Harness::Antigravity => self.gemini_dir(),
        }
    }

    /// Whether `harness` uses its default home directory (or has no folder).
    pub fn is_default_profile(&self, harness: Harness) -> bool {
        let Some(path) = self.profile_dir(harness) else {
            return true;
        };
        self.default_dir(harness)
            .is_some_and(|default| normalize_path(&path) == normalize_path(&default))
    }

    /// A privacy-safe cache key for `harness`. Default directories use the
    /// plain harness name; non-default overrides add an FNV-1a hash of the
    /// normalized directory path so accounts never share a cache file.
    pub fn cache_key(&self, harness: Harness) -> String {
        let Some(path) = self.profile_dir(harness) else {
            return harness.name().to_owned();
        };
        let normalized = normalize_path(&path);
        if self
            .default_dir(harness)
            .is_some_and(|default| normalized == normalize_path(&default))
        {
            return harness.name().to_owned();
        }
        format!(
            "{}-{:016x}",
            harness.name(),
            fnv1a_64(normalized.as_os_str().as_bytes())
        )
    }

    pub(crate) fn default_dir(&self, harness: Harness) -> Option<PathBuf> {
        let name = match harness {
            Harness::ClaudeCode => ".claude",
            Harness::Codex => ".codex",
            Harness::Droid => ".factory",
            Harness::Antigravity => ".gemini",
        };
        self.in_home(name)
    }

    /// When to11y started: the test clock if set, else the real start.
    pub fn started(&self) -> i64 {
        self.started.unwrap_or_else(|| self.now())
    }

    pub fn cache_dir(&self) -> Option<PathBuf> {
        self.xdg_cache_home
            .clone()
            .or_else(|| self.in_home(".cache"))
            .map(|dir| dir.join("to11y"))
    }

    /// The first executable file called `name` on `PATH`.
    pub fn find_program(&self, name: &str) -> Option<PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        let path = self.path.as_ref()?;
        std::env::split_paths(path)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(name))
            .find(|file| {
                Path::new(file)
                    .metadata()
                    .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            })
    }
}

/// Normalizes `path` by canonicalizing existing paths (or the deepest
/// existing ancestor after resolving `.` and `..` lexically) so symlinks
/// and relative segments match across profiles and cache keys.
pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let lexical = lexical_normalize(path);
    let mut tail = Vec::new();
    let mut current = lexical.as_path();
    loop {
        if let Ok(canon) = std::fs::canonicalize(current) {
            let mut out = canon;
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return out;
        }
        let (Some(name), Some(parent)) = (current.file_name(), current.parent()) else {
            break;
        };
        tail.push(name);
        current = parent;
    }
    lexical
}

fn lexical_normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.has_root() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// 64-bit FNV-1a hash, used for opaque cache keys and disambiguated profile
/// labels.
pub(crate) fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(vars: &[(&str, &str)]) -> Env {
        let vars: Vec<(String, OsString)> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), OsString::from(v)))
            .collect();
        Env::from_vars(|name| {
            vars.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        })
    }

    #[test]
    fn directories_default_to_the_home_directory() {
        let env = env(&[("HOME", "/home/u")]);
        assert_eq!(env.claude_dir(), Some("/home/u/.claude".into()));
        assert_eq!(env.codex_dir(), Some("/home/u/.codex".into()));
        assert_eq!(env.factory_dir(), Some("/home/u/.factory".into()));
        assert_eq!(env.cache_dir(), Some("/home/u/.cache/to11y".into()));
    }

    #[test]
    fn variables_override_the_defaults() {
        let env = env(&[
            ("HOME", "/home/u"),
            ("CLAUDE_CONFIG_DIR", "/c"),
            ("CODEX_HOME", "/x"),
            ("FACTORY_HOME", "/f"),
            ("XDG_CACHE_HOME", "/cache"),
            ("TO11Y_PROFILES", "codex:work=/w"),
        ]);
        assert_eq!(env.claude_dir(), Some("/c".into()));
        assert_eq!(env.codex_dir(), Some("/x".into()));
        assert_eq!(env.factory_dir(), Some("/f".into()));
        assert_eq!(env.cache_dir(), Some("/cache/to11y".into()));
        assert_eq!(env.profiles.as_deref(), Some("codex:work=/w"));
    }

    #[test]
    fn relative_and_empty_values_are_ignored() {
        let env = env(&[
            ("HOME", "/home/u"),
            ("XDG_CACHE_HOME", "cache"),
            ("FACTORY_HOME", "relative"),
            ("GEMINI_HOME", ""),
            ("TO11Y_HARNESS", ""),
        ]);
        assert_eq!(env.cache_dir(), Some("/home/u/.cache/to11y".into()));
        assert_eq!(env.factory_dir(), Some("/home/u/.factory".into()));
        assert_eq!(env.gemini_home, None);
        assert_eq!(env.harness, None);
        assert_eq!(super::Env::from_vars(|_| None).cache_dir(), None);
    }

    #[test]
    fn an_isolated_gemini_home_excludes_the_default_antigravity_folders() {
        let plain = env(&[("HOME", "/home/u")]);
        assert!(!plain.antigravity_isolated());
        assert_eq!(
            plain.antigravity_cli_dirs(),
            [
                PathBuf::from("/home/u/.gemini/antigravity-cli"),
                PathBuf::from("/home/u/.gemini/antigravity-acp"),
            ]
        );
        let t3 = env(&[("HOME", "/home/u"), ("GEMINI_HOME", "/t3/profile")]);
        assert!(t3.antigravity_isolated());
        assert_eq!(t3.antigravity_dir(), Some("/t3/profile/antigravity".into()));
        assert_eq!(
            t3.antigravity_cli_dirs(),
            [
                PathBuf::from("/t3/profile/antigravity-cli"),
                PathBuf::from("/t3/profile/antigravity-acp"),
            ]
        );
        let same = env(&[("HOME", "/home/u"), ("GEMINI_HOME", "/home/u/.gemini/")]);
        assert!(!same.antigravity_isolated());
        assert_eq!(
            same.antigravity_cli_dirs(),
            [
                PathBuf::from("/home/u/.gemini/antigravity-cli"),
                PathBuf::from("/home/u/.gemini/antigravity-acp"),
            ]
        );
        let no_home = env(&[("GEMINI_HOME", "/t3/profile")]);
        assert!(no_home.antigravity_isolated());
        assert_eq!(
            no_home.antigravity_cli_dirs(),
            [
                PathBuf::from("/t3/profile/antigravity-cli"),
                PathBuf::from("/t3/profile/antigravity-acp"),
            ]
        );
        assert!(env(&[]).antigravity_cli_dirs().is_empty());
    }

    #[test]
    fn cache_keys_keep_default_names_and_hash_overridden_profiles() {
        let plain = env(&[("HOME", "/home/u")]);
        for harness in Harness::ALL {
            assert_eq!(plain.cache_key(harness), harness.name());
        }
        let empty = env(&[]);
        for harness in Harness::ALL {
            assert_eq!(empty.cache_key(harness), harness.name());
        }
        let explicit_default = env(&[
            ("HOME", "/home/u"),
            ("CLAUDE_CONFIG_DIR", "/home/u/.claude/"),
            ("CODEX_HOME", "/home/u/.codex/"),
            ("FACTORY_HOME", "/home/u/.factory/"),
            ("GEMINI_HOME", "/home/u/.gemini/"),
        ]);
        for harness in Harness::ALL {
            assert_eq!(explicit_default.cache_key(harness), harness.name());
        }
        let a = env(&[
            ("HOME", "/home/u"),
            ("CLAUDE_CONFIG_DIR", "/profiles/secret-work/claude"),
            ("CODEX_HOME", "/profiles/secret-work/codex"),
            ("FACTORY_HOME", "/profiles/secret-work/factory"),
            ("GEMINI_HOME", "/profiles/secret-work/gemini"),
        ]);
        let a_slash = env(&[
            ("HOME", "/home/u"),
            ("CODEX_HOME", "/profiles/secret-work/codex/"),
        ]);
        assert_eq!(
            a.cache_key(Harness::Codex),
            a_slash.cache_key(Harness::Codex)
        );
        let b = env(&[
            ("HOME", "/home/u"),
            ("CLAUDE_CONFIG_DIR", "/profiles/other/claude"),
            ("CODEX_HOME", "/profiles/other/codex"),
            ("FACTORY_HOME", "/profiles/other/factory"),
            ("GEMINI_HOME", "/profiles/other/gemini"),
        ]);
        for harness in Harness::ALL {
            let key_a = a.cache_key(harness);
            let key_b = b.cache_key(harness);
            assert_ne!(key_a, harness.name());
            assert_ne!(key_a, key_b);
            assert!(key_a.starts_with(&format!("{}-", harness.name())));
            assert_eq!(key_a.len(), harness.name().len() + 1 + 16);
            assert!(!key_a.contains("secret-work"), "{key_a}");
            assert!(!key_a.contains('/'), "{key_a}");
        }
        assert_eq!(
            a.profile_dir(Harness::Droid),
            Some("/profiles/secret-work/factory".into())
        );
        assert_eq!(
            a.profile_dir(Harness::Antigravity),
            Some("/profiles/secret-work/gemini".into())
        );
    }

    #[test]
    fn fnv1a_matches_standard_test_vectors() {
        assert_eq!(fnv1a_64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a_64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a_64(b"foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn symlinks_and_parent_segments_normalize_for_cache_and_isolation() {
        use std::os::unix::fs::symlink;

        let dir = crate::testing::TempDir::new("env-normalize");
        dir.write("real/codex/auth.json", "{}");
        dir.write("real/gemini/antigravity-cli/x", "");
        let link_codex = dir.path().join("link-codex");
        symlink(dir.path().join("real/codex"), &link_codex).unwrap();
        let home_gemini = dir.path().join("home/.gemini");
        std::fs::create_dir_all(dir.path().join("home")).unwrap();
        symlink(dir.path().join("real/gemini"), &home_gemini).unwrap();

        let canonical_codex = Env {
            home: Some(dir.path().join("home")),
            codex_home: Some(dir.path().join("real/codex")),
            ..Env::default()
        };
        let symlinked_codex = Env {
            home: Some(dir.path().join("home")),
            codex_home: Some(link_codex.clone()),
            ..Env::default()
        };
        let dotted_codex = Env {
            home: Some(dir.path().join("home")),
            codex_home: Some(dir.path().join("real/sub/../codex")),
            ..Env::default()
        };
        let non_existent_dotted = Env {
            home: Some(dir.path().join("home")),
            codex_home: Some(link_codex.join("sub/../missing")),
            ..Env::default()
        };
        let non_existent_clean = Env {
            home: Some(dir.path().join("home")),
            codex_home: Some(dir.path().join("real/codex/missing")),
            ..Env::default()
        };
        assert_eq!(
            canonical_codex.cache_key(Harness::Codex),
            symlinked_codex.cache_key(Harness::Codex)
        );
        assert_eq!(
            canonical_codex.cache_key(Harness::Codex),
            dotted_codex.cache_key(Harness::Codex)
        );
        assert_eq!(
            non_existent_dotted.cache_key(Harness::Codex),
            non_existent_clean.cache_key(Harness::Codex)
        );

        let symlinked_gemini = Env {
            home: Some(dir.path().join("home")),
            gemini_home: Some(dir.path().join("real/gemini")),
            ..Env::default()
        };
        let dotted_gemini = Env {
            home: Some(dir.path().join("home")),
            gemini_home: Some(dir.path().join("home/.gemini/sub/..")),
            ..Env::default()
        };
        assert!(!symlinked_gemini.antigravity_isolated());
        assert!(!dotted_gemini.antigravity_isolated());
        assert!(symlinked_gemini.is_default_profile(Harness::Antigravity));
        assert!(dotted_gemini.is_default_profile(Harness::Antigravity));
        assert_eq!(
            symlinked_gemini.cache_key(Harness::Antigravity),
            "antigravity"
        );
        assert_eq!(dotted_gemini.cache_key(Harness::Antigravity), "antigravity");
    }

    #[test]
    fn to11y_security_names_the_keychain_program_or_none() {
        assert_eq!(env(&[("HOME", "/home/u")]).security, None);
        let stub = env(&[("TO11Y_SECURITY", "/stub/security"), ("USER", "u")]);
        assert_eq!(stub.security, Some("/stub/security".into()));
        assert_eq!(stub.user.as_deref(), Some("u"));
        assert_eq!(env(&[("TO11Y_SECURITY", "none")]).security, None);
    }

    #[test]
    fn to11y_keychain_state_stands_in_for_the_security_framework() {
        let state = |value: &str| env(&[("TO11Y_KEYCHAIN_STATE", value)]).keychain_state;
        assert_eq!(env(&[]).keychain_state, None);
        assert_eq!(
            state("locked,graphic"),
            Some(KeychainState {
                unlocked: Some(false),
                graphic: Some(true),
            })
        );
        assert_eq!(
            state("unlocked"),
            Some(KeychainState {
                unlocked: Some(true),
                graphic: None,
            })
        );
        assert_eq!(state("no-graphic").unwrap().graphic, Some(false));
        assert_eq!(state("locked,ajar"), None);
    }

    #[test]
    fn the_test_clock_is_read_in_debug_builds() {
        let env = env(&[("TO11Y_NOW", "2026-11-23T14:31:10Z")]);
        assert_eq!(env.now(), 1_795_444_270);
    }
}
