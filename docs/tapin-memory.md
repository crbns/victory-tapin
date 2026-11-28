# Video memory on an 8 GB card: where it goes and what this fork does about it

Background for the [README](../README.md). Measured on the one PC described there (RTX 3070 8 GB, Ryzen 9 3900X,
32 GB, Windows 11, Resizable BAR on; Series S profile, 1920x1080 output). The build each figure comes from is
named; the raw per-second data of the runs the README quotes is in [benchmarks/](benchmarks/README.md), and the
longer investigation notes are in [findings-2026-11.md](findings-2026-11.md).

## What eats video memory in this title

On the console the processor and the graphics chip share one pool of memory. On a PC they do not, so the layer
keeps a copy on the card of what the title wrote in its own memory, notices when the title changes it, and moves
it again. On an 8 GB card Windows gives the layer a budget of about **7.1 to 7.4 GB** (the `card_budget_mb` column
of the stats files, MB of 10^6 bytes; the layer's own texture-stats line works against a slightly lower figure,
about 6.9 to 7.1 GB). In a busy street (build r20, measured from the log lines) it went like this:

| On the card | MB | |
|---|---:|---|
| Textures the title fills | **2,285** | the only part the player sees directly: about a third of the card |
| Free inside texture blocks | 250 to 930 | counted as free, but a large texture needs one unbroken range |
| Render targets, depth, UAV textures | 1,000 to 1,400 | |
| Card copies of title buffers | 997 | 518 copies |
| Title buffers mapped through Resizable BAR | 484 | 2,921 buffers (`VICTORY_WC_BAR`) |
| The rest: pipelines, descriptor heaps, lists, scratch, swap chain | 500 to 1,000 | |
| **Whole use** | **6,302 to 6,882** | of a budget of 6,953 to 7,098 (texture-stats line) |

And in the PC's memory, counted by Windows as "shared" GPU memory, another **4 to 5.2 GB**: not textures pushed out
of the card, but the layer's own system-memory sides of every title buffer (each rounded up to 64 KiB), staging,
upload rings and read-backs. That costs RAM: with 2.7 GB of physical memory left, the layer goes into host-memory
pressure mode, which slows texture prefetch.

What made the picture wrong in the r19 and r20 builds was not the uploads (about 100 MB/s, never the bottleneck)
but the **room test**. Over 90 % of the budget, every texture that needed a new copy was held back for 100 to 256
frames (8 to 20 s), then came back, found no room again, and was held again. Meanwhile its slot showed whatever
texture was there before: purple and lime road markings, black roads, chrome cars, blank signs.

Two more limits matter on NVIDIA cards:

- **The view heap cap.** The driver gives a shader-visible view heap at most 1,000,000 slots. The title's heap has
  1,245,184. Title slots 0 to 737,854 map one to one. Slots 737,855 to 999,998 hold the layer's own per-draw views,
  so a shader that picks a title slot in that band by index reads another draw's constants or texture, and slots
  from 999,999 on read nothing. `VICTORY_VIEW_REMAP` (r22 to r24, off by default) maps every title slot through a
  table instead; it still costs too much CPU time to be on (see the README's feature table). A probe showed the
  vehicle paint slots lie below the cap, so the cap is probably not the cause of the lime vehicles.
- **What the title is told.** The title asks how much memory it uses (`XMemGetWorkingSetStatistics`). It was told
  9,031 MB against a limit of 7,776 MB, because "used" was the whole process. `VICTORY_XMEM_USED=title` reports
  the title's own pages and commits instead.

## What this fork does about it

All of these are switches; `scripts/play-tapin.ps1` sets the ones marked "on".

- **The title told its own use** (`VICTORY_XMEM_USED=title`, on). Measured with r21, same build, same kind of
  driving: card use median 7,452 MB with 155 of 272 world seconds over budget (run 20261128-002351, without it)
  against 6,629 MB and 0 of 292 seconds over budget (run 20261128-011206, with it). It changes what the title
  decides to stream, so its effect on detail is still being watched.
- **A smaller copy instead of a held slot** (`VICTORY_TEXTURE_PRESSURE_SKIP=2`, on). When the card is full, a new
  texture's copy is made without its one or two largest levels (a quarter to a sixteenth of the bytes, keeping at
  least two levels and 64 texels on the short side) and shown at once: the right texture, a little soft, instead
  of another texture or grey. A hard ceiling of 97 % of the budget still applies. When there is room again
  (everything due was served, under 1,024 due, 384 MB under the line), these copies are made whole again, 32 a
  pass, oldest first.
