//! Cuts of fixed costs on the submitting thread and the relay (profile
//! 2026-11-27, `notes\profile-20261127.md` run 2; `notes\submit-cuts-20261127.md`).
//! Each is behind a switch of its own, off by default; with all of them off
//! the code paths are the old ones (only the counters below are added).
//!
//! * `VICTORY_WAKE_TREE=1`: a fork-join on the kept threads (`shadow::wide`,
//!   the `land` pools: refreshes, snapshots, merges, the card steps' slots,
//!   the title's bytes under flights' writes) wakes one helper itself, and
//!   each helper that begins work while more is left wakes up to two more.
//!   Before, the caller woke every helper it wanted itself: about 6 wakes a
//!   fork-join, 64 fork-joins a frame, each wake a syscall on the calling
//!   thread (`NtAlertThreadByThreadIdEx`, 5.5 ms a frame on victory-submit).
//!   The same number of helpers is woken, no more; the syscalls move to the
//!   helpers.
//! * `VICTORY_JOIN_SPIN_US=<n>` (1..2000): at the join the caller looks
//!   awake for up to `n` microseconds before it sleeps (both kinds of
//!   fork-join). A join that sleeps pays the sleep syscall and the wake-up
//!   latency of a loaded machine (4.2 ms a frame of joins on victory-submit,
//!   66 us each on average). Only the joining thread spins, and it would be
//!   waiting anyway.
//! * `VICTORY_TEXBACK_WORKER=1`: the relay's texture read-backs beside the
//!   landing (`VICTORY_RELAY_LABELS_FIRST`) go to one kept thread instead of
//!   a thread made for each landing (360 threads in 20 s; thread start-up was
//!   a quarter of that thread's time).
//! * `VICTORY_TEXBACK_COVERED=1`: a texture read-back is tiled before the
//!   title-memory mapping lock is taken, and only the title bytes the tiling
//!   does not cover are read (none for most kinds), instead of reading the
//!   whole range first (29 % of that thread's time) under the lock.
//! * `VICTORY_STEP_SLOTS_LEAN=1`: the slots of fills done on the card
//!   (`host::card_steps`, 7,000 a frame, "the slots" 3-8 ms a frame of the
//!   planning) do not hold their buffer between (held for the run instead),
//!   so no reference is taken and none goes to `retire_resource`'s global
//!   mutex for each, and their heaps are looked up under one lock per part.
//!
//! In-run A/B (`VICTORY_AB=<seconds>,<switch>,...`, `crate::ab`): these
//! switches can be named there, also in release builds; then they go on and
//! off while the title runs, and each phase's line carries the per-frame
//! counters of [`sample`]. Every place reads a switch once per operation (a
//! fork-join, a landing, a read-back), so a flip between two operations is
//! as safe as a run with the other value.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// A switch that is off unless its variable is `1`, read once; with
/// `VICTORY_AB` naming it, on and off while the title runs.
pub(crate) fn switch_on(name: &'static str, cell: &'static OnceLock<Result<bool, u32>>) -> bool {
    switch(name, cell)
}

/// [`switch_on`].
fn switch(name: &'static str, cell: &'static OnceLock<Result<bool, u32>>) -> bool {
    let state = cell.get_or_init(|| {
        if let Some(bit) = crate::ab::bit(name) {
            tracing::info!("{name} goes on and off while the title runs (VICTORY_AB)");
            return Err(bit);
        }
        let on = std::env::var_os(name).is_some_and(|v| v == "1");
        if on {
            tracing::info!("{name}=1: on (crate::cuts)");
        }
        Ok(on)
    });
    match *state {
        Ok(on) => on,
        Err(bit) => crate::ab::on(bit),
    }
}

/// `VICTORY_WAKE_TREE=1` (see the module).
pub(crate) fn wake_tree() -> bool {
    static CELL: OnceLock<Result<bool, u32>> = OnceLock::new();
    switch("VICTORY_WAKE_TREE", &CELL)
}

/// `VICTORY_TEXBACK_WORKER=1` (see the module).
pub(crate) fn texback_worker() -> bool {
    static CELL: OnceLock<Result<bool, u32>> = OnceLock::new();
    switch("VICTORY_TEXBACK_WORKER", &CELL)
}

/// `VICTORY_TEXBACK_COVERED=1` (see the module).
pub(crate) fn texback_covered() -> bool {
    static CELL: OnceLock<Result<bool, u32>> = OnceLock::new();
    switch("VICTORY_TEXBACK_COVERED", &CELL)
}

/// The most a join spins: a value past this is taken as this.
const SPIN_MOST_US: u64 = 2000;
/// What `VICTORY_JOIN_SPIN_US` is when only `VICTORY_AB` names it.
const SPIN_AB_US: u64 = 100;

