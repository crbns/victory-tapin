# Summarises the per-second stats files (CSV text, .txt) in this folder the way README.md reports them.
#
#   python docs/benchmarks/summarise.py                     every data file here
#   python docs/benchmarks/summarise.py r24-20261128-024843.txt r21-20261128-002351.txt
#
# Only the Python standard library. "World" rows are seconds with 1,000 or more draws a frame (menus, videos
# and loading screens have a few draws and run at the title's own 30 or 60 fps, so they are left out).
import csv
import glob
import os
import statistics as st
import sys

BINS = [(4500, 6000), (6000, 7500), (7500, 9000), (9000, 10500), (10500, 12000)]


def num(row, col):
    try:
        return float(row[col])
    except (KeyError, TypeError, ValueError):
        return None


def pct(values, q):
    """Nearest-rank percentile (q in 0..1) of a list."""
    s = sorted(values)
    return s[int(round((len(s) - 1) * q))]


def fps_of(rows):
    """Frames over frame time: the average frame rate of those seconds."""
    frames = sum(int(r["frames"]) for r in rows)
    ms = sum(num(r, "avg_ms") * int(r["frames"]) for r in rows)
    return 1000.0 * frames / ms


def summarise(path):
    # A header repeats where a run reopened the file; such rows and empty rows are skipped.
    rows = [r for r in csv.DictReader(open(path, newline="")) if r["frames"].isdigit() and int(r["frames"]) > 0]
    world = [r for r in rows if (num(r, "draws") or 0) >= 1000]
    print(f"{os.path.basename(path)}")
    print(f"  rows {len(rows)} ({num(rows[0], 'seconds'):.0f}-{num(rows[-1], 'seconds'):.0f} s); "
          f"world rows {len(world)} ({num(world[0], 'seconds'):.0f}-{num(world[-1], 'seconds'):.0f} s)")
    fps = [num(r, "fps") for r in world]
    p95 = [num(r, "p95_ms") for r in world]
    print(f"  world: {fps_of(world):.1f} fps average at {st.mean(num(r, 'draws') for r in world):,.0f} draws a frame "
          f"(mean of rows); median second {st.median(fps):.1f} fps")
    print(f"  lows: 1st percentile of per-second fps {pct(fps, 0.01):.1f}; 95th percentile of per-second p95 "
          f"frame time {pct(p95, 0.95):.0f} ms; longest frame {max(num(r, 'max_ms') for r in world):.0f} ms")
    print(f"  CPU: preparing {st.median(num(r, 'cpu_prepare_ms') for r in world):.1f} ms a frame, waiting for the "
          f"card {st.median(num(r, 'gpu_wait_ms') for r in world):.1f} ms (medians)")
    mem = [r for r in world if num(r, "card_budget_mb")]
    if mem:
        used = [num(r, "card_used_mb") for r in mem]
        budget = [num(r, "card_budget_mb") for r in mem]
        shared = [num(r, "shared_used_mb") for r in mem]
        over = sum(1 for u, b in zip(used, budget) if u > b)
        print(f"  card memory (MB of 10^6 bytes): used median {st.median(used):,.0f}, most {max(used):,.0f}; budget "
              f"median {st.median(budget):,.0f}, lowest {min(budget):,.0f}; over budget {over} of {len(mem)} s; "
              f"shared median {st.median(shared):,.0f}, most {max(shared):,.0f}")
    for lo, hi in BINS:
        part = [r for r in world if lo <= num(r, "draws") < hi]
        if part:
            print(f"  {lo:>6,}-{hi:<6,} draws: {fps_of(part):5.1f} fps over {len(part):3d} s; "
                  f"1st pct second {pct([num(r, 'fps') for r in part], 0.01):4.1f} fps; "
                  f"median p95 {st.median(num(r, 'p95_ms') for r in part):3.0f} ms")


here = os.path.dirname(os.path.abspath(__file__))
paths = [p if os.path.exists(p) else os.path.join(here, p) for p in sys.argv[1:]] or sorted(
    glob.glob(os.path.join(here, "r*-2026*.txt")))
for p in paths:
    summarise(p)
