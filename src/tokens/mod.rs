//! Token usage read from the logs each harness writes on disk. Every call
//! rescans the files in its range: there is no index.
//!
//! Each harness module has `files`, which lists the logs, and a pure
//! `parse`, which turns one file into events. Parsers keep only usage
//! fields, a model name, a session id, and a working directory. Message
//! text never outlives the line it was read from.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use crate::env::Env;
use crate::model::Harness;
use pick::Node;

pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod droid;
mod pick;
pub mod report;

/// The most threads one scan uses.
const MAX_THREADS: usize = 8;
/// How much of a log is read at once.
const BLOCK: usize = 1 << 18;
/// The most room for one long line that a thread keeps for its next file.
const MOST_KEPT: usize = 1 << 21;

/// Token counts in four channels that add up to the total. `input` is
/// always the uncached share. `output` includes `reasoning`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tokens {
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
    pub reasoning: Option<u64>,
}

impl Tokens {
    pub fn total(&self) -> u64 {
        self.input + self.cache_read + self.cache_write + self.output
    }

    pub fn add(&mut self, other: &Tokens) {
        self.input += other.input;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.output += other.output;
        self.reasoning = match (self.reasoning, other.reasoning) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
        };
    }

    /// The larger of each channel, for two copies of one response.
    fn merge_max(&mut self, other: &Tokens) {
        self.input = self.input.max(other.input);
        self.cache_read = self.cache_read.max(other.cache_read);
        self.cache_write = self.cache_write.max(other.cache_write);
        self.output = self.output.max(other.output);
        self.reasoning = match (self.reasoning, other.reasoning) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0).max(b.unwrap_or(0))),
        };
    }
}

/// One model response, or for Codex one turn. A month can hold hundreds of
/// thousands, so this stays small.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    /// Unix seconds.
    pub at: i64,
    pub source: Arc<Source>,
    /// A hash of the harness's dedupe key, when it has one.
    pub key: Option<u64>,
    pub tokens: Tokens,
}

/// Where an event comes from. The events of a file that agree on all of it
/// share one.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Source {
    pub model: String,
    /// The working directory, as the log recorded it.
    pub project: Option<String>,
    /// Used to pick out one session. Never shown in a result.
    pub session: String,
}

/// The sources of one file. There are few, and the last one found is most
/// likely the next one asked for.
#[derive(Default)]
struct Sources(Vec<Arc<Source>>);

impl Sources {
    fn share(&mut self, model: &str, project: Option<&str>, session: &str) -> Arc<Source> {
        let same = |known: &&Arc<Source>| {
            known.model == model && known.project.as_deref() == project && known.session == session
        };
        if let Some(known) = self.0.iter().rev().find(same) {
            return known.clone();
        }
        let new = Arc::new(Source {
            model: model.to_owned(),
            project: project.map(str::to_owned),
            session: session.to_owned(),
        });
        self.0.push(new.clone());
        new
    }
}

/// What one file held.
#[derive(Debug, Default, PartialEq)]
pub struct Parsed {
    pub events: Vec<Event>,
    /// Lines that looked like usage but couldn't be read.
    pub skipped: usize,
}

/// A log file and what the file system says about it.
#[derive(Clone, Debug)]
pub struct FileInfo {
    pub path: PathBuf,
    /// Unix seconds.
    pub mtime: i64,
    pub size: u64,
}

/// The log files of one harness.
#[derive(Debug, Default)]
pub struct Listing {
    /// The folders the logs live in that exist. Antigravity may have more
    /// than one.
    pub roots: Vec<PathBuf>,
    pub files: Vec<FileInfo>,
    /// Files that look like logs but can't be read, such as compressed
    /// Codex rollouts.
    pub unsupported: usize,
}

/// The events of a range, and what it took to find them.
#[derive(Debug, Default)]
pub struct Scan {
    pub events: Vec<Event>,
    pub files: usize,
    pub bytes: u64,
    pub skipped_lines: usize,
    pub unreadable: usize,
    pub unsupported: usize,
}

/// A rolling range ending now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Period {
    FiveHours,
    Day,
    Week,
    Month,
}

impl Period {
    pub const ALL: [Period; 4] = [Period::FiveHours, Period::Day, Period::Week, Period::Month];

