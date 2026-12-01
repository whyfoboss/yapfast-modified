# AGENTS.md

This file is for AI agents working in this repository. It takes precedence
over automatically loaded instructions (read together with `GEMINI.md` for
Antigravity speed/host rules). Treat `CLAUDE.md` as reference: consult only
relevant sections instead of re-reading everything upfront.

## What this is

Yapfast is a native, GPU-rendered Discord and Matrix client written in Rust,
with its interface in Slint. One process handles chat, voice, video, screen
sharing, friends, servers, search and local settings. Memory use is a product
goal, not an afterthought.

- Default build features: `desktop`, `discord`; Matrix is optional.
- UI: `ui/*.slint`, compiled by `crates/yapfast-ui/build.rs` from
  `ui/yapfast.slint`.
- Rust UI: `src/ui.rs`, `src/ui/`.
- Core state/actions: `crates/yapfast-core/src/application.rs`.
- Discord service: `crates/yapfast-discord/src/`.
- Matrix: `crates/yapfast-matrix/` (UNVERIFIED on this host).
- Tests and fake service: `testing/fake_discord.ts`,
  `crates/yapfast-discord/tests/`, `scripts/test-fake-discord`.
- Fork notes: `docs/fork/CODEMAP.md`, `docs/fork/ROADMAP.md`.

Talk to the user in Russian unless they switch. Write repository files,
comments, docs and commit messages in English.

## Read only what the task needs

Skip broad upfront doc reads when target files are already known; open only the
single doc matching an unfamiliar subsystem:

- `docs/architecture.md` — layers and how a UI change flows.
- `docs/building.md` — shells, dependencies, media libraries, logging.
- `docs/discord/README.md` / `docs/discord/adding-a-feature.md` and the one
  matching area doc (`people.md`, `messages.md`, `server-settings.md`,
  `servers.md`, `go-live.md`, `docs/voice.md`, `docs/themes.md`,
  `docs/chat-ui.md`) only when changing unfamiliar Discord behaviour.
- `docs/fork/CODEMAP.md` — fast symbol/path lookup for the 13 fork areas.

## Verified commands (this host, 2026-11-09)

Run cargo only in the dev shell, with the `fast` profile:

```sh
nix develop path:./nix --command cargo build --profile fast
nix develop path:./nix --command cargo test --profile fast -p yapfast-core history
```

- `scripts/check --fast` — fmt, doc links, clippy, tests, build, smoke;
  about 40 s after a Rust edit, 4 min after a `.slint` edit. Run at most once
  at the end of multi-crate Rust changes, never during iteration and not for
  small UI/single-crate edits where `cargo fmt --check`, targeted `clippy`,
  and targeted tests suffice. **Skip `--matrix` and headless Matrix builds by
  default** (only run `--matrix` if `crates/yapfast-matrix/` changed or the
  user explicitly requests Matrix verification).
- `scripts/test-fake-discord [FILTER]` — service tests against
  `testing/fake_discord.ts`. Skip completely unless `crates/yapfast-discord`,
  `discord_text`, or `testing/fake_discord.ts` changed. When those change,
  run **only** the matching filter (`scripts/test-fake-discord <area>`); run
  the full suite (with `ffmpeg`/`ffprobe`) only on broad Discord protocol
  changes or when explicitly requested.
- `scripts/test-stack up` — Matrix/LiveKit stack (UNVERIFIED this session).
- `scripts/ui-session` — private display, input and screenshots. It does not
  start on this WSL2 host (Weston GL "EGL surfaceless" failure; Slint forces
  X11 under WSL). Use the Xvfb recipe in `docs/fork/CODEMAP.md`, or ask the
  user to run a GUI check.
- `nix develop path:./nix --command cargo run --locked -- --preview` — live
  `.slint` preview; works without a logged-in account.
- New worktree: run `scripts/warm-worktree` first; it copies the main
  checkout's build.
- `scripts/check --fast` and `scripts/test-fake-discord` already enter the
  dev shell. Do not nest `nix develop` around them unless adding packages.

Limit memory: one Rust compile at a time. The UI crate needs 6–8 GiB and this
machine has 11 GiB. Never set `CARGO_BUILD_JOBS=1` or `CARGO_INCREMENTAL=0`
globally across the whole workspace — restrict single-job/non-incremental flags
only to `yapfast-ui` if WSL actually hits OOM. Run long jobs detached
(`setsid ... &`) and poll a log. `rg` is not installed outside the dev shell;
use the grep tool or `grep`.

## How a change flows

`ui/*.slint` callback -> `src/ui/callbacks.rs` -> `Action` (or `Command`) ->
`crates/yapfast-core/src/application.rs::dispatch` -> `Effect`/`Command` ->
`crates/yapfast-discord/src/service.rs` -> gateway/HTTP ->
`Event`/`Live` -> `Application::apply` -> `src/ui/refresh.rs` -> Slint models
and properties.

Keep the layers apart. UI code does not do HTTP. The service returns data; the
core owns state, ordering, permissions and effects; refresh only maps existing
state to widgets. Add the fake's route/event in the same change and test the
service against it.

## Rules

- Do not edit `vendor/i-slint-*` unless the task requires it; each edit
  recompiles Slint and the UI crate for 2–3 minutes.
- Do not touch `Cargo.lock` by hand. Do not add a dependency without checking
  whether the repository already has one that fits.
- Do not log tokens, cookies, message contents or other secrets. Discord runs
  only against `testing/fake_discord.ts`; never use a real account/token.
- Do not add comments unless they explain something non-obvious that the code
  cannot. Match the surrounding style.
- Keep every change lean: share data held twice (`Arc`, borrow), make hot
  paths touch only what changed, stream large data. If you find a needless
  copy, fix it or report it with measurements.
- Update docs only when architecture or user-facing behaviour materially
  changes (skip ceremonial doc edits on minor UI/bugfix tweaks).
- Do not commit, amend, push or open a PR unless the user explicitly asks.
  Before committing, inspect `git status`, `git diff` and `git log -10`; stage
  only intended files. If the user has not set `git config user.name` and
  `user.email`, ask for them.
- Never claim a command passed without showing or having observed its output.
  Mark anything you did not run as UNVERIFIED.
- Before the final answer, verify the touched scope with minimal sufficient
  checks (`cargo fmt --check`, targeted `clippy`/tests, plus `--smoke-test` when
  producing a Windows binary), or state why skipped. Do not run `--matrix`,
  duplicate WSL+Windows full test suites, or unrequested `--profile measure`
  benchmarks.

## Working agreement

1. Inspect only the relevant code/docs; skip broad exploration when files are given.
2. Batch all `.slint` edits into a single pass before compiling `yapfast-ui`;
   make the smallest clean change that fits the architecture.
3. Iterate with `cargo check` and targeted module tests (`cargo test --profile fast -p <crate> <filter>`); zero full-workspace runs mid-task.
4. Run one scoped final verification (no `--matrix`, no double-OS full test
   duplication); update docs only when architecture/workflows changed.
5. Report in Russian: what changed, what was verified, what is UNVERIFIED.
