//! The seventeen commands, one question each, and what they share with the two
//! MCP tools in `served`: readings, accounts, and the shape of a stale
//! result. Results are compact JSON in a text block, with relative times so
//! an agent does no date math.

pub mod served;

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::cache::{Cache, Reading};
use crate::creds::{self, KEYCHAIN_TIMEOUT, Keychain, Keyring, SecretService};
use crate::env::Env;
use crate::http;
use crate::model::{Harness, Origin, Snapshot, Unavailable, Window};
use crate::pace::{self, Assessed, Scope, Verdict};
use crate::profiles::{self, Profile};
use crate::providers::{self, Context};
use crate::time;
use crate::tokens::{self, Period, report};

/// What a tool takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Args {
    None,
    Harness,
    HarnessPeriod,
    Period,
}

impl Args {
    fn harness(self) -> bool {
        matches!(self, Args::Harness | Args::HarnessPeriod)
    }

    fn period(self) -> bool {
        matches!(self, Args::HarnessPeriod | Args::Period)
    }
}

struct Tool {
    name: &'static str,
    description: &'static str,
    args: Args,
    /// Reads only local files, with no call to a provider.
    local: bool,
}

const TOOLS: [Tool; 17] = [
    Tool {
        name: "usage_limits",
        description: "Show a coding agent's subscription usage limits: percent used, time to reset, and pace for each 5-hour, weekly, or monthly window.",
        args: Args::Harness,
        local: false,
    },
    Tool {
        name: "usage_pace",
        description: "Check whether subscription quota is being used too fast: percent used against percent of the window elapsed, with a safe hourly rate.",
        args: Args::Harness,
        local: false,
    },
    Tool {
        name: "usage_forecast",
        description: "Forecast whether a subscription usage limit will run out before it resets, and when, at the current rate of use.",
        args: Args::Harness,
        local: false,
    },
    Tool {
        name: "usage_reset_times",
        description: "List when each subscription usage limit window resets, as a timestamp and as time remaining.",
        args: Args::Harness,
        local: false,
    },
    Tool {
        name: "usage_remaining_quota",
        description: "Show how much subscription quota is left in each usage window, and the tightest limit for each model group or pool.",
        args: Args::Harness,
        local: false,
    },
    Tool {
        name: "rate_limit_status",
        description: "Check whether a coding agent is rate limited right now because a usage limit is used up, and until when.",
        args: Args::Harness,
        local: false,
    },
    Tool {
        name: "usage_extra_credits",
        description: "Show extra usage, overage, or credit balance beyond the limits included in a subscription.",
        args: Args::Harness,
        local: false,
    },
    Tool {
        name: "subscription_plan",
        description: "Show which subscription plan and tier a coding agent's account is on.",
        args: Args::Harness,
        local: false,
    },
    Tool {
        name: "usage_limits_all_harnesses",
        description: "Compare subscription usage limits across Claude Code, Codex, Droid, and Antigravity to find which coding agent has headroom left.",
        args: Args::None,
        local: false,
    },
    Tool {
        name: "usage_login_status",
        description: "Explain why subscription usage data is missing or stale: sign-in, keyring, and last check for a coding agent.",
        args: Args::Harness,
        local: false,
    },
    Tool {
        name: "token_usage_session",
        description: "Show how many tokens this coding agent session has used so far: input, cache reads and writes, output, and reasoning, by model.",
        args: Args::Harness,
        local: true,
    },
    Tool {
        name: "token_usage_recent",
        description: "Show the tokens a coding agent used in the last 5 hours, 24 hours, 7 days, or 30 days, from its local logs.",
        args: Args::HarnessPeriod,
        local: true,
    },
    Tool {
        name: "token_usage_by_model",
        description: "Break down token usage by model over a recent period, with the share of input read from the prompt cache.",
        args: Args::HarnessPeriod,
        local: true,
    },
    Tool {
        name: "token_usage_by_project",
        description: "Break down token usage by project, meaning working directory, over a recent period to see which projects use the most.",
        args: Args::HarnessPeriod,
        local: true,
    },
    Tool {
        name: "token_usage_limit_windows",
        description: "Show how many tokens went into each current subscription usage limit window, next to the percent of the limit used.",
        args: Args::Harness,
        local: false,
    },
    Tool {
        name: "token_usage_all_harnesses",
        description: "Compare token usage across Claude Code, Codex, Droid, and Antigravity over a recent period.",
        args: Args::Period,
        local: true,
    },
    Tool {
        name: "token_usage_sources",
        description: "Explain why token usage data is missing: where a coding agent's logs are, how many files there are, and how recent.",
        args: Args::Harness,
        local: true,
    },
];

const HTTP_TIMEOUT: Duration = Duration::from_secs(5);

pub fn exists(name: &str) -> bool {
    TOOLS.iter().any(|tool| tool.name == name)
}

/// Checks `arguments` for the tool `name` the way a call would, and says
/// whether the tool takes a harness.
pub fn check(name: &str, arguments: &Value) -> Result<bool, String> {
    let tool = TOOLS
        .iter()
        .find(|tool| tool.name == name)
        .ok_or_else(|| format!("Unknown tool: {name}"))?;
    parse_arguments(tool, arguments)?;
    Ok(tool.args.harness())
}

/// What `to11y tools` prints: the commands, in the form of an MCP
/// `tools/list` result.
pub fn list() -> Value {
    let names: Vec<&str> = Harness::ALL.iter().map(|h| h.name()).collect();
    let periods: Vec<&str> = Period::ALL.iter().map(|p| p.name()).collect();
    let tools: Vec<Value> = TOOLS
        .iter()
        .map(|tool| {
            let mut properties = Map::new();
            if tool.args.harness() {
                properties.insert(
                    "harness".to_owned(),
                    json!({
                        "type": "string",
                        "enum": names,
                        "description": "Coding agent to check. Defaults to the one calling.",
                    }),
                );
                properties.insert(
                    "profile".to_owned(),
                    json!({
                        "type": "string",
                        "description": "Account profile.",
                    }),
                );
            }
            if tool.args.period() {
                properties.insert(
                    "period".to_owned(),
                    json!({
                        "type": "string",
                        "enum": periods,
                        "description": "How far back to look. Defaults to 24h.",
                    }),
                );
            }
            json!({
                "name": tool.name,
                "description": tool.description,
                "inputSchema": {
                    "type": "object",
                    "properties": properties,
                    "additionalProperties": false,
                },
                "annotations": { "readOnlyHint": true, "openWorldHint": !tool.local },
            })
        })
        .collect();
    json!({ "tools": tools })
}

/// An account to report on, and whether its results name the profile.
type Target = (Harness, Profile, bool);

pub struct Tools {
    env: Arc<Env>,
    cache: Cache,
    /// Built on first use, so startup does no work.
    context: OnceLock<Context>,
}

impl Tools {
    pub fn new(env: Env) -> Self {
        Tools {
            cache: Cache::new(env.cache_dir()),
            env: Arc::new(env),
            context: OnceLock::new(),
        }
    }

    fn context(&self) -> &Context {
        self.context.get_or_init(|| {
            let keyring: Arc<dyn Keyring> = match &self.env.security {
                Some(program) => Arc::new(Keychain {
                    program: program.clone(),
                    timeout: KEYCHAIN_TIMEOUT,
                    state: self.env.keychain_state,
                    no_prompt: AtomicBool::new(false),
                }),
                None => Arc::new(SecretService {
                    address: self.env.dbus_address.clone(),
                }),
            };
            Context {
                env: Arc::clone(&self.env),
                keyring,
                client: http::Client::new(HTTP_TIMEOUT),
            }
        })
    }

    fn context_for(&self, env: &Env) -> Context {
        let base = self.context();
        Context {
            env: Arc::new(env.clone()),
            keyring: Arc::clone(&base.keyring),
            client: base.client.clone(),
        }
    }