/// Parses `VICTORY_JOIN_SPIN_US`: microseconds, at most [`SPIN_MOST_US`]; 0
/// for unset, empty or not a number.
fn spin_value(text: Option<&str>) -> u64 {
    text.and_then(|t| t.trim().parse::<u64>().ok()).unwrap_or(0).min(SPIN_MOST_US)
}

/// `VICTORY_JOIN_SPIN_US=<n>`: how long a join looks awake before it
/// sleeps, in microseconds (0: not at all, as before).
pub(crate) fn join_spin_us() -> u64 {
    static CELL: OnceLock<(u64, Option<u32>)> = OnceLock::new();
    let &(us, bit) = CELL.get_or_init(|| {
        let set = spin_value(std::env::var("VICTORY_JOIN_SPIN_US").ok().as_deref());
        if let Some(bit) = crate::ab::bit("VICTORY_JOIN_SPIN_US") {
            let us = if set > 0 { set } else { SPIN_AB_US };
            tracing::info!("VICTORY_JOIN_SPIN_US goes between 0 and {us} while the title runs (VICTORY_AB)");
            return (us, Some(bit));
        }
        if set > 0 {
            tracing::info!("VICTORY_JOIN_SPIN_US={set}: joins look awake that long before they sleep (crate::cuts)");
        }
        (set, None)
    });
    match bit {
        Some(bit) if !crate::ab::on(bit) => 0,
        _ => us,
    }
}

/// Spins until `done` says so or `us` microseconds have passed; whether it
/// did. Reads the clock once every 32 looks.
pub(crate) fn spin_until(us: u64, done: impl Fn() -> bool) -> bool {
    if done() {
        return true;
    }
    let began = std::time::Instant::now();
    let most = std::time::Duration::from_micros(us);
    loop {
        for _ in 0..32 {
            if done() {
                return true;
            }
            std::hint::spin_loop();
        }
        if began.elapsed() >= most {
            return done();
        }
    }
}

/// Counters, from the start of the run (never cleared: [`line`] and the A/B
/// phases take differences). Places in [`C`].
static COUNTS: [AtomicU64; C::N] = [const { AtomicU64::new(0) }; C::N];

/// What each place of [`COUNTS`] counts.
#[allow(non_snake_case)]
pub(crate) mod C {
    /// Helpers woken by the thread that forks (both kinds of fork-join).
    pub(crate) const CALLER_WAKES: usize = 0;
    /// Helpers woken by helpers (`VICTORY_WAKE_TREE`).
    pub(crate) const HELPER_WAKES: usize = 1;
    /// Joins that found the work done without sleeping, after a spin.
    pub(crate) const JOINS_SPUN: usize = 2;
    /// Joins that slept (with a spin asked for: after it).
    pub(crate) const JOINS_SLEPT: usize = 3;
    /// Nanoseconds the forking thread stood at joins (`shadow::wide`, every
    /// mode, and the `land` pools with a cut on).
    pub(crate) const JOIN_NS: usize = 4;
    /// Fork-joins counted (as `JOIN_NS`).
    pub(crate) const FORKS: usize = 5;
    /// Texture read-back batches given to the kept thread.
    pub(crate) const TEXBACK_JOBS: usize = 6;
    /// Threads made for texture read-backs (the old way).
    pub(crate) const TEXBACK_THREADS: usize = 7;
    /// Texture read-backs landed with only the bytes outside the tiling read.
    pub(crate) const COVERED_LANDED: usize = 8;
    /// Bytes of title memory those read.
    pub(crate) const COVERED_READ: usize = 9;
    /// Bytes of title memory the old way would have read for them.
    pub(crate) const COVERED_WHOLE: usize = 10;
    /// Nanoseconds the relay waited for the texture read-backs beside.
    pub(crate) const TEXBACK_WAIT_NS: usize = 11;
    /// `Host::submit` from `send_late`/`execute_own`: nanoseconds, calls.
    pub(crate) const SUBMIT_NS: usize = 12;
    pub(crate) const SUBMITS: usize = 13;
    /// Card-step slots made without holding their buffer
    /// (`VICTORY_STEP_SLOTS_LEAN`, `host::card_steps`).
    pub(crate) const SLOTS_UNHELD: usize = 14;
    pub(crate) const N: usize = 15;
}

/// Adds `n` to counter `c` ([`C`]).
pub(crate) fn add(c: usize, n: u64) {
    COUNTS[c].fetch_add(n, Relaxed);
}

/// Every counter now.
pub(crate) fn sample() -> [u64; C::N] {
    std::array::from_fn(|i| COUNTS[i].load(Relaxed))
}

