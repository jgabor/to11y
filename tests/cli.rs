//! The built binary run as a command: one tool, one JSON document on
//! stdout, and an exit status.

mod common;

use std::process::{Output, Stdio};

use common::Sandbox;
use serde_json::{Value, json};

fn run(sandbox: &Sandbox, args: &[&str]) -> Output {
    sandbox.std_command().args(args).output().unwrap()
}

/// The one JSON line on stdout, after checking that stderr is empty.
fn json_line(out: &Output) -> Value {
    let stdout = std::str::from_utf8(&out.stdout).unwrap();
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout.matches('\n').count(), 1, "{stdout}");
    assert!(stdout.ends_with('\n'));
    serde_json::from_str(stdout).unwrap()
}

#[test]
fn a_tool_prints_one_json_line_and_exits_0() {
    let sandbox = Sandbox::new("cli-ok");
    let out = run(&sandbox, &["usage_limits", "--harness", "codex"]);
    assert_eq!(out.status.code(), Some(0));
    let value = json_line(&out);
    assert_eq!(value["harness"], "codex");
    assert_eq!(value["windows"][0]["window"], "monthly");
}

#[test]
fn pretty_output_is_the_same_document_indented() {
    let sandbox = Sandbox::new("cli-pretty");
    let compact = json_line(&run(&sandbox, &["subscription_plan", "--harness=codex"]));
    let out = run(
        &sandbox,
        &["subscription_plan", "--harness=codex", "--pretty"],
    );
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.lines().count() > 1);
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), compact);
}

