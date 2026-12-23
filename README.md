# to11y

to11y reports subscription limits, pace, reset times, and token usage for
Claude Code, Codex, Droid, and Antigravity on Linux and macOS. It runs as an
MCP server over stdio or as a command that prints JSON.

## Setup

```sh
cargo install --locked to11y
```

Add it to each agent:

```sh
claude mcp add --scope user to11y -- to11y
codex mcp add to11y -- to11y
droid mcp add to11y -- to11y
agy mcp add to11y -- to11y
```

For the Antigravity IDE, add `"to11y": { "command": "to11y" }` under
`mcpServers` in `~/.gemini/antigravity-ide/mcp_config.json`. Set
`TO11Y_HARNESS` for an MCP client to11y doesn't recognize.

Droid shows its model only the names of MCP tools, not what they are for, so
it may not think of to11y. If it doesn't, add this to `~/.factory/AGENTS.md`:

```md
For usage limits, quotas, reset times, or token use of any coding agent
(Claude Code, Codex, Droid, Antigravity), use the to11y MCP tools.
```

## Tools

The MCP server offers two tools:

| Tool | Answers |
|---|---|
| `usage_limits` | How much have I used, and when does it reset? Will it last? What is blocked, and until when? Which plan and credits do I have? Why is that missing? |
| `token_usage` | How many tokens did I use, by model, project, session, or limit window? |

| Argument | Values |
|---|---|
| `harness` | `claude-code`, `codex`, `droid`, `antigravity`, or `all`. Defaults to the agent calling. |
| `profile` | One of the agent's [accounts](#multiple-accounts). Not with `all`. |
| `period` | For `token_usage`: `5h`, `24h`, `7d`, or `30d`. Defaults to `24h`. |
| `by` | For `token_usage`: `model`, `project`, `session`, or `window`. Without it, totals. |

Results are JSON. An argument or a value to11y doesn't know is refused, with
the ones it does.

In `usage_limits`:

- `blocked` lists the models that can't be used, the limit that blocks them
  (`by`), and when that ends (`until` and `for`). It is empty when nothing is
  blocked, and `"unknown"` when the provider sent no limits to tell by, as in
  the command `rate_limit_status`. A window that has quota left but waits for
  an exhausted one is `not_exhausted`, and can be used again when that one
  resets.
- `credits` is there even when credits are off. `"enabled": "unknown"` means
  the provider didn't say whether they are on.
- A window forecast to run out has `runs_out_at` and `runs_out_in`. One that
  has just started has `"forecast": "too_early"`.
- With `all`, each row says less. `windows` has only the tightest limit of
  each scope that isn't blocked, and limits forecast to run out. `resets`,
  `runs_out`, and `until` each hold a date and the time left, such as
  `2026-11-30T09:59:59Z, 6d 19h from now`. Credits that are off with none
  left are `"off"`, and a plan the provider didn't report is left out.

In `token_usage`, tokens are split into input, cache, and output for one
agent. With `all`, only the totals without `by` are split, and every other
row has just its total. Of many models or projects, one agent's result lists
the 5 largest, and a row of `all` up to 3. The rest are one row, such as
`4 others`.

A session and a limit window have their own span. A
`period` sent with them changes nothing, and `period` in the result says so.
With `all`, `session` gives the session of each agent, and `note` says which
row is the one asking. Codex names its session in each call, and one with no
log, as with `--ephemeral`, is `no_session`. Droid and Antigravity don't tell
to11y their session, so it takes their latest. It guesses for a Codex from
before 0.123 too, and `matched_by` says so. Droid keeps one total for a
session, so there `tokens` isn't split by model, and `selected_model` is only
the one selected.

Without logs, a limit window has no `tokens`, and the result has
`"unavailable": "no_logs"` next to `windows`. With `all`, only the limit
windows that are running are listed, and one that no model in the logs matched
has `"tokens": "unknown"`.

## Command line

The command line has a command for each question:

| Command | Answers |
|---|---|
| `usage_limits` | How much of my subscription have I used? |
| `usage_pace` | Am I using quota too fast? |
| `usage_forecast` | Will I run out before the reset, and when? |
| `usage_reset_times` | When do my limits reset? |
| `usage_remaining_quota` | How much is left, and which limit is tightest? |
| `rate_limit_status` | Am I blocked right now, and until when? |
| `usage_extra_credits` | Do I have overage or credits? |
| `subscription_plan` | Which plan am I on? |
| `usage_limits_all_harnesses` | Which coding agent has headroom left? |
| `usage_login_status` | Why is usage data missing or stale? |
| `token_usage_session` | How many tokens has this session used? |
| `token_usage_recent` | How many tokens did I use lately? |
| `token_usage_by_model` | Which models used the most tokens? |
| `token_usage_by_project` | Which projects used the most tokens? |
| `token_usage_limit_windows` | How many tokens went into each current limit window? |
| `token_usage_all_harnesses` | How many tokens did each coding agent use? |
| `token_usage_sources` | Why are token counts missing? |

```sh
to11y usage_limits --harness claude-code
to11y usage_limits --harness claude-code --profile work
to11y token_usage_recent --harness codex --period 7d --pretty
```

Run `to11y tools` to list the commands, and `to11y --help` for options and
exit codes.

## Multiple accounts

to11y can report more than one account per harness:

- Set `TO11Y_PROFILES` to comma-separated `<harness>:<label>=<path>` entries,
  such as `claude-code:work=/home/u/.claude-work,codex:alt=/home/u/.codex-alt`.
  Labels are 1 to 32 lowercase letters, digits, `-`, or `_`, starting with a
  letter or digit, and not `default`.