    pub fn name(self) -> &'static str {
        match self {
            Period::FiveHours => "5h",
            Period::Day => "24h",
            Period::Week => "7d",
            Period::Month => "30d",
        }
    }

    pub fn parse(name: &str) -> Option<Period> {
        Period::ALL.into_iter().find(|p| p.name() == name)
    }

    pub fn seconds(self) -> i64 {
        match self {
            Period::FiveHours => 5 * 3600,
            Period::Day => 86_400,
            Period::Week => 7 * 86_400,
            Period::Month => 30 * 86_400,
        }
    }
}

/// The log files of `harness`.
pub fn list(harness: Harness, env: &Env) -> Listing {
    match harness {
        Harness::ClaudeCode => claude::files(env),
        Harness::Codex => codex::files(env),
        Harness::Droid => droid::files(env),
        Harness::Antigravity => antigravity::files(env),
    }
}

type Parse = fn(Lines, &Path) -> Parsed;

fn parser(harness: Harness) -> Parse {
    match harness {
        Harness::ClaudeCode => claude::parse,
        Harness::Codex => codex::parse,
        Harness::Droid => droid::parse,
        Harness::Antigravity => antigravity::parse,
    }
}

/// The events of `harness` from `since` to `until`, in Unix seconds.
pub fn scan(harness: Harness, env: &Env, since: i64, until: i64) -> Scan {
    let listing = list(harness, env);
    let files: Vec<FileInfo> = listing
        .files
        .into_iter()
        // A log is only appended to, so a file last changed before the
        // range can't hold an event in it.
        .filter(|file| file.mtime >= since)
        .collect();
    let mut scan = scan_files(harness, &files);
    scan.unsupported = listing.unsupported;
    scan.events
        .retain(|event| (since..=until).contains(&event.at));
    if harness == Harness::Droid {
        droid::add_projects(env, &mut scan.events);
    }
    scan
}

/// Whether this machine's logs for `harness` record any usage strictly after
/// `since` and up to `until`, in Unix seconds. Returns `None` when no log
/// folder exists or when a modified log file couldn't be read.
pub fn local_activity_since(harness: Harness, env: &Env, since: i64, until: i64) -> Option<bool> {
    let listing = list(harness, env);
    if listing.roots.is_empty() {
        return None;
    }
    let mut files: Vec<FileInfo> = listing
        .files
        .into_iter()
        .filter(|file| file.mtime >= since)
        .collect();
    // The file written last most likely has the answer, and one event is
    // enough for it.
    files.sort_by_key(|file| std::cmp::Reverse(file.mtime));
    let found = AtomicBool::new(false);
    let unreadable = AtomicBool::new(false);
    parse_files(harness, files.iter(), |_, parsed| {
        let active = |event: &Event| event.at > since && event.at <= until;
        match parsed {
            Some(parsed) if parsed.events.iter().any(active) => {
                found.store(true, Ordering::Relaxed);
            }
            Some(_) => {}
            None => unreadable.store(true, Ordering::Relaxed),
        }
        !found.load(Ordering::Relaxed)
    });
    if found.into_inner() {
        Some(true)
    } else if unreadable.into_inner() {
        None
    } else {
        Some(false)
    }
}

/// Parses `files` on a few threads, taking them in order. `each` gets the
/// place of a file in that order and what it held, or `None` when it can't
/// be opened, and says whether to go on.
fn parse_files<'a>(
    harness: Harness,
    files: impl ExactSizeIterator<Item = &'a FileInfo> + Send,
    each: impl Fn(usize, Option<Parsed>) -> bool + Sync,
) {
    let parse = parser(harness);
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, MAX_THREADS)
        .min(files.len());
    let next = Mutex::new(files.enumerate());
    let take = || next.lock().unwrap_or_else(|e| e.into_inner()).next();
    let stopped = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                let mut buffer = Vec::new();
                while !stopped.load(Ordering::Relaxed)
                    && let Some((place, FileInfo { path, .. })) = take()
                {
                    let parsed = fs::File::open(path).ok().map(|mut file| {
                        let mut parsed = parse(Lines::new(&mut file, &mut buffer), path);
                        // Each file's repeats go first, so a merge holds
                        // fewer events at once.
                        let mut own = Vec::new();
                        fold(&mut own, &mut HashMap::new(), parsed.events);
                        own.shrink_to_fit();
                        parsed.events = own;
                        parsed
                    });
                    if buffer.len() > MOST_KEPT {
                        buffer = Vec::new();
                    }
                    if !each(place, parsed) {
                        stopped.store(true, Ordering::Relaxed);
                    }
                }
            });
        }
    });
}

