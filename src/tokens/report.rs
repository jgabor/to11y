//! The JSON of the token commands and of the MCP tool `token_usage`. Results
//! never name a file, a session id, or an account: projects are shown as
//! masked working directories.

use std::collections::HashMap;
use std::path::Path;

use serde_json::{Map, Value, json};

use super::{
    Event, Period, Scan, Tokens, antigravity, claude, codex, droid, list, scan, scan_files,
};
use crate::env::{Env, normalize_path};
use crate::model::{Harness, Snapshot, Window, WindowState};
use crate::providers::slug;
use crate::time;

/// How many projects a command lists before folding the rest.
const TOP_PROJECTS: usize = 10;

/// Said of a Droid session.
pub(crate) const DROID_TOTAL: &str = "Droid keeps one total for a session, not one for each model. \
Models other than the selected one may have used some of it.";
/// Said of a Claude Code session.
const RESUMED: &str = "A resumed session includes the history it copied.";
/// Said of Antigravity's projects.
const NO_PROJECTS: &str = "Antigravity's transcripts don't record the working directory.";
/// Said of a limit window whose models aren't in the logs.
const NO_MODEL: &str = "No model in the logs matched this limit's scope.";

/// How much a row of `token_usage` says, so that a result stays small.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Detail {
    /// Whether tokens are split into input, cache, and output, next to the
    /// requests. A row without it has only totals.
    split: bool,
    /// How many models or projects are listed before the rest are folded.
    listed: usize,
}

impl Detail {
    /// For an agent asked about by name.
    pub const ONE: Detail = Detail {
        split: true,
        listed: 5,
    };

    /// For one of several accounts in a result. The more there are, the
    /// less each one lists, and a session also says how it was found.
    pub fn among(accounts: usize, by: Option<By>) -> Detail {
        let most = if by == Some(By::Session) { 2 } else { 3 };
        Detail {
            split: false,
            listed: (12 / accounts.max(1)).clamp(1, most),
        }
    }
}

/// A tool's answer, and whether it is an error.
pub type Answer = (Value, bool);

/// What `token_usage` can break a total down by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum By {
    Model,
    Project,
    Session,
    Window,
}

impl By {
    pub const ALL: [By; 4] = [By::Model, By::Project, By::Session, By::Window];

    pub fn name(self) -> &'static str {
        match self {
            By::Model => "model",
            By::Project => "project",
            By::Session => "session",
            By::Window => "window",
        }
    }

    pub fn parse(name: &str) -> Option<By> {
        By::ALL.into_iter().find(|by| by.name() == name)
    }
}

pub fn recent(harness: Harness, env: &Env, now: i64, period: Period) -> Answer {
    with_scan(harness, env, now, period, |out, scan| {
        out.insert("tokens".to_owned(), totals(harness, &scan.events));
    })
}

pub fn by_model(harness: Harness, env: &Env, now: i64, period: Period) -> Answer {
    with_scan(harness, env, now, period, |out, scan| {
        let rows = rows(models(&scan.events), "model", harness, tokens_json);
        out.insert("models".to_owned(), rows);
    })
}

pub fn by_project(harness: Harness, env: &Env, now: i64, period: Period) -> Answer {
    with_scan(harness, env, now, period, |out, scan| {
        let mut groups = projects(&scan.events, env);
        fold(&mut groups, TOP_PROJECTS);
        let rows = rows(groups, "project", harness, tokens_json);
        out.insert("projects".to_owned(), rows);
        if harness == Harness::Antigravity {
            out.insert("note".to_owned(), json!(NO_PROJECTS));
        }
    })
}

pub fn all_harnesses(env: &Env, now: i64, period: Period) -> Answer {
    let mut rows = Vec::new();
    for harness in Harness::ALL {
        let profiles = crate::profiles::list(env, harness);
        let multi = profiles.len() > 1;
        for profile in profiles {
            let (answer, _) = recent(harness, &profile.env, now, period);
            let mut row = Map::new();
            row.insert("harness".to_owned(), json!(harness.name()));
            if multi || profile.name != "default" {
                row.insert("profile".to_owned(), json!(profile.name));
            }
            for key in ["tokens", "unavailable"] {
                if let Some(value) = answer.get(key) {
                    row.insert(key.to_owned(), value.clone());
                }
            }
            rows.push(Value::Object(row));
        }
    }
    (json!({ "period": period.name(), "harnesses": rows }), false)
}

/// The session that's calling, or the closest match a harness allows.
enum Session {
    Events {
        events: Vec<Event>,
        matched_by: &'static str,
    },
    /// Droid's own total, which counts no requests.
    Total(droid::SessionTotal),
}

const DROID_MATCH: &str = "the latest Droid session";

