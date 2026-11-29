# Resource measurements

## Vesktop 1.6.7 and Yapfast

| | Vesktop memory | Yapfast memory | Vesktop CPU | Yapfast CPU |
| --- | --- | --- | --- | --- |
| Idle | 724 MB | 30 MB (−96%) | 0.11% | 0.015% (−86%) |
| Image-heavy channel | 706 MB | 41 MB (−94%) | 0.17% | 0.008% (−95%) |
| In a call | 888 MB | 44 MB (−95%) | 0.46% | 0.33% (−28%) |
| Sharing your screen¹ | 1,013 MB | 113 MB (−89%) | 2.15% | 1.1% (−48%) |

Vesktop is basically Discord's own app: the same Discord web app, in the same
Electron, with Vencord on top. So its numbers stand in for Discord's.

¹ Sharing a 1920×1080 monitor at 30 frames a second, while in the call.
Yapfast encodes on the graphics card when it has an encoder, here NVENC
sending H264. Encoding on the processor with x264 instead, it takes 126 MB and
2.5%, a little more CPU than Vesktop.

<details>
<summary>How these were measured</summary>

Measured on 25 October 2026, and screen sharing on 27 October, on the same
PC: an AMD Ryzen 9 9900X (12 cores, 24 threads) with 32 GB of RAM and an NVIDIA
RTX 3090 (driver 580), under NixOS with Hyprland, and each app's default
renderer (the GPU for Vesktop, the CPU for Yapfast). Yapfast is the 0.2.0 Linux
release binary, except while sharing a screen: that's main after 0.2.0, which
encodes on the GPU, or with x264 in place of OpenH264, built for Discord alone
and optimized as the release is.

Memory is what Windows' Task Manager counts: each app's own memory across all
its processes, without the program files and fonts it maps from disk. On
Linux, that's the private anonymous memory of every process in the app, plus
Yapfast's window frames, which Yapfast draws itself. While NVENC encodes, the
NVIDIA driver also maps about 21 MB of shared memory into the stream's process,
which this leaves out, as it leaves out other shared memory. CPU counts the
whole processor as 100%. The percentages compare Yapfast with Vesktop.

Vesktop's window was maximized at 1920×1044. Yapfast's was 1920×1080 on the
test display, and 941×1020 while sharing on the desktop.

- Idle: a DM open, a minute or two after starting.
- Image-heavy channel: scrolled up through about a hundred pictures, then back
  down to the newest.
- In a call: measured from the call's third minute to its fifth, with the
  microphone on and a text channel open. Yapfast's memory held steady from
  the second minute to the sixteenth.
- Sharing your screen: the call, live with one monitor, measured from the
  stream's second minute to its third. Yapfast captures and encodes in a
  second process that runs only while the stream is live; it takes about
  73 MB of the 113 MB. The stream starts in H265, which the test server
  accepts, and switches to H264 a second later, when a viewer who decodes only
  H264 starts watching, as one of Discord's clients would.

Vesktop ran on a real account, which has more servers than Yapfast's, once
for each scenario; its call had one friend talking now and then. Yapfast ran
against the local test server (`testing/fake_discord.ts`), five times for each
scenario, which stayed within 1 MB of each other, and twice for screen
sharing; its call had three people talking without pause. Yapfast shared a
real screen on the Hyprland desktop through the screen sharing portal.

The scripts behind these numbers, with their raw samples, are in the private
`2026-10-25-release-summary` folder beside this file. `suite.sh` ran the idle,
image-heavy and call scenarios through `scripts/ui-session`,
`desktop-share/run.sh` ran screen sharing on the real desktop, and `sample.py`
sampled each app's whole process tree once a second.

</details>

## Targets

| Scenario | Ceiling |
| --- | --- |
| Settled idle after the first sync | Under 250 MiB and under 1% of one core |
| Ten-person audio call | Under 400 MiB |
| Inactive window | No continuous rendering |

These are ceilings; aim lower where the numbers allow. Check them on a
machine of about four cores with 8 GB of RAM and integrated graphics, and on
real Windows.

## How to measure

