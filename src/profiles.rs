//! Multiple accounts per harness: explicit profiles from `TO11Y_PROFILES`,
//! T3 Code Antigravity provider folders under `$HOME/.t3/userdata/providers/`,
//! and the active process override.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::env::{Env, fnv1a_64};
use crate::model::Harness;

/// One account profile for a harness.
#[derive(Clone, Debug)]
pub struct Profile {
    /// Stable, privacy-safe label (`default`, user alias, `t3-<6hex>`, or
    /// `active`).
    pub name: String,
    /// Whether this profile matches the process's active directory for the
    /// harness.
    pub active: bool,
    /// Environment scoped to this profile's directory.
    pub env: Env,
}

/// All profiles for `harness`, in stable order, with one marked `active`.
pub fn list(env: &Env, harness: Harness) -> Vec<Profile> {
    let explicit = parse_explicit(env.profiles.as_deref(), harness);
    let mut used_labels: HashSet<String> = HashSet::from(["default".to_owned()]);
    let mut explicit_paths: Vec<PathBuf> = Vec::new();
    for (label, path) in &explicit {
        used_labels.insert(label.clone());
        explicit_paths.push(canonical_or_norm(path));
    }

    let discovered = if harness == Harness::Antigravity {
        discover_t3(env, &explicit_paths, &mut used_labels)
    } else {
        Vec::new()
    };

    let default_path = default_dir(env, harness).map(|p| canonical_or_norm(&p));
    let override_path = override_dir(env, harness).map(canonical_or_norm);
    let override_differs = match (&override_path, &default_path) {
        (Some(over), Some(def)) => over != def,
        (Some(_), None) => true,
        (None, _) => false,
    };

    let mut listed_paths: Vec<PathBuf> = Vec::new();
    let default_claimed = default_path
        .as_ref()
        .is_some_and(|def| explicit_paths.iter().any(|p| p == def));
    let has_other = !discovered.is_empty() || !explicit.is_empty() || override_differs;

    let mut entries: Vec<(String, Option<PathBuf>, Env)> = Vec::new();
    if !default_claimed && (!has_other || default_exists(env, harness)) {
        if let Some(def) = &default_path {
            listed_paths.push(def.clone());
        }
        entries.push((
            "default".to_owned(),
            default_path.clone(),
            env_with_dir(env, harness, None),
        ));
    }

    for (label, path) in discovered {
        let key = canonical_or_norm(&path);
        if !listed_paths.contains(&key) {
            listed_paths.push(key.clone());
            entries.push((label, Some(key), env_with_dir(env, harness, Some(path))));
        }
    }

    for (label, path) in explicit {
        let key = canonical_or_norm(&path);
        if !listed_paths.contains(&key) {
            listed_paths.push(key.clone());
            entries.push((label, Some(key), env_with_dir(env, harness, Some(path))));
        }
    }

    if override_differs
        && let (Some(raw), Some(key)) = (override_dir(env, harness), &override_path)
        && !listed_paths.contains(key)
    {
        let label = unique_label(&mut used_labels, "active");
        listed_paths.push(key.clone());
        entries.push((
            label,
            Some(key.clone()),
            env_with_dir(env, harness, Some(raw.to_path_buf())),
        ));
    }

    let current = override_path.or(default_path);
    let mut profiles: Vec<Profile> = entries
        .into_iter()
        .map(|(name, key, profile_env)| {
            let active = current.is_some() && key == current;
            Profile {
                name,
                active,
                env: profile_env,
            }
        })
        .collect();

    if !profiles.iter().any(|p| p.active)
        && let Some(first) = profiles.first_mut()
    {
        first.active = true;
    }

    profiles
}

/// Resolves a single profile for `harness`, and says whether results should
/// include a `"profile"` label.
pub fn select(
    env: &Env,
    harness: Harness,
    requested: Option<&str>,
) -> Result<(Profile, bool), String> {
    let profiles = list(env, harness);
    if let Some(name) = requested {
        if let Some(found) = profiles.iter().find(|p| p.name == name) {
            let show = profiles.len() > 1 || found.name != "default";
            return Ok((found.clone(), show));
        }
        if name == "default" {
            let profile = Profile {
                name: "default".to_owned(),
                active: false,
                env: env_with_dir(env, harness, None),
            };
            return Ok((profile, true));
        }
        let available: Vec<&str> = profiles.iter().map(|p| p.name.as_str()).collect();
        return Err(format!(
            "Unknown profile {name} for {}. Available profiles: {}.",
            harness.name(),
            available.join(", ")
        ));
    }
    let selected = profiles
        .iter()
        .find(|p| p.active)
        .unwrap_or(&profiles[0])
        .clone();
    let show = profiles.len() > 1 || selected.name != "default";
    Ok((selected, show))
}

