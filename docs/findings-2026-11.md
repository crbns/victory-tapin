# What was learned on an 8 GB RTX 3070 (2026-11-26 to 2026-11-28)

One PC: RTX 3070 8 GB (Windows' budget for the layer 6.7 to 7.25 GB, Resizable BAR on from 2026-11-27 evening),
Ryzen 9 3900X (12 cores, 24 threads), 32 GB, Windows 11. Series S profile, 1920x1080 output, the title's own
upscaler, no DLSS. Release builds `fox2 r1` to `r21` (the commits of this repository; r24's results are in the README). Scenes are not the same from
run to run: compare at **matched draws a frame**, and read differences under about 1 fps or 3 ms as nothing. What a
switch does is in the comment where the code reads it.

Numbers come from the log lines, `VICTORY_STATS` rows, the pass and card meters, PresentMon or Nsight Systems
captures. Where something is reasoned rather than seen, it says so.

## 1. Where a frame goes

### The loop (build r9, 20 s Nsight Systems capture while driving, 219 frames)

Mean frame 91 ms, median 84, p95 139. The frame is not a sum of "preparing + copying back + waiting for the card"
but a loop of two single threads linked through the card:

```
title render thread      spins on a value the card writes: 44.6 ms a frame
   ^ the value appears when the relay thread lands the flight
     (card done -> fence -> fetch/merge -> read-backs -> title told)
title records lists (5 recording threads) -> our translating threads turn them into host lists
   the submitting thread waits for them: idle 13.0 ms a frame
submitting thread prepares and sends: about 57 ms a frame including its own waits
card: 48 ms a frame of real work, the shader units about 16 % busy while working
```

- Frame time follows the title render thread's running time (correlation 0.93, 82 % of it spinning) and the
  submitting thread's idle time (0.78), much less its own work (0.39).
- The fastest third of frames (71 ms) is bound by the submitting thread, the slowest third (118 ms) by the title's
  spin.
- 14.3 of 24 hardware threads busy; the eight list-translating threads use 407 ms of CPU a frame.

### After the CPU and GPU-sync set (r18 to r20)

| | r18 | r19 | r20 |
|---|---:|---:|---:|
| preparing (submitting thread) | 37 ms (copies 14) | | about 40 ms |
| copying back | 17 ms | | |
| waiting for the card | 14 ms | 1.5 ms | 1.4 ms |
| the title's graphics on the card | 55 of 75 ms | 48.5 ms | 45 ms |

From r19 on the card is waiting for us, not the other way round: the frame is CPU-bound in the submitting thread.

### What the card waits on (r18, 20 s captures)

- About **1,700 waits for idle a frame**, the same with 4,200 or 8,500 draws: they follow the frame's passes, not its
  draws. Each title barrier call or pipeline sync becomes one unordered-access barrier on no resource, which NVIDIA
  runs as a wait for idle.
- Pure drains (front end stalled, shader units nearly empty): **7 to 9 ms of the 52 to 60 ms** the queue works a
  frame. That is the most fewer barriers can give.
- The rest is shader cost: the title's compute is 31.6 of 58.7 ms timed, and four single dispatches take 9.2 ms (a
  decal classification pass 4.1, a GI gather 2.3, screen-probe temporal filtering 1.8, tiled shadows 1.0).
- `VICTORY_SYNC_MERGE` merged only 2 of about 835 title waits a frame in the first run with it: the waits are rarely
  back to back with nothing between them.

### Decal and shadow shaders (r20)

- The decal classification pass had waterfall loops the translator could not prove uniform: 148 barriers.
  `VICTORY_MASK_PHI_SAME` collapses loops whose lanes all pick the same value: 36 barriers. The decal resolve pass
  has the same shape.
- Tiled shadows read a first lane's value with 4 barriers; `VICTORY_EXCHANGE_JOIN` makes it 2.
- 951 programs change, all validate. The title's graphics went from 48.5 to 45 ms a frame.
- Not done: the GI gather is register pressure; the screen-probe pass runs 32-thread groups, which caps occupancy at
  33 % on this card, and needs its groups merged.

## 2. The 8 GB card's memory map

### The card (r20, busy street)

| Kind | MB |
|---|---:|
| Whole use (Windows) | 6,302 to 6,882 of a budget of 6,953 to 7,098 |
| Textures the title fills | 2,285 |
| Free inside texture blocks (fragmentation) | 250 to 930 |
| Render targets, depth, UAV textures | about 1,000 to 1,400 |
| Card copies of title buffers | 997 (518 copies) |
| Title buffers in Resizable BAR memory | 484 (2,921 buffers) |
| The rest (pipelines, heaps, lists, scratch, indirect, swap chain) | about 500 to 1,000 |

So textures the title fills get about a third of the card. The budget fell from 7,249 to 6,729 MB at world load and
then wandered between 6,720 and 7,098 MB.

The same with the r21 stats line (a longer run, card at its budget): title textures 1,846 MB, our host textures and
targets 1,626, texture blocks 2,944 (1,097 of it free), card copies 996, card buffers the CPU maps 1,353 (grew from
273 during the run), shared 4.6 GB.

### The shared 4 to 5.2 GB

Not textures pushed off the card (local use stayed under the budget apart from touches of 30 to 70 MB), but what we
put in system memory on purpose: a write-back system-memory side for every title buffer (rounded up to 64 KiB;
buffers without a card copy are read by shaders over PCIe every frame), the staging pool (up to 8 blocks of 64 MB),
upload rings, read-backs, and the store of buffers made ahead (4,096 of 64 KiB). The jump from 743 MB to 3,412 MB at
world load is the title's buffers appearing. The cost is RAM: with 2.7 GB of physical memory free, the residency
code goes into host-memory pressure and caps texture prefetch.

### The view heap

The driver's shader-visible view heap holds at most 1,000,000 slots; the title's has 1,245,184. Title slots 0 to
737,854 map one to one, 737,855 to 999,998 are our dynamic slots (per-draw tables, constant snapshots), 999,999 is
null. Tables reaching past 737,855 are rebuilt in the dynamic slots and are fine. But a slot a shader picks by index
in the band 737,855 to 999,998 reads **another draw's view**, and from 999,999 on it reads null; raw writes there are
dropped silently. This fits (inferred) the lime vehicles (a material constant index reading another draw's
constants), "another view" hits in the probes, and run-to-run variation.

### What the title is told

At its one ask, `XMemGetWorkingSetStatistics` told the title "used 9,031 MB" against a limit of 7,776 MB, because
"used" was the whole process. `VICTORY_XMEM_USED=title` reports its own pages and commits instead (not yet measured
in game).

## 3. The texture path, and why the picture went wrong

1. The title streams (DirectStorage up to 307 MB/s at world load), maps pages and rewrites views with a new first
   level.
2. Descriptor writes put slots into the texture queue; memory mapped or written under a view makes slots due (at one
   spike 31,406 slots made due by 5.6 million ranges).
3. The pass takes due slots about twice a frame (16 ms limit), checks room, makes the host copy, stages and uploads
   it, and shows it after the upload. Until then the slot shows its old texture or a neutral one.

Measured on r20:

- **Uploads are not the bottleneck:** 7.9 MB a frame on average (about 100 MB/s), 282,687 textures and 9,190 MB by
  307 s.
- **The room test is.** Over 90 % of the budget every slot needing a new copy was held for 4000 / (ms between
  passes) frames, clamped to 16 to 256: 8 to 20 s at 12 fps. In four 5 s windows 6,036, 66,892, 42,735 and 2,913
  slots were held. The queue reached 9,185 due, the oldest written 79 frames before.
- While held, the slot kept showing another texture: about 1,700 slots a second at the spike. The 750 frames of
  lime and purple road markings in one run were this, repeated, plus the pool gate's back-off.
- The "frames after due" latency line hid it: a hold pushes "due" forward. The new histogram counts from the write.
- The queue served "looked at before" slots first, including 8,492 that were uploaded whole and only waiting to be
  re-checked (18,414 such re-checks found nothing changed in one window).
- The pass itself costs about 17 ms of CPU a frame at a spike (1,081 ms per 5 s, 860 ms of it lock waits, mostly
  on other threads).
- The sweep cannot make room for textures the title keeps a view of: it only frees copies no slot views, and the
  title's bindless heap views everything it holds. With no read feedback, a resident-but-unused texture cannot be
  told from one on screen.

### What r21 changed (`PRESSURE_SKIP=2`, `QUEUE_FRESH_FIRST`, `RESIDENCY_PRIORITY`, `TEXTURE_STATS`)

| | r20 | r21 |
|---|---:|---:|
| texture queue peak | 9,185 | 532 |
| first upload after the title's write | up to 79 frames and more | 16 frames or fewer for all |
| slots held back for room | tens of thousands per 5 s | 0 |
| slots showing another texture | about 1,700 a second | 87 a second |
| "no room" stretches | 11 | 15 |
| in game | 13.8 fps at 7,581 draws | 14.2 fps at 8,345 draws |
| matched 6-7.5k / 7.5-9k / 9-10.5k draws | 14.4 / 12.7 / 12.1 fps | 15.4 / 13.8 / 13.2 fps |

Shots looked right apart from one blank overhead sign.

**Note (2026-11-28):** the r21 column above was read from samples taken during the run (the stats box in timed
shots and single log lines). Over all its world-time 5 s texture lines, the same run (20261128-002351) gives
higher figures: due median 269 and most 5,736; slots showing another texture median 474 a second; 2,060 slots
held back for room in 19 of 56 lines; 1.46 % of slots first uploaded more than 16 frames after the write. The
README compares r21 and r24 on that basis, and its per-second data is in [benchmarks/](benchmarks/README.md).

## 4. Pipelines

- About 1,200 of the title's pipelines use static samplers and bypassed the pipeline library: every run compiled
  them cold in the driver (800 to 1,250 s of compile work, the longest 12 s). The driver's shader cache did not keep
  them across two identical runs either. The one run that had almost no compile work was the fastest of the day at
  matched draws (13.8 against 11.6 fps at 7-9k draws).
- `VICTORY_LIBRARY_SAMPLER_ORDER=1` makes the static samplers first in a fixed, saved order (22 to 23 of them), so
  the library can keep those pipelines: run 1 lists them, run 2 stores 1,219, run 3 loads 1,217 and makes 13 in all.
- **Black intro:** two auto-exposure computes took 1,030 and 1,840 ms to compile once (on a cold re-translate) and
  went on the slow list for good (the slow mark is 1,000 ms). Slow-listed pipelines are not made at load; at first
  use they went to the back of a queue of hundreds, and nothing waits while more than 64 are queued, so they were
  dropped for 27 to 152 s. Exposure 0 made the world black. They and four other late computes are now made at
  creation.
- A "forget slow keys when they load fast" switch emptied the slow list, so about 1,100 extra pipelines were built
  during loading: black world and many lime cars. Not used.

## 5. What helped, with numbers

| Change | Result |
|---|---|
| Present waits for the send thread (r8) | the start-up `DXGI_ERROR_ACCESS_DENIED` removal with the parallel send thread is gone |
| Exposure computes made first (r16) | intro and world no longer black |
| Static-sampler order (r17) | 1,217 pipelines loaded instead of compiled; nothing waiting for pipelines in play |
| Resizable BAR buffers (r17) | preparing 47 to 35 ms at matched draws; refresh check 3.3 to 0.55 ms; in game 11.7 to 13.0 fps |
| Their flicker fix (r18) | ground flicker and stretched heads gone; 2,927 buffers / 484 MB mapped, 432 small shader-written ones kept two-sided |
| CPU, GPU-sync and port set (r19) | +15 to 20 % at matched draws; waiting for the card 14 to 1.5 ms; title graphics 55 to 48.5 ms |
| Translator fixes (from r7) | title graphics 1 to 3 ms less; picture much better at night |
| Decal shader fix (r20) | title graphics 48.5 to 45 ms |
| Texture memory set (r21) | see section 3; about +1 fps at matched draws |
| Screen-probe ray activation | magenta-ish pixels in shots 0.035 % to 0.009 % |
| Lamp cap at 6x the frame mean | lamps plausible in shots, near-white pixels 0.37 % |

## 6. What did not help (do not redo without a new reason)

| Change | Verdict | Evidence |
|---|---|---|
| Card ceiling at 95 % (`VICTORY_CARD_CEILING_PCT`) | starved textures | 36 "no room" stretches against 2; black roads, blank signs, a sky texture on a bumper |
| Pool gate (`VICTORY_POOL_GATE`) | starved textures | new blocks refused; texture rate 8.9 to 5.6 MB a frame; purple and lime markings, chrome cars |
| Labels first and value wake on the relay | no gain | matched draws 68.3 / 81.9 / 92.8 ms against 68.4 / 77.9 / 87.1 |
| Wake tree, join spin, lean slot steps (in-run A/B, 109 phases) | none measurable | +0.01 +- 1.22, -1.32 +- 1.44, +1.83 +- 1.86 ms |
| Wider spin, faster value poll, labels-first variant 2 | no gain | 73.7 / 83.6 / 94.2 ms against 68.4 / 77.9 / 87.1 |
| Texture pass cap at 8 ms | no gain | our texture pass is about 2 ms already |
| The title's ray-traced dynamic shadows off | worse | title graphics +5 to 8 ms; lamps unchanged |
| The light estimate off | broken picture | foliage and ground magenta and purple: the probe buffers show their leftovers |
| Violet probe leftovers kept or turned grey | no change | shade as dark |
| Sampler table off | no change | shade as dark |
| Resizable BAR "Enable v2" in the driver profile | no visible gain | 13.3 against 13.9 fps at 6-7.5k draws |

## 7. Picture problems understood so far

- **Dark shade:** the title relies on ray-traced indirect light, which does not run without its structure builder.
  Our estimate fills some; a fill scaled by the title's own sky light (calibrated: shade/sun 2 to 4 %, sun about 50
  to 100 title units, sky 10 to 30) helps a little. Not solved.
