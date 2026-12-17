# Architecture

tierdrop is two crates: `tierdrop-core` (everything that decides and supervises) and `tierdrop`
(the clap CLI that wires it up and prints). The core takes time as an argument wherever it can, so
most of its logic is pure and is tested without spawning anything.

```
tierdrop run "a" "b" "c"
   │
   ▼
runner ── one worker thread per job (std::thread::scope, no async runtime)
   │       for each task: worktree::create → Fallback::run → commit_all → worktree::remove
   ▼
fallback ── walks the ladder for one task
   │   ┌───────────────────── Mutex<Shared> (never held while an agent runs) ──────────────┐
   │   │ LadderState: exhausted until / broken      Health: fast-failure signatures       │
   │   │ Ledger: today's spend                                                            │
   │   └──────────────────────────────────────────────────────────────────────────────────┘
   ▼
attempt ── spawns ONE agent process and supervises it
   │   stdout/stderr reader threads → channel → Adapter::parse → Event → Watchdog → Verdict
   ▼
adapters/{claude,codex,opencode,antigravity}.rs ── the only code that knows a CLI's format
```

## The event contract

Every CLI speaks a different JSON stream. Adapters translate it into one small vocabulary
(`event.rs`): `Session`, `TextDelta`, `Message`, `ToolStart`, `ToolEnd`, `Usage`,
`QuotaExhausted`, `TurnEnd`, plus `Hang`, which only the supervisor emits. Nothing above the
adapters knows which CLI produced an event.

The adapter trait is deliberately small:

```rust
trait Adapter {
    fn provider(&self) -> Provider;
    fn probe(&self) -> Probe;                                   // doctor, no network
    fn command(&self, task: &Task, resume: Option<&Handoff>) -> Command;
    fn parse(&mut self, stdout_line: &str) -> Vec<Event>;       // never panics on unknown input
    fn parse_stderr(&mut self, line: &str) -> Vec<Event>;       // some CLIs only report quota here
    fn on_exit(&mut self, code: Option<i32>, stderr_tail: &str) -> Vec<Event>;
}
```

`on_exit` exists because CLIs often die without closing their turn. The shared
`close_on_exit` helper turns the exit code and the stderr tail into a `TurnEnd`, plus
`QuotaExhausted` when the tail matches a quota phrase. Adding a CLI means one file that
implements this trait, plus recorded fixtures.

**Fixtures are real output, never invented JSON.** `scripts/sanitize-fixture.py` strips
usernames, temp paths and the local tool inventory before a recording is committed. A CLI that
changes its format breaks a test instead of being misread at runtime.

## Supervising one attempt (`attempt.rs`)

- The agent runs in **its own process group**. A hung agent is killed with `kill(-pgid, SIGKILL)`:
  agents spawn shells, language servers and test runners, and killing only the parent leaves
  them running and holding the pipes open.
- Two reader threads forward lines over a channel. The main loop waits with a 200 ms timeout, so
  silence is measured even when nothing arrives.
- Stderr lines lose their terminal escape codes before parsing (some CLIs color stderr even when
  it is a pipe).
- When the agent process has exited but a grandchild still holds a pipe, the loop stops draining
  at once instead of waiting out the hang timeout. A fake CLI reproduces that case in the tests.
- Each attempt records its duration, time to first output, longest silence and tool count. Those
  are the numbers `report` aggregates.

## Deciding (`watchdog.rs`, `health.rs`, `ladder.rs`, `budget.rs`)

| Module | Input | Output |
|---|---|---|
| `Watchdog` | events and the current time | `Done`, `Failed{error, duration}`, `Quota{resets_at}` or `Hung` |
| `Health` | verdicts per provider | "broken" once the same error, faster than `fast_fail`, repeats N times (default 2) |
| `LadderState` | quota resets and broken marks | whether a provider can be used at time *t* |
| `Ladder` | the ordered rungs and the state | the first usable rung |
| `Budget` + `Ledger` | today's spend (UTC day, persisted as JSON) | `Ok`, `Warn` or `Stop` |

An error's signature is its first line, lowercased, with digits removed, so that
`request 8231 failed` and `request 8232 failed` count as the same failure.

A **slow** failure is not treated as a provider problem: an agent that worked for five minutes and
then failed probably met a hard task, and a different agent is unlikely to do better on the same
prompt. tierdrop reports it and does not fall back.

## Falling back (`fallback.rs`)

```
loop (at most 2 × rungs attempts):
  budget says Stop?          → stop: Budget
  ladder.pick(state, now)    → none? stop: LadderExhausted
  run_attempt(adapter.command(task, handoff))
  Done    → finished
  Quota   → mark exhausted until reset
  Hung    → mark exhausted for this run
  Failed  → health.record; broken? mark broken.  fast → loop again;  slow → finished (failed)
  handoff = last agent message + files changed in the worktree
```

The shared state sits behind one `Mutex`, locked only for these decisions and never while an
agent runs, so parallel tasks share what they learn about providers without waiting on each other.

## Worktrees (`worktree.rs`)

Worktrees live in `<git-common-dir>/tierdrop-worktrees/<task-id>`, **inside `.git`**, so they never
show up in `git status` or in editors. Branches are `tierdrop/<slug>-<n>`. A re-run gets `-2`, `-3`
and so on, never touching an existing branch. Everything goes through the `git` CLI, so tierdrop
behaves exactly like the user's own git, hooks and config included. Creating and removing worktrees
is serialized (git's own metadata is not safe to change concurrently). Running the agents is not.

## Telemetry (`telemetry.rs`, `report.rs`)

One JSON object per attempt, appended to `attempts.ndjson` with one `write_all` per line, so
concurrent tierdrop processes don't interleave. `report` is a pure function of those lines:
per-provider counts, nearest-rank p50/p95, top error signatures, and how many tasks needed more
than one provider.

## Testing strategy

- **Adapters**: real recorded output per CLI (successful turn, quota, invalid model, old flags).
- **Decisions**: plain unit tests with explicit timestamps.
- **Supervision and fallback**: shell scripts in `tests/fake-clis/` that succeed, run out of quota,
  hang, break, go slow, write files, or leave an orphan holding stdout. They run for real, so the
  process-group kill and the pipe handling are exercised, not mocked.
- **Runner**: three parallel tasks in real worktrees of a temporary repo, checking branches,
  commits, cleanup and a clean main checkout.
- The hang and orphan-pipe protections were removed on purpose to confirm their tests catch it
  (without the process-group kill, the hang test never finishes).