/// Every event in `files`, deduplicated across them.
pub fn scan_files(harness: Harness, files: &[FileInfo]) -> Scan {
    let mut order: Vec<usize> = (0..files.len()).collect();
    // Largest first, so one big file doesn't run alone at the end.
    order.sort_by_key(|&i| std::cmp::Reverse(files[i].size));
    let results: Mutex<Vec<(usize, Option<Parsed>)>> = Mutex::new(Vec::new());
    parse_files(
        harness,
        order.iter().map(|&i| &files[i]),
        |place, parsed| {
            let mut results = results.lock().unwrap_or_else(|e| e.into_inner());
            results.push((order[place], parsed));
            true
        },
    );
    let mut results = results.into_inner().unwrap_or_else(|e| e.into_inner());
    // File order, so the merge doesn't depend on thread timing.
    results.sort_by_key(|(index, _)| *index);
    let mut scan = Scan {
        files: files.len(),
        bytes: files.iter().map(|f| f.size).sum(),
        ..Scan::default()
    };
    let mut seen: HashMap<u64, usize> = HashMap::new();
    for (_, parsed) in results {
        let Some(parsed) = parsed else {
            scan.unreadable += 1;
            continue;
        };
        scan.skipped_lines += parsed.skipped;
        fold(&mut scan.events, &mut seen, parsed.events);
    }
    scan
}

/// Adds `events` to `into`, merging each into an earlier event with the
/// same key, channel by channel, keeping the larger value.
fn fold(into: &mut Vec<Event>, seen: &mut HashMap<u64, usize>, events: Vec<Event>) {
    for event in events {
        match event.key {
            Some(key) => match seen.get(&key) {
                Some(&at) => into[at].tokens.merge_max(&event.tokens),
                None => {
                    seen.insert(key, into.len());
                    into.push(event);
                }
            },
            None => into.push(event),
        }
    }
}

/// A 64-bit hash of a dedupe key. `DefaultHasher::new` uses fixed keys, so
/// the hash is the same in every thread.
pub fn key(parts: &[&str]) -> u64 {
    let mut hasher = DefaultHasher::new();
    parts.hash(&mut hasher);
    hasher.finish()
}

/// The lines of a log.
pub struct Lines<'a> {
    source: &'a mut dyn Read,
    /// Room that outlives the file, so that a thread allocates it once.
    buffer: &'a mut Vec<u8>,
}

impl<'a> Lines<'a> {
    pub fn new(source: &'a mut dyn Read, buffer: &'a mut Vec<u8>) -> Self {
        Lines { source, buffer }
    }

    /// Calls `line` with each line, without its line ending, and skips empty
    /// ones. Reading stops at the first I/O error. A line is borrowed from
    /// the buffer, which grows to hold the longest.
    pub fn each(self, mut line: impl FnMut(&[u8])) {
        let Lines { source, buffer } = self;
        let mut whole = |mut text: &[u8]| {
            while let [rest @ .., b'\n' | b'\r'] = text {
                text = rest;
            }
            if !text.is_empty() {
                line(text);
            }
        };
        // The start of a line whose end hasn't been read is at the front of
        // the buffer, `held` bytes long.
        let mut held = 0;
        loop {
            if held == buffer.len() {
                buffer.resize((held * 2).max(BLOCK), 0);
            }
            // No more than a block at once, also after a long line, so that
            // what is read is still in the CPU's cache when it is parsed.
            let most = buffer.len().min(held + BLOCK);
            let end = match source.read(&mut buffer[held..most]) {
                Ok(0) => break,
                Ok(read) => held + read,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            let mut start = 0;
            for at in memchr::memchr_iter(b'\n', &buffer[held..end]) {
                let newline = held + at;
                whole(&buffer[start..newline]);
                start = newline + 1;
            }
            buffer.copy_within(start..end, 0);
            held = end - start;
        }
        whole(&buffer[..held]);
    }
}

/// Whether `line` contains `needle`, checked before any JSON parse.
pub fn has(line: &[u8], needle: &[u8]) -> bool {
    memchr::memmem::find(line, needle).is_some()
}

/// A count field, missing or negative as zero.
fn count(value: &Node) -> u64 {
    match value {
        Node::Count(count) => *count,
        Node::Number(number) if *number > 0.0 => *number as u64,
        _ => 0,
    }
}

/// A count field that may be missing.
fn maybe_count(value: &Node) -> Option<u64> {
    (!value.is_null()).then(|| count(value))
}

/// Files under `dir` for which `wanted` says yes, down to `depth` levels of
/// folders. Unreadable folders are skipped.
pub fn walk(dir: &Path, depth: usize, wanted: &dyn Fn(&Path) -> bool, out: &mut Vec<FileInfo>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            if depth > 0 {
                walk(&path, depth - 1, wanted, out);
            }
        } else if kind.is_file()
            && wanted(&path)
            && let Some(info) = info(path)
        {
            out.push(info);
        }
    }
}

