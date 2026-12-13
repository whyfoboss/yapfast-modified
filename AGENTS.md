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
- Matrix: `crates/yapfast-core/src/matrix*.rs` (optional feature, UNVERIFIED on this host).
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

## Verified commands (Windows host default)

**Build and test natively on Windows ONLY by default.** Do NOT run Linux/WSL
Cargo builds (`nix develop`, `scripts/check`, `scripts/test-fake-discord`, Linux
`cargo build`/`cargo test`/`cargo clippy`) or WSL `Xvfb` unless the user
explicitly asks for Linux/WSL verification. Use WSL for `git` only.

Always export the local prepared Skia archive before Windows `cargo` commands
(use two slashes `file://C:/...`):

```powershell
$env:SKIA_BINARIES_URL = "file://C:/Dev/yapfast/.local/windows/skia-static-production/prepared/skia-binaries-30669978c3f39a73e8a7-x86_64-pc-windows-msvc-d3d-ganesh-gl-jpegd-jpege-pdf-static.tar.gz"
cargo check -p yapfast-core
cargo test --profile fast -p yapfast-core history
cargo build --locked --profile release --bin yapfast
.\target\release\yapfast.exe --smoke-test
```

- **Skip `--matrix` and headless Matrix builds by default** (only run `--matrix`
  if `crates/yapfast-matrix/` changed or the user explicitly requests Matrix
  verification).
- **UI verification:** Do NOT build a Linux binary for `Xvfb` and do NOT pop up
  GUI windows over the user's desktop. Rely on Windows `--smoke-test` + targeted
  unit tests and let the user verify the live Windows `yapfast.exe`.
- **Opt-in WSL/Linux commands (ONLY when the user explicitly requests Linux/WSL
  checks or fake-Discord service integration):**
  - `scripts/check --fast` — Linux dev-shell check (skip by default).
  - `scripts/test-fake-discord [FILTER]` — runs `testing/fake_discord.ts` inside
    WSL; skip unless explicitly requested (otherwise run targeted Windows
    `cargo test --profile fast -p yapfast-discord <filter>`).
  - `scripts/test-stack up` — Matrix/LiveKit stack (UNVERIFIED).

Limit memory: one Rust compile at a time. Never set `CARGO_BUILD_JOBS=1` or
`CARGO_INCREMENTAL=0` globally across the whole workspace.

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
- Before the final answer, verify the touched scope natively on Windows with
  minimal sufficient checks (`cargo fmt --check`, targeted `clippy`/tests, plus
  `cargo build --locked --profile release --bin yapfast` + `--smoke-test` when
  producing a Windows binary), or state why skipped. Do not run Linux/WSL Cargo
  builds, `Xvfb`, `--matrix`, or unrequested `--profile measure` benchmarks
  unless explicitly requested.

## Working agreement

1. Inspect only the relevant code/docs; skip broad exploration when files are given.
2. Batch all `.slint` edits into a single pass before compiling `yapfast-ui`;
   make the smallest clean change that fits the architecture.
3. Iterate natively on Windows with `cargo check` and targeted module tests (`cargo test --profile fast -p <crate> <filter>`); zero full-workspace or Linux/WSL runs mid-task.
4. Run one scoped native Windows final verification (no Linux/WSL builds, no `Xvfb`, no `--matrix`); update docs only when architecture/workflows changed.
5. Report in Russian: what changed, what was verified, what is UNVERIFIED.
