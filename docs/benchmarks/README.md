# Raw benchmark data

Per-second frame and memory statistics of the runs the main [README](../../README.md) quotes, as the layer wrote
them with `VICTORY_STATS=<file>`. They are published so the numbers can be checked and analysed independently.

The files are CSV (comma-separated, one header row) but carry `.txt`, because the repository's file allowlist
(`xtask/src/policy.rs`, see [asset-policy.md](../asset-policy.md)) admits `.txt` and not `.csv`; rename them to
open them in a spreadsheet. They are exactly the rows the layer wrote. They hold only numbers: no paths, no user or machine names, no
log text, nothing from the game. `summarise.py` (Python standard library only) recomputes every figure the README
gives from them:

```powershell
python docs/benchmarks/summarise.py                                  # all files
python docs/benchmarks/summarise.py r24-20261128-024843.txt r21-20261128-002351.txt
```

## Hardware and settings (all runs)

| | |
|---|---|
| Card | NVIDIA GeForce RTX 3070, 8 GB (driver 621.40) |
| Processor | AMD Ryzen 9 3900X (12 cores, 24 threads) |
| Memory | 32 GB (4 x 8 GB, 3600) |
| System | Windows 11, SSD, Resizable BAR on (BAR1 8,192 MiB) from the r16 run on |
| Title | Xbox Series build v1.0.2.1, the layer's Series S console profile (the title renders 1280x720 inside and upscales) |
| Output | 1920x1080 window, the title's own upscaler unless the file name says DLSS, no frame generation, no frame cap |
| Title detail | level-of-detail distance 0.7, small objects culled from 3 px, grass 0.5 (what `scripts/play-tapin.ps1` applies) |
| Scene | free roam after loading a chapter 1 save: mostly driving in the city, some walking; each run is its own playthrough |

## The files

