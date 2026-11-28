//! `VICTORY_HEAP_CAP_PROBE=1` (off by default): what the title has in the
//! view-heap slots the host heap has no slot of its own for, and which draws
//! reach them.
//!
//! The *cap* is the first title slot without a host slot at its own index:
//! the host heap's title count on a capped host without the view map
//! (737,855 on NVIDIA), the map's window with it (`VICTORY_VIEW_REMAP=1`).
//! Once a second, one line `heap cap probe:` with
//!
//! - the title's records written at slots from the cap on (by the heap sync's
//!   changed pages and by descriptor calls; a record counts when it differs
//!   from the one last seen there), the highest slot written, how many slots
//!   from the cap on hold a view now;
//! - what was written there, by kind (constant buffer views by size, buffer
//!   views, textures by format and size, placed views by shape), top 8;
//! - the slot ranges (of 16,384) written most, top 6, each with its writes
//!   and the views it holds;
//! - draws and dispatches: those whose tables reach past the cap (exact),
//!   those whose shaders pick views from the heap by an index they compute
//!   (their programs have the heap among their parameters), and of a sample
//!   of the latter (1 in 8) those whose small constant buffers or root
//!   constants hold a word that is a slot past the cap with a view there (an
//!   estimate of the picks: the index may come from a bigger buffer, or a
//!   word may be such a number by chance);
//! - with the view map: its pool slots lent, given back, refused, in use,
//!   free and never lent.
//!
//! The probe reads the title's records itself (and keeps the last seen key
//! of each slot from the cap on, 8 bytes a slot): it costs the sync's thread
//! the pages past the cap once more.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Whether the probe runs (`VICTORY_HEAP_CAP_PROBE=1`).
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_HEAP_CAP_PROBE").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!("VICTORY_HEAP_CAP_PROBE=1: a 'heap cap probe:' line a second");
        }
        on
    })
}

/// Slots a range of the line covers.
const RANGE: u32 = 1 << 14;

#[derive(Default)]
struct Probe {
    /// The first slot without a host slot of its own; the title's slots.
    cap: u32,
    title: u32,
    /// Per slot from the cap on: the record's key last seen (0: no view).
    seen: Vec<u64>,
    /// Slots from the cap on that hold a view now.
    live: u64,
    /// Per range: views held now.
    live_in: HashMap<u32, u64>,
    // Since the last line:
    writes: u64,
    by_call: u64,
    cleared: u64,
    highest: u32,
    highest_ever: u32,
    kinds: HashMap<String, u64>,
    ranges: HashMap<u32, u64>,
    last: Option<std::time::Instant>,
    /// Heap syncs looked at ([`SAMPLE`]): each looks at one changed page in
    /// [`SAMPLE`], in turn.
    round: u64,
    /// Nanoseconds the probe took since the last line.
    spent: u64,
}

/// One changed 64 KiB page of the heap in this many is read by a heap sync
/// (in turn, so every page is seen every [`SAMPLE`] syncs); the counts of
/// writes on the line are scaled up by it. Run r23 (logs 20261128-022832):
/// reading and sorting out every changed page past the window took the
/// sync's thread some 35 ms a frame.
const SAMPLE: u64 = 8;
/// One write in this many is sorted out by kind (a view lookup and a string).
const KIND_SAMPLE: u64 = 16;

static PROBE: Mutex<Option<Probe>> = Mutex::new(None);

/// Draws and dispatches since the last line: all, with tables past the cap,
/// picking from the heap, of those sampled, of those naming a slot past the cap.
pub(crate) static DRAWS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

fn probe() -> std::sync::MutexGuard<'static, Option<Probe>> {
    PROBE.lock().unwrap_or_else(|e| e.into_inner())
}

/// A host view heap was made: `cap` its first title slot without a host slot
/// of its own, `title` the title's slots.
pub(crate) fn heap_made(cap: u32, title: u32) {
    if !on() {
        return;
    }
    // `VICTORY_HEAP_CAP_PROBE_FROM=<slot>`: look from there instead (0: the
    // whole heap, to see how many views the title holds in all).
    let cap = std::env::var("VICTORY_HEAP_CAP_PROBE_FROM").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(cap).min(title);
    tracing::info!(cap, title, past = title.saturating_sub(cap), "heap cap probe: title slots from {cap} on have no host slot of their own");
    let mut guard = probe();
    // The title's big heap (a smaller one made later does not replace it).
    if guard.as_ref().is_some_and(|p| p.title > title) {
        return;
    }
    CAP.store(cap, Relaxed);
    *guard = Some(Probe {
        cap,
        title,
        seen: vec![0; title.saturating_sub(cap) as usize],
        ..Default::default()
    });
}