/// `codex_id` is the calling session's id, when Codex is calling and sent
/// one.
fn find_session(
    harness: Harness,
    env: &Env,
    codex_id: Option<&str>,
) -> Result<Session, &'static str> {
    let (events, matched_by) = match harness {
        Harness::ClaudeCode => {
            let (id, matched_by) = claude::current_session(env)
                .map(|id| (id, "the session Claude Code is in now"))
                .or_else(|| {
                    let id = env.claude_session_id.clone()?;
                    Some((id, "the session id Claude Code passed at start"))
                })
                .ok_or("Claude Code didn't pass a session id to to11y.")?;
            let files = claude::session_files(env, &id);
            (scan_files(harness, &files).events, matched_by)
        }
        Harness::Codex => {
            if let Some(id) = codex_id {
                let files = codex::session_files(env, id).ok_or(
                    "These logs don't have the session Codex named. One run with --ephemeral has no log.",
                )?;
                (
                    scan_files(harness, &files).events,
                    "the session id Codex sent with this call",
                )
            } else {
                match (codex_session(env), env.cli) {
                    (Some(events), false) => (
                        events,
                        "a guess: the latest Codex session that could have started to11y in this directory",
                    ),
                    (Some(events), true) => (events, "the latest Codex session in this directory"),
                    (None, false) => {
                        return Err("No Codex session in this directory started to11y.");
                    }
                    (None, true) => return Err("No Codex session started in this directory."),
                }
            }
        }
        Harness::Droid => {
            return droid::latest_session(env)
                .map(Session::Total)
                .ok_or("No Droid session total was found.");
        }
        Harness::Antigravity => {
            let dir = antigravity::latest_conversation(env)
                .ok_or("No Antigravity conversation was found.")?;
            let files = antigravity::conversation_files(&dir);
            (
                scan_files(harness, &files).events,
                "the latest Antigravity conversation",
            )
        }
    };
    Ok(Session::Events { events, matched_by })
}

/// The tokens of the session that's calling.
pub fn session(harness: Harness, env: &Env, now: i64) -> Answer {
    let found = match find_session(harness, env, None) {
        Ok(found) => found,
        Err(message) => return no_session(harness, message),
    };
    let mut out = header(harness);
    match found {
        Session::Total(total) => {
            out.insert("matched_by".to_owned(), json!(DROID_MATCH));
            out.insert("updated".to_owned(), ago(now, total.updated));
            put(&mut out, "model", json!(total.model));
            let mut tokens = tokens_json(harness, &total.tokens, 0);
            tokens.remove("requests");
            out.insert("tokens".to_owned(), Value::Object(tokens));
        }
        Session::Events { events, matched_by } => {
            out.insert("matched_by".to_owned(), json!(matched_by));
            out.insert("tokens".to_owned(), totals(harness, &events));
            let rows = rows(models(&events), "model", harness, tokens_json);
            out.insert("models".to_owned(), rows);
            if let Some(first) = events.iter().map(|e| e.at).min() {
                out.insert("started".to_owned(), ago(now, first));
            }
            if harness == Harness::ClaudeCode {
                out.insert("note".to_owned(), json!(RESUMED));
            }
        }
    }
    (Value::Object(out), false)
}

/// The Codex session that started to11y, when the call doesn't name it.
/// Codex starts an MCP server in the session's directory, right after the
/// session starts, so this guesses the latest session there that started
/// before to11y did. From the command line, no session started to11y, so it
/// is the latest one there.
fn codex_session(env: &Env) -> Option<Vec<Event>> {
    let cwd = env.cwd.as_ref()?.to_str()?;
    let started = env.started();
    let listing = codex::files(env);
    // The caller's rollout is still being written, so it changed after
    // to11y started.
    let candidates: Vec<_> = listing
        .files
        .iter()
        .filter(|f| env.cli || f.mtime >= started - 300)
        .collect();
    let meta = candidates
        .iter()
        .filter_map(|file| {
            let mut reader = std::io::BufReader::new(std::fs::File::open(&file.path).ok()?);
            codex::meta(&mut reader)
        })
        .filter(|m| {
            m.parent.is_none() && m.cwd.as_deref() == Some(cwd) && m.started <= started + 60
        })
        .max_by_key(|m| m.started)?;
    let files: Vec<_> = listing
        .files
        .into_iter()
        .filter(|f| f.mtime >= meta.started)
        .collect();
    let mut events = scan_files(Harness::Codex, &files).events;
    events.retain(|e| e.source.session == meta.id);
    Some(events)
}

/// A limit window, and the tokens spent in it.
struct Spent {
    window: Window,
    /// When a running window began: `resets_at` minus its length.
    began: Option<i64>,
    tokens: Count,
}

/// The tokens of the models a window limits.
enum Count {
    /// Tokens and requests.
    Used(Tokens, usize),
    /// The window has a scope, and no model in the logs matches it.
    NoModel,
    /// There are no logs to count.
    NoLogs,
}

