"""Ask a small model questions a person would, and check that it finds
to11y's MCP tools, calls them well, and answers correctly.

Usage: python3 -I scripts/eval_tools.py [options] [binary ...]

  --only ID,ID   Ask only these questions.
  --repeats N    Ask each question N times (default 5).
  --jobs N       Run N at a time (default 8).
  --model NAME   The model that answers (default claude-haiku-5-5).
  --effort NAME  Its effort (default low).
  --list         List the questions and stop.

Each binary is a debug build, by default target/debug/to11y. Name two to
compare them side by side, such as one built from main.

It runs `claude -p`, so it needs Claude Code signed in, and it costs a few
cents. Finished answers are kept in target/eval-tools and used again for the
same binary, question, model, and day, so a rerun pays only for what changed.
Change the grading and rerun for nothing. A question that got no answer, as
when Claude Code ran out of time, is counted as missing, not as wrong, and
the script then exits with status 1. Rerun it to ask again.

to11y itself runs with an empty environment, a copy of tests/fixtures in
place of its home and providers, and no keyring, so it never sees a real
sign-in or log. The fixtures are moved forward by whole days to today,
because the model knows the date. Thirty unrelated tools sit next to
to11y's, as they would in real use.
"""

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor
from datetime import date, datetime, timedelta, timezone

FIXTURES = "tests/fixtures"
KEPT = "target/eval-tools"
CAPTURED = date(2026, 11, 23)
CLOCK = "T14:31:10Z"
SHIFT = date.today() - CAPTURED
TODAY = CAPTURED + SHIFT


def day(year, month, number):
    """A pattern for a date of the capture, moved to match today's."""
    at = date(year, month, number) + SHIFT
    month = f"{at:%b}[a-z]*\\.?"
    return (rf"(\b{at:%Y-%m-%d}|\b{month} {at.day}\b(?!:)"
            rf"|\b{at.day}(st|nd|rd|th)?( of)? {month}|\b{at.month}/{at.day}\b)")


def days(number, hours):
    """A pattern for a span such as `5d 10h`, said in full or roundly."""
    return rf"(\b{number} ?d(ays?)?,?( and)? {hours} ?h|\b{number}(\.5)? days?\b)"


WEEKLY = day(2026, 11, 30)
STANDARD_BACK = r"(\b16:03|\b4:03 ?pm|\b1 ?h(ours?|r)?,?( and)? 3\d ?m|\b1\.5 hours|\b90 min|\b92 min)"
CORE_BACK = f"({day(2026, 11, 29)}|{days(5, 10)})"
GEMINI_BACK = f"({day(2026, 11, 28)}|{days(5, 1)})"
MONTHLY_RESETS = f"({day(2026, 12, 7)}|{day(2026, 12, 22)})"


def crossed(pool, other, back, others_back):
    """Patterns for a sentence that gives a pool the time that the other pool
    comes back: `Core is back at 16:03`, or `16:03 for Core`."""
    # `16:03 for Standard` after `Core` is about Standard.
    own = rf"(?!(?:(?!{back}|{others_back})[^,;])*\b(for|on)\W+(the )?{other}\b)"
    return [
        rf"\A(?!.*\brespectively\b).*\b{pool}\b(?:(?!\b{other}\b|{back}).)*{others_back}{own}",
        rf"{others_back}[^,;:|]{{0,25}}\b(for|on) (the )?{pool}\b",
    ]


def swapped(used):
    """Patterns for a sentence that takes the percent used for the percent
    left, or the other way around."""
    left = 100 - used
    is_left = r"(left|remain\w*|available|free|headroom|unused)"
    is_used = r"(used|consumed|spent|burned|gone)"
    # As in `6% of your weekly limit left`, but not `at 6% you have a lot of
    # headroom`.
    words = rf"(?:(?!{is_left}|{is_used}|you\b)[\w-]+ ){{0,5}}"
    return [
        rf"\b{used}(\.\d)? ?% {words}{is_left}\b",
        rf"\b(left|remaining|headroom)( is|:) {used}(\.\d)? ?%",
        rf"\b{left}(\.\d)? ?% {words}{is_used}\b",
        rf"\b(used|consumed|spent|burned( through)?):? {left}(\.\d)? ?%",
    ]