/// Parses `TO11Y_PROFILES` entries for `harness`, ignoring malformed entries,
/// invalid labels, relative paths, and duplicate labels or paths.
fn parse_explicit(raw: Option<&str>, harness: Harness) -> Vec<(String, PathBuf)> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen_labels: HashSet<String> = HashSet::new();
    let mut seen_paths: Vec<PathBuf> = Vec::new();
    for segment in raw.split(',') {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }
        let Some((left, path_text)) = segment.split_once('=') else {
            continue;
        };
        let Some((harness_name, label)) = left.split_once(':') else {
            continue;
        };
        if Harness::parse(harness_name) != Some(harness) {
            continue;
        }
        if !valid_label(label) || seen_labels.contains(label) {
            continue;
        }
        let path = PathBuf::from(path_text);
        if !path.is_absolute() {
            continue;
        }
        let key = canonical_or_norm(&path);
        if seen_paths.contains(&key) {
            continue;
        }
        seen_labels.insert(label.to_owned());
        seen_paths.push(key);
        out.push((label.to_owned(), path));
    }
    out
}

/// Valid profile label: 1..=32 ASCII lowercase letters, digits, `-`, or `_`,
/// starting with a letter or digit, and not `default`.
fn valid_label(label: &str) -> bool {
    if label.is_empty() || label.len() > 32 || label == "default" {
        return false;
    }
    let bytes = label.as_bytes();
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
}

/// Discovers T3 Code Antigravity provider folders under
/// `$HOME/.t3/userdata/providers/antigravity/`.
fn discover_t3(
    env: &Env,
    explicit_paths: &[PathBuf],
    used_labels: &mut HashSet<String>,
) -> Vec<(String, PathBuf)> {
    let Some(root) = env
        .home
        .as_ref()
        .map(|home| home.join(".t3/userdata/providers/antigravity"))
    else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut folders: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_dir() {
                return None;
            }
            let has_agy =
                path.join("antigravity-acp").is_dir() || path.join("antigravity-cli").is_dir();
            if !has_agy {
                return None;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            Some((name, path))
        })
        .collect();
    folders.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = Vec::new();
    for (folder_name, path) in folders {
        let key = canonical_or_norm(&path);
        if explicit_paths.contains(&key) {
            continue;
        }
        let base = t3_label(&folder_name);
        let label = unique_label(used_labels, &base);
        out.push((label, path));
    }
    out
}

/// Opaque `t3-<6hex>` label for a T3 Code provider folder. Uses the first 6
/// lowercase hex chars when the folder name is already a hex string of at
/// least 6 chars; otherwise hashes the name so nothing in it leaks.
fn t3_label(folder_name: &str) -> String {
    if folder_name.len() >= 6 && folder_name.bytes().all(|b| b.is_ascii_hexdigit()) {
        format!("t3-{}", folder_name[..6].to_ascii_lowercase())
    } else {
        let hash = fnv1a_64(folder_name.as_bytes()) & 0xff_ffff;
        format!("t3-{hash:06x}")
    }
}