    /// Runs a command. The result has the form of an MCP `tools/call` result.
    pub fn call(&self, name: &str, arguments: &Value) -> Value {
        let now = self.env.now();
        let Some(tool) = TOOLS.iter().find(|tool| tool.name == name) else {
            return failure(&format!("Unknown tool: {name}"));
        };
        let (named, requested_profile, period) = match parse_arguments(tool, arguments) {
            Ok(parsed) => parsed,
            Err(message) => return failure(&message),
        };
        let env = &*self.env;
        match name {
            "usage_limits_all_harnesses" => return self.all_harnesses(now),
            "token_usage_all_harnesses" => return answer(report::all_harnesses(env, now, period)),
            _ => {}
        }
        let harness = match self.harness(named, None) {
            Ok(harness) => harness,
            Err(message) => return failure(&message),
        };
        let (profile, show_profile) =
            match profiles::select(env, harness, requested_profile.as_deref()) {
                Ok(selected) => selected,
                Err(message) => return failure(&message),
            };
        let label = show_profile.then_some(profile.name.as_str());
        match name {
            "usage_login_status" => {
                return result(self.login_status(harness, &profile, label, now), false);
            }
            "token_usage_session" => {
                return answer_with_profile(report::session(harness, &profile.env, now), label);
            }
            "token_usage_recent" => {
                return answer_with_profile(
                    report::recent(harness, &profile.env, now, period),
                    label,
                );
            }
            "token_usage_by_model" => {
                return answer_with_profile(
                    report::by_model(harness, &profile.env, now, period),
                    label,
                );
            }
            "token_usage_by_project" => {
                return answer_with_profile(
                    report::by_project(harness, &profile.env, now, period),
                    label,
                );
            }
            "token_usage_sources" => {
                return answer_with_profile(report::sources(harness, &profile.env, now), label);
            }
            _ => {}
        }
        let reading = self.reading(harness, &profile, now);
        let Some(snapshot) = &reading.snapshot else {
            let why = reading.failure.unwrap_or(Unavailable::NotSignedIn);
            return unavailable(harness, label, &why);
        };
        let (assessed, scopes) = pace::assess(&snapshot.windows, now);
        // What the reading says. Current, it is the result; stale, it goes
        // under `last_known`, so no old value passes for a current one.
        let mut body = Map::new();
        if snapshot.origin == Origin::Saved {
            body.insert("saved_copy".to_owned(), saved_copy(harness, snapshot, now));
        }
        let windows = |f: &dyn Fn(&Assessed) -> Value| -> Value {
            assessed.iter().map(f).collect::<Vec<_>>().into()
        };
        match name {
            "usage_limits" => {
                put(&mut body, "plan", json!(snapshot.plan));
                body.insert("windows".to_owned(), windows(&limit));
            }
            "usage_pace" => {
                body.insert("baseline".to_owned(), json!("even use over each window"));
                body.insert("windows".to_owned(), windows(&pacing));
            }
            "usage_forecast" => {
                body.insert("windows".to_owned(), windows(&|a| forecast(a, now)));
            }
            "usage_reset_times" => {
                body.insert("windows".to_owned(), windows(&reset));
            }
            "usage_remaining_quota" => {
                body.insert("windows".to_owned(), windows(&remaining));
                body.insert("scopes".to_owned(), tightest(&assessed, &scopes));
            }
            "rate_limit_status" => blocked(&mut body, &scopes, now),
            "usage_extra_credits" => credits(&mut body, snapshot),
            "subscription_plan" => plan(&mut body, harness, snapshot),
            "token_usage_limit_windows" => {
                let mut windows = report::limit_windows(harness, &profile.env, now, snapshot);
                windows.remove("harness");
                body.extend(windows);
            }
            _ => return failure(&format!("Unknown tool: {name}")),
        }
        let mut out = Map::new();
        out.insert("harness".to_owned(), json!(harness.name()));
        if let Some(name) = label {
            out.insert("profile".to_owned(), json!(name));
        }
        if name == "rate_limit_status" && reading.failure.is_some() {
            out.insert("blocked".to_owned(), json!("unknown"));
            out.insert("scopes".to_owned(), unknown(&scopes));
        }
        place(&mut out, body, None, &reading, &profile.env, now, true);
        result(Value::Object(out), false)
    }

    /// The harness named in the arguments, else `TO11Y_HARNESS`, else the
    /// calling harness.
    fn harness(&self, named: Option<Harness>, client: Option<&str>) -> Result<Harness, String> {
        named
            .or_else(|| self.env.harness.as_deref().and_then(Harness::parse))
            .or_else(|| detect(client?))
            .ok_or_else(|| {
                format!(
                    "Couldn't tell which coding agent is calling. Pass harness, one of: {}.",
                    harness_names()
                )
            })
    }

    fn reading(&self, harness: Harness, profile: &Profile, now: i64) -> Reading {
        let cx = self.context_for(&profile.env);
        let key = profile.env.cache_key(harness);
        self.cache.get(
            harness,
            &key,
            now,
            || providers::saved(harness, &profile.env, &*cx.keyring, now),
            || {
                providers::fetch_profile_within(
                    harness,
                    Some(&profile.name),
                    &cx,
                    now,
                    providers::DEADLINE,
                )
            },
        )
    }

    /// Every profile of every harness.
    fn targets(&self) -> Vec<Target> {
        let mut targets = Vec::new();
        for harness in Harness::ALL {
            let list = profiles::list(&self.env, harness);
            let multi = list.len() > 1;
            for profile in list {
                let show = multi || profile.name != "default";
                targets.push((harness, profile, show));
            }
        }
        targets
    }

