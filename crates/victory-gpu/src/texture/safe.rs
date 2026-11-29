//! r35: textures that hold up while new areas load. Every switch here is
//! off by default; unset, nothing changes (and no line is printed unless
//! `VICTORY_TEXTURE_BURST_LOG=1`).
//!
//! What the garbage was (`docs/findings-2026-11.md`): a title slot
//! written with a view of a texture the title placed in its memory is made
//! at once (`HostHeap::mirror`), and so is one flipped by
//! `VICTORY_SHOW_NEW_LATER` once the lists begun before its host copy ran.
//! Neither waits for that copy's first upload: the copy is a fresh piece of
//! a texture block, which holds what the textures placed there before held,
//! and the slot shows those bytes as this texture's (multicoloured blocks)
//! until the texture pass reaches it and its list has run. In a load burst
//! the pass is seconds behind. Slots held back for room keep showing
//! another texture of the same description meanwhile (`VICTORY_KEEP_SHOWN`),
//! which holds that texture's host copy, so the sweep cannot let it go.
//!
//! - `VICTORY_TEXTURE_SAFE_SHOW=1`: a slot is never made from a host copy
//!   whose first upload has not run; it shows the neutral texture (or what
//!   [`substitute_ms`] allows) and is flipped once the upload has run.
//! - `VICTORY_TEXTURE_SUBSTITUTE_MS=<ms>`: a slot shows another texture than
//!   its own for at most that long (0: never; the neutral texture instead).
//! - `VICTORY_TEXTURE_RESCUE=<slots a pass>`: while the card has no room, a
//!   slot that does not show its own texture gets a small copy of it (its
//!   lower levels), past the ceiling `VICTORY_TEXTURE_PRESSURE_PCT` sets,
//!   within `VICTORY_TEXTURE_RESCUE_MB` a second; made whole again with room
//!   (`crate::resource::regrow`). Needs `VICTORY_TEXTURE_PRESSURE_SKIP`.
//! - `VICTORY_QUEUE_SCAN_CHUNK=<slots>`: the pass takes the slots due in
//!   parts of that many, letting the queue's lock go between them.
//! - `VICTORY_POOL_BURST_HOLD=1`: no texture block is drained or compacted
//!   during a load burst, and blocks that drain are called off when one
//!   begins (their free room is a place for new textures again).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

fn number(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.trim().parse::<u64>().ok())
}

fn flag(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| v == "1")
}

/// `VICTORY_TEXTURE_SAFE_SHOW=1`: no slot is made from a host copy whose first
/// upload has not run (module docs). Implies `VICTORY_SHOW_AFTER=1` in the
/// texture pass (`crate::descriptor::host::show_after`).
pub(crate) fn safe_show() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| flag("VICTORY_TEXTURE_SAFE_SHOW"))
}

/// `VICTORY_TEXTURE_SUBSTITUTE_MS=<ms>` (0 to 60,000): how long a slot may
/// show another texture than its own (`VICTORY_KEEP_SHOWN`); `None`: as long
/// as it waits, as before.
pub(crate) fn substitute_ms() -> Option<u64> {
    static MS: OnceLock<Option<u64>> = OnceLock::new();
    *MS.get_or_init(|| number("VICTORY_TEXTURE_SUBSTITUTE_MS").map(|ms| ms.min(60_000)))
}

/// Whether a slot may keep showing another texture now, by
/// [`substitute_ms`]: not if the switch says 0.
pub(crate) fn substitute_allowed() -> bool {
    substitute_ms() != Some(0)
}

/// `VICTORY_TEXTURE_RESCUE=<n>` (1 to 8,192): slots a pass may give a small
/// copy while the card has no room; `None`: off. Off too without
/// `VICTORY_TEXTURE_PRESSURE_SKIP` (its copies are made whole again by that
/// switch's regrow).
pub(crate) fn rescue() -> Option<usize> {
    static N: OnceLock<Option<usize>> = OnceLock::new();
    *N.get_or_init(|| {
        let n = number("VICTORY_TEXTURE_RESCUE").filter(|&n| n > 0)?.min(8192) as usize;
        if crate::resource::pressure_skip() == 0 {
            tracing::warn!(
                "VICTORY_TEXTURE_RESCUE needs VICTORY_TEXTURE_PRESSURE_SKIP (1 to 4), whose regrow makes the small copies whole: off"
            );
            return None;
        }
        tracing::info!(
            slots_a_pass = n,
            mb_a_second = rescue_bytes() >> 20,
            levels = rescue_skip(),
            min_side = rescue_min_side(),
            "slots that show another texture or the neutral one get a small copy of their own while the card has no room (VICTORY_TEXTURE_RESCUE)"
        );
        Some(n)
    })
}