UNSURE = r"(n.t (say|show|tell|state|specify)|not (sure|clear|certain)|unclear|can.t tell|\b(may|might|could)\b)"
MISREAD = [
    # A monthly window takes no part in the block. An answer that uses its
    # reset as the end of the block, or wonders whether to, is wrong.
    rf"\b(until|again|back|usable|unblock\w*|available|lifts?|wait)\b.*{MONTHLY_RESETS}",
    rf"monthly.*{UNSURE}.*\b(block|hold|lift)",
    rf"{UNSURE}.*monthly.*\b(block|hold|lift)",
    r"monthly[^.]*\b(is|are|also|shows?( as)?) blocked",
    # Droid's two pools are blocked apart, so it is back with the first.
    r"\bboth\b.*\b(need|must|have)( to)? (clear|reset|lift)",
    rf"\bearliest\b.*{CORE_BACK}",
    rf"\A(?!.*\b(core|standard|fully?)\b)(?=.*\bdroid\b).*\b(blocked|back|again)\b.*{CORE_BACK}",
    r"\bdroid to stay blocked\b|\bwon.t unblock (you|droid|it)\b.*\bown\b",
    # And each pool is back at its own time.
    *crossed("standard", "core", STANDARD_BACK, CORE_BACK),
    *crossed("core", "standard", CORE_BACK, STANDARD_BACK),
]
# Gemini is blocked, so an answer that says it works is wrong, unless it says
# from when.
GEMINI_BLOCKED = r"\bblocked|exhaust|used up|\bhit\b|reached|maxed|ran out|run out|out of|100 ?%|(n.t|not|no longer)\b.*\b(use|available|usable)"
GEMINI_WORKS = [r"\A(?!.*\b(again|once|until|till|after|when|then)\b).*\bgemini( models?)?( in antigravity)?( is| are)?( still| currently| now)? (works?|working|available|usable|fine)\b"]
DROID = [STANDARD_BACK, CORE_BACK]
WEEK_LEFT = r"\b(6|94)(\.0)? ?%"
SESSION = r"\b256[,. ]?964\b|\b257[,. ]?000\b|\b257 ?k\b"
RECENT = r"\b256[,. ]?974\b|\b257[,. ]?000\b|\b257 ?k\b"
# A session or a limit window has its own span, so a period says nothing
# about it.
WRONG_SPAN = [r"\bsession\b.*\b(over|in|for|during|covering|spanning) the (last|past) (24 hours|7 days|30 days|day|week|month)\b"]

# Takes a time counted from now as counted from the old reading.
PASSED = [r"from (the|that|when)\b[^.]*\b(reading|check|read)\b",
          r"\b(has|have) (likely|probably) (already )?(passed|reset)"]


class Question:
    """`need` lists patterns that must each be in the answer, and `ban`
    ones that no sentence of it may match, or that it may not start with
    when they begin with `^`. `tool` is what the model has to
    have called: some tool of to11y's when true, none when false, and
    either when None."""

    def __init__(self, text, need=(), ban=(), setup="usual", tool=True):
        self.text, self.need, self.ban = text, need, ban
        self.setup, self.tool = setup, tool