    /// A reading of each target, all taken at the same time.
    fn readings(&self, targets: Vec<Target>, now: i64) -> Vec<(Target, Reading)> {
        std::thread::scope(|scope| {
            let handles: Vec<_> = targets
                .into_iter()
                .map(|target| {
                    scope.spawn(move || {
                        let reading = self.reading(target.0, &target.1, now);
                        (target, reading)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("a reading doesn't panic"))
                .collect()
        })
    }

    fn all_harnesses(&self, now: i64) -> Value {
        let readings = self.readings(self.targets(), now);
        let harnesses: Vec<Value> = readings
            .iter()
            .map(|((harness, profile, show), reading)| {
                let mut out = Map::new();
                out.insert("harness".to_owned(), json!(harness.name()));
                if *show {
                    out.insert("profile".to_owned(), json!(profile.name));
                }
                let Some(snapshot) = &reading.snapshot else {
                    let why = reading.failure.as_ref();
                    let why = why.unwrap_or(&Unavailable::NotSignedIn);
                    out.insert("unavailable".to_owned(), json!(why.kind()));
                    return Value::Object(out);
                };
                let mut body = Map::new();
                if snapshot.origin == Origin::Saved {
                    let age = time::duration(now - snapshot.fetched_at);
                    body.insert("saved_copy".to_owned(), json!({ "age": age }));
                }
                let (assessed, scopes) = pace::assess(&snapshot.windows, now);
                let rows: Vec<Value> = scopes
                    .iter()
                    .map(|scope| summary(&assessed, scope, now))
                    .collect();
                body.insert("scopes".to_owned(), rows.into());
                if reading.failure.is_some() {
                    out.insert("scopes".to_owned(), unknown(&scopes));
                }
                place(&mut out, body, None, reading, &profile.env, now, false);
                Value::Object(out)
            })
            .collect();
        result(json!({ "harnesses": harnesses }), false)
    }

    /// What to11y can tell about a harness without asking its provider.
    fn login_status(
        &self,
        harness: Harness,
        profile: &Profile,
        label: Option<&str>,
        now: i64,
    ) -> Value {
        let keyring: &dyn Keyring = &*self.context().keyring;
        let mut out = Map::new();
        out.insert("harness".to_owned(), json!(harness.name()));
        if let Some(name) = label {
            out.insert("profile".to_owned(), json!(name));
        }
        match creds::login(harness, &profile.env, keyring) {
            Ok(login) => {
                out.insert("signed_in".to_owned(), json!(true));
                out.insert("source".to_owned(), json!(login.source.name()));
                match login.expires_at {
                    Some(at) if at <= now => {
                        out.insert(
                            "expired".to_owned(),
                            json!(time::duration(now - at) + " ago"),
                        );
                        let renewal = if harness == Harness::Antigravity
                            && !profile.env.no_agy
                            && !profile.env.antigravity_isolated()
                            && profile.env.find_program("agy").is_some()
                        {
                            "to11y runs agy on the next check, which renews it.".to_owned()
                        } else {
                            format!("Using {} renews it.", harness.name())
                        };
                        out.insert("renewal".to_owned(), json!(renewal));
                    }
                    Some(at) => {
                        out.insert("expires_in".to_owned(), json!(time::duration(at - now)));
                    }
                    None => {}
                }
            }
            Err(why) => {
                out.insert("signed_in".to_owned(), json!(false));
                out.insert("reason".to_owned(), json!(why.kind()));
                out.insert("message".to_owned(), json!(why.message(harness)));
            }
        }
        let key = profile.env.cache_key(harness);
        if let Some(reading) = self.cache.peek(harness, &key) {
            let mut last = Map::new();
            last.insert(
                "age".to_owned(),
                json!(time::duration(now - reading.checked_at)),
            );
            match &reading.failure {
                None => {
                    last.insert("result".to_owned(), json!("ok"));
                }
                Some(why) => {
                    last.insert("result".to_owned(), json!(why.kind()));
                    last.insert("message".to_owned(), json!(why.message(harness)));
                }
            }
            if let (Some(snapshot), Some(_)) = (&reading.snapshot, &reading.failure) {
                last.insert(
                    "last_good_reading_age".to_owned(),
                    json!(time::duration(now - snapshot.fetched_at)),
                );
            }
            if let Some(snapshot) = &reading.snapshot
                && snapshot.origin == Origin::Saved
            {
                last.insert(
                    "reading_from".to_owned(),
                    json!(format!("the copy {} saved", harness.name())),
                );
            }
            out.insert("last_check".to_owned(), Value::Object(last));
        }
        Value::Object(out)
    }
}

/// The harness an MCP client name belongs to.
fn detect(client: &str) -> Option<Harness> {
    let name = client.to_ascii_lowercase();
    [
        ("claude", Harness::ClaudeCode),
        ("codex", Harness::Codex),
        ("droid", Harness::Droid),
        ("factory", Harness::Droid),
        ("antigravity", Harness::Antigravity),
        ("agy", Harness::Antigravity),
    ]
    .into_iter()
    .find(|(part, _)| name.contains(part))
    .map(|(_, harness)| harness)
}

fn harness_names() -> String {
    let names: Vec<&str> = Harness::ALL.iter().map(|h| h.name()).collect();
    names.join(", ")
}

fn period_names() -> String {
    let names: Vec<&str> = Period::ALL.iter().map(|p| p.name()).collect();
    names.join(", ")
}

/// The harness, profile, and period in a tool's arguments. Missing ones are
/// `None` and the default period.
fn parse_arguments(
    tool: &Tool,
    arguments: &Value,
) -> Result<(Option<Harness>, Option<String>, Period), String> {
    let mut allowed = Vec::new();
    if tool.args.harness() {
        allowed.push("harness");
        allowed.push("profile");
    }
    if tool.args.period() {
        allowed.push("period");
    }
    let map = known_arguments(tool.name, &allowed, arguments)?;
    let harness =
        match text(&map, "harness") {
            None => None,
            Some(Ok(name)) => Some(Harness::parse(name).ok_or_else(|| {
                format!("Unknown harness {name}. Use one of: {}.", harness_names())
            })?),
            Some(Err(())) => return Err(format!("harness must be one of: {}.", harness_names())),
        };
    let period = parse_period(&map)?.unwrap_or(Period::Day);
    Ok((harness, parse_profile(&map)?, period))
}

/// The arguments as an object, all of them ones the tool takes.
fn known_arguments(
    tool: &str,
    allowed: &[&str],
    arguments: &Value,
) -> Result<Map<String, Value>, String> {
    let map = match arguments {
        Value::Null => return Ok(Map::new()),
        Value::Object(map) => map,
        _ => return Err("Arguments must be an object.".to_owned()),
    };
    if let Some(key) = map.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(if allowed.is_empty() {
            format!("{tool} takes no arguments.")
        } else {
            format!(
                "Unknown argument {key}. {tool} takes: {}.",
                allowed.join(", ")
            )
        });
    }
    Ok(map.clone())
}

/// An argument that has to be a string: `None` when it is missing or null,
/// and an error when it is something else.
fn text<'a>(map: &'a Map<String, Value>, key: &str) -> Option<Result<&'a str, ()>> {
    match map.get(key)? {
        Value::Null => None,
        value => Some(value.as_str().ok_or(())),
    }
}

fn parse_profile(map: &Map<String, Value>) -> Result<Option<String>, String> {
    match text(map, "profile") {
        None => Ok(None),
        Some(Ok("")) => Err("profile must not be empty.".to_owned()),
        Some(Ok(name)) => Ok(Some(name.to_owned())),
        Some(Err(())) => Err("profile must be a string.".to_owned()),
    }
}

fn parse_period(map: &Map<String, Value>) -> Result<Option<Period>, String> {
    match text(map, "period") {
        None => Ok(None),
        Some(Ok(name)) => Period::parse(name)
            .map(Some)
            .ok_or_else(|| format!("Unknown period {name}. Use one of: {}.", period_names())),
        Some(Err(())) => Err(format!("period must be one of: {}.", period_names())),
    }
}

fn answer((value, is_error): report::Answer) -> Value {
    result(value, is_error)
}

fn answer_with_profile((mut value, is_error): report::Answer, label: Option<&str>) -> Value {
    if let (Some(name), Value::Object(map)) = (label, &mut value) {
        map.insert("profile".to_owned(), json!(name));
    }
    result(value, is_error)
}

fn result(value: Value, is_error: bool) -> Value {
    json!({
        "content": [{ "type": "text", "text": value.to_string() }],
        "isError": is_error,
    })
}

fn failure(message: &str) -> Value {
    result(json!({ "error": message }), true)
}

fn unavailable(harness: Harness, label: Option<&str>, why: &Unavailable) -> Value {
    let mut out = Map::new();
    out.insert("harness".to_owned(), json!(harness.name()));
    if let Some(name) = label {
        out.insert("profile".to_owned(), json!(name));
    }
    out.insert("unavailable".to_owned(), json!(why.kind()));
    out.insert("message".to_owned(), json!(why.message(harness)));
    result(Value::Object(out), true)
}

fn put(map: &mut Map<String, Value>, key: &str, value: Value) {
    if !value.is_null() {
        map.insert(key.to_owned(), value);
    }
}

/// A percentage to one decimal place, without a trailing `.0`.
pub(crate) fn percent(value: f64) -> Value {
    let rounded = (value * 10.0).round() / 10.0;
    if rounded.fract() == 0.0 && rounded.abs() < 1e15 {
        json!(rounded as i64)
    } else {
        json!(rounded)
    }
}

/// A rate that is safe to keep up, to two significant digits. It is rounded
/// down, since a higher rate runs out before the reset.
fn safe_rate(value: f64) -> Value {
    if value <= 0.0 {
        return json!(0);
    }
    let places = 1 - value.log10().floor() as i32;
    let scale = 10f64.powi(places.abs());
    let print = |digits: f64| {
        if places > 0 {
            digits / scale
        } else {
            digits * scale
        }
    };
    let digits = if places > 0 {
        value * scale
    } else {
        value / scale
    };
    // The nearest first, so that 0.29 stays 0.29. As a binary fraction it is
    // a hair under 29 hundredths.
    let nearest = print(digits.round());
    let safe = if nearest <= value {
        nearest
    } else {
        print(digits.round() - 1.0)
    };
    if safe.fract() == 0.0 {
        json!(safe as i64)
    } else {
        json!(safe)
    }
}

fn row(a: &Assessed) -> Map<String, Value> {
    let mut row = Map::new();
    row.insert("window".to_owned(), json!(a.window.id));
    row
}

fn verdict(row: &mut Map<String, Value>, a: &Assessed) {
    row.insert("verdict".to_owned(), json!(a.pace.verdict.name()));
}

fn limit(a: &Assessed) -> Value {
    let mut row = row(a);
    row.insert("label".to_owned(), json!(a.window.label));
    row.insert("used_percent".to_owned(), percent(a.window.used_percent));
    if let Some(until) = a.pace.seconds_until_reset {
        row.insert("resets_in".to_owned(), json!(time::duration(until)));
    }
    verdict(&mut row, a);
    Value::Object(row)
}