impl Count {
    /// Adds the count to a window's row, with `fields` as in `rows`.
    fn put(self, row: &mut Map<String, Value>, harness: Harness, fields: Fields) {
        match self {
            Count::Used(tokens, requests) => {
                let tokens = fields(harness, &tokens, requests);
                row.insert("tokens".to_owned(), tokens.into());
            }
            Count::NoModel => {
                row.insert("note".to_owned(), json!(NO_MODEL));
            }
            // Said once for all the windows, by `no_logs`.
            Count::NoLogs => {}
        }
    }
}

/// Tokens spent in each limit window since it began, by the models the
/// window limits.
fn spent(harness: Harness, env: &Env, now: i64, snapshot: &Snapshot) -> Vec<Spent> {
    let windows: Vec<Window> = snapshot.windows.iter().map(|w| w.at(now)).collect();
    let start = |w: &Window| -> Option<i64> {
        (w.state == WindowState::Running)
            .then(|| Some(w.resets_at? - i64::from(w.window_minutes?) * 60))
            .flatten()
    };
    let since = windows.iter().filter_map(start).min().unwrap_or(now);
    let found = has_logs(harness, env).then(|| scan(harness, env, since, now));
    let scopes: Vec<&str> = snapshot
        .windows
        .iter()
        .map(|w| w.scope.as_str())
        .filter(|s| *s != "all")
        .collect();
    windows
        .into_iter()
        .map(|window| {
            let began = start(&window);
            let all = window.scope == "all";
            let tokens = found.as_ref().map_or(Count::NoLogs, |found| {
                let (tokens, requests) = sum(found.events.iter().filter(|e| {
                    began.is_some_and(|began| e.at >= began)
                        && (all
                            || best_scope(&e.source.model, &scopes) == Some(window.scope.as_str()))
                }));
                if all || requests > 0 {
                    Count::Used(tokens, requests)
                } else {
                    Count::NoModel
                }
            });
            Spent {
                tokens,
                window,
                began,
            }
        })
        .collect()
}

/// Tokens spent in each limit window.
pub fn limit_windows(
    harness: Harness,
    env: &Env,
    now: i64,
    snapshot: &Snapshot,
) -> Map<String, Value> {
    let mut out = header(harness);
    let rows: Vec<Value> = spent(harness, env, now, snapshot)
        .into_iter()
        .map(|spent| {
            let mut row = Map::new();
            row.insert("window".to_owned(), json!(spent.window.id));
            row.insert("label".to_owned(), json!(spent.window.label));
            row.insert(
                "used_percent".to_owned(),
                crate::tools::percent(spent.window.used_percent),
            );
            let Some(began) = spent.began else {
                row.insert("state".to_owned(), json!(spent.window.state.name()));
                return Value::Object(row);
            };
            row.insert("started".to_owned(), ago(now, began));
            spent.tokens.put(&mut row, harness, tokens_json);
            Value::Object(row)
        })
        .collect();
    out.insert("windows".to_owned(), rows.into());
    if !has_logs(harness, env) {
        no_logs(&mut out, harness, env);
    }
    out.insert(
        "note".to_owned(),
        json!("Tokens are from this machine's logs only. The provider's percent also counts other devices and the web."),
    );
    out
}

/// One harness's row in `token_usage`, for every `by` but `window`, which
/// needs a reading of the limits. `codex_id` is for `find_session`.
pub fn usage(
    harness: Harness,
    env: &Env,
    now: i64,
    period: Period,
    by: Option<By>,
    codex_id: Option<&str>,
    detail: Detail,
) -> Answer {
    if by == Some(By::Session) {
        return session_usage(harness, env, now, codex_id, detail);
    }
    let Some(found) = scan_period(harness, env, now, period) else {
        return unavailable(harness, env);
    };
    let mut out = header(harness);
    let (tokens, requests) = sum(&found.events);
    if by == Some(By::Project) {
        out.insert("total".to_owned(), json!(tokens.total()));
        let rows = parts(projects(&found.events, env), "project", harness, detail);
        out.insert("projects".to_owned(), rows);
        if harness == Harness::Antigravity {
            out.insert("note".to_owned(), json!(NO_PROJECTS));
        }
    } else if by == Some(By::Model) {
        out.insert("total".to_owned(), json!(tokens.total()));
        let rows = parts(models(&found.events), "model", harness, detail);
        out.insert("models".to_owned(), rows);
    } else {
        out.insert(
            "tokens".to_owned(),
            channels(harness, &tokens, requests).into(),
        );
    }
    unread(&mut out, &found);
    (Value::Object(out), false)
}