- **Over-bright lamps at night:** lamps use shadow maps (the ray-traced shadow shaders never run), but with no bounce
  light at night exposure goes to its maximum and lamps clip; the estimate added a halo (a fixed cap of 20, no
  occlusion). Capped at 6x the frame mean now.
- **Lime vehicles:** the vehicle is drawn (shading, lights, plate right); only the paint shader's albedo is wrong,
  about sRGB (110-115, 190-194, 30-47), also with no pipeline being made. Leading lead: the view heap cap (section
  2). Ruled out: dropped G-buffer draws, target-format mismatches.
- **A character's hair strands** once exploded for a while after the translator fixes (the hair simulation compute
  uses wave and LDS operations): watched, not seen since.

## 8. Audio

- Opus decode and the DSP convolution run synchronously on the title's audio thread, which was 86 % busy (Opus about
  24 ms a frame): the likelier cause of choppy audio (inferred). Asynchronous Opus on workers is not done yet.
- The XMA decoder thread now runs at time-critical priority; in the next run no ring ran dry, the title's audio
  thread peaked at 42 %, the longest XMA pass was 16 ms at 126 voices (rings hold 92 ms).

## 9. Ideas not done yet

1. GPU read marks per heap slot (upstream VIctory 52d14b10 as the design): upload and refresh only what was read,
   evict by use stamp (least recently used above about 88 % of the budget down to 85 %, as upstream 69d1e8e7), and
   the queue flood and slot-pinned copies go away. Needs a translator change and a re-translate.
2. Replace copies with smaller ones when the title streams detail out (views asking for fewer levels than we hold).
3. Demote idle full copies under pressure (needs 1 for "idle").
4. Defragment texture blocks on the copy queue, or pool tiles for large textures.
5. Budget split: cap the card copies of title buffers and the mapped-buffer set, size the targets reserve from
   measured targets (1.1 to 1.4 GB).
6. Drop the system-memory side of card copies the card refreshes by DMA; carve staging from big upload buffers.
7. The view heap cap: a probe of what lives past slot 737,855 and a view map that remaps those slots (in progress).
8. The submitting thread's fixed cost per submission: card-step planning about 13 ms a frame, helper list reset and
   close 6 ms, wake and sleep calls about 10 ms, fork-join 4 ms.
9. Merge the 32-thread compute groups of the screen-probe pass to lift occupancy above 33 %.
10. Asynchronous Opus decode.