/// The A/B phase's summary of what changed between `from` and `to` over
/// `frames` frames: preparing, fork-joins, read-backs.
pub(crate) fn phase_text(from: &[u64; C::N], to: &[u64; C::N], frames: f64) -> String {
    let d = |c: usize| to[c].saturating_sub(from[c]) as f64 / frames.max(1.0);
    format!(
        "submit {:.1} ms in {:.1} calls, joins {:.2} ms in {:.1} forks (woken by the caller {:.1}, by helpers {:.1}), \
         texture read-backs waited {:.2} ms",
        d(C::SUBMIT_NS) / 1e6,
        d(C::SUBMITS),
        d(C::JOIN_NS) / 1e6,
        d(C::FORKS),
        d(C::CALLER_WAKES),
        d(C::HELPER_WAKES),
        d(C::TEXBACK_WAIT_NS) / 1e6,
    )
}

/// For the frame-rate line: what the cuts did since the last one, per frame.
pub(crate) fn line(frames: f64) {
    static LAST: std::sync::Mutex<[u64; C::N]> = std::sync::Mutex::new([0; C::N]);
    let now = sample();
    let then = std::mem::replace(&mut *LAST.lock().unwrap_or_else(|e| e.into_inner()), now);
    let f = frames.max(1.0);
    let d = |c: usize| now[c].saturating_sub(then[c]) as f64 / f;
    let tree = wake_tree();
    let spin = join_spin_us();
    let (worker, covered) = (texback_worker(), texback_covered());
    let named = ["VICTORY_WAKE_TREE", "VICTORY_JOIN_SPIN_US", "VICTORY_TEXBACK_WORKER", "VICTORY_TEXBACK_COVERED", "VICTORY_STEP_SLOTS_LEAN"]
        .iter()
        .any(|n| crate::ab::bit(n).is_some());
    let slots = d(C::SLOTS_UNHELD);
    if !tree && spin == 0 && !worker && !covered && !named && slots == 0.0 {
        return;
    }
    tracing::info!(
        "submit cuts, per frame (crate::cuts): VICTORY_WAKE_TREE {} (helpers woken by the caller {:.1}, by helpers {:.1}), \
         VICTORY_JOIN_SPIN_US {spin} (joins done in the spin {:.1}, slept {:.1}; {:.2} ms at joins in {:.1} forks); \
         VICTORY_TEXBACK_WORKER {} ({:.2} batches to the kept thread, {:.2} threads made, relay waited {:.2} ms); \
         VICTORY_TEXBACK_COVERED {} ({:.2} read-backs, {:.1} of {:.1} KB of title memory read); VICTORY_STEP_SLOTS_LEAN \
         {slots:.0} slots made unheld; submit {:.1} ms in {:.1} calls",
        if tree { "on" } else { "off" },
        d(C::CALLER_WAKES),
        d(C::HELPER_WAKES),
        d(C::JOINS_SPUN),
        d(C::JOINS_SLEPT),
        d(C::JOIN_NS) / 1e6,
        d(C::FORKS),
        if worker { "on" } else { "off" },
        d(C::TEXBACK_JOBS),
        d(C::TEXBACK_THREADS),
        d(C::TEXBACK_WAIT_NS) / 1e6,
        if covered { "on" } else { "off" },
        d(C::COVERED_LANDED),
        d(C::COVERED_READ) / 1024.0,
        d(C::COVERED_WHOLE) / 1024.0,
        d(C::SUBMIT_NS) / 1e6,
        d(C::SUBMITS),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spin_values_are_bounded_and_default_to_off() {
        assert_eq!(spin_value(None), 0);
        assert_eq!(spin_value(Some("")), 0);
        assert_eq!(spin_value(Some("x")), 0);
        assert_eq!(spin_value(Some(" 150 ")), 150);
        assert_eq!(spin_value(Some("999999")), SPIN_MOST_US);
    }

    #[test]
    fn a_spin_ends_when_done_or_when_its_time_is_up() {
        assert!(spin_until(0, || true));
        let began = std::time::Instant::now();
        assert!(!spin_until(200, || false));
        assert!(began.elapsed() >= std::time::Duration::from_micros(200));
        let looks = std::sync::atomic::AtomicU64::new(0);
        assert!(spin_until(1_000_000, || looks.fetch_add(1, Relaxed) >= 100));
    }

    #[test]
    fn phase_text_is_per_frame() {
        let from = [0; C::N];
        let mut to = [0; C::N];
        to[C::SUBMIT_NS] = 20_000_000;
        to[C::SUBMITS] = 100;
        let text = phase_text(&from, &to, 2.0);
        assert!(text.starts_with("submit 10.0 ms in 50.0 calls"), "{text}");
    }
}