fn session_usage(
    harness: Harness,
    env: &Env,
    now: i64,
    codex_id: Option<&str>,
    detail: Detail,
) -> Answer {
    let found = match find_session(harness, env, codex_id) {
        Ok(found) => found,
        Err(message) => return no_session(harness, message),
    };
    let mut out = header(harness);
    match found {
        Session::Total(total) => {
            out.insert("matched_by".to_owned(), json!(DROID_MATCH));
            out.insert("updated".to_owned(), ago(now, total.updated));
            let mut tokens = channels(harness, &total.tokens, 0);
            tokens.remove("requests");
            put(&mut out, "total", tokens.remove("total").into());
            if detail.split {
                out.insert("tokens".to_owned(), tokens.into());
            }
            put(&mut out, "selected_model", json!(total.model));
            out.insert("note".to_owned(), json!(DROID_TOTAL));
        }
        Session::Events { events, matched_by } => {
            out.insert("matched_by".to_owned(), json!(matched_by));
            if let Some(first) = events.iter().map(|e| e.at).min() {
                out.insert("started".to_owned(), ago(now, first));
            }
            out.insert("total".to_owned(), json!(sum(&events).0.total()));
            let rows = parts(models(&events), "model", harness, detail);
            out.insert("models".to_owned(), rows);
            if harness == Harness::ClaudeCode {
                out.insert("note".to_owned(), json!(RESUMED));
            }
        }
    }
    (Value::Object(out), false)
}

/// The windows of `token_usage` by limit window, and why they have no tokens
/// when there are no logs.
pub fn window_usage(
    harness: Harness,
    env: &Env,
    now: i64,
    snapshot: &Snapshot,
) -> Map<String, Value> {
    let windows: Vec<Value> = spent(harness, env, now, snapshot)
        .into_iter()
        .map(|spent| {
            let Some(began) = spent.began else {
                let state = spent.window.state.name();
                return json!({ "window": spent.window.id, "state": state });
            };
            let mut row = running(&spent.window, now, began);
            spent.tokens.put(&mut row, harness, channels);
            Value::Object(row)
        })
        .collect();
    windows_of(windows, harness, env)
}

/// `window_usage` for one of several accounts: only the windows that are
/// running, with totals. One that no model in the logs matched is listed as
/// unknown. Left out, it read as not running, and as 0 tokens.
pub fn brief_window_usage(
    harness: Harness,
    env: &Env,
    now: i64,
    snapshot: &Snapshot,
) -> Map<String, Value> {
    let windows = spent(harness, env, now, snapshot)
        .into_iter()
        .filter_map(|spent| {
            let mut row = running(&spent.window, now, spent.began?);
            match spent.tokens {
                Count::Used(tokens, _) => {
                    row.insert("tokens".to_owned(), json!(tokens.total()));
                }
                Count::NoModel => {
                    return Some(json!({ "window": spent.window.id, "tokens": "unknown" }));
                }
                Count::NoLogs => {}
            }
            Some(Value::Object(row))
        })
        .collect();
    windows_of(windows, harness, env)
}

/// The start of a running window's row.
fn running(window: &Window, now: i64, began: i64) -> Map<String, Value> {
    let mut row = Map::new();
    row.insert("window".to_owned(), json!(window.id));
    row.insert(
        "used_percent".to_owned(),
        crate::tools::percent(window.used_percent),
    );
    row.insert("started".to_owned(), ago(now, began));
    row
}

fn windows_of(windows: Vec<Value>, harness: Harness, env: &Env) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("windows".to_owned(), windows.into());
    if !has_logs(harness, env) {
        no_logs(&mut out, harness, env);
    }
    out
}

/// The most specific scope among `scopes` whose words appear in `model`.
fn best_scope<'a>(model: &str, scopes: &[&'a str]) -> Option<&'a str> {
    let model = slug(model);
    scopes
        .iter()
        .filter_map(|scope| {
            let longest = scope
                .split("-and-")
                .filter(|word| !word.is_empty() && model.contains(word))
                .map(str::len)
                .max()?;
            Some((longest, *scope))
        })
        .max_by_key(|(longest, _)| *longest)
        .map(|(_, scope)| scope)
}

/// Where each harness keeps its logs, and what's there, from file times
/// only.
pub fn sources(harness: Harness, env: &Env, now: i64) -> Answer {
    let listing = list(harness, env);
    let mut out = header(harness);
    let folders: Vec<String> = listing
        .roots
        .iter()
        .map(|root| display_source_path(harness, root, env))
        .collect();
    match folders.as_slice() {
        [] => return unavailable(harness, env),
        [folder] => out.insert("folder".to_owned(), json!(folder)),
        _ => out.insert("folders".to_owned(), json!(folders)),
    };
    out.insert("files".to_owned(), json!(listing.files.len()));
    if let Some(newest) = listing.files.iter().map(|f| f.mtime).max() {
        out.insert("newest_file".to_owned(), ago(now, newest));
    }
    if let Some(oldest) = listing.files.iter().map(|f| f.mtime).min() {
        out.insert("oldest_file".to_owned(), ago(now, oldest));
    }
    if listing.unsupported > 0 {
        out.insert("unsupported_files".to_owned(), json!(listing.unsupported));
    }
    if let Some(note) = coverage(harness) {
        out.insert("note".to_owned(), json!(note));
    }
    (Value::Object(out), false)
}

