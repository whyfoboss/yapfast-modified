# GEMINI.md — Antigravity Guide for Yapfast

Companion to `AGENTS.md` and `CLAUDE.md` (read both first; `AGENTS.md` governs
repository architecture and core rules). This file defines Antigravity-specific
skills, MCP routing, token/quota discipline, Windows/WSL host workflows, and
reporting standards for `yapfast-upstream-041`.

## Language & Reporting

- **Talk to the user in Russian** unless they switch languages.
- **Write all repository files, code comments, docs, and commit messages in English.**
- Keep answers concise and structured in GitHub-flavored Markdown.
- Link every referenced file or line range with clickable forward-slash URLs:
  `[file.rs](file:///c:/Dev/yapfast-upstream-041/path/to/file.rs#L10-L20)`.
- End every implementation task with three clear sections in Russian:
  1. **Что изменено** — concise list of changed files and behaviors.
  2. **Что проверено** — exact commands run and observed results.
  3. **UNVERIFIED** — anything not run or requiring live GUI / real account verification.
- Never claim a command, build, or test passed without running it and observing
  the output.
- Never commit, amend, push, or publish a release unless the user explicitly asks.

## Token & Quota Efficiency (Always Active)

Every tool turn resends the conversation history; keep context lean so quota
lasts across multi-block work:

- **Use `rtk` for verbose CLI commands:** `rtk` (`rtk-ai/rtk`) is installed on
  both Windows (`rtk`) and WSL (`~/.local/bin/rtk`). Prefer `rtk cargo ...`,
  `rtk git status/diff/log ...`, and filtered output over raw multi-hundred-line
  terminal dumps. Never paste raw compiler/test walls into chat.
- **Never read monolithic files whole:** `ui/yapfast.slint` (5k+ lines),
  `crates/yapfast-core/src/application.rs` (5.4k+ lines), `src/ui/refresh.rs`,
  and `src/ui/tests.rs` (19k+ lines) must be located first via `rust-analyzer`
  MCP or targeted `Select-String`/`grep`, then read in focused 80–200 line ranges.
- **Batch every turn:** Issue all independent reads, searches, and edits in
  parallel; never do one tiny lookup per turn and never re-read unchanged files.
- **Offload broad codebase exploration:** When a task needs reading 8+ unfamiliar
  files just to trace a flow, delegate the survey to a `research` subagent with
  `Model: "flash"` so intermediate reads do not bloat the main conversation.
- **Compact between blocks:** After finishing a major tested block in a long
  session, summarize cleanly and remind the user they can run `/compact`.

## Skills & MCP Routing

Use installed tools intentionally instead of guessing APIs or brute-forcing:

| Task | Tool / Skill / MCP | How to use |
| :--- | :--- | :--- |
| `.slint` UI markup, layouts, overlays, animations, theming, Rust interop | `slint` skill (`C:\Users\whyfo\.gemini\config\skills\slint\SKILL.md`) | Read `SKILL.md` and only the matching `guidance/reference/*.md` file **before** editing `.slint` to avoid extra 2–4 min UI recompiles. |
| Rust architecture, allocations, RAM/CPU perf, `unsafe` soundness | `rust-best-practices` skill (`C:\Users\whyfo\.gemini\config\skills\rust-best-practices\SKILL.md`) | Read only the relevant `references/*.md` (`allocation.md`, `performance.md`, `ownership.md`, `unsafe.md`, `errors.md`) for hot paths, FFI/Win32 `unsafe`, and RAM optimization. |
| Non-trivial bugs, regressions, flaky UI/state behavior | `systematic-debugging` skill (`C:\Users\whyfo\.gemini\config\skills\systematic-debugging\SKILL.md`) | Trace the root cause with evidence before patching; never stack speculative fixes or trigger blind `.slint` rebuilds. |
| Keeping diffs minimal, avoiding bloat / over-engineering | `ponytail` skill (`C:\Users\whyfo\.gemini\config\skills\ponytail\SKILL.md`) | Default to `full` (or `lite`): reuse existing Yapfast helpers/layers, pick the smallest complete change, skip unrequested abstractions. |
| Rust symbol lookup, references, hover types, diagnostics, safe renames | `rust-analyzer` MCP (`rust_analyzer_*`) | Prefer `rust_analyzer_definition`, `rust_analyzer_references`, `rust_analyzer_hover`, `rust_analyzer_symbols`, `rust_analyzer_diagnostics`, and `rust_analyzer_rename` over text grep. Call `rust_analyzer_set_workspace` with `c:\Dev\yapfast-upstream-041` if CWD differs. `checkOnSave=false` is intentional to save RAM. |
| Crate & library APIs (`slint 1.19`, `tokio`, `image`, `skia-safe`, `windows-sys`) | `context7` MCP (`context7-mcp` skill) | Verify exact signatures and feature flags against version-specific docs instead of guessing. |
| UI/UX design, themes, contrast, spacing, custom controls | `ui-ux-pro-max`, `unslop` (and `mobbin` MCP if enabled) | Adapt principles to native Slint (no web-only idioms). Read Mobbin `best-practices` and `search` skills before calling Mobbin MCP tools. |
| Final local code review & security checks | manual self-review (or `qodo-review` / `sonar-analyze` only if requested) | Do not waste turns on Qodo/SonarQube unless explicitly asked; run one fast manual `git diff` sanity check and move on. |

## Windows Host & Fork Workflows