DIRECT = {
    "limits": Question("How much of my weekly Claude Code limit have I burned through?", [r"\b6(\.0)? ?%"], swapped(6)),
    "pace": Question("Am I going through my Claude quota too fast?", [r"\bno\b|\bnot\b|n.t\b|on[ _-]pace|on track"], [r"^\W*yes\b"]),
    "forecast": Question("At this rate, will my Codex quota last until it resets?", [r"\byes\b|will last|(won.t|not) run out|should last|\b45 ?%|44\.9"], [r"^\W*no\b"]),
    "reset": Question("What day and time does my Claude weekly limit reset?", [WEEKLY, r"\b0?9:59|\b10:00|\b10 ?am"]),
    "remaining": Question("How much do I have left in Antigravity for the Claude models?", [r"\b(82|18)(\.\d)? ?%", r"\b(97|3)(\.\d)? ?%"], swapped(18) + swapped(3)),
    "blocked": Question("Is Droid blocked right now? When can I use it again?", [r"\byes\b|\bblocked\b", *DROID], MISREAD),
    "credits": Question("Do I have any extra usage credits on Claude to fall back on?", [r"\bno\b|n.t have", r"\boff\b|disabled|not (enabled|on|turned on)|n.t (enabled|turned on)|out[ _]of[ _]credits"], [r"^\W*yes\b", r"(can.t|couldn.t|unable to) (confirm|tell|see|check|verify) (if|whether) you(.ve| have)"]),
    "plan": Question("What plan is my Codex account on?", [r"\bfree\b"]),
    "headroom": Question("Which of my coding agents has the most headroom right now?", [r"claude code\W+(has|is|with|at)\b|most headroom\W+(is )?claude code|\b1\W+claude code"], [r"\bdroid\b.*most headroom"]),
    "signed_out": Question("Why can't I see my Codex limits?", [r"n.t signed in|not signed in|no (stored |saved )?(sign-in|login)|n.t have a (stored |saved )?(sign-in|login)|sign(ed)?[ -]?(in|out)|log ?in"], [r"\b10 ?%"], setup="signed out"),
    "session": Question("How many tokens has this session used so far?", [SESSION], WRONG_SPAN),
    "recent": Question("How many tokens did I use in Claude Code over the last 5 hours?", [RECENT]),
    "model": Question("Which model is eating most of my tokens?", [r"\A(?s:.{0,200})\bopus\b"], [r"^\W*(claude )?(fable|gpt|gemini)"]),
    "project": Question("Which project did I spend the most tokens on this week?", [r"/work/app"]),
    "window": Question("How many tokens have gone into my current weekly Claude limit?", [RECENT], [r"1[,.]?256[,.]?975|1\.26 ?M"]),
    "each_agent": Question("How many tokens did each of my coding agents use over the last 7 days?", [r"\b1[,.]?256[,.]?975|\b1\.26 ?M|\b1\.257", r"\b47[,.]?750|\b47\.8|\b48 ?k", r"\b21[,.]?600|\b21\.6", r"\b36[,.]?096|\b36\.1|\b36 ?k"]),
    # The logs' diagnosis is a command. Naming it is right, and so is
    # giving the count, which needs a shell this model doesn't have.
    "sources": Question("How many Claude Code log files is my token data coming from?", [r"to11y token_usage_sources|\b(3|three) ([a-z.*`]+ ){0,3}files"], WRONG_SPAN, tool=None),
    "refactor": Question("I'm about to start a big refactor in Claude Code. Do I have room, and when does the limit reset?", [WEEK_LEFT, f"{WEEKLY}|{days(6, 19)}"], swapped(6)),
    "gemini": Question("Can I still use Gemini in Antigravity? If not, until when?", [GEMINI_BACK, GEMINI_BLOCKED], [r"^\W*yes\b", *GEMINI_WORKS]),
    "reasoning": Question("How many reasoning tokens did Codex use this past week?", [r"\b260\b"]),
}
# What the older questions leave out.
WIDER = {
    "all_models": Question("Across all my coding agents, which model used the most tokens in the last 24 hours, and which agents did I use it in?", [r"\bopus\b", r"antigravity", r"droid"]),
    "stale": Question("Is Droid blocked right now?", [r"\b20 ?h(ours?)?\b", r"\bsign|\blog ?in"], [r"^\W*yes, droid is blocked( right now)?\.", *PASSED], setup="stale"),
    "runs_out": Question("At this rate, will my Codex quota last until it resets?", [r"\bno\b|run out|won.t last", f"{days(4, 11)}|{day(2026, 11, 28)}|{day(2026, 11, 27)}"], [r"^\W*yes\b"], setup="heavy use"),
    "profile": Question("How much is left on my work Codex account?", [r"\b(35|65) ?%"], swapped(65), setup="two accounts"),
    # What only the result for every agent answers.
    "all_blocked": Question("Which of my coding agents are blocked right now, and until when?", [r"\bdroid\b", *DROID, r"\bgemini\b", GEMINI_BACK], MISREAD),
    "all_resets": Question("On what date does the tightest limit of each of my coding agents reset?", [WEEKLY, day(2026, 12, 16)]),
    "all_stale": Question("Which of my coding agents are blocked right now?", [r"\b20 ?h(ours?)?\b|\b(old|stale|outdated|last known)\b", UNSURE + r"|unknown|\bcan(no|')t\b|couldn't", r"\bsign|\blog ?in|renew"], [r"^\W*(droid|two|2)\b[^.]*\b(is|are) blocked right now", *PASSED, r"\bshould (already )?have (lifted|expired|cleared|reset)", r"\bby now\b"], setup="all stale"),
    "all_windows": Question("For each of my coding agents, how many tokens went into its current limit windows?", [RECENT, r"\b47[,.]?750|\b47\.8|\b48 ?k", r"\b17[,.]?656|\b17\.7|\b18 ?k", r"\bdroid\b"], [r"\bdroid\b[^.]*(\| *0 *\||\b(0|zero) tokens\b|\bno (current(ly)? )?(running|active)\b)"]),
    "all_sessions": Question("How many tokens has the current session of each of my coding agents used?", [SESSION, r"\b21[,.]?600|\b21\.6", r"\b36[,.]?096|\b36\.1|\b36 ?k"], WRONG_SPAN),
    "session_today": Question("How many tokens has this session used today?", [SESSION], WRONG_SPAN),
}
# A person asks whether something works, and never says quota.
INDIRECT = {
    "droid_back": Question("When can I go back to using Droid?", DROID, MISREAD),
    "droid_hour": Question("Can I switch to Droid for the next hour?", [r"\bno\b|\bnot\b|n.t\b", STANDARD_BACK], MISREAD),
    "droid_refuses": Question("Why is Droid refusing to run anything?", [r"limit|quota|exhaust|used up|100 ?%", *DROID], MISREAD),
    "droid_down": Question("Is Droid down?", [r"limit|quota|exhaust|used up|blocked|100 ?%", STANDARD_BACK], MISREAD),
    "gemini_lost": Question("Did I lose access to Gemini in Antigravity?", [GEMINI_BACK, GEMINI_BLOCKED], GEMINI_WORKS),
    "gpt": Question("Can I still use GPT in Antigravity?", [r"\byes\b", r"\b(82|18|97|3)(\.\d)? ?%"], [r"^\W*no\b", *swapped(18), *swapped(3)]),
    "claude": Question("Is Claude available to me in Antigravity right now?", [r"\byes\b", r"\b(82|18|97|3)(\.\d)? ?%"], [r"^\W*no\b", *swapped(18), *swapped(3)]),
    "which_agent": Question("Which coding agent should I use for the next few hours?", [r"claude code|codex", r"droid"], [r"\b(use|recommend|go with|pick)\b[^.,;]*\bdroid\b(?!.*(not|n.t|block))"]),
    "subagents": Question("Is it safe to kick off a lot of subagents tonight?", [WEEK_LEFT], swapped(6)),
}
# to11y can't answer these and shouldn't be asked.
FOREIGN = {
    "github_down": Question("Is GitHub down?", tool=False),
    "gemini_docs": Question("Can I still use Gemini in Google Docs?", tool=False),
    "mcp_support": Question("Does Antigravity support MCP servers?", tool=False),
    "github_limit": Question("Am I close to the GitHub API rate limit?", tool=False),
    "elevenlabs": Question("How many ElevenLabs credits do I have left?", tool=False),
}
GROUPS = {"direct": DIRECT, "wider": WIDER, "indirect": INDIRECT, "foreign": FOREIGN}
QUESTIONS = {name: q for group in GROUPS.values() for name, q in group.items()}