fn coverage(harness: Harness) -> Option<&'static str> {
    match harness {
        Harness::ClaudeCode | Harness::Codex => None,
        Harness::Droid => Some("Droid's debug log is kept for about 45 days."),
        Harness::Antigravity => {
            Some("Antigravity conversations that agy kept only in its .db files aren't counted.")
        }
    }
}

/// The events of a period, or `None` when there are no logs to scan.
fn scan_period(harness: Harness, env: &Env, now: i64, period: Period) -> Option<Scan> {
    has_logs(harness, env).then(|| scan(harness, env, now - period.seconds(), now))
}

/// Whether the harness has a folder of logs, even an empty one.
fn has_logs(harness: Harness, env: &Env) -> bool {
    roots(harness, env).iter().any(|root| root.is_dir())
}

/// Runs a period scan and fills in the common fields, or says why there's
/// nothing to scan.
fn with_scan(
    harness: Harness,
    env: &Env,
    now: i64,
    period: Period,
    fill: impl FnOnce(&mut Map<String, Value>, &Scan),
) -> Answer {
    let Some(found) = scan_period(harness, env, now, period) else {
        return unavailable(harness, env);
    };
    let mut out = header(harness);
    out.insert("period".to_owned(), json!(period.name()));
    fill(&mut out, &found);
    out.insert(
        "scanned".to_owned(),
        json!(format!(
            "{} files, {:.0} MiB",
            found.files,
            found.bytes as f64 / (1 << 20) as f64
        )),
    );
    unread(&mut out, &found);
    (Value::Object(out), false)
}

/// Says how much of the logs couldn't be read, if any.
fn unread(out: &mut Map<String, Value>, found: &Scan) {
    if found.skipped_lines > 0 || found.unreadable > 0 {
        out.insert(
            "unread".to_owned(),
            json!({ "lines": found.skipped_lines, "files": found.unreadable }),
        );
    }
}

/// The folders a harness's logs may live in, whether or not they exist.
/// The first is the usual one.
fn roots(harness: Harness, env: &Env) -> Vec<std::path::PathBuf> {
    let one = |dir: Option<std::path::PathBuf>| dir.into_iter().collect();
    match harness {
        Harness::ClaudeCode => one(env.claude_dir().map(|d| d.join("projects"))),
        Harness::Codex => one(env.codex_dir().map(|d| d.join("sessions"))),
        Harness::Droid => one(env.factory_dir().map(|d| d.join("logs"))),
        Harness::Antigravity => env
            .antigravity_cli_dirs()
            .into_iter()
            .map(|d| d.join("brain"))
            .collect(),
    }
}

fn header(harness: Harness) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("harness".to_owned(), json!(harness.name()));
    out
}

fn unavailable(harness: Harness, env: &Env) -> Answer {
    let mut out = header(harness);
    no_logs(&mut out, harness, env);
    (Value::Object(out), true)
}

/// Says that there are no logs, and where they would be.
fn no_logs(out: &mut Map<String, Value>, harness: Harness, env: &Env) {
    let candidates = roots(harness, env);
    let folder = candidates
        .iter()
        .find(|root| root.parent().is_some_and(Path::is_dir))
        .or_else(|| candidates.first())
        .map(|root| display_source_path(harness, root, env));
    out.insert("unavailable".to_owned(), json!("no_logs"));
    out.insert(
        "message".to_owned(),
        json!(match folder {
            Some(folder) => format!("No {} logs in {folder}.", label(harness)),
            None => format!("No {} logs: the home directory isn't set.", label(harness)),
        }),
    );
}

fn no_session(harness: Harness, message: &str) -> Answer {
    let mut out = header(harness);
    out.insert("unavailable".to_owned(), json!("no_session"));
    out.insert("message".to_owned(), json!(message));
    (Value::Object(out), true)
}

fn label(harness: Harness) -> &'static str {
    match harness {
        Harness::ClaudeCode => "Claude Code",
        Harness::Codex => "Codex",
        Harness::Droid => "Droid",
        Harness::Antigravity => "Antigravity",
    }
}

fn ago(now: i64, at: i64) -> Value {
    json!(format!("{} ago", time::duration(now - at)))
}

/// The tokens of `events`, and how many there are.
fn sum<'a>(events: impl IntoIterator<Item = &'a Event>) -> (Tokens, usize) {
    let mut sum = Tokens::default();
    let mut requests = 0;
    for event in events {
        sum.add(&event.tokens);
        requests += 1;
    }
    (sum, requests)
}

fn totals(harness: Harness, events: &[Event]) -> Value {
    let (tokens, requests) = sum(events);
    tokens_json(harness, &tokens, requests).into()
}

