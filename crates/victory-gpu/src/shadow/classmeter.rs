//! `VICTORY_CLASS_METER=1`: the refresh work of host copies by buffer
//! class (memory plan, Checkpoint 0 item 2). Off by default; off, every
//! hook is one relaxed load.
//!
//! A copy's class ([`class_of`], first that fits):
//! - `placed`: title memory in place (`crate::inplace`, `crate::port`):
//!   nothing is copied, a check says "nothing new" at once;
//! - `window`: a window of title memory outside buffers (any backing);
//! - `bar_ro`, `bar_rw`: a write-combined title buffer mapped in card memory
//!   the CPU maps (`VICTORY_WC_BAR`), made without and with unordered access
//!   (shaders may not, may write it);
//! - `unwatched`: neither the write watch nor the guards know the memory:
//!   every refresh copies its whole range;
//! - `guarded`: tracked by read-only guards (physical-page views), not by the
//!   kernel's write watch;
//! - `card`: two sides, the card's and a CPU side in the PC's memory
//!   ("a buffer's host copy is in the card's memory"), write-watched (or not
//!   asked yet);
//! - `pc`: one side, in the PC's memory, write-watched (or not asked yet);
//! - `texture`: texture refreshes due in the same flushes (their bytes and
//!   thread time are the CSV's `texture_mb` and `texture_ms`).
//!
//! What is counted, and where:
//! - candidates: the ranges a flush considers ([`flush`], at the flush, on the
//!   submitting thread: `Batch::refresh_front`, `Batch::flush`,
//!   `Batch::refresh_ahead`, `Batch::flush_one`, the by-address landings);
//!   "clean": candidates that copied nothing (left out before the refresh
//!   or found nothing in it), candidates less those that copied;
//! - bytes refreshed and refreshes ([`refreshed`], in `Batch::update`, on the
//!   threads: relaxed adds, no clock);
//! - CPU time: the wall time of each flush ([`end`]), shared among the
//!   classes of its candidates by an estimate of their cost (a clean check
//!   [`CHECK_PS`], a byte copied [`BYTE_PS`], the textures' own thread time).
//!   Not timed per span: the meter stays off the threads' clocks;
//! - submit waits: the settles of flights a submission waits for because its
//!   refreshes lie under their shader writes ([`stale_wait`]), shared among
//!   the stale copies' classes by count;
//! - under flight: refreshes that wrote bytes into a copy the card reads
//!   where it is (one side: not `card`) while a submission sent before that
//!   named it (`Batch::add`, [`named`]) had not completed at the flush's
//!   start: each would need a replacement of its own (Checkpoint 2). Their
//!   bytes, the title bytes of those copies, and the most such title bytes in
//!   one flush;
//! - pool: the card memory charged now, by class (the copies' card budget,
//!   `card_limits`, which mapped and two-sided copies share; windows' own);
//! - cap fallbacks since the start: write-combined buffers [`wc_bar`] would
//!   have mapped and that got another copy ([`bar_fallback`]), of them those
//!   past `VICTORY_WC_BAR_MB`, and big buffers refused a card copy;
//! - readback: bytes put back into title memory from shader writes
//!   ([`back`], at the copy-back's per-range sums).
//!
//! Output: columns appended to `VICTORY_STATS` ([`columns`], [`fields`]; empty
//! with the meter off) and a log line every five seconds.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::Mutex;

use super::Shadow;

pub(crate) const BAR_RO: usize = 0;
pub(crate) const BAR_RW: usize = 1;
pub(crate) const CARD: usize = 2;
pub(crate) const GUARDED: usize = 3;
pub(crate) const PC: usize = 4;
pub(crate) const UNWATCHED: usize = 5;
pub(crate) const WINDOW: usize = 6;
pub(crate) const PLACED: usize = 7;
pub(crate) const TEXTURE: usize = 8;
/// Classes of buffers (all but `TEXTURE`).
pub(crate) const BUFFERS: usize = 8;
const NC: usize = 9;
pub(crate) const NAMES: [&str; NC] = ["bar_ro", "bar_rw", "card", "guarded", "pc", "unwatched", "window", "placed", "texture"];

