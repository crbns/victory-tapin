# victory-tapin

A fork of [VIctory](https://github.com/Marvisak/VIctory), the compatibility layer that runs an Xbox Series
title natively on Windows from files **you** supply, built for **cards with little video memory: 8 GB and
below**. It is tested on an RTX 3070 8 GB, a Ryzen 9 3900X and 32 GB of RAM, in the title's Series S profile at
1920x1080 with the title's own upscaler (no DLSS).

The other forks are tuned for 12 to 32 GB cards, where the layer can afford to keep a copy of everything. On an
8 GB card that runs out within minutes of reaching the open world, and what you see then is not a crash but a
wrong picture: purple and lime road markings, black roads, chrome cars, blank signs, textures that stay grey for
twenty seconds. This fork is about making the memory that is there go to the things on screen, and about
measuring where it goes.

> **This repository contains no game files, code or assets.** You need your own legally obtained copy of the
> title (the Xbox Series build v1.0.2.1 dump). It is not affiliated with or endorsed by the title's developer or
> publisher, nor by NVIDIA, AMD or Microsoft. See [docs/asset-policy.md](docs/asset-policy.md).

It stands on [Kemerd/VIctory-NVIDIA-RT](https://github.com/Kemerd/VIctory-NVIDIA-RT) (which carries
[trustno1-coder/VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA), Marvisak's VIctory and
[fxceless/victory-fork](https://github.com/fxceless/victory-fork)), plus 21 builds of our own work on top. The
history is kept: each `fox2 rN` commit is one build as it was tested, so the diff between two commits is what
changed between two test runs. Kemerd's README, with the upstream one under it, is in
[docs/README-kemerd.md](docs/README-kemerd.md).

## Contents

- [Where it stands](#where-it-stands)
- [What eats video memory in this title](#what-eats-video-memory-in-this-title)
- [What this fork does about it](#what-this-fork-does-about-it)
- [Status and measured numbers](#status-and-measured-numbers)
- [Other fixes in this fork](#other-fixes-in-this-fork)
- [Known problems](#known-problems)
- [How to run it](#how-to-run-it)
- [The switches of the low-memory set](#the-switches-of-the-low-memory-set)
- [Roadmap](#roadmap)
- [Hardware tested](#hardware-tested)
- [Credits](#credits)
- [Licence](#licence)

## Where it stands

Tested on one PC: Windows 11, Ryzen 9 3900X, 32 GB RAM, **GeForce RTX 3070 8 GB** (Resizable BAR on, driver
621.40); the title's Xbox Series build v1.0.2.1, Series S profile, 1920x1080 output, the title's own upscaler, no
DLSS and no frame generation. Frame rates are the layer's own count, in game, driving in the city; the latest
build here is r24.

| | |
|---|---|
| City driving, 6,000 to 9,000 draws a frame | 15.5-16.7 frames a second (60-65 ms a frame); about 21 in a shop interior |
| Whole runs in game, about 5 minutes | 14.7 frames a second at 9,300 draws a frame on average (busy city) |
| Video memory | about 7.2 GB in use against a budget of 7.0-7.1 GB (a little over at times; render targets are kept on the card, textures go first); textures arrive within 16 frames of the title writing them, the upload queue peaks around 500 |
| Textures held back or shown wrong | none held for room; about 90 slots a second still show another texture for a moment |
| System memory shared with the card | 4.5-5 GB (the layer's own host copies of title buffers) |
| Device losses, crashes | none in the measured runs since r8 |
| First start of a new build | about 100 s of shader translation; static-sampler pipelines compile once over the first two starts, then load |
| Before this fork's work (r16, same PC) | 11.7 frames a second, with grey, black and wrong-colour textures once memory filled |

What is known to be wrong (details under [Known problems](#known-problems)):

- **Lime-green vehicle paint** now and then; the cause is not found yet.
- **Shade too dark**, **interiors lit flat** (white patches on some floors) and **single lamps too bright at night**:
  the title's ray-traced light does not run here, and the stand-in for it is still rough.
- **Purple or pink road markings and blank signs** for a moment during heavy streaming.
- **Bound by the CPU**: about 40 ms a frame preparing and sending the title's work; the card waits only 1.5 ms.
- **NVIDIA's view heap is smaller than the title's** (1,000,000 against 1,245,184 slots); a fix is being tested.
- Now and then the game starts inside a console window while its own window stays white; close both and start
  again (a fix is being ported).

## What eats video memory in this title

On the console the processor and the graphics chip share one pool of memory. On a PC they do not, so the layer
keeps a copy on the card of what the title wrote in its own memory, notices when the title changes it, and moves
it again. On an 8 GB card Windows gives the layer a budget of about **6.7 to 7.25 GB**. In a busy street (build
r20, measured from the log lines) it went like this:

| On the card | MB | |
|---|---:|---|
| Textures the title fills | **2,285** | the only part the player sees directly: about a third of the card |
| Free inside texture blocks | 250 to 930 | counted as free, but a large texture needs one unbroken range |
| Render targets, depth, UAV textures | 1,000 to 1,400 | |
| Card copies of title buffers | 997 | 518 copies |
| Title buffers mapped through Resizable BAR | 484 | 2,921 buffers (`VICTORY_WC_BAR`) |
| The rest: pipelines, descriptor heaps, lists, scratch, swap chain | 500 to 1,000 | |
| **Whole use** | **6,302 to 6,882** | of a budget of 6,953 to 7,098 |

And in the PC's memory, counted by Windows as "shared" GPU memory, another **4 to 5.2 GB**: not textures pushed out
of the card, but our own system-memory sides of every title buffer (each rounded up to 64 KiB), staging, upload
rings and read-backs. That costs RAM: with 2.7 GB of physical memory left, the layer goes into host-memory
pressure mode, which slows texture prefetch.

What made the picture wrong was not the uploads (about 100 MB/s, never the bottleneck) but the **room test**. Over
90 % of the budget, every texture that needed a new copy was held back for 100 to 256 frames (8 to 20 s), then
came back, found no room again, and was held again. Meanwhile its slot showed whatever texture was there before.
At one spike 9,185 textures were waiting, the oldest written 79 frames earlier, and about 1,700 slots a second
were showing another texture.

Two more limits matter on NVIDIA cards:

- **The view heap cap.** The driver gives a shader-visible view heap at most 1,000,000 slots. The title's heap
  has 1,245,184. Title slots 0 to 737,854 map one to one. Slots 737,855 to 999,998 hold our own per-draw views,
  so a shader that picks a title slot in that band by index reads another draw's constants or texture, and slots
  from 999,999 on read nothing. This is the leading explanation of the lime vehicles (below). A probe and a view
  map that remaps those slots are being written and are **not in this snapshot**.
- **What the title is told.** The title asks how much memory it uses (`XMemGetWorkingSetStatistics`) once. It was
  told 9,031 MB against a limit of 7,776 MB, because "used" was our whole process. A title that believes it is over
  its limit may stream less detail.

## What this fork does about it

All of these are switches (off unless set; the launcher below sets them):

- **A smaller copy instead of a held slot** (`VICTORY_TEXTURE_PRESSURE_SKIP=2`). When the card is full, a new
  texture's copy is made without its one or two largest levels (a quarter to a sixteenth of the bytes, keeping at
  least two levels and 64 texels on the short side) and shown at once: the right texture, a little soft, instead
  of another texture or grey. A hard ceiling of 97 % of the budget still applies. When there is room again
  (everything due was served, under 1,024 due, 384 MB under the line), these copies are made whole again, 32 a
  pass, oldest first.
- **New textures first** (`VICTORY_QUEUE_FRESH_FIRST=1`). The queue served every texture "looked at before"
  first, including thousands that were already uploaded whole and only re-checked for a change. Textures never
  shown now go before those re-checks.
- **Residency priority** (`VICTORY_RESIDENCY_PRIORITY=1`). Render targets, depth, UAV textures and our card
  buffers are marked high priority, so if Windows has to push something out of the card when the budget is
  overshot, it pushes filled textures first, not the targets every frame needs.
- **No hard ceiling and no pool gate.** Two switches from earlier builds and other forks,
  `VICTORY_CARD_CEILING_PCT` and `VICTORY_POOL_GATE`, look like memory savers and are **left off**. Both starved
  textures here: with the ceiling at 95 % there were 36 "no room, new textures wait" stretches against 2 without
  it, and the pool gate refused new texture blocks outright, so the texture rate fell from 8.9 to 5.6 MB a frame.
  That is where the purple markings, black roads and blank signs came from. A full card has to keep admitting
  textures, smaller ones if need be.
- **Static-sampler pipelines kept** (`VICTORY_LIBRARY_SAMPLER_ORDER=1`). About 1,200 of the title's pipelines use
  static samplers. They bypassed the pipeline library and were compiled cold by the driver at every start (about
  800 to 1,250 s of compile work per run, the longest 12 s), and the driver's own shader cache did not keep them either.
  The static samplers are now made first, in a fixed order saved in the cache, so the library can keep those
  pipelines. The first run lists them, the second stores them, from the third on they load (1,217 loaded, 13
  pipelines made in the whole run, nothing waiting for a pipeline during play). This is not memory on the card, but the compile storm
  is what kept vehicles and whole scenes undrawn on a busy machine.
- **Resizable BAR buffers** (`VICTORY_WC_BAR=1`). With Resizable BAR on, title buffers no shader writes (and big
  ones shaders do) live in card memory the CPU writes directly: no second copy in the PC's memory and no copy
  pass for them. In our run it took the preparing thread from 47 to 35 ms a frame and the refresh check from 3.3
  to 0.55 ms. The cost is card memory: card buffers the CPU maps (these and a few others) grew from 273 MB to
  1,353 MB in a long run, which is worth capping (see the roadmap). The first version flickered (the ground "discoed", a head's vertices pulled to one point):
  about 3,200 small buffers that shaders write were left on the card, and refreshes of the title's 64 KiB pages
  wrote stale bytes over them. Small shader-written buffers now keep two sides. Without Resizable BAR the driver
  reports no such memory and the switch does nothing.
- **The title told its own use** (`VICTORY_XMEM_USED=title`, not in the launcher's default set yet: it changes
  what the title decides, so it gets its own test). The title hears its own physical pages and commits, never
  more than the process.
- **Measuring it** (`VICTORY_TEXTURE_STATS=1`, the launcher's `-Stats`). Every 5 s, one log line with the card by
  kind (filled textures, host textures, tiles, blocks and their free space, card copies, mapped buffers, the
  rest), the shared memory by kind, the texture queue (due, oldest, waiting for memory), upload rates, how many
  frames after the title's write a texture was first uploaded, slots showing another texture, and the pressure
  copies (made, alive, regrown). The in-game stats box gets VRAM and SHARED lines.

The result, build r21 against r20 in the same kind of driving: the texture queue peaked at **532 instead of
9,185**, every texture was first uploaded within 16 frames of the title writing it, none was held back, slots
showing another texture fell from about 1,700 to **87 a second**, and the shots look right (one blank overhead
sign). The frame rate went up by about 1 fps at matched draws as a side effect.

## Status and measured numbers

Boot, intro, menus, saves, the opening and the first night drive play through. Frame rates are what the
title reaches in the Series S profile at 1080p output on the RTX 3070, driving in the city at 6,000 to 10,500
draws a frame. Scenes are not the same from run to run, so differences under about 1 fps are noise.

| Build | What changed | In game | Matched draws, frames per second |
|---|---|---|---|
| r16 | black intro fixed | 11.7 fps, preparing 48.8 ms | 7-9k: 11.6 |
| r17 | static-sampler order, ReBAR buffers | 13.0 fps, preparing 40.2 ms | 6-7.5k: 14.4 (r16: 11.7) |
| r18 | ReBAR flicker fix | 13.8 fps, preparing 37.3 ms | 6-7.5k: 12.6, 7.5-9k: 11.3, 9-10.5k: 10.6 |
| r19 | the full CPU, GPU-sync and port set | 13.95 fps at 8,252 draws | 4.5-6k: 16.9, 7.5-9k: 13.1, 9-10.5k: 12.7 |
| r20 | decal shader translation, no ceiling | 13.8 fps at 7,581 draws | 6-7.5k: 14.4, 7.5-9k: 12.7, 9-10.5k: 12.1 |
| r21 | texture memory set | 14.2 fps at 8,345 draws | 6-7.5k: 15.4, 7.5-9k: 13.8, 9-10.5k: 13.2 |
| **r24** | **texture correctness ports, per-draw fast paths, thread priorities** | **14.7 fps at 9,296 draws** | **6-7.5k: 16.7, 7.5-9k: 15.5, 9-10.5k: 13.3** |

From r19 on, the card waits on us for only about 1.5 ms a frame (it was 14 ms): the title's graphics take about 45
ms of card time, and the frame is bound by the CPU side, about 40 ms a frame in the thread that prepares and
sends the title's work. Details, the frame-time breakdown and what did not help are in
[docs/findings-2026-11.md](docs/findings-2026-11.md).

Tests: `victory-gpu` 656 pass with 2 failing (`indirect` tests that fail the same way on Kemerd's head),
`victory-hle` passes. They need no game files.

## Other fixes in this fork

- **Crash at start with the parallel send thread** (`DXGI_ERROR_ACCESS_DENIED`, the card removed seconds after
  the first frames). `Present` could reach the queue before the list that draws the back buffer, which the
  separate send thread had not handed over yet. Present now waits for the send thread.
- **Black intro and black world.** Two of the title's auto-exposure computes took just over a second to compile
  once, went on the "slow" list for good, and were then made last, behind hundreds of other pipelines. Until they
  were made, every dispatch was dropped, exposure stayed 0 and the world was black for 30 to 150 s. They and
  four other late computes are now made at creation, on the screen lane, even with a cold cache.
- **Decal shader translation** (`VICTORY_MASK_PHI_SAME`, `VICTORY_EXCHANGE_JOIN`). Waterfall loops whose lanes
  all pick the same value collapse: the decal classification pass went from 148 barriers to 36, first-lane
  exchanges from 4 barriers to 2. About 3 ms of card time a frame. A changed translation re-translates once
  (about 100 s at the first start).
- **GPU sync** (`VICTORY_SYNC_MERGE`). About 1,700 waits for idle a frame, the same with 4,200 or 8,500 draws: they
  follow the frame's passes. Waits with nothing recorded between them are now one. It merges few today; the
  counters say where the rest come from.
- **CPU side:** dynamic waits, view slots taken early, releases on their own thread, wider thread pools, try-locks
  on looks, label-first landing, a read-back worker, placed-copy order and reads, pipelines with colour targets
  made before depth-only ones. Each is a switch with its measurement in a comment where the code reads it.
- **Audio:** the XMA decoder thread runs at time-critical priority (`VICTORY_XMA_PRIORITY=0` for the old
  behaviour), the emptiest ring is decoded first, the Opus buffer is reused, an `audio load` summary in the log,
  and the phone-call DSP convolution (upstream pull request 3332) plays silence instead of failing on unusable
  impulse responses.
- **Light without ray tracing:** the ambient estimate caps lamps at 6x the frame's mean (`VICTORY_AMBIENT_LAMPS`)
  and fills shade from the title's own sky light (`VICTORY_AMBIENT_SKY_FILL`).
- **Ports with credit in the code:** from Kemerd and fxceless (buffers made ahead, prelude pool and allocator
  trim, slot eviction, placed-view padding, ownerless view cap, let-go unstamp, texture pass cap, and crash fixes:
  fence waits, a use-after-free in aliases, pipeline `catch_unwind`, a translator table of 256, array LOD, FSR
  jitter), from the 7900 XTX fork (port guard, meter thread), foxhound (skip stalls), project-flamingo, and
  upstream (release thread).
- **Optional:** FSR 3 frame generation (`VICTORY_FSR_FG=1`, needs AMD's
  `amd_fidelityfx_framegeneration_dx12.dll` from the FidelityFX SDK 2.x in `VICTORY_FSR_FG_DIR`; you fetch it,
  it is not part of this repository), CCX thread placement (`VICTORY_CCX_PLACE`), an AVX2 refresh copy, a stats
  file (`VICTORY_STATS=<file>`, one CSV row per second) and timed shots with the stats box burned in
  (`VICTORY_SHOTS=<folder>`, `VICTORY_SHOTS_STATS=1`).

## Known problems

- **Lime vehicles.** Now and then a car's paint comes out lime green (body, window frames, rims), with correct
  shading, lights and number plate. The vehicle is drawn; the paint shader reads a wrong input. A probe shows
  the paint and decal slots it reads lie below NVIDIA's view heap cap, so the cap is probably not the cause.
  Not fixed.
- **Dark shade.** The title lights shade with ray-traced bounce light, which does not run here (no structure
  builder). Our estimate fills some of it; shade under trees and porches still looks too dark, most in daylight.
- **Purple decals and markings.** Mostly the texture starvation above, much better since r21. Some remain, and
  now and then a blank overhead sign.
- **Over-bright lamps at night.** Without bounce light at night, exposure goes to its maximum and lamps clip; the
  lamp cap helps but does not cure it.
- **CPU-bound.** The thread that prepares and sends the title's work takes about 40 ms a frame; the card waits
  only 1.5 ms. More frames now need less CPU work per submission, not a faster card.
- **The view heap cap** (1,000,000 slots on NVIDIA against the title's 1,245,184), see above.
- The first start after a translator change re-translates every shader (about 100 s), and the first two starts
  after a cache wipe compile the static-sampler pipelines.

## How to run it

**You need:** Windows 10 or 11, 32 GB of RAM or more, an SSD, an
NVIDIA GeForce RTX card with a recent driver (8 GB is the target; more works), Resizable BAR on if your board has
it (optional), and **your own dump** of the title's Xbox Series build v1.0.2.1 with `game_scarlett_master.exe` in
its folder. No game files come with this repository.

**1. Build it.** Install [Rust](https://rustup.rs) and the
[Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/) with "Desktop development
with C++", then in PowerShell:

```powershell
git clone <this repository's URL> victory-tapin
cd victory-tapin
cargo build --release -p victory
```

The launcher also builds it by itself the first time, if `target\release\victory.exe` is missing.

**2. Start it.** Either double-click `PLAY-TAPIN.cmd` (it asks once for the path of your
`game_scarlett_master.exe` and remembers it in `play-tapin-exe.txt`), or in PowerShell:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\play-tapin.ps1 -Exe 'D:\MyDump\game_scarlett_master.exe'
```

Put the path to **your** `game_scarlett_master.exe` there. Run it from a normal window, not as administrator.
The first start translates every shader and makes the pipelines (several minutes, and stutter until it is done);
the second start stores the static-sampler pipelines; from the third on they load.

Options of `scripts\play-tapin.ps1`:

| Option | What it does |
|---|---|
| `-Res 1080` (default) | window and the title's output at 1920x1080. `1440`: 2560x1440 (not tested on this fork). `keep`: what the title's settings say |
| `-Fps 30` | frames begin every 1/30 s (the title's own rate). Default 1000: no cap |
| `-NoRebar` | leaves out the Resizable BAR buffers (`VICTORY_WC_BAR`) |
| `-Stats` | the 5 s texture and memory line and the card meter in the log |
| `-TitleSettings keep` | leaves the title's settings.xml alone (by default the launcher applies the detail below and puts it back after the run) |
| `-SeriesX` | Series X profile (2560x1440 inside): needs far more than 8 GB, not recommended |
| `-Build diag` | the diagnostics build (slower) |
| `-More @{VICTORY_XMEM_USED='title'}` | adds or overrides any switch; `''` unsets one |

The launcher also sets the title's own detail in its `settings.xml` (written by the title on its first run, under
`%LOCALAPPDATA%\victory\data`) for the run: level-of-detail distance 0.7, small objects culled from 3 px, grass
0.5, interface at 1920x1080, and the output size from `-Res`. `scripts\title-settings.ps1` reads and changes that
file by hand (`-Get lodScale`, `-Set name=value`, `-Restore`).

**Where things go:** each run's log in `%LOCALAPPDATA%\victory\logs`; the title's saves and settings in
`%LOCALAPPDATA%\victory\data`; shader and pipeline caches in `%LOCALAPPDATA%\victory\cache`. Nothing is written
into your game folder. To move them, copy `victory.example.toml` to `victory.toml` (git-ignored) and set the
paths, or set `VICTORY_DATA_DIR` / `VICTORY_CACHE_DIR`.

**Without the launcher**, the plain upstream way works too: set the `VICTORY_*` switches you want in the window,
then

```powershell
target\release\victory.exe run 'D:\MyDump\game_scarlett_master.exe' --console series-s --execute
```

Kemerd's launchers (`PLAY.cmd`, `scripts\play-nvidia.ps1`) are still here and still work; they use the
settings of the 12 GB and larger cards they were made for.

## The switches of the low-memory set

`scripts\play-tapin.ps1` sets about a hundred switches; this is what they amount to. The base set (the line all
forks of trustno1-coder/VIctory-NVIDIA start from) and Kemerd's fast set (parallel submission, pipelines from the
title's pieces, streaming and staging cuts) are taken as they are and listed in the script. On top of them:

| Switch | Value | What it does here |
|---|---|---|
| `VICTORY_TEXTURE_PRESSURE_SKIP` | 2 | full card: a smaller copy of the new texture instead of holding its slot |
| `VICTORY_QUEUE_FRESH_FIRST` | 1 | textures never shown before re-checks |
| `VICTORY_RESIDENCY_PRIORITY` | 1 | targets and card buffers high priority, so filled textures are demoted first |
| `VICTORY_CARD_ROOM_FOR_TARGETS_MB` | 1536 | card memory kept for the title's render targets |
| `VICTORY_WC_BAR` | 1 | Resizable BAR buffers in card memory the CPU writes |
| `VICTORY_LIBRARY_SAMPLER_ORDER` | 1 | static samplers in a saved order, so ~1,200 pipelines stay in the library |
| `VICTORY_PIPELINE_SAMPLER_TABLE` | 1 | immediate samplers as a sampler table (Kemerd) |
| `VICTORY_SCRATCH_EVICT` | 1 | under host memory pressure, scratch chunks of other sizes go first |
| `VICTORY_ALLOCATOR_TRIM` | 1 | idle command allocators trimmed |
| `VICTORY_BUFFERS_AHEAD` / `_CARD` | 4096 / 256 | 64 KiB buffers made ahead, 256 of them on the card |
| `VICTORY_PAGE_WRITES` | 1 | writes the guards do not see open the copies under them |
| `VICTORY_DMA_REFRESH` | 1 | refreshes of card copies moved by the card, not the CPU |
| `VICTORY_SYNC_MERGE` | 1 | title waits with nothing between them recorded as one |
| `VICTORY_MASK_PHI_SAME`, `VICTORY_EXCHANGE_JOIN` | 1 | the decal shader translation fix |
| `VICTORY_LEGACY_MUL_EXACT`, `VICTORY_MINMAX_EXACT`, `VICTORY_SHADER_OPT` | 1, 1, 127 | exact maths and the optimiser's full set in the translator |
| `VICTORY_ACTIVATE_RAYS` | 1 | the screen probes' ray activation runs: fewer stale, violet probes |
| `VICTORY_AMBIENT_LAMPS` / `_SKY_FILL` | 6 / 0.5 | lamp cap and shade fill of the light estimate |
| `VICTORY_PIPELINE_COLOUR_FIRST` | 1 | G-buffer pipelines made before depth-only ones |
| `VICTORY_CARD_AWAKE` | 0 | no keep-awake loop between submissions |
| `VICTORY_CARD_STEPS_LEAN`, `VICTORY_REFRESH_FAST`, `VICTORY_PORT_GUARD`, `VICTORY_METER_THREAD` | 1 | cheaper card steps, AVX2 refresh copy, guard lock, meters off the submitting thread |
| `VICTORY_RELAY_LABELS_FIRST`, `VICTORY_TEXBACK_WORKER`, `VICTORY_TEXBACK_COVERED`, `VICTORY_JOIN_SPIN_US` | 1, 1, 1, 100 | landing and read-back cuts |
| `VICTORY_PLACED_ORDER`, `VICTORY_PLACED_READS`, `VICTORY_FILL_TITLE`, `VICTORY_LOOK_TRY_LOCK` | 1 | fewer refused submissions and lock waits |
| `VICTORY_DYNAMIC_WAIT`, `VICTORY_SLOTS_EARLY`, `VICTORY_RELEASE_THREAD`, `VICTORY_WIDE_THREADS`, `VICTORY_PASSES_HOT` | 1, 1, 1, 8, 1 | CPU-side waits, view slots and thread pools |
| `VICTORY_FRAME_INTERVAL_US` | 1000 | no frame cap (`-Fps`) |
| `VICTORY_DISPLAY_MODE` | 1920x1080 | the window size (`-Res`) |

Left out on purpose: `VICTORY_CARD_CEILING_PCT` and `VICTORY_POOL_GATE` (they starve textures, see above), and
the diagnostics our own test runs used (livery probe, barrier-group logging, stats file, shots).

## Roadmap

In the order we expect the most from them on 8 GB:

1. **GPU read marks per heap slot.** The layer has no idea which of the textures the title keeps views of are
   read this frame, so it uploads and keeps all of them (upstream measured 12,000 to 16,000 such slots, 8.4 to 8.9
   GB of console bytes). Translated image reads would set a bit per heap index read (the design of upstream
   VIctory 52d14b10, to be written anew for this translator). Then: upload and refresh only what was read, and
   **evict by use stamp** (least recently used above about 88 % of the budget, down to 85 %, as upstream
   69d1e8e7) instead of only what no view names.
2. **Shrink copies when the title drops detail.** When the title streams detail out (a view asking for fewer
   levels), we still keep the larger copy. Replace those with smaller ones, so we hold what the title holds.
3. **Smaller copies of idle textures under pressure**, once "idle" is known from 1.
4. **Our own card memory:** cap the card copies of title buffers and the Resizable BAR set (1.35 GB in a long run),
   and size the targets reserve from measured targets (1.1 to 1.4 GB).
5. **Our own host sides:** drop the system-memory side of card copies the card refreshes by DMA, and carve staging
   out of big upload buffers, so host-memory pressure stops slowing prefetch.
6. **Fragmentation:** 250 to 930 MB free inside texture blocks; defragment on the copy queue or pool tiles for
   large textures.
7. **The view heap cap:** the probe and view map for NVIDIA's 1,000,000-slot limit (in progress, not in this
   snapshot), and texture correctness ports from fxceless, upstream, RAZDA4A-XEN and VIcky (in progress).
8. CPU side: the fixed cost of each submission (card-step planning about 13 ms a frame, list resets, wake-ups),
   Opus decode off the title's audio thread.

## Hardware tested

| | |
|---|---|
| Card | NVIDIA GeForce RTX 3070, 8 GB (driver 621.40), Resizable BAR on (BAR1 8,192 MiB) |
| Processor | AMD Ryzen 9 3900X (12 cores, 24 threads) |
| Memory | 32 GB (4 x 8 GB, 3600) |
| System | Windows 11, SSD |
| Settings | Series S profile, 1920x1080 output, the title's own upscaler, no DLSS, no frame generation |

Windows' budget for the card is 6.7 to 7.25 GB of the 8 GB. Reports from other 8 GB and smaller cards are welcome.

## Credits

- [Marvisak/VIctory](https://github.com/Marvisak/VIctory) and all its contributors: the layer itself.
- [trustno1-coder/VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA): the NVIDIA line and its
  base settings; ideas such as buffers made ahead.
- [Kemerd/VIctory-NVIDIA-RT](https://github.com/Kemerd/VIctory-NVIDIA-RT): the base of this fork (parallel
  submission, pipelines from pieces, the sampler table) and many ports credited in the code.
- [fxceless/victory-fork](https://github.com/fxceless/victory-fork): crash fixes, the livery and relay work, and
  much of the measuring practice.
- skornuta/victory-memory-stack: the slot eviction and allocator trim ideas (through Kemerd).
- [avatarmanz/VIctory-7900XTX](https://github.com/avatarmanz/VIctory-7900XTX): the port guard and meter thread.
- [readmet3xt-lab/foxhound](https://github.com/readmet3xt-lab/foxhound), JMAN730/project-flamingo,
  [Belobug/VIctory-Belobug-AMD](https://github.com/Belobug/VIctory-Belobug-AMD), Vice-Tay and runkis: fixes and
  ideas credited where the code uses them.
- RAZDA4A-XEN and Xeltax/VIcky: texture correctness work we are porting (not in this snapshot yet).
- FFmpeg's `wmaprodec` (LGPL-2.1-or-later), which the XMA decoder follows, as upstream credits.

Much of this code was written with [Claude Code](https://claude.com/claude-code), and every build was run and
measured on the card above before it was kept.

## Licence

GPL-3.0-or-later, see [LICENSE](LICENSE), as VIctory. The BCPack format tables
(`crates/victory-formats/src/bcpack-tables.bin`) are the one exception described in
[docs/asset-policy.md](docs/asset-policy.md). See the note on `console_insn` below.

**Licence note:** `crates/victory-loader/src/console_insn.rs` and `console_insn_decode.rs`, inherited from the
fork line this one stands on, say they were ported from XCL, which is GPL-2.0-only and cannot be combined with a
GPL-3.0-or-later program. They emulate the console CPU's AMD-only instructions on Intel processors (`clzero`,
`monitorx`/`mwaitx`, `rdpru`, `clwb`, `extrq`/`insertq`). fxceless/victory-fork pull request 1057 proposes
replacing them with VIctory's own emulation in `crash.rs`; until that is settled here, treat those two files as
under review.