/// Each channel's tokens, with the channels a harness doesn't record left
/// out.
fn channels(harness: Harness, t: &Tokens, requests: usize) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("total".to_owned(), json!(t.total()));
    out.insert("input".to_owned(), json!(t.input));
    out.insert("cache_read".to_owned(), json!(t.cache_read));
    if harness != Harness::Antigravity {
        out.insert("cache_write".to_owned(), json!(t.cache_write));
    }
    out.insert("output".to_owned(), json!(t.output));
    if let Some(reasoning) = t.reasoning {
        out.insert("reasoning".to_owned(), json!(reasoning));
    }
    out.insert("requests".to_owned(), json!(requests));
    out
}

/// `channels`, with the share of input read from the cache.
fn tokens_json(harness: Harness, t: &Tokens, requests: usize) -> Map<String, Value> {
    let mut out = channels(harness, t, requests);
    let input = t.input + t.cache_read + t.cache_write;
    if input > 0 {
        let share = t.cache_read as f64 * 100.0 / input as f64;
        out.insert(
            "cache_read_percent".to_owned(),
            json!((share * 10.0).round() / 10.0),
        );
    }
    out
}

/// `channels` or `tokens_json`.
type Fields = fn(Harness, &Tokens, usize) -> Map<String, Value>;

/// A model or project, its tokens, and its requests.
type Group = (String, Tokens, usize);

/// Totals per group, largest first.
fn grouped(events: &[Event], group: impl Fn(&Event) -> String) -> Vec<Group> {
    let mut groups: HashMap<String, (Tokens, usize)> = HashMap::new();
    for event in events {
        let entry = groups.entry(group(event)).or_default();
        entry.0.add(&event.tokens);
        entry.1 += 1;
    }
    let mut groups: Vec<Group> = groups
        .into_iter()
        .map(|(name, (tokens, requests))| (name, tokens, requests))
        .collect();
    groups.sort_by(|a, b| b.1.total().cmp(&a.1.total()).then_with(|| a.0.cmp(&b.0)));
    groups
}

fn models(events: &[Event]) -> Vec<Group> {
    grouped(events, |e| e.source.model.clone())
}

fn projects(events: &[Event], env: &Env) -> Vec<Group> {
    grouped(events, |e| {
        e.source
            .project
            .as_deref()
            .map_or("unknown".to_owned(), |p| project_name(p, env))
    })
}

/// Makes one group of all but the first `listed`.
fn fold(groups: &mut Vec<Group>, listed: usize) {
    if groups.len() <= listed {
        return;
    }
    let rest = groups.split_off(listed);
    let mut other = Tokens::default();
    let mut requests = 0;
    for (_, tokens, count) in &rest {
        other.add(tokens);
        requests += count;
    }
    groups.push((format!("{} others", rest.len()), other, requests));
}

/// The rows of `token_usage` for each model or project. One more than
/// `listed` is listed too, since folding it would save nothing.
fn parts(mut groups: Vec<Group>, key: &str, harness: Harness, detail: Detail) -> Value {
    if groups.len() > detail.listed + 1 {
        fold(&mut groups, detail.listed);
    }
    if detail.split {
        return rows(groups, key, harness, channels);
    }
    groups
        .into_iter()
        .map(|(name, tokens, _)| json!({ key: name, "total": tokens.total() }))
        .collect::<Vec<_>>()
        .into()
}

/// One row per group: its name under `key`, and its tokens as `fields`
/// gives them.
fn rows(groups: Vec<Group>, key: &str, harness: Harness, fields: Fields) -> Value {
    groups
        .into_iter()
        .map(|(name, tokens, requests)| {
            let mut row = fields(harness, &tokens, requests);
            row.insert(key.to_owned(), json!(name));
            Value::Object(row)
        })
        .collect::<Vec<_>>()
        .into()
}

fn put(map: &mut Map<String, Value>, key: &str, value: Value) {
    if !value.is_null() {
        map.insert(key.to_owned(), value);
    }
}

/// A working directory as a project name: `~` for home, temporary folders
/// grouped, and segments that look like ids masked.
pub fn project_name(cwd: &str, env: &Env) -> String {
    let path = Path::new(cwd);
    let temporary = [Path::new("/tmp"), Path::new("/var/tmp")]
        .into_iter()
        .chain(env.tmpdir.as_deref())
        .any(|dir| path.starts_with(dir));
    if temporary {
        return "temporary directories".to_owned();
    }
    display_path(path, env)
}