| File | Build | Started (local) | Process ran | Rows / world seconds | Switches |
|---|---|---|---|---|---|
| `r08-20261127-155317.txt` | r8 ([d86d0ebb](https://github.com/crbns/victory-tapin/commit/d86d0ebb)) | 2026-11-27 15:53 | 13.6 min, exit 0 | 760 / 711 | upstream's `-Fast` set plus this fork's switches of that day; no Resizable BAR buffers |
| `r16-20261127-210759.txt` | r16 ([09c6420b](https://github.com/crbns/victory-tapin/commit/09c6420b)) | 2026-11-27 21:08 | 7.0 min, exit 0 | 313 / 274 | the fork's set of that day; Resizable BAR buffers off |
| `r18-20261127-214645.txt` | r18 ([7343b3e6](https://github.com/crbns/victory-tapin/commit/7343b3e6)) | 2026-11-27 21:46 | 6.7 min, exit 0 | 313 / 274 | the fork's set of that day, Resizable BAR buffers on (the r19 comparison's "before") |
| `r19-20261127-230321.txt` | r19 ([b12e903b](https://github.com/crbns/victory-tapin/commit/b12e903b)) | 2026-11-27 23:03 | 8.4 min, exit 0 | 319 / 277 | r18's set + the CPU, GPU-sync and port set of r19 (with the card ceiling and pool gate, later dropped) |
| `r21-20261128-002351.txt` | r21 ([5244fd49](https://github.com/crbns/victory-tapin/commit/5244fd49)) | 2026-11-28 00:23 | 7.3 min, exit 0 | 323 / 272 | the launcher as published with r21 ([4c8bf43f](https://github.com/crbns/victory-tapin/commit/4c8bf43f)) with `-Stats`, plus measurement only |
| `r21-xmem-title-20261128-011206.txt` | r21 | 2026-11-28 01:12 | 7.4 min, exit 0 | 329 / 292 | as the r21 row + `VICTORY_XMEM_USED=title` (the A/B of that switch) |
| `r21-seriesx-20261128-021607.txt` | r21 | 2026-11-28 02:16 | 2.4 min, exit 0 | 108 / 74 | Series X profile instead of Series S (the game renders 2560x1440 inside); shows why it is not recommended on 8 GB |
| `r24-20261128-024843.txt` | r24 ([1dbb8f85](https://github.com/crbns/victory-tapin/commit/1dbb8f85)) | 2026-11-28 02:48 | 5.4 min, exit 0 | 211 / 172 | `scripts/play-tapin.ps1 -Stats` plus measurement only (stats file, timed shots, paint probe, sync log) |
| `r24-20261128-025448.txt` | r24 | 2026-11-28 02:54 | 2.1 min, exit 0 | 101 / 67 | as above (a short second sample, lighter scenes) |
| `r24-dlss-balanced-20261128-025931.txt` | r24 | 2026-11-28 02:59 | 7.5 min, exit 0 | 232 / 185 | as above + `VICTORY_DLSS=1`, `VICTORY_DLSS_MODE=balanced` |
| `r24-dlss-quality-20261128-031051.txt` | r24 | 2026-11-28 03:10 | about 4 min; ran under a profiler capture, no exit code recorded | 228 / 79 | as above + `VICTORY_DLSS_MODE=quality` |
| `r26-dev-20261128-033706.txt` | a later development build, **not published here yet** | 2026-11-28 03:37 | 22.8 min, exit 0 | 1,304 / 1,227 | r24's set + DLSS quality + interior-lighting switches; second half flying over the city and sea |

"World seconds" are rows with 1,000 or more draws a frame; menus, videos and loading screens have a few draws a
frame and are left out of every figure. The r24 runs used the same switch set as the launcher (checked switch by
switch against the run's environment); `VICTORY_VIEW_REMAP` was 0, its default.

PresentMon ran alongside the r16 to r24 runs, and an Nsight Systems capture was armed from 240 s in some of them
(reports exist for the two DLSS runs): rows after 240 s may carry its overhead. The r26 run had no profiler.

**No unmodified-upstream run on this PC exists yet.** A run of Kemerd/VIctory-NVIDIA-RT `eaf40a30` (the base of
this fork) with its own launcher settings, same scene type and length, is pending.

## How the README's figures are computed

- **Average fps** of a set of seconds: frames over frame time (`sum(frames) / sum(avg_ms * frames)`), not a mean
  of per-second rates.
- **Matched draws:** seconds binned by draws a frame (6,000-7,500, 7,500-9,000, 9,000-10,500); scenes differ from
  run to run, so only seconds of similar load are compared. Bins with fewer than about 15 seconds are noise.
- **Lows:** the files are per second, not per frame, so a true 1 % low cannot be computed. The README gives the
  **1st percentile of per-second fps** and the **95th percentile of the per-second p95 frame time** instead, and
  says so wherever they appear.
- **Card memory:** `card_used_mb` against `card_budget_mb`, the budget Windows gives the process for the card's own
  memory (DXGI local segment), in MB of 10^6 bytes. `shared_used_mb` is the shared (system memory) segment.

## Columns

| Column | Meaning |
|---|---|
| `seconds` | seconds since the file was opened |
| `frames`, `fps`, `avg_ms` | presents in the row; frames over the row's span; mean time between presents |
| `min_ms`, `p50_ms`, `p95_ms`, `max_ms` | of the times between presents within the row |
| `cpu_prepare_ms`, `gpu_wait_ms` | per frame: the submitting thread preparing the title's work; waiting for the card |
| `copy_ms`, `copy_mb`, `texture_ms`, `texture_mb` | per frame: title memory copies; texture refreshes (MB hashed) |
| `copy_back_ms`, `copy_back_mb` | per frame: shader writes compared and copied back into title memory |
| `draws`, `dropped`, `indirect` | per frame: draws, draws dropped (no host pipeline yet), indirect draws |
| `pipelines_making` | pipelines being compiled at that moment |
| `card_budget_mb`, `card_used_mb`, `shared_used_mb` | see above |
| `guard_faults` | always empty in release builds |
| `card_title_graphics_ms` ... `card_copyq_busy_ms` | card time per frame by kind of work (filled with `VICTORY_CARD_METER=1`, which `-Stats` sets); of the second before the row |
| `sync_title_waits` ... `sync_cuts` | waits on the card per frame: the title's barrier calls, waits recorded, merged, skipped, and the layer's own (from r19 on; older files lack these columns) |

The column code and its comments: [`crates/victory-gpu/src/host/stats_file.rs`](../../crates/victory-gpu/src/host/stats_file.rs).
