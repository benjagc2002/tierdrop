# tierdrop

**Run several coding agents on several tasks at once, free tiers first.** When an agent runs out
of quota, hangs or its CLI breaks, the task drops to the next tier and carries on. No proxy:
tierdrop drives the official CLIs (Claude Code, Codex, OpenCode, Antigravity) with your own login.

![tierdrop running three tasks: OpenCode fails, every task falls back to Antigravity and finishes](docs/demo.gif)

*A real, unedited run, sped up 1.4×. OpenCode's login had expired: tierdrop marked it broken after
two identical fast failures, moved all three tasks to the next tier, and each task finished on its own branch.*

## Why

If you pay for one or two AI coding plans, you hit quota walls in the middle of a task. The usual fix
is manual: notice it stopped, copy the context, open another agent. Running agents unattended
makes it worse. In my own setup, before writing this:

- an agent that had silently run out of quota sat **554 minutes** before anyone noticed;
- a CLI update that changed its flags failed **24 turns in a row** with the same error.

tierdrop notices both within seconds and moves the work, with what was already done, to the next tier.

## Quickstart

```sh
cargo install --git https://github.com/benjagc2002/tierdrop tierdrop
tierdrop doctor                       # which agent CLIs are installed
cd your-repo
tierdrop run --ladder opencode,antigravity,claude \
  "add input validation to the signup form" \
  "write tests for utils/date.ts"
tierdrop report                       # what failed, how fast, what it cost
```

Each task runs in its own git worktree on a new branch `tierdrop/<task>`. When it finishes, the
agent's changes are committed on that branch and the worktree is removed. Your checkout is never touched.

## The ladder

Put the providers in the order you want to spend them, in `tierdrop.toml` at the repo root:

```toml
ladder = ["opencode", "antigravity", "codex", "claude"]   # free first, pay-per-use last
hang_after_secs = 600     # no output for this long = hung (default 600)
fast_fail_secs = 15       # failures faster than this count toward "broken" (default 15)

[budget]                  # optional daily cap across all runs
daily_usd = 5.0
on_exceed = "stop"        # or "warn"
```

`--ladder` overrides the file. Every task starts at the first rung that is still usable and moves
down when that rung stops being usable:

| What happened | How it is detected | What tierdrop does |
|---|---|---|
| **Quota exhausted** | the CLI's own quota/rate-limit message on stdout or stderr | skip that provider until its reset time (or for the rest of the run) and continue on the next |
| **Hung** | no output at all for `hang_after_secs` | kill the agent's whole process group, continue on the next |
| **Broken CLI** | the same error, under `fast_fail_secs`, twice in a row | mark the provider broken for every task in the run, continue on the next |
| **The task itself failed** | a slow failure | stop and report it (another agent would not fix a bad prompt) |
| **Over budget** | daily spend ≥ `daily_usd` | `stop`: no new attempts. `warn`: carry on |

The provider state is shared by all tasks in the run: once one task finds OpenCode broken, the others skip it too.

When a task moves down, the next agent works in the **same worktree** and gets the last agent's final
message and the list of files it touched, so it continues instead of starting over.

## Why not a proxy?

API routers (9Router, OmniRoute and similar) run a local server between your tools and the model
APIs and route requests there. tierdrop works one level up, on the agent process:

| | API proxy | tierdrop |
|---|---|---|
| How it talks to the model | sends requests to the API on your behalf | runs the vendor's official CLI with your login |
| Subscription plans | often means reusing plan credentials outside the official client | the official client, used as intended |
| Sees a hung or silent agent | no, it only sees requests | yes, it watches the process |
| Sees what changed | no | yes, every task gets its own git branch |
| Agent features (tools, edits, MCP) | whatever the proxied client does | everything the CLI does, unchanged |

## Report

```text
$ tierdrop report --since 7d
runs: 1  tasks: 3  attempts: 8  fallbacks: 3  cost: -

provider     attempts  done failed quota  hung success     p50     p95 first_out max_sil      cost
opencode            5     0      5     0     0      0%    3.0s    3.4s      2.1s    2.5s         -
antigravity         3     3      0     0     0    100%   21.7s   32.1s      3.7s   10.6s         -

top errors:
  opencode (4): xAI token refresh failed (400): {"error":"invalid_grant", ...}
```

Every attempt is appended as one JSON line to `~/.local/state/tierdrop/attempts.ndjson`
(`$XDG_STATE_HOME` and `TIERDROP_STATE_DIR` are respected), so you can also query it with `jq`.
`--json` prints the aggregate. Subscription plans don't report a price, so their cost shows as `-`.

## Supported agents

| Provider | Binary | Mode tierdrop runs it in |
|---|---|---|
| `claude` | `claude` | `-p --output-format stream-json`, `--permission-mode bypassPermissions` **with** `git push`, `git reset --hard`, `rm -rf`, `pkill` and `killall` disallowed |
| `codex` | `codex` | `exec --json -s workspace-write` (writes limited to the worktree) |
| `opencode` | `opencode` | `run --format json` |
| `antigravity` | `agy` | `--output-format stream-json --mode accept-edits` |
| `gemini` | `gemini` | not yet: `doctor` finds it, `run` skips that rung |

**Read this before running agents unattended:** tierdrop runs agents without asking for permission,
because nobody is there to answer. Each one works in its own worktree, but it can still run commands on
your machine. Use it on repos and machines where that is acceptable.

`tierdrop doctor --versions` prints the installed version of each CLI. These CLIs change often. Each
adapter is tested against real recorded output (`crates/tierdrop-core/tests/fixtures/`), so a format
change shows up as a failing test instead of a silent misread.

## Commands

```text
tierdrop run <PROMPT>... [--repo DIR] [--config FILE] [--ladder a,b,c] [--jobs N]
                         [--daily-budget USD] [--in-place] [--keep-worktrees]
tierdrop report [--since 30m|12h|7d] [--json]
tierdrop doctor [--versions]
```

`run` exits 0 when every task finished and 1 otherwise. A summary table goes to stdout and live
progress to stderr.

## Known limits

- macOS and Linux only (process groups, `kill(-pgid)`).
- OpenCode keeps a local SQLite database, and several instances at once can fail with
  `database is locked`. tierdrop treats that like any other fast failure.
- The handoff is a summary, not the previous agent's full transcript: no CLI can resume another vendor's session.
- No merge step. Review and merge the `tierdrop/*` branches yourself.

## How it works

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). In short: one adapter per CLI turns its JSON stream
into a small event vocabulary, a watchdog turns events and silences into a verdict, and the
ladder + health + budget decide what runs next.

```sh
cargo test        # ~140 tests: real CLI fixtures + fake CLIs that simulate quota, hangs and breakage
```

## License

MIT