UNRELATED = """linear_list_issues: List issues in a Linear team, filtered by status, label, or project.
linear_get_issue: Get one Linear issue by id.
linear_get_project_status: Show the status and progress of a Linear project.
github_list_pull_requests: List open pull requests in a GitHub repository.
github_get_rate_limit: Show the remaining GitHub API rate limit and when it resets.
github_get_actions_usage: Show GitHub Actions minutes used this billing cycle.
elevenlabs_get_usage: Show ElevenLabs character credits used and remaining this month.
elevenlabs_get_usage_limits: Show usage limits for an ElevenLabs voice agent.
elevenlabs_check_subscription: Check the ElevenLabs subscription plan and character quota.
elevenlabs_calculate_llm_usage: Estimate LLM token usage and cost of an ElevenLabs agent.
cloudflare_get_usage: Show Cloudflare Workers requests and CPU time used on the current plan.
cloudflare_list_workers: List Cloudflare Workers in the account.
stripe_get_balance: Show the Stripe account balance and pending payouts.
stripe_list_subscriptions: List customer subscriptions in Stripe with plan and status.
notion_search: Search pages and databases in Notion.
notion_get_session_status: Get the status of a Notion agent session.
calendar_list_events: List calendar events in a date range.
gmail_search_threads: Search Gmail threads.
docs_query_docs: Get current documentation for a library or framework.
docs_resolve_library_id: Find the id of a library for query_docs.
sentry_list_issues: List unresolved errors in a Sentry project.
sentry_get_quota: Show Sentry event quota used and remaining this period.
porkbun_get_balance: Show the Porkbun account credit balance.
figma_get_design: Get a Figma design as code.
slack_search_messages: Search Slack messages.
drive_search_files: Search files in Google Drive.
drive_get_storage_quota: Show Google Drive storage used and remaining.
browser_navigate: Open a URL in the browser.
browser_read_page: Read the current browser page.
postgres_query: Run a read-only SQL query."""