On Windows, `testing/measure_windows_streams.py EXE OUTPUT --capture-window`
uses a generated 1080p window and three 1080p30 Fake Discord streams. Pass
`--packed` for builds with packed I420 stream mappings. The JSON output
reports private working set and private commit for the workers, and mapping
capacity separately. It also records video and audio counters. The preview
window is measured separately from the workers, since this test does not
render the streams in the application. Bun, ffmpeg and Python with Tk are
needed for this local test.

Measure a `measure` build of the release features, not `fast`, which leaves
the Slint interface unoptimized. Use `release` only when the question is the
shipped build's absolute number.

```sh
nix develop path:./nix --command cargo build --locked --profile measure --no-default-features --features desktop,discord --bin yapfast
```

`scripts/ui-session start --discord --profile measure` builds the same and
runs it against `testing/fake_discord.ts` on a private display; `--bin PATH`
runs a build saved outside `target` instead, so two builds can alternate.

Report memory as the table above does: what Windows' Task Manager shows, the
private working set, and on Linux the app's `RssAnon`, plus `VmSwap` when the
host swaps. RSS and PSS also count the mapped code and fonts, and they fall
whenever the kernel reclaims those pages, so they mislead on a busy host.

To compare two builds, use glibc's heap in use, which reclaim doesn't move:
append `stats` to `.local/ui-session/window-control`, and Yapfast writes
glibc's `malloc_stats` to `.local/ui-session/yapfast.log`.

`scripts/measure-process PID --seconds N` samples one process once a second
and prints the mean and peak RSS, mean PSS and CPU, with one core as 100%; it
doesn't read `RssAnon`. For a process's lifetime peak, read `VmHWM` from
`/proc/PID/status`. `testing/measure_tray.py` measures anonymous memory plus
swap and heap in use with #general open, closed to the tray and in a call;
it takes `--bin` for a saved build. The other `testing/measure_*.py` harnesses
and `testing/join_voice.py` cover cameras, scrolling, the network builds and
joining a call.

Alternate the builds over several runs and give the spread between runs of
one build. Keep the hardware, workload, warm-up, window state and memory
metric with every result. Dated records of past measurements are in the
private `records.md` beside this file.

## Windows 11 Skia & Cache Trim (--profile measure, 2026-11-27)

Measured on Windows 11 with `--profile measure` (`target\measure\yapfast.exe`)
using `--preview` and synthetic `testing/fake_discord.ts` (6 servers, 25 DMs,
200 extra messages + 120-message burst, 6 s idle CPU window) across both
`software` and `gpu` renderers before and after bounding Skia caches
(`16 MiB` global / `6 MiB` font / `28 MiB` Ganesh `DirectContext`, 15 s
`ScratchResourcesOnly` deferred cleanup) and core picture budgets (`10/3/4 MiB`,
plus `PREVIEW_CACHE_BYTES = 4 MiB`):

| Scenario | BEFORE PrivWS / WS / PrivBytes (IdleCPU%) | AFTER PrivWS / WS / PrivBytes (IdleCPU%) |
| --- | --- | --- |
| Preview (`software`) | 15.81 / 69.38 / 21.72 MiB (0.499% sys) | 15.02 / 68.44 / 21.11 MiB (0.304% sys) |
| FakeDiscord Sync (`software`) | 30.96 / 99.25 / 38.65 MiB | 30.59 / 99.00 / 38.09 MiB |
| FakeDiscord IdleTrim (`software`) | 31.01 / 99.48 / 38.21 MiB (3.364% sys) | 30.99 / 99.61 / 37.86 MiB (3.255% sys) |
| Preview (`gpu`) | 63.99 / 154.21 / 217.16 MiB (1.324% sys) | 63.39 / 143.81 / 216.41 MiB (1.432% sys) |
| FakeDiscord Sync (`gpu`) | 81.45 / 176.59 / 299.48 MiB | 81.63 / 176.91 / 235.45 MiB |
| FakeDiscord IdleTrim (`gpu`) | 81.48 / 176.81 / 299.39 MiB (5.556% sys) | 81.82 / 177.30 / 235.45 MiB (5.577% sys) |

For paired Windows desktop measurements, keep the renderer, window size, active
channel, animation settings and fixtures the same. Record private working set,
private commit and total working set separately. Open the same chat with
Software, then Direct3D with High-FPS disabled and enabled. Include a second
sample after scrolling and returning to idle. Read the renderer startup log
to rule out a GPU fallback.