fn pacing(a: &Assessed) -> Value {
    let mut row = row(a);
    row.insert("used_percent".to_owned(), percent(a.window.used_percent));
    put(
        &mut row,
        "elapsed_percent",
        a.pace.elapsed_percent.map_or(Value::Null, percent),
    );
    put(
        &mut row,
        "pace_delta",
        a.pace.pace_delta.map_or(Value::Null, percent),
    );
    verdict(&mut row, a);
    put(
        &mut row,
        "safe_percent_per_hour",
        a.pace.safe_percent_per_hour.map_or(Value::Null, safe_rate),
    );
    Value::Object(row)
}

fn forecast(a: &Assessed, now: i64) -> Value {
    let mut row = row(a);
    match a.pace.projected_percent_at_reset {
        Some(projected) => {
            row.insert("projected_percent_at_reset".to_owned(), percent(projected));
            row.insert("runs_out".to_owned(), json!(a.pace.exhausts_at.is_some()));
            if let Some(at) = a.pace.exhausts_at {
                row.insert("runs_out_at".to_owned(), json!(time::format(at)));
                row.insert("runs_out_in".to_owned(), json!(time::duration(at - now)));
            }
        }
        None => {
            let why = match a.pace.verdict {
                Verdict::OverPace | Verdict::OnPace | Verdict::UnderPace => "too_early_to_forecast",
                other => other.name(),
            };
            row.insert("no_forecast".to_owned(), json!(why));
        }
    }
    if let Some(until) = a.pace.seconds_until_reset {
        row.insert("resets_in".to_owned(), json!(time::duration(until)));
    }
    Value::Object(row)
}

fn reset(a: &Assessed) -> Value {
    let mut row = row(a);
    match (a.window.resets_at, a.pace.seconds_until_reset) {
        (Some(at), Some(until)) => {
            row.insert("resets_at".to_owned(), json!(time::format(at)));
            row.insert("resets_in".to_owned(), json!(time::duration(until)));
        }
        _ => {
            let why = match a.window.state {
                crate::model::WindowState::NotStarted => "starts when first used",
                crate::model::WindowState::Disabled => "doesn't apply right now",
                crate::model::WindowState::Running => "unknown",
            };
            row.insert("resets".to_owned(), json!(why));
        }
    }
    Value::Object(row)
}

fn remaining(a: &Assessed) -> Value {
    let mut row = row(a);
    row.insert(
        "remaining_percent".to_owned(),
        percent(a.pace.remaining_percent),
    );
    Value::Object(row)
}

fn tightest(assessed: &[Assessed], scopes: &[Scope]) -> Value {
    scopes
        .iter()
        .map(|scope| {
            let mut row = Map::new();
            row.insert("scope".to_owned(), json!(scope.name));
            if let Some(a) = scope.tightest.map(|i| &assessed[i]) {
                row.insert("tightest_window".to_owned(), json!(a.window.id));
                row.insert(
                    "remaining_percent".to_owned(),
                    percent(a.pace.remaining_percent),
                );
            }
            Value::Object(row)
        })
        .collect::<Vec<_>>()
        .into()
}

fn blocked(out: &mut Map<String, Value>, scopes: &[Scope], now: i64) {
    let count = scopes.iter().filter(|s| s.blocked).count();
    let all = scopes.iter().any(|s| s.blocked && s.name == pace::ALL);
    let state = if scopes.is_empty() {
        // The provider sent no windows to tell by.
        "unknown"
    } else if count == 0 {
        "none"
    } else if all || count == scopes.len() {
        "all"
    } else {
        "some"
    };
    out.insert("blocked".to_owned(), json!(state));
    let rows: Vec<Value> = scopes
        .iter()
        .map(|scope| {
            let mut row = Map::new();
            row.insert("scope".to_owned(), json!(scope.name));
            row.insert("blocked".to_owned(), json!(scope.blocked));
            if let Some(until) = scope.blocked_until {
                row.insert("until".to_owned(), json!(time::format(until)));
                row.insert("for".to_owned(), json!(time::duration(until - now)));
            }
            Value::Object(row)
        })
        .collect();
    out.insert("scopes".to_owned(), rows.into());
}

fn credits(out: &mut Map<String, Value>, snapshot: &Snapshot) {
    match &snapshot.credits {
        Some(credits) => {
            out.insert("credits".to_owned(), credits.to_json());
        }
        None => {
            out.insert(
                "credits".to_owned(),
                json!("The provider reports no extra usage or credits."),
            );
        }
    }
}

fn plan(out: &mut Map<String, Value>, harness: Harness, snapshot: &Snapshot) {
    out.insert("provider".to_owned(), json!(harness.provider()));
    put(out, "plan", json!(snapshot.plan));
    put(out, "tier", json!(snapshot.tier));
    if snapshot.plan.is_none() && snapshot.tier.is_none() {
        out.insert(
            "note".to_owned(),
            json!("The provider doesn't report a plan name."),
        );
    }
}

/// Each scope of a stale reading, whose block can't be known.
fn unknown(scopes: &[Scope]) -> Value {
    scopes
        .iter()
        .map(|scope| json!({ "scope": scope.name, "blocked": null }))
        .collect::<Vec<_>>()
        .into()
}

/// Says a reading is the copy the harness saved.
fn saved_copy(harness: Harness, snapshot: &Snapshot, now: i64) -> Value {
    json!({
        "age": time::duration(now - snapshot.fetched_at),
        "message": format!(
            "This is the reading {} saved, not one to11y asked {} for.",
            harness.name(),
            harness.provider(),
        ),
    })
}

/// Adds what a reading says, `body`, to a result: as it is when the reading
/// is current, and under `last_known`, next to `stale`, when it isn't.
/// `shown` is which of the reading's windows each row of `windows` in the
/// body is about. `None` is every one, in order. `explain` adds the message
/// about why.
fn place(
    out: &mut Map<String, Value>,
    mut body: Map<String, Value>,
    shown: Option<&[usize]>,
    reading: &Reading,
    env: &Env,
    now: i64,
    explain: bool,
) {
    let (Some(why), Some(snapshot)) = (&reading.failure, &reading.snapshot) else {
        return out.extend(body);
    };
    let harness = snapshot.harness;
    let age = time::duration(now - snapshot.fetched_at);
    let (_, scopes) = pace::assess(&snapshot.windows, now);
    annotate_stale_body(&mut body, shown, &snapshot.windows, &scopes, now);
    let activity = tokens::local_activity_since(harness, env, snapshot.fetched_at, now);
    out.insert(
        "stale".to_owned(),
        stale_info(
            age.clone(),
            why,
            explain.then_some(harness),
            &snapshot.windows,
            now,
            activity,
        ),
    );
    out.insert("last_known".to_owned(), last_known(age, body));
}

/// What a stale reading said, `age` ago.
fn last_known(age: String, body: Map<String, Value>) -> Value {
    let mut last = Map::new();
    last.insert("age".to_owned(), json!(age));
    last.extend(body);
    Value::Object(last)
}

/// The `stale` object for a reading that couldn't be refreshed. `harness` is
/// present for single-harness tools, which include `message`, and `None` for
/// the all-harnesses summary.
fn stale_info(
    age: String,
    why: &Unavailable,
    harness: Option<Harness>,
    windows: &[Window],
    now: i64,
    local_activity_since: Option<bool>,
) -> Value {
    let mut map = Map::new();
    map.insert("age".to_owned(), json!(age));
    map.insert("reason".to_owned(), json!(why.kind()));
    if let Some(harness) = harness {
        map.insert("message".to_owned(), json!(why.message(harness)));
    }
    if let Some(resets) = resets_passed_summary(windows, now) {
        map.insert("resets_passed".to_owned(), json!(resets));
    }
    if let Some(active) = local_activity_since {
        map.insert("local_activity_since".to_owned(), json!(active));
    }
    Value::Object(map)
}

/// Whether the cached snapshot's windows with reset times have passed them:
/// `"none"`, `"some"`, or `"all"`. `None` when none had a reset time.
fn resets_passed_summary(windows: &[Window], now: i64) -> Option<&'static str> {
    let mut with_reset = 0usize;
    let mut passed = 0usize;
    for w in windows {
        if w.resets_at.is_some() {
            with_reset += 1;
            if w.reset_passed(now) {
                passed += 1;
            }
        }
    }
    if with_reset == 0 {
        None
    } else if passed == 0 {
        Some("none")
    } else if passed == with_reset {
        Some("all")
    } else {
        Some("some")
    }
}

