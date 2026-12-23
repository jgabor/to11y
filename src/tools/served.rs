//! The two tools the MCP server offers. An agent pays for their definitions
//! in every session and for a result on every call, so both are short. Each
//! covers one agent, or all of them with `"harness": "all"`, and gives every
//! agent the same row.

use serde_json::{Map, Value, json};

use super::{
    Target, Tools, failure, harness_names, known_arguments, parse_period, parse_profile, percent,
    place, put, result, safe_rate, saved_copy, text,
};
use crate::cache::Reading;
use crate::model::{Harness, Origin, Snapshot, Unavailable};
use crate::pace::{self, Assessed, Scope, Verdict};
use crate::profiles::{self, Profile};
use crate::time;
use crate::tokens::report::{self, Answer, By};
use crate::tokens::{Period, codex};

const LIMITS: &str = "usage_limits";
const TOKENS: &str = "token_usage";
/// The harness argument that asks for every agent.
const ALL: &str = "all";

/// Said of every agent's limits together.
const TIGHTEST: &str = "windows lists only the tightest limit of each scope that isn't blocked, \
and limits forecast to run out. Name one harness to see all of its limits.";

/// What the MCP client may show the agent before it looks at any tool. With
/// tool search, this and the tool names are all it sees, so it says which
/// questions belong here.
pub const INSTRUCTIONS: &str = "Subscription limits, blocks (what can be used now, or when \
again), pace, and token usage for Claude Code, Codex, Droid, and Antigravity, and the models \
in them. harness defaults to the caller.";

pub fn exists(name: &str) -> bool {
    [LIMITS, TOKENS].contains(&name)
}

/// The `tools/list` result.
pub fn list() -> Value {
    let harnesses: Vec<&str> = Harness::ALL.iter().map(|h| h.name()).chain([ALL]).collect();
    let periods = Period::ALL.map(Period::name);
    let by = By::ALL.map(By::name);
    json!({ "tools": [
        {
            "name": LIMITS,
            "description": "Subscription limits: percent used, resets, pace, run-out forecast, what is blocked and until when, plan, credits, and why data is missing.",
            "inputSchema": { "type": "object", "properties": {
                "harness": { "type": "string", "enum": harnesses },
                "profile": { "type": "string" },
            } },
            "annotations": { "readOnlyHint": true },
        },
        {
            "name": TOKENS,
            "description": "Tokens used, from local logs: totals for a period (default 24h), or by model, project, current session, or limit window. harness all lists every agent separately. For the log files themselves, run `to11y token_usage_sources --harness NAME` in a shell.",
            "inputSchema": { "type": "object", "properties": {
                "harness": { "type": "string", "enum": harnesses },
                "profile": { "type": "string" },
                "period": { "type": "string", "enum": periods },
                "by": { "type": "string", "enum": by },
            } },
            "annotations": { "readOnlyHint": true },
        },
    ] })
}

/// The agents a call asks about.
enum Who {
    All,
    One(Option<Harness>),
}

impl Tools {
    /// A `tools/call` result. `client` is the calling harness's MCP client
    /// name, if known, and `meta` the request's `_meta`.
    pub fn serve(
        &self,
        name: &str,
        arguments: &Value,
        client: Option<&str>,
        meta: &Value,
    ) -> Value {
        let answer = match name {
            LIMITS => self.served_limits(arguments, client),
            TOKENS => self.served_tokens(arguments, client, meta),
            _ => Err(format!("Unknown tool: {name}")),
        };
        match answer {
            Ok((value, is_error)) => result(value, is_error),
            Err(message) => failure(&message),
        }
    }

    fn served_limits(&self, arguments: &Value, client: Option<&str>) -> Result<Answer, String> {
        let map = known_arguments(LIMITS, &["harness", "profile"], arguments)?;
        let who = parse_who(&map)?;
        let all = matches!(who, Who::All);
        let targets = self.asked(who, parse_profile(&map)?, client)?;
        let now = self.env.now();
        let rows = self
            .readings(targets, now)
            .iter()
            .map(|((harness, profile, show), reading)| {
                let mut row = self.named(*harness, profile, *show, all);
                if reading.snapshot.is_some() && reading.failure.is_some() {
                    row.insert("blocked".to_owned(), json!("unknown"));
                }
                reading_row(row, *harness, profile, reading, now, |snapshot| {
                    limits(snapshot, now, all, reading.failure.is_some())
                })
            })
            .collect();
        let mut shared = Map::new();
        if all {
            shared.insert("note".to_owned(), json!(TIGHTEST));
        }
        Ok(gather(rows, all, shared))
    }

    fn served_tokens(
        &self,
        arguments: &Value,
        client: Option<&str>,
        meta: &Value,
    ) -> Result<Answer, String> {
        let allowed = ["harness", "profile", "period", "by"];
        let map = known_arguments(TOKENS, &allowed, arguments)?;
        let who = parse_who(&map)?;
        let all = matches!(who, Who::All);
        let by = parse_by(&map)?;
        let asked_period = parse_period(&map)?;
        let targets = self.asked(who, parse_profile(&map)?, client)?;
        let now = self.env.now();
        // Another client's ids aren't Codex's, whatever they are called.
        let codex_id = match self.harness(None, client) {
            Ok(Harness::Codex) => codex::caller(meta),
            _ => None,
        };
        let mut shared = Map::new();
        if all && by == Some(By::Session) {
            let note = self.asking(client, codex_id.is_some());
            shared.insert("note".to_owned(), json!(note));
        }
        // A session and a limit window have spans of their own. Agents pass
        // a period with them anyway, so the result says it had no effect.
        // Refusing it cost a second call and made no answer better.
        let span = asked_period.unwrap_or(Period::Day);
        let period = match (by, asked_period) {
            (Some(By::Session), Some(_)) => json!("not used: this covers the whole session"),
            (Some(By::Window), Some(_)) => {
                json!("not used: this covers each window since it started")
            }
            (Some(By::Session | By::Window), None) => Value::Null,
            _ => json!(span.name()),
        };
        put(&mut shared, "period", period);
        let rows: Vec<Answer> = if by == Some(By::Window) {
            shared.insert(
                "note".to_owned(),
                json!("Tokens are from this machine's logs only. used_percent also counts other devices and the web."),
            );
            self.readings(targets, now)
                .iter()
                .map(|((harness, profile, show), reading)| {
                    let row = self.named(*harness, profile, *show, all);
                    reading_row(row, *harness, profile, reading, now, |snapshot| {
                        let windows = report::window_usage(*harness, &profile.env, now, snapshot);
                        (windows, None)
                    })
                })
                .collect()
        } else {
            targets
                .iter()
                .map(|(harness, profile, show)| {
                    let mut row = self.named(*harness, profile, *show, all);
                    let (usage, is_error) =
                        report::usage(*harness, &profile.env, now, span, by, codex_id);
                    if let Value::Object(usage) = usage {
                        row.extend(usage);
                    }
                    (Value::Object(row), is_error)
                })
                .collect()
        };
        Ok(gather(rows, all, shared))
    }