/// What the file system says about `path`.
pub fn info(path: PathBuf) -> Option<FileInfo> {
    let meta = fs::metadata(&path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    Some(FileInfo {
        path,
        mtime,
        size: meta.len(),
    })
}

/// Whether `path`'s file name ends with `suffix`.
pub fn named(path: &Path, suffix: &str) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(suffix))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::testing::TempDir;
    use std::time::{Duration, SystemTime};

    pub const NOW: i64 = 1_795_444_270;

    /// Sets `path`'s mtime to `at`, in Unix seconds.
    pub fn touch(path: &Path, at: i64) {
        let file = fs::File::options().append(true).open(path).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(at as u64))
            .unwrap();
    }

    pub fn parse_text(parse: Parse, text: &str, path: &str) -> Parsed {
        let mut buffer = Vec::new();
        parse(
            Lines::new(&mut text.as_bytes(), &mut buffer),
            Path::new(path),
        )
    }

    fn tokens(input: u64, output: u64) -> Tokens {
        Tokens {
            input,
            output,
            ..Tokens::default()
        }
    }

    #[test]
    fn the_four_channels_add_up_to_the_total() {
        let t = Tokens {
            input: 1,
            cache_read: 20,
            cache_write: 300,
            output: 4000,
            reasoning: Some(10),
        };
        assert_eq!(t.total(), 4321);
    }

    #[test]
    fn reasoning_stays_unknown_until_some_is_known() {
        let mut sum = tokens(1, 1);
        sum.add(&tokens(1, 1));
        assert_eq!(sum.reasoning, None);
        sum.add(&Tokens {
            reasoning: Some(5),
            ..tokens(0, 5)
        });
        assert_eq!(sum.reasoning, Some(5));
    }

    #[test]
    fn periods_round_trip_their_names() {
        for period in Period::ALL {
            assert_eq!(Period::parse(period.name()), Some(period));
        }
        assert_eq!(Period::parse("1y"), None);
        assert_eq!(Period::Week.seconds(), 604_800);
    }

    fn read_lines(mut source: impl Read, buffer: &mut Vec<u8>) -> Vec<String> {
        let mut seen = Vec::new();
        Lines::new(&mut source, buffer)
            .each(|line| seen.push(String::from_utf8(line.to_vec()).unwrap()));
        seen
    }

    #[test]
    fn lines_drop_line_endings_and_blank_lines() {
        let text = &b"one\r\n\ntwo\nthree"[..];
        assert_eq!(read_lines(text, &mut Vec::new()), ["one", "two", "three"]);
        assert!(read_lines(&b""[..], &mut Vec::new()).is_empty());
        assert!(read_lines(&b"\n\r\n"[..], &mut Vec::new()).is_empty());
    }

    /// Gives a few bytes at a time, with an interruption before each.
    struct Slow<'a>(&'a [u8], usize, bool);

    impl Read for Slow<'_> {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            self.2 = !self.2;
            if self.2 {
                return Err(ErrorKind::Interrupted.into());
            }
            let most = out.len().min(self.1);
            self.0.read(&mut out[..most])
        }
    }

    #[test]
    fn lines_are_whole_wherever_a_read_ends() {
        let long = "x".repeat(50);
        let text = format!("first\r\n\n{long}\nsecond\n{long}y");
        let expected: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
        for size in [1, 2, 3, 7, 8, 9, 100] {
            for room in [1, 8, 50, 51, 52, 200] {
                // What an earlier file left in the buffer isn't read again.
                let mut buffer = vec![b'\n'; room];
                let slow = Slow(text.as_bytes(), size, false);
                assert_eq!(read_lines(slow, &mut buffer), expected, "{size} {room}");
            }
        }
        // Longer than a block, twice in one buffer.
        let huge = "z".repeat(BLOCK * 2 + 5);
        let text = format!("a\n{huge}\nb\n{huge}");
        let mut buffer = Vec::new();
        for _ in 0..2 {
            let seen = read_lines(text.as_bytes(), &mut buffer);
            assert!(seen == ["a", &huge, "b", &huge]);
        }
    }

    #[test]
    fn the_events_of_a_file_share_their_source() {
        let line = |model: &str| {
            format!(
                r#"{{"type":"assistant","timestamp":"2026-11-23T14:00:00Z","sessionId":"s","cwd":"/a","message":{{"model":"{model}","usage":{{"input_tokens":1}}}}}}"#
            )
        };
        let text = [line("m"), line("n"), line("m")].join("\n");
        let events = parse_text(claude::parse, &text, "x.jsonl").events;
        let [a, other, b] = &events[..] else { panic!() };
        assert!(Arc::ptr_eq(&a.source, &b.source));
        assert_eq!((&*a.source.model, &*other.source.model), ("m", "n"));
        assert_eq!(a.source.project.as_deref(), Some("/a"));
    }

    /// The newest file settles it, whatever else can't be read. Without a
    /// match, an unreadable file leaves it unknown.
    #[test]
    fn activity_is_unknown_only_when_an_unreadable_file_could_hold_it() {
        let dir = TempDir::new("tokens-activity-unreadable");
        let env = Env {
            home: Some(dir.path().join("home")),
            ..Env::default()
        };
        let line = r#"{"type":"assistant","timestamp":"2026-11-23T14:32:10Z","sessionId":"s","message":{"id":"a","model":"m","usage":{"input_tokens":1}}}"#;
        let projects = "home/.claude/projects/p";
        for n in 0..20 {
            let quiet = dir.write(&format!("{projects}/quiet-{n}.jsonl"), "{}");
            touch(&quiet, NOW + 10 + n);
        }
        let activity = || local_activity_since(Harness::ClaudeCode, &env, NOW, NOW + 600);
        assert_eq!(activity(), Some(false));
        let active = dir.write(&format!("{projects}/active.jsonl"), line);
        touch(&active, NOW + 60);
        assert_eq!(activity(), Some(true));
        // Root can open any file, so there is nothing to test as root.
        let locked = dir.path().join(format!("{projects}/quiet-0.jsonl"));
        let mode = std::os::unix::fs::PermissionsExt::from_mode;
        fs::set_permissions(&locked, mode(0o000)).unwrap();
        if fs::File::open(&locked).is_err() {
            assert_eq!(activity(), Some(true));
            fs::remove_file(&active).unwrap();
            assert_eq!(activity(), None);
        }
    }

    #[test]
    fn copies_of_one_response_count_once_with_the_larger_value() {
        let dir = TempDir::new("tokens-dedupe");
        let line = |input: u64| {
            format!(
                r#"{{"type":"assistant","timestamp":"2026-11-23T14:00:00Z","sessionId":"s","message":{{"id":"m1","model":"claude-opus-5-5","usage":{{"input_tokens":{input},"output_tokens":2}}}},"requestId":"r1"}}"#
            )
        };
        let a = dir.write("a.jsonl", &format!("{}\n{}\n", line(5), line(5)));
        let b = dir.write("b.jsonl", &format!("{}\n", line(7)));
        let files: Vec<FileInfo> = [a, b].into_iter().filter_map(info).collect();
        let scan = scan_files(Harness::ClaudeCode, &files);
        assert_eq!(scan.events.len(), 1);
        assert_eq!(scan.events[0].tokens.input, 7);
        assert_eq!(scan.files, 2);
    }

    #[test]
    fn a_file_that_cant_be_opened_is_counted_as_unreadable() {
        let files = vec![FileInfo {
            path: "/nonexistent/to11y/file.jsonl".into(),
            mtime: NOW,
            size: 0,
        }];
        let scan = scan_files(Harness::ClaudeCode, &files);
        assert_eq!(scan.unreadable, 1);
        assert!(scan.events.is_empty());
    }

    #[test]
    fn files_last_changed_before_the_range_are_not_read() {
        let dir = TempDir::new("tokens-mtime");
        let line = |at: &str, id: &str| {
            format!(
                r#"{{"type":"assistant","timestamp":"{at}","sessionId":"s","message":{{"id":"{id}","model":"m","usage":{{"input_tokens":1,"output_tokens":1}}}},"requestId":"r"}}"#
            )
        };
        let old = dir.write(
            "home/.claude/projects/p/old.jsonl",
            &line("2026-11-23T13:00:00Z", "a"),
        );
        let new = dir.write(
            "home/.claude/projects/p/new.jsonl",
            &format!(
                "{}\n{}\n",
                line("2026-11-20T00:00:00Z", "b"),
                line("2026-11-23T13:00:00Z", "c")
            ),
        );
        // The old file's event is in range, but its mtime says it can't be.
        touch(&old, NOW - 2 * 86_400);
        touch(&new, NOW - 60);
        let env = Env {
            home: Some(dir.path().join("home")),
            ..Env::default()
        };
        let scan = scan(Harness::ClaudeCode, &env, NOW - 86_400, NOW);
        assert_eq!(scan.files, 1);
        // The new file's older event is outside the range.
        assert_eq!(scan.events.len(), 1);
        assert_eq!(scan.events[0].at, NOW - 5470);
    }

    #[test]
    fn local_activity_since_checks_events_strictly_after_since() {
        let dir = TempDir::new("tokens-activity");
        let env = Env {
            home: Some(dir.path().join("home")),
            ..Env::default()
        };
        // No log folder exists yet.
        assert_eq!(
            local_activity_since(Harness::Antigravity, &env, NOW, NOW + 600),
            None
        );

        // An existing empty brain folder has no activity.
        let brain = dir.path().join("home/.gemini/antigravity-cli/brain");
        fs::create_dir_all(&brain).unwrap();
        assert_eq!(
            local_activity_since(Harness::Antigravity, &env, NOW, NOW + 600),
            Some(false)
        );

        // An event at the exact `since` second (2026-11-23T14:31:10Z) doesn't
        // count as activity after `since`.
        let step = |at: &str, idx: u64| {
            format!(
                r#"{{"step_index":{idx},"source":"MODEL","created_at":"{at}","model":"gemini-4-neon","input_tokens":10,"output_tokens":5}}"#
            )
        };
        let log = dir.write(
            "home/.gemini/antigravity-cli/brain/c1/.system_generated/logs/transcript_full.jsonl",
            &format!("{}\n", step("2026-11-23T14:31:10Z", 1)),
        );
        touch(&log, NOW);
        assert_eq!(
            local_activity_since(Harness::Antigravity, &env, NOW, NOW + 600),
            Some(false)
        );

        // Touching the file with a non-usage line still reports no activity.
        let non_usage = dir.write(
            "home/.gemini/antigravity-cli/brain/c1/.system_generated/logs/transcript_full.jsonl",
            &format!(
                "{}\n{}\n",
                step("2026-11-23T14:31:10Z", 1),
                r#"{"step_index":2,"source":"USER","created_at":"2026-11-23T14:32:00Z"}"#
            ),
        );
        touch(&non_usage, NOW + 50);
        assert_eq!(
            local_activity_since(Harness::Antigravity, &env, NOW, NOW + 600),
            Some(false)
        );

        // A model step strictly after `since` (NOW + 60 = 14:32:10Z) counts.
        let active = dir.write(
            "home/.gemini/antigravity-cli/brain/c1/.system_generated/logs/transcript_full.jsonl",
            &format!(
                "{}\n{}\n",
                step("2026-11-23T14:31:10Z", 1),
                step("2026-11-23T14:32:10Z", 2)
            ),
        );
        touch(&active, NOW + 60);
        assert_eq!(
            local_activity_since(Harness::Antigravity, &env, NOW, NOW + 600),
            Some(true)
        );
        // Before that event's timestamp, `until` excludes it.
        assert_eq!(
            local_activity_since(Harness::Antigravity, &env, NOW, NOW + 30),
            Some(false)
        );
    }
}