// Per class, monotonic (`take` keeps the last values and takes differences).
const CAND: usize = 0;
const GUARD: usize = 1;
const UPDATES: usize = 2;
const COPIED: usize = 3;
const BYTES: usize = 4;
const ATTR_NS: usize = 5;
const BACK: usize = 6;
const BACK_RANGES: usize = 7;
const WAITS: usize = 8;
const WAIT_NS: usize = 9;
const AIR: usize = 10;
const AIR_BYTES: usize = 11;
const AIR_LEN: usize = 12;
const NF: usize = 13;

// Global, monotonic.
const G_FLUSHES: usize = 0;
const G_FLUSH_NS: usize = 1;
const G_UNATTR_NS: usize = 2;
const G_FALLBACK_RO: usize = 3;
const G_FALLBACK_RW: usize = 4;
const NG: usize = 5;

static C: [[AtomicU64; NF]; NC] = [const { [const { AtomicU64::new(0) }; NF] }; NC];
static G: [AtomicU64; NG] = [const { AtomicU64::new(0) }; NG];
/// The most title bytes of copies written under flight in one flush, since
/// the last row (swapped).
static AIR_PEAK: AtomicU64 = AtomicU64::new(0);
/// Those of the flush going on.
static FLUSH_AIR_LEN: AtomicU64 = AtomicU64::new(0);
/// The host fence's completed value at the latest flush's start.
static COMPLETED: AtomicU64 = AtomicU64::new(0);
/// Card memory of mapped copies shaders may write, alive (bytes).
static BAR_RW_LIVE: AtomicU64 = AtomicU64::new(0);

/// A clean check's estimated cost, picoseconds (r28: 21.15 ms on all threads
/// for 6,065 checks a frame).
pub(crate) const CHECK_PS: f64 = 3.5e6;
/// A byte copied, picoseconds (r28: 56.9 MB in 20.5 ms, about 2.8 GB/s).
pub(crate) const BYTE_PS: f64 = 350.0;

/// 0: not read yet, 1: off, 2: on.
static STATE: AtomicU8 = AtomicU8::new(0);

/// Whether `VICTORY_CLASS_METER=1`.
#[inline]
pub(crate) fn on() -> bool {
    match STATE.load(Ordering::Relaxed) {
        2 => true,
        1 => false,
        _ => read_switch(),
    }
}

#[cold]
fn read_switch() -> bool {
    let on = std::env::var_os("VICTORY_CLASS_METER").is_some_and(|v| v == "1");
    STATE.store(if on { 2 } else { 1 }, Ordering::Relaxed);
    on
}

/// A copy's meter state: whether it is a mapped copy shaders may write (and
/// the card memory it is charged), and the fences of the two latest
/// submissions that named it, older first ([`named`]).
#[derive(Default)]
pub(crate) struct Slot {
    unordered: bool,
    charged: u64,
    named: [AtomicU64; 2],
    /// shader writes declared
    /// in the copy, since it was made: declarations, bytes, unordered-access
    /// declarations of (nearly) the whole of a copy of 1 MiB or more, others
    /// to the copy's end (root views, which have no size), bytes left on the
    /// card (never compared or put back), declarations by the card's own
    /// copies (not unordered access); and bytes of shader writes found and
    /// put back into title memory.
    pub(super) declared: [AtomicU64; 6],
    pub(super) back: AtomicU64,
}

impl Slot {
    /// Of a copy mapped for [`super::wc_bar`]: `unordered`, shaders may write
    /// it; `bytes` of card memory.
    pub(super) fn bar(unordered: bool, bytes: u64) -> Slot {
        let charged = if unordered { bytes } else { 0 };
        BAR_RW_LIVE.fetch_add(charged, Ordering::Relaxed);
        Slot { unordered, charged, named: Default::default(), declared: Default::default(), back: AtomicU64::new(0) }
    }