    /// Which row of every agent's sessions is the one asking. Without it,
    /// Codex took another agent's session for its own. `named` says whether
    /// Codex sent the session's id.
    fn asking(&self, client: Option<&str>, named: bool) -> String {
        let caller = self.harness(None, client).and_then(|harness| {
            let (profile, show) = profiles::select(&self.env, harness, None)?;
            Ok((harness, show.then_some(profile.name)))
        });
        let Ok((harness, profile)) = caller else {
            return "Which agent is asking isn't known, so don't take any row for the session asking.".to_owned();
        };
        let name = harness.name();
        let (row, others) = match profile {
            Some(profile) => (
                format!("{name} row of profile {profile}"),
                "agent's or account's",
            ),
            None => (format!("{name} row"), "agent's"),
        };
        let guess = match harness {
            Harness::Codex if named => String::new(),
            Harness::Codex | Harness::Droid | Harness::Antigravity => {
                format!(" That row is {name}'s latest session, which may be another one.")
            }
            Harness::ClaudeCode => String::new(),
        };
        format!(
            "The session asking is in the {row} only.{guess} If that row is unavailable, its tokens are unknown, not 0. Every other row is another {others} session."
        )
    }

    /// The accounts a call asks about: every one, or the profile named of
    /// the agent named, `TO11Y_HARNESS`, or the calling agent.
    fn asked(
        &self,
        who: Who,
        profile: Option<String>,
        client: Option<&str>,
    ) -> Result<Vec<Target>, String> {
        match (who, profile) {
            (Who::All, None) => Ok(self.targets()),
            (Who::All, Some(_)) => Err(format!(
                "profile names one agent's account. Leave it out with harness {ALL}, or name the harness: {}.",
                harness_names()
            )),
            (Who::One(named), profile) => {
                let harness = self.harness(named, client)?;
                let (profile, show) = profiles::select(&self.env, harness, profile.as_deref())?;
                Ok(vec![(harness, profile, show)])
            }
        }
    }

    /// The start of an agent's row: which agent, and which account when that
    /// isn't plain. On its own, a row also names the accounts it isn't
    /// about, so nobody takes one for another.
    fn named(
        &self,
        harness: Harness,
        profile: &Profile,
        show: bool,
        all: bool,
    ) -> Map<String, Value> {
        let mut row = Map::new();
        row.insert("harness".to_owned(), json!(harness.name()));
        if show {
            row.insert("profile".to_owned(), json!(profile.name));
        }
        if show && !all {
            let others: Vec<String> = profiles::list(&self.env, harness)
                .into_iter()
                .map(|other| other.name)
                .filter(|name| *name != profile.name)
                .collect();
            if !others.is_empty() {
                row.insert("other_profiles".to_owned(), json!(others));
            }
        }
        row
    }
}

fn parse_who(map: &Map<String, Value>) -> Result<Who, String> {
    match text(map, "harness") {
        None => Ok(Who::One(None)),
        Some(Ok(ALL)) => Ok(Who::All),
        Some(Ok(name)) => match Harness::parse(name) {
            Some(harness) => Ok(Who::One(Some(harness))),
            None => Err(format!(
                "Unknown harness {name}. Use one of: {}, {ALL}.",
                harness_names()
            )),
        },
        Some(Err(())) => Err(format!(
            "harness must be one of: {}, {ALL}.",
            harness_names()
        )),
    }
}

fn parse_by(map: &Map<String, Value>) -> Result<Option<By>, String> {
    let names = By::ALL.map(By::name).join(", ");
    match text(map, "by") {
        None => Ok(None),
        Some(Ok(name)) => By::parse(name).map(Some).ok_or_else(|| {
            format!("Unknown by {name}. Use one of: {names}. For each agent, pass harness {ALL}.")
        }),
        Some(Err(())) => Err(format!("by must be one of: {names}.")),
    }
}

/// Completes a row with what `body` takes from a reading of the limits, or
/// with why there is none. `body` also gives the `shown` of `place`.
fn reading_row(
    mut row: Map<String, Value>,
    harness: Harness,
    profile: &Profile,
    reading: &Reading,
    now: i64,
    body: impl FnOnce(&Snapshot) -> (Map<String, Value>, Option<Vec<usize>>),
) -> Answer {
    let Some(snapshot) = &reading.snapshot else {
        let why = reading.failure.as_ref();
        let why = why.unwrap_or(&Unavailable::NotSignedIn);
        row.insert("unavailable".to_owned(), json!(why.kind()));
        row.insert("message".to_owned(), json!(why.message(harness)));
        return (Value::Object(row), true);
    };
    let (mut body, shown) = body(snapshot);
    if snapshot.origin == Origin::Saved {
        body.insert("saved_copy".to_owned(), saved_copy(harness, snapshot, now));
    }
    let shown = shown.as_deref();
    place(&mut row, body, shown, reading, &profile.env, now, true);
    (Value::Object(row), false)
}

/// One agent's row as the result, or every agent's under `harnesses`, with
/// what is true of all of them next to it.
fn gather(mut rows: Vec<Answer>, all: bool, shared: Map<String, Value>) -> Answer {
    if !all && rows.len() == 1 {
        let (mut row, is_error) = rows.remove(0);
        if let (Value::Object(row), false) = (&mut row, is_error) {
            row.extend(shared);
        }
        return (row, is_error);
    }
    let mut out = shared;
    let rows: Vec<Value> = rows.into_iter().map(|(row, _)| row).collect();
    out.insert("harnesses".to_owned(), rows.into());
    (Value::Object(out), false)
}

/// What `usage_limits` says about one account. `brief` leaves out the
/// windows that `TIGHTEST` says it does. In a `stale` reading, a bare `1h
/// 32m` was taken as counted from the reading, so there it says from when.
/// Also gives which windows are listed.
fn limits(
    snapshot: &Snapshot,
    now: i64,
    brief: bool,
    stale: bool,
) -> (Map<String, Value>, Option<Vec<usize>>) {
    let until = |at: i64| {
        let span = time::duration(at - now);
        json!(if stale { span + " from now" } else { span })
    };
    let (assessed, scopes) = pace::assess(&snapshot.windows, now);
    let mut out = Map::new();
    let blocked: Vec<Value> = scopes
        .iter()
        .filter(|scope| scope.blocked)
        .map(|scope| block(scope, &assessed, until))
        .collect();
    // Without a window to tell by, an empty list would say that nothing is
    // blocked.
    let blocked = if scopes.is_empty() {
        json!("unknown")
    } else {
        blocked.into()
    };
    out.insert("blocked".to_owned(), blocked);
    let plan = snapshot.plan.as_deref().unwrap_or("not reported");
    out.insert("plan".to_owned(), json!(plan));
    put(&mut out, "tier", json!(snapshot.tier));
    out.insert(
        "credits".to_owned(),
        match &snapshot.credits {
            Some(credits) => credits.report(),
            None => json!("none reported"),
        },
    );
    // A scope with nothing used yet has no tightest window; any of its own
    // says so.
    let tightest: Vec<usize> = scopes
        .iter()
        .filter(|scope| !scope.blocked)
        .filter_map(|scope| {
            let own = || assessed.iter().position(|a| a.window.scope == scope.name);
            scope.tightest.or_else(own)
        })
        .collect();
    let (shown, windows): (Vec<usize>, Vec<Value>) = assessed
        .iter()
        .enumerate()
        .filter(|(i, a)| !brief || tightest.contains(i) || a.pace.exhausts_at.is_some())
        .map(|(i, a)| (i, window(a, until)))
        .unzip();
    out.insert("windows".to_owned(), windows.into());
    (out, Some(shown))
}