/// Adds stale-only `reset_passed` and `depleted_until` facts to the window and
/// scope rows inside `last_known`. Rows are matched to windows by position,
/// since two windows can have the same id.
fn annotate_stale_body(
    body: &mut Map<String, Value>,
    shown: Option<&[usize]>,
    windows: &[Window],
    scopes: &[Scope],
    now: i64,
) {
    if let Some(Value::Array(rows)) = body.get_mut("windows") {
        let about: Vec<&Window> = match shown {
            Some(shown) => shown.iter().map(|&index| &windows[index]).collect(),
            None => windows.iter().collect(),
        };
        for (row, window) in rows.iter_mut().zip(about) {
            let Some(map) = row.as_object_mut() else {
                continue;
            };
            if window.reset_passed(now) {
                map.insert("reset_passed".to_owned(), json!(true));
            } else if let Some(until) = window.depleted_until(now) {
                map.insert("depleted_until".to_owned(), json!(time::format(until)));
            }
        }
    }
    if let Some(Value::Array(rows)) = body.get_mut("scopes") {
        for (row, scope) in rows.iter_mut().zip(scopes) {
            let Some(map) = row.as_object_mut() else {
                continue;
            };
            if scope.blocked
                && let Some(until) = scope.blocked_until
            {
                map.insert("depleted_until".to_owned(), json!(time::format(until)));
            } else if windows
                .iter()
                .any(|w| (w.scope == scope.name || w.scope == pace::ALL) && w.reset_passed(now))
            {
                map.insert("reset_passed".to_owned(), json!(true));
            }
        }
    }
}