/// Returns `base` if unused, else `base-2`, `base-3`, and so on, recording it
/// in `used`.
fn unique_label(used: &mut HashSet<String>, base: &str) -> String {
    if used.insert(base.to_owned()) {
        return base.to_owned();
    }
    for n in 2usize.. {
        let candidate = format!("{base}-{n}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!("unbounded counter")
}

fn default_dir(env: &Env, harness: Harness) -> Option<PathBuf> {
    let home = env.home.as_ref()?;
    Some(home.join(match harness {
        Harness::ClaudeCode => ".claude",
        Harness::Codex => ".codex",
        Harness::Droid => ".factory",
        Harness::Antigravity => ".gemini",
    }))
}

fn override_dir(env: &Env, harness: Harness) -> Option<&Path> {
    match harness {
        Harness::ClaudeCode => env.claude_config_dir.as_deref(),
        Harness::Codex => env.codex_home.as_deref(),
        Harness::Droid => env.factory_home.as_deref(),
        Harness::Antigravity => env.gemini_home.as_deref(),
    }
}

fn default_exists(env: &Env, harness: Harness) -> bool {
    let Some(dir) = default_dir(env, harness) else {
        return false;
    };
    match harness {
        Harness::ClaudeCode | Harness::Codex | Harness::Droid => dir.is_dir(),
        Harness::Antigravity => ["antigravity", "antigravity-cli", "antigravity-acp"]
            .into_iter()
            .any(|sub| dir.join(sub).is_dir()),
    }
}

fn env_with_dir(base: &Env, harness: Harness, dir: Option<PathBuf>) -> Env {
    let mut env = base.clone();
    match harness {
        Harness::ClaudeCode => env.claude_config_dir = dir,
        Harness::Codex => env.codex_home = dir,
        Harness::Droid => env.factory_home = dir,
        Harness::Antigravity => env.gemini_home = dir,
    }
    env
}

fn canonical_or_norm(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.components().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    fn home_env(dir: &TempDir) -> Env {
        Env {
            home: Some(dir.path().join("home")),
            ..Env::default()
        }
    }

    #[test]
    fn a_plain_home_has_one_default_profile() {
        let dir = TempDir::new("profiles-default");
        let env = home_env(&dir);
        for harness in Harness::ALL {
            let profiles = list(&env, harness);
            assert_eq!(profiles.len(), 1);
            assert_eq!(profiles[0].name, "default");
            assert!(profiles[0].active);
            let (selected, show) = select(&env, harness, None).unwrap();
            assert_eq!(selected.name, "default");
            assert!(!show);
        }
    }

    #[test]
    fn explicit_profiles_parse_valid_entries_and_ignore_bad_ones() {
        let dir = TempDir::new("profiles-explicit");
        dir.write("home/.claude/settings.json", "{}");
        let work = dir.path().join("claude-work");
        let alt = dir.path().join("claude-alt");
        let codex_work = dir.path().join("codex-work");
        let factory_alt = dir.path().join("factory-alt");
        let long_label = "a".repeat(33);
        let max_label = "a".repeat(32);
        let max_dir = dir.path().join("claude-max");
        let spec = [
            "".to_owned(),
            format!("claude-code:work={}", work.display()),
            format!("claude-code:work={}", alt.display()), // duplicate label
            format!("claude-code:dup_path={}", work.display()), // duplicate path
            "claude-code:default=/abs/ignored".to_owned(),
            "claude-code:Upper=/abs/ignored".to_owned(),
            "claude-code:-dash=/abs/ignored".to_owned(),
            "claude-code:bad.char=/abs/ignored".to_owned(),
            format!("claude-code:{long_label}=/abs/ignored"),
            format!("claude-code:{max_label}={}", max_dir.display()),
            "claude-code:rel=relative/path".to_owned(),
            "cursor:work=/abs/ignored".to_owned(),
            "malformed".to_owned(),
            format!("codex:work={}", codex_work.display()),
            format!("droid:alt_1={}", factory_alt.display()),
        ]
        .join(",");
        let env = Env {
            profiles: Some(spec),
            ..home_env(&dir)
        };
        let claude = list(&env, Harness::ClaudeCode);
        let names: Vec<&str> = claude.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["default", "work", max_label.as_str()]);
        assert!(claude[0].active);
        assert_eq!(claude[1].env.claude_dir(), Some(work));

        let codex = list(&env, Harness::Codex);
        let names: Vec<&str> = codex.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["work"]);
        assert!(codex[0].active);
        assert_eq!(codex[0].env.codex_dir(), Some(codex_work));

        let droid = list(&env, Harness::Droid);
        assert_eq!(droid.len(), 1);
        assert_eq!(droid[0].name, "alt_1");
        assert_eq!(droid[0].env.factory_dir(), Some(factory_alt));
    }

    #[test]
    fn t3_code_antigravity_providers_are_discovered_with_opaque_labels() {
        let dir = TempDir::new("profiles-t3");
        let base = "home/.t3/userdata/providers/antigravity";
        dir.write(&format!("{base}/4ffd129e29358337/antigravity-acp/x"), "");
        dir.write(&format!("{base}/4ffd120000000001/antigravity-cli/x"), "");
        dir.write(
            &format!("{base}/alice@example.invalid/antigravity-acp/x"),
            "",
        );
        // Folder without antigravity-acp or antigravity-cli is ignored.
        dir.write(&format!("{base}/deadbeef9999/other/x"), "");
        let env = home_env(&dir);
        let profiles = list(&env, Harness::Antigravity);
        assert_eq!(profiles.len(), 3);
        let names: Vec<&str> = profiles.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names[0], "t3-4ffd12");
        assert_eq!(names[1], "t3-4ffd12-2");
        assert!(names[2].starts_with("t3-"), "{}", names[2]);
        assert_eq!(names[2].len(), 9);
        for name in &names {
            assert!(
                !name.contains("alice") && !name.contains("example"),
                "{name}"
            );
        }
        // Without ~/.gemini/antigravity*, default is omitted and first is active.
        assert!(profiles[0].active);
        assert!(!profiles[1].active);
    }

    #[test]
    fn explicit_alias_wins_over_t3_auto_discovery() {
        let dir = TempDir::new("profiles-t3-alias");
        let base = "home/.t3/userdata/providers/antigravity";
        dir.write(&format!("{base}/4ffd129e29358337/antigravity-acp/x"), "");
        dir.write(&format!("{base}/99aabbccddeeff00/antigravity-acp/x"), "");
        let aliased = dir.path().join(format!("{base}/4ffd129e29358337"));
        let env = Env {
            profiles: Some(format!("antigravity:work={}", aliased.display())),
            ..home_env(&dir)
        };
        let profiles = list(&env, Harness::Antigravity);
        let names: Vec<&str> = profiles.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["t3-99aabb", "work"]);
    }

    #[test]
    fn default_is_included_alongside_t3_when_default_directory_exists() {
        let dir = TempDir::new("profiles-t3-with-default");
        dir.write("home/.gemini/antigravity-cli/x", "");
        dir.write(
            "home/.t3/userdata/providers/antigravity/4ffd129e29358337/antigravity-acp/x",
            "",
        );
        let env = home_env(&dir);
        let profiles = list(&env, Harness::Antigravity);
        let names: Vec<&str> = profiles.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["default", "t3-4ffd12"]);
        assert!(profiles[0].active);
        assert_eq!(profiles[0].env.gemini_home, None);
    }

    #[test]
    fn an_active_override_matches_its_profile_or_adds_active() {
        let dir = TempDir::new("profiles-active");
        let t3_dir = dir
            .path()
            .join("home/.t3/userdata/providers/antigravity/4ffd129e29358337");
        dir.write(
            "home/.t3/userdata/providers/antigravity/4ffd129e29358337/antigravity-acp/x",
            "",
        );
        dir.write(
            "home/.t3/userdata/providers/antigravity/99aabbccddeeff00/antigravity-acp/x",
            "",
        );
        let env = Env {
            gemini_home: Some(t3_dir),
            ..home_env(&dir)
        };
        let (selected, show) = select(&env, Harness::Antigravity, None).unwrap();
        assert_eq!(selected.name, "t3-4ffd12");
        assert!(selected.active);
        assert!(show);

        // Unrecognized custom override adds an "active" profile.
        dir.write("home/.codex/auth.json", "{}");
        let custom = dir.path().join("custom-codex");
        let env = Env {
            codex_home: Some(custom.clone()),
            ..home_env(&dir)
        };
        let profiles = list(&env, Harness::Codex);
        let names: Vec<&str> = profiles.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["default", "active"]);
        assert!(!profiles[0].active);
        assert!(profiles[1].active);
        assert_eq!(profiles[0].env.codex_home, None);
        assert_eq!(profiles[1].env.codex_home, Some(custom));
    }

    #[test]
    fn select_allows_explicit_default_and_names_available_profiles_on_error() {
        let dir = TempDir::new("profiles-select");
        dir.write(
            "home/.t3/userdata/providers/antigravity/4ffd129e29358337/antigravity-acp/x",
            "",
        );
        let env = home_env(&dir);
        let (default, show) = select(&env, Harness::Antigravity, Some("default")).unwrap();
        assert_eq!(default.name, "default");
        assert_eq!(default.env.gemini_home, None);
        assert!(show);

        let err = select(&env, Harness::Antigravity, Some("nope")).unwrap_err();
        assert_eq!(
            err,
            "Unknown profile nope for antigravity. Available profiles: t3-4ffd12."
        );
    }
}