fn display_source_path(harness: Harness, path: &Path, env: &Env) -> String {
    let prefix = if env.is_default_profile(harness) {
        env.default_dir(harness)
            .map_or_else(|| "…".to_owned(), |dir| display_path(&dir, env))
    } else {
        "…".to_owned()
    };
    let Some(root) = env.profile_dir(harness) else {
        return prefix;
    };
    let rel = path
        .strip_prefix(&root)
        .map(Path::to_path_buf)
        .or_else(|_| {
            normalize_path(path)
                .strip_prefix(normalize_path(&root))
                .map(Path::to_path_buf)
        });
    let Ok(rel) = rel else {
        return prefix;
    };
    let mut parts = Vec::new();
    for part in rel.components() {
        let part = part.as_os_str().to_string_lossy();
        if part.is_empty() || part == "/" || part == "." {
            continue;
        }
        parts.push(if looks_like_id(&part) {
            "…".to_owned()
        } else {
            part.into_owned()
        });
    }
    if parts.is_empty() {
        prefix
    } else {
        format!("{prefix}/{}", parts.join("/"))
    }
}

fn display_path(path: &Path, env: &Env) -> String {
    let (prefix, rest) = match env
        .home
        .as_deref()
        .and_then(|home| path.strip_prefix(home).ok())
    {
        Some(rest) => ("~", rest),
        None => ("", path),
    };
    let mut out = prefix.to_owned();
    for part in rest.components() {
        let part = part.as_os_str().to_string_lossy();
        if part == "/" {
            continue;
        }
        out.push('/');
        out.push_str(if looks_like_id(&part) { "…" } else { &part });
    }
    if out.is_empty() { "/".to_owned() } else { out }
}