#[test]
fn an_error_result_exits_1_and_a_stale_one_exits_3() {
    let sandbox = Sandbox::new("cli-errors").own_fixtures();
    sandbox.fixture(
        "droid.json",
        r#"{"to11y_unavailable": {"kind": "keyring_locked"}}"#,
    );
    let out = run(&sandbox, &["usage_limits", "--harness", "droid"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(json_line(&out)["unavailable"], "keyring_locked");

    run(&sandbox, &["usage_limits", "--harness", "codex"]);
    sandbox.fixture(
        "codex.json",
        r#"{"to11y_unavailable": {"kind": "failed", "detail": "HTTP 500."}}"#,
    );
    let sandbox = sandbox.at("2026-11-23T14:33:10Z");
    let out = run(&sandbox, &["usage_limits", "--harness", "codex"]);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(json_line(&out)["stale"]["reason"], "failed");
}

/// Twenty hours after the fixtures were captured.
const LATER: &str = "2026-11-24T10:31:10Z";

/// A sandbox in which Droid's last good reading is from `NOW`, with its
/// `core` scope blocked, and every check since fails with `why`. It runs at
/// `LATER`.
fn stale_droid(name: &str, why: &str) -> Sandbox {
    let sandbox = Sandbox::new(name).own_fixtures();
    let out = run(&sandbox, &["rate_limit_status", "--harness", "droid"]);
    assert_eq!(json_line(&out)["blocked"], "all");
    let why: Value = serde_json::from_str(why).unwrap();
    sandbox.fixture(
        "droid.json",
        &json!({ "to11y_unavailable": why }).to_string(),
    );
    sandbox.at(LATER)
}

/// The tools that answer from a reading of the provider.
const LIMIT_TOOLS: [&str; 9] = [
    "usage_limits",
    "usage_pace",
    "usage_forecast",
    "usage_reset_times",
    "usage_remaining_quota",
    "rate_limit_status",
    "usage_extra_credits",
    "subscription_plan",
    "token_usage_limit_windows",
];

#[test]
fn every_limit_tool_puts_a_stale_reading_under_last_known() {
    let sandbox = stale_droid(
        "cli-stale-all",
        r#"{"kind": "failed", "detail": "HTTP 500."}"#,
    );
    for tool in LIMIT_TOOLS {
        let out = run(&sandbox, &[tool, "--harness", "droid"]);
        assert_eq!(out.status.code(), Some(3), "{tool}");
        let value = json_line(&out);
        let mut keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        keys.sort_unstable();
        let expected: &[&str] = if tool == "rate_limit_status" {
            &["blocked", "harness", "last_known", "scopes", "stale"]
        } else {
            &["harness", "last_known", "stale"]
        };
        assert_eq!(keys, expected, "{tool}: {value}");
        assert_eq!(value["stale"]["age"], "20h", "{tool}");
        assert_eq!(value["stale"]["message"], "HTTP 500.", "{tool}");
        assert_eq!(value["last_known"]["age"], "20h", "{tool}");
        assert!(
            value["last_known"].as_object().unwrap().len() > 1,
            "{tool}: {value}"
        );
    }
}

#[test]
fn rate_limit_status_on_a_stale_reading_says_blocks_are_unknown() {
    let sandbox = stale_droid(
        "cli-stale-blocked",
        r#"{"kind": "failed", "detail": "HTTP 500."}"#,
    );
    let value = json_line(&run(&sandbox, &["rate_limit_status", "--harness", "droid"]));
    assert_eq!(value["blocked"], "unknown");
    assert_eq!(
        value["scopes"],
        json!([
            {"scope": "standard", "blocked": null},
            {"scope": "core", "blocked": null},
        ])
    );
    // The block on `core` lasts past `LATER`; `standard`'s windows reset.
    assert_eq!(value["stale"]["resets_passed"], "some");
    assert!(value["stale"].get("local_activity_since").is_none());
    assert_eq!(value["last_known"]["blocked"], "some");
    assert_eq!(value["last_known"]["scopes"][1]["scope"], "core");
    assert_eq!(value["last_known"]["scopes"][1]["blocked"], true);
    assert_eq!(
        value["last_known"]["scopes"][1]["until"],
        "2026-11-29T01:13:07Z"
    );
    assert_eq!(
        value["last_known"]["scopes"][1]["depleted_until"],
        "2026-11-29T01:13:07Z"
    );
    assert_eq!(value["last_known"]["scopes"][0]["blocked"], false);
    assert_eq!(value["last_known"]["scopes"][0]["reset_passed"], true);
}

#[test]
fn all_harnesses_says_a_stale_harness_has_unknown_blocks() {
    let sandbox = stale_droid(
        "cli-stale-harnesses",
        r#"{"kind": "failed", "detail": "HTTP 500."}"#,
    );
    let out = run(&sandbox, &["usage_limits_all_harnesses"]);
    assert_eq!(out.status.code(), Some(3));
    let value = json_line(&out);
    let droid = value["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["harness"] == "droid")
        .unwrap();
    assert_eq!(
        droid["stale"],
        json!({"age": "20h", "reason": "failed", "resets_passed": "some"})
    );
    assert_eq!(
        droid["scopes"],
        json!([
            {"scope": "standard", "blocked": null},
            {"scope": "core", "blocked": null},
        ])
    );
    assert_eq!(droid["last_known"]["scopes"][0]["reset_passed"], true);
    assert_eq!(droid["last_known"]["scopes"][1]["blocked"], true);
    assert_eq!(
        droid["last_known"]["scopes"][1]["depleted_until"],
        "2026-11-29T01:13:07Z"
    );
    let codex = &value["harnesses"][1];
    assert_eq!(codex["harness"], "codex");
    assert!(codex.get("stale").is_none() && codex.get("last_known").is_none());
}

#[test]
fn a_refused_sign_in_is_its_own_stale_reason() {
    let sandbox = stale_droid(
        "cli-stale-refused",
        r#"{"kind": "sign_in_refused", "detail": "Factory refused the stored sign-in (HTTP 401)."}"#,
    );
    let out = run(&sandbox, &["rate_limit_status", "--harness", "droid"]);
    assert_eq!(out.status.code(), Some(3));
    let stale = &json_line(&out)["stale"];
    assert_eq!(stale["reason"], "sign_in_refused");
    assert_eq!(
        stale["message"],
        "Factory refused the stored sign-in (HTTP 401). Sign in to droid again; to11y never refreshes logins."
    );
}

#[test]
fn on_macos_sign_ins_are_read_through_security() {
    let sandbox = Sandbox::new("cli-keychain");
    let security = sandbox.script(
        "bin/security",
        r#"echo called >> "$0.calls"
case "$*" in
"find-generic-password -s Claude Code-credentials -a someone -w")
    echo '{"claudeAiOauth":{"accessToken":"tok","expiresAt":1795447870000}}' ;;
"find-generic-password -s gemini -a antigravity -w") exit 36 ;;
*) exit 44 ;;
esac"#,
    );
    let calls = security.with_extension("calls");
    let sandbox = sandbox
        .env("TO11Y_SECURITY", &security)
        .env("USER", "someone");
    // `TO11Y_KEYCHAIN_STATE` answers for the Security framework.
    let status = |state: &str, harness: &str| {
        let out = sandbox
            .std_command()
            .env("TO11Y_KEYCHAIN_STATE", state)
            .args(["usage_login_status", "--harness", harness])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0));
        json_line(&out)
    };
    let claude = status("unlocked,graphic", "claude-code");
    assert_eq!(claude["signed_in"], true, "{claude}");
    assert_eq!(claude["source"], "keyring");
    assert_eq!(claude["expires_in"], "1h");
    assert!(!claude.to_string().contains("tok"), "{claude}");
    let antigravity = status("unlocked,graphic", "antigravity");
    assert_eq!(antigravity["signed_in"], false, "{antigravity}");
    assert_eq!(antigravity["reason"], "keyring_locked");
    assert_eq!(
        status("unlocked,graphic", "droid")["reason"],
        "not_installed"
    );
    assert!(calls.exists());

    // A locked keychain never starts `security`. Over SSH no dialog can
    // show, and agy signs in from its token file, so that file counts.
    std::fs::remove_file(&calls).unwrap();
    sandbox.write(
        "home/.gemini/antigravity-cli/antigravity-oauth-token",
        r#"{"token":{"access_token":"ya29-file","expiry":"2026-11-23T15:31:10Z"}}"#,
    );
    let antigravity = status("locked,no-graphic", "antigravity");
    assert_eq!(antigravity["signed_in"], true, "{antigravity}");
    assert_eq!(antigravity["source"], "file");
    let claude = status("locked,no-graphic", "claude-code");
    assert_eq!(claude["reason"], "keyring_locked", "{claude}");
    // In a desktop session agy could prompt, so the lock stands.
    for harness in ["antigravity", "claude-code"] {
        let locked = status("locked,graphic", harness);
        assert_eq!(locked["reason"], "keyring_locked", "{locked}");
    }
    assert!(!calls.exists());
}