/// The first title slot without a host slot of its own (`u32::MAX`: no probe).
pub(crate) fn cap() -> u32 {
    CAP.load(Relaxed)
}

/// [`cap`], read by draws without the probe's lock.
static CAP: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);

/// What a record is, for the line.
fn kind_of(tag: u32, i: u32, generation: u32) -> String {
    use super::View;
    if tag != super::VIEW_TAG {
        return "no view".into();
    }
    let Some(view) = super::view_at(i, generation) else {
        return "stale view".into();
    };
    #[cfg(windows)]
    let texture = |r: usize| {
        crate::resource::texture_kind(r as crate::object::This).map(|(w, h, f)| format!("{w}x{h} f{f}"))
    };
    #[cfg(not(windows))]
    let texture = |_: usize| None::<String>;
    let buffer = |r: usize| {
        #[cfg(windows)]
        return crate::resource::buffer_bytes(r as crate::object::This).is_some();
        #[cfg(not(windows))]
        {
            let _ = r;
            false
        }
    };
    match view {
        View::Constant(_, size) => format!("cbv {}", size.next_power_of_two()),
        View::Shader(r, _) if buffer(r) => "srv buffer".into(),
        View::Unordered(r, ..) if buffer(r) => "uav buffer".into(),
        View::Shader(r, _) => format!("srv texture {}", texture(r).unwrap_or_else(|| "(not 2D)".into())),
        View::Unordered(r, ..) => format!("uav texture {}", texture(r).unwrap_or_else(|| "(not 2D)".into())),
        View::Placed(uav, r, _) => {
            let what = if uav { "placed uav" } else { "placed srv" };
            if r[0] == 1 {
                format!("{what} buffer")
            } else {
                format!("{what} dim{} {}x{} f{}", r[0], u64::from(r[4]) | u64::from(r[5]) << 32, r[6], r[8])
            }
        }
        View::Sampler(_) | View::ConsoleSampler(_) => "sampler".into(),
    }
}

impl Probe {
    fn note(&mut self, index: u32, words: [u32; 3], by_call: bool) {
        let Some(at) = index.checked_sub(self.cap).filter(|&at| (at as usize) < self.seen.len()) else {
            return;
        };
        let [tag, i, generation] = words;
        let key = if tag == super::VIEW_TAG { u64::from(generation) << 32 | u64::from(i) } else { 0 };
        let was = std::mem::replace(&mut self.seen[at as usize], key);
        if was == key {
            return;
        }
        let range = index / RANGE;
        match (was != 0, key != 0) {
            (false, true) => {
                self.live += 1;
                *self.live_in.entry(range).or_default() += 1;
            }
            (true, false) => {
                self.live = self.live.saturating_sub(1);
                if let Some(n) = self.live_in.get_mut(&range) {
                    *n = n.saturating_sub(1);
                }
                self.cleared += 1;
            }
            _ => {}
        }
        if key == 0 {
            return;
        }
        self.writes += 1;
        self.by_call += u64::from(by_call);
        self.highest = self.highest.max(index);
        self.highest_ever = self.highest_ever.max(index);
        *self.ranges.entry(range).or_default() += 1;
        if self.writes % KIND_SAMPLE == 0 && self.kinds.len() < 4096 {
            *self.kinds.entry(kind_of(tag, i, generation)).or_default() += KIND_SAMPLE;
        }
    }
}

/// A descriptor call wrote title slot `index` (its record at `handle`).
pub(crate) fn by_call(index: u32, handle: u64) {
    if !on() || handle == 0 || index < CAP.load(Relaxed) {
        return;
    }
    let mut guard = probe();
    let Some(p) = guard.as_mut() else { return };
    if index < p.cap {
        return;
    }
    // SAFETY: a descriptor slot in title memory.
    let words = unsafe { (handle as *const [u32; 3]).read_unaligned() };
    p.note(index, words, true);
}

/// The heap sync found title memory `from..to` of the view heap at `start`
/// (`step` bytes a record) changed: the records from the cap on are looked at.
#[cfg(windows)]
pub(crate) fn changed(start: u64, step: u64, ranges: &[(usize, usize)]) {
    let began = std::time::Instant::now();
    let mut guard = probe();
    let Some(p) = guard.as_mut() else { return };
    p.round += 1;
    let round = p.round;
    let cap_at = start + u64::from(p.cap) * step;
    let end_at = start + u64::from(p.title) * step;
    let mut bytes = Vec::new();
    for &(from, to) in ranges {
        // (This sync's pages alone.)
        if (from as u64 / 0x10000 + round) % SAMPLE != 0 {
            continue;
        }
        let from = (from as u64).max(cap_at);
        let to = (to as u64).min(end_at);
        if from >= to {
            continue;
        }
        // Whole records only.
        let first = (from - start).div_ceil(step);
        let last = (to - start) / step;
        if first >= last {
            continue;
        }
        let lead = start + first * step;
        bytes.resize(((last - first) * step) as usize, 0);
        if !crate::host::read_into(lead as *const u8, &mut bytes) {
            continue;
        }
        for k in 0..(last - first) {
            let at = (k * step) as usize;
            let word = |n: usize| u32::from_le_bytes(bytes[at + 4 * n..at + 4 * n + 4].try_into().unwrap_or_default());
            p.note((first + k) as u32, [word(0), word(1), word(2)], false);
        }
    }
    p.spent += began.elapsed().as_nanos() as u64;
}