    /// Whether it is a mapped copy shaders may write.
    pub(super) fn unordered(&self) -> bool {
        self.unordered
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if self.charged != 0 {
            BAR_RW_LIVE.fetch_sub(self.charged, Ordering::Relaxed);
        }
    }
}

/// The class of a copy with these properties (see the module).
pub(crate) fn class_from(placed: bool, window: bool, mapped: bool, unordered: bool, watched: u8, card: bool) -> usize {
    if placed {
        PLACED
    } else if window {
        WINDOW
    } else if mapped {
        if unordered { BAR_RW } else { BAR_RO }
    } else if watched == super::NOT_WATCHED {
        UNWATCHED
    } else if watched == super::GUARDED {
        GUARDED
    } else if card {
        CARD
    } else {
        PC
    }
}

/// The class of `s` now (its watch state can change).
pub(super) fn class_of(s: &Shadow) -> usize {
    class_from(
        s.place.is_some(),
        s.window,
        s.mapped,
        s.meter.unordered,
        s.watched.load(Ordering::Relaxed),
        s.card.is_some(),
    )
}

/// The submission being prepared names `s` (its lists read it): from
/// `Batch::add`, on the submitting thread.
#[inline]
pub(crate) fn named(s: &Shadow) {
    if !on() || s.card.is_some() || s.place.is_some() {
        return;
    }
    let now = super::PREPARING_FENCE.load(Ordering::Relaxed);
    let last = s.meter.named[1].load(Ordering::Relaxed);
    if last != now {
        s.meter.named[0].store(last, Ordering::Relaxed);
        s.meter.named[1].store(now, Ordering::Relaxed);
    }
}

/// A refresh of `s` (`Batch::update`) copied `bytes`.
#[inline]
pub(crate) fn refreshed(s: &Shadow, bytes: usize) {
    if !on() {
        return;
    }
    let c = class_of(s);
    C[c][UPDATES].fetch_add(1, Ordering::Relaxed);
    if bytes == 0 {
        return;
    }
    C[c][COPIED].fetch_add(1, Ordering::Relaxed);
    C[c][BYTES].fetch_add(bytes as u64, Ordering::Relaxed);
    if s.card.is_some() || s.place.is_some() {
        return;
    }
    // The latest submission before this one that named the copy.
    let now = super::PREPARING_FENCE.load(Ordering::Relaxed);
    let last = s.meter.named[1].load(Ordering::Relaxed);
    let target = if last >= now { s.meter.named[0].load(Ordering::Relaxed) } else { last };
    if target != 0 && target > COMPLETED.load(Ordering::Relaxed) {
        C[c][AIR].fetch_add(1, Ordering::Relaxed);
        C[c][AIR_BYTES].fetch_add(bytes as u64, Ordering::Relaxed);
        C[c][AIR_LEN].fetch_add(s.len, Ordering::Relaxed);
        FLUSH_AIR_LEN.fetch_add(s.len, Ordering::Relaxed);
    }
}

/// `bytes` of shader writes in `s` went back into title memory.
#[inline]
pub(crate) fn back(s: &Shadow, bytes: u64) {
    super::readprobe::back(s, bytes);
    if !on() {
        return;
    }
    let c = class_of(s);
    C[c][BACK].fetch_add(bytes, Ordering::Relaxed);
    C[c][BACK_RANGES].fetch_add(1, Ordering::Relaxed);
}

/// `n` texture refreshes due in a flush that [`flush`] does not see
/// (`Batch::refresh_textures`).
#[inline]
pub(crate) fn textures_due(n: usize) {
    if on() && n > 0 {
        C[TEXTURE][CAND].fetch_add(n as u64, Ordering::Relaxed);
    }
}

/// A write-combined buffer [`super::wc_bar`] would have mapped got another
/// copy (no room under the caps or the budget). Counted always: rare.
pub(crate) fn bar_fallback(unordered: bool) {
    G[if unordered { G_FALLBACK_RW } else { G_FALLBACK_RO }].fetch_add(1, Ordering::Relaxed);
}

/// A flush being metered ([`flush`], [`end`]).
pub(crate) struct Flush {
    began: std::time::Instant,
    cand: [u32; NC],
    bytes: [u64; BUFFERS],
}