/// `VICTORY_TEXTURE_RESCUE_MB` (48; 4 to 1,024): the bytes of small copies
/// [`rescue`] makes a second at most.
pub(crate) fn rescue_bytes() -> u64 {
    static MB: OnceLock<u64> = OnceLock::new();
    *MB.get_or_init(|| number("VICTORY_TEXTURE_RESCUE_MB").map_or(48, |mb| mb.clamp(4, 1024))) << 20
}

/// `VICTORY_TEXTURE_RESCUE_LEVELS` (4; 1 to 8): the levels a small copy
/// leaves out at most.
pub(crate) fn rescue_skip() -> u32 {
    static N: OnceLock<u32> = OnceLock::new();
    *N.get_or_init(|| number("VICTORY_TEXTURE_RESCUE_LEVELS").map_or(4, |n| n.clamp(1, 8) as u32))
}

/// `VICTORY_TEXTURE_RESCUE_MIN` (32; 4 to 1,024): the shorter side, in
/// texels, of a small copy's first level at least.
pub(crate) fn rescue_min_side() -> u32 {
    static SIDE: OnceLock<u32> = OnceLock::new();
    *SIDE.get_or_init(|| number("VICTORY_TEXTURE_RESCUE_MIN").map_or(32, |n| n.clamp(4, 1024) as u32))
}

/// `VICTORY_QUEUE_SCAN_CHUNK=<slots>` (256 to 65,536): the slots due are
/// taken in parts of that many, each under its own take of the queue's lock.
pub(crate) fn queue_scan_chunk() -> Option<usize> {
    static N: OnceLock<Option<usize>> = OnceLock::new();
    *N.get_or_init(|| number("VICTORY_QUEUE_SCAN_CHUNK").filter(|&n| n > 0).map(|n| n.clamp(256, 65_536) as usize))
}

/// `VICTORY_POOL_BURST_HOLD=1`: no draining or compaction during a load
/// burst ([`burst_now`]).
pub(crate) fn pool_burst_hold() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| flag("VICTORY_POOL_BURST_HOLD"))
}

/// `VICTORY_TEXTURE_BURST_MS=<ms>` (16 to 250): during a load burst
/// ([`burst_now`]) a run of the texture pass may take that long at least
/// (`VICTORY_TEXTURE_STAGE_MS` otherwise; with `VICTORY_TEXTURE_CATCHUP=0`
/// a teleport's 9,000 slots due waited behind 16 ms a pass).
pub(crate) fn burst_ms() -> Option<u64> {
    static MS: OnceLock<Option<u64>> = OnceLock::new();
    *MS.get_or_init(|| number("VICTORY_TEXTURE_BURST_MS").filter(|&ms| ms > 0).map(|ms| ms.clamp(16, 250)))
}

/// Whether the counters below are kept and their line printed: any switch
/// of this module, or `VICTORY_TEXTURE_BURST_LOG=1` (the measurements alone).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        flag("VICTORY_TEXTURE_BURST_LOG")
            || safe_show()
            || substitute_ms().is_some()
            || number("VICTORY_TEXTURE_RESCUE").is_some_and(|n| n > 0)
            || queue_scan_chunk().is_some()
            || pool_burst_hold()
            || burst_ms().is_some()
    })
}

// Counters, since the last line (swapped there) unless said otherwise.

/// Slots made from a host copy whose first upload had not run (garbage on
/// screen until it has), by how: a title write made at once, a flip
/// (`VICTORY_SHOW_NEW_LATER`, `VICTORY_SHOW_AFTER`), a draw's table or the
/// texture pass, views made again for a copy that moved or grew.
pub(crate) static UNLANDED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
pub(crate) const U_WRITE: usize = 0;
pub(crate) const U_FLIP: usize = 1;
pub(crate) const U_DRAW: usize = 2;
pub(crate) const U_REMADE: usize = 3;