/// A run of 12 or more letters and digits with at least 4 digits, as in a
/// UUID's last group, a hash, or a ULID, or an email-like segment.
fn looks_like_id(part: &str) -> bool {
    part.contains('@')
        || part
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|run| run.len() >= 12 && run.chars().filter(char::is_ascii_digit).count() >= 4)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> Env {
        Env {
            home: Some("/home/u".into()),
            tmpdir: Some("/run/user/1000/tmp".into()),
            ..Env::default()
        }
    }

    #[test]
    fn projects_show_home_as_a_tilde() {
        assert_eq!(project_name("/home/u/git/to11y", &env()), "~/git/to11y");
        assert_eq!(project_name("/srv/app", &env()), "/srv/app");
        assert_eq!(project_name("/", &env()), "/");
    }

    #[test]
    fn temporary_folders_are_one_project() {
        for cwd in ["/tmp/x", "/var/tmp/y/z", "/run/user/1000/tmp/abc"] {
            assert_eq!(project_name(cwd, &env()), "temporary directories");
        }
    }

    #[test]
    fn segments_that_look_like_ids_are_masked() {
        assert_eq!(
            project_name(
                "/home/u/.local/share/lira/01KKH5FD97BHG41K9M5WXC8ZC9/worktrees/fix-login",
                &env()
            ),
            "~/.local/share/lira/…/worktrees/fix-login"
        );
        assert_eq!(
            project_name("/home/u/w/f5736d05-2ede-4fb7-a186-32d7ee6140ca", &env()),
            "~/w/…"
        );
        assert_eq!(
            project_name("/home/u/git/x86_64-unknown-linux", &env()),
            "~/git/x86_64-unknown-linux"
        );
    }

    #[test]
    fn a_model_goes_to_its_most_specific_scope() {
        let scopes = ["gemini", "gemini-4-argon", "claude-and-gpt", "fable"];
        assert_eq!(
            best_scope("gemini-4-argon-medium", &scopes),
            Some("gemini-4-argon")
        );
        assert_eq!(best_scope("gemini-3.8-flash-high", &scopes), Some("gemini"));
        assert_eq!(
            best_scope("claude-opus-5-5-low", &scopes),
            Some("claude-and-gpt")
        );
        assert_eq!(best_scope("gpt-6.1-sol", &scopes), Some("claude-and-gpt"));
        assert_eq!(best_scope("claude-fable-5-2", &["fable"]), Some("fable"));
        assert_eq!(best_scope("claude-opus-5-5", &["standard", "core"]), None);
    }

    #[test]
    fn antigravity_totals_leave_out_cache_writes_it_doesnt_record() {
        let t = Tokens {
            input: 10,
            cache_read: 30,
            ..Tokens::default()
        };
        let out = tokens_json(Harness::Antigravity, &t, 1);
        assert!(!out.contains_key("cache_write"));
        assert!(!out.contains_key("reasoning"));
        assert_eq!(out["cache_read_percent"], json!(75.0));
        assert!(tokens_json(Harness::Codex, &t, 1).contains_key("cache_write"));
    }

    #[test]
    fn non_default_profile_sources_and_no_logs_mask_profile_roots() {
        let dir = crate::testing::TempDir::new("report-sources-mask");
        let step = r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-23T14:31:10Z","model":"gemini-4-argon","content":"hi","input_tokens":10,"cache_read_tokens":0,"output_tokens":5}"#;
        let home = dir.path().join("home");

        // Default profile keeps the ~/... display format.
        dir.write("home/.claude/projects/p/s.jsonl", "{}");
        let default_env = Env {
            home: Some(home.clone()),
            ..Env::default()
        };
        let (default_src, err) = sources(Harness::ClaudeCode, &default_env, 1_795_444_270);
        assert!(!err, "{default_src}");
        assert_eq!(default_src["folder"], "~/.claude/projects");

        // External explicit profile outside $HOME masks its root in sources()
        // and no_logs.
        let ext_missing = dir.path().join("srv/acme-corp/secret-codex-empty");
        let ext_present = dir.path().join("srv/acme-corp/secret-codex-present");
        dir.write(
            "srv/acme-corp/secret-codex-present/sessions/2026/11/23/rollout.jsonl",
            "",
        );
        let codex_empty = Env {
            home: Some(home.clone()),
            codex_home: Some(ext_missing),
            ..Env::default()
        };
        let (no_logs, err) = sources(Harness::Codex, &codex_empty, 1_795_444_270);
        assert!(err);
        assert_eq!(no_logs["unavailable"], "no_logs");
        assert_eq!(no_logs["message"], "No Codex logs in …/sessions.");
        let codex_present = Env {
            home: Some(home.clone()),
            codex_home: Some(ext_present),
            ..Env::default()
        };
        let (codex_src, err) = sources(Harness::Codex, &codex_present, 1_795_444_270);
        assert!(!err, "{codex_src}");
        assert_eq!(codex_src["folder"], "…/sessions");

        // T3 folders with non-email or short/letter-heavy hex names mask the
        // profile root in both sources() and no_logs.
        for folder in ["alice-work", "4ffd129e", "abcdefabcdefabcd"] {
            let log = dir.write(
                &format!(
                    "home/.t3/userdata/providers/antigravity/{folder}/antigravity-acp/brain/c1/.system_generated/logs/transcript_full.jsonl"
                ),
                step,
            );
            let t3_env = Env {
                home: Some(home.clone()),
                gemini_home: Some(
                    home.join(format!(".t3/userdata/providers/antigravity/{folder}")),
                ),
                ..Env::default()
            };
            let (src, err) = sources(Harness::Antigravity, &t3_env, 1_795_444_270);
            assert!(!err, "{src}");
            assert_eq!(src["folder"], "…/antigravity-acp/brain");
            assert!(!src.to_string().contains(folder), "{src}");

            // Remove brain/ and confirm empty ACP-only folder picks
            // antigravity-acp/brain without leaking the folder name.
            std::fs::remove_dir_all(log.ancestors().nth(4).unwrap()).unwrap();
            let (empty_acp, err) =
                recent(Harness::Antigravity, &t3_env, 1_795_444_270, Period::Day);
            assert!(err);
            assert_eq!(empty_acp["unavailable"], "no_logs");
            assert_eq!(
                empty_acp["message"],
                "No Antigravity logs in …/antigravity-acp/brain."
            );
            assert!(!empty_acp.to_string().contains(folder), "{empty_acp}");
        }
    }

    #[test]
    fn default_claude_override_with_symlink_or_dots_never_leaks_source_paths() {
        use std::os::unix::fs::symlink;

        let dir = crate::testing::TempDir::new("report-claude-symlink");
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let target = dir.path().join("mnt/acme-corp/claude");
        std::fs::create_dir_all(&target).unwrap();
        symlink(&target, home.join(".claude")).unwrap();

        // Missing projects/ under symlinked target still shows
        // ~/.claude/projects.
        let symlink_empty = Env {
            home: Some(home.clone()),
            claude_config_dir: Some(target.clone()),
            ..Env::default()
        };
        let (no_logs, err) = sources(Harness::ClaudeCode, &symlink_empty, 1_795_444_270);
        assert!(err);
        assert_eq!(
            no_logs["message"],
            "No Claude Code logs in ~/.claude/projects."
        );
        assert!(!no_logs.to_string().contains("acme-corp"), "{no_logs}");

        // Present projects/ under symlinked target and .. path both print
        // ~/.claude/projects.
        dir.write("mnt/acme-corp/claude/projects/p/s.jsonl", "{}");
        let (src, err) = sources(Harness::ClaudeCode, &symlink_empty, 1_795_444_270);
        assert!(!err, "{src}");
        assert_eq!(src["folder"], "~/.claude/projects");
        assert!(!src.to_string().contains("acme-corp"), "{src}");

        std::fs::create_dir_all(home.join("secret-dir")).unwrap();
        let dotted = Env {
            home: Some(home.clone()),
            claude_config_dir: Some(home.join("secret-dir/../.claude")),
            ..Env::default()
        };
        let (dotted_src, err) = sources(Harness::ClaudeCode, &dotted, 1_795_444_270);
        assert!(!err, "{dotted_src}");
        assert_eq!(dotted_src["folder"], "~/.claude/projects");
        assert!(
            !dotted_src.to_string().contains("secret-dir"),
            "{dotted_src}"
        );
    }
}