/// A flush of `copies` (and `textures` texture refreshes) begins: their
/// classes are counted, and the fence's completed value read once. `None`
/// with the meter off (the iterator is not walked).
pub(crate) fn flush<'a>(copies: impl IntoIterator<Item = &'a Arc<Shadow>>, textures: usize) -> Option<Flush> {
    if !on() {
        return None;
    }
    COMPLETED.store(crate::host::completed_fence(), Ordering::Relaxed);
    FLUSH_AIR_LEN.store(0, Ordering::Relaxed);
    let mut cand = [0u32; NC];
    let mut guard = [0u32; NC];
    for s in copies {
        let c = class_of(s);
        cand[c] += 1;
        guard[c] += u32::from(s.watched.load(Ordering::Relaxed) == super::GUARDED);
    }
    cand[TEXTURE] = textures as u32;
    for c in 0..NC {
        if cand[c] > 0 {
            C[c][CAND].fetch_add(u64::from(cand[c]), Ordering::Relaxed);
        }
        if guard[c] > 0 {
            C[c][GUARD].fetch_add(u64::from(guard[c]), Ordering::Relaxed);
        }
    }
    let bytes = std::array::from_fn(|c| C[c][BYTES].load(Ordering::Relaxed));
    Some(Flush { began: std::time::Instant::now(), cand, bytes })
}

/// The flush is done: its wall time is shared among its classes.
/// `texture_us`: the textures' own thread time in it.
pub(crate) fn end(flush: Option<Flush>, texture_us: u64) {
    let Some(f) = flush else {
        return;
    };
    let ns = f.began.elapsed().as_nanos() as u64;
    let bytes: [u64; BUFFERS] = std::array::from_fn(|c| C[c][BYTES].load(Ordering::Relaxed).saturating_sub(f.bytes[c]));
    let shares = split(ns, &f.cand, &bytes, texture_us);
    match shares {
        Some(shares) => {
            for (c, &share) in shares.iter().enumerate() {
                if share > 0 {
                    C[c][ATTR_NS].fetch_add(share, Ordering::Relaxed);
                }
            }
        }
        None => {
            G[G_UNATTR_NS].fetch_add(ns, Ordering::Relaxed);
        }
    }
    G[G_FLUSHES].fetch_add(1, Ordering::Relaxed);
    G[G_FLUSH_NS].fetch_add(ns, Ordering::Relaxed);
    AIR_PEAK.fetch_max(FLUSH_AIR_LEN.swap(0, Ordering::Relaxed), Ordering::Relaxed);
}

/// `ns` of a flush shared by estimated cost: `None` if nothing in it cost
/// anything.
pub(crate) fn split(ns: u64, cand: &[u32; NC], bytes: &[u64; BUFFERS], texture_us: u64) -> Option<[u64; NC]> {
    let mut w = [0.0f64; NC];
    for c in 0..BUFFERS {
        // A copy in place answers at once.
        let check = if c == PLACED { CHECK_PS / 20.0 } else { CHECK_PS };
        w[c] = f64::from(cand[c]) * check + bytes[c] as f64 * BYTE_PS;
    }
    w[TEXTURE] = texture_us as f64 * 1e6;
    let sum: f64 = w.iter().sum();
    if sum <= 0.0 {
        return None;
    }
    Some(std::array::from_fn(|c| (ns as f64 * w[c] / sum).round() as u64))
}

/// A settle of flights for stale refreshes ([`stale_wait`]).
pub(crate) struct Wait {
    began: std::time::Instant,
    count: [u32; NC],
}

/// A submission waits for flights because these refreshes lie under their
/// shader writes (`Host::settle_stale`); the wait ends when this is dropped.
pub(crate) fn stale_wait(stale: &[(Arc<Shadow>, usize, usize)]) -> Option<Wait> {
    if !on() || stale.is_empty() {
        return None;
    }
    let mut count = [0u32; NC];
    for (s, ..) in stale {
        count[class_of(s)] += 1;
    }
    Some(Wait { began: std::time::Instant::now(), count })
}