- **New textures first** (`VICTORY_QUEUE_FRESH_FIRST=1`, on), and from r24 **in turns** with re-checks
  (`VICTORY_QUEUE_TURNS=1`, on, after fxceless #1246 and RAZDA4A-XEN). The queue used to serve every texture "looked
  at before" first, including thousands already uploaded whole and only re-checked for a change.
- **Residency priority** (`VICTORY_RESIDENCY_PRIORITY=1`, on). Render targets, depth, UAV textures and the layer's
  card buffers are marked high priority, so if Windows has to push something out of the card when the budget is
  overshot, it pushes filled textures first, not the targets every frame needs.
- **No hard ceiling and no pool gate.** `VICTORY_CARD_CEILING_PCT` and `VICTORY_POOL_GATE` look like memory savers
  and are **left off**. Both starved textures here: with the ceiling at 95 % there were 36 "no room, new textures
  wait" stretches against 2 without it, and the pool gate refused new texture blocks outright, so the texture rate
  fell from 8.9 to 5.6 MB a frame. A full card has to keep admitting textures, smaller ones if need be.
- **Static-sampler pipelines kept** (`VICTORY_LIBRARY_SAMPLER_ORDER=1`, on). About 1,200 of the title's pipelines
  use static samplers. They bypassed the pipeline library and were compiled cold by the driver at every start
  (about 800 to 1,250 s of compile work per run, the longest 12 s). The static samplers are now made first, in a
  fixed order saved in the cache, so the library can keep those pipelines: the first start lists them, the second
  stores them, from the third on they load.
- **Resizable BAR buffers** (`VICTORY_WC_BAR=1`, on; the mechanism is upstream's, the flicker fix is this fork's).
  With Resizable BAR on, title buffers no shader writes (and big ones shaders do) live in card memory the CPU writes
  directly: no second copy in the PC's memory and no copy pass for them. The first version flickered (the ground
  "discoed", a head's vertices pulled to one point): about 3,200 small buffers that shaders write were left on the
  card, and refreshes of the title's 64 KiB pages wrote stale bytes over them. Small shader-written buffers now keep
  two sides. Without Resizable BAR the driver reports no such memory and the switch does nothing.
- **Texture correctness ports** (r24, on unless noted): a texture refused for want of memory is retried after 0.5
  to 8 s (`VICTORY_TEXTURE_OOM_RETRY`); a no-wait refresh that took nothing makes its slots due again
  (`VICTORY_NO_WAIT_FALLBACK`); no upload while a DirectStorage read still writes that memory (`VICTORY_DS_HOLD`);
  three BCPack decoder fixes (`VICTORY_BCPACK_FIXES`); sRGB and linear twin views keep their format
  (`VICTORY_SRGB_VIEW_CAST`, on in the code). Off because they cost too much in a run: `VICTORY_ALIAS_TEXTURES`,
  `VICTORY_RECHECK_PARTLY`, `VICTORY_HEAP_RECHECK_MIPS` / `_EVERY`.
- **Measuring it** (`VICTORY_TEXTURE_STATS=1`, the launcher's `-Stats`). Every 5 s, one log line with the card by
  kind (filled textures, host textures, tiles, blocks and their free space, card copies, mapped buffers, the
  rest), the shared memory by kind, the texture queue (due, oldest, waiting for memory), upload rates, how many
  frames after the title's write a texture was first uploaded, slots showing another texture, and the pressure
  copies (made, alive, regrown). The in-game stats box gets VRAM and SHARED lines.

## Roadmap

In the order we expect the most from them on 8 GB:

1. **GPU read marks per heap slot.** The layer has no idea which of the textures the title keeps views of are
   read this frame, so it uploads and keeps all of them (upstream measured 12,000 to 16,000 such slots, 8.4 to 8.9
   GB of console bytes). Translated image reads would set a bit per heap index read (the design of upstream
   VIctory 52d14b10, to be written anew for this translator). Then: upload and refresh only what was read, and
   **evict by use stamp** (least recently used above about 88 % of the budget, down to 85 %, as upstream
   69d1e8e7) instead of only what no view names.
2. **Shrink copies when the title drops detail.** When the title streams detail out (a view asking for fewer
   levels), the larger copy is still kept. Replace those with smaller ones, so the layer holds what the title holds.
3. **Smaller copies of idle textures under pressure**, once "idle" is known from 1.
4. **The layer's own card memory:** cap the card copies of title buffers and the Resizable BAR set, and size the
   targets reserve from measured targets (1.1 to 1.4 GB).
5. **The layer's own host sides:** drop the system-memory side of card copies the card refreshes by DMA, and carve
   staging out of big upload buffers, so host-memory pressure stops slowing prefetch.
6. **Fragmentation:** 250 to 930 MB free inside texture blocks; defragment on the copy queue or pool tiles for
   large textures. A 22-minute run of a later development build went over budget after about 14 minutes with
   1.17 GB stranded in blocks (see the README's stability section).
7. **The view heap cap:** make `VICTORY_VIEW_REMAP` cheap enough to turn on.
8. CPU side: the fixed cost of each submission (card-step planning about 13 ms a frame, list resets, wake-ups),
   Opus decode off the title's audio thread.