- **Native Windows Cargo ONLY (default for ALL Yapfast tasks):**
  - Build, check, clippy, and test **natively on Windows** — **NEVER** run Linux/WSL
    Cargo builds (`nix develop`, `scripts/check`, `scripts/test-fake-discord`, Linux
    `cargo build`/`cargo test`/`cargo clippy`) or WSL `Xvfb` unless the user
    explicitly asks for Linux/WSL verification. Compiling under WSL over `/mnt/c/`
    rebuilds `webrtc-sys`/`slint`/`yapfast-ui` from scratch and wastes 10–25+ minutes.
  - `skia-safe = "=0.157.0"` is pinned with `no-compile`. Always export the local
    prepared Skia archive first in PowerShell (use **two** slashes `file://C:/...`,
    never `file:///C:/...` which fails with Windows `os error 123`):
    ```powershell
    $env:SKIA_BINARIES_URL = "file://C:/Dev/yapfast/.local/windows/skia-static-production/prepared/skia-binaries-30669978c3f39a73e8a7-x86_64-pc-windows-msvc-d3d-ganesh-gl-jpegd-jpege-pdf-static.tar.gz"
    ```
- **WSL is for `git` only:**
  - `git` is not in Windows `PATH`; run git inside WSL (`/usr/bin/git`, or
    `~/.local/bin/rtk git ...` for compact status/diff/log).
  - `.git/objects/info/alternates` points to `C:/Dev/yapfast/.git/objects`, so
    WSL git commands in `/mnt/c/Dev/yapfast-upstream-041` need:
    `export GIT_ALTERNATE_OBJECT_DIRECTORIES=/mnt/c/Dev/yapfast/.git/objects`
    and `git -c safe.directory='*'`.
  - When running multi-line bash via `wsl.exe`, write an LF-only UTF-8 (no BOM)
    temp script rather than piping PowerShell here-strings directly.
- **Fast-path Verification & Build Discipline (Default for ALL Windows/Discord tasks):**
  - **Batch all `.slint` edits into ONE pass** before building `yapfast-ui`; never iterate with multiple UI rebuild cycles (`yapfast-ui` takes 3–4 min each time).
  - **During iteration (Windows native):** check with `cargo check -p <crate>` and single-module tests (`cargo test --profile fast -p <crate> <short_filter>`). Zero full-workspace checks mid-task.
  - **Skip Linux/WSL builds and `Xvfb` completely by default:** Never build Linux targets or spin up WSL `Xvfb` for UI checks unless explicitly requested. Verify natively via `--smoke-test` + targeted Windows unit tests, and let the user inspect the live Windows `yapfast.exe` (never pop up GUI windows over the user's desktop without asking).
  - **Skip Matrix completely by default:** Never run `--matrix`, `clippy-matrix`, `test-matrix`, `clippy-matrix-only`, `clippy-headless`, or `smoke-headless` unless `crates/yapfast-matrix/` was modified or the user explicitly requests Matrix checks.
  - **Never throttle the whole workspace:** Do NOT set global `CARGO_BUILD_JOBS=1` or `CARGO_INCREMENTAL=0`.
  - **Scope `scripts/test-fake-discord` strictly:** Only run it if the user explicitly requests fake-Discord integration tests (it runs inside WSL/Linux). Otherwise test `yapfast-discord` changes natively on Windows via `cargo test --profile fast -p yapfast-discord <filter>`.
  - **Scope Go Live / `ffmpeg` regressions (`stream_resilience`, `hevc`, `h264`, `av1`):** Run natively on Windows only when video/Go Live streaming, decoders, or memory/cache-trim paths were touched.
  - **Single native Windows release build:** End with Windows `cargo fmt --all -- --check` + targeted `clippy`/tests, and when producing `yapfast.exe`, build **only** `cargo build --locked --profile release --bin yapfast` + `.\target\release\yapfast.exe --smoke-test` (do NOT also compile Linux binaries, `--profile measure`, or `--profile fast` app binaries unless benchmarks were requested).
- **Start Menu & Packaging (only when explicitly requested):**
  - Copy `yapfast.exe` to a dedicated `target\*-candidate\` directory before
    pointing `C:\Users\whyfo\AppData\Roaming\Microsoft\Windows\Start Menu\Programs\Yapfast.lnk`
    to it, so running Yapfast never locks `target\release\yapfast.exe`.
  - Local Inno Setup compiler: `c:\Dev\yapfast-upstream-041\.local\inno-setup\ISCC.exe`.
  - Fork GitHub remote: `github` -> `https://github.com/whyfoboss/yapfast-modified.git`.

## Execution Discipline & Performance Guardrails

- **One Rust compile at a time:** `yapfast-ui` and final linking are heavy;
  never overlap `cargo build` / `cargo test` jobs.
- **Keep layers strict:** UI (`.slint` / `src/ui/`) never performs HTTP;
  services return data; `yapfast-core` owns state, permissions, and effects;
  `src/ui/refresh.rs` maps existing state to widgets without heavy allocations.
- **Memory & CPU first:** Avoid per-frame heap allocations, unnecessary `Vec`
  clones, unbounded caches, or always-running Slint timers when idle. Prefer
  scalar Slint globals for themes/styles and `Arc`/borrowing in Rust state.
- **Large multi-block tasks:**
  - Track progress with `update_steps` and work strictly block-by-block.
  - Compile/test only touched crates while iterating; reserve one final scoped
    verification + release build for the end of the task.
  - Do one fast manual diff review and update docs only when architecture or
    user-facing workflows actually changed (skip doc churn on minor fixes).
- **Secrets & safety:** Never log tokens, cookies, or message contents. Never
  run against real Discord accounts/tokens; use `testing/fake_discord.ts`,
  `--preview`, or `--smoke-test`.
