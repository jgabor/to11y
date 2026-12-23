//! The two tools the MCP server offers. An agent pays for their definitions
//! in every session and for a result on every call, so both are short. Each
//! covers one agent, or all of them with `"harness": "all"`, and gives every
//! agent the same row.

use serde_json::{Map, Value, json};

use super::{
    Target, Tools, failure, harness_names, known_arguments, last_known, parse_period,
    parse_profile, percent, place, put, resets_passed_summary, result, safe_rate, saved_copy, text,
};
use crate::cache::Reading;
use crate::env::Env;
use crate::model::{Credits, Harness, Origin, Snapshot, Unavailable};
use crate::pace::{self, Assessed, Scope, Verdict};
use crate::profiles::{self, Profile};
use crate::time;
use crate::tokens::report::{self, Answer, By, Detail};
use crate::tokens::{Period, codex, local_activity_since};

const LIMITS: &str = "usage_limits";
const TOKENS: &str = "token_usage";
/// The harness argument that asks for every agent.
const ALL: &str = "all";

/// Said of every agent's limits together.
const TIGHTEST: &str = "windows lists only the tightest limit of each scope that isn't blocked, \
and limits forecast to run out. Name one harness to see all of its limits.";
/// Said of every agent's tokens together, by model and by project.
const TOTALS: &str = "Name one harness for more rows, and for input, cache, and output tokens.";
/// Said of tokens by limit window.
const LOCAL: &str = "Tokens are from this machine's logs only. used_percent also counts other \
devices and the web.";
/// Said next to `LOCAL` of every agent's.
const RUNNING: &str = "Only running limits are listed. unknown means no model in the logs matched \
the limit. Name one harness for the rest.";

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
        let readings = self.readings(targets, now);
        let rows = readings
            .iter()
            .map(|((harness, profile, show), reading)| {
                let mut row = self.named(*harness, profile, *show, all);
                if reading.snapshot.is_some() && reading.failure.is_some() {
                    row.insert("blocked".to_owned(), json!("unknown"));
                }
                reading_row(row, *harness, profile, reading, now, all, |snapshot| {
                    if all {
                        brief_limits(snapshot, now)
                    } else {
                        limits(snapshot, now, reading.failure.is_some())
                    }
                })
            })
            .collect();
        let mut shared = Map::new();
        if all {
            shared.insert("note".to_owned(), json!(TIGHTEST));
            put(&mut shared, "stale_reasons", stale_reasons(&readings));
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
        let detail = if all {
            Detail::among(targets.len(), by)
        } else {
            Detail::ONE
        };
        let now = self.env.now();
        // Another client's ids aren't Codex's, whatever they are called.
        let codex_id = match self.harness(None, client) {
            Ok(Harness::Codex) => codex::caller(meta),
            _ => None,
        };
        let mut shared = Map::new();
        let note = match by {
            Some(By::Session) if all => json!(self.asking(client, codex_id.is_some())),
            Some(By::Model | By::Project) if all => json!(TOTALS),
            Some(By::Window) if all => json!(format!("{LOCAL} {RUNNING}")),
            Some(By::Window) => json!(LOCAL),
            _ => Value::Null,
        };
        put(&mut shared, "note", note);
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
            let readings = self.readings(targets, now);
            if all {
                put(&mut shared, "stale_reasons", stale_reasons(&readings));
            }
            readings
                .iter()
                .map(|((harness, profile, show), reading)| {
                    let row = self.named(*harness, profile, *show, all);
                    reading_row(row, *harness, profile, reading, now, all, |snapshot| {
                        let usage = if all {
                            report::brief_window_usage
                        } else {
                            report::window_usage
                        };
                        usage(*harness, &profile.env, now, snapshot)
                    })
                })
                .collect()
        } else {
            targets
                .iter()
                .map(|(harness, profile, show)| {
                    let mut row = self.named(*harness, profile, *show, all);
                    let (usage, is_error) =
                        report::usage(*harness, &profile.env, now, span, by, codex_id, detail);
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
/// with why there is none. `brief` is for one of several rows.
fn reading_row(
    mut row: Map<String, Value>,
    harness: Harness,
    profile: &Profile,
    reading: &Reading,
    now: i64,
    brief: bool,
    body: impl FnOnce(&Snapshot) -> Map<String, Value>,
) -> Answer {
    let Some(snapshot) = &reading.snapshot else {
        let why = reading.failure.as_ref();
        let why = why.unwrap_or(&Unavailable::NotSignedIn);
        row.insert("unavailable".to_owned(), json!(why.kind()));
        row.insert("message".to_owned(), json!(why.message(harness)));
        return (Value::Object(row), true);
    };
    let mut body = body(snapshot);
    if snapshot.origin == Origin::Saved {
        let mut saved = saved_copy(harness, snapshot, now);
        if brief && let Value::Object(saved) = &mut saved {
            saved.remove("message");
        }
        body.insert("saved_copy".to_owned(), saved);
    }
    match &reading.failure {
        Some(why) if brief => place_brief(&mut row, body, why, snapshot, &profile.env, now),
        _ => place(&mut row, body, reading, &profile.env, now, true),
    }
    (Value::Object(row), false)
}

/// `place` for one of several stale rows. `stale` says only what sets the
/// row apart: `stale_reasons` explains the reason, `last_known` has the age,
/// and resets and activity are there only when there were any.
fn place_brief(
    row: &mut Map<String, Value>,
    body: Map<String, Value>,
    why: &Unavailable,
    snapshot: &Snapshot,
    env: &Env,
    now: i64,
) {
    let mut stale = Map::new();
    stale.insert("reason".to_owned(), json!(why.kind()));
    if reason(why).is_none() {
        stale.insert("message".to_owned(), json!(why.message(snapshot.harness)));
    }
    if let Some(passed @ ("some" | "all")) = resets_passed_summary(&snapshot.windows, now) {
        stale.insert("resets_passed".to_owned(), json!(passed));
    }
    if local_activity_since(snapshot.harness, env, snapshot.fetched_at, now) == Some(true) {
        stale.insert("local_activity_since".to_owned(), json!(true));
    }
    row.insert("stale".to_owned(), stale.into());
    let age = time::duration(now - snapshot.fetched_at);
    row.insert("last_known".to_owned(), last_known(age, body));
}

/// What a reason for a stale reading means for any agent, or `None` when
/// each case needs a message of its own.
fn reason(why: &Unavailable) -> Option<&'static str> {
    match why {
        Unavailable::NotInstalled => Some("The agent isn't set up on this machine."),
        Unavailable::NotSignedIn => Some("The agent has no stored sign-in."),
        Unavailable::SignInExpired => Some("The sign-in has expired. Using the agent renews it."),
        Unavailable::SignInRefused(_) => {
            Some("The sign-in was refused. Sign in to the agent again.")
        }
        Unavailable::KeyringLocked => {
            Some("The system keyring is locked. Unlock it, then ask again.")
        }
        Unavailable::KeyringMissing => {
            Some("No Secret Service is running, so the keyring can't be read.")
        }
        Unavailable::Unsupported(_) | Unavailable::Failed(_) => None,
    }
}

/// The reasons that stale rows give, each explained once.
fn stale_reasons(readings: &[(Target, Reading)]) -> Value {
    let reasons: Map<String, Value> = readings
        .iter()
        .filter(|(_, reading)| reading.snapshot.is_some())
        .filter_map(|(_, reading)| reading.failure.as_ref())
        .filter_map(|why| Some((why.kind().to_owned(), json!(reason(why)?))))
        .collect();
    if reasons.is_empty() {
        Value::Null
    } else {
        reasons.into()
    }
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

/// What `usage_limits` says about one account. In a `stale` reading, a bare
/// `1h 32m` was taken as counted from the reading, so there it says from
/// when.
fn limits(snapshot: &Snapshot, now: i64, stale: bool) -> Map<String, Value> {
    let times = Times::Apart { now, stale };
    let (assessed, scopes) = pace::assess(&snapshot.windows, now);
    let mut out = Map::new();
    out.insert("blocked".to_owned(), blocks(&scopes, &assessed, times));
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
    let windows: Vec<Value> = assessed.iter().map(|a| window(a, times)).collect();
    out.insert("windows".to_owned(), windows.into());
    out
}

/// What `usage_limits` says about one of several accounts: what is blocked,
/// the windows that `TIGHTEST` says it lists, and the plan and credits.
fn brief_limits(snapshot: &Snapshot, now: i64) -> Map<String, Value> {
    let times = Times::Together { now };
    let (assessed, scopes) = pace::assess(&snapshot.windows, now);
    let mut out = Map::new();
    out.insert("blocked".to_owned(), blocks(&scopes, &assessed, times));
    put(&mut out, "plan", json!(snapshot.plan));
    out.insert(
        "credits".to_owned(),
        match &snapshot.credits {
            Some(credits) => brief_credits(credits),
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
    let windows: Vec<Value> = assessed
        .iter()
        .zip(&snapshot.windows)
        .enumerate()
        .filter(|(i, (a, _))| tightest.contains(i) || a.pace.exhausts_at.is_some())
        .map(|(_, (a, read))| {
            let mut row = brief_window(a, times);
            if read.reset_passed(now) {
                row.insert("reset_passed".to_owned(), json!(true));
            }
            Value::Object(row)
        })
        .collect();
    out.insert("windows".to_owned(), windows.into());
    out
}

/// `off` when credits are off and none are left, and the whole report
/// otherwise.
fn brief_credits(credits: &Credits) -> Value {
    let left = credits.balance.as_ref().is_some_and(|b| b.amount > 0.0);
    if credits.enabled == Some(false) && !left {
        json!("off")
    } else {
        credits.report()
    }
}

/// How a result gives a time to come.
#[derive(Clone, Copy)]
enum Times {
    /// As a date, and as the time left in a field of its own.
    Apart { now: i64, stale: bool },
    /// As both in one field, which takes less room.
    Together { now: i64 },
}

impl Times {
    /// Adds `at` to `row`, under the first two of `names` or the last.
    fn put(self, row: &mut Map<String, Value>, names: [&str; 3], at: i64) {
        let date = time::format(at);
        let [name, left_name, both_name] = names;
        match self {
            Times::Apart { now, stale } => {
                let left = time::duration(at - now);
                let left = if stale { left + " from now" } else { left };
                row.insert(name.to_owned(), json!(date));
                row.insert(left_name.to_owned(), json!(left));
            }
            Times::Together { now } => {
                let left = time::duration(at - now);
                row.insert(
                    both_name.to_owned(),
                    json!(format!("{date}, {left} from now")),
                );
            }
        }
    }
}

const UNTIL: [&str; 3] = ["until", "for", "until"];
const RESETS: [&str; 3] = ["resets_at", "resets_in", "resets"];
const RUNS_OUT: [&str; 3] = ["runs_out_at", "runs_out_in", "runs_out"];

/// What is blocked. Without a window to tell by, an empty list would say
/// that nothing is.
fn blocks(scopes: &[Scope], assessed: &[Assessed], times: Times) -> Value {
    if scopes.is_empty() {
        return json!("unknown");
    }
    scopes
        .iter()
        .filter(|scope| scope.blocked)
        .map(|scope| block(scope, assessed, times))
        .collect::<Vec<_>>()
        .into()
}

/// The models that can't be used, the exhausted window that keeps it so the
/// longest, and when that ends.
fn block(scope: &Scope, assessed: &[Assessed], times: Times) -> Value {
    let mut row = Map::new();
    // `scope` left agents waiting for every scope to clear. Each is a group
    // of models with limits of its own.
    row.insert("models".to_owned(), json!(scope.name));
    // The one that blocks each group is left to a result for one agent.
    if let Times::Apart { .. } = times {
        let by = scope.blocked_by.map(|index| &assessed[index].window.id);
        put(&mut row, "by", json!(by));
    }
    match scope.blocked_until {
        Some(at) => times.put(&mut row, UNTIL, at),
        None => {
            row.insert("until".to_owned(), json!("unknown"));
        }
    }
    Value::Object(row)
}

/// A window with its use, its resets, and when it is forecast to run out.
fn brief_window(a: &Assessed, times: Times) -> Map<String, Value> {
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
        return row;
    }
    row.insert("used_percent".to_owned(), percent(a.window.used_percent));
    if let Some(at) = a.window.resets_at {
        times.put(&mut row, RESETS, at);
    }
    if let Some(at) = a.pace.exhausts_at {
        times.put(&mut row, RUNS_OUT, at);
    }
    row
}

/// `brief_window`, with the forecast and the rate that would last.
fn window(a: &Assessed, times: Times) -> Value {
    let mut row = brief_window(a, times);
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
    /// How many models and projects `plant_many` gives each agent.
    const MANY: u64 = 12;

    /// Adds logs to the fixtures in `home`, so that every agent has used
    /// `MANY` models in as many projects, all in its latest session where one
    /// can. Names and counts are as long as a month of heavy use makes them.
    fn plant_many(dir: &TempDir) {
        let at = "2026-11-23T13:30:00Z";
        let model = |i: u64| format!("gemini-flash-orchestrator-{i}");
        let project = |i: u64| format!("/srv/worktrees/agent-plus/{i}-antigravity-third-harness");
        let (mut claude, mut droid, mut antigravity) = (vec![], vec![], vec![]);
        for i in 0..MANY {
            let (input, cached) = (1_365_266 + i, 2_594_804_912 - i * 100_000_000);
            let (written, output, reasoning) = (75_622_875, 11_792_329, 5_981_846);
            claude.push(json!({
                "type": "assistant", "timestamp": at, "requestId": "many",
                "sessionId": "planted-session-claude", "cwd": project(i),
                "message": {"id": format!("many-{i}"), "model": model(i), "usage": {
                    "input_tokens": input, "cache_read_input_tokens": cached,
                    "cache_creation_input_tokens": written, "output_tokens": output,
                    "output_tokens_details": {"thinking_tokens": reasoning}}}
            }));
            let session = format!("planted-many-{i}");
            let start = json!({"type": "session_start", "id": session, "cwd": project(i)});
            dir.write(
                &format!("home/.factory/sessions/-many/{session}.jsonl"),
                &start.to_string(),
            );
            let context = json!({
                "inputTokens": input, "cacheReadInputTokens": cached,
                "cachedTokensWritten": written, "outputTokens": output,
                "reasoningTokens": reasoning, "upstreamResponseId": format!("many-{i}"),
                "tags": {"sessionId": session, "modelId": model(i)}
            });
            droid.push(format!(
                "[{at}] INFO: [Agent] Streaming result | Context: {context}"
            ));
            antigravity.push(json!({
                "step_index": 100 + i, "source": "MODEL", "created_at": at, "model": model(i),
                "input_tokens": input, "cache_read_tokens": cached, "output_tokens": output
            }));
            let meta = json!({
                "id": session, "session_id": "planted-session-codex", "cwd": project(i)
            });
            let turn = json!({"model": model(i), "cwd": project(i)});
            let usage = json!({
                "input_tokens": input + cached + written, "cached_input_tokens": cached,
                "cache_write_input_tokens": written, "output_tokens": output,
                "reasoning_output_tokens": reasoning
            });
            let count = json!({"type": "token_count", "info": {
                "total_token_usage": usage, "last_token_usage": usage}});
            let rollout = [
                ("session_meta", meta),
                ("turn_context", turn),
                ("event_msg", count),
            ]
            .map(|(kind, payload)| {
                json!({"timestamp": at, "type": kind, "payload": payload}).to_string()
            });
            dir.write(
                &format!("home/.codex/sessions/2026/11/23/rollout-{session}.jsonl"),
                &rollout.join("\n"),
            );
        }
        let lines = |rows: Vec<Value>| {
            let rows: Vec<String> = rows.iter().map(Value::to_string).collect();
            rows.join("\n")
        };
        let subagents = "home/.claude/projects/-work-app/planted-session-claude/subagents";
        dir.write(&format!("{subagents}/agent-many.jsonl"), &lines(claude));
        dir.write(
            "home/.factory/logs/droid-log-single.log.many",
            &droid.join("\n"),
        );
        let brain = "home/.gemini/antigravity-cli/brain/planted-conversation";
        let transcript = format!("{brain}/.system_generated/logs/transcript_full.jsonl");
        let own = std::fs::read_to_string(dir.path().join(&transcript)).unwrap();
        let all = format!("{}\n{}", own.trim_end(), lines(antigravity));
        dir.write(&transcript, &all);
    }

    /// Tools that read the fixtures and logs in `dir`.
    fn budget_tools(dir: &TempDir, now: i64) -> Tools {
        Tools::new(Env {
            home: Some(dir.path().join("home")),
            xdg_cache_home: Some(dir.path().join("cache")),
            fixtures: Some(dir.path().join("fixtures")),
            claude_session_id: Some("planted-session-claude".to_owned()),
            cwd: Some("/work/app".into()),
            started: Some(NOW - 4800),
            now: Some(now),
            ..Env::default()
        })
    }

    /// Every kind of call the two tools take, for each agent and for all,
    /// from each client that changes the answer.
    fn every_result(tools: &Tools, mut check: impl FnMut(&str, &Value)) {
        let codex = json!({"sessionId": "planted-session-codex"});
        let clients = [
            (None, Value::Null),
            (Some("claude-code"), Value::Null),
            (Some("codex-mcp-client"), codex),
            (Some("droid"), Value::Null),
        ];
        for harness in Harness::ALL.iter().map(|h| h.name()).chain([ALL]) {
            let mut calls = vec![
                (LIMITS, json!({"harness": harness})),
                (TOKENS, json!({"harness": harness, "period": "30d"})),
            ];
            for by in By::ALL.map(By::name) {
                let arguments = json!({"harness": harness, "period": "30d", "by": by});
                calls.push((TOKENS, arguments));
            }
            for (tool, arguments) in calls {
                for (client, meta) in &clients {
                    let result = tools.serve(tool, &arguments, *client, meta);
                    let text = result["content"][0]["text"].as_str().unwrap();
                    let name = format!("{tool} {arguments} for {client:?}");
                    check(&name, &serde_json::from_str(text).unwrap());
                }
            }
        }
    }

    #[test]
    fn every_result_fits_the_budget() {
        let dir = TempDir::new("served-budget");
        let fixtures = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures"));
        dir.copy(&fixtures.join("logs/home"), "home");
        let set = |reading: &dyn Fn(&str) -> String| {
            for harness in Harness::ALL {
                let name = format!("{}.json", harness.name());
                dir.write(&format!("fixtures/{name}"), &reading(&name));
            }
        };
        let good = |name: &str| std::fs::read_to_string(fixtures.join(name)).unwrap();
        let mut over = Vec::new();
        for logs in ["few", "many"] {
            if logs == "many" {
                plant_many(&dir);
            }
            let mut check = |age: &str, tools: &Tools| {
                every_result(tools, |name, out| {
                    let size = out.to_string().len();
                    if size > MOST_BYTES {
                        over.push(format!("{size} bytes, {age}, {logs} models: {name}"));
                    }
                });
            };
            set(&good);
            check("current", &budget_tools(&dir, NOW));
            for why in [
                json!({"kind": "sign_in_expired"}),
                json!({"kind": "sign_in_refused",
                       "detail": "Anthropic refused the stored sign-in (HTTP 401)."}),
                json!({"kind": "keyring_missing"}),
            ] {
                set(&|_| json!({ "to11y_unavailable": why }).to_string());
                let later = budget_tools(&dir, NOW + 3600);
                let (out, _) = ask(&later, LIMITS, json!({"harness": ALL}));
                let rows = out["harnesses"].as_array().unwrap();
                assert!(rows.iter().all(|row| row["stale"].is_object()), "{out}");
                check(why["kind"].as_str().unwrap(), &later);
            }
        }
        assert!(over.is_empty(), "{over:#?}");
    }

    #[test]
    fn small_models_and_projects_are_one_row_and_still_add_up() {
        let dir = TempDir::new("served-many");
        let fixtures = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures"));
        dir.copy(&fixtures.join("logs/home"), "home");
        plant_many(&dir);
        let tools = budget_tools(&dir, NOW);
        for (by, key) in [("model", "models"), ("project", "projects")] {
            let arguments = |harness: &str| json!({"harness": harness, "by": by});
            let (all, _) = ask(&tools, TOKENS, arguments(ALL));
            for (row, harness) in all["harnesses"]
                .as_array()
                .unwrap()
                .iter()
                .zip(Harness::ALL)
            {
                if by == "project" && harness == Harness::Antigravity {
                    continue;
                }
                let (one, _) = ask(&tools, TOKENS, arguments(harness.name()));
                assert_eq!(row["total"], one["total"]);
                for (out, listed) in [(row, 3), (&one, 5)] {
                    let parts = out[key].as_array().unwrap();
                    assert_eq!(parts.len(), listed + 1, "{out}");
                    let others = parts[listed][by].as_str().unwrap();
                    assert!(others.ends_with(" others"), "{others}");
                    let sum: u64 = parts.iter().map(|p| p["total"].as_u64().unwrap()).sum();
                    assert_eq!(json!(sum), out["total"]);
                    assert_eq!(parts[0]["input"].is_u64(), listed == 5, "{out}");
                }
            }
        }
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
            block(
                &scopes[0],
                &assessed,
                Times::Apart {
                    now: NOW,
                    stale: false
                }
            ),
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
            if harness == "all" {
                let both = "2026-11-28T01:31:53Z, 4d 11h from now";
                assert_eq!(window["runs_out"], both);
                continue;
            }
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

    /// The rows of one agent's result as they are among every agent's: only
    /// totals, and only the windows that are running.
    fn brief(rows: &Value) -> Value {
        let Some(rows) = rows.as_array() else {
            return rows.clone();
        };
        rows.iter()
            .filter(|row| row.get("state").is_none())
            .map(|row| {
                if row.get("note").is_some() {
                    return json!({"window": row["window"], "tokens": "unknown"});
                }
                let mut row = row.clone();
                if let Some(tokens) = row.get("tokens") {
                    row["tokens"] = tokens["total"].clone();
                    return row;
                }
                let split = ["input", "cache_read", "cache_write", "output", "reasoning"];
                row.as_object_mut()
                    .unwrap()
                    .retain(|key, _| key != "requests" && !split.contains(&key.as_str()));
                row
            })
            .collect::<Vec<_>>()
            .into()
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
                    By::Session if harness == Harness::Droid => "total",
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
                assert_eq!(row[key], brief(&own.0[key]), "{harness:?} by {by:?}");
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
            if harness == "all" {
                let why = "The sign-in has expired. Using the agent renews it.";
                assert_eq!(out["stale_reasons"], json!({"sign_in_expired": why}));
            } else {
                assert!(row["stale"]["message"].is_string());
            }
            assert_eq!(row["stale"]["resets_passed"], "some");
            let last = &row["last_known"];
            assert_eq!(last["age"], "3h");
            if harness == "all" {
                assert_eq!(
                    last["blocked"],
                    json!([{"models": "gemini",
                            "until": "2026-11-28T15:34:08Z, 4d 22h from now"}])
                );
            } else {
                assert_eq!(last["blocked"][0]["until"], "2026-11-28T15:34:08Z");
                assert_eq!(last["blocked"][0]["for"], "4d 22h from now");
            }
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

    /// A failure's own message is all there is to say about it, so it stays
    /// with its row, and so does activity after the reading.
    #[test]
    fn a_stale_row_among_all_says_what_only_it_knows() {
        let dir = TempDir::new("served-stale-row");
        dir.write(
            "fixtures/codex.json",
            include_str!("../../tests/fixtures/codex.json"),
        );
        ask(
            &budget_tools(&dir, NOW),
            LIMITS,
            json!({"harness": "codex"}),
        );
        let failed = "OpenAI answered the usage request with HTTP 500.";
        let failure = json!({"to11y_unavailable": {"kind": "failed", "detail": failed}});
        dir.write("fixtures/codex.json", &failure.to_string());
        let stale = |at: i64| {
            let tools = budget_tools(&dir, at);
            let (out, _) = ask(&tools, LIMITS, json!({"harness": "all"}));
            assert!(out.get("stale_reasons").is_none(), "{out}");
            out["harnesses"][1]["stale"].clone()
        };
        let expected = json!({"reason": "failed", "message": failed});
        assert_eq!(stale(NOW + 60), expected);
        let used = json!({"input_tokens": 5});
        let lines = [
            json!({"timestamp": "2026-11-23T14:40:00Z", "type": "session_meta",
                   "payload": {"id": "planted-later", "cwd": "/work/app"}}),
            json!({"timestamp": "2026-11-23T14:40:10Z", "type": "event_msg", "payload": {
                "type": "token_count",
                "info": {"total_token_usage": used, "last_token_usage": used}}}),
        ];
        dir.write(
            "home/.codex/sessions/2026/11/23/rollout-later.jsonl",
            &lines.map(|line| line.to_string()).join("\n"),
        );
        let expected = json!({"reason": "failed", "message": failed,
                              "local_activity_since": true});
        assert_eq!(stale(NOW + 3600), expected);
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