#[test]
fn a_bad_command_line_exits_2_with_the_reason_on_stderr() {
    let sandbox = Sandbox::new("cli-usage");
    for args in [
        &["usage_limits"][..],
        &["usage_limits", "--period", "7d"],
        &["usage_limits", "--harness"],
        &["usage_limits", "--harness", "cursor"],
        &["token_usage_recent", "--harness", "codex", "--period", "1y"],
        &["cursor_usage"],
        &["--nope"],
    ] {
        let out = run(&sandbox, args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(stderr.starts_with("to11y: "), "{args:?}: {stderr}");
        assert!(
            stderr.ends_with("Run to11y --help.\n"),
            "{args:?}: {stderr}"
        );
    }
    let stderr = String::from_utf8(run(&sandbox, &["usage_limits"]).stderr).unwrap();
    assert!(stderr.contains("claude-code, codex, droid, antigravity"));
}

#[test]
fn the_harness_can_come_from_to11y_harness() {
    let sandbox = Sandbox::new("cli-env-harness");
    let out = sandbox
        .std_command()
        .arg("usage_limits")
        .env("TO11Y_HARNESS", "codex")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(json_line(&out)["harness"], "codex");
    let out = sandbox
        .std_command()
        .arg("usage_limits_all_harnesses")
        .env("TO11Y_HARNESS", "codex")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(json_line(&out)["harnesses"].as_array().unwrap().len(), 4);
}

#[test]
fn token_tools_read_the_logs() {
    let sandbox = Sandbox::new("cli-tokens").with_logs("planted-session-claude");
    let out = run(
        &sandbox,
        &[
            "token_usage_recent",
            "--harness",
            "claude-code",
            "--period",
            "7d",
        ],
    );
    assert_eq!(out.status.code(), Some(0));
    let value = json_line(&out);
    assert_eq!(value["period"], "7d");
    assert!(value["tokens"]["input"].as_u64().unwrap() > 0, "{value}");
    assert!(!value.to_string().contains("planted"), "{value}");
}

#[test]
fn the_tool_list_names_seventeen_commands_that_all_run() {
    let sandbox = Sandbox::new("cli-tools").with_logs("planted-session-claude");
    let listed = json_line(&run(&sandbox, &["tools"]));
    let listed = listed["tools"].as_array().unwrap();
    assert_eq!(listed.len(), 17);
    for tool in listed {
        let name = tool["name"].as_str().unwrap();
        let harness = tool["inputSchema"]["properties"].get("harness").is_some();
        let options: &[&str] = if harness {
            &["--harness", "claude-code"]
        } else {
            &[]
        };
        let out = run(&sandbox, &[&[name], options].concat());
        assert_eq!(out.status.code(), Some(0), "{name}");
    }
}

#[test]
fn a_closed_stdout_does_not_panic() {
    let sandbox = Sandbox::new("cli-pipe");
    let mut child = sandbox
        .std_command()
        .args(["tools", "--pretty"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn help_lists_the_commands() {
    let sandbox = Sandbox::new("cli-help");
    for args in [&["--help"][..], &["usage_limits", "--help"]] {
        let out = run(&sandbox, args);
        assert_eq!(out.status.code(), Some(0));
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains("to11y <tool> [options]"), "{text}");
        assert!(text.contains("--profile"), "{text}");
    }
}

#[test]
fn single_account_default_omits_profile_and_lists_four_harnesses() {
    let sandbox = Sandbox::new("cli-single-profile").with_logs("planted-session-claude");
    let single = json_line(&run(
        &sandbox,
        &["usage_limits", "--harness", "claude-code"],
    ));
    assert!(single.get("profile").is_none(), "{single}");

    let all_limits = json_line(&run(&sandbox, &["usage_limits_all_harnesses"]));
    let rows = all_limits["harnesses"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().all(|row| row.get("profile").is_none()));

    let all_tokens = json_line(&run(&sandbox, &["token_usage_all_harnesses"]));
    let rows = all_tokens["harnesses"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().all(|row| row.get("profile").is_none()));
}

#[test]
fn explicit_profiles_isolate_limits_tokens_and_cache() {
    let sandbox = Sandbox::new("cli-multi-explicit")
        .own_fixtures()
        .with_logs("planted-session-claude");
    let work_dir = sandbox.root().join("secret-work-claude-dir");
    let empty_codex_dir = sandbox.root().join("srv/secret-codex-empty");
    sandbox.write(
        "secret-work-claude-dir/.credentials.json",
        r#"{"claudeAiOauth":{"accessToken":"secret-work-tok","subscriptionType":"pro"}}"#,
    );
    let work_log = sandbox.write(
        "secret-work-claude-dir/projects/p/work.jsonl",
        r#"{"type":"assistant","timestamp":"2026-11-23T14:00:00Z","sessionId":"secret-work-session","message":{"id":"mw1","model":"claude-opus-5-5","usage":{"input_tokens":400,"output_tokens":100}},"requestId":"rw1"}"#,
    );
    // Keep mtime at fixture time so the 24h scan includes it.
    let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_795_444_270);
    std::fs::File::options()
        .append(true)
        .open(&work_log)
        .unwrap()
        .set_modified(at)
        .unwrap();
    sandbox.fixture(
        "claude-code--work.json",
        r#"{"five_hour":{"utilization":42.0,"resets_at":"2026-11-23T17:00:00Z"},"seven_day":{"utilization":77.0,"resets_at":"2026-11-30T09:59:59Z"}}"#,
    );
    let sandbox = sandbox.env(
        "TO11Y_PROFILES",
        format!(
            "claude-code:work={},codex:empty={}",
            work_dir.display(),
            empty_codex_dir.display()
        ),
    );

    let default_limits = json_line(&run(
        &sandbox,
        &[
            "usage_limits",
            "--harness",
            "claude-code",
            "--profile",
            "default",
        ],
    ));
    assert_eq!(default_limits["profile"], "default");
    assert_eq!(default_limits["windows"][0]["used_percent"], 6);

    let work_limits = json_line(&run(
        &sandbox,
        &["usage_limits", "--harness", "claude-code", "--profile=work"],
    ));
    assert_eq!(work_limits["profile"], "work");
    assert_eq!(work_limits["windows"][0]["used_percent"], 42);

    let all_limits = json_line(&run(&sandbox, &["usage_limits_all_harnesses"]));
    let rows = all_limits["harnesses"].as_array().unwrap();
    assert_eq!(rows.len(), 6);
    assert_eq!(
        (rows[0]["harness"].as_str(), rows[0]["profile"].as_str()),
        (Some("claude-code"), Some("default"))
    );
    assert_eq!(
        (rows[1]["harness"].as_str(), rows[1]["profile"].as_str()),
        (Some("claude-code"), Some("work"))
    );
    assert_eq!(rows[0]["scopes"][0]["used_percent"], 6);
    assert_eq!(rows[1]["scopes"][0]["used_percent"], 77);
    assert_eq!(rows[2]["harness"], "codex");
    assert_eq!(rows[2]["profile"], "default");
    assert_eq!(rows[3]["harness"], "codex");
    assert_eq!(rows[3]["profile"], "empty");
    assert!(rows[4].get("profile").is_none());

    let default_tokens = json_line(&run(
        &sandbox,
        &[
            "token_usage_recent",
            "--harness",
            "claude-code",
            "--profile",
            "default",
        ],
    ));
    let work_tokens = json_line(&run(
        &sandbox,
        &[
            "token_usage_recent",
            "--harness",
            "claude-code",
            "--profile",
            "work",
        ],
    ));
    let work_sources = json_line(&run(
        &sandbox,
        &[
            "token_usage_sources",
            "--harness",
            "claude-code",
            "--profile",
            "work",
        ],
    ));
    assert_eq!(work_sources["profile"], "work");
    assert_eq!(work_sources["folder"], "…/projects");
    let work_limit_windows = json_line(&run(
        &sandbox,
        &[
            "token_usage_limit_windows",
            "--harness",
            "claude-code",
            "--profile",
            "work",
        ],
    ));
    assert_eq!(work_limit_windows["profile"], "work");
    let work_login = json_line(&run(
        &sandbox,
        &[
            "usage_login_status",
            "--harness",
            "claude-code",
            "--profile",
            "work",
        ],
    ));
    assert_eq!(work_login["profile"], "work");
    assert_eq!(work_login["signed_in"], true);

    let empty_codex_sources = run(
        &sandbox,
        &[
            "token_usage_sources",
            "--harness",
            "codex",
            "--profile",
            "empty",
        ],
    );
    assert_eq!(empty_codex_sources.status.code(), Some(1));
    let empty_codex_sources_json = json_line(&empty_codex_sources);
    assert_eq!(empty_codex_sources_json["unavailable"], "no_logs");
    assert_eq!(
        empty_codex_sources_json["message"],
        "No Codex logs in …/sessions."
    );
    let empty_codex_recent = run(
        &sandbox,
        &[
            "token_usage_recent",
            "--harness",
            "codex",
            "--profile",
            "empty",
        ],
    );
    assert_eq!(empty_codex_recent.status.code(), Some(1));
    let empty_codex_recent_json = json_line(&empty_codex_recent);
    assert_eq!(empty_codex_recent_json["unavailable"], "no_logs");
    assert_eq!(
        empty_codex_recent_json["message"],
        "No Codex logs in …/sessions."
    );

    assert_eq!(default_tokens["profile"], "default");
    assert_eq!(work_tokens["profile"], "work");
    assert_eq!(default_tokens["tokens"]["total"], 256_974);
    assert_eq!(work_tokens["tokens"]["total"], 500);

    let all_tokens = json_line(&run(&sandbox, &["token_usage_all_harnesses"]));
    let token_rows = all_tokens["harnesses"].as_array().unwrap();
    assert_eq!(token_rows.len(), 6);
    assert_eq!(token_rows[0]["profile"], "default");
    assert_eq!(token_rows[0]["tokens"]["total"], 256_974);
    assert_eq!(token_rows[1]["profile"], "work");
    assert_eq!(token_rows[1]["tokens"]["total"], 500);

    // Unknown profile exits 1 and lists available profiles.
    let bad = run(
        &sandbox,
        &[
            "usage_limits",
            "--harness",
            "claude-code",
            "--profile",
            "nope",
        ],
    );
    assert_eq!(bad.status.code(), Some(1));
    let bad_json = json_line(&bad);
    assert!(
        bad_json["error"]
            .as_str()
            .unwrap()
            .contains("default, work"),
        "{bad_json}"
    );

    // *_all_harnesses rejects --profile with exit status 2.
    for tool in ["usage_limits_all_harnesses", "token_usage_all_harnesses"] {
        let bad_cli = run(&sandbox, &[tool, "--profile", "work"]);
        assert_eq!(bad_cli.status.code(), Some(2), "{tool}");
    }

    // Privacy: secrets and directory paths never reach outputs or cache files.
    let mut texts = vec![
        default_limits.to_string(),
        work_limits.to_string(),
        all_limits.to_string(),
        default_tokens.to_string(),
        work_tokens.to_string(),
        work_sources.to_string(),
        work_limit_windows.to_string(),
        work_login.to_string(),
        empty_codex_sources_json.to_string(),
        empty_codex_recent_json.to_string(),
        all_tokens.to_string(),
    ];
    let cache_dir = sandbox.root().join("cache/to11y");
    let mut cache_files = Vec::new();
    for entry in std::fs::read_dir(&cache_dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        cache_files.push(name.clone());
        texts.push(name);
        texts.push(std::fs::read_to_string(entry.path()).unwrap());
    }
    assert!(cache_files.iter().any(|name| name == "claude-code.json"));
    assert!(
        cache_files
            .iter()
            .any(|name| name.starts_with("claude-code-") && name.ends_with(".json"))
    );
    for text in &texts {
        for secret in [
            "secret-work-claude-dir",
            "secret-codex-empty",
            "secret-work-tok",
            "secret-work-session",
        ] {
            assert!(!text.contains(secret), "{secret} leaked in {text}");
        }
    }
}

#[test]
fn a_stale_non_default_profile_exits_3_in_single_and_all_harnesses() {
    let sandbox = Sandbox::new("cli-stale-profile").own_fixtures();
    let work_dir = sandbox.root().join("claude-work");
    std::fs::create_dir_all(&work_dir).unwrap();
    sandbox.fixture(
        "claude-code--work.json",
        r#"{"five_hour":{"utilization":25.0,"resets_at":"2026-11-23T17:00:00Z"}}"#,
    );
    let sandbox = sandbox.env(
        "TO11Y_PROFILES",
        format!("claude-code:work={}", work_dir.display()),
    );
    let ok = run(
        &sandbox,
        &[
            "usage_limits",
            "--harness",
            "claude-code",
            "--profile",
            "work",
        ],
    );
    assert_eq!(ok.status.code(), Some(0));

    sandbox.fixture(
        "claude-code--work.json",
        r#"{"to11y_unavailable": {"kind": "failed", "detail": "HTTP 503."}}"#,
    );
    let later = sandbox.at("2026-11-23T14:40:00Z");
    let single = run(
        &later,
        &[
            "usage_limits",
            "--harness",
            "claude-code",
            "--profile",
            "work",
        ],
    );
    assert_eq!(single.status.code(), Some(3));
    let single_json = json_line(&single);
    assert_eq!(single_json["profile"], "work");
    assert_eq!(single_json["stale"]["reason"], "failed");
    assert_eq!(single_json["last_known"]["windows"][0]["used_percent"], 25);

    let all = run(&later, &["usage_limits_all_harnesses"]);
    assert_eq!(all.status.code(), Some(3));
    let all_json = json_line(&all);
    let work_row = all_json["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["harness"] == "claude-code" && r["profile"] == "work")
        .unwrap();
    assert_eq!(work_row["stale"]["reason"], "failed");
    assert_eq!(work_row["last_known"]["scopes"][0]["used_percent"], 25);
}

#[test]
fn t3_code_antigravity_providers_are_discovered_and_isolated() {
    let sandbox = Sandbox::new("cli-multi-t3").own_fixtures();
    let base = "home/.t3/userdata/providers/antigravity";
    let step = |input: u64| {
        format!(
            r#"{{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-23T14:31:10Z","model":"gemini-4-argon","content":"hi","input_tokens":{input},"cache_read_tokens":0,"output_tokens":50}}"#
        )
    };
    let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_795_444_270);
    for (folder, input) in [
        ("4ffd129e29358337", 100),
        ("99aabbccddeeff00", 500),
        ("alice-work", 250),
        ("778899aa", 350),
    ] {
        let log = sandbox.write(
            &format!(
                "{base}/{folder}/antigravity-acp/brain/c1/.system_generated/logs/transcript_full.jsonl"
            ),
            &step(input),
        );
        std::fs::File::options()
            .append(true)
            .open(&log)
            .unwrap()
            .set_modified(at)
            .unwrap();
    }
    // Empty ACP-only provider without a brain/ directory yet.
    std::fs::create_dir_all(
        sandbox
            .root()
            .join(format!("{base}/empty1234/antigravity-acp")),
    )
    .unwrap();
    let agy_fixture = |remaining: f64| {
        json!({
            "groups": [{
                "displayName": "Gemini Models",
                "buckets": [{
                    "window": "5h",
                    "remainingFraction": remaining,
                    "resetTime": "2026-11-23T18:31:10Z"
                }]
            }]
        })
        .to_string()
    };
    sandbox.fixture("antigravity--t3-4ffd12.json", &agy_fixture(0.8));
    sandbox.fixture("antigravity--t3-99aabb.json", &agy_fixture(0.1));

    let active_dir = sandbox.root().join(format!("{base}/99aabbccddeeff00"));
    let sandbox = sandbox.env("GEMINI_HOME", &active_dir);

    // Without --profile, the active GEMINI_HOME profile is selected.
    let active = json_line(&run(
        &sandbox,
        &["usage_limits", "--harness", "antigravity"],
    ));
    assert_eq!(active["profile"], "t3-99aabb");
    assert_eq!(active["windows"][0]["used_percent"], 90);

    let other = json_line(&run(
        &sandbox,
        &[
            "usage_limits",
            "--harness",
            "antigravity",
            "--profile",
            "t3-4ffd12",
        ],
    ));
    assert_eq!(other["profile"], "t3-4ffd12");
    assert_eq!(other["windows"][0]["used_percent"], 20);

    // No ~/.gemini/antigravity* dir exists, so no bogus "default" row appears.
    let all = json_line(&run(&sandbox, &["usage_limits_all_harnesses"]));
    let agy_rows: Vec<&Value> = all["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["harness"] == "antigravity")
        .collect();
    assert_eq!(agy_rows.len(), 5);
    assert_eq!(agy_rows[1]["profile"], "t3-778899");
    assert_eq!(agy_rows[2]["profile"], "t3-99aabb");
    assert_eq!(agy_rows[2]["scopes"][0]["used_percent"], 90);

    let all_tokens = json_line(&run(&sandbox, &["token_usage_all_harnesses"]));
    let agy_tokens: Vec<&Value> = all_tokens["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["harness"] == "antigravity")
        .collect();
    assert_eq!(agy_tokens.len(), 5);
    let find_total = |profile: &str| {
        agy_tokens
            .iter()
            .find(|row| row["profile"] == profile)
            .unwrap()["tokens"]["total"]
            .as_u64()
            .unwrap()
    };
    assert_eq!(find_total("t3-4ffd12"), 150);
    assert_eq!(find_total("t3-99aabb"), 550);

    // Non-email, short-hex, and empty ACP-only T3 folders mask folder names.
    let mut masked_outputs = vec![all.to_string(), all_tokens.to_string()];
    for row in &agy_tokens {
        let profile = row["profile"].as_str().unwrap();
        if row.get("tokens").is_some() {
            let src = json_line(&run(
                &sandbox,
                &[
                    "token_usage_sources",
                    "--harness",
                    "antigravity",
                    "--profile",
                    profile,
                ],
            ));
            assert_eq!(src["folder"], "…/antigravity-acp/brain");
            masked_outputs.push(src.to_string());
        } else {
            assert_eq!(row["unavailable"], "no_logs");
            let empty_recent = run(
                &sandbox,
                &[
                    "token_usage_recent",
                    "--harness",
                    "antigravity",
                    "--profile",
                    profile,
                ],
            );
            assert_eq!(empty_recent.status.code(), Some(1));
            let empty_json = json_line(&empty_recent);
            assert_eq!(
                empty_json["message"],
                "No Antigravity logs in …/antigravity-acp/brain."
            );
            masked_outputs.push(empty_json.to_string());
        }
    }
    for entry in std::fs::read_dir(sandbox.root().join("cache/to11y")).unwrap() {
        let entry = entry.unwrap();
        masked_outputs.push(entry.file_name().to_string_lossy().into_owned());
        masked_outputs.push(std::fs::read_to_string(entry.path()).unwrap());
    }
    for text in &masked_outputs {
        for secret in ["alice-work", "778899aa", "empty1234"] {
            assert!(!text.contains(secret), "{secret} leaked in {text}");
        }
    }
}

#[test]
fn an_expired_sign_in_reports_depletion_before_reset_and_reset_passed_after() {
    let sandbox = Sandbox::new("cli-expired-lifecycle")
        .own_fixtures()
        .with_logs("planted-session-claude");

    // Seed cache with Antigravity's fixture at NOW (gemini:weekly is 100%
    // until 2026-11-28T15:34:08Z).
    let fresh = run(&sandbox, &["usage_limits", "--harness", "antigravity"]);
    assert_eq!(fresh.status.code(), Some(0));

    sandbox.fixture(
        "antigravity.json",
        r#"{"to11y_unavailable": {"kind": "sign_in_expired"}}"#,
    );

    // Phase 1 (+2h): still before any reset, no local log activity after NOW.
    let before_reset = sandbox.at("2026-11-23T16:31:10Z");
    let out = run(&before_reset, &["usage_limits", "--harness", "antigravity"]);
    assert_eq!(out.status.code(), Some(3));
    let value = json_line(&out);
    assert_eq!(value["stale"]["reason"], "sign_in_expired");
    assert_eq!(value["stale"]["resets_passed"], "none");
    assert_eq!(value["stale"]["local_activity_since"], false);
    assert_eq!(
        value["last_known"]["windows"][0]["depleted_until"],
        "2026-11-28T15:34:08Z"
    );
    assert!(
        value["last_known"]["windows"][0]
            .get("reset_passed")
            .is_none()
    );

    let all_before = run(&before_reset, &["usage_limits_all_harnesses"]);
    assert_eq!(all_before.status.code(), Some(3));
    let agy_before = json_line(&all_before)["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["harness"] == "antigravity")
        .unwrap()
        .clone();
    assert_eq!(agy_before["stale"]["resets_passed"], "none");
    assert_eq!(agy_before["stale"]["local_activity_since"], false);
    assert_eq!(
        agy_before["last_known"]["scopes"][0]["depleted_until"],
        "2026-11-28T15:34:08Z"
    );

    // Phase 2 (+8d): all resets passed, still no local log activity.
    let after_reset = before_reset.at("2026-12-01T14:31:10Z");
    let out = run(&after_reset, &["usage_limits", "--harness", "antigravity"]);
    assert_eq!(out.status.code(), Some(3));
    let value = json_line(&out);
    assert_eq!(value["stale"]["reason"], "sign_in_expired");
    assert_eq!(value["stale"]["resets_passed"], "all");
    assert_eq!(value["stale"]["local_activity_since"], false);
    assert_eq!(value["last_known"]["windows"][0]["used_percent"], 0);
    assert_eq!(value["last_known"]["windows"][0]["verdict"], "not_started");
    assert_eq!(value["last_known"]["windows"][0]["reset_passed"], true);
    assert!(
        value["last_known"]["windows"][0]
            .get("depleted_until")
            .is_none()
    );

    let all_after = run(&after_reset, &["usage_limits_all_harnesses"]);
    assert_eq!(all_after.status.code(), Some(3));
    let agy_after = json_line(&all_after)["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["harness"] == "antigravity")
        .unwrap()
        .clone();
    assert_eq!(agy_after["stale"]["resets_passed"], "all");
    assert_eq!(agy_after["stale"]["local_activity_since"], false);
    assert_eq!(agy_after["last_known"]["scopes"][0]["reset_passed"], true);
    assert!(
        agy_after["last_known"]["scopes"][0]
            .get("depleted_until")
            .is_none()
    );
}

/// The committed Codex fixture with 60% used. It resets in 23 days 7 hours.
fn heavy_codex() -> String {
    let path = std::path::Path::new(common::FIXTURES).join("codex.json");
    let mut codex: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    codex["rate_limit"]["primary_window"]["used_percent"] = json!(60);
    codex.to_string()
}

#[test]
fn the_safe_rate_is_one_that_lasts() {
    let sandbox = Sandbox::new("cli-safe-rate").own_fixtures();
    sandbox.fixture("codex.json", &heavy_codex());
    let out = json_line(&run(&sandbox, &["usage_pace", "--harness", "codex"]));
    // 40% over 559.5 hours is 0.0715.
    assert_eq!(out["windows"][0]["safe_percent_per_hour"], 0.071);
}

#[test]
fn limit_windows_without_logs_have_no_token_counts() {
    let sandbox = Sandbox::new("cli-no-logs").own_fixtures();
    sandbox.fixture("codex.json", &heavy_codex());
    let args = ["token_usage_limit_windows", "--harness", "codex"];
    let out = run(&sandbox, &args);
    assert_eq!(out.status.code(), Some(0));
    let out = json_line(&out);
    let window = &out["windows"][0];
    assert_eq!(window["used_percent"], 60);
    assert_eq!(window["started"], "6d 16h ago");
    assert!(window.get("tokens").is_none(), "{out}");
    assert_eq!(out["unavailable"], "no_logs");
    assert_eq!(out["message"], "No Codex logs in ~/.codex/sessions.");
    // Logs that are there and hold no use are 0 tokens.
    std::fs::create_dir_all(sandbox.root().join("home/.codex/sessions")).unwrap();
    let out = json_line(&run(&sandbox, &args));
    assert_eq!(out["windows"][0]["tokens"]["total"], 0);
    assert!(out.get("unavailable").is_none(), "{out}");
}

#[test]
fn a_reading_without_windows_leaves_blocks_unknown() {
    let sandbox = Sandbox::new("cli-no-windows").own_fixtures();
    // Windows with quota left still say that nothing is blocked.
    let args = ["rate_limit_status", "--harness", "claude-code"];
    assert_eq!(json_line(&run(&sandbox, &args))["blocked"], "none");
    sandbox.fixture(
        "codex.json",
        r#"{"rate_limit": {"allowed": false, "limit_reached": true}}"#,
    );
    sandbox.fixture("droid.json", r#"{"limits": {}}"#);
    for harness in ["codex", "droid"] {
        let out = run(&sandbox, &["rate_limit_status", "--harness", harness]);
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(
            json_line(&out),
            json!({"harness": harness, "blocked": "unknown", "scopes": []})
        );
    }
}

#[test]
fn credits_say_when_it_is_unknown_whether_they_are_on() {
    let sandbox = Sandbox::new("cli-unknown-credits").own_fixtures();
    sandbox.fixture(
        "droid.json",
        r#"{"limits": {}, "extraUsageAllowed": true, "extraUsageBalanceCents": 250}"#,
    );
    // The second answer comes from the cache.
    for _ in 0..2 {
        let args = ["usage_extra_credits", "--harness", "droid"];
        let out = json_line(&run(&sandbox, &args));
        assert_eq!(
            out,
            json!({"harness": "droid", "credits": {
                "enabled": "unknown", "balance": {"amount": 2.5, "currency": "USD"}}})
        );
    }
}