impl Drop for Wait {
    fn drop(&mut self) {
        let ns = self.began.elapsed().as_nanos() as u64;
        let all: u32 = self.count.iter().sum();
        for (c, &n) in self.count.iter().enumerate() {
            if n > 0 {
                C[c][WAITS].fetch_add(1, Ordering::Relaxed);
                C[c][WAIT_NS].fetch_add(ns * u64::from(n) / u64::from(all), Ordering::Relaxed);
            }
        }
    }
}

/// The card memory charged now, MB of 10^6 bytes: mapped read-only, mapped
/// shader-writable, two sides' card sides, their "before" twins, windows on
/// the card; and the most the copies may take ([`super::card_limits`]).
fn pool() -> [u64; 6] {
    let bar = super::WC_BAR_LIVE[super::WCL_ALIVE_BYTES].load(Ordering::Relaxed);
    let rw = BAR_RW_LIVE.load(Ordering::Relaxed).min(bar);
    let card = super::CARD_BYTES[0].load(Ordering::Relaxed).saturating_sub(bar);
    let twins = super::CARD_BYTES[1].load(Ordering::Relaxed);
    let windows =
        super::WINDOW_CARD_BYTES.load(Ordering::Relaxed) + super::WINDOW_MAPPED_BYTES.load(Ordering::Relaxed);
    let most = super::card_limits().1;
    [bar - rw, rw, card, twins, windows, most]
}

/// Cap fallbacks since the start: mapped buffers refused (read-only,
/// shader-writable), of all those past `VICTORY_WC_BAR_MB`, big buffers
/// refused a card copy for room.
fn fallbacks() -> [u64; 4] {
    [
        G[G_FALLBACK_RO].load(Ordering::Relaxed),
        G[G_FALLBACK_RW].load(Ordering::Relaxed),
        super::WC_BAR_LIVE[super::WCL_CAPPED].load(Ordering::Relaxed),
        super::CARD_REFUSED[0].load(Ordering::Relaxed),
    ]
}

/// The meter's per-second state.
struct State {
    /// The counters as last taken.
    prev: [[u64; NF]; NC],
    prev_g: [u64; NG],
    /// The last second, per frame, for the row.
    last: Option<Second>,
    /// The sums since the last log line.
    five: [[u64; NF]; NC],
    five_g: [u64; NG],
    five_frames: f64,
    five_peak: u64,
    logged: Option<std::time::Instant>,
}

static STATE_OF: Mutex<State> = Mutex::new(State {
    prev: [[0; NF]; NC],
    prev_g: [0; NG],
    last: None,
    five: [[0; NF]; NC],
    five_g: [0; NG],
    five_frames: 0.0,
    five_peak: 0,
    logged: None,
});

/// A second's numbers for the row.
#[derive(Clone, Copy)]
pub(crate) struct Second {
    /// Per frame: per class [`FIELDS`] (texture: candidates and ms only).
    per_class: [[f64; 7]; NC],
    /// Per frame: flushes, their ms, MB written under flight, title MB of
    /// those copies; and the most title MB under flight in one flush.
    flushes: [f64; 5],
    pool: [u64; 6],
    fallbacks: [u64; 4],
}

/// A class's per-frame numbers in a [`Second`], in this order.
const FIELDS: [&str; 7] = ["cand", "clean", "mb", "ms", "back_mb", "wait_ms", "air"];

/// The per-frame numbers of `d`, counter differences over `frames`.
fn per_frame(d: &[[u64; NF]; NC], g: &[u64; NG], peak: u64, frames: f64, pool: [u64; 6], fallbacks: [u64; 4]) -> Second {
    let f = frames.max(1.0);
    let per_class = std::array::from_fn(|c| {
        let v = |i: usize| d[c][i] as f64 / f;
        [
            v(CAND),
            d[c][CAND].saturating_sub(d[c][COPIED]) as f64 / f,
            v(BYTES) / 1e6,
            v(ATTR_NS) / 1e6,
            v(BACK) / 1e6,
            v(WAIT_NS) / 1e6,
            v(AIR),
        ]
    });
    let air_bytes: u64 = (0..NC).map(|c| d[c][AIR_BYTES]).sum();
    let air_len: u64 = (0..NC).map(|c| d[c][AIR_LEN]).sum();
    Second {
        per_class,
        flushes: [
            g[G_FLUSHES] as f64 / f,
            g[G_FLUSH_NS] as f64 / 1e6 / f,
            air_bytes as f64 / 1e6 / f,
            air_len as f64 / 1e6 / f,
            peak as f64 / 1e6,
        ],
        pool,
        fallbacks,
    }
}

