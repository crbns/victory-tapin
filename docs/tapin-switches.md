# The launcher's switch set

`scripts/play-tapin.ps1` sets about 145 `VICTORY_*` switches. This page says what they amount to; the README's
[feature table](../README.md#features-on-off-and-experimental) says which are on, off or experimental and whose
work each is. What every switch does in detail is in a comment where the code reads it (search the crates for its
name).

## Taken as they are

- **The base set**: the line every fork of trustno1-coder/VIctory-NVIDIA starts from (submission and copy
  machinery, the texture pool, descriptor heap records, the light estimate's base values, left-out passes). Listed
  in the script under "Base".
- **Kemerd's fast set** (`-Fast` of Kemerd/VIctory-NVIDIA-RT): parallel submission on a send thread, graphics
  pipelines from the title's pieces, streaming and staging cuts. Listed under "Kemerd's fast set". This fork's
  start-up crash fix (Present waits for the send thread) is what makes it start on the RTX 3070.

## Added by this fork's launcher

| Switch | Value | What it does here |
|---|---|---|
| `VICTORY_TEXTURE_PRESSURE_SKIP` | 2 | full card: a smaller copy of the new texture instead of holding its slot |
| `VICTORY_QUEUE_FRESH_FIRST` | 1 | textures never shown before re-checks |
| `VICTORY_QUEUE_TURNS` | 1 | fresh and re-checked slots served in turns (r24) |
| `VICTORY_RESIDENCY_PRIORITY` | 1 | targets and card buffers high priority, so filled textures are demoted first |
| `VICTORY_XMEM_USED` | title | the title hears its own memory use, not the whole process (r24 launcher) |
| `VICTORY_TEXTURE_OOM_RETRY`, `VICTORY_NO_WAIT_FALLBACK`, `VICTORY_DS_HOLD`, `VICTORY_BCPACK_FIXES` | 1 | texture correctness ports (r24) |
| `VICTORY_CARD_ROOM_FOR_TARGETS_MB` | 1536 | card memory kept for the title's render targets |
| `VICTORY_WC_BAR` | 1 | Resizable BAR buffers in card memory the CPU writes (`-NoRebar` leaves it out) |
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
| `VICTORY_LDS_BOUNDS`, `VICTORY_LDS_LOOP_ATOMICS` | 1 | shared-memory bounds and loop atomics in translated shaders (trustno1 port, r24; see the README's known issues) |
| `VICTORY_ACTIVATE_RAYS` | 1 | the screen probes' ray activation runs: fewer stale, violet probes |
| `VICTORY_AMBIENT_LAMPS` / `_SKY_FILL` | 6 / 0.5 | lamp cap and shade fill of the light estimate |
| `VICTORY_PIPELINE_COLOUR_FIRST` | 1 | G-buffer pipelines made before depth-only ones |
| `VICTORY_CARD_AWAKE` | 0 | no keep-awake loop between submissions |
| `VICTORY_CARD_STEPS_LEAN`, `VICTORY_REFRESH_FAST`, `VICTORY_PORT_GUARD`, `VICTORY_METER_THREAD` | 1 | cheaper card steps, AVX2 refresh copy, guard lock, meters off the submitting thread |
| `VICTORY_DRAW_FAST`, `VICTORY_ASK_HOLD_PAGES` | 1 | per-draw fast paths, write-watch askings that hold only their pages (trustno1 ports, r24) |
| `VICTORY_HELPER_PRIORITY`, `VICTORY_DS_PRIORITY`, `VICTORY_DS_WORKERS` | 1, -1, 12 | thread priorities: helpers the frame waits for up, DirectStorage workers below normal, one per core (r24) |
| `VICTORY_RELAY_LABELS_FIRST`, `VICTORY_TEXBACK_WORKER`, `VICTORY_TEXBACK_COVERED`, `VICTORY_JOIN_SPIN_US` | 1, 1, 1, 100 | landing and read-back cuts |
| `VICTORY_PLACED_ORDER`, `VICTORY_PLACED_READS`, `VICTORY_FILL_TITLE`, `VICTORY_LOOK_TRY_LOCK` | 1 | fewer refused submissions and lock waits |
| `VICTORY_DYNAMIC_WAIT`, `VICTORY_SLOTS_EARLY`, `VICTORY_RELEASE_THREAD`, `VICTORY_WIDE_THREADS`, `VICTORY_PASSES_HOT` | 1, 1, 1, 8, 1 | CPU-side waits, view slots and thread pools |
| `VICTORY_FRAME_INTERVAL_US` | 1000 | no frame cap (`-Fps`) |
| `VICTORY_DISPLAY_MODE` | 1920x1080 | the window size (`-Res`) |
| `VICTORY_TEXTURE_STATS`, `VICTORY_CARD_METER` | 1 | only with `-Stats`: the 5 s texture and memory line, card time by kind |
| `VICTORY_POOL_SPARE_BLOCKS`, `VICTORY_POOL_COMPACT`, `VICTORY_POOL_FULLEST` | 4, 1, 1 | sparse texture blocks compacted into the fullest ones and given back, 4 kept spare (r35 launcher) |
| `VICTORY_CARD_BUFFERS_MB` | 1024 | card copies of title buffers capped at 1,024 MB |
| `VICTORY_TEXTURE_SAFE_SHOW`, `VICTORY_TEXTURE_SUBSTITUTE_MS` | 1, 250 | no texture shown before its data has landed; another texture for at most 250 ms, the neutral one after (r35) |
| `VICTORY_TEXTURE_RESCUE`, `VICTORY_TEXTURE_RESCUE_MB` | 512, 48 | while the card is full, small copies for slots without their own texture (r35) |
| `VICTORY_QUEUE_SCAN_CHUNK`, `VICTORY_POOL_BURST_HOLD`, `VICTORY_TEXTURE_BURST_MS` | 2048, 1, 40 | the texture queue in parts, no compaction during load bursts (r35) |
| `VICTORY_EXPOSURE_MAX_OPEN`, `VICTORY_CORONA_SCALE`, `VICTORY_GLARE_SCALE` | -1:0.5, 0.25, 0.5 | night exposure opens slower above EV -1, smaller coronas and flare stars (edits the game's shaders) |
| `VICTORY_AMBIENT_SPECULAR_BOUND`, `VICTORY_AMBIENT_ROOM`, `VICTORY_AMBIENT_INDOOR` | 10, 1, 0.2 | light estimate: reflections bounded, occlusion from the room, no sky fill indoors |
| `VICTORY_REFLECT_FALLBACK` | 1 | traced glass and water texels lit by the game's own probe programs instead of black |
| `VICTORY_AMBIENT_FAST`, `VICTORY_FILL_TITLE_FAST`, `VICTORY_CARD_STEPS_FAST` | 1 | ambient pass in about a third of the card time, fewer locks per refresh |
| `VICTORY_VIEW_REMAP` | 0 | the NVIDIA view-heap map off (see below) |

## Left out on purpose

- `VICTORY_CARD_CEILING_PCT` and `VICTORY_POOL_GATE`: they starve textures on 8 GB ([tapin-memory.md](tapin-memory.md)).
- `VICTORY_VIEW_REMAP`: the NVIDIA view-heap map; correct in the self-check but too slow so far.
- `VICTORY_ALIAS_TEXTURES`, `VICTORY_RECHECK_PARTLY`, `VICTORY_HEAP_RECHECK_MIPS` / `_EVERY`: texture correctness
  ports that cost too much CPU time in a run.
- `VICTORY_DLSS`, `VICTORY_FSR_FG`: optional, need NVIDIA's or AMD's own libraries, which you fetch yourself.
- `VICTORY_UNIFIED`, `VICTORY_REFRESH_DIRTY`, `VICTORY_POLLED_CHECK`, `VICTORY_CARD_PROTECT`, `VICTORY_REFRESH_PLAN`:
  the refresh planner and unified-memory stages, which skip refreshes of buffers judged unchanged; not proven safe
  yet (their checks still find title writes nothing reported).
- `VICTORY_COMPARISON_FILTER_FIX`: changes what some shadow and light lookups return; unconfirmed in game.
- `VICTORY_CPU_READ_PROBE`, `VICTORY_CLASS_METER`, `VICTORY_LIME_CATCH`, `VICTORY_EXPOSURE_LOG`, `VICTORY_VRAM_SNAPSHOT`,
  `VICTORY_DEPTH_TRACE`, `VICTORY_RAY_COUNT`: measuring only.
- Diagnostics: `VICTORY_STATS` (per-second CSV), `VICTORY_SHOTS` (timed screenshots, kept outside the repository),
  `VICTORY_LIVERY_PROBE`, `VICTORY_SYNC_GROUPS`, `VICTORY_HEAP_CAP_PROBE`, `VICTORY_DROP_WHY`.

`-More @{NAME='value'}` adds or overrides any switch for one run; `''` unsets one.