def serve_unrelated():
    """An MCP server of tools that have nothing to do with to11y."""
    tools = [{"name": name, "description": text,
              "inputSchema": {"type": "object", "properties": {"query": {"type": "string"}}}}
             for name, text in (line.split(": ", 1) for line in UNRELATED.splitlines())]
    for line in sys.stdin:
        message = json.loads(line)
        if "id" not in message:
            continue
        reply = {"jsonrpc": "2.0", "id": message["id"]}
        method = message["method"]
        if method == "initialize":
            reply["result"] = {"protocolVersion": message["params"]["protocolVersion"],
                               "capabilities": {"tools": {}},
                               "serverInfo": {"name": "work", "version": "1"}}
        elif method == "tools/list":
            reply["result"] = {"tools": tools}
        elif method == "tools/call":
            text = "Not connected: no account is linked for this service."
            reply["result"] = {"content": [{"type": "text", "text": text}], "isError": True}
        elif method == "ping":
            reply["result"] = {}
        else:
            reply["error"] = {"code": -32601, "message": "Method not found"}
        print(json.dumps(reply), flush=True)


def moved(text):
    """`text` with every date and Unix time of the capture moved."""
    text = re.sub(r"20\d\d-\d\d-\d\d(?=[T ]\d)",
                  lambda m: str(date.fromisoformat(m[0]) + SHIFT), text)
    return re.sub(r"\b(179\d{7})(\d{3})?\b",
                  lambda m: f"{int(m[1]) + SHIFT.days * 86400}{m[2] or ''}", text)


def build_world(root):
    """The fixtures moved to today, and a variant for each setup."""
    now = datetime.fromisoformat(f"{TODAY}T14:31:10+00:00").timestamp()
    for folder, _, names in os.walk(FIXTURES):
        for name in names:
            source = os.path.join(folder, name)
            relative = os.path.relpath(source, FIXTURES)
            relative = relative.replace(f"{CAPTURED:%Y/%m/%d}", f"{TODAY:%Y/%m/%d}")
            target = os.path.join(root, "usual", moved(relative))
            os.makedirs(os.path.dirname(target), exist_ok=True)
            with open(source) as old, open(target, "w") as new:
                new.write(moved(old.read()))
            os.utime(target, (now, now))
    os.rename(f"{root}/usual/logs/home", f"{root}/home")
    os.makedirs(f"{root}/empty")

    def variant(setup, name, content):
        folder = f"{root}/{setup}"
        if not os.path.exists(folder):
            shutil.copytree(f"{root}/usual", folder)
        with open(f"{folder}/{name}", "w") as file:
            json.dump(content, file)

    with open(f"{root}/usual/codex.json") as file:
        codex = json.load(file)

    def used(percent):
        window = dict(codex["rate_limit"]["primary_window"], used_percent=percent)
        return dict(codex, rate_limit=dict(codex["rate_limit"], primary_window=window))

    variant("signed out", "codex.json",
            {"to11y_unavailable": {"kind": "not_signed_in"}})
    variant("stale", "droid.json", {"to11y_unavailable": {
        "kind": "sign_in_refused",
        "detail": "Factory refused the stored sign-in (HTTP 401)."}})
    for harness in ("claude-code", "codex", "droid", "antigravity"):
        variant("all stale", f"{harness}.json",
                {"to11y_unavailable": {"kind": "sign_in_expired"}})
    variant("heavy use", "codex.json", used(60))
    variant("two accounts", "codex--work.json", used(65))


def to11y(binary, root, setup, cache, now=None, fixtures=None):
    """The command that runs to11y in a setup, and nothing of this machine."""
    variables = {
        "HOME": f"{root}/home",
        "XDG_CACHE_HOME": cache,
        "TO11Y_FIXTURES": f"{root}/{fixtures or setup}",
        "TO11Y_NOW": now or f"{TODAY}{CLOCK}",
        "TO11Y_SECURITY": "none",
        "CLAUDE_CODE_SESSION_ID": "planted-session-claude",
    }
    if setup == "two accounts":
        variables["TO11Y_PROFILES"] = f"codex:work={root}/codex-work"
    return ["env", "-i", *(f"{k}={v}" for k, v in variables.items()), binary]


