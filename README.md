# victory-tapin

**Tapin runs the Xbox Series build of Grand Theft Auto VI (v1.0.2.1) natively on Windows PCs, from a dump of the
game you own, and is built for graphics cards with little video memory: 8 GB.** It is a fork of
[VIctory](https://github.com/Marvisak/VIctory), the compatibility layer that runs the console executable on
Windows, by way of [Kemerd/VIctory-NVIDIA-RT](https://github.com/Kemerd/VIctory-NVIDIA-RT). The other forks are
tuned for 12 to 32 GB cards; on an 8 GB card they run out of video memory within minutes of reaching the open
world, and what you see then is not a crash but a wrong picture (grey, black, purple or borrowed textures). Tapin
is about making the 8 GB go to what is on screen, and about measuring where it goes.

> **This repository contains no game files, code or assets**, and no screenshots or recordings of the game. You
> need your own legally obtained dump of the Xbox Series build v1.0.2.1. Tapin is not affiliated with or endorsed
> by Rockstar Games, Take-Two Interactive, Microsoft, NVIDIA or AMD. See [docs/asset-policy.md](docs/asset-policy.md).

**Tested on exactly one PC:** GeForce RTX 3070 8 GB, Ryzen 9 3900X, 32 GB RAM, Windows 11, Resizable BAR on;
the layer's Series S profile (the game renders 1280x720 inside), 1920x1080 output. Nothing is claimed for other
cards, and nothing for cards with less than 8 GB.

## Contents

[Status](#status-build-r35) ·
[Compatibility](#compatibility) ·
[Benchmarks](#benchmarks) ·
[How it differs from upstream](#how-it-differs-from-upstream) ·
[Quick start](#quick-start) ·
[Testing](#testing) ·
[Stability](#stability) ·
[Features](#features-on-off-and-experimental) ·
[Known issues](#known-issues) ·
[Evidence](#evidence) ·
[Documentation](#documentation) ·
[Credits](#credits) ·
[Licence](#licence)

## Status (build r35)

The published source is build **r35**, with the switch set of [`scripts/play-tapin.ps1`](scripts/play-tapin.ps1).
What changed since r24 is in the [r35 commit message](https://github.com/crbns/victory-tapin/commit/3dba942c);
every new feature is behind a switch, off by default, and the launcher turns on the ones r35 was tested with.

| | r35, measured on the PC above |
|---|---|
| Frame rate | **median second 19.9 fps**, 18.2 fps average, at 5,177 draws a frame (median), in a short free-roam run: 54 seconds in the world. At matched draws: 20.6 fps at 4,500-6,000 draws (32 s), 16.9 at 6,000-7,500 (4 s), 16.8 at 7,500-9,000 (9 s); r24 had 16.7 and 15.5 in those two bands, so with so few seconds r35 is **about the same as r24 at the same load**, not faster. The higher headline is a lighter scene |
| DLSS | **on, performance mode** in this run. The r24 numbers quoted here and in [Benchmarks](#benchmarks) are **without DLSS**, so the two are not measured the same way; in r24, DLSS quality and balanced ran 0 to 1.5 fps slower than no DLSS at matched draws, and saved about 0.4 GB of card memory |
| Lows (per-second data) | 1st percentile of per-second fps **11.3** (r24: 11.4); 95th percentile of per-second p95 frame time 125 ms (r24: 120 ms); longest frame 225 ms (r24: 267 ms) |
| Video memory | used 7,022 MB median, 7,274 MB at most, against a Windows budget of 7,389 MB median; **over budget in 0 of 54 world seconds**. The texture-block compaction is what ended the long-session drift in the development runs: over budget in 1,260 of 1,304 s without the drain, 191 of 1,916 s (a 33-minute run) with it, 0 of 262 s with compaction. No r35 session longer than 2 minutes has been run yet, so the long-session result for r35 itself is **not measured** |
| Bottleneck | the CPU: preparing a frame 38.3 ms (median; r24 44.2 ms, in a heavier scene), the card waits for it (0.4 ms a frame waiting for the card) |
| Crashes | the 3 runs of r35 (about 9 minutes, two of them with costly diagnostics on) all ended normally, no device removals; builds r8 to r26 had none in 46 runs (about 4.3 hours in the world) |
| Story | prologue and the first mission of Chapter 1 ("Gone Fishing") completed on an earlier build of this work, and development build r30 (with the texture drain) played the mission "Unwanted Attention" through in a 33-minute run; testing is otherwise free roam |

The run measured (2026-11-28, about 2 minutes) used the launcher's set plus the refresh planner
(`VICTORY_UNIFIED=1`, `VICTORY_POLLED_CHECK=1`), `VICTORY_COMPARISON_FILTER_FIX=1`, `VICTORY_TEXTURE_SUBSTITUTE_MS=0`
instead of 250, and diagnostics; the launcher leaves those out (the planner is not proven safe, the filter fix is
unconfirmed). Its per-second data is not published yet.

**Known to be wrong in r35:**

- **Lime-green vehicles** still appear now and then (one caught in the measured run). Not fixed.
- **No ray-traced reflections or global illumination on PC**: the game's ray tracing reads an acceleration
  structure the layer does not build, so every trace finds nothing. Glass, water and car paint reflect little or
  nothing; bounce light is a screen-space stand-in, and shade and interiors are darker and flatter than on the
  console.
- **Flicker**: indoor lighting flickered and the player character's skin glowed white at times in the measured run;
  textures and materials flicker or pop in some places. Under investigation; not yet traced to a cause.
- Late or soft textures under memory pressure are fewer since r35 shows no texture before its data has landed,
  but slots then show a neutral texture until it does.

## Compatibility

"Working" means seen working in the logged runs; "partial" means it works with known faults; "untested" means
nobody has checked it on this fork.

| Area | Status | What was seen |
|---|---|---|
| Boot, intro video, menus, loading | **Working** | 42 of 46 logged runs (r8-r26) reached the world; in three of the four r24 runs the first world second came 40 to 52 s after the stats file opened (156 s in the fourth); see [Stability](#stability) for the four runs that did not reach it |
| Story: prologue | **Working** (earlier build) | played through on 2026-11-26: prison, store, roof, chase, arrest, the prison cutscene, the Chapter I title; on an earlier build line of this work (fxceless/victory-fork base), not on r24 |
| Story: Chapter 1, mission 1 "Gone Fishing" | **Working** (earlier build) | finished in a 43-minute run on 2026-11-26 on that earlier build; the run ended in a device removal in the closing cutscene. Boats sank on that build unless `VICTORY_TEXTURE_BACK=1` was set. Not replayed on r24 |
| Story beyond Chapter 1 mission 1 | Untested | |
| Free roam on foot | **Working** | every r24 run, including a shop interior |
| Driving | **Working, slow** | city driving at 13-17 fps (r24, matched draws above); a later development build flew a seaplane over the city and sea for the second half of a 22.8-minute run |
| Audio | **Partial** | sound plays; phone-call audio no longer fails on unusable impulse responses (this fork's DSP fix). In r24 run 20261128-024843: up to 51 voices decoded at once, 0 empty audio rings and 0 late decode passes in 16 ten-second audio summaries. Choppy audio was reported on earlier builds and its likelier cause, Opus decoding on the game's audio thread, is not fixed; no listening report for r24 |
| Controller | **Working** (gamepad) | gamepad input confirmed on an earlier build; every session since was played through the same input layer, which this fork does not change. Keyboard, mouse and DualSense: untested |
| Save and load | **Partial** | the game's save container is written during play and test sessions resume from a Chapter 1 save the game wrote; loading and saving from the pause menu by hand: untested |
| Rendering | **Partial** | see [Known issues](#known-issues): lime-green vehicle paint, glass and water that reflect nothing, too-dark shade and interiors, late or soft textures under memory pressure |
| Ray tracing (GI, reflections) | Not working | the game's ray-traced lighting does not run (no acceleration-structure builder, as upstream); an estimate stands in |
| DLSS (optional) | **Working** | two r24 runs with `VICTORY_DLSS=1`; needs NVIDIA's DLSS files, which you fetch ([docs/dlss.md](docs/dlss.md)) |
| FSR 3 frame generation (optional) | Untested in game | built and unit-tested only |
| Series X profile | Not usable on 8 GB | one r21 run: 3.5 fps, 8.7 GB used against a 7.36 GB budget, over budget every second |
| 1440p output | Untested | |
| Cards other than the RTX 3070, cards under 8 GB, AMD and Intel cards | Untested | reports welcome |

## Benchmarks

All on the PC above, Series S profile, 1920x1080 output, no DLSS unless stated, no frame cap. Frame rates come from
the layer's per-second statistics file (`VICTORY_STATS`), counting only seconds with 1,000 or more draws a frame
(the world, not menus or loading). Scenes differ from run to run (each is a separate free-roam session), so builds
are compared **at matched draws a frame**; differences under about 1 fps are noise. Every row below has its per-second CSV
in [docs/benchmarks/](docs/benchmarks/README.md), and `python docs/benchmarks/summarise.py` recomputes it.

**Against unmodified upstream:** no run of upstream Kemerd/VIctory-NVIDIA-RT `eaf40a30` (this fork's base) with its
own settings exists on this PC yet; that comparison is **pending**. What is known: with upstream's `-Fast` settings
(its parallel send thread), the r7 build, which still carried upstream's send thread unchanged, lost the device
within 3 to 18 seconds in 5 of 5 starts on the RTX 3070; [r8](https://github.com/crbns/victory-tapin/commit/d86d0ebb)
fixed that. The earliest builds below are therefore this fork's own.

### Frame rate at matched draws

Average fps (frames over frame time) of the seconds in each band; the number of seconds in brackets.

| Build, run | World seconds | 6,000-7,500 draws | 7,500-9,000 draws | 9,000-10,500 draws | Whole world part |
|---|---:|---:|---:|---:|---|
| r8, 20261127-155317 | 711 | 12.5 (75) | 11.6 (148) | 11.3 (290) | 11.7 fps at 8,893 draws |
| r16, 20261127-210759 | 274 | 11.8 (90) | 11.3 (130) | 9.8 (13) | 11.7 fps at 7,279 draws |
| r21, 20261128-002351 | 272 | 15.4 (38) | 13.8 (137) | 13.2 (47) | 14.2 fps at 8,345 draws |
| **r24, 20261128-024843** | 172 | **16.7** (36) | **15.5** (54) | **13.3** (16) | **14.7 fps at 9,296 draws** |
| r24, 20261128-025448 (short) | 67 | 16.6 (10) | 15.2 (7) | 12.8 (9) | 18.5 fps at 5,850 draws |
| r24 + DLSS balanced, 20261128-025931 | 185 | 15.4 (62) | 14.0 (52) | 12.6 (39) | 14.4 fps at 7,893 draws |
| r24 + DLSS quality, 20261128-031051 | 79 | 16.7 (13) | 15.4 (40) | 14.6 (24) | 15.7 fps at 8,399 draws |

### Lows and frame times

The stats file has one row a second, not one per frame, so a true "1 % low" cannot be computed. These are what
the data supports, over the world seconds of each run:

| Build, run | 1st percentile of per-second fps | 95th percentile of per-second p95 frame time | Longest frame | Preparing a frame (CPU, median) | Waiting for the card (median) |
|---|---:|---:|---:|---:|---:|
| r8, 20261127-155317 | 7.6 | 174 ms | 8,369 ms | 49.1 ms | 0.7 ms |
| r16, 20261127-210759 | 5.9 | 214 ms | 757 ms | 47.8 ms | 2.7 ms |
| r21, 20261128-002351 | 9.7 | 128 ms | 660 ms | 43.2 ms | 0.7 ms |
| **r24, 20261128-024843** | **11.4** | **120 ms** | **267 ms** | 44.2 ms | 0.4 ms |

### Video memory

MB of 10^6 bytes. The budget is what Windows gives the process for the card's own memory; "shared" is the
system-memory segment the card can read.

| Build, run | Card used, median / most | Budget, median / lowest | Seconds over budget | Shared, median / most |
|---|---|---|---:|---|
| r8, 20261127-155317 | 6,923 / 7,086 | 7,493 / 7,059 | 0 of 711 | 6,955 / 7,638 |
| r16, 20261127-210759 | 6,614 / 6,991 | 7,311 / 7,089 | 0 of 274 | 6,284 / 7,134 |
| r21, 20261128-002351 | 7,452 / 7,582 | 7,415 / 7,245 | 155 of 272 | 4,800 / 5,349 |
| r21 + `VICTORY_XMEM_USED=title`, 20261128-011206 | 6,629 / 6,754 | 7,309 / 6,904 | 0 of 292 | 4,724 / 5,045 |
| **r24, 20261128-024843** | **6,875 / 7,124** | 7,404 / 7,144 | **0 of 172** | **4,542 / 5,291** |

From r17 on, title buffers live in Resizable BAR memory instead of a second system-memory copy, which is most of
the drop in shared memory (r16 6.3 GB, r24 4.5 GB). The r21 pair is the same build with and without telling the
game its own memory use (`VICTORY_XMEM_USED=title`, on in the r24 launcher): it is what took the card from over
budget to under it.

### Texture correctness, r21 against r24

From the 5-second texture line (`VICTORY_TEXTURE_STATS`) in each run's log, once the world had loaded (card use
above 5 GB): 56 lines for r21 (run 20261128-002351), 36 for r24 (run 20261128-024843). The logs are not published
(they hold local paths); the counters are explained in [docs/tapin-memory.md](docs/tapin-memory.md).

| | r21 | r24 |
|---|---:|---:|
| Slots showing another texture while theirs is prepared, per second (median of lines) | 474 | **84** |
| Textures waiting to be uploaded (median / most) | 269 / 5,736 | **107 / 1,371** |
| Slots first uploaded more than 16 frames after the game wrote them | 8,714 of 597,047 (1.46 %) | **448 of 273,629 (0.16 %)** |
| Slots made while the card was full and held back all the same | 2,060 (in 19 of 56 lines) | 4,193 (in 13 of 36 lines) |

So r24 shows the right texture sooner and far less often shows a stand-in, but holds for want of room still
happen in bursts, and some textures still arrive late or soft. **Texture correctness is not complete.**

## How it differs from upstream

The base is [Kemerd/VIctory-NVIDIA-RT `eaf40a30`](https://github.com/crbns/victory-tapin/commit/eaf40a30)
(parallel submission, graphics pipelines from the game's pieces, the sampler table), which carries
[trustno1-coder/VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA), Marvisak's VIctory and
[fxceless/victory-fork](https://github.com/fxceless/victory-fork). Everything after it is in this repository as one
commit per tested build (`fox2 r1` ... `r24`), so the diff between two commits is what changed between two test
runs: `git diff eaf40a30 1dbb8f85` is the whole fork. Each switch's comment in the code says what it does and,
where one exists, the measurement behind it.

### This fork's own work

| What | Switch, launcher default | Build | Main files | Evidence |
|---|---|---|---|---|
| Start-up crash fix: Present waits for the send thread | always on | [r8](https://github.com/crbns/victory-tapin/commit/d86d0ebb) | [host/send_thread.rs](crates/victory-gpu/src/host/send_thread.rs), [host.rs](crates/victory-gpu/src/host.rs) | with the send thread, r7 lost the device in 5 of 5 starts (3-18 s); r8 to r26: 0 device removals in 46 runs |
| The game told its own memory use, not the whole process's | `VICTORY_XMEM_USED=title`, on | [r21](https://github.com/crbns/victory-tapin/commit/5244fd49) | [victory-hle/.../xmem.rs](crates/victory-hle/src/modules/xmem.rs) | same build: over budget in 155 of 272 s without, 0 of 292 s with; card use median 7,452 to 6,629 MB; frame rate at matched draws about the same (15.4 / 13.8 against 14.9 / 13.6 fps) |
| Smaller texture copies when the card is full, new textures first, residency priority, texture statistics | `VICTORY_TEXTURE_PRESSURE_SKIP=2`, `VICTORY_QUEUE_FRESH_FIRST=1`, `VICTORY_RESIDENCY_PRIORITY=1`, on; `VICTORY_TEXTURE_STATS` with `-Stats` | [r21](https://github.com/crbns/victory-tapin/commit/5244fd49) | [descriptor/host.rs](crates/victory-gpu/src/descriptor/host.rs), [resource.rs](crates/victory-gpu/src/resource.rs), [texstats.rs](crates/victory-gpu/src/texstats.rs) | part of the r20 to r21 change (about +1 fps at matched draws); no isolated A/B published |
| Static-sampler pipelines kept in the pipeline library | `VICTORY_LIBRARY_SAMPLER_ORDER=1`, on | [r17](https://github.com/crbns/victory-tapin/commit/f74be0c2) | [pipeline/library.rs](crates/victory-gpu/src/pipeline/library.rs), [pipeline.rs](crates/victory-gpu/src/pipeline.rs) | run 20261127-212048: 1,190 pipelines compiled by the driver, 814 s of compile work; third start (20261127-214146): 0 bypassed, 13 pipelines made in the whole run |
| Black intro and black world fixed: the auto-exposure computes made at creation | always on | [r16](https://github.com/crbns/victory-tapin/commit/09c6420b) | [pipeline/make.rs](crates/victory-gpu/src/pipeline/make.rs) | the world was black for about 30 to 150 s while those pipelines waited behind hundreds of others; not seen since |
| Resizable BAR buffers without flicker (small shader-written buffers keep two sides) | `VICTORY_WC_BAR=1`, on (the mechanism is upstream's) | [r18](https://github.com/crbns/victory-tapin/commit/7343b3e6) | [shadow.rs](crates/victory-gpu/src/shadow.rs) | ground flicker and stretched heads gone; preparing 47 to 35 ms a frame when it was turned on (r17) |
| Decal shader translation: uniform waterfall loops collapsed, cheaper first-lane exchanges | `VICTORY_MASK_PHI_SAME=1`, `VICTORY_EXCHANGE_JOIN=1`, on | [r20](https://github.com/crbns/victory-tapin/commit/9088449a) | [victory-shader/.../lower.rs](crates/victory-shader/src/emit/lower.rs), [structure.rs](crates/victory-shader/src/structure.rs) | decal classification pass 148 to 36 barriers; the card-time change is within run-to-run noise |
| Light without ray tracing: lamps capped relative to the frame, shade filled from the game's sky light | `VICTORY_AMBIENT_LAMPS=6`, `VICTORY_AMBIENT_SKY_FILL=0.5`, on | [r12](https://github.com/crbns/victory-tapin/commit/75275dd9), [r15](https://github.com/crbns/victory-tapin/commit/589cf185) | [ambient.rs](crates/victory-gpu/src/ambient.rs) | judged from shots only: lamps plausible, shade still too dark |
| Audio: decoder thread at time-critical priority, emptiest ring first, an audio-load summary in the log | always on (`VICTORY_XMA_PRIORITY=0` for the old way) | [r17](https://github.com/crbns/victory-tapin/commit/f74be0c2) | [victory-hle/.../audio.rs](crates/victory-hle/src/modules/audio.rs) | r24 run 024843: no empty rings, no late passes, game audio thread at most 37 % busy |
| CPU and sync work: DMA refresh, AVX2 refresh copy, lean card steps, scratch eviction, labels-first landing, read-back worker, merged waits | on, see [docs/tapin-switches.md](docs/tapin-switches.md) | [r1](https://github.com/crbns/victory-tapin/commit/d5c9e6a3)-[r5](https://github.com/crbns/victory-tapin/commit/8681a587), [r11](https://github.com/crbns/victory-tapin/commit/adfafc67), [r13](https://github.com/crbns/victory-tapin/commit/4c3fb440), [r19](https://github.com/crbns/victory-tapin/commit/b12e903b) | [dma.rs](crates/victory-gpu/src/dma.rs), [fastcopy.rs](crates/victory-gpu/src/fastcopy.rs), [host/card_steps.rs](crates/victory-gpu/src/host/card_steps.rs), [host/syncs.rs](crates/victory-gpu/src/host/syncs.rs) | together with the ports in r19: +13 to 20 % at matched draws and waiting for the card 11.3 to 1.1 ms a frame (median), r18 run 20261127-214645 against r19 run 20261127-230321; individually mostly unmeasured |
| Measuring: per-second CSV, timed shots with the stats box, card and pass meters | `VICTORY_STATS`, `VICTORY_SHOTS`, `VICTORY_CARD_METER` (diagnostics) | [r1](https://github.com/crbns/victory-tapin/commit/d5c9e6a3), [r20](https://github.com/crbns/victory-tapin/commit/9088449a) | [host/stats_file.rs](crates/victory-gpu/src/host/stats_file.rs), [capture.rs](crates/victory-gpu/src/capture.rs), [host/cardmeter.rs](crates/victory-gpu/src/host/cardmeter.rs) | the data in [docs/benchmarks/](docs/benchmarks/README.md) |
| NVIDIA view heap map (1,000,000 slots against the game's 1,245,184) | `VICTORY_VIEW_REMAP`, **off**, experimental | [r24](https://github.com/crbns/victory-tapin/commit/1dbb8f85) | [descriptor/remap.rs](crates/victory-gpu/src/descriptor/remap.rs), [descriptor/capprobe.rs](crates/victory-gpu/src/descriptor/capprobe.rs) | correct in its self-check, but with an earlier version on, 6,000-7,500 draws ran at 9.3 fps against r21's 15.4 |
| FSR 3 frame generation, CCX thread placement | `VICTORY_FSR_FG`, `VICTORY_CCX_PLACE`, **off**, experimental | [r3](https://github.com/crbns/victory-tapin/commit/46e6a878), [r2](https://github.com/crbns/victory-tapin/commit/bc0c1faa) | [fsr_fg.rs](crates/victory-gpu/src/fsr_fg.rs), [ccx.rs](crates/victory-gpu/src/ccx.rs) | unit tests only; not measured in game |

### Ported from other forks (credited in the code)

| From | What | Build |
|---|---|---|
| [trustno1-coder/VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA) | present to the game's own window; split submissions return their descriptor slots; tiles keep their min LOD; formats 189-191; multisampled block-compressed layouts refused; XMem page numbers; timestamp slot fencing; head blend-shape map first; translator fixes; per-draw fast paths (`VICTORY_DRAW_FAST`, PR #801); write-watch askings hold only their pages (`VICTORY_ASK_HOLD_PAGES`, PR #697); `VICTORY_LDS_BOUNDS`, `VICTORY_LDS_LOOP_ATOMICS`; thread ticket (PR #30) | [r24](https://github.com/crbns/victory-tapin/commit/1dbb8f85), [r7](https://github.com/crbns/victory-tapin/commit/56871bcd) |
| Xeltax/VIcky | no upload while DirectStorage still writes (`VICTORY_DS_HOLD`); no-wait refresh fallback; partial re-checks (off) | r24 |
| fxceless/victory-fork, Marvisak/VIctory pull requests (via VIcky) | three BCPack decoder fixes (`VICTORY_BCPACK_FIXES`); sRGB view casts (fxceless #644); fresh and re-checked slots in turns (fxceless #1246, with RAZDA4A-XEN) | r24 |
| Marvisak/VIctory | texture retried after out-of-memory (`VICTORY_TEXTURE_OOM_RETRY`, upstream #3276); phone-call DSP convolution (upstream PR 3332); release thread | r24, [r1](https://github.com/crbns/victory-tapin/commit/d5c9e6a3), r19 |
| crossducking / RAZDA4A-XEN | alias textures made due on writes through a second view (`VICTORY_ALIAS_TEXTURES`, off: costly) | r24 |
| Kemerd and fxceless | buffers made ahead, prelude pool, allocator trim (skornuta's idea), slot eviction, placed-view padding, ownerless view cap, let-go unstamp, and crash fixes: fence waits, a use-after-free in aliases, pipeline `catch_unwind`, a translator table of 256, array LOD, FSR jitter | [r18](https://github.com/crbns/victory-tapin/commit/7343b3e6), [r19](https://github.com/crbns/victory-tapin/commit/b12e903b) |
| [avatarmanz/VIctory-7900XTX](https://github.com/avatarmanz/VIctory-7900XTX) | port guard lock and plan, meter thread | [r6](https://github.com/crbns/victory-tapin/commit/e7e4ada8) |
| [readmet3xt-lab/foxhound](https://github.com/readmet3xt-lab/foxhound), dghost | translator: wave loops, LDS first init, skip stalls; lane split | [r7](https://github.com/crbns/victory-tapin/commit/56871bcd) |

### Inherited from upstream, unchanged

The loader, the system and API layer (input, saves, storage, audio decoding), the shader translator's core, the
D3D12 back end, Kemerd's parallel submission and pipelines from pieces, DLSS through Streamline, HDR and 32:9
output. Kemerd's README, with the upstream one under it, is in [docs/README-kemerd.md](docs/README-kemerd.md).

## Quick start

**You need:** Windows 10 or 11, 32 GB of RAM, an SSD, an NVIDIA GeForce RTX card with a recent driver (8 GB is
the target), Resizable BAR on if your board has it (optional), and **your own dump** of the Xbox Series build
v1.0.2.1 with `game_scarlett_master.exe` in its folder.

1. Install [Rust](https://rustup.rs) and the
   [Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/) with "Desktop
   development with C++", then build:

   ```powershell
   git clone https://github.com/crbns/victory-tapin
   cd victory-tapin
   cargo build --release -p victory
   ```

2. Start it: double-click `PLAY-TAPIN.cmd` (it asks once for the path of your `game_scarlett_master.exe`), or

   ```powershell
   powershell -ExecutionPolicy Bypass -File scripts\play-tapin.ps1 -Exe 'X:\your-dump\game_scarlett_master.exe'
   ```

   Run it from a normal window, not as administrator. The first start translates every shader (several minutes,
   stutter until done); the second stores the static-sampler pipelines; from the third on they load.

| Option of `scripts\play-tapin.ps1` | What it does |
|---|---|
| `-Res 1080` (default), `1440`, `keep` | window and game output size (1440 untested here) |
| `-Fps 30` | frames begin every 1/30 s; default: no cap |
| `-NoRebar` | leaves out the Resizable BAR buffers |
| `-Stats` | the 5 s texture and memory line and the card meter in the log |
| `-TitleSettings keep` | leaves the game's `settings.xml` alone (by default the launcher applies level-of-detail distance 0.7, small-object culling from 3 px, grass 0.5, interface at 1920x1080, and puts them back after the run) |
| `-SeriesX` | Series X profile: needs far more than 8 GB, not recommended |
| `-Build diag` | the diagnostics build (slower) |
| `-More @{VICTORY_XMEM_USED='title'}` | adds or overrides any switch; `''` unsets one |

Logs go to `%LOCALAPPDATA%\victory\logs`, saves and settings to `%LOCALAPPDATA%\victory\data`, caches to
`%LOCALAPPDATA%\victory\cache`; nothing is written into your game folder. `victory.example.toml` (copied to
`victory.toml`) or `VICTORY_DATA_DIR` / `VICTORY_CACHE_DIR` move them. Kemerd's launchers (`PLAY.cmd`,
`scripts\play-nvidia.ps1`) are still here, with the settings of the larger cards they were made for.

To record the per-second data the benchmarks use, add `-More @{VICTORY_STATS="$env:LOCALAPPDATA\victory\logs\stats.csv"}`.

## Testing

Build and the unit tests (none needs game files; this project runs them single-threaded):

```powershell
cargo build --release -p victory
cargo test --release -p victory-gpu --lib -- --test-threads=1
cargo test --release -p victory-hle --lib -- --test-threads=1
cargo test --release -p victory-formats --lib -- --test-threads=1
cargo test --release -p victory-shader --lib -- --test-threads=1
```

Results on r24 ([1dbb8f85](https://github.com/crbns/victory-tapin/commit/1dbb8f85)), 2026-11-28, on the PC above:

| Crate | Result |
|---|---|
| `victory-gpu` | **684 passed, 2 failed, 37 ignored**. The 2 failures are known: `indirect::tests::host_list_budget_starts_empty_at_each_submission` and `indirect::tests::warp_batch_charges_every_execution`. They fail the same way on the unmodified upstream base `eaf40a30` (checked: 29 passed, the same 2 failed, in its `indirect` tests) |
| `victory-hle` | 193 passed, 0 failed, 2 ignored |
| `victory-formats` | 50 passed, 0 failed, 5 ignored |
| `victory-shader` | **Does not complete on this PC.** The run (333 tests) aborts with `STATUS_ACCESS_VIOLATION` in `emit::atomic_tests::heap_texture_atomic_widths`, and the unmodified upstream base `eaf40a30` aborts in the same test (checked). Skipping that test, it aborts again in `emit::barycentric_tests::a_pixel_first_lane_loop_serves_helper_lanes`. Cause not found yet; the r7 commit records the suite passing (318 tests) on an earlier tree |

On r35 (the development tree this source was taken from, 2026-11-28): `victory-gpu` 802 passed with the same 2
known failures, `victory-hle` 195 passed; `victory-shader` was not run.

`cargo xtask policy` (run by the pre-commit hook, `cargo xtask install-hooks`) checks the asset policy.

In-game testing is manual: the [benchmarks](#benchmarks) are free-roam sessions in the city on the PC above, each
with its per-second CSV published. There is no automated in-game test.

## Stability

| | |
|---|---|
| Crashes and device removals | **0** in the 46 logged runs of builds r8 to r26 (2026-11-27 and 28), about 4.3 hours in the world in all. Before r8, upstream's send thread made 5 of 5 starts lose the device within 18 s |
| r24 alone | 4 runs, 19 minutes of process time, 8.4 minutes in the world (the runs were benchmark-length): 0 crashes; three exited normally, one has no exit code recorded (it ran under a profiler capture) and no device removal in its log |
| Longest continuous sessions | 26 minutes (r10, run 20261127-170630) and 22.8 minutes (a later development build, run 20261128-033706), both ended by the player; 43 minutes on the earlier build line, which ended in a device removal in a cutscene |
| Start-up | 42 of 46 runs reached the world. Of the other four, two were closed by the player within 30 s, one hung under a profiler's D3D12 API injection, and once (r12) the game's window stayed white while the picture appeared in a console window, which the r24 port "present to the game's own window" addresses; not seen since |
| First start of a new build | about 100 s of shader translation; static-sampler pipelines are compiled over the first two starts, then loaded |
| Memory over time, r24 (run 20261128-024843) | card used by minute 6,678 / 6,956 / 7,073 MB, budget 7,404 MB; shared 4,352 / 4,737 / 4,595 MB. Too short to show a trend |
| Memory over time, 22.8 minutes (later development build, not published yet, run 20261128-033706) | card used by two-minute stretch 7,034, 7,124, 7,202, 7,251, 7,299, 7,337, then 7,537 to 7,583 MB from the 14th minute, against a budget of 7,415 to 7,475 MB: **over budget from about 14 minutes on** (454 of 1,227 world seconds), with 1.17 GB free but fragmented inside texture blocks at the end. Long sessions on 8 GB are not solved |

Process memory (working set, commit) is not in the published data. The PC has 32 GB; with the game, the layer
and its caches about 4.5 to 5.3 GB of system memory is used as shared GPU memory (table above).

## Features: on, off and experimental

"Implemented" means finished and measured in game; "experimental" means it works in tests but is unproven or
too costly; "diagnostic" means it only measures. The full list of what the launcher sets is in
[docs/tapin-switches.md](docs/tapin-switches.md).

| Feature | Switch | In the launcher | State |
|---|---|---|---|
| Smaller texture copies under pressure | `VICTORY_TEXTURE_PRESSURE_SKIP=2` | on | implemented |
| New textures first, in turns with re-checks | `VICTORY_QUEUE_FRESH_FIRST`, `VICTORY_QUEUE_TURNS` | on | implemented |
| Residency priority for targets | `VICTORY_RESIDENCY_PRIORITY` | on | implemented |
| The game told its own memory use | `VICTORY_XMEM_USED=title` | on | implemented; effect on streamed detail still watched |
| Texture correctness ports | `VICTORY_TEXTURE_OOM_RETRY`, `VICTORY_NO_WAIT_FALLBACK`, `VICTORY_DS_HOLD`, `VICTORY_BCPACK_FIXES` | on | implemented, measured together in r24 |
| sRGB view casts | `VICTORY_SRGB_VIEW_CAST` | on in the code | implemented |
| Resizable BAR buffers | `VICTORY_WC_BAR` | on (`-NoRebar` off) | implemented; costs card memory |
| Static-sampler pipeline order | `VICTORY_LIBRARY_SAMPLER_ORDER` | on | implemented |
| Present waits for the send thread, exposure computes first, audio priority | none | always | implemented |
| Decal shader translation fix | `VICTORY_MASK_PHI_SAME`, `VICTORY_EXCHANGE_JOIN` | on | implemented |
| Lamp cap and sky fill | `VICTORY_AMBIENT_LAMPS`, `VICTORY_AMBIENT_SKY_FILL` | on | implemented; picture still short of the console |
| CPU, sync and per-draw cuts | see [docs/tapin-switches.md](docs/tapin-switches.md) | on | implemented; measured as a set |
| LDS bounds in translated shaders | `VICTORY_LDS_BOUNDS` | on | port; see [Known issues](#known-issues) |
| NVIDIA view heap map | `VICTORY_VIEW_REMAP` | off | experimental: too slow so far |
| Alias textures, partial and per-level re-checks | `VICTORY_ALIAS_TEXTURES`, `VICTORY_RECHECK_PARTLY`, `VICTORY_HEAP_RECHECK_MIPS` | off | experimental: cost too much CPU time |
| DLSS | `VICTORY_DLSS`, `VICTORY_DLSS_MODE` | off (optional) | upstream; works here, needs NVIDIA's files |
| FSR 3 frame generation | `VICTORY_FSR_FG` | off (optional) | experimental: untested in game, needs AMD's library |
| CCX thread placement | `VICTORY_CCX_PLACE` | off | experimental: unmeasured |
| Card ceiling, pool gate | `VICTORY_CARD_CEILING_PCT`, `VICTORY_POOL_GATE` | off | measured harmful on 8 GB: they starve textures |
| Ray-traced lighting | `VICTORY_RT_NATIVE`, `VICTORY_BVH_BUILDER` | off | upstream, not working (no structure builder) |
| Statistics, shots, meters, probes | `VICTORY_STATS`, `VICTORY_SHOTS`, `VICTORY_TEXTURE_STATS`, `VICTORY_CARD_METER`, `VICTORY_LIVERY_PROBE` | `-Stats` sets the texture line and card meter | diagnostic |

## Known issues

- **Lime-green vehicle paint**, now and then: the car is drawn with correct shading, lights and plate, but its
  paint reads a wrong input. It also happens with the card under budget, so it is not a memory shortage, and the
  paint slots lie below NVIDIA's view-heap cap. Not fixed.
- **Glass, water and car paint reflect nothing** (black or flat): the game's ray-traced reflections do not run.
- **Shade, porches and interiors too dark and flat**, some interior floors with white patches, single lamps too
  bright at night: the game's ray-traced bounce light does not run, and the stand-in is rough.
- **Flicker**: indoor lighting flickering, skin glowing white at times, textures and materials flickering or
  popping in some places (r35). Under investigation.
- **Late or soft textures under memory pressure**: much reduced since r21, not gone (see the texture table); now and
  then a blank overhead sign or a purple marking.
- **Faces:** `VICTORY_LDS_BOUNDS=1` (on in the launcher) is reported on other forks (Kemerd PR #14, trustno1
  #938) to blank about 25 of the game's face and head programs (heads drawn as eyes and teeth only) unless they
  are exempted. Since r27 those programs are exempted by default (`VICTORY_LDS_BOUNDS_EXEMPT`). If you still see
  it, start with `-More @{VICTORY_LDS_BOUNDS='0'}`.
- **CPU-bound:** about 40 to 45 ms a frame in the thread that prepares and sends the game's work; the card waits
  for it. A faster card will not help much.
- **Long sessions** drifted over the memory budget before the texture-block drain and compaction (see
  [Stability](#stability)); r35 has not had a long session yet. The first start after a translator change
  re-translates every shader (about 100 s).

## Evidence

What the numbers above rest on, and how to check them:

- **Raw data:** per-second CSVs of every run quoted, with their run conditions, in
  [docs/benchmarks/](docs/benchmarks/README.md), and the script that recomputes the README's figures.
- **Observations:** the picture claims (black intro fixed, flicker fixed, lime paint, dark shade, missing
  reflections, texture stand-ins) come from timed screenshots taken during the test runs and from the player's
  reports, compared with Series S footage. **No screenshots or recordings of the game are hosted here:** they
  would be derived from the game, which the [asset policy](docs/asset-policy.md) keeps out of this repository.
- **Reproduce them** with your own dump: `scripts\play-tapin.ps1 -Exe <your exe> -Stats -More @{VICTORY_SHOTS='<a folder outside the repository>'; VICTORY_SHOTS_STATS='1'}`
  takes a screenshot every few seconds with the stats box burned in, and `VICTORY_STATS` writes the CSV.

## Documentation

| | |
|---|---|
| [docs/benchmarks/](docs/benchmarks/README.md) | raw per-second data, columns, run conditions, `summarise.py` |
| [docs/tapin-memory.md](docs/tapin-memory.md) | where the 8 GB goes, what this fork does about it, roadmap |
| [docs/tapin-switches.md](docs/tapin-switches.md) | the launcher's switch set |
| [docs/findings-2026-11.md](docs/findings-2026-11.md) | measurements and dead ends of the r1 to r21 work (frame loop, memory map, pipelines, audio) |
| [docs/asset-policy.md](docs/asset-policy.md) | what may and may not be in this repository |
| [docs/architecture.md](docs/architecture.md), [docs/dlss.md](docs/dlss.md), [docs/README-kemerd.md](docs/README-kemerd.md) | upstream documentation |

## Credits

- [Marvisak/VIctory](https://github.com/Marvisak/VIctory) and all its contributors: the layer itself.
- [trustno1-coder/VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA): the NVIDIA line, its base
  settings and many fixes ported here.
- [Kemerd/VIctory-NVIDIA-RT](https://github.com/Kemerd/VIctory-NVIDIA-RT): the base of this fork.
- [fxceless/victory-fork](https://github.com/fxceless/victory-fork): crash fixes, texture fixes and much of the
  measuring practice.
- [avatarmanz/VIctory-7900XTX](https://github.com/avatarmanz/VIctory-7900XTX),
  [readmet3xt-lab/foxhound](https://github.com/readmet3xt-lab/foxhound), Xeltax/VIcky, RAZDA4A-XEN, crossducking,
  skornuta, dghost, JMAN730/project-flamingo, [Belobug/VIctory-Belobug-AMD](https://github.com/Belobug/VIctory-Belobug-AMD),
  Vice-Tay and runkis: fixes and ideas credited where the code uses them.
- FFmpeg's `wmaprodec` (LGPL-2.1-or-later), which the XMA decoder follows, as upstream credits.

Much of this code was written with [Claude Code](https://claude.com/claude-code); every build was run and
measured on the card above before it was kept.

## Licence

GPL-3.0-or-later, see [LICENSE](LICENSE), as VIctory. The BCPack format tables
(`crates/victory-formats/src/bcpack-tables.bin`) are the one exception described in
[docs/asset-policy.md](docs/asset-policy.md).

**Licence note:** `crates/victory-loader/src/console_insn.rs` and `console_insn_decode.rs`, inherited from the
fork line this one stands on, say they were ported from XCL, which is GPL-2.0-only and cannot be combined with a
GPL-3.0-or-later program. They emulate the console CPU's AMD-only instructions on Intel processors (`clzero`,
`monitorx`/`mwaitx`, `rdpru`, `clwb`, `extrq`/`insertq`). fxceless/victory-fork pull request 1057 proposes
replacing them with VIctory's own emulation in `crash.rs`; until that is settled here, treat those two files as
under review.
