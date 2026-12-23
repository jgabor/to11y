//! The built binary over stdio: driven by rmcp's client in each lifecycle,
//! and by raw transcripts for what that client doesn't check.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use common::Sandbox;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, Implementation,
    ProtocolVersion,
};
use rmcp::service::RunningService;
use rmcp::transport::TokioChildProcess;
use rmcp::{ClientLifecycleMode, ClientServiceExt, RoleClient};
use serde_json::{Value, json};

async fn connect(
    sandbox: &Sandbox,
    client: &str,
    lifecycle: ClientLifecycleMode,
) -> RunningService<RoleClient, ClientConfig> {
    let config = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new(client, "1.0"),
    )
    .with_protocol_version(ProtocolVersion::V_2025_11_25);
    let (transport, _) = TokioChildProcess::builder(sandbox.tokio_command())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    config
        .serve_with_lifecycle(transport, lifecycle)
        .await
        .unwrap()
}

/// The JSON a tool result carries in its text block.
fn text(result: &CallToolResult) -> Value {
    let result = serde_json::to_value(result).unwrap();
    serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
}

fn call(name: &'static str, arguments: Value) -> CallToolRequestParams {
    let params = CallToolRequestParams::new(name);
    match arguments {
        Value::Object(map) => params.with_arguments(map),
        _ => params,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rmcp_completes_the_legacy_handshake() {
    let sandbox = Sandbox::new("legacy");
    let client = connect(&sandbox, "claude-code", ClientLifecycleMode::Initialize).await;
    let info = client.peer_info().unwrap();
    assert_eq!(info.protocol_version, ProtocolVersion::V_2025_11_25);
    assert_eq!(info.server_info.as_ref().unwrap().name, "to11y");
    assert_eq!(client.list_all_tools().await.unwrap().len(), 2);
    // No harness argument: the client's name says it is Claude Code.
    let result = client
        .call_tool(call("usage_limits", Value::Null))
        .await
        .unwrap();
    let out = text(&result);
    assert_eq!(out["harness"], "claude-code");
    assert_eq!(out["windows"][0]["used_percent"], 6);
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn rmcp_discovers_the_2026_lifecycle() {
    let sandbox = Sandbox::new("discover");
    let lifecycle = ClientLifecycleMode::Discover {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
    };
    let client = connect(&sandbox, "codex-mcp-client", lifecycle).await;
    assert_eq!(
        client.peer_info().unwrap().protocol_version,
        ProtocolVersion::V_2026_07_28
    );
    assert_eq!(client.list_all_tools().await.unwrap().len(), 2);
    let result = client
        .call_tool(call("usage_limits", Value::Null))
        .await
        .unwrap();
    let out = text(&result);
    assert_eq!(
        (out["harness"].as_str(), out["plan"].as_str()),
        (Some("codex"), Some("free"))
    );
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn rmcp_in_auto_mode_picks_the_2026_lifecycle() {
    let sandbox = Sandbox::new("auto");
    let lifecycle = ClientLifecycleMode::Auto {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        legacy_version: Some(ProtocolVersion::V_2025_11_25),
    };
    let client = connect(&sandbox, "some-editor", lifecycle).await;
    assert_eq!(
        client.peer_info().unwrap().protocol_version,
        ProtocolVersion::V_2026_07_28
    );
    let result = client
        .call_tool(call("usage_limits", json!({"harness": "all"})))
        .await
        .unwrap();
    assert_eq!(text(&result)["harnesses"].as_array().unwrap().len(), 4);
    // An unknown client and no argument: the tool asks for a harness.
    let result = client
        .call_tool(call("token_usage", Value::Null))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    let result = client
        .call_tool(call("usage_limits", json!({"harness": "droid"})))
        .await
        .unwrap();
    assert_eq!(text(&result)["harness"], "droid");
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn token_tools_read_the_logs_of_the_calling_session() {
    let sandbox = Sandbox::new("tokens").with_logs("planted-session-claude");
    let client = connect(&sandbox, "claude-code", ClientLifecycleMode::Initialize).await;
    let result = client
        .call_tool(call("token_usage", json!({"by": "session"})))
        .await
        .unwrap();
    let out = text(&result);
    assert_eq!(out["harness"], "claude-code");
    assert_eq!(out["total"], 256_964);
    let result = client
        .call_tool(call("token_usage", json!({"period": "1y"})))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    let result = client
        .call_tool(call(
            "token_usage",
            json!({"harness": "all", "by": "model", "period": "7d"}),
        ))
        .await
        .unwrap();
    assert_eq!(text(&result)["harnesses"].as_array().unwrap().len(), 4);
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_reading_says_its_blocks_are_unknown_and_why() {
    let sandbox = Sandbox::new("stale").own_fixtures();
    // A good reading at the fixture time, in which Droid's `core` is blocked.
    let out = sandbox
        .std_command()
        .args(["rate_limit_status", "--harness", "droid"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    sandbox.fixture(
        "droid.json",
        r#"{"to11y_unavailable": {"kind": "sign_in_refused", "detail": "Factory refused the stored sign-in (HTTP 401)."}}"#,
    );
    let sandbox = sandbox.at("2026-11-24T10:31:10Z");
    let client = connect(&sandbox, "droid", ClientLifecycleMode::Initialize).await;
    for harness in ["droid", "all"] {
        let result = client
            .call_tool(call("usage_limits", json!({"harness": harness})))
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(false));
        let out = text(&result);
        let droid = if harness == "all" {
            &out["harnesses"][2]
        } else {
            &out
        };
        assert_eq!(droid["harness"], "droid");
        assert_eq!(droid["blocked"], "unknown");
        assert!(droid.get("windows").is_none(), "{out}");
        assert_eq!(droid["stale"]["reason"], "sign_in_refused");
        assert_eq!(droid["stale"]["resets_passed"], "some");
        let (why, says) = if harness == "all" {
            (
                &out["stale_reasons"]["sign_in_refused"],
                "Sign in to the agent again",
            )
        } else {
            (&droid["stale"]["message"], "Sign in to droid again")
        };
        assert!(why.as_str().unwrap().contains(says), "{out}");
        // Only `core` was still blocked by the reading 20 hours ago.
        let last = &droid["last_known"];
        assert_eq!(last["age"], "20h");
        let core = if harness == "all" {
            json!({"models": "core", "until": "2026-11-29T01:13:07Z, 4d 14h from now"})
        } else {
            json!({"models": "core", "by": "core:weekly",
                   "until": "2026-11-29T01:13:07Z", "for": "4d 14h from now"})
        };
        assert_eq!(last["blocked"], json!([core]));
        let standard = last["windows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["window"] == "standard:weekly");
        if let Some(standard) = standard {
            assert_eq!(standard["reset_passed"], true);
        }
    }
    client.cancel().await.unwrap();
}

/// The binary driven line by line. Every line it writes must be JSON.
struct Raw {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
}

impl Raw {
    fn start(sandbox: &Sandbox) -> Self {
        Self::start_with(sandbox, Stdio::null())
    }

    fn start_with(sandbox: &Sandbox, stderr: Stdio) -> Self {
        let mut child = sandbox
            .std_command()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if send.send(line.unwrap()).is_err() {
                    return;
                }
            }
        });
        Raw {
            stdin: child.stdin.take(),
            child,
            lines,
        }
    }

    fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    /// The next message, or `None` if none comes within `wait`.
    fn next(&self, wait: Duration) -> Option<Value> {
        match self.lines.recv_timeout(wait) {
            Ok(line) => Some(
                serde_json::from_str(&line)
                    .unwrap_or_else(|_| panic!("not JSON on stdout: {line}")),
            ),
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => None,
        }
    }

    fn initialize(&mut self, version: &str) -> Value {
        self.initialize_as("raw-test", version)
    }

    fn initialize_as(&mut self, client: &str, version: &str) -> Value {
        self.send(
            json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": version, "capabilities": {},
            "clientInfo": {"name": client, "version": "1"}}}),
        );
        let reply = self.next(Duration::from_secs(5)).unwrap();
        self.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        reply
    }

    /// Closes stdin and waits for the process to exit.
    fn close(mut self, within: Duration) -> std::process::ExitStatus {
        drop(self.stdin.take());
        let started = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            if started.elapsed() > within {
                let _ = self.child.kill();
                panic!("still running {within:?} after stdin closed");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

const SECOND: Duration = Duration::from_secs(1);

/// The names that were MCP tools before there were two.
#[test]
fn a_command_that_is_no_longer_a_tool_is_unknown() {
    let sandbox = Sandbox::new("raw-old-names");
    let mut raw = Raw::start(&sandbox);
    raw.initialize("2025-11-25");
    for (id, name) in ["usage_pace", "rate_limit_status", "token_usage_sources"]
        .iter()
        .enumerate()
    {
        raw.send(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": name, "arguments": {"harness": "codex"}}}));
        let error = raw.next(5 * SECOND).unwrap()["error"].clone();
        assert_eq!(error["code"], -32602);
        assert_eq!(error["message"], format!("Unknown tool: {name}"));
    }
    assert!(raw.close(5 * SECOND).success());
}

#[test]
fn an_initialize_asking_for_2026_is_answered_with_2025_11_25() {
    let sandbox = Sandbox::new("raw-init");
    let mut raw = Raw::start(&sandbox);
    let reply = raw.initialize("2026-07-28");
    assert_eq!(reply["result"]["protocolVersion"], "2025-11-25");
    raw.send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "usage_limits", "arguments": {"harness": "codex"}}}));
    let reply = raw.next(5 * SECOND).unwrap();
    assert_eq!(reply["id"], 1);
    assert_eq!(reply["result"]["isError"], false);
    assert!(raw.close(5 * SECOND).success());
}

#[test]
fn modern_requests_are_checked_end_to_end() {
    let sandbox = Sandbox::new("raw-modern");
    let mut raw = Raw::start(&sandbox);
    let meta = |version: &str| {
        json!({
            "io.modelcontextprotocol/protocolVersion": version,
            "io.modelcontextprotocol/clientCapabilities": {},
        })
    };
    raw.send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {"_meta": meta("2026-07-28")}}));
    let reply = raw.next(5 * SECOND).unwrap();
    assert_eq!(reply["result"]["resultType"], "complete");
    assert!(reply["result"]["ttlMs"].is_u64());
    assert_eq!(reply["result"]["cacheScope"], "public");
    raw.send(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {"_meta": meta("2099-01-01")}}));
    assert_eq!(raw.next(5 * SECOND).unwrap()["error"]["code"], -32022);
    raw.send(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}));
    assert_eq!(raw.next(5 * SECOND).unwrap()["error"]["code"], -32602);
    raw.send(json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {
        "_meta": meta("2026-07-28"), "name": "usage_limits", "arguments": {"harness": "antigravity"}}}));
    let reply = raw.next(5 * SECOND).unwrap();
    assert_eq!(reply["result"]["resultType"], "complete");
    assert!(raw.close(5 * SECOND).success());
}