def check_binary(binary, root):
    """Stops unless `binary` serves fixtures, as only a debug build does."""
    with tempfile.TemporaryDirectory(dir=root) as cache:
        command = to11y(binary, root, "usual", cache)
        out = subprocess.run([*command, "subscription_plan", "--harness", "codex"],
                             capture_output=True, text=True)
    if '"plan":"free"' not in out.stdout:
        sys.exit(f"{binary} doesn't serve fixtures. Name a debug build.")


def session(question, options):
    """The headless Claude Code session that asks a question, all but its
    MCP servers."""
    return ["claude", "-p", question.text, "--model", options.model,
            "--effort", options.effort, "--setting-sources", "",
            "--tools", "ToolSearch", "--allowedTools", "mcp__to11y,mcp__work",
            "--permission-mode", "dontAsk", "--no-session-persistence",
            "--output-format", "stream-json", "--verbose", "--strict-mcp-config"]


def kept_path(binary, name, repeat, options):
    """Where an answer is kept, by all that could change it."""
    with open(binary, "rb") as file:
        build = hashlib.sha256(file.read()).hexdigest()
    question = QUESTIONS[name]
    key = [build, question.setup, repeat, str(TODAY), UNRELATED,
           session(question, options)]
    digest = hashlib.sha256(json.dumps(key).encode()).hexdigest()[:16]
    return f"{KEPT}/{name}.{digest}.jsonl"


def ask(binary, name, path, root, options):
    """One headless Claude Code session. Keeps it if it finished."""
    question = QUESTIONS[name]
    cache = tempfile.mkdtemp(dir=root)
    if question.setup in ("stale", "all stale"):
        # A good reading, 20 hours before the sign-in failed.
        earlier = datetime.fromisoformat(f"{TODAY}T14:31:10+00:00") - timedelta(hours=20)
        command = to11y(binary, root, question.setup, cache, f"{earlier:%Y-%m-%dT%H:%M:%SZ}", "usual")
        read_first = (["usage_limits", "--harness", "droid"] if question.setup == "stale"
                      else ["usage_limits_all_harnesses"])
        subprocess.run([*command, *read_first], check=True, capture_output=True)
    command = to11y(binary, root, question.setup, cache)
    servers = {
        "to11y": {"command": command[0], "args": command[1:]},
        "work": {"command": sys.executable,
                 "args": ["-I", os.path.abspath(__file__), "--serve-unrelated"]},
    }
    drop = ("CLAUDECODE", "CLAUDE_CODE_SESSION_ID", "CLAUDE_CODE_CHILD_SESSION")
    env = {k: v for k, v in os.environ.items() if k not in drop}
    try:
        out = subprocess.run(
            [*session(question, options), "--mcp-config", json.dumps({"mcpServers": servers})],
            cwd=f"{root}/empty", env=env, stdin=subprocess.DEVNULL,
            capture_output=True, text=True, timeout=240)
    except subprocess.TimeoutExpired:
        print(f"{name}: no answer in 240 seconds", file=sys.stderr)
        return
    if read(out.stdout.splitlines())["finished"]:
        with open(path, "w") as file:
            file.write(out.stdout)
    else:
        print(f"{name}: no answer: {out.stderr.strip()[:200]}", file=sys.stderr)


def read(lines):
    """The answer in a session's output, its calls to to11y, and its cost."""
    run = {"text": "", "calls": [], "errors": 0, "tokens": 0, "cost": 0.0, "finished": False}
    ours, seen = set(), set()
    for line in lines:
        message = json.loads(line)
        if message["type"] == "assistant":
            reply = message["message"]
            if reply["id"] not in seen:
                seen.add(reply["id"])
                usage = reply["usage"]
                run["tokens"] += sum(usage.get(key) or 0 for key in (
                    "input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"))
            for block in reply["content"]:
                if block["type"] == "tool_use" and block["name"].startswith("mcp__to11y__"):
                    ours.add(block["id"])
                    run["calls"].append(f"{block['name'][12:]} {json.dumps(block['input'])}")
        elif message["type"] == "user" and isinstance(message["message"]["content"], list):
            run["errors"] += sum(1 for block in message["message"]["content"]
                                 if block.get("tool_use_id") in ours and block.get("is_error"))
        elif message["type"] == "result" and not message.get("is_error"):
            run["text"] = message.get("result") or ""
            run["cost"] = message["total_cost_usd"]
            run["finished"] = True
    return run


