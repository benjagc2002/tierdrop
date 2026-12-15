# tierdrop

Run Claude Code, Codex, Gemini and OpenCode on many tasks at once — free tiers
first, automatic fallback when a quota runs out or an agent hangs, a real cost
report at the end. No proxy: it drives the official CLIs with your own login.

> **Status: pre-alpha.** The workspace, core types and CLI skeleton exist;
> `run` and `report` are not implemented yet. `doctor` works.

## Build

Requires a stable Rust toolchain.

```sh
cargo build --release
./target/release/tierdrop doctor   # which provider CLIs are on PATH
cargo test
```

## Layout

- `crates/tierdrop-core` — provider, task, event and adapter types
- `crates/tierdrop` — the CLI (`run`, `doctor`, `report`)
- `tests/fake-clis` — scripts that simulate success, quota exhaustion and hangs
- `docs/design/DESIGN.md` — design and plan

## License

MIT