On Windows, the default Slint Direct3D device caps WGPU's non-sampler bindings at
65,536. WGPU uses that limit to size the shader-visible descriptor heap at
device creation. Skia continues to manage its drawing resources separately.

## Windows 11 Low-Memory & Idle Audit (--profile measure, 2026-11-29)

Measured on Windows 11 (`1280x760`, `--preview`, isolated `--data-dir`,
`better_animations: false`) across both `--renderer software` (`skia-software`)
and `--renderer gpu` (`skia-direct3d`) on `--profile measure`
(`target\measure\yapfast.exe`), sampling `WorkingSetPrivate` (`PrivWS`), total
working set (`WS`), `PrivateUsage` (`PrivCommit`), and 3 s CPU% (system-wide
and 1-core equivalent). Minimized and maximized-cover occlusion kept
`IsWindowVisible=True` and `WS_EX_TOOLWINDOW=False` (preserving taskbar and
Alt+Tab entries) while firing the 4 s `visibility` low-memory trim and cache
purge:

| Renderer / State | PrivWS / WS / PrivCommit (MiB) | CPU (sys / 1-core) |
| --- | --- | --- |
| BEFORE `software` open idle | 15.09 / 66.70 / 21.10 | 0% |
| BEFORE `gpu` open idle | 63.21 / 141.93 / 191.79 | 16% (1-core) |
| AFTER `software` open idle (8 s) | 16.33 / 68.90 / 22.33 | 0.3% / 4.2% |
| AFTER `software` minimized (+6 s) | 4.33 / 10.73 / 22.18 | 0.0% / 0.0% |
| AFTER `software` restored (+3 s, 45.2 ms call) | 11.55 / 31.07 / 23.72 | 0.5% / 6.2% |
| AFTER `software` occluded (+7 s) | 10.09 / 20.86 / 24.56 | 0.0% / 0.0% |
| AFTER `software` unoccluded (+3 s) | 11.19 / 27.99 / 24.70 | 0.3% / 3.6% |
| AFTER `gpu` open idle (8 s) | 66.16 / 157.80 / 194.24 | 0.0% / 0.0% |
| AFTER `gpu` minimized (+6 s) | 2.80 / 8.79 / 192.98 | 0.0% / 0.0% |
| AFTER `gpu` restored (+3 s, 46.4 ms call) | 14.76 / 40.18 / 195.64 | 1.4% / 16.7% |
| AFTER `gpu` occluded (+7 s) | 12.48 / 28.70 / 196.54 | 0.0% / 0.0% |
| AFTER `gpu` unoccluded (+3 s) | 14.43 / 37.25 / 196.62 | 1.3% / 15.1% |

## Post-Wave 4 & Wave 5 Windows 11 Verification (--profile measure, 2026-11-29)

Measured on Windows 11 (`1120x760`, `--preview`, isolated `--data-dir`,
`better_animations: false`, `OCCLUSION_LOW_MEMORY_POLL_INTERVAL = 5s`) with
`target\measure\yapfast.exe` using `K32GetProcessMemoryInfo` (`PrivWS`, total
`WS`, `PrivCommit`) and `GetProcessTimes` over 3 s windows:

| Renderer / State | PrivWS / WS / PrivCommit (MiB) | CPU (sys / 1-core) |
| --- | --- | --- |
| `software` open idle (8 s) | 16.81 / 72.29 / 22.84 | 0.39% / 4.7% |
| `software` minimized (+6 s) | 3.33 / 8.82 / 18.82 | 0.0% / 0.0% |
| `software` restored (+3 s) | 9.96 / 23.45 / 23.94 | 0.0% / 0.0% |
| `gpu` (`direct3d`) open idle (8 s) | 64.49 / 146.78 / 189.74 | 1.35% / 16.1% |
| `gpu` (`direct3d`) minimized (+6 s) | 4.30 / 9.57 / 188.84 | 0.0% / 0.0% |
| `gpu` (`direct3d`) restored (+3 s) | 12.54 / 32.97 / 190.48 | 1.08% / 13.0% |