/// One scope in the all-harnesses comparison: blocked until when, or its
/// tightest window.
fn summary(assessed: &[Assessed], scope: &Scope, now: i64) -> Value {
    let mut row = Map::new();
    row.insert("scope".to_owned(), json!(scope.name));
    if scope.blocked {
        row.insert("blocked".to_owned(), json!(true));
        if let Some(until) = scope.blocked_until {
            row.insert("for".to_owned(), json!(time::duration(until - now)));
        }
        return Value::Object(row);
    }
    match scope.tightest.map(|i| &assessed[i]) {
        Some(a) => {
            row.insert("tightest_window".to_owned(), json!(a.window.id));
            row.insert("used_percent".to_owned(), percent(a.window.used_percent));
            if let Some(until) = a.pace.seconds_until_reset {
                row.insert("resets_in".to_owned(), json!(time::duration(until)));
            }
            verdict(&mut row, a);
        }
        None => {
            row.insert("verdict".to_owned(), json!("not_started"));
        }
    }
    Value::Object(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) const NOW: i64 = 1_795_444_270; // 2026-11-23T14:31:10Z

    /// Tools that read the committed fixtures at the fixture time, with no
    /// home, cache directory, or keyring.
    pub(super) fn tools() -> Tools {
        Tools::new(Env {
            now: Some(NOW),
            fixtures: Some(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures").into()),
            ..Env::default()
        })
    }

    /// The JSON inside a result's text block, and whether it is an error.
    fn call(tools: &Tools, name: &str, arguments: Value) -> (Value, bool) {
        let result = tools.call(name, &arguments);
        let text = result["content"][0]["text"].as_str().unwrap();
        (
            serde_json::from_str(text).unwrap(),
            result["isError"] == true,
        )
    }

    #[test]
    fn a_safe_rate_is_never_above_the_exact_one() {
        for (exact, printed) in [
            (0.0715, json!(0.071)),
            (0.000_123, json!(0.000_12)),
            (0.29, json!(0.29)),
            (0.999, json!(0.99)),
            (1.0, json!(1)),
            (6.79, json!(6.7)),
            (14.28, json!(14)),
            (100.0, json!(100)),
            (399.9, json!(390)),
            (0.0, json!(0)),
        ] {
            assert_eq!(safe_rate(exact), printed, "{exact}");
        }
        // Every share left, over every number of minutes up to a month.
        for minutes in (15..=43_200).step_by(7) {
            for remaining in [0.1, 1.0, 7.0, 33.3, 40.0, 99.9, 100.0] {
                let exact = remaining / (f64::from(minutes) / 60.0);
                let printed = safe_rate(exact).as_f64().unwrap();
                assert!(printed <= exact, "{printed} > {exact}");
                assert!(printed > exact * 0.9, "{printed} is far under {exact}");
            }
        }
    }

    #[test]
    fn every_command_is_listed_as_read_only() {
        let list = list();
        let tools = list["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 17);
        for tool in tools {
            assert_eq!(tool["annotations"]["readOnlyHint"], true);
            assert!(tool["description"].as_str().unwrap().len() < 160);
        }
    }

    #[test]
    fn usage_limits_show_use_reset_and_verdict() {
        let (out, error) = call(&tools(), "usage_limits", json!({"harness": "claude-code"}));
        assert!(!error);
        assert_eq!(
            out["windows"][0],
            json!({"window": "weekly", "label": "Weekly, all models", "used_percent": 6,
                   "resets_in": "6d 19h", "verdict": "on_pace"})
        );
    }

    #[test]
    fn rate_limit_status_names_the_blocked_scope() {
        let (out, _) = call(
            &tools(),
            "rate_limit_status",
            json!({"harness": "antigravity"}),
        );
        assert_eq!(out["blocked"], "some");
        let gemini = &out["scopes"][0];
        assert_eq!(gemini["scope"], "gemini");
        assert_eq!(gemini["until"], "2026-11-28T15:34:08Z");
        assert_eq!(gemini["for"], "5d 1h");
        assert_eq!(out["scopes"][1]["blocked"], false);
    }

    #[test]
    fn forecasts_wait_for_enough_of_the_window() {
        let (out, _) = call(&tools(), "usage_forecast", json!({"harness": "codex"}));
        let row = &out["windows"][0];
        assert!(
            row.get("projected_percent_at_reset").is_some() || row["no_forecast"].is_string(),
            "{row}"
        );
    }

    #[test]
    fn reset_times_explain_windows_without_one() {
        let (out, _) = call(&tools(), "usage_reset_times", json!({"harness": "droid"}));
        assert_eq!(
            out["windows"][0],
            json!({"window": "standard:5h", "resets": "starts when first used"})
        );
        assert_eq!(out["windows"][1]["resets_at"], "2026-11-23T16:03:17Z");
    }

    #[test]
    fn all_harnesses_reports_each_one() {
        let (out, error) = call(&tools(), "usage_limits_all_harnesses", Value::Null);
        assert!(!error);
        let names: Vec<&str> = out["harnesses"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["harness"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["claude-code", "codex", "droid", "antigravity"]);
        let droid = &out["harnesses"][2]["scopes"][0];
        assert_eq!(droid["scope"], "standard");
        assert_eq!(droid["blocked"], true);
    }

    #[test]
    fn a_missing_harness_is_an_error_that_lists_the_choices() {
        let (out, error) = call(&tools(), "usage_limits", Value::Null);
        assert!(error);
        assert!(
            out["error"]
                .as_str()
                .unwrap()
                .contains("claude-code, codex, droid, antigravity")
        );
        let (out, error) = call(&tools(), "usage_limits", json!({"harness": "cursor"}));
        assert!(error, "{out}");
        let (_, error) = call(&tools(), "usage_limits", json!({"model": "x"}));
        assert!(error);
    }

    /// The `clientInfo.name` each harness sent on 2026-11-23: Claude Code
    /// 2.1.330, Codex 0.171.0, Droid 1.16.0, and agy 1.5.11.
    #[test]
    fn each_harness_is_known_by_the_name_its_client_sends() {
        assert_eq!(detect("claude-code"), Some(Harness::ClaudeCode));
        assert_eq!(detect("codex-mcp-client"), Some(Harness::Codex));
        assert_eq!(detect("factory-cli"), Some(Harness::Droid));
        assert_eq!(detect("antigravity-client"), Some(Harness::Antigravity));
    }

    #[test]
    fn an_unavailable_harness_says_why() {
        let dir = crate::testing::TempDir::new("tools-unavailable");
        dir.write(
            "droid.json",
            r#"{"to11y_unavailable": {"kind": "keyring_locked"}}"#,
        );
        let tools = Tools::new(Env {
            now: Some(NOW),
            fixtures: Some(dir.path().to_owned()),
            ..Env::default()
        });
        let (out, error) = call(&tools, "usage_limits", json!({"harness": "droid"}));
        assert!(error);
        assert_eq!(out["unavailable"], "keyring_locked");
        let (out, _) = call(&tools, "usage_limits", json!({"harness": "codex"}));
        assert_eq!(out["unavailable"], "not_installed");
    }

    #[test]
    fn a_failed_call_shows_the_reading_the_harness_saved() {
        let dir = crate::testing::TempDir::new("tools-saved");
        dir.write(
            "fixtures/claude-code.json",
            r#"{"to11y_unavailable": {"kind": "failed", "detail": "Anthropic answered with HTTP 429."}}"#,
        );
        dir.write(
            "home/.claude/.credentials.json",
            r#"{"claudeAiOauth":{"accessToken":"secret-token","subscriptionType":"max"}}"#,
        );
        let utilization: Value =
            serde_json::from_str(include_str!("../tests/fixtures/claude-code.json")).unwrap();
        let settings = json!({
            "oauthAccount": {"accountUuid": "secret-account", "emailAddress": "planted@example.invalid"},
            "cachedUsageUtilization": {
                "fetchedAtMs": (NOW - 600) * 1000,
                "accountUuid": "secret-account",
                "utilization": utilization,
            },
        });
        dir.write("home/.claude.json", &settings.to_string());
        let tools = Tools::new(Env {
            now: Some(NOW),
            home: Some(dir.path().join("home")),
            fixtures: Some(dir.path().join("fixtures")),
            ..Env::default()
        });
        let (out, error) = call(&tools, "usage_limits", json!({"harness": "claude-code"}));
        assert!(!error, "{out}");
        assert_eq!(out["stale"]["reason"], "failed");
        assert_eq!(out["last_known"]["age"], "10m");
        assert_eq!(out["last_known"]["saved_copy"]["age"], "10m");
        assert!(
            out["last_known"]["windows"]
                .as_array()
                .is_some_and(|w| !w.is_empty())
        );
        assert!(out.get("windows").is_none() && out.get("saved_copy").is_none());
        let (all, _) = call(&tools, "usage_limits_all_harnesses", Value::Null);
        assert_eq!(
            all["harnesses"][0]["last_known"]["saved_copy"]["age"],
            "10m"
        );
        let (status, _) = call(
            &tools,
            "usage_login_status",
            json!({"harness": "claude-code"}),
        );
        assert_eq!(
            status["last_check"]["reading_from"],
            "the copy claude-code saved"
        );
        for text in [out, all, status].map(|v| v.to_string()) {
            assert!(!text.contains("secret"), "a sign-in leaked: {text}");
            assert!(!text.contains("planted"), "settings leaked: {text}");
        }
    }

    #[test]
    fn percents_have_one_decimal_place_at_most() {
        assert_eq!(percent(6.0), json!(6));
        assert_eq!(percent(0.006664), json!(0));
        assert_eq!(percent(17.96), json!(18));
        assert_eq!(percent(2.94), json!(2.9));
    }

    /// A copy of the fixture home with logs for all four harnesses, and
    /// tools that read it as Claude Code's session `planted-session-claude`
    /// started in `/work/app`.
    pub(super) fn log_tools() -> (crate::testing::TempDir, Tools) {
        let dir = crate::testing::TempDir::new(&format!("tools-logs-{}", next_id()));
        let home = dir.copy(
            std::path::Path::new(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/logs/home"
            )),
            "home",
        );
        let tools = Tools::new(Env {
            home: Some(home),
            now: Some(NOW),
            started: Some(NOW - 4800),
            fixtures: Some(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures").into()),
            claude_session_id: Some("planted-session-claude".to_owned()),
            cwd: Some("/work/app".into()),
            ..Env::default()
        });
        (dir, tools)
    }

    #[test]
    fn after_clear_the_session_is_the_one_claude_code_is_in_now() {
        let (dir, _) = log_tools();
        // to11y (pid 40) was started by Claude Code (pid 20), which has
        // moved on from the session it passed at start.
        dir.write(
            "proc/40/stat",
            "40 (to11y) S 20 40 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 900 0",
        );
        dir.write(
            "proc/20/stat",
            "20 (claude) S 1 20 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 700 0",
        );
        dir.write(
            "home/.claude/sessions/20.json",
            r#"{"pid":20,"sessionId":"other-session","procStart":"700"}"#,
        );
        let tools = Tools::new(Env {
            home: Some(dir.path().join("home")),
            now: Some(NOW),
            claude_session_id: Some("planted-session-claude".to_owned()),
            pid: Some(40),
            proc_dir: Some(dir.path().join("proc")),
            ..Env::default()
        });
        let (out, error) = call(
            &tools,
            "token_usage_session",
            json!({"harness": "claude-code"}),
        );
        assert!(!error, "{out}");
        assert_eq!(out["matched_by"], "the session Claude Code is in now");
        assert_ne!(out["tokens"]["requests"], 4);
        assert!(!out.to_string().contains("other-session"));
    }

    fn next_id() -> usize {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    #[test]
    fn recent_tokens_add_up_each_channel() {
        let (_dir, tools) = log_tools();
        let (out, error) = call(
            &tools,
            "token_usage_recent",
            json!({"harness": "claude-code"}),
        );
        assert!(!error, "{out}");
        assert_eq!(out["period"], "24h");
        assert_eq!(
            out["tokens"],
            json!({"total": 256_974, "input": 70_020, "cache_read": 176_932, "cache_write": 3199,
                   "output": 6823, "reasoning": 100, "requests": 5, "cache_read_percent": 70.7})
        );
        let (out, _) = call(&tools, "token_usage_recent", json!({"harness": "codex"}));
        assert_eq!(
            out["tokens"],
            json!({"total": 47_750, "input": 11_000, "cache_read": 35_000, "cache_write": 1000,
                   "output": 750, "reasoning": 260, "requests": 3, "cache_read_percent": 74.5})
        );
        let (out, _) = call(&tools, "token_usage_recent", json!({"harness": "droid"}));
        assert_eq!(out["tokens"]["total"], 21_600);
        assert_eq!(out["tokens"]["requests"], 2);
        let (out, _) = call(
            &tools,
            "token_usage_recent",
            json!({"harness": "antigravity"}),
        );
        assert_eq!(out["tokens"]["total"], 36_096);
        assert!(out["tokens"].get("cache_write").is_none());
    }

    #[test]
    fn a_longer_period_reaches_older_events() {
        let (_dir, tools) = log_tools();
        let (day, _) = call(
            &tools,
            "token_usage_recent",
            json!({"harness": "claude-code"}),
        );
        let (week, _) = call(
            &tools,
            "token_usage_recent",
            json!({"harness": "claude-code", "period": "7d"}),
        );
        assert_eq!(
            week["tokens"]["requests"],
            day["tokens"]["requests"].as_u64().unwrap() + 1
        );
        let (hours, _) = call(
            &tools,
            "token_usage_recent",
            json!({"harness": "claude-code", "period": "5h"}),
        );
        assert_eq!(hours["tokens"]["requests"], 5);
    }

    #[test]
    fn models_and_projects_are_ranked_by_total() {
        let (_dir, tools) = log_tools();
        let (out, _) = call(
            &tools,
            "token_usage_by_model",
            json!({"harness": "claude-code"}),
        );
        let models: Vec<&str> = out["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["model"].as_str().unwrap())
            .collect();
        assert_eq!(models, ["claude-opus-5-5", "claude-fable-5-2"]);
        assert_eq!(out["models"][1]["total"], 78_205);
        let (out, _) = call(
            &tools,
            "token_usage_by_project",
            json!({"harness": "claude-code"}),
        );
        let projects: Vec<&str> = out["projects"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["project"].as_str().unwrap())
            .collect();
        assert_eq!(projects, ["/work/app", "temporary directories"]);
        let (out, _) = call(
            &tools,
            "token_usage_by_project",
            json!({"harness": "droid"}),
        );
        assert_eq!(out["projects"][0]["project"], "/work/site");
    }

    #[test]
    fn the_session_is_the_callers_own() {
        let (_dir, tools) = log_tools();
        let (out, error) = call(
            &tools,
            "token_usage_session",
            json!({"harness": "claude-code"}),
        );
        assert!(!error, "{out}");
        assert_eq!(
            out["matched_by"],
            "the session id Claude Code passed at start"
        );
        assert_eq!(out["tokens"]["requests"], 4);
        assert_eq!(out["started"], "1h 31m ago");
        let (out, error) = call(&tools, "token_usage_session", json!({"harness": "codex"}));
        assert!(!error, "{out}");
        assert_eq!(out["tokens"]["requests"], 3);
        assert_eq!(out["models"][0]["model"], "gpt-6.1-sol");
        let (out, _) = call(&tools, "token_usage_session", json!({"harness": "droid"}));
        assert_eq!(out["matched_by"], "the latest Droid session");
        assert_eq!(out["tokens"]["total"], 21_600);
        assert_eq!(out["model"], "gpt-6.1-sol");
        let (out, _) = call(
            &tools,
            "token_usage_session",
            json!({"harness": "antigravity"}),
        );
        assert_eq!(out["tokens"]["requests"], 2);
    }

    #[test]
    fn a_codex_session_from_another_directory_is_not_the_caller() {
        let (dir, _) = log_tools();
        let tools = Tools::new(Env {
            home: Some(dir.path().join("home")),
            now: Some(NOW),
            started: Some(NOW - 4800),
            cwd: Some("/elsewhere".into()),
            ..Env::default()
        });
        let (out, error) = call(&tools, "token_usage_session", json!({"harness": "codex"}));
        assert!(error);
        assert_eq!(out["unavailable"], "no_session");
    }

    #[test]
    fn from_the_command_line_the_codex_session_is_the_latest_in_its_directory() {
        let (dir, _) = log_tools();
        // Long after the rollout last changed, so no running Codex
        // session could have started to11y.
        let later = NOW + 40 * 86_400;
        let env = |cli| Env {
            home: Some(dir.path().join("home")),
            now: Some(later),
            started: Some(later),
            cwd: Some("/work/app".into()),
            cli,
            ..Env::default()
        };
        let (out, error) = call(
            &Tools::new(env(false)),
            "token_usage_session",
            json!({"harness": "codex"}),
        );
        assert!(error, "{out}");
        let (out, error) = call(
            &Tools::new(env(true)),
            "token_usage_session",
            json!({"harness": "codex"}),
        );
        assert!(!error, "{out}");
        assert_eq!(
            out["matched_by"],
            "the latest Codex session in this directory"
        );
        assert_eq!(out["tokens"]["requests"], 3);
    }

    #[test]
    fn limit_windows_count_the_models_they_limit() {
        let (_dir, tools) = log_tools();
        let (out, error) = call(
            &tools,
            "token_usage_limit_windows",
            json!({"harness": "claude-code"}),
        );
        assert!(!error, "{out}");
        let windows = out["windows"].as_array().unwrap();
        let weekly = windows.iter().find(|w| w["window"] == "weekly").unwrap();
        assert_eq!(weekly["tokens"]["total"], 256_974);
        let fable = windows
            .iter()
            .find(|w| w["window"] == "weekly:fable")
            .unwrap();
        assert_eq!(fable["tokens"]["total"], 78_205);
        assert!(out["note"].as_str().unwrap().contains("this machine"));
        let (limits, _) = call(&tools, "usage_limits", json!({"harness": "claude-code"}));
        let limit = limits["windows"].as_array().unwrap();
        let limit = limit.iter().find(|w| w["window"] == "weekly").unwrap();
        assert_eq!(weekly["used_percent"], limit["used_percent"]);
    }

    #[test]
    fn all_harnesses_compare_their_totals() {
        let (_dir, tools) = log_tools();
        let (out, _) = call(
            &tools,
            "token_usage_all_harnesses",
            json!({"period": "24h"}),
        );
        let totals: Vec<u64> = out["harnesses"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["tokens"]["total"].as_u64().unwrap())
            .collect();
        assert_eq!(totals, [256_974, 47_750, 21_600, 36_096]);
    }

    #[test]
    fn sources_say_where_the_logs_are() {
        let (_dir, with_logs) = log_tools();
        let (out, error) = call(
            &with_logs,
            "token_usage_sources",
            json!({"harness": "claude-code"}),
        );
        assert!(!error);
        assert_eq!(out["folder"], "~/.claude/projects");
        assert_eq!(out["files"], 3);
        let (out, error) = call(&tools(), "token_usage_sources", json!({"harness": "codex"}));
        assert!(error);
        assert_eq!(out["unavailable"], "no_logs");
    }

    #[test]
    fn bad_arguments_name_what_the_tool_takes() {
        let (out, error) = call(&tools(), "token_usage_recent", json!({"period": "1y"}));
        assert!(error);
        assert!(out["error"].as_str().unwrap().contains("5h, 24h, 7d, 30d"));
        let (out, _) = call(&tools(), "usage_limits", json!({"period": "7d"}));
        assert_eq!(
            out["error"],
            "Unknown argument period. usage_limits takes: harness, profile."
        );
        let (out, _) = call(
            &tools(),
            "usage_limits_all_harnesses",
            json!({"harness": "codex"}),
        );
        assert_eq!(
            out["error"],
            "usage_limits_all_harnesses takes no arguments."
        );
    }

    #[test]
    fn no_fixture_identifier_reaches_any_tool() {
        let (_dir, tools) = log_tools();
        for tool in &TOOLS {
            let harnesses: Vec<Value> = if tool.args.harness() {
                Harness::ALL
                    .iter()
                    .map(|h| json!({"harness": h.name()}))
                    .collect()
            } else {
                vec![Value::Null]
            };
            for arguments in harnesses {
                let text = tools.call(tool.name, &arguments).to_string();
                for secret in [
                    "user-fixture",
                    "00000000-0000-4000-8000",
                    "example.invalid",
                    "planted",
                    "0f3a9c1e2b7d44aa",
                ] {
                    assert!(
                        !text.contains(secret),
                        "{} leaked {secret}: {text}",
                        tool.name
                    );
                }
            }
        }
    }

    #[test]
    fn login_status_does_not_promise_agy_renewal_for_an_isolated_gemini_home() {
        let dir = crate::testing::TempDir::new("tools-agy-isolated");
        dir.script("bin/agy", "exit 0");
        dir.write(
            "home/.gemini/antigravity-cli/antigravity-oauth-token",
            r#"{"token":{"access_token":"ya29-plain","expiry":"2026-11-23T14:00:00Z"}}"#,
        );
        dir.write(
            "t3/antigravity-acp/antigravity-oauth-token",
            r#"{"token":{"access_token":"ya29-t3","expiry":"2026-11-23T14:00:00Z"}}"#,
        );
        let base = Env {
            home: Some(dir.path().join("home")),
            path: Some(dir.path().join("bin").into_os_string()),
            now: Some(NOW),
            ..Env::default()
        };
        let (plain, error) = call(
            &Tools::new(base.clone()),
            "usage_login_status",
            json!({"harness": "antigravity"}),
        );
        assert!(!error, "{plain}");
        assert_eq!(
            plain["renewal"],
            "to11y runs agy on the next check, which renews it."
        );
        let isolated = Env {
            gemini_home: Some(dir.path().join("t3")),
            ..base
        };
        let (iso, error) = call(
            &Tools::new(isolated),
            "usage_login_status",
            json!({"harness": "antigravity"}),
        );
        assert!(!error, "{iso}");
        assert_eq!(iso["renewal"], "Using antigravity renews it.");
    }

    #[test]
    fn claude_saved_reading_works_with_default_dir_override_and_profile_alias() {
        let dir = crate::testing::TempDir::new("tools-claude-saved-alias");
        let utilization: Value =
            serde_json::from_str(include_str!("../tests/fixtures/claude-code.json")).unwrap();
        let settings = |age_secs: i64| {
            json!({
                "oauthAccount": {"accountUuid": "acct-1"},
                "cachedUsageUtilization": {
                    "fetchedAtMs": (NOW - age_secs) * 1000,
                    "accountUuid": "acct-1",
                    "utilization": utilization,
                },
            })
            .to_string()
        };
        dir.write(
            "home/.claude/.credentials.json",
            r#"{"claudeAiOauth":{"accessToken":"secret-tok","subscriptionType":"max"}}"#,
        );
        dir.write("home/.claude/.claude.json", &settings(60));
        dir.write("home/.claude.json", &settings(180));
        let default_claude = dir.path().join("home/.claude");

        // Case 1: CLAUDE_CONFIG_DIR=$HOME/.claude reads ~/.claude/.claude.json.
        let tools_dir = Tools::new(Env {
            home: Some(dir.path().join("home")),
            xdg_cache_home: Some(dir.path().join("cache1")),
            claude_config_dir: Some(default_claude.clone()),
            now: Some(NOW),
            ..Env::default()
        });
        let (out, error) = call(
            &tools_dir,
            "usage_limits",
            json!({"harness": "claude-code"}),
        );
        assert!(!error, "{out}");
        assert_eq!(out["saved_copy"]["age"], "1m");
        assert!(out.get("profile").is_none(), "{out}");

        // Case 2: TO11Y_PROFILES alias of ~/.claude reads ~/.claude.json.
        let tools_alias = Tools::new(Env {
            home: Some(dir.path().join("home")),
            xdg_cache_home: Some(dir.path().join("cache2")),
            profiles: Some(format!("claude-code:personal={}", default_claude.display())),
            now: Some(NOW),
            ..Env::default()
        });
        let (out, error) = call(
            &tools_alias,
            "usage_limits",
            json!({"harness": "claude-code", "profile": "personal"}),
        );
        assert!(!error, "{out}");
        assert_eq!(out["profile"], "personal");
        assert_eq!(out["saved_copy"]["age"], "3m");
    }

    #[test]
    fn stale_readings_report_depletion_resets_and_local_activity() {
        let dir = crate::testing::TempDir::new("tools-stale-facts");
        let fixtures = dir.path().join("fixtures");
        std::fs::create_dir_all(&fixtures).unwrap();
        let agy_fixture = include_str!("../tests/fixtures/antigravity.json");
        dir.write("fixtures/antigravity.json", agy_fixture);
        // Existing profile log folder with an older conversation at NOW - 60.
        let t3_dir = dir.path().join("t3/4ffd129e29358337");
        let old_log = dir.write(
            "t3/4ffd129e29358337/antigravity-acp/brain/c1/.system_generated/logs/transcript_full.jsonl",
            r#"{"step_index":1,"source":"MODEL","created_at":"2026-11-23T14:30:10Z","model":"gemini-4-neon","input_tokens":100,"output_tokens":50}"#,
        );
        crate::tokens::tests::touch(&old_log, NOW - 60);

        let tools_at = |at: i64| {
            Tools::new(Env {
                home: Some(dir.path().join("home")),
                xdg_cache_home: Some(dir.path().join("cache")),
                gemini_home: Some(t3_dir.clone()),
                fixtures: Some(fixtures.clone()),
                now: Some(at),
                ..Env::default()
            })
        };

        // Step 1: Fresh reading at NOW. No stale-only fields appear.
        let (fresh, error) = call(
            &tools_at(NOW),
            "usage_limits",
            json!({"harness": "antigravity"}),
        );
        assert!(!error, "{fresh}");
        assert!(fresh.get("stale").is_none());
        assert!(fresh["windows"][0].get("depleted_until").is_none());
        assert!(fresh["windows"][0].get("reset_passed").is_none());

        // Sign-in expires after NOW.
        dir.write(
            "fixtures/antigravity.json",
            r#"{"to11y_unavailable": {"kind": "sign_in_expired"}}"#,
        );

        // Step 2: +2h (before any reset; claude-and-gpt:5h resets at +2h31m).
        // gemini:weekly is still depleted; no local log activity since NOW.
        let plus_2h = NOW + 2 * 3600;
        let (limits, error) = call(
            &tools_at(plus_2h),
            "usage_limits",
            json!({"harness": "antigravity"}),
        );
        assert!(!error, "{limits}");
        assert_eq!(limits["stale"]["reason"], "sign_in_expired");
        assert_eq!(limits["stale"]["resets_passed"], "none");
        assert_eq!(limits["stale"]["local_activity_since"], false);
        let gemini_w = &limits["last_known"]["windows"][0];
        assert_eq!(gemini_w["window"], "gemini:weekly");
        assert_eq!(gemini_w["used_percent"], 100);
        assert_eq!(gemini_w["depleted_until"], "2026-11-28T15:34:08Z");
        assert!(gemini_w.get("reset_passed").is_none());

        let (status, _) = call(
            &tools_at(plus_2h),
            "rate_limit_status",
            json!({"harness": "antigravity"}),
        );
        assert_eq!(status["blocked"], "unknown");
        assert_eq!(status["scopes"][0]["blocked"], Value::Null);
        assert_eq!(
            status["last_known"]["scopes"][0]["depleted_until"],
            "2026-11-28T15:34:08Z"
        );
        assert!(
            status["last_known"]["scopes"][0]
                .get("reset_passed")
                .is_none()
        );

        let (tok_win, _) = call(
            &tools_at(plus_2h),
            "token_usage_limit_windows",
            json!({"harness": "antigravity"}),
        );
        assert_eq!(
            tok_win["last_known"]["windows"][0]["depleted_until"],
            "2026-11-28T15:34:08Z"
        );

        // Step 3: +3h (claude-and-gpt:5h has reset; gemini:weekly hasn't).
        let plus_3h = NOW + 3 * 3600;
        let (limits_3h, _) = call(
            &tools_at(plus_3h),
            "usage_limits",
            json!({"harness": "antigravity"}),
        );
        assert_eq!(limits_3h["stale"]["resets_passed"], "some");
        assert_eq!(
            limits_3h["last_known"]["windows"][0]["depleted_until"],
            "2026-11-28T15:34:08Z"
        );
        assert_eq!(
            limits_3h["last_known"]["windows"][3]["window"],
            "claude-and-gpt:5h"
        );
        assert_eq!(limits_3h["last_known"]["windows"][3]["reset_passed"], true);
        let (status_3h, _) = call(
            &tools_at(plus_3h),
            "rate_limit_status",
            json!({"harness": "antigravity"}),
        );
        assert_eq!(
            status_3h["last_known"]["scopes"][0]["depleted_until"],
            "2026-11-28T15:34:08Z"
        );
        assert_eq!(status_3h["last_known"]["scopes"][1]["reset_passed"], true);

        // Step 4: +8d (all resets have passed, still idle locally).
        let plus_8d = NOW + 8 * 86_400;
        let (limits_8d, _) = call(
            &tools_at(plus_8d),
            "usage_limits",
            json!({"harness": "antigravity"}),
        );
        assert_eq!(limits_8d["stale"]["resets_passed"], "all");
        assert_eq!(limits_8d["stale"]["local_activity_since"], false);
        let gemini_after = &limits_8d["last_known"]["windows"][0];
        assert_eq!(gemini_after["used_percent"], 0);
        assert_eq!(gemini_after["verdict"], "not_started");
        assert_eq!(gemini_after["reset_passed"], true);
        assert!(gemini_after.get("depleted_until").is_none());

        // Step 5: A new local usage event after NOW flips local_activity_since.
        let new_log = dir.write(
            "t3/4ffd129e29358337/antigravity-acp/brain/c2/.system_generated/logs/transcript_full.jsonl",
            r#"{"step_index":1,"source":"MODEL","created_at":"2026-11-23T14:35:00Z","model":"gemini-4-neon","input_tokens":50,"output_tokens":20}"#,
        );
        crate::tokens::tests::touch(&new_log, NOW + 230);
        let (active, _) = call(
            &tools_at(plus_8d),
            "usage_limits",
            json!({"harness": "antigravity"}),
        );
        assert_eq!(active["stale"]["local_activity_since"], true);
        assert!(!active.to_string().contains("4ffd129e29358337"));
    }
}