/// [`safe_show`]: title writes shown neutral (or kept) instead, flips put
/// off until the upload ran, flips given up after [`FLIP_WAIT_FRAMES`], slots
/// uploaded with no room because their copy was made already.
pub(crate) static SAFE: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
pub(crate) const S_WRITE: usize = 0;
pub(crate) const S_FLIP_LATER: usize = 1;
pub(crate) const S_FLIP_GIVEN_UP: usize = 2;
pub(crate) const S_COPY_THERE: usize = 3;

/// Frames a flip waits for its copy's upload before it is left to the
/// texture pass (which flips the slot after its own upload).
pub(crate) const FLIP_WAIT_FRAMES: u64 = 120;

/// Slots that show another texture than their own (`VICTORY_KEEP_SHOWN`):
/// begun, given the neutral texture at once ([`substitute_ms`] 0), given it
/// for their age, ended (their own shown, or written again), and the
/// milliseconds those ended had lasted.
pub(crate) static SUBS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
pub(crate) const SUB_BEGUN: usize = 0;
pub(crate) const SUB_NEUTRAL: usize = 1;
pub(crate) const SUB_EXPIRED: usize = 2;
pub(crate) const SUB_ENDED: usize = 3;
pub(crate) const SUB_ENDED_MS: usize = 4;
/// Now (not swapped): such slots, and the age of the oldest in ms.
pub(crate) static SUBS_NOW: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// [`rescue`]: small copies admitted, refused for the bytes a second,
/// refused as no smaller copy can be made (too small or of another shape);
/// copies made so, and their bytes.
pub(crate) static RESCUE: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
pub(crate) const R_ADMITTED: usize = 0;
pub(crate) const R_OVER_BYTES: usize = 1;
pub(crate) const R_NO_SHAPE: usize = 2;
pub(crate) const R_MADE: usize = 3;
pub(crate) const R_MADE_BYTES: usize = 4;

/// Slots the pass held back for room (since the last line).
pub(crate) static HELD: AtomicU64 = AtomicU64::new(0);

/// Runs of the pass given [`burst_ms`] (since the last line).
pub(crate) static LONGER_PASSES: AtomicU64 = AtomicU64::new(0);

/// [`pool_burst_hold`]: blocks whose draining was called off, seconds in
/// which moves were held.
pub(crate) static POOL_HOLD: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The pass's last look at the queue (not swapped): slots in it, due.
static QUEUE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The bytes [`rescue_take`] gave out in the current second, and when that
/// second began (ms).
static RESCUE_SPENT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The load burst: whether one is on, when it began (ms), and the queue's
/// size at the last line.
static IN_BURST: AtomicBool = AtomicBool::new(false);
static BURST_AT: AtomicU64 = AtomicU64::new(0);
static LAST_QUEUE: AtomicU64 = AtomicU64::new(0);
/// When a slot was last held back for room (ms).
static LAST_HELD: AtomicU64 = AtomicU64::new(0);
/// Bursts since the start, the seconds the last one took to be clean, and
/// the longest.
static BURSTS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// A slot was held back for room.
pub(crate) fn note_held() {
    HELD.fetch_add(1, Relaxed);
    LAST_HELD.store(crate::host::coarse_ms(), Relaxed);
}

/// What the pass found of the queue: slots in it, due now.
pub(crate) fn note_queue(slots: u64, due: u64) {
    QUEUE[0].store(slots, Relaxed);
    QUEUE[1].store(due, Relaxed);
}

/// Whether the textures are in a load burst: one began and the picture is
/// not clean yet, or a slot was held back for room in the last two seconds.
pub(crate) fn burst_now() -> bool {
    IN_BURST.load(Relaxed) || crate::host::coarse_ms().saturating_sub(LAST_HELD.load(Relaxed)) < 2000
}

/// [`rescue`]'s byte budget: whether `bytes` more may be made this second.
pub(crate) fn rescue_take(bytes: u64) -> bool {
    rescue_take_at(bytes, crate::host::coarse_ms(), rescue_bytes())
}