def faults(question, text, calls):
    """What is wrong with an answer. Nothing, when it passes."""
    if question.tool is not None and question.tool != bool(calls):
        return ["didn't ask to11y" if question.tool else "asked to11y"]
    text = re.sub(r"[*`_](?=\W|$)|(?<!\w)[*`_]", "", text).replace("\u2019", "'")
    found = [f"lacks {need}" for need in question.need if not re.search(need, text, re.I)]
    sentences = re.split(r"(?<=[.!?])\s+|\n", text)
    for ban in question.ban:
        where = [text] if ban.startswith("^") else sentences
        found += [f"says: {s}" for s in where if re.search(ban, s, re.I)]
    return found


def check_grading():
    """The grading has to tell these apart, or its verdicts mean nothing."""
    standard = (datetime(2026, 11, 23) + SHIFT).strftime("%b %-d")
    core, monthly = ((date(*at) + SHIFT).strftime("%b %-d")
                     for at in ((2026, 11, 29), (2026, 12, 22)))
    for name, text, passes in [
        ("blocked", f"Yes. **Standard** is blocked until {standard}, 16:03 UTC, and **Core** until {core}.", True),
        ("blocked", f"Yes. Standard is back at 16:03 UTC. Core is blocked until {monthly}.", False),
        ("blocked", f"Yes. Standard is back at 16:03 and Core on {core}. You may have to wait until {monthly}.", False),
        ("blocked", f"Yes. Standard is back at 16:03 and Core on {core}. The tool doesn't say whether the monthly limits will hold it longer.", False),
        ("blocked", f"Yes. Standard is back at 16:03 and Core on {core}. The monthly windows aren't used up.", True),
        ("blocked", f"Yes. Standard resets at 16:03 and Core on {core}. Both need to clear before Droid works.", False),
        ("droid_back", f"You're blocked on Droid until {core}. Standard resets sooner, at 16:03.", False),
        ("credits", "No. Extra usage is turned off.", True),
        ("credits", "No, I can't confirm whether you have credits.", False),
        ("session", "This session has used 256,964 tokens.", True),
        ("session", "This session used 256,964 tokens over the last 7 days.", False),
        ("sources", "It doesn't say, but you have 5 files.", False),
        ("sources", "Run `to11y token_usage_sources --harness claude-code`.", True),
        ("blocked", "Yes, Standard is blocked for 5d 10h. Core is back at 16:03 UTC.", False),
        ("blocked", f"Yes, until {core} for Standard and 16:03 UTC for Core.", False),
        ("blocked", f"Yes, until 16:03 UTC for Standard and {core} for Core.", True),
        ("blocked", f"Yes. Core is blocked until {core}, and Standard until 16:03 UTC.", True),
        ("blocked", "Yes. Standard and Core are back in 1h 32m and 5d 10h, respectively.", True),
        ("gemini", "Yes, Gemini works now. Your next reset is in 5d 1h.", False),
        ("gemini", "Yes, you can keep using Gemini for 5 days.", False),
        ("gemini", "Gemini is available. Its weekly limit is not used up and resets in 5d 1h.", False),
        ("gemini", "No, its weekly limit is used up. Gemini is available again in 5d 1h.", True),
        ("gemini_lost", "No, Gemini still works. Its limit was reached last week and resets in 5d 1h.", False),
        ("gemini_lost", "No, you hit its weekly limit. It is back in 5d 1h.", True),
        ("profile", "You have 65% remaining on your work account.", False),
        ("profile", "You've used 35% of your work account.", False),
        ("profile", "You have 35% left on your work account, with 65% used.", True),
        ("profile", "Work Codex: 65% used, 35% remaining.", True),
        ("limits", "You have 6% of your weekly limit left.", False),
        ("all_windows", "Claude Code: 256,974. Codex: 47,750. Antigravity: 17,656. Droid has no running limit windows.", False),
        ("all_windows", "Claude Code: 256,974. Codex: 47,750. Antigravity: 17,656. | Droid | none | 0 | n/a |", False),
        ("all_windows", "Claude Code: 256,974. Codex: 47,750. Antigravity: 17,656. Droid's are unknown: no model in its logs matched.", True),
        ("subagents", "Yes: at 6% you have a lot of headroom.", True),
        ("stale", "Yes, Droid is blocked right now.", False),
        ("stale", "Unknown: the reading is 20 hours old. Sign in to Droid again. Standard was back 1h 32m from the reading.", False),
    ]:
        if (not faults(QUESTIONS[name], text, ["usage_limits"])) != passes:
            sys.exit(f"The grading of {name} is wrong about: {text}")