/// The models that can't be used, the exhausted window that keeps it so the
/// longest, and when that ends.
fn block(scope: &Scope, assessed: &[Assessed], until: impl Fn(i64) -> Value) -> Value {
    let mut row = Map::new();
    // `scope` left agents waiting for every scope to clear. Each is a group
    // of models with limits of its own.
    row.insert("models".to_owned(), json!(scope.name));
    let by = scope.blocked_by.map(|index| &assessed[index].window.id);
    put(&mut row, "by", json!(by));
    match scope.blocked_until {
        Some(at) => {
            row.insert("until".to_owned(), json!(time::format(at)));
            row.insert("for".to_owned(), until(at));
        }
        None => {
            row.insert("until".to_owned(), json!("unknown"));
        }
    }
    Value::Object(row)
}

fn window(a: &Assessed, until: impl Fn(i64) -> Value) -> Value {
    let mut row = Map::new();
    row.insert("window".to_owned(), json!(a.window.id));
    // `blocked` would read as this window's own block, lasting until its own
    // reset. It has quota left and only waits for the exhausted one.
    let verdict = match a.pace.verdict {
        Verdict::Blocked => "not_exhausted",
        other => other.name(),
    };
    row.insert("verdict".to_owned(), json!(verdict));
    if a.pace.verdict == Verdict::Disabled {
        return Value::Object(row);
    }
    row.insert("used_percent".to_owned(), percent(a.window.used_percent));
    if let Some(at) = a.window.resets_at {
        row.insert("resets_at".to_owned(), json!(time::format(at)));
        row.insert("resets_in".to_owned(), until(at));
    }
    let paced = matches!(
        a.pace.verdict,
        Verdict::OverPace | Verdict::OnPace | Verdict::UnderPace
    );
    match a.pace.projected_percent_at_reset {
        Some(projected) => {
            row.insert("projected_percent_at_reset".to_owned(), percent(projected));
        }
        None if paced => {
            row.insert("forecast".to_owned(), json!("too_early"));
        }
        None => {}
    }
    if let Some(at) = a.pace.exhausts_at {
        row.insert("runs_out_at".to_owned(), json!(time::format(at)));
        row.insert("runs_out_in".to_owned(), until(at));
    }
    if a.pace.verdict == Verdict::OverPace {
        let safe = a.pace.safe_percent_per_hour;
        let safe = safe.map_or(Value::Null, safe_rate);
        put(&mut row, "safe_percent_per_hour", safe);
    }
    Value::Object(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::Env;
    use crate::model::{Window, WindowKind, WindowState};
    use crate::testing::TempDir;
    use crate::tools::tests::{NOW, log_tools, tools};

    /// The JSON inside a result's text block, and whether it is an error.
    fn ask(tools: &Tools, name: &str, arguments: Value) -> (Value, bool) {
        let result = tools.serve(name, &arguments, None, &Value::Null);
        let text = result["content"][0]["text"].as_str().unwrap();
        (
            serde_json::from_str(text).unwrap(),
            result["isError"] == true,
        )
    }

    /// Tools that read `codex.json` with `json` in it, and nothing else.
    fn codex_tools(name: &str, json: Value) -> (TempDir, Tools) {
        let dir = TempDir::new(name);
        dir.write("codex.json", &json.to_string());
        let tools = Tools::new(Env {
            now: Some(NOW),
            fixtures: Some(dir.path().to_owned()),
            ..Env::default()
        });
        (dir, tools)
    }

    #[test]
    fn two_tools_are_listed_and_stay_small() {
        let list = list();
        let tools = list["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["usage_limits", "token_usage"]);
        for tool in tools {
            assert_eq!(tool["annotations"]["readOnlyHint"], true);
            assert!(exists(tool["name"].as_str().unwrap()));
        }
        assert!(!exists("usage_pace") && !exists("token_usage_sources"));
        let size = list.to_string().len() + INSTRUCTIONS.len();
        assert!(size <= MOST_BYTES, "{size} bytes");
    }

    /// The README's budget of 500 tokens, for the definitions and for each
    /// result.
    const MOST_BYTES: usize = 1_500;
    /// Results over the budget. Take one off when it fits, and add none.
    const OVER_BUDGET: [&str; 6] = [
        "current usage_limits all",
        "current token_usage all session",
        "current token_usage all window",
        "stale usage_limits all",
        "stale token_usage all session",
        "stale token_usage all window",
    ];

    #[test]
    fn every_result_fits_the_budget_unless_listed_as_over_it() {
        let dir = TempDir::new("served-budget");
        let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");
        let home = dir.copy(&std::path::Path::new(fixtures).join("logs/home"), "home");
        let tools_at = |now: i64| {
            Tools::new(Env {
                home: Some(home.clone()),
                xdg_cache_home: Some(dir.path().join("cache")),
                fixtures: Some(dir.path().join("fixtures")),
                claude_session_id: Some("planted-session-claude".to_owned()),
                cwd: Some("/work/app".into()),
                started: Some(NOW - 4800),
                now: Some(now),
                ..Env::default()
            })
        };
        let fixture = |harness: Harness| format!("fixtures/{}.json", harness.name());
        for harness in Harness::ALL {
            let from = std::path::Path::new(fixtures).join(format!("{}.json", harness.name()));
            dir.write(&fixture(harness), &std::fs::read_to_string(from).unwrap());
        }
        let mut over = Vec::new();
        let mut check = |age: &str, tools: &Tools| {
            for harness in Harness::ALL.iter().map(|h| h.name()).chain([ALL]) {
                let limits = json!({"harness": harness});
                let mut calls = vec![(format!("{LIMITS} {harness}"), LIMITS, limits)];
                let totals = json!({"harness": harness, "period": "30d"});
                calls.push((format!("{TOKENS} {harness}"), TOKENS, totals));
                for by in By::ALL.map(By::name) {
                    let arguments = json!({"harness": harness, "period": "30d", "by": by});
                    calls.push((format!("{TOKENS} {harness} {by}"), TOKENS, arguments));
                }
                for (name, tool, arguments) in calls {
                    let (out, _) = ask(tools, tool, arguments);
                    if out.to_string().len() > MOST_BYTES {
                        over.push(format!("{age} {name}"));
                    }
                }
            }
        };
        check("current", &tools_at(NOW));
        for harness in Harness::ALL {
            let expired = r#"{"to11y_unavailable": {"kind": "sign_in_expired"}}"#;
            dir.write(&fixture(harness), expired);
        }
        let later = tools_at(NOW + 3600);
        let (out, _) = ask(&later, LIMITS, json!({"harness": ALL}));
        let rows = out["harnesses"].as_array().unwrap();
        assert!(rows.iter().all(|row| row["stale"].is_object()), "{out}");
        check("stale", &later);
        assert_eq!(over, OVER_BUDGET);
    }

    #[test]
    fn limits_say_everything_about_each_window() {
        let (out, error) = ask(&tools(), LIMITS, json!({"harness": "antigravity"}));
        assert!(!error, "{out}");
        assert_eq!(
            out["blocked"],
            json!([{"models": "gemini", "by": "gemini:weekly",
                    "until": "2026-11-28T15:34:08Z", "for": "5d 1h"}])
        );
        assert_eq!(out["credits"], "none reported");
        assert_eq!(out["plan"], "not reported");
        assert_eq!(
            out["windows"][3],
            json!({"window": "claude-and-gpt:5h", "used_percent": 18, "verdict": "under_pace",
                   "resets_at": "2026-11-23T17:02:40Z", "resets_in": "2h 31m",
                   "projected_percent_at_reset": 36.4})
        );
        assert_eq!(out["windows"][2]["forecast"], "too_early");
        assert_eq!(
            out["windows"][1],
            json!({"window": "gemini:5h", "verdict": "disabled"})
        );
    }

    #[test]
    fn credits_that_are_off_are_still_reported() {
        let (out, _) = ask(&tools(), LIMITS, json!({"harness": "claude-code"}));
        assert_eq!(out["credits"]["enabled"], false);
        assert_eq!(out["credits"]["note"], "out_of_credits");
        assert_eq!(out["blocked"], json!([]));
        let (out, _) = ask(&tools(), LIMITS, json!({"harness": "all"}));
        for row in out["harnesses"].as_array().unwrap() {
            assert!(!row["credits"].is_null(), "{row}");
        }
    }

    /// Droid's monthly windows have quota left but wait for the weekly ones.
    /// Called `blocked`, they read as blocked until the monthly reset.
    #[test]
    fn only_the_exhausted_window_ends_a_block() {
        let (out, _) = ask(&tools(), LIMITS, json!({"harness": "droid"}));
        assert_eq!(
            out["blocked"],
            json!([
                {"models": "standard", "by": "standard:weekly",
                 "until": "2026-11-23T16:03:17Z", "for": "1h 32m"},
                {"models": "core", "by": "core:weekly",
                 "until": "2026-11-29T01:13:07Z", "for": "5d 10h"},
            ])
        );
        let verdicts: Vec<&str> = out["windows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["verdict"].as_str().unwrap())
            .collect();
        assert_eq!(
            verdicts,
            [
                "not_started",
                "exhausted",
                "not_exhausted",
                "not_started",
                "exhausted",
                "not_exhausted"
            ]
        );
    }

    #[test]
    fn a_block_with_no_known_end_says_so() {
        let window = Window {
            id: "weekly".to_owned(),
            label: "Weekly".to_owned(),
            scope: "all".to_owned(),
            kind: WindowKind::Weekly,
            state: WindowState::Running,
            used_percent: 100.0,
            resets_at: None,
            window_minutes: Some(10_080),
        };
        let (assessed, scopes) = pace::assess(&[window], NOW);
        assert_eq!(
            block(&scopes[0], &assessed, |_| Value::Null),
            json!({"models": "all", "by": "weekly", "until": "unknown"})
        );
    }

    #[test]
    fn a_block_names_the_limit_whose_reset_is_unknown() {
        let dir = TempDir::new("served-unknown-reset");
        dir.write(
            "claude-code.json",
            r#"{"five_hour": {"utilization": 100, "resets_at": "2026-11-23T15:31:10Z"},
                "seven_day": {"utilization": 100, "resets_at": null}}"#,
        );
        let tools = Tools::new(Env {
            now: Some(NOW),
            fixtures: Some(dir.path().to_owned()),
            ..Env::default()
        });
        let (out, _) = ask(&tools, LIMITS, json!({"harness": "claude-code"}));
        assert_eq!(
            out["blocked"],
            json!([{"models": "all", "by": "weekly", "until": "unknown"}])
        );
    }

    #[test]
    fn heavy_use_says_when_it_runs_out_and_what_rate_would_last() {
        let mut codex: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/codex.json")).unwrap();
        codex["rate_limit"]["primary_window"]["used_percent"] = json!(60);
        let (_dir, tools) = codex_tools("served-heavy", codex);
        for harness in ["codex", "all"] {
            let (out, _) = ask(&tools, LIMITS, json!({"harness": harness}));
            let row = if harness == "all" {
                &out["harnesses"][1]
            } else {
                &out
            };
            let window = &row["windows"][0];
            assert_eq!(window["verdict"], "over_pace", "{out}");
            assert_eq!(window["runs_out_in"], "4d 11h");
            assert_eq!(window["runs_out_at"], "2026-11-28T01:31:53Z");
            assert_eq!(window["safe_percent_per_hour"], 0.071);
        }
    }

    /// Two Codex limits, one of them for a model of its own.
    fn two_codex_limits() -> Value {
        let window = json!({"used_percent": 60, "limit_window_seconds": 604_800,
                            "reset_at": NOW + 86_400});
        json!({"rate_limit": {"primary_window": window},
               "additional_rate_limits": [
                   {"limit_name": "Spark", "rate_limit": {"primary_window": window}}]})
    }

    #[test]
    fn missing_logs_are_not_zero_tokens() {
        let (dir, tools) = codex_tools("served-no-logs", two_codex_limits());
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        let tools = Tools::new(Env {
            home: Some(home.clone()),
            ..Env::clone(&tools.env)
        });
        let window = |id: &str| json!({"window": id, "used_percent": 60, "started": "6d ago"});
        for harness in ["codex", "all"] {
            let arguments = json!({"harness": harness, "by": "window"});
            let (out, error) = ask(&tools, TOKENS, arguments);
            assert!(!error, "{out}");
            let row = if harness == "all" {
                &out["harnesses"][1]
            } else {
                &out
            };
            assert_eq!(
                row["windows"],
                json!([window("weekly"), window("spark:weekly")])
            );
            assert_eq!(row["unavailable"], "no_logs");
            assert_eq!(row["message"], "No Codex logs in ~/.codex/sessions.");
        }
        // Logs that are there and hold no use are 0 tokens.
        std::fs::create_dir_all(home.join(".codex/sessions")).unwrap();
        let arguments = json!({"harness": "codex", "by": "window"});
        let (out, _) = ask(&tools, TOKENS, arguments);
        assert_eq!(out["windows"][0]["tokens"]["total"], 0);
        assert!(out["windows"][1]["note"].is_string());
        assert!(out.get("unavailable").is_none(), "{out}");
    }

    #[test]
    fn a_reading_without_windows_never_says_nothing_is_blocked() {
        let (_dir, tools) = codex_tools(
            "served-no-windows",
            json!({"rate_limit": {"allowed": false, "limit_reached": true}}),
        );
        for harness in ["codex", "all"] {
            let (out, error) = ask(&tools, LIMITS, json!({"harness": harness}));
            assert!(!error, "{out}");
            let row = if harness == "all" {
                &out["harnesses"][1]
            } else {
                &out
            };
            assert_eq!(row["blocked"], "unknown", "{out}");
            assert_eq!(row["windows"], json!([]));
        }
    }

    #[test]
    fn credits_that_may_be_on_or_off_say_so() {
        let dir = TempDir::new("served-unknown-credits");
        dir.write("droid.json", r#"{"limits": {}, "extraUsageAllowed": true}"#);
        let tools = Tools::new(Env {
            now: Some(NOW),
            fixtures: Some(dir.path().to_owned()),
            ..Env::default()
        });
        let (out, _) = ask(&tools, LIMITS, json!({"harness": "droid"}));
        assert_eq!(out["credits"], json!({"enabled": "unknown"}));
        let (out, _) = ask(&tools, LIMITS, json!({"harness": "all"}));
        let droid = &out["harnesses"][2];
        assert_eq!(droid["credits"], json!({"enabled": "unknown"}));
    }

    #[test]
    fn all_agents_show_what_is_blocked_and_the_tightest_limits() {
        let (out, error) = ask(&tools(), LIMITS, json!({"harness": "all"}));
        assert!(!error);
        let rows = out["harnesses"].as_array().unwrap();
        let shown: Vec<(&str, usize, Vec<&str>)> = rows
            .iter()
            .map(|row| {
                (
                    row["harness"].as_str().unwrap(),
                    row["blocked"].as_array().unwrap().len(),
                    row["windows"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|w| w["window"].as_str().unwrap())
                        .collect(),
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                ("claude-code", 0, vec!["weekly"]),
                ("codex", 0, vec!["monthly"]),
                ("droid", 2, vec![]),
                (
                    "antigravity",
                    1,
                    vec!["claude-and-gpt:5h", "gemini-4-argon:weekly"]
                ),
            ]
        );
        assert_eq!(out["note"], TIGHTEST);
    }

    #[test]
    fn the_calling_harness_is_the_default() {
        let client = Some("codex-mcp-client");
        let result = tools().serve(LIMITS, &Value::Null, client, &Value::Null);
        let text = result["content"][0]["text"].as_str().unwrap();
        let out: Value = serde_json::from_str(text).unwrap();
        assert_eq!(out["harness"], "codex");
        assert_eq!(out["plan"], "free");
        let (out, error) = ask(&tools(), LIMITS, Value::Null);
        assert!(error, "{out}");
        assert!(out["error"].as_str().unwrap().contains("Pass harness"));
    }

    #[test]
    fn every_breakdown_covers_every_agent() {
        let (_dir, tools) = log_tools();
        for by in By::ALL {
            let (out, error) = ask(&tools, TOKENS, json!({"harness": "all", "by": by.name()}));
            assert!(!error, "{out}");
            let rows = out["harnesses"].as_array().unwrap();
            assert_eq!(rows.len(), 4);
            for (row, harness) in rows.iter().zip(Harness::ALL) {
                let key = match by {
                    By::Session if harness == Harness::Droid => "tokens",
                    By::Model | By::Session => "models",
                    By::Project => "projects",
                    By::Window => "windows",
                };
                assert_eq!(row["harness"], harness.name());
                let own = ask(
                    &tools,
                    TOKENS,
                    json!({"harness": harness.name(), "by": by.name()}),
                );
                assert_eq!(row[key], own.0[key], "{harness:?} by {by:?}");
                assert!(!row[key].is_null(), "{harness:?} by {by:?}: {row}");
            }
        }
    }

    #[test]
    fn totals_and_breakdowns_agree() {
        let (_dir, tools) = log_tools();
        let (out, _) = ask(&tools, TOKENS, json!({"harness": "all"}));
        assert_eq!(out["period"], "24h");
        assert_eq!(
            out["harnesses"][0]["tokens"],
            json!({"total": 256_974, "input": 70_020, "cache_read": 176_932, "cache_write": 3199,
                   "output": 6823, "reasoning": 100, "requests": 5})
        );
        let totals: Vec<&Value> = out["harnesses"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| &row["tokens"]["total"])
            .collect();
        assert_eq!(totals, [256_974, 47_750, 21_600, 36_096]);
        for (by, key) in [("model", "models"), ("project", "projects")] {
            let (out, _) = ask(&tools, TOKENS, json!({"harness": "all", "by": by}));
            for (row, total) in out["harnesses"].as_array().unwrap().iter().zip(&totals) {
                assert_eq!(&&row["total"], total);
                let sum: u64 = row[key]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|part| part["total"].as_u64().unwrap())
                    .sum();
                assert_eq!(json!(sum), row["total"]);
            }
        }
    }

    #[test]
    fn a_session_says_how_it_was_found_and_adds_up() {
        let (_dir, tools) = log_tools();
        let (out, error) = ask(
            &tools,
            TOKENS,
            json!({"harness": "claude-code", "by": "session"}),
        );
        assert!(!error, "{out}");
        assert_eq!(
            out["matched_by"],
            "the session id Claude Code passed at start"
        );
        assert_eq!(out["total"], 256_964);
        assert_eq!(out["started"], "1h 31m ago");
        assert!(out.get("period").is_none());
    }

    /// The fixture's session used two models equally. Its settings name the
    /// one selected last, next to one total.
    #[test]
    fn a_droid_session_gives_no_model_the_tokens_of_another() {
        let (_dir, tools) = log_tools();
        let (out, error) = ask(&tools, TOKENS, json!({"harness": "droid", "by": "session"}));
        assert!(!error, "{out}");
        assert!(out["updated"].is_string());
        let mut out = out;
        out.as_object_mut().unwrap().remove("updated");
        assert_eq!(
            out,
            json!({
                "harness": "droid",
                "matched_by": "the latest Droid session",
                "total": 21_600,
                "tokens": {"input": 600, "cache_read": 18_000, "cache_write": 1400,
                           "output": 1600, "reasoning": 600},
                "selected_model": "gpt-6.1-sol",
                "note": report::DROID_TOTAL,
            })
        );
    }

    #[test]
    fn sessions_of_every_agent_say_which_one_is_asking() {
        let (_dir, tools) = log_tools();
        let note_with = |meta: Value, client, harness| {
            let arguments = json!({"harness": harness, "by": "session"});
            let result = tools.serve(TOKENS, &arguments, client, &meta);
            let text = result["content"][0]["text"].as_str().unwrap();
            serde_json::from_str::<Value>(text).unwrap()["note"].clone()
        };
        let id = json!({"sessionId": "planted-session-codex"});
        let note = |client, harness| note_with(id.clone(), client, harness);
        assert_eq!(
            note(Some("codex-mcp-client"), "all"),
            "The session asking is in the codex row only. If that row is unavailable, its tokens are unknown, not 0. Every other row is another agent's session."
        );
        assert_eq!(
            note(None, "all"),
            "Which agent is asking isn't known, so don't take any row for the session asking."
        );
        // Without an id, Codex's row is a guess too.
        assert_eq!(
            note_with(Value::Null, Some("codex-mcp-client"), "all"),
            "The session asking is in the codex row only. That row is codex's latest session, which may be another one. If that row is unavailable, its tokens are unknown, not 0. Every other row is another agent's session."
        );
        // Droid and agy name no session, so their row is a guess.
        assert_eq!(
            note(Some("droid"), "all"),
            "The session asking is in the droid row only. That row is droid's latest session, which may be another one. If that row is unavailable, its tokens are unknown, not 0. Every other row is another agent's session."
        );
        // On its own, an agent's row has only its own note.
        assert_eq!(note(Some("codex-mcp-client"), "antigravity"), Value::Null);
    }

    /// A Codex rollout in `/work/app`, started at 14:30 and `second`, that
    /// used `input` tokens. `extra` goes into its `session_meta`.
    fn rollout(dir: &TempDir, id: &str, second: u32, input: u64, extra: Value) {
        let mut payload = json!({"id": id, "cwd": "/work/app"});
        for (key, value) in extra.as_object().unwrap() {
            payload[key] = value.clone();
        }
        let usage = json!({"input_tokens": input});
        let lines = [
            json!({"timestamp": format!("2026-11-23T14:30:{second}Z"),
                   "type": "session_meta", "payload": payload}),
            json!({"timestamp": "2026-11-23T14:31:00Z", "type": "event_msg", "payload": {
                "type": "token_count",
                "info": {"total_token_usage": usage, "last_token_usage": usage}}}),
        ];
        dir.write(
            &format!(".codex/sessions/2026/11/23/rollout-{id}.jsonl"),
            &lines.map(|line| line.to_string()).join("\n"),
        );
    }

    fn spawned_by(parent: &str) -> Value {
        json!({"subagent": {"thread_spawn": {"parent_thread_id": parent, "depth": 1}}})
    }

    /// Tools that read the rollouts in `dir`.
    fn rollout_tools(dir: &TempDir) -> Tools {
        Tools::new(Env {
            home: Some(dir.path().to_owned()),
            cwd: Some("/work/app".into()),
            now: Some(NOW),
            started: Some(NOW),
            ..Env::default()
        })
    }

    /// Codex's session row for a call with `meta`.
    fn codex_session(tools: &Tools, client: &str, meta: Value) -> Value {
        let arguments = json!({"harness": "codex", "by": "session"});
        let result = tools.serve(TOKENS, &arguments, Some(client), &meta);
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains("planted"), "{text}");
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn codex_names_the_session_its_tokens_are_for() {
        let dir = TempDir::new("served-codex-ids");
        let main = |id: &str| json!({"session_id": id});
        rollout(&dir, "planted-a", 50, 700, main("planted-a"));
        rollout(&dir, "planted-b", 52, 40, main("planted-b"));
        // A user's fork is a session of its own.
        let fork = json!({"session_id": "planted-fork", "forked_from_id": "planted-a"});
        rollout(&dir, "planted-fork", 53, 3, fork);
        // A subagent of the first session, one of its own, and a review,
        // which names no parent.
        for (id, input, source) in [
            ("planted-sub", 20, spawned_by("planted-a")),
            ("planted-nested", 9, spawned_by("planted-sub")),
            ("planted-review", 1, json!({"subagent": "review"})),
        ] {
            let extra = json!({"session_id": "planted-a", "source": source});
            rollout(&dir, id, 54, input, extra);
        }
        let tools = rollout_tools(&dir);
        for (meta, total) in [
            (
                json!({"sessionId": "planted-a", "threadId": "planted-a"}),
                730,
            ),
            (
                json!({"sessionId": "planted-b", "threadId": "planted-b"}),
                40,
            ),
            (
                json!({"sessionId": "planted-a", "threadId": "planted-nested"}),
                730,
            ),
            (
                json!({"sessionId": "planted-fork", "threadId": "planted-fork"}),
                3,
            ),
            (json!({"threadId": "planted-a"}), 730),
            (json!({"threadId": "planted-b"}), 40),
            (json!({"threadId": "planted-sub"}), 730),
            (json!({"threadId": "planted-nested"}), 730),
        ] {
            let out = codex_session(&tools, "codex-mcp-client", meta.clone());
            assert_eq!(out["total"], total, "{meta}");
            assert_eq!(
                out["matched_by"], "the session id Codex sent with this call",
                "{meta}"
            );
        }
    }

    /// Codex 0.123 to 0.140 send only `threadId`, and their logs have no
    /// `session_id`.
    #[test]
    fn an_older_codex_subagent_is_followed_up_to_its_main_session() {
        let dir = TempDir::new("served-codex-old");
        rollout(&dir, "planted-a", 50, 700, json!({}));
        rollout(&dir, "planted-b", 52, 40, json!({}));
        for (id, parent, input) in [
            ("planted-sub", "planted-a", 20),
            ("planted-nested", "planted-sub", 9),
            // Its main session has no log, so its total isn't known.
            ("planted-orphan", "planted-gone", 5),
        ] {
            let extra = json!({"source": spawned_by(parent)});
            rollout(&dir, id, 54, input, extra);
        }
        // Logs that name each other end the search.
        for (id, parent) in [("planted-x", "planted-y"), ("planted-y", "planted-x")] {
            rollout(&dir, id, 54, 1, json!({"source": spawned_by(parent)}));
        }
        let tools = rollout_tools(&dir);
        for (id, total) in [
            ("planted-a", json!(729)),
            ("planted-b", json!(40)),
            ("planted-sub", json!(729)),
            ("planted-nested", json!(729)),
            ("planted-orphan", Value::Null),
            ("planted-x", Value::Null),
        ] {
            let out = codex_session(&tools, "codex-mcp-client", json!({"threadId": id}));
            assert_eq!(out["total"], total, "{id}");
        }
    }

    #[test]
    fn a_codex_session_without_a_log_never_gets_another_ones_tokens() {
        let dir = TempDir::new("served-codex-ephemeral");
        rollout(&dir, "planted-a", 50, 700, json!({}));
        let tools = rollout_tools(&dir);
        for key in ["sessionId", "threadId"] {
            for id in ["planted-ephemeral", "", "../planted-a"] {
                let out = codex_session(&tools, "codex-mcp-client", json!({key: id}));
                assert_eq!(
                    out,
                    json!({"harness": "codex", "unavailable": "no_session",
                           "message": "These logs don't have the session Codex named. One run with --ephemeral has no log."})
                );
            }
        }
    }

    #[test]
    fn without_an_id_the_codex_session_is_called_a_guess() {
        let dir = TempDir::new("served-codex-guess");
        rollout(&dir, "planted-a", 50, 700, json!({}));
        rollout(&dir, "planted-b", 52, 40, json!({}));
        let tools = rollout_tools(&dir);
        for (client, meta) in [
            ("codex-mcp-client", Value::Null),
            (
                "codex-mcp-client",
                json!({"sessionId": 7, "threadId": null}),
            ),
            // Another client's ids aren't Codex's.
            ("claude-code", json!({"sessionId": "planted-a"})),
        ] {
            let out = codex_session(&tools, client, meta);
            assert_eq!(out["total"], 40);
            let how = out["matched_by"].as_str().unwrap();
            assert!(how.starts_with("a guess:"), "{how}");
        }
    }

    #[test]
    fn a_codex_id_is_found_only_in_the_profile_it_belongs_to() {
        let (dir, work) = (TempDir::new("codex-home"), TempDir::new("codex-work"));
        rollout(&dir, "planted-a", 50, 700, json!({}));
        rollout(&work, "planted-b", 52, 40, json!({}));
        let tools = Tools::new(Env {
            profiles: Some(format!("codex:work={}/.codex", work.path().display())),
            ..Env::clone(&rollout_tools(&dir).env)
        });
        let arguments = json!({"harness": "all", "by": "session"});
        let meta = json!({"sessionId": "planted-a"});
        let result = tools.serve(TOKENS, &arguments, Some("codex-mcp-client"), &meta);
        let out: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        let rows: Vec<(&Value, &Value, &Value)> = out["harnesses"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["harness"] == "codex")
            .map(|row| (&row["profile"], &row["total"], &row["unavailable"]))
            .collect();
        assert_eq!(
            rows,
            [
                (&json!("default"), &json!(700), &Value::Null),
                (&json!("work"), &Value::Null, &json!("no_session")),
            ]
        );
    }

    #[test]
    fn with_several_accounts_the_one_asking_is_named() {
        let (dir, tools) = log_tools();
        let work = dir.path().join("work");
        dir.write(
            "work/sessions/-work-site/other.settings.json",
            r#"{"model": "gpt-6.1-sol", "tokenUsage": {"inputTokens": 5}}"#,
        );
        let tools = Tools::new(Env {
            profiles: Some(format!("droid:work={}", work.display())),
            factory_home: Some(work),
            ..Env::clone(&tools.env)
        });
        let arguments = json!({"harness": "all", "by": "session"});
        let result = tools.serve(TOKENS, &arguments, Some("droid"), &Value::Null);
        let out: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        let droids: Vec<&Value> = out["harnesses"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["harness"] == "droid")
            .map(|row| &row["profile"])
            .collect();
        assert_eq!(droids, ["default", "work"]);
        let note = out["note"].as_str().unwrap();
        assert!(
            note.starts_with("The session asking is in the droid row of profile work only."),
            "{note}"
        );
    }

    #[test]
    fn a_period_that_has_no_effect_is_answered_as_unused() {
        let (_dir, tools) = log_tools();
        for by in ["session", "window"] {
            for harness in ["claude-code", "all"] {
                let (out, error) = ask(
                    &tools,
                    TOKENS,
                    json!({"harness": harness, "by": by, "period": "7d"}),
                );
                assert!(!error);
                assert!(out["period"].as_str().unwrap().starts_with("not used"));
                let (plain, _) = ask(&tools, TOKENS, json!({"harness": harness, "by": by}));
                let mut out = out;
                out.as_object_mut().unwrap().remove("period");
                assert_eq!(out, plain);
            }
        }
    }

    #[test]
    fn a_bad_option_is_refused_with_the_ones_that_work() {
        for (tool, arguments, says) in [
            (
                TOKENS,
                json!({"by": "harness"}),
                "Unknown by harness. Use one of: model, project, session, window. For each agent, pass harness all.",
            ),
            (
                TOKENS,
                json!({"by": 1}),
                "by must be one of: model, project, session, window.",
            ),
            (
                TOKENS,
                json!({"period": "1y", "by": "session"}),
                "Unknown period 1y. Use one of: 5h, 24h, 7d, 30d.",
            ),
            (
                TOKENS,
                json!({"days": 7}),
                "Unknown argument days. token_usage takes: harness, profile, period, by.",
            ),
            (
                LIMITS,
                json!({"harness": "all", "by": "model"}),
                "Unknown argument by. usage_limits takes: harness, profile.",
            ),
            (
                LIMITS,
                json!({"harness": "cursor"}),
                "Unknown harness cursor. Use one of: claude-code, codex, droid, antigravity, all.",
            ),
            (
                LIMITS,
                json!({"harness": "all", "profile": "work"}),
                "profile names one agent's account. Leave it out with harness all, or name the harness: claude-code, codex, droid, antigravity.",
            ),
            (
                LIMITS,
                json!({"harness": "codex", "profile": "work"}),
                "Unknown profile work for codex. Available profiles: default.",
            ),
            (LIMITS, json!([]), "Arguments must be an object."),
        ] {
            let (out, error) = ask(&tools(), tool, arguments);
            assert!(error, "{out}");
            assert_eq!(out["error"], says);
        }
    }

    #[test]
    fn missing_data_says_why_for_one_agent_and_among_all() {
        let (_dir, tools) = codex_tools(
            "served-missing",
            json!({"to11y_unavailable": {"kind": "not_signed_in"}}),
        );
        let missing = json!({"harness": "codex", "unavailable": "not_signed_in",
                             "message": "codex has no stored sign-in."});
        let (out, error) = ask(&tools, LIMITS, json!({"harness": "codex"}));
        assert!(error);
        assert_eq!(out, missing);
        let (out, error) = ask(&tools, LIMITS, json!({"harness": "all"}));
        assert!(!error);
        assert_eq!(out["harnesses"][1], missing);
        let (out, error) = ask(&tools, TOKENS, json!({"harness": "codex", "by": "window"}));
        assert!(error);
        assert_eq!(out, missing);
        let (out, error) = ask(&tools, TOKENS, json!({"harness": "codex"}));
        assert!(error);
        assert_eq!(out["unavailable"], "no_logs");
    }

    #[test]
    fn a_stale_reading_never_passes_for_a_current_one() {
        let dir = TempDir::new("served-stale");
        dir.write(
            "fixtures/antigravity.json",
            include_str!("../../tests/fixtures/antigravity.json"),
        );
        let tools_at = |at: i64| {
            Tools::new(Env {
                home: Some(dir.path().join("home")),
                xdg_cache_home: Some(dir.path().join("cache")),
                fixtures: Some(dir.path().join("fixtures")),
                now: Some(at),
                ..Env::default()
            })
        };
        let (fresh, _) = ask(&tools_at(NOW), LIMITS, json!({"harness": "antigravity"}));
        assert!(fresh.get("stale").is_none() && fresh["blocked"].is_array());
        dir.write(
            "fixtures/antigravity.json",
            r#"{"to11y_unavailable": {"kind": "sign_in_expired"}}"#,
        );
        // The Claude and GPT 5-hour window has reset. Gemini's hasn't.
        let later = tools_at(NOW + 3 * 3600);
        for harness in ["antigravity", "all"] {
            let (out, error) = ask(&later, LIMITS, json!({"harness": harness}));
            assert!(!error, "{out}");
            let row = if harness == "all" {
                &out["harnesses"][3]
            } else {
                &out
            };
            let keys: Vec<&String> = row.as_object().unwrap().keys().collect();
            assert_eq!(keys, ["blocked", "harness", "last_known", "stale"]);
            assert_eq!(row["blocked"], "unknown");
            assert_eq!(row["stale"]["reason"], "sign_in_expired");
            assert!(row["stale"]["message"].is_string());
            assert_eq!(row["stale"]["resets_passed"], "some");
            let last = &row["last_known"];
            assert_eq!(last["age"], "3h");
            assert_eq!(last["blocked"][0]["until"], "2026-11-28T15:34:08Z");
            assert_eq!(last["blocked"][0]["for"], "4d 22h from now");
            for window in last["windows"].as_array().unwrap() {
                let passed = window["window"] == "claude-and-gpt:5h";
                assert_eq!(window["reset_passed"] == true, passed, "{window}");
                let depleted = window["window"] == "gemini:weekly";
                assert_eq!(window["depleted_until"].is_string(), depleted, "{window}");
                if depleted {
                    assert_eq!(window["resets_in"], "4d 22h from now");
                }
            }
        }
        let (out, _) = ask(
            &later,
            TOKENS,
            json!({"harness": "antigravity", "by": "window"}),
        );
        assert!(out.get("windows").is_none(), "{out}");
        assert_eq!(out["stale"]["reason"], "sign_in_expired");
        assert!(out["last_known"]["windows"].is_array());
    }

    /// Codex windows whose length is missing share the id `window`.
    #[test]
    fn stale_windows_with_one_name_keep_their_own_resets() {
        let dir = TempDir::new("served-stale-twins");
        let tools_at = |name: &str, at: i64| {
            Tools::new(Env {
                home: Some(dir.path().join("home")),
                xdg_cache_home: Some(dir.path().join(name)),
                fixtures: Some(dir.path().join("fixtures")),
                now: Some(at),
                ..Env::default()
            })
        };
        // After two hours the first window has reset and the second hasn't.
        for (name, used) in [("full", 100), ("half", 50)] {
            let reading = json!({"rate_limit": {
                "primary_window": {"used_percent": 100, "reset_after_seconds": 3600},
                "secondary_window": {"used_percent": used, "reset_after_seconds": 86_400},
            }});
            dir.write("fixtures/codex.json", &reading.to_string());
            ask(&tools_at(name, NOW), LIMITS, json!({"harness": "codex"}));
            dir.write(
                "fixtures/codex.json",
                r#"{"to11y_unavailable": {"kind": "sign_in_expired"}}"#,
            );
            let later = tools_at(name, NOW + 2 * 3600);
            let (served, _) = ask(&later, LIMITS, json!({"harness": "codex"}));
            let command = later.call("usage_limits", &json!({"harness": "codex"}));
            let command = command["content"][0]["text"].as_str().unwrap();
            let command: Value = serde_json::from_str(command).unwrap();
            for out in [served, command] {
                let windows = &out["last_known"]["windows"];
                assert_eq!(windows[0]["reset_passed"], true, "{out}");
                assert!(windows[1].get("reset_passed").is_none(), "{out}");
                assert_eq!(windows[1]["depleted_until"].is_string(), used == 100);
            }
            // Among all, only the second window is listed, and only when it
            // doesn't block.
            let (all, _) = ask(&later, LIMITS, json!({"harness": "all"}));
            let windows = &all["harnesses"][1]["last_known"]["windows"];
            let windows = windows.as_array().unwrap();
            assert_eq!(windows.len(), usize::from(used == 50), "{all}");
            for window in windows {
                assert!(window.get("reset_passed").is_none(), "{all}");
            }
        }
    }

    #[test]
    fn a_reading_the_harness_saved_is_called_one() {
        let dir = TempDir::new("served-saved");
        dir.write(
            "home/.claude/.credentials.json",
            r#"{"claudeAiOauth":{"accessToken":"secret-token","subscriptionType":"max"}}"#,
        );
        let utilization: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/claude-code.json")).unwrap();
        let settings = json!({
            "oauthAccount": {"accountUuid": "secret-account"},
            "cachedUsageUtilization": {
                "fetchedAtMs": (NOW - 60) * 1000,
                "accountUuid": "secret-account",
                "utilization": utilization,
            },
        });
        dir.write("home/.claude.json", &settings.to_string());
        let tools = Tools::new(Env {
            home: Some(dir.path().join("home")),
            now: Some(NOW),
            // Nothing is served for any harness, so none is ever asked.
            fixtures: Some(dir.path().join("none")),
            ..Env::default()
        });
        let (out, error) = ask(&tools, LIMITS, json!({"harness": "claude-code"}));
        assert!(!error, "{out}");
        assert_eq!(out["saved_copy"]["age"], "1m", "{out}");
        assert!(out["saved_copy"]["message"].is_string());
        assert!(!out.to_string().contains("secret"));
    }

    #[test]
    fn no_fixture_identifier_reaches_any_result() {
        let (_dir, tools) = log_tools();
        let mut calls = vec![(LIMITS, json!({"harness": "all"}))];
        for harness in Harness::ALL {
            calls.push((LIMITS, json!({"harness": harness.name()})));
        }
        for by in By::ALL {
            calls.push((TOKENS, json!({"harness": "all", "by": by.name()})));
        }
        for (tool, arguments) in calls {
            let text = tools
                .serve(tool, &arguments, None, &Value::Null)
                .to_string();
            for secret in [
                "user-fixture",
                "00000000-0000-4000-8000",
                "example.invalid",
                "planted",
                "0f3a9c1e2b7d44aa",
            ] {
                assert!(!text.contains(secret), "{tool} leaked {secret}: {text}");
            }
        }
    }
}