- T3 Code Antigravity provider folders under
  `~/.t3/userdata/providers/antigravity/` are discovered automatically with
  opaque `t3-<6hex>` labels. An explicit `TO11Y_PROFILES` entry for the same
  folder replaces the auto-discovered label.
- Pass `profile` (or `--profile NAME` on the command line) to select one
  account. Without it, to11y uses the active directory for the harness.
- `all`, and the `*_all_harnesses` commands, include one row per profile.
  Results carry a `profile` field only when a harness has more than one
  profile or uses a non-default one. An MCP result about one of several also
  lists the `other_profiles`.

## Stale results

When to11y can't check a harness but has an older reading, the limits and
the tokens by limit window are still answered, and the result says so. Read
`stale` first:

- Without `stale`, the result is current.
- With `stale`, the top level holds only `harness`, `profile` and
  `other_profiles` (when applicable), `stale`, and what is below. The values
  from the older reading are under `last_known`, with their `age`, so none of
  them passes for a current one. Times to come are still counted from now.
- What is blocked can't be known. The MCP tool `usage_limits` gives
  `"blocked": "unknown"`. The command `rate_limit_status` does too, with
  `"blocked": null` for each scope, and `usage_limits_all_harnesses` gives
  the scopes of each stale harness that way.
- With `all`, each harness has its own `stale` and `last_known`. In the MCP
  tools, `stale` then has only the `reason`, which `stale_reasons` explains
  once for all of them, and `resets_passed` and `local_activity_since` only
  when some resets have passed or there was activity. The reasons
  `unsupported` and `failed` keep a `message` in their row.
- `stale` adds `resets_passed` (`"none"`, `"some"`, or `"all"`) when the
  older reading had windows with reset times, and `local_activity_since`
  (`true` or `false`) when the profile has readable local logs. Local logs
  cover only this machine's profile, not other devices or web usage.
- Inside `last_known`, windows and scopes whose reset has passed carry
  `"reset_passed": true`, and exhausted ones whose reset is still ahead
  carry `depleted_until` as an RFC 3339 timestamp.
- The command line exits 3.

`stale.reason` says why the check failed:

| Reason | Meaning |
|---|---|
| `sign_in_expired` | The sign-in expired. Using the agent renews it. |
| `sign_in_refused` | Refused, or `agy` couldn't renew it. Sign in again. |
| `keyring_locked`, `keyring_missing` | The keyring can't be read. |
| `not_installed`, `not_signed_in` | The agent or its sign-in is gone. |
| `unsupported` | The account has no limits to11y can read. |
| `failed` | Anything else, such as a network error. |

`stale.message` is a sentence to pass on to the user.

## Privacy and caching

to11y uses each agent's existing sign-in and local logs, follows
`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `FACTORY_HOME`, and `GEMINI_HOME`, and
calls each provider's usage endpoint. The endpoints are undocumented and can
change without notice.

to11y never refreshes or writes a sign-in, with one exception: when the
default Antigravity token has expired, it runs `agy -p /usage`, which renews
it. For an isolated `GEMINI_HOME` profile, plain `agy` ignores `GEMINI_HOME`,
so to11y skips renewal and reports `sign_in_expired` or `sign_in_refused`. It
never unlocks the keyring, so it never shows a prompt.

On macOS, Claude Code, Antigravity, and Droid keep their sign-ins in the
Keychain. to11y reads them by running `/usr/bin/security`, the program those
agents store them with, so the read needs no approval. First it asks macOS
whether the login keychain is unlocked and whether the session can show a
dialog, which reads no item. On a locked keychain it doesn't run `security`,
which would ask to unlock, and reports `keyring_locked`. Over SSH the
Keychain is always locked and no dialog can show, and Antigravity signs in
from its token file there, so to11y reads that file when there is one. Antigravity keeps one
Keychain item for the whole Mac, so every Antigravity profile there is the
same account. A Claude Code profile with its own `CLAUDE_CONFIG_DIR` has its
own item, and to11y reads only that one.

No token, email, account id, session id, file path, or message text appears
in results, logs, or the cache. The last reading of each account is cached in
`~/.cache/to11y/` (with a hashed suffix for non-default profiles) and reused
for a minute, or 5 minutes for Claude Code.

## Budgets

| Metric | Budget | Measured |
|---|---|---|
| Tokens in the tool definitions, or in any one result | 500 | 300 in the definitions, up to 472 in a result |
| Time for any answer, up to 7 days of logs | 500 ms | 298 ms for 3.3 GiB |
| Binary | 5 MB | 4.2 MB |
| Memory when idle | 10 MB | 3.8 MB |
| Peak memory | 64 MB | 43 MB for 30 days, 10.6 GiB |

Bold is over budget. Measured on x86-64 Linux with the musl build. The time
is for logs in the page cache, and leaves out waiting for providers and for
`agy`. Memory when idle is after `usage_limits` for `all`, with connections to
providers. A build from `cargo install`, which uses glibc, peaks at 51 MB for
the same 30 days.

Tokens are counted with `o200k_base` on the committed fixtures, which have
four agents with one account each, and with logs of 12 more models and
projects for each agent. A test holds the definitions and each result to 1,500
bytes, about 500 tokens. More accounts still make a result for `all` longer:
`usage_limits` took 701 tokens for six accounts, three of them stale.

`just eval-tools` asks Claude Haiku the questions a person would, over MCP
and on fixtures, and grades the answers. Name two debug builds to compare
them.

## License

MIT