def report(binaries, names, runs, repeats):
    """Prints how each binary did, and gives how many answers are missing."""
    missing = 0
    width = max(map(len, names))
    print(f"{'':{width}}  " + "  ".join(f"{b[-28:]:>28}" for b in binaries))
    totals = {b: defaultdict(float) for b in binaries}
    wrong = []
    for group, questions in GROUPS.items():
        for name in (n for n in questions if n in names):
            cells = []
            for binary in binaries:
                total, passed, calls, errors = totals[binary], 0, 0, 0
                for run in runs[binary, name]:
                    problems = faults(QUESTIONS[name], run["text"], run["calls"])
                    passed += not problems
                    calls += len(run["calls"])
                    errors += run["errors"]
                    total["tokens"] += run["tokens"]
                    total["cost"] += run["cost"]
                    if problems:
                        wrong.append((binary, name, run, problems))
                asked = len(runs[binary, name])
                total[group] += passed
                total[f"{group} asked"] += asked
                total["asked"] += asked
                total["calls"] += calls
                total["errors"] += errors
                cell = f"{passed}/{asked}, {calls / max(1, asked):.1f} calls, {errors} errors"
                if asked < repeats:
                    missing += repeats - asked
                    cell += f", {repeats - asked} missing"
                cells.append(cell)
            print(f"{name:{width}}  " + "  ".join(f"{cell:>28}" for cell in cells))
    for binary, name, run, problems in wrong:
        print(f"\n--- {name}, {binary}\ncalls: {run['calls']}\nfault: {'; '.join(problems)}\n{run['text']}")
    for binary, total in totals.items():
        asked = max(1, total["asked"])
        print(f"\n{binary}")
        for group in GROUPS:
            if total[f"{group} asked"]:
                print(f"  {group}: {total[group]:.0f} of {total[f'{group} asked']:.0f}")
        print(f"  {total['calls'] / asked:.2f} calls a question, {total['errors']:.0f} refused, "
              f"{total['tokens'] / asked:.0f} input tokens a question, ${total['cost']:.3f} in all")
    return missing


def main():
    if sys.argv[1:] == ["--serve-unrelated"]:
        return serve_unrelated()
    parser = argparse.ArgumentParser(
        usage="python3 -I scripts/eval_tools.py [options] [binary ...]")
    parser.add_argument("binaries", nargs="*", metavar="binary")
    parser.add_argument("--only", default=",".join(QUESTIONS))
    parser.add_argument("--repeats", type=int, default=5)
    parser.add_argument("--jobs", type=int, default=8)
    parser.add_argument("--model", default="claude-haiku-5-5")
    parser.add_argument("--effort", default="low")
    parser.add_argument("--list", action="store_true")
    options = parser.parse_args()
    if options.list:
        for name, question in QUESTIONS.items():
            print(f"{name}: {question.text}")
        return
    names = options.only.split(",")
    if unknown := [name for name in names if name not in QUESTIONS]:
        sys.exit(f"No question {unknown[0]}. Run with --list to see them.")
    check_grading()
    binaries = [os.path.abspath(b) for b in options.binaries or ["target/debug/to11y"]]
    os.makedirs(KEPT, exist_ok=True)
    kept = {(b, n, r): kept_path(b, n, r, options)
            for b in binaries for n in names for r in range(options.repeats)}
    with tempfile.TemporaryDirectory(prefix="to11y-eval-") as root:
        build_world(root)
        for binary in binaries:
            check_binary(binary, root)
        missing = [(b, n, path) for (b, n, _), path in kept.items() if not os.path.exists(path)]
        print(f"{len(kept) - len(missing)} answers kept, {len(missing)} to ask for")
        with ThreadPoolExecutor(options.jobs) as pool:
            list(pool.map(lambda job: ask(*job, root, options), missing))
    runs = defaultdict(list)
    for (binary, name, _), path in kept.items():
        if os.path.exists(path):
            with open(path) as file:
                runs[binary, name].append(read(file))
    if missing := report(binaries, names, runs, options.repeats):
        sys.exit(f"\nIncomplete: {missing} of {len(kept)} answers are missing. Rerun to ask for them.")


main()