/// Takes the second's counters (from the frame meter, once a second, with
/// `frames` frames in it), for the row; every five seconds or so, the line.
pub(crate) fn take(frames: f64) {
    if !on() {
        return;
    }
    let now: [[u64; NF]; NC] = std::array::from_fn(|c| std::array::from_fn(|i| C[c][i].load(Ordering::Relaxed)));
    let now_g: [u64; NG] = std::array::from_fn(|i| G[i].load(Ordering::Relaxed));
    let peak = AIR_PEAK.swap(0, Ordering::Relaxed);
    let mut state = STATE_OF.lock().unwrap_or_else(|e| e.into_inner());
    let d: [[u64; NF]; NC] = std::array::from_fn(|c| std::array::from_fn(|i| now[c][i].wrapping_sub(state.prev[c][i])));
    let dg: [u64; NG] = std::array::from_fn(|i| now_g[i].wrapping_sub(state.prev_g[i]));
    (state.prev, state.prev_g) = (now, now_g);
    let (pool, fallbacks) = (pool(), fallbacks());
    state.last = Some(per_frame(&d, &dg, peak, frames, pool, fallbacks));
    for c in 0..NC {
        for i in 0..NF {
            state.five[c][i] += d[c][i];
        }
    }
    for i in 0..NG {
        state.five_g[i] += dg[i];
    }
    state.five_frames += frames;
    state.five_peak = state.five_peak.max(peak);
    let logged = *state.logged.get_or_insert_with(std::time::Instant::now);
    let seconds = logged.elapsed().as_secs_f64();
    if seconds < 4.9 {
        return;
    }
    let five = per_frame(&state.five, &state.five_g, state.five_peak, state.five_frames, pool, fallbacks);
    let guarded: [f64; NC] =
        std::array::from_fn(|c| state.five[c][GUARD] as f64 / (state.five[c][CAND].max(1)) as f64 * 100.0);
    let updates: [f64; NC] = std::array::from_fn(|c| state.five[c][UPDATES] as f64 / state.five_frames.max(1.0));
    state.five = [[0; NF]; NC];
    state.five_g = [0; NG];
    state.five_frames = 0.0;
    state.five_peak = 0;
    state.logged = Some(std::time::Instant::now());
    drop(state);
    tracing::info!("{}", line_text(&five, &guarded, &updates, seconds));
}