#[test]
fn a_cancelled_call_gets_no_reply() {
    let sandbox = Sandbox::new("raw-cancel").own_fixtures();
    sandbox.fixture("droid.json", r#"{"to11y_delay_ms": 800, "limits": {}}"#);
    let mut raw = Raw::start(&sandbox);
    raw.initialize("2025-11-25");
    raw.send(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "usage_limits", "arguments": {"harness": "droid"}}}));
    raw.send(
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": {"requestId": 2, "reason": "test"}}),
    );
    raw.send(json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}));
    assert_eq!(raw.next(5 * SECOND).unwrap()["id"], 3);
    assert_eq!(raw.next(2 * SECOND), None, "the cancelled call replied");
    assert!(raw.close(5 * SECOND).success());
}

#[test]
fn the_server_exits_when_stdin_ends_even_mid_call() {
    let sandbox = Sandbox::new("raw-eof").own_fixtures();
    sandbox.fixture("droid.json", r#"{"to11y_delay_ms": 10000, "limits": {}}"#);
    let mut raw = Raw::start(&sandbox);
    raw.initialize("2025-11-25");
    raw.send(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "usage_limits", "arguments": {"harness": "droid"}}}));
    std::thread::sleep(Duration::from_millis(100));
    assert!(raw.close(SECOND).success());
}