/// [`rescue_take`] at `now` (ms) with `budget` bytes a second.
fn rescue_take_at(bytes: u64, now: u64, budget: u64) -> bool {
    // (The second's number, plus one: 0 is none yet.)
    let second = now / 1000 + 1;
    let was = RESCUE_SPENT[1].load(Relaxed);
    if was != second && RESCUE_SPENT[1].compare_exchange(was, second, Relaxed, Relaxed).is_ok() {
        RESCUE_SPENT[0].store(0, Relaxed);
    }
    let spent = RESCUE_SPENT[0].fetch_add(bytes, Relaxed);
    if spent + bytes > budget {
        RESCUE_SPENT[0].fetch_sub(bytes, Relaxed);
        RESCUE[R_OVER_BYTES].fetch_add(1, Relaxed);
        return false;
    }
    RESCUE[R_ADMITTED].fetch_add(1, Relaxed);
    true
}

/// What a second's counters say of the burst: begun now, clean now.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Burst {
    Calm,
    Began,
    Going(u64),
    Clean(u64),
}

/// The burst's state machine, once a second: `queue` slots in the queue
/// now and `before` at the last second, `due` of them due, `held` held back
/// for room in the second, `subs` slots that show another texture, `since`
/// ms since the burst began (if one is on). Pure, for tests.
pub(crate) fn burst_step(on: bool, queue: u64, before: u64, due: u64, held: u64, subs: u64, since: u64) -> Burst {
    // (A teleport put 13,000 slots in the queue in a second, 27,000 in two;
    // driving fast held back tens of thousands a second.)
    let begins = queue >= before + 2000 || due >= 1024 || held > 0;
    let clean = held == 0 && subs == 0 && due < 256;
    match (on, begins, clean) {
        (false, true, _) => Burst::Began,
        (false, false, _) => Burst::Calm,
        (true, _, true) => Burst::Clean(since),
        (true, _, false) => Burst::Going(since),
    }
}