/// The log line of `s` (per frame over `seconds`).
fn line_text(s: &Second, guarded: &[f64; NC], updates: &[f64; NC], seconds: f64) -> String {
    use std::fmt::Write as _;
    let mut text = format!("refresh work by buffer class, per frame over {seconds:.1} s (VICTORY_CLASS_METER=1):");
    let mut any = false;
    for c in 0..BUFFERS {
        let [cand, clean, mb, ms, back, wait, air] = s.per_class[c];
        if cand + mb + back + wait + air <= 0.0 {
            continue;
        }
        any = true;
        let _ = write!(
            text,
            " {} {cand:.0} candidates ({:.0}% clean, {:.0}% guarded, {:.0} refreshes run), {mb:.2} MB, {ms:.2} ms; \
             back {back:.3} MB; waits {wait:.2} ms; {air:.1} under flight;",
            NAMES[c],
            if cand > 0.0 { clean / cand * 100.0 } else { 0.0 },
            guarded[c],
            updates[c],
        );
    }
    let [tex_cand, _, _, tex_ms, ..] = s.per_class[TEXTURE];
    if !any {
        text.push_str(" no copies refreshed;");
    }
    let [flushes, flush_ms, air_mb, air_len_mb, air_peak_mb] = s.flushes;
    let [bar_ro, bar_rw, card, twins, windows, most] = s.pool.map(|b| b as f64 / 1e6);
    let [fb_ro, fb_rw, capped, refused] = s.fallbacks;
    let _ = write!(
        text,
        " textures {tex_cand:.0} due, {tex_ms:.2} ms; {flushes:.1} flushes taking {flush_ms:.2} ms (the ms of each class are \
         its estimated share of them); under flight {air_mb:.2} MB written into copies of {air_len_mb:.1} MB (most in one \
         flush {air_peak_mb:.1} MB); card memory charged: mapped read-only {bar_ro:.0} MB, mapped shader-writable {bar_rw:.0} \
         MB, two-sided {card:.0} MB (+{twins:.0} MB before-twins), windows {windows:.0} MB, copies' most {most:.0} MB; \
         fallbacks since the start: {fb_ro} read-only and {fb_rw} shader-writable buffers not mapped ({capped} past \
         VICTORY_WC_BAR_MB), {refused} big buffers refused a card copy"
    );
    text
}

/// The column names the meter adds to the stats file.
pub(crate) fn columns() -> String {
    let mut names = Vec::new();
    for c in 0..BUFFERS {
        for f in FIELDS {
            names.push(format!("cm_{}_{f}", NAMES[c]));
        }
    }
    names.push("cm_texture_cand".into());
    names.push("cm_texture_ms".into());
    for g in [
        "cm_flushes",
        "cm_flush_ms",
        "cm_air_mb",
        "cm_air_len_mb",
        "cm_air_peak_mb",
        "cm_pool_bar_ro_mb",
        "cm_pool_bar_rw_mb",
        "cm_pool_card_mb",
        "cm_pool_twins_mb",
        "cm_pool_window_mb",
        "cm_pool_most_mb",
        "cm_fallback_bar_ro",
        "cm_fallback_bar_rw",
        "cm_fallback_capped",
        "cm_fallback_card",
    ] {
        names.push(g.into());
    }
    names.join(",")
}

/// The last second's values for [`columns`]: empty with the meter off and
/// before its first second.
pub(crate) fn fields() -> String {
    let last = if on() { STATE_OF.lock().unwrap_or_else(|e| e.into_inner()).last } else { None };
    fields_of(last.as_ref())
}