/// Once a second: the line (`map`: the view map's counts and census, if any).
pub(crate) fn line(map: Option<([u64; 5], (u32, u32, u32, u32))>) {
    let mut guard = probe();
    let Some(p) = guard.as_mut() else { return };
    let now = std::time::Instant::now();
    let Some(last) = p.last else {
        p.last = Some(now);
        return;
    };
    let secs = now.duration_since(last).as_secs_f64();
    if secs < 1.0 {
        return;
    }
    p.last = Some(now);
    let mut kinds: Vec<(String, u64)> = p.kinds.drain().collect();
    kinds.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let kinds: Vec<String> = kinds.iter().take(8).map(|(k, n)| format!("{n} {k}")).collect();
    let mut ranges: Vec<(u32, u64)> = p.ranges.drain().collect();
    ranges.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let ranges: Vec<String> = ranges
        .iter()
        .take(6)
        .map(|&(r, n)| {
            let live = p.live_in.get(&r).copied().unwrap_or(0);
            format!("{}-{}: {} written, {live} views", r * RANGE, (r + 1) * RANGE - 1, n * SAMPLE)
        })
        .collect();
    let draws = DRAWS.each_ref().map(|n| n.swap(0, Relaxed));
    let map_text = match map {
        Some(([lent, back, refused, peak, shared], (used, free, fresh, distinct))) => format!(
            "; view map pool: {used} in use (peak {peak}; {distinct} of them shared by descriptor), {free} free or waiting, {fresh} never used; since start {lent} title slots placed ({shared} into a slot holding the same descriptor), {back} pool slots given back, {refused} writes refused"
        ),
        None => String::new(),
    };
    let spent_ms = std::mem::take(&mut p.spent) as f64 / 1e6;
    tracing::info!(
        "heap cap probe: {:.1} s ({spent_ms:.1} ms of the probe's own), slots from {} on (writes and clears estimated from 1 changed page in {SAMPLE}, kinds from 1 write in {KIND_SAMPLE}): {} records written ({} by calls), {} cleared, highest {} (ever {}), {} hold a view now; kinds [{}]; ranges [{}]; draws {} of which tables past the cap {}, picking from the heap {}, sampled {}, naming a slot past the cap {}{}",
        secs,
        p.cap,
        (p.writes - p.by_call) * SAMPLE + p.by_call,
        p.by_call,
        p.cleared * SAMPLE,
        p.highest,
        p.highest_ever,
        p.live,
        kinds.join(", "),
        ranges.join("; "),
        draws[0],
        draws[1],
        draws[2],
        draws[3],
        draws[4],
        map_text
    );
    p.writes = 0;
    p.by_call = 0;
    p.cleared = 0;
    p.highest = 0;
}

/// Of the words of a draw's small buffers and root constants, whether one
/// names a slot from `cap` to `title` (exclusive) that holds a view.
pub(crate) fn names_past(words: &[u32]) -> bool {
    let guard = probe();
    let Some(p) = guard.as_ref() else { return false };
    words.iter().any(|&w| {
        w.checked_sub(p.cap)
            .and_then(|at| p.seen.get(at as usize))
            .is_some_and(|&k| k != 0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_past_the_cap_are_counted_once_per_change() {
        let mut p = Probe { cap: 10, title: 20, seen: vec![0; 10], ..Default::default() };
        let tag = super::super::VIEW_TAG;
        p.note(5, [tag, 1, 1], false);
        assert_eq!(p.writes, 0, "below the cap");
        p.note(12, [tag, 1, 1], false);
        p.note(12, [tag, 1, 1], true);
        assert_eq!((p.writes, p.by_call, p.live), (1, 0, 1));
        p.note(12, [tag, 1, 2], true);
        assert_eq!((p.writes, p.by_call, p.live), (2, 1, 1));
        p.note(12, [0, 0, 0], false);
        assert_eq!((p.writes, p.cleared, p.live), (2, 1, 0));
        p.note(25, [tag, 1, 1], false);
        assert_eq!(p.highest, 12, "past the title's slots: not counted");
    }
}