#[test]
fn version_and_help_print_without_serving() {
    let sandbox = Sandbox::new("args");
    let out = sandbox.std_command().arg("--version").output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8(out.stdout).unwrap().starts_with("to11y "));
    let out = sandbox.std_command().arg("--nope").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn multi_profile_tools_work_over_mcp_without_leaking_identifiers() {
    let sandbox = Sandbox::new("mcp-multi-profile")
        .own_fixtures()
        .with_logs("planted-session-claude");
    let base = "home/.t3/userdata/providers/antigravity";
    let step = |input: u64| {
        format!(
            r#"{{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-23T14:31:10Z","model":"gemini-4-argon","content":"hi","input_tokens":{input},"cache_read_tokens":0,"output_tokens":20}}"#
        )
    };
    let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_795_444_270);
    for (folder, input) in [
        ("4ffd129e29358337", 100),
        ("planted-user@example.invalid", 300),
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
    let codex_work = sandbox.root().join("secret-codex-work");
    let codex_log = sandbox.write(
        "secret-codex-work/sessions/2026/11/23/rollout.jsonl",
        "{\"timestamp\":\"2026-11-23T10:00:00Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"t1\",\"cwd\":\"/work/app\",\"creator_account_id\":\"acct-planted\"}}\n{\"timestamp\":\"2026-11-23T10:00:05Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":200,\"cached_input_tokens\":0,\"output_tokens\":50},\"last_token_usage\":{\"input_tokens\":200,\"cached_input_tokens\":0,\"output_tokens\":50}},\"rate_limits\":null}}\n",
    );
    std::fs::File::options()
        .append(true)
        .open(&codex_log)
        .unwrap()
        .set_modified(at)
        .unwrap();

    sandbox.fixture(
        "antigravity--t3-4ffd12.json",
        &json!({
            "groups": [{
                "displayName": "Gemini Models",
                "buckets": [{
                    "window": "5h",
                    "remainingFraction": 0.75,
                    "resetTime": "2026-11-23T18:31:10Z"
                }]
            }]
        })
        .to_string(),
    );
    sandbox.fixture(
        "codex--work.json",
        &json!({
            "plan_type": "pro",
            "rate_limit": {
                "primary_window": {
                    "used_percent": 65,
                    "limit_window_seconds": 18000,
                    "reset_at": 1_795_455_070
                }
            }
        })
        .to_string(),
    );

    let active_t3 = sandbox.root().join(format!("{base}/4ffd129e29358337"));
    let sandbox = sandbox.env("GEMINI_HOME", &active_t3).env(
        "TO11Y_PROFILES",
        format!("codex:work={}", codex_work.display()),
    );

    let client = connect(
        &sandbox,
        "antigravity-client",
        ClientLifecycleMode::Initialize,
    )
    .await;
    let listed = client.list_all_tools().await.unwrap();
    assert_eq!(listed.len(), 2);

    // Calling harness is antigravity, active profile is t3-4ffd12.
    let active = text(
        &client
            .call_tool(call("usage_limits", Value::Null))
            .await
            .unwrap(),
    );
    assert_eq!(active["harness"], "antigravity");
    assert_eq!(active["profile"], "t3-4ffd12");
    assert_eq!(active["windows"][0]["used_percent"], 25);
    // One account's result names the ones it isn't about.
    let others = active["other_profiles"].as_array().unwrap();
    assert_eq!(others.len(), 2);
    assert_eq!(others[0], "default");

    // Explicit profile selection for another harness.
    let work = text(
        &client
            .call_tool(call(
                "usage_limits",
                json!({"harness": "codex", "profile": "work"}),
            ))
            .await
            .unwrap(),
    );
    assert_eq!(work["harness"], "codex");
    assert_eq!(work["profile"], "work");
    assert_eq!(work["other_profiles"], json!(["default"]));
    assert_eq!(work["windows"][0]["used_percent"], 65);

    // Every agent's limits come with one row per profile.
    let all_limits = text(
        &client
            .call_tool(call("usage_limits", json!({"harness": "all"})))
            .await
            .unwrap(),
    );
    let rows = all_limits["harnesses"].as_array().unwrap();
    let codex_rows: Vec<&Value> = rows.iter().filter(|r| r["harness"] == "codex").collect();
    assert_eq!(codex_rows.len(), 2);
    assert_eq!(codex_rows[0]["profile"], "default");
    assert_eq!(codex_rows[1]["profile"], "work");
    let agy_rows: Vec<&Value> = rows
        .iter()
        .filter(|r| r["harness"] == "antigravity")
        .collect();
    // default (~/.gemini/antigravity-cli from with_logs) + 2 T3 profiles.
    assert_eq!(agy_rows.len(), 3);
    assert_eq!(agy_rows[0]["profile"], "default");
    assert_eq!(agy_rows[1]["profile"], "t3-4ffd12");
    assert!(agy_rows[2]["profile"].as_str().unwrap().starts_with("t3-"));
    // Single-profile harnesses omit "profile".
    let claude_row = rows.iter().find(|r| r["harness"] == "claude-code").unwrap();
    assert!(claude_row.get("profile").is_none());

    // Every agent's tokens come with separate totals per profile.
    let all_tokens = text(
        &client
            .call_tool(call(
                "token_usage",
                json!({"harness": "all", "period": "24h"}),
            ))
            .await
            .unwrap(),
    );
    let token_rows = all_tokens["harnesses"].as_array().unwrap();
    let codex_work_tokens = token_rows
        .iter()
        .find(|r| r["harness"] == "codex" && r["profile"] == "work")
        .unwrap();
    assert_eq!(codex_work_tokens["tokens"]["total"], 250);
    let t3_tokens: Vec<u64> = token_rows
        .iter()
        .filter(|r| {
            r["harness"] == "antigravity"
                && r["profile"].as_str().is_some_and(|p| p.starts_with("t3-"))
        })
        .map(|r| r["tokens"]["total"].as_u64().unwrap())
        .collect();
    assert_eq!(t3_tokens, [120, 320]);

    // Log folders are for the command line only, and masked there.
    let email_profile = agy_rows[2]["profile"].as_str().unwrap().to_owned();
    let refused = client
        .call_tool(call("token_usage_sources", json!({"harness": "codex"})))
        .await;
    assert!(refused.is_err(), "{refused:?}");
    let sources = |harness: &str, profile: &str| -> Value {
        let out = sandbox
            .std_command()
            .args(["token_usage_sources", "--harness", harness])
            .args(["--profile", profile])
            .output()
            .unwrap();
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let agy_sources = sources("antigravity", &email_profile);
    assert_eq!(agy_sources["profile"], email_profile);
    assert_eq!(agy_sources["folder"], "…/antigravity-acp/brain");
    let codex_sources = sources("codex", "work");
    assert_eq!(codex_sources["profile"], "work");
    assert_eq!(codex_sources["folder"], "…/sessions");

    // Privacy check across outputs and cache files.
    let mut texts = vec![
        active.to_string(),
        work.to_string(),
        all_limits.to_string(),
        all_tokens.to_string(),
        agy_sources.to_string(),
        codex_sources.to_string(),
    ];
    for entry in std::fs::read_dir(sandbox.root().join("cache/to11y")).unwrap() {
        let entry = entry.unwrap();
        texts.push(entry.file_name().to_string_lossy().into_owned());
        texts.push(std::fs::read_to_string(entry.path()).unwrap());
    }
    for text in &texts {
        for secret in [
            "planted-user",
            "example.invalid",
            "4ffd129e29358337",
            "secret-codex-work",
            "acct-planted",
        ] {
            assert!(!text.contains(secret), "{secret} leaked in {text}");
        }
    }

    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_over_mcp_rejects_non_active_profiles() {
    let sandbox = Sandbox::new("mcp-non-active-session").with_logs("planted-session-claude");
    let claude_work = sandbox.root().join("claude-work");
    std::fs::create_dir_all(claude_work.join("projects")).unwrap();
    let codex_work = sandbox.root().join("codex-work");
    let cwd = std::env::current_dir().unwrap();
    let rollout = sandbox.write(
        "codex-work/sessions/2026/11/23/rollout.jsonl",
        &format!(
            "{{\"timestamp\":\"2026-11-23T14:30:00Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"w1\",\"cwd\":\"{}\"}}}}\n{{\"timestamp\":\"2026-11-23T14:30:05Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"total_token_usage\":{{\"input_tokens\":50,\"cached_input_tokens\":0,\"output_tokens\":10}},\"last_token_usage\":{{\"input_tokens\":50,\"cached_input_tokens\":0,\"output_tokens\":10}}}},\"rate_limits\":null}}}}\n",
            cwd.display()
        ),
    );
    let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_795_444_270);
    std::fs::File::options()
        .append(true)
        .open(&rollout)
        .unwrap()
        .set_modified(at)
        .unwrap();

    let sandbox = sandbox.env(
        "TO11Y_PROFILES",
        format!(
            "claude-code:work={},codex:work={}",
            claude_work.display(),
            codex_work.display()
        ),
    );

    let claude_client = connect(&sandbox, "claude-code", ClientLifecycleMode::Initialize).await;
    let active_claude = claude_client
        .call_tool(call("token_usage", json!({"by": "session"})))
        .await
        .unwrap();
    assert_eq!(active_claude.is_error, Some(false));
    assert_eq!(text(&active_claude)["profile"], "default");

    let other_claude = claude_client
        .call_tool(call(
            "token_usage",
            json!({"by": "session", "profile": "work"}),
        ))
        .await
        .unwrap();
    assert_eq!(other_claude.is_error, Some(true));
    assert_eq!(text(&other_claude)["unavailable"], "no_session");
    assert_eq!(text(&other_claude)["profile"], "work");
    claude_client.cancel().await.unwrap();

    let codex_client = connect(
        &sandbox,
        "codex-mcp-client",
        ClientLifecycleMode::Initialize,
    )
    .await;
    let other_codex = codex_client
        .call_tool(call(
            "token_usage",
            json!({"by": "session", "profile": "work"}),
        ))
        .await
        .unwrap();
    assert_eq!(other_codex.is_error, Some(true));
    assert_eq!(text(&other_codex)["unavailable"], "no_session");
    assert_eq!(text(&other_codex)["profile"], "work");
    codex_client.cancel().await.unwrap();
}

/// Codex names the calling session in `_meta`, in either lifecycle. Two
/// sessions that start together in one folder can't be told apart without.
#[test]
fn codex_sessions_in_one_folder_each_get_their_own_tokens() {
    let sandbox = Sandbox::new("raw-codex-ids");
    let cwd = std::env::current_dir().unwrap();
    for (id, second, input) in [("planted-a", 50, 700), ("planted-b", 52, 40)] {
        let meta = json!({"timestamp": format!("2026-11-23T14:30:{second}Z"), "type": "session_meta",
            "payload": {"id": id, "session_id": id, "cwd": cwd}});
        let usage = json!({"input_tokens": input, "cached_input_tokens": 0, "output_tokens": 5});
        let count = json!({"timestamp": "2026-11-23T14:31:00Z", "type": "event_msg",
            "payload": {"type": "token_count",
                        "info": {"total_token_usage": usage, "last_token_usage": usage}}});
        sandbox.write(
            &format!("home/.codex/sessions/2026/11/23/rollout-{id}.jsonl"),
            &format!("{meta}\n{count}\n"),
        );
    }
    let log = sandbox.root().join("stderr");
    let mut said = String::new();
    for modern in [false, true] {
        let stderr = std::fs::File::create(&log).unwrap();
        let mut raw = Raw::start_with(&sandbox, stderr.into());
        if !modern {
            raw.initialize_as("codex-mcp-client", "2025-06-18");
        }
        for (id, total) in [
            ("planted-a", Some(705)),
            ("planted-b", Some(45)),
            ("planted-ephemeral", None),
        ] {
            let mut meta = json!({"sessionId": id, "threadId": id});
            if modern {
                meta["io.modelcontextprotocol/protocolVersion"] = json!("2026-07-28");
                meta["io.modelcontextprotocol/clientCapabilities"] = json!({});
                meta["io.modelcontextprotocol/clientInfo"] =
                    json!({"name": "codex-mcp-client", "version": "1"});
            }
            raw.send(
                json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
                "name": "token_usage", "arguments": {"by": "session"}, "_meta": meta}}),
            );
            let reply = raw.next(5 * SECOND).unwrap();
            let text = reply["result"]["content"][0]["text"].as_str().unwrap();
            let out: Value = serde_json::from_str(text).unwrap();
            assert_eq!(out["total"].as_u64(), total, "{out}");
            if total.is_none() {
                assert_eq!(out["unavailable"], "no_session");
            }
            said += &reply.to_string();
        }
        assert!(raw.close(5 * SECOND).success());
        said += &std::fs::read_to_string(&log).unwrap();
    }
    assert!(said.contains("client codex-mcp-client"), "{said}");
    assert!(!said.contains("planted"), "{said}");
}