fn fields_of(s: Option<&Second>) -> String {
    use std::fmt::Write as _;
    let Some(s) = s else {
        return ",".repeat(columns().split(',').count() - 1);
    };
    let mut out = String::new();
    for c in 0..BUFFERS {
        for v in s.per_class[c] {
            let _ = write!(out, "{v:.2},");
        }
    }
    let _ = write!(out, "{:.0},{:.2},", s.per_class[TEXTURE][0], s.per_class[TEXTURE][3]);
    for v in s.flushes {
        let _ = write!(out, "{v:.2},");
    }
    for b in s.pool {
        let _ = write!(out, "{:.0},", b as f64 / 1e6);
    }
    let f: Vec<String> = s.fallbacks.iter().map(u64::to_string).collect();
    out.push_str(&f.join(","));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rows have the header's number of fields, empty or not.
    #[test]
    fn fields_match_columns() {
        let n = columns().split(',').count();
        assert_eq!(n, BUFFERS * FIELDS.len() + 2 + 15);
        assert!(columns().split(',').all(|c| !c.is_empty() && c == c.trim()));
        assert_eq!(fields_of(None).split(',').count(), n);
        let mut d = [[0u64; NF]; NC];
        d[BAR_RO][CAND] = 200;
        d[BAR_RO][COPIED] = 20;
        d[BAR_RO][BYTES] = 4_000_000;
        let s = per_frame(&d, &[2, 3_000_000, 0, 0, 0], 5_000_000, 20.0, [0; 6], [0; 4]);
        let text = fields_of(Some(&s));
        let fields: Vec<&str> = text.split(',').collect();
        assert_eq!(fields.len(), n);
        // cand, clean, MB per frame.
        assert_eq!(&fields[..3], ["10.00", "9.00", "0.20"]);
        assert!(line_text(&s, &[0.0; NC], &[0.0; NC], 5.0).contains("bar_ro 10 candidates (90% clean"));
    }

    /// The class of a copy goes by placement first, then how its memory is
    /// tracked.
    #[test]
    fn classes() {
        use super::super::{GUARDED as G, NOT_WATCHED as N};
        assert_eq!(class_from(true, true, true, true, N, true), PLACED);
        assert_eq!(class_from(false, true, true, false, 1, false), WINDOW);
        assert_eq!(class_from(false, false, true, false, G, false), BAR_RO);
        assert_eq!(class_from(false, false, true, true, 1, false), BAR_RW);
        assert_eq!(class_from(false, false, false, false, N, true), UNWATCHED);
        assert_eq!(class_from(false, false, false, false, G, true), GUARDED);
        assert_eq!(class_from(false, false, false, false, 1, true), CARD);
        assert_eq!(class_from(false, false, false, false, 0, false), PC);
    }

    /// With the meter on: a flush counts its candidates by class, a refresh
    /// that copied counts its bytes, and one into a one-sided copy that a
    /// submission sent before named (not completed) is under flight; a
    /// two-sided copy never is.
    #[test]
    fn counts_a_flush() {
        let was = STATE.swap(2, Ordering::Relaxed);
        let memory: &'static mut [u8] = Vec::leak(vec![0u8; 1 << 16]);
        let one = Shadow::unbacked(memory.as_ptr() as u64, memory.as_mut_ptr(), 1 << 16, false);
        let two = Shadow::unbacked(memory.as_ptr() as u64, memory.as_mut_ptr(), 1 << 16, true);
        let read = |c: usize, f: usize| C[c][f].load(Ordering::Relaxed);
        let before = [PC, CARD].map(|c| [CAND, UPDATES, COPIED, BYTES, AIR].map(|f| read(c, f)));
        let fence = super::super::PREPARING_FENCE.load(Ordering::Relaxed);
        // Named by a submission far ahead of anything the card completed.
        super::super::PREPARING_FENCE.store(u64::MAX / 2, Ordering::Relaxed);
        named(&one);
        named(&two);
        super::super::PREPARING_FENCE.store(u64::MAX / 2 + 1, Ordering::Relaxed);
        let meter = flush([&one, &two, &one], 0);
        assert!(meter.is_some());
        refreshed(&one, 0);
        refreshed(&one, 4096);
        refreshed(&two, 8192);
        end(meter, 0);
        super::super::PREPARING_FENCE.store(fence, Ordering::Relaxed);
        STATE.store(was, Ordering::Relaxed);
        let after = [PC, CARD].map(|c| [CAND, UPDATES, COPIED, BYTES, AIR].map(|f| read(c, f)));
        let d = |i: usize, f: usize| after[i][f] - before[i][f];
        assert_eq!([d(0, 0), d(0, 1), d(0, 2), d(0, 3), d(0, 4)], [2, 2, 1, 4096, 1]);
        assert_eq!([d(1, 0), d(1, 1), d(1, 2), d(1, 3), d(1, 4)], [1, 1, 1, 8192, 0]);
    }

    /// A flush's time goes by estimated cost, all of it.
    #[test]
    fn shares() {
        let mut cand = [0u32; NC];
        let mut bytes = [0u64; BUFFERS];
        assert!(split(1000, &cand, &bytes, 0).is_none());
        cand[PC] = 1;
        bytes[CARD] = (CHECK_PS / BYTE_PS) as u64;
        let s = split(1000, &cand, &bytes, 0).unwrap();
        assert_eq!((s[PC], s[CARD]), (500, 500));
        let s = split(900, &cand, &[0; BUFFERS], 7).unwrap();
        assert_eq!(s[PC] + s[TEXTURE], 900);
        assert!(s[TEXTURE] > s[PC]);
    }
}