/// The once-a-second line, from the texture pass.
pub(crate) fn second() {
    static LAST: AtomicU64 = AtomicU64::new(0);
    if !on() {
        return;
    }
    let now = crate::host::coarse_ms();
    let last = LAST.load(Relaxed);
    if now.saturating_sub(last) < 1000 || LAST.compare_exchange(last, now, Relaxed, Relaxed).is_err() {
        return;
    }
    let take = |a: &AtomicU64| a.swap(0, Relaxed);
    let unlanded = UNLANDED.each_ref().map(take);
    let safe = SAFE.each_ref().map(take);
    let subs = SUBS.each_ref().map(take);
    let rescues = RESCUE.each_ref().map(take);
    let pool = POOL_HOLD.each_ref().map(take);
    let held = take(&HELD);
    let longer = take(&LONGER_PASSES);
    let [alive, oldest] = SUBS_NOW.each_ref().map(|a| a.load(Relaxed));
    let [queue, due] = QUEUE.each_ref().map(|a| a.load(Relaxed));
    let before = LAST_QUEUE.swap(queue, Relaxed);
    let since = now.saturating_sub(BURST_AT.load(Relaxed));
    // Slots that show another texture for under a quarter second are the
    // ordinary turn of a texture written again; older ones are what is seen.
    let seen = if oldest >= 250 { alive } else { 0 };
    let state = burst_step(IN_BURST.load(Relaxed), queue, before, due, held, seen, since);
    let burst = match state {
        Burst::Calm => String::new(),
        Burst::Began => {
            IN_BURST.store(true, Relaxed);
            BURST_AT.store(now, Relaxed);
            BURSTS[0].fetch_add(1, Relaxed);
            "; a load burst begins".into()
        }
        Burst::Going(ms) => format!("; in a load burst for {:.0} s, not clean yet", ms as f64 / 1e3),
        Burst::Clean(ms) => {
            IN_BURST.store(false, Relaxed);
            BURSTS[1].store(ms, Relaxed);
            BURSTS[2].fetch_max(ms, Relaxed);
            format!(
                "; CLEAN {:.0} s after the load burst began (the longest so far {:.0} s, {} bursts)",
                ms as f64 / 1e3,
                BURSTS[2].load(Relaxed) as f64 / 1e3,
                BURSTS[0].load(Relaxed)
            )
        }
    };
    let quiet = state == Burst::Calm
        && unlanded.iter().chain(&safe).chain(&subs[..4]).chain(&rescues).chain(&pool).all(|&n| n == 0)
        && held == 0
        && longer == 0
        && alive == 0;
    if quiet {
        return;
    }
    let ended_ms = subs[SUB_ENDED_MS].checked_div(subs[SUB_ENDED]).unwrap_or(0);
    tracing::info!(
        "textures in load bursts (r35), the last second: slots made from a host copy before its first upload ran {} (title writes {}, flips {}, draws and the pass {}, views made again {}); \
         VICTORY_TEXTURE_SAFE_SHOW {}: {} writes shown otherwise, {} flips put off, {} left to the pass, {} uploaded without room as their copy was there; \
         slots showing another texture now {alive} (the oldest {:.1} s), {} begun, {} given the neutral one at once, {} for their age (VICTORY_TEXTURE_SUBSTITUTE_MS {}), {} ended after {:.2} s on average; \
         held back for room {held}; small copies (VICTORY_TEXTURE_RESCUE {}): {} admitted, {} made ({:.1} MB), {} over the bytes a second, {} of no shape for it; \
         blocks' draining called off {} and passes without moves {} (VICTORY_POOL_BURST_HOLD {}); passes given longer {longer} (VICTORY_TEXTURE_BURST_MS {}); the queue {queue} slots, {due} due{burst}",
        unlanded.iter().sum::<u64>(),
        unlanded[U_WRITE],
        unlanded[U_FLIP],
        unlanded[U_DRAW],
        unlanded[U_REMADE],
        if safe_show() { "on" } else { "off" },
        safe[S_WRITE],
        safe[S_FLIP_LATER],
        safe[S_FLIP_GIVEN_UP],
        safe[S_COPY_THERE],
        oldest as f64 / 1e3,
        subs[SUB_BEGUN],
        subs[SUB_NEUTRAL],
        subs[SUB_EXPIRED],
        substitute_ms().map_or_else(|| "off".to_string(), |ms| ms.to_string()),
        subs[SUB_ENDED],
        ended_ms as f64 / 1e3,
        rescue().map_or_else(|| "off".to_string(), |n| n.to_string()),
        rescues[R_ADMITTED],
        rescues[R_MADE],
        rescues[R_MADE_BYTES] as f64 / f64::from(1 << 20),
        rescues[R_OVER_BYTES],
        rescues[R_NO_SHAPE],
        pool[0],
        pool[1],
        if pool_burst_hold() { "on" } else { "off" },
        burst_ms().map_or_else(|| "off".to_string(), |ms| ms.to_string()),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_burst_begins_with_a_full_queue_and_ends_clean() {
        // Calm: nothing grows, nothing held.
        assert_eq!(burst_step(false, 300, 290, 2, 0, 0, 0), Burst::Calm);
        // The teleport: 13,000 slots in a second.
        assert_eq!(burst_step(false, 13_596, 269, 9_453, 0, 0, 0), Burst::Began);
        // Driving: slots held back for room.
        assert_eq!(burst_step(false, 4_000, 4_100, 10, 5_000, 0, 0), Burst::Began);
        // Still slots that show another texture, or held, or due: going.
        assert_eq!(burst_step(true, 27_000, 13_596, 69, 0, 1_343, 6_000), Burst::Going(6_000));
        assert_eq!(burst_step(true, 27_000, 27_000, 69, 40, 0, 7_000), Burst::Going(7_000));
        assert_eq!(burst_step(true, 27_000, 27_000, 300, 0, 0, 7_000), Burst::Going(7_000));
        // Clean: none held, none shown another texture, few due.
        assert_eq!(burst_step(true, 24_000, 27_000, 73, 0, 0, 12_000), Burst::Clean(12_000));
    }

    #[test]
    fn the_rescue_budget_is_a_second_s_bytes() {
        let mb = 1u64 << 20;
        let at = 5_000_000;
        assert!(rescue_take_at(47 * mb, at, 48 * mb));
        assert!(rescue_take_at(mb, at + 10, 48 * mb));
        assert!(!rescue_take_at(64 << 10, at + 20, 48 * mb));
        // The next second gives it again.
        assert!(rescue_take_at(48 * mb, at + 1000, 48 * mb));
        assert!(!rescue_take_at(1, at + 1500, 48 * mb));
    }
}
