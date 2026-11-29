//! `VICTORY_REFRESH_DIRTY`: the dirty-range refresh planner (ReBAR memory
//! plan, Checkpoint 1; `docs/findings-2026-11.md`).
//!
//! A submission's flushes look at some 5,850 refreshes a frame, of which
//! some 4,800 copy nothing, and each of those still costs a full "nothing
//! new" check (`Shadow::nothing_new`: the copy's locks, the journal's lock
//! and walk). The planner turns this around: it starts from what the write
//! tracker found written (every note of the journal, [`noted`], and every
//! change of what title memory shows, [`changed`]) and ends the
//! certificates of the copies those ranges overlap. A refresh of a copy
//! whose certificate stands is left out with no check at all.
//!
//! **A certificate** is the full check's own answer, kept: the copy (by
//! address, and its own number, which no other copy ever has: a copy let go
//! and another made at the same address never share one), the title range
//! the check found "nothing new" in, the planner's stamp taken before the
//! check read the journal, and the copy's own change count then
//! (`Shadow::plan_changes`: every lock of its `copied`, `ranged` and
//! `pending` but a look counts). It stands while:
//! - no range noted after the stamp overlaps it (the journal's notes:
//!   askings' answers, our own writes, landings of what shaders wrote; and
//!   remaps, unmaps, frees and views mapped anew of the bytes);
//! - the copy's change count is the same (its own refreshes, shader writes
//!   declared or landed, restores);
//! - the range is still answered from the journal now, as the full check
//!   needs: inside the submission's asking, or known by its bits
//!   (`crate::watch::plan_answered`);
//! - and the copy is still eligible (below).
//!
//! With all of that the full check would read the same values and give the
//! same answer, for the range and any range inside it. The plan holds that
//! at one moment per refresh: after deciding, the log is drained again and
//! the change counts read again ([`settle`]), since another thread may note
//! pages and then make them known by their bits while the plan is made.
//!
//! **Eligible** are only copies of write-tracked memory (write-watched, or
//! view memory under guards) that shaders were never declared to write and
//! are not given to shaders in the submission, that are not a window of
//! memory outside buffers (reached through raw addresses: unknown bindless
//! access), that no view without a length reads to its end (an address that
//! escapes what the binding says), with no `VICTORY_COPY_ORDER` notes, not
//! in place, and whose bytes the title shows nowhere else (no section
//! alias: [`crate::inplace::shown_elsewhere`], looked at when the
//! certificate is made; a view mapped anew of the same bytes ends it). The
//! rest takes the existing path, as do copies with no standing certificate.
//!
//! Switch values:
//! - unset or `0`: off. Nothing is logged, kept or counted; the flushes are
//!   as without this file.
//! - `compare`: the planner decides at the same flush, before the existing
//!   path, and the existing path then runs for everything as before. Every
//!   refresh the planner would have left out and the existing path copied
//!   bytes for is a missed write and is said (`warn`).
//! - `1`: refreshes the planner proves clean are left out before the
//!   existing path; the rest go on as before.
//!
//! Correctness first: a missed write is stale bytes on the card.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::ByCopy;
use crate::shadow::Shadow;
use crate::watch::PAGE;

/// The switch.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    Off,
    Compare,
    On,
}

fn parse(value: Option<&str>) -> Mode {
    match value.map(str::trim) {
        Some("1") | Some("on") => Mode::On,
        Some("compare") => Mode::Compare,
        _ => Mode::Off,
    }
}

fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    let mode = *MODE.get_or_init(|| {
        // (r33: `VICTORY_UNIFIED=1` turns it on when it is not set itself.)
        let set = std::env::var("VICTORY_REFRESH_DIRTY").ok();
        let mode = match set.as_deref() {
            None if crate::unified::master() => Mode::On,
            v => parse(v),
        };
        match mode {
            Mode::Off => {}
            Mode::Compare => tracing::info!(
                "VICTORY_REFRESH_DIRTY=compare: the dirty-range planner decides beside the refreshes' own checks, which still run for all of them; a refresh it would have left out that copies bytes is said"
            ),
            Mode::On => tracing::info!(
                "VICTORY_REFRESH_DIRTY=1: refreshes of copies whose certificate no dirty range ended are left out with no check"
            ),
        }
        mode
    });
    #[cfg(test)]
    match FORCED.load(Ordering::SeqCst) {
        1 => return Mode::Compare,
        2 => return Mode::On,
        _ => {}
    }
    mode
}

/// Whether the planner is on (either way): the journal's notes and remaps
/// are logged, and the copies' changes counted (`crate::watch::plan_tracked`).
pub(crate) fn tracked() -> bool {
    mode() != Mode::Off
}

/// Tests: the mode, without the switch (0 off, 1 compare, 2 on).
#[cfg(test)]
static FORCED: AtomicU8 = AtomicU8::new(0);

// ---------------------------------------------------------------------------
// The dirty log: what the write tracker found written, and what title memory
// shows that changed, each with the planner's stamp.

/// A range noted: title bytes `[from, to)`, the stamp of its last note, and
/// whether it was a change of mapping (remap, unmap, free, view).
#[derive(Clone, Copy, Debug)]
struct Entry {
    stamp: u64,
    from: usize,
    to: usize,
    map: bool,
}

struct Log {
    entries: Vec<Entry>,
    /// More than [`LOG_MOST`] entries came with no flush to take them (the
    /// front flush off, or none for a long while): they were let go, and
    /// every certificate goes with them at the next drain.
    overflow: bool,
}

const LOG_MOST: usize = 1 << 18;

static LOG: Mutex<Log> = Mutex::new(Log { entries: Vec::new(), overflow: false });

/// The planner's stamps: counted up under [`LOG`]'s lock, one per entry (or
/// growth of the last one). A check takes the stamp before it reads the
/// journal: a note the check did not see is above it.
static STAMP: AtomicU64 = AtomicU64::new(0);

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn push(from: usize, to: usize, map: bool) {
    if from >= to {
        return;
    }
    let mut log = locked(&LOG);
    let stamp = STAMP.fetch_add(1, Ordering::SeqCst) + 1;
    // An asking's pages come in order: joined with the last if they touch
    // it, under the newer stamp (which can only end more certificates).
    if let Some(last) = log.entries.last_mut()
        && last.map == map
        && last.from <= to
        && from <= last.to
    {
        last.from = last.from.min(from);
        last.to = last.to.max(to);
        last.stamp = stamp;
        return;
    }
    if log.entries.len() >= LOG_MOST {
        log.entries.clear();
        log.overflow = true;
    }
    log.entries.push(Entry { stamp, from, to, map });
}

/// The journal noted page `page` (of [`PAGE`]) written: by an asking, by a
/// write of ours, by a landing (`watch::Journal::note`, under the journal's
/// lock, so a check that reads the journal after taking its stamp sees the
/// note, or its stamp is below this one).
pub(crate) fn noted(page: usize) {
    if tracked() {
        push(page * PAGE, (page + 1) * PAGE, false);
    }
}

/// What title memory `[at, at + len)` shows changed, or is about to be let
/// go (remap, unmap, free): certificates over it end.
pub(crate) fn changed(at: usize, len: usize) {
    if tracked() {
        push(at / PAGE * PAGE, at.saturating_add(len).div_ceil(PAGE) * PAGE, true);
    }
}

/// A view of `[offset, offset + len)` of `section` was mapped: the bytes
/// show at another address now, and copies of every view of them lose
/// their certificates (an alias that was not there when they were made).
pub(crate) fn views_mapped(section: usize, offset: u64, len: usize) {
    if !tracked() {
        return;
    }
    for (at, n) in crate::inplace::views_of_section(section, offset, len) {
        changed(at, n);
    }
}

// ---------------------------------------------------------------------------
// Certificates.

/// What the planner reads of a copy (`Shadow::dirty_facts`), with no lock.
pub(crate) struct Facts {
    pub(crate) id: u64,
    pub(crate) start: usize,
    pub(crate) end: usize,
    /// Write-watched, or view memory under guards (the full check's own
    /// condition).
    pub(crate) watched: bool,
    pub(crate) in_place: bool,
    pub(crate) window: bool,
    /// Shaders wrote it lately (`Shadow::gpu_recent`: with the r33 epoch,
    /// unordered access in the last frames; without it, ever declared).
    pub(crate) gpu_written: bool,
    /// Shaders were declared to write it, ever (r32's rule; for the meter).
    pub(crate) latched: bool,
    /// A view with no length reads it to its end.
    pub(crate) unsized_asks: bool,
    /// `VICTORY_COPY_ORDER` notes of it stand.
    pub(crate) copy_order: bool,
    /// `Shadow::plan_changes`.
    pub(crate) changes: u64,
}

#[derive(Clone, Copy, Debug)]
struct Cert {
    id: u64,
    from: usize,
    to: usize,
    stamp: u64,
    changes: u64,
    /// The plan that last used it (or made it).
    used: u64,
    /// r34, `VICTORY_POLLED_CHECK`: a fingerprint of the title's sampled
    /// bytes of the range when it was made (`lean::title_print`).
    print: Option<u64>,
}

/// Certificates are found by address from a dirty range, by their length:
/// in each tier those that begin up to the tier's length before the range.
const TIERS: [usize; 3] = [128 << 10, 4 << 20, 128 << 20];

struct State {
    /// The stamp up to which the log was taken: every entry at or below it
    /// ended the certificates it overlaps. A certificate whose stamp is
    /// below it is refused (an entry it did not see may be gone).
    drained: u64,
    certs: ByCopy<Cert>,
    /// (from, copy) by tier; the longest ones (above the last tier) by copy.
    tiers: [BTreeSet<(usize, usize)>; 3],
    longest: BTreeSet<usize>,
    plans: u64,
    spare: Vec<Entry>,
    gone: Vec<usize>,
}

static STATE: Mutex<State> = Mutex::new(State {
    drained: 0,
    certs: std::collections::HashMap::with_hasher(std::hash::BuildHasherDefault::new()),
    tiers: [BTreeSet::new(), BTreeSet::new(), BTreeSet::new()],
    longest: BTreeSet::new(),
    plans: 0,
    spare: Vec::new(),
    gone: Vec::new(),
});

fn tier(len: usize) -> Option<usize> {
    TIERS.iter().position(|&most| len <= most)
}

impl State {
    fn forget(&mut self, copy: usize) {
        if let Some(c) = self.certs.remove(&copy) {
            match tier(c.to - c.from) {
                Some(t) => {
                    self.tiers[t].remove(&(c.from, copy));
                }
                None => {
                    self.longest.remove(&copy);
                }
            }
        }
    }

    fn forget_all(&mut self) {
        self.certs.clear();
        self.tiers.iter_mut().for_each(BTreeSet::clear);
        self.longest.clear();
    }

    /// Takes the log: each entry ends the certificates it overlaps that are
    /// older than it.
    fn drain(&mut self) {
        let overflow = {
            let mut log = locked(&LOG);
            self.spare.clear();
            std::mem::swap(&mut log.entries, &mut self.spare);
            // (Read under the log's lock: every entry at or below it is taken.)
            self.drained = STAMP.load(Ordering::SeqCst);
            std::mem::take(&mut log.overflow)
        };
        if overflow {
            add(C::Overflows, 1);
            let n = self.certs.len() as u64;
            self.forget_all();
            add(C::Ended, n);
        }
        let entries = std::mem::take(&mut self.spare);
        for e in &entries {
            add(C::Ranges, 1);
            if e.map {
                add(C::Remaps, 1);
            }
            let ended = self.end_over(e);
            add(C::Ended, ended as u64);
        }
        self.spare = entries;
    }

    /// Ends the certificates `e` overlaps (whole pages) that are older.
    fn end_over(&mut self, e: &Entry) -> usize {
        let (a, b) = (e.from / PAGE * PAGE, e.to.div_ceil(PAGE) * PAGE);
        let mut gone = std::mem::take(&mut self.gone);
        gone.clear();
        let hit = |c: &Cert| c.from < b && a < c.to && c.stamp < e.stamp;
        for (t, set) in self.tiers.iter().enumerate() {
            for &(_, copy) in set.range((a.saturating_sub(TIERS[t]), 0)..(b, 0)) {
                if self.certs.get(&copy).is_some_and(hit) {
                    gone.push(copy);
                }
            }
        }
        for &copy in &self.longest {
            if self.certs.get(&copy).is_some_and(hit) {
                gone.push(copy);
            }
        }
        let n = gone.len();
        for &copy in &gone {
            self.forget(copy);
        }
        self.gone = gone;
        n
    }

    /// The planner's decision for `[from, to)` (cut to the copy) of the copy
    /// at `copy`.
    #[cfg(test)]
    fn decide(&mut self, copy: usize, f: &Facts, from: usize, to: usize, shaded: bool) -> Decision {
        self.decide_print(copy, f, from, to, shaded).0
    }

    /// [`State::decide`], with the certificate's fingerprint of a skip.
    fn decide_print(&mut self, copy: usize, f: &Facts, from: usize, to: usize, shaded: bool) -> (Decision, Option<u64>) {
        use Why::*;
        let why = if from >= to {
            Outside
        } else if f.in_place {
            InPlace
        } else if f.window {
            Window
        } else if !f.watched {
            Unwatched
        } else if f.gpu_written || shaded {
            GpuWritten
        } else if f.unsized_asks {
            Unsized
        } else if f.copy_order {
            CopyOrder
        } else {
            // (One lookup: a plan of thousands of refreshes makes one each.)
            let now = self.plans;
            let gone = match self.certs.get_mut(&copy) {
                None => return (Decision::Existing(NoCert), None),
                // Another copy at the address: the old one was let go.
                Some(c) if c.id != f.id => NoCert,
                // (A change count never comes back.)
                Some(c) if c.changes != f.changes => Changed,
                Some(c) if !(c.from <= from && to <= c.to) => return (Decision::Existing(NoCert), None),
                Some(_) if !crate::watch::plan_answered(from, to) => return (Decision::Existing(Unasked), None),
                Some(c) => {
                    c.used = now;
                    return (Decision::Skip, c.print);
                }
            };
            self.forget(copy);
            gone
        };
        (Decision::Existing(why), None)
    }

    /// Keeps "nothing new" of `[from, to)` found by the full check with the
    /// log at `stamp` and the copy at `changes`; refused if entries above the
    /// stamp were already taken (they ended no certificate of this).
    fn certify(&mut self, copy: usize, id: u64, from: usize, to: usize, stamp: u64, changes: u64, print: Option<u64>) -> bool {
        if stamp < self.drained {
            return false;
        }
        self.forget(copy);
        let cert = Cert { id, from, to, stamp, changes, used: self.plans, print };
        match tier(to - from) {
            Some(t) => {
                self.tiers[t].insert((from, copy));
            }
            None => {
                self.longest.insert(copy);
            }
        }
        self.certs.insert(copy, cert);
        true
    }

    /// Certificates no plan used for a while go (their copies may be gone).
    fn prune(&mut self) {
        const IDLE: u64 = 8192;
        if !self.plans.is_multiple_of(1024) {
            return;
        }
        let now = self.plans;
        let old: Vec<usize> = self.certs.iter().filter(|(_, c)| now.saturating_sub(c.used) > IDLE).map(|(&k, _)| k).collect();
        for copy in old {
            self.forget(copy);
        }
    }
}

fn state() -> std::sync::MutexGuard<'static, State> {
    locked(&STATE)
}

// ---------------------------------------------------------------------------
// A flush's plan.

/// Who flushes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum By {
    /// `Batch::refresh_front`.
    Front,
    /// `Batch::flush_all` (title writes, the end of the steps).
    Barrier,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Decision {
    /// Proven clean: left out with no check (`1`), or compared (`compare`).
    Skip,
    Existing(Why),
}

/// Why a refresh takes the existing path.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Why {
    Outside,
    InPlace,
    Window,
    Unwatched,
    GpuWritten,
    Unsized,
    CopyOrder,
    /// Eligible, with no certificate that holds the range.
    NoCert,
    /// Eligible; the copy changed since its certificate.
    Changed,
    /// Eligible; the range is not answered from the journal now.
    Unasked,
    /// Eligible; a note came over it while the plan was made.
    Moving,
}

impl Why {
    fn eligible(self) -> bool {
        matches!(self, Why::NoCert | Why::Changed | Why::Unasked | Why::Moving)
    }

    fn counter(self) -> C {
        match self {
            Why::Outside => C::Outside,
            Why::InPlace => C::InPlace,
            Why::Window => C::Window,
            Why::Unwatched => C::Unwatched,
            Why::GpuWritten => C::GpuWritten,
            Why::Unsized => C::Unsized,
            Why::CopyOrder => C::CopyOrder,
            Why::NoCert => C::NoCert,
            Why::Changed => C::Changed,
            Why::Unasked => C::Unasked,
            Why::Moving => C::Moving,
        }
    }
}

/// A refresh as a flush has it: the copy, title from, title to.
pub(super) type Span = (Arc<Shadow>, usize, usize);

struct Plan {
    copy: usize,
    id: u64,
    /// The range as the flush has it (what outcomes are matched by).
    asked: (usize, usize),
    /// The same, cut to the copy.
    from: usize,
    to: usize,
    /// The copy's change count as the plan read it.
    changes: u64,
    decision: Decision,
    /// A skip's certificate's fingerprint (r34, `VICTORY_POLLED_CHECK`).
    print: Option<u64>,
}

/// Makes the plan's "left out" answers hold at one moment. Each was decided
/// from the log as drained (`D0`), then the copy's change count and the
/// range's coverage were read. A note may land in between: another thread's
/// asking notes pages, then makes them known by their bits. So the log is
/// drained again (`D1`, after every coverage read): an entry above `D0`
/// ends every certificate it overlaps (each certificate's stamp is at or
/// below `D0`). A refresh left out whose certificate still stands had no
/// note on its pages up to `D1`, so at its coverage read the journal held
/// for those pages what the drain at `D0` did; and if the copy's change
/// count, read again now, is what it was before the coverage, the copy was
/// as then too. A full check at that moment would have read the same
/// journal, copy and coverage: "nothing new". Notes elsewhere change
/// nothing here; the rest take the existing path.
fn settle(st: &mut State, plans: &mut [Plan], spans: &[Span], _shaded: &dyn Fn(usize) -> bool) {
    if STAMP.load(Ordering::SeqCst) != st.drained {
        add(C::Redrained, 1);
        st.drain();
        // (r33: what the argument above needs is that the certificate still
        // stands after the second drain; nothing but this thread makes one,
        // and it holds the state's lock. Its coverage was read at the plan,
        // and the change count is read again below. r30 decided each one
        // again, which doubled the planner's time whenever a note came.)
        for plan in plans.iter_mut().filter(|p| p.decision == Decision::Skip) {
            if !st.certs.get(&plan.copy).is_some_and(|c| c.id == plan.id) {
                plan.decision = Decision::Existing(Why::Moving);
            }
        }
    }
    for (plan, (shadow, _, _)) in plans.iter_mut().zip(spans).filter(|(p, _)| p.decision == Decision::Skip) {
        if shadow.plan_changes() != plan.changes {
            plan.decision = Decision::Existing(Why::Changed);
        }
    }
}

/// r34, `VICTORY_POLLED_CHECK=1`: a skip looked at (one in
/// `lean::polled_every`). Two looks:
/// - the title's sampled bytes against the certificate's fingerprint of them
///   (`Cert::print`): a change means title memory was written while the
///   certificate stood, whatever the copy holds (a mapped shader-written copy
///   too, whose bytes are the card's). Judged written after the decision
///   (legitimate: the next asking ends the certificate) or missed;
/// - the copy against title memory, as for the full check's skips
///   (`lean::check_polled`), which tells the card's own bytes apart.
fn polled(by: super::lean::Poll, shadow: &Shadow, plan: &Plan, asked: u64) {
    use super::lean::{Left, Pc, Verdict, judge_title, pc_add, say_missed, title_print};
    let (from, len) = (plan.from, plan.to - plan.from);
    if let Some(print) = plan.print
        && title_print(from, len).is_some_and(|now| now != print)
    {
        match judge_title(from, len, asked) {
            Verdict::Missed => {
                pc_add(Pc::PrintMissed, 1);
                say_missed(by, Left::Planner, "title bytes changed while the certificate stood", shadow, from, from, len);
            }
            _ => pc_add(Pc::PrintAfter, 1),
        }
    }
    super::lean::check_polled(by, Left::Planner, shadow, from, len, asked);
}

/// What the existing path found of a refresh.
#[derive(Clone, Copy, Debug)]
enum Outcome {
    /// Not looked at here (left out by the plan, by `VICTORY_REFRESH_PLAN`'s
    /// kept answers, or refreshed where nothing is recorded).
    Unseen,
    /// The full check said "nothing new", with the stamp and the copy's
    /// changes taken before it.
    Clean { stamp: u64, changes: u64 },
    /// Refreshed: the bytes copied.
    Copied(usize),
}

/// The stamp and change count taken before a full check.
#[derive(Clone, Copy)]
pub(super) struct Taken(u64, u64);

fn take(shadow: &Shadow) -> Taken {
    let stamp = STAMP.load(Ordering::SeqCst);
    Taken(stamp, shadow.plan_changes())
}

/// The plan of one flush: made before its refreshes are looked at, finished
/// (certificates made, the comparison counted) when dropped, after them.
pub(super) struct Flush {
    mode: Mode,
    by: By,
    plans: Vec<Plan>,
    /// Where [`Flush::find`] looks first: the refreshes left come in the
    /// plan's order (a flush only takes some out, in order).
    cursor: usize,
    /// Outcomes of checks and refreshes made on the flushing thread.
    here: Vec<(usize, Outcome)>,
    probes: Vec<Arc<Probe>>,
    /// The log as of the plan.
    drained: u64,
    skipped: usize,
}

impl Flush {
    /// Plans `spans` (one per copy): with `1` those proven clean are taken
    /// out (in order; the rest keep theirs); with `compare` nothing is.
    /// `shaded`: whether the submission gives the copy (by address) to
    /// shaders.
    pub(super) fn plan(by: By, spans: &mut Vec<Span>, shaded: &dyn Fn(usize) -> bool) -> Flush {
        let mode = mode();
        let mut flush = Flush { mode, by, plans: Vec::new(), cursor: 0, here: Vec::new(), probes: Vec::new(), drained: 0, skipped: 0 };
        if mode == Mode::Off || spans.is_empty() {
            return flush;
        }
        let began = std::time::Instant::now();
        // (r34, `VICTORY_POLLED_CHECK`: the asking as of the decisions, to tell
        // a title write after them from one they should have seen.)
        let check = mode == Mode::On && super::lean::polled_check();
        let asked = if check { crate::watch::asking_now() } else { 0 };
        let settled;
        {
            let mut st = state();
            st.plans += 1;
            st.prune();
            st.drain();
            flush.plans.reserve(spans.len());
            let drained = std::time::Instant::now();
            add(C::DrainNs, drained.duration_since(began).as_nanos() as u64);
            let (mut latched, mut given) = (0, 0);
            for (shadow, from, to) in spans.iter() {
                let copy = Arc::as_ptr(shadow) as usize;
                let f = shadow.dirty_facts();
                let (a, b) = ((*from).max(f.start), (*to).min(f.end));
                let shaded = shaded(copy);
                // (As r32 counted "shader-written": after the reasons that
                // come before it.)
                let before = a >= b || f.in_place || f.window || !f.watched;
                latched += u64::from((f.latched || shaded) && !before);
                given += u64::from(shaded);
                let (decision, print) = st.decide_print(copy, &f, a, b, shaded);
                flush.plans.push(Plan { copy, id: f.id, asked: (*from, *to), from: a, to: b, changes: f.changes, decision, print });
            }
            add(C::Latched, latched);
            add(C::Shaded, given);
            let decided = std::time::Instant::now();
            add(C::DecideNs, decided.duration_since(drained).as_nanos() as u64);
            settle(&mut st, &mut flush.plans, spans, shaded);
            flush.drained = st.drained;
            settled = std::time::Instant::now();
            add(C::SettleNs, settled.duration_since(decided).as_nanos() as u64);
        }
        // (Counted here, then added once.)
        let mut n = [0u64; COUNTS];
        n[C::Flushes as usize] = 1;
        n[C::FrontFlushes as usize] = u64::from(by == By::Front);
        n[C::Spans as usize] = spans.len() as u64;
        for plan in &flush.plans {
            match plan.decision {
                Decision::Skip => n[C::Skipped as usize] += 1,
                Decision::Existing(why) => n[why.counter() as usize] += 1,
            }
            if plan.decision == Decision::Skip || matches!(plan.decision, Decision::Existing(w) if w.eligible()) {
                n[C::Eligible as usize] += 1;
            }
        }
        for (c, n) in COUNT.iter().zip(n) {
            if n != 0 {
                c.fetch_add(n, Ordering::Relaxed);
            }
        }
        // (`VICTORY_POLLED_CHECK`'s time is its own, not the planner's: run
        // 20261128-203028 counted 45 ms a frame of it as "planner".)
        let mut checking = 0u64;
        if mode == Mode::On {
            let poll = match by {
                By::Front => super::lean::Poll::Front,
                By::Barrier => super::lean::Poll::Barrier,
            };
            let mut k = 0;
            let plans = &flush.plans;
            spans.retain(|(shadow, _, _)| {
                let plan = &plans[k];
                let skip = plan.decision == Decision::Skip;
                if skip && check && super::lean::polled_due() {
                    let looking = std::time::Instant::now();
                    polled(poll, shadow, plan, asked);
                    checking += looking.elapsed().as_nanos() as u64;
                }
                k += 1;
                !skip
            });
            flush.skipped = flush.plans.len() - spans.len();
        }
        let ns = (began.elapsed().as_nanos() as u64).saturating_sub(checking);
        add(C::PlanNs, ns);
        add(C::CountNs, (settled.elapsed().as_nanos() as u64).saturating_sub(checking));
        add(C::CheckNs, checking);
        flush
    }

    /// How many refreshes the plan took out (`1` only).
    pub(super) fn skipped(&self) -> usize {
        self.skipped
    }

    fn live(&self) -> bool {
        self.mode != Mode::Off && !self.plans.is_empty()
    }

    /// Before a full check on the flushing thread: what it starts from.
    pub(super) fn taken(&self, shadow: &Shadow) -> Option<Taken> {
        self.live().then(|| take(shadow))
    }

    /// The plan of refresh `(shadow, from, to)`: looked for from where the
    /// last one was found on (they come in order), then from the start.
    fn find(&mut self, shadow: &Arc<Shadow>, from: usize, to: usize) -> Option<usize> {
        let copy = Arc::as_ptr(shadow) as usize;
        let is = |p: &Plan| p.copy == copy && p.asked == (from, to);
        let at = self.cursor.min(self.plans.len());
        let k = self.plans[at..].iter().position(is).map(|k| k + at).or_else(|| self.plans[..at].iter().position(is))?;
        self.cursor = k + 1;
        Some(k)
    }

    /// A full check on the flushing thread of `(shadow, from, to)` found
    /// "nothing new" (`clean`) or something to refresh (then
    /// [`Flush::copied`] says what).
    pub(super) fn checked(&mut self, (shadow, from, to): &Span, taken: Option<Taken>, clean: bool) {
        let (Some(Taken(stamp, changes)), true) = (taken, clean) else {
            return;
        };
        if let Some(k) = self.find(shadow, *from, *to) {
            self.here.push((k, Outcome::Clean { stamp, changes }));
        }
    }

    /// A refresh on the flushing thread copied `bytes`.
    pub(super) fn copied(&mut self, (shadow, from, to): &Span, bytes: usize) {
        if !self.live() {
            return;
        }
        if let Some(k) = self.find(shadow, *from, *to) {
            self.here.push((k, Outcome::Copied(bytes)));
        }
    }

    /// For the threads: the outcome of each of `spans` (what goes to them,
    /// by index) is recorded in what this returns. `None` when off.
    pub(super) fn probe(&mut self, spans: &[Span]) -> Option<Arc<Probe>> {
        if !self.live() || spans.is_empty() {
            return None;
        }
        self.cursor = 0;
        let of = spans.iter().map(|(shadow, from, to)| self.find(shadow, *from, *to).unwrap_or(usize::MAX)).collect();
        let probe = Arc::new(Probe { slots: (0..spans.len()).map(|_| Slot::default()).collect(), of });
        self.probes.push(probe.clone());
        Some(probe)
    }
}

/// [`Flush::probe`]'s record, written by the threads.
pub(super) struct Probe {
    slots: Vec<Slot>,
    /// Each index's plan.
    of: Vec<usize>,
}

#[derive(Default)]
struct Slot {
    /// 0 nothing, 1 clean, 2 copied.
    state: AtomicU8,
    stamp: AtomicU64,
    changes: AtomicU64,
    bytes: AtomicU64,
}

impl Probe {
    /// Before the full check of refresh `i`.
    pub(super) fn taken(&self, shadow: &Shadow) -> Taken {
        take(shadow)
    }

    /// The full check of refresh `i` said "nothing new".
    pub(super) fn clean(&self, i: usize, taken: Taken) {
        let Some(slot) = self.slots.get(i) else {
            return;
        };
        slot.stamp.store(taken.0, Ordering::Relaxed);
        slot.changes.store(taken.1, Ordering::Relaxed);
        slot.state.store(1, Ordering::Release);
    }

    /// Refresh `i` copied `bytes`.
    pub(super) fn copied(&self, i: usize, bytes: usize) {
        let Some(slot) = self.slots.get(i) else {
            return;
        };
        slot.bytes.store(bytes as u64, Ordering::Relaxed);
        slot.state.store(2, Ordering::Release);
    }

    fn outcomes(&self) -> impl Iterator<Item = (usize, Outcome)> + '_ {
        self.slots.iter().zip(&self.of).filter_map(|(slot, &k)| {
            let outcome = match slot.state.load(Ordering::Acquire) {
                1 => Outcome::Clean { stamp: slot.stamp.load(Ordering::Relaxed), changes: slot.changes.load(Ordering::Relaxed) },
                2 => Outcome::Copied(slot.bytes.load(Ordering::Relaxed) as usize),
                _ => return None,
            };
            (k != usize::MAX).then_some((k, outcome))
        })
    }
}

impl Drop for Flush {
    fn drop(&mut self) {
        if !self.live() {
            return;
        }
        let began = std::time::Instant::now();
        let mut out = vec![Outcome::Unseen; self.plans.len()];
        for &(k, o) in &self.here {
            if let Some(slot) = out.get_mut(k) {
                *slot = o;
            }
        }
        for probe in &self.probes {
            for (k, o) in probe.outcomes() {
                if let Some(slot) = out.get_mut(k) {
                    *slot = o;
                }
            }
        }
        // Aliases looked at before the planner's lock (the views' own lock).
        let aliased: Vec<bool> = self
            .plans
            .iter()
            .zip(&out)
            .map(|(p, o)| {
                let wanted = p.decision == Decision::Skip || matches!(p.decision, Decision::Existing(w) if w.eligible());
                wanted && matches!(o, Outcome::Clean { .. }) && !crate::inplace::shown_elsewhere(p.from, p.to).is_empty()
            })
            .collect();
        // (r34, `VICTORY_POLLED_CHECK`: the fingerprints of what is to be
        // certified, before the planner's lock too; its time, not the
        // planner's.)
        let printing = std::time::Instant::now();
        let prints: Vec<Option<u64>> = if self.mode == Mode::On && super::lean::polled_check() {
            self.plans
                .iter()
                .zip(&out)
                .zip(&aliased)
                .map(|((p, o), &aliased)| {
                    let wanted = p.decision == Decision::Skip || matches!(p.decision, Decision::Existing(w) if w.eligible());
                    (wanted && !aliased && matches!(o, Outcome::Clean { .. })).then(|| super::lean::title_print(p.from, p.to - p.from)).flatten()
                })
                .collect()
        } else {
            vec![None; self.plans.len()]
        };
        let printed = printing.elapsed().as_nanos() as u64;
        let mut late: Vec<usize> = Vec::new();
        {
            let mut st = state();
            for (k, plan) in self.plans.iter().enumerate() {
                let eligible = matches!(plan.decision, Decision::Existing(w) if w.eligible());
                match (plan.decision, out[k]) {
                    (Decision::Skip, Outcome::Clean { stamp, changes }) => {
                        add(C::Agreed, 1);
                        if aliased[k] {
                            add(C::Aliased, 1);
                            st.forget(plan.copy);
                        } else {
                            st.certify(plan.copy, plan.id, plan.from, plan.to, stamp, changes, prints[k]);
                        }
                    }
                    (Decision::Skip, Outcome::Copied(0)) => add(C::Soft, 1),
                    (Decision::Skip, Outcome::Copied(_)) => {
                        st.forget(plan.copy);
                        late.push(k);
                    }
                    (Decision::Skip, Outcome::Unseen) => {
                        if self.mode == Mode::Compare {
                            add(C::Unseen, 1);
                        }
                    }
                    (Decision::Existing(_), Outcome::Clean { stamp, changes }) if eligible => {
                        add(C::CheckedClean, 1);
                        if aliased[k] {
                            add(C::Aliased, 1);
                        } else if st.certify(plan.copy, plan.id, plan.from, plan.to, stamp, changes, prints[k]) {
                            add(C::New, 1);
                        } else {
                            add(C::Refused, 1);
                        }
                    }
                    (Decision::Existing(_), Outcome::Copied(_)) if eligible => st.forget(plan.copy),
                    _ => {}
                }
            }
        }
        // A refresh the plan would have left out and that copied bytes: a
        // missed write, unless the bytes were noted after the plan (written
        // after the flush began; a skipped refresh leaves them to the next
        // submission, as the full check made at the plan would have).
        if !late.is_empty() {
            let log = locked(&LOG);
            let after = |p: &Plan| {
                let (a, b) = (p.from / PAGE * PAGE, p.to.div_ceil(PAGE) * PAGE);
                log.entries.iter().any(|e| e.stamp > self.drained && e.from < b && a < e.to)
            };
            let found: Vec<(usize, bool)> = late.iter().map(|&k| (k, after(&self.plans[k]))).collect();
            drop(log);
            for (k, after) in found {
                let plan = &self.plans[k];
                let Outcome::Copied(bytes) = out[k] else {
                    continue;
                };
                if after {
                    add(C::Late, 1);
                    continue;
                }
                add(C::Missed, 1);
                let n = MISSED_ALL.fetch_add(1, Ordering::Relaxed) + 1;
                if n <= 32 || n.is_power_of_two() {
                    tracing::warn!(
                        n,
                        by = ?self.by,
                        copy = plan.id,
                        range = format_args!("{:#x}..{:#x}", plan.from, plan.to),
                        bytes,
                        "VICTORY_REFRESH_DIRTY: the planner would have left out a refresh that copied bytes: a missed write"
                    );
                }
            }
        }
        let ns = (began.elapsed().as_nanos() as u64).saturating_sub(printed);
        add(C::PlanNs, ns);
        add(C::FinishNs, ns);
        add(C::CheckNs, printed);
    }
}

// ---------------------------------------------------------------------------
// Counters.

#[derive(Clone, Copy)]
enum C {
    Flushes,
    FrontFlushes,
    Spans,
    Skipped,
    Eligible,
    Outside,
    InPlace,
    Window,
    Unwatched,
    GpuWritten,
    Unsized,
    CopyOrder,
    NoCert,
    Changed,
    Unasked,
    Moving,
    Redrained,
    Ranges,
    Remaps,
    Ended,
    Overflows,
    New,
    Refused,
    Aliased,
    CheckedClean,
    Agreed,
    Missed,
    Late,
    Soft,
    Unseen,
    /// r33: refreshes r32's rule (ever declared written, or given to
    /// shaders in the submission) would have called shader-written, and
    /// of all refreshes those given to shaders in the submission.
    Latched,
    Shaded,
    /// r33: the planner's time by part: the log taken, the decisions, the
    /// settle, and the end (certificates, comparison).
    DrainNs,
    DecideNs,
    SettleNs,
    FinishNs,
    PlanNs,
    /// r34: after the settle, the counting and the skips taken out (the
    /// rest of the planner's own time), and `VICTORY_POLLED_CHECK`'s looks
    /// at skips (not the planner's).
    CountNs,
    CheckNs,
}

const COUNTS: usize = C::CheckNs as usize + 1;

static COUNT: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];

/// Missed writes since the start (compare mode), for the tests.
static MISSED_ALL: AtomicU64 = AtomicU64::new(0);

fn add(c: C, n: u64) {
    COUNT[c as usize].fetch_add(n, Ordering::Relaxed);
}

/// Logs the planner's counters per frame and starts again; nothing when off.
pub(crate) fn line(frames: f64) {
    let mode = mode();
    if mode == Mode::Off {
        return;
    }
    let frames = frames.max(1.0);
    let c: [f64; COUNTS] = std::array::from_fn(|i| COUNT[i].swap(0, Ordering::Relaxed) as f64 / frames);
    let live = state().certs.len();
    let v = |what: C| c[what as usize];
    let mode = if mode == Mode::On { "1" } else { "compare" };
    tracing::info!(
        "refresh dirty, per frame (VICTORY_REFRESH_DIRTY={mode}): {:.1} flushes planned ({:.1} in front), {:.0} refreshes, {:.0} eligible, {:.0} proven clean (left out with no check with =1); \
         not eligible: {:.0} shader-written, {:.0} windows, {:.0} not write-tracked, {:.0} unsized views, {:.0} copy-order, {:.0} in place, {:.0} outside/twice; \
         eligible but checked: {:.0} no certificate, {:.0} copy changed, {:.0} not asked, {:.1} noted while planned ({:.1} drained again); dirty log: {:.0} ranges ({:.1} remaps/views), {:.0} certificates ended, {:.2} overflows; \
         certificates: {live} live, {:.0} new, {:.1} refused (stamp), {:.1} aliased, {:.0} full checks found clean; \
         compare: {:.0} agreed, {:.2} MISSED, {:.2} written after the plan, {:.2} checked unclean with nothing copied, {:.0} not seen; planner {:.3} ms          (log {:.3}, decisions {:.3}, settle {:.3}, counting {:.3}, end {:.3}, other {:.3}; VICTORY_POLLED_CHECK's looks at skips {:.3} ms, not in it); shader-written by r32's latch {:.0} (given to shaders in the submission {:.0}),          by the r33 epoch {:.0} ({})",
        v(C::Flushes),
        v(C::FrontFlushes),
        v(C::Spans),
        v(C::Eligible),
        v(C::Skipped),
        v(C::GpuWritten),
        v(C::Window),
        v(C::Unwatched),
        v(C::Unsized),
        v(C::CopyOrder),
        v(C::InPlace),
        v(C::Outside),
        v(C::NoCert),
        v(C::Changed),
        v(C::Unasked),
        v(C::Moving),
        v(C::Redrained),
        v(C::Ranges),
        v(C::Remaps),
        v(C::Ended),
        v(C::Overflows),
        v(C::New),
        v(C::Refused),
        v(C::Aliased),
        v(C::CheckedClean),
        v(C::Agreed),
        v(C::Missed),
        v(C::Late),
        v(C::Soft),
        v(C::Unseen),
        v(C::PlanNs) / 1e6,
        v(C::DrainNs) / 1e6,
        v(C::DecideNs) / 1e6,
        v(C::SettleNs) / 1e6,
        v(C::CountNs) / 1e6,
        v(C::FinishNs) / 1e6,
        (v(C::PlanNs) - v(C::DrainNs) - v(C::DecideNs) - v(C::SettleNs) - v(C::CountNs) - v(C::FinishNs)).max(0.0) / 1e6,
        v(C::CheckNs) / 1e6,
        v(C::Latched),
        v(C::Shaded),
        v(C::GpuWritten),
        match crate::unified::epoch() {
            Some(n) => format!("VICTORY_WRITTEN_EPOCH {n} frames"),
            None => "epoch off: the latch decides".into(),
        },
    );
}

// ---------------------------------------------------------------------------
// Tests.

/// Tests: the planner in `mode` until dropped, with nothing kept from
/// before (no certificate, an empty log).
#[cfg(test)]
pub(super) struct Forced;

#[cfg(test)]
impl Forced {
    pub(super) fn new(mode: Mode) -> Forced {
        reset();
        FORCED.store(
            match mode {
                Mode::Off => 0,
                Mode::Compare => 1,
                Mode::On => 2,
            },
            Ordering::SeqCst,
        );
        Forced
    }
}

#[cfg(test)]
impl Drop for Forced {
    fn drop(&mut self) {
        FORCED.store(0, Ordering::SeqCst);
        reset();
    }
}

#[cfg(test)]
fn reset() {
    let mut st = state();
    st.forget_all();
    let mut log = locked(&LOG);
    log.entries.clear();
    log.overflow = false;
    st.drained = STAMP.load(Ordering::SeqCst);
}

/// Tests: whether a plan made now would leave `[at, at + len)` of `shadow`
/// out with no check.
#[cfg(test)]
pub(super) fn would_skip(shadow: &Arc<Shadow>, at: usize, len: usize) -> bool {
    let mut st = state();
    st.drain();
    let f = shadow.dirty_facts();
    let (a, b) = (at.max(f.start), (at + len).min(f.end));
    let copy = Arc::as_ptr(shadow) as usize;
    let decision = st.decide(copy, &f, a, b, false);
    let mut plans = [Plan { copy, id: f.id, asked: (at, at + len), from: a, to: b, changes: f.changes, decision, print: None }];
    settle(&mut st, &mut plans, &[(shadow.clone(), at, at + len)], &|_| false);
    plans[0].decision == Decision::Skip
}

/// Tests: whether `shadow` has a certificate.
#[cfg(test)]
pub(super) fn certified(shadow: &Arc<Shadow>) -> bool {
    let mut st = state();
    st.drain();
    st.certs.get(&(Arc::as_ptr(shadow) as usize)).is_some_and(|c| c.id == shadow.id())
}

/// Tests: missed writes found so far.
#[cfg(test)]
pub(super) fn missed() -> u64 {
    MISSED_ALL.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::super::refresh_tests::{Random, memory, one_submission, ours, same, title};
    use super::super::{Batch, lean};
    use super::{C, COUNT, Entry, Forced, Mode, certified, missed, parse, state, would_skip};
    use crate::shadow::Shadow;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, MapViewOfFileEx, PAGE_READWRITE,
        UnmapViewOfFile,
    };

    const PAGE: usize = 64 << 10;

    type Refresh = (Arc<Shadow>, usize, usize);

    #[test]
    fn the_switch_reads_its_three_values() {
        assert_eq!(parse(None), Mode::Off);
        assert_eq!(parse(Some("0")), Mode::Off);
        assert_eq!(parse(Some("1")), Mode::On);
        assert_eq!(parse(Some(" compare ")), Mode::Compare);
        assert_eq!(parse(Some("yes")), Mode::Off);
    }

    /// A flush of `ranges` (copy, at, len) as a submission's barrier makes
    /// one, with the planner as forced.
    fn flush(ranges: &[Refresh]) {
        let mut batch = Batch::default();
        for (shadow, at, len) in ranges {
            batch.add(shadow, *at, *len);
        }
        batch.flush(lean::Cause::End);
    }

    fn ask(ranges: &[Refresh]) {
        let asked: Vec<(usize, usize)> = ranges.iter().filter(|r| !r.0.unwatched()).map(|r| (r.1, r.1 + r.2)).collect();
        crate::watch::ask_once(&asked);
    }

    /// One submission: its asking, one flush, the asking's end.
    fn submit(ranges: &[Refresh]) {
        ask(ranges);
        flush(ranges);
        crate::watch::ask_once_end();
    }

    /// Submissions until the copy holds a certificate (view memory takes a
    /// few: it is guarded, then known by its bits).
    fn settle(ranges: &[Refresh], copy: &Arc<Shadow>, what: &str) {
        for _ in 0..100 {
            submit(ranges);
            if certified(copy) {
                return;
            }
        }
        panic!("{what}: never certified");
    }

    fn holds(copy: &Arc<Shadow>, data: *mut u8) -> bool {
        let (start, len) = copy.span();
        same(data, start as usize, start as usize, len as usize)
    }

    fn fill(at: usize, len: usize, value: u8) {
        // SAFETY: the test's own memory.
        unsafe { std::ptr::write_bytes(at as *mut u8, value, len) };
    }

    /// A section of `len` bytes, and a view of it at `at` (any address if
    /// 0), told as the runtime tells of them.
    fn view(len: usize, at: usize) -> (usize, usize) {
        // SAFETY: a pagefile section of our own and a view of it.
        unsafe {
            let section = CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, 0, len as u32, std::ptr::null());
            assert!(!section.is_null());
            let view = if at == 0 {
                MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, len).Value as usize
            } else {
                MapViewOfFileEx(section, FILE_MAP_WRITE, 0, 0, len, at as *const _).Value as usize
            };
            assert_ne!(view, 0);
            crate::title_memory_section(section as usize, len as u64, true);
            crate::title_memory_remapped(view, len);
            crate::title_memory_view(view, len, section as usize, 0);
            (view, section as usize)
        }
    }

    /// Another view of `section`, told.
    fn second_view(section: usize, len: usize) -> usize {
        // SAFETY: a section of our own.
        let at = unsafe { MapViewOfFile(section as _, FILE_MAP_WRITE, 0, 0, len).Value as usize };
        assert_ne!(at, 0);
        crate::title_memory_remapped(at, len);
        crate::title_memory_view(at, len, section, 0);
        at
    }

    /// What shaders wrote in `[from, from + n)` of `z` lands in title memory
    /// (with the submission's asking standing).
    fn land(z: &(Arc<Shadow>, *mut u8, usize, usize), from: usize, n: usize, value: u8) {
        let (copy, data, start, _) = z;
        crate::watch::landing(from, n);
        fill(from, n, value);
        // SAFETY: inside the copy.
        unsafe { std::ptr::write_bytes(data.add(from - start), value, n) };
        crate::watch::wrote(from, n);
        copy.copy_back_done(&[(from, from + n)]);
    }

    fn skipped() -> u64 {
        COUNT[C::Skipped as usize].load(Ordering::Relaxed)
    }

    /// The log's entries end the certificates they overlap, of every
    /// length, and only those older than they are.
    #[test]
    fn entries_end_the_certificates_they_overlap_and_no_others() {
        let _one = one_submission();
        let _forced = Forced::new(Mode::Compare);
        // (Fake copies, far from any memory: the table alone.)
        let base = 0x7100_0000_0000usize;
        let mut st = state();
        st.drain();
        let now = st.drained;
        let certs = [
            (1usize, base, base + 4096),
            (2, base + 4096, base + 8192),
            (3, base + 3 * PAGE, base + 3 * PAGE + 100),
            (4, base, base + (2 << 20)),
            (5, base + (64 << 20), base + (64 << 20) + (300 << 20)),
            (6, base + 10 * PAGE, base + 11 * PAGE),
        ];
        for &(copy, from, to) in &certs {
            assert!(st.certify(copy, copy as u64, from, to, now, 0, None));
        }
        // An entry on page 0 (newer): 1, 2 and 4 end; 3 (page 3) and 6 stay.
        let e = Entry { stamp: now + 1, from: base + 100, to: base + 200, map: false };
        assert_eq!(st.end_over(&e), 3);
        let left: Vec<usize> = { let mut v: Vec<usize> = st.certs.keys().copied().collect(); v.sort(); v };
        assert_eq!(left, [3, 5, 6]);
        // An entry no newer than a certificate ends nothing.
        let old = Entry { stamp: now, from: base + 3 * PAGE, to: base + 4 * PAGE, map: true };
        assert_eq!(st.end_over(&old), 0);
        // The longest tier, from far inside.
        let e = Entry { stamp: now + 2, from: base + (200 << 20), to: base + (200 << 20) + 1, map: true };
        assert_eq!(st.end_over(&e), 1);
        assert!(!st.certs.contains_key(&5));
        // A certificate whose stamp is below what was taken is refused.
        assert!(!st.certify(7, 7, base, base + 1, now.wrapping_sub(1), 0, None) || now == 0);
        st.forget_all();
    }

    /// A clean range is left out with no check, and one inside it; the copy
    /// holds title memory; and a write of any kind ends it: the title's,
    /// found by the next asking; ours while an asking stands; shaders'
    /// declared and landed.
    #[test]
    fn a_certificate_stands_until_a_write_and_never_hides_one() {
        for view in [false, true] {
            let _one = one_submission();
            let _forced = Forced::new(Mode::On);
            const LEN: usize = 8 * PAGE;
            let region = title(LEN, view);
            fill(region, LEN, 1);
            let data = memory(LEN);
            let copy = Shadow::unbacked(region as u64, data, LEN as u64, false);
            let all: Vec<Refresh> = vec![(copy.clone(), region, LEN)];
            settle(&all, &copy, "taken");
            assert!(holds(&copy, data), "view {view}: the copy holds title memory");

            // Clean: left out, the range and one inside it.
            ask(&all);
            assert!(would_skip(&copy, region, LEN), "view {view}: clean is left out");
            assert!(would_skip(&copy, region + PAGE + 5, PAGE), "view {view}: inside, left out");
            let before = skipped();
            flush(&all);
            assert_eq!(skipped(), before + 1, "view {view}: the flush left it out");
            crate::watch::ask_once_end();

            // (a) The title writes a page; the next asking finds it.
            // SAFETY: the test's own memory.
            unsafe { ((region + 2 * PAGE + 16) as *mut u8).write_volatile(3) };
            ask(&all);
            assert!(!would_skip(&copy, region, LEN), "view {view}: the title's write ends it");
            flush(&all);
            crate::watch::ask_once_end();
            assert!(holds(&copy, data), "view {view}: the title's write is in the copy");
            settle(&all, &copy, "after the title's write");

            // (b) Our own write while the asking stands.
            ask(&all);
            ours(region + PAGE + 8, 2);
            assert!(!would_skip(&copy, region, LEN), "view {view}: our write ends it");
            flush(&all);
            crate::watch::ask_once_end();
            assert!(holds(&copy, data), "view {view}: our write is in the copy");
            settle(&all, &copy, "after our write");

            // (c) A write between polls: inside the asking that stands, the
            // plan says what the full check says; the next asking finds it.
            ask(&all);
            // SAFETY: as above.
            unsafe { ((region + 6 * PAGE + 1) as *mut u8).write_volatile(5) };
            if would_skip(&copy, region, LEN) {
                assert!(copy.nothing_new(region, LEN), "view {view}: left out where the full check would refresh");
            }
            flush(&all);
            crate::watch::ask_once_end();
            ask(&all);
            assert!(!would_skip(&copy, region, LEN), "view {view}: the write between polls ends it");
            flush(&all);
            crate::watch::ask_once_end();
            assert!(holds(&copy, data), "view {view}: the write between polls is in the copy");
            settle(&all, &copy, "after the write between polls");

            // (d) Shaders write a range: declared, then landed.
            ask(&all);
            let shaded = (region + 3 * PAGE, 256);
            copy.writing(shaded.0, shaded.1);
            assert!(!would_skip(&copy, region, LEN), "view {view}: declared shader writes end it");
            crate::watch::landing(shaded.0, shaded.1);
            fill(shaded.0, shaded.1, 4);
            // SAFETY: inside the copy.
            unsafe { std::ptr::write_bytes(data.add(shaded.0 - region), 4, shaded.1) };
            crate::watch::wrote(shaded.0, shaded.1);
            copy.copy_back_done(&[(shaded.0, shaded.0 + shaded.1)]);
            assert!(!would_skip(&copy, region, LEN), "view {view}: the landing ends it");
            crate::watch::ask_once_end();
            settle(&all, &copy, "after the landing");
            assert!(holds(&copy, data), "view {view}: the landing is in the copy");
        }
    }

    /// The runtime maps another section at the same address: no byte was
    /// written there, and the copy must take the new ones all the same.
    #[test]
    fn a_remap_at_the_same_address_ends_the_certificate() {
        let _one = one_submission();
        let _forced = Forced::new(Mode::On);
        const LEN: usize = 4 * PAGE;
        let (at, first) = view(LEN, 0);
        fill(at, LEN, 1);
        let data = memory(LEN);
        let copy = Shadow::unbacked(at as u64, data, LEN as u64, false);
        let all: Vec<Refresh> = vec![(copy.clone(), at, LEN)];
        settle(&all, &copy, "taken");
        // The bytes of the next section, written elsewhere.
        // SAFETY: a pagefile section of our own, a view of it of ours, let go.
        let next = unsafe {
            let next = CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, 0, LEN as u32, std::ptr::null());
            assert!(!next.is_null());
            let ours = MapViewOfFile(next, FILE_MAP_WRITE, 0, 0, LEN);
            std::ptr::write_bytes(ours.Value.cast::<u8>(), 7, LEN);
            UnmapViewOfFile(ours);
            next as usize
        };
        {
            let _changing = crate::title_memory_remapping();
            crate::title_memory_unmapping(at, LEN);
            // SAFETY: our view; mapped again at the same address.
            unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: at as *mut _ });
                let again = MapViewOfFileEx(next as _, FILE_MAP_WRITE, 0, 0, LEN, at as *const _).Value as usize;
                assert_eq!(again, at, "mapped again at the same address");
            }
        }
        let _ = first;
        crate::title_memory_section(next, LEN as u64, true);
        crate::title_memory_remapped(at, LEN);
        crate::title_memory_view(at, LEN, next, 0);
        assert!(!certified(&copy), "the remap ends the certificate");
        ask(&all);
        assert!(!would_skip(&copy, at, LEN), "nothing left out after the remap");
        flush(&all);
        crate::watch::ask_once_end();
        for _ in 0..4 {
            submit(&all);
        }
        assert!(holds(&copy, data), "the copy holds the new section's bytes");

        // Write-watched memory told of a remap: the same.
        let region = title(LEN, false);
        fill(region, LEN, 1);
        let data = memory(LEN);
        let copy = Shadow::unbacked(region as u64, data, LEN as u64, false);
        let all: Vec<Refresh> = vec![(copy.clone(), region, LEN)];
        settle(&all, &copy, "write-watched, taken");
        crate::title_memory_remapped(region + PAGE, 100);
        assert!(!certified(&copy), "write-watched: the remap ends the certificate");
    }

    /// Bytes shown at two addresses: a copy of one view is never
    /// certified, and a write through the other is in it after the next
    /// submission. And over write-watched memory, what shaders wrote
    /// through another copy (landed in title memory) ends the certificates
    /// of the copies over the same bytes.
    #[test]
    fn a_write_through_another_view() {
        let _one = one_submission();
        let _forced = Forced::new(Mode::On);
        const LEN: usize = 4 * PAGE;
        let (a, section) = view(LEN, 0);
        let b = second_view(section, LEN);
        fill(a, LEN, 1);
        let data = memory(LEN);
        let copy = Shadow::unbacked(a as u64, data, LEN as u64, false);
        let all: Vec<Refresh> = vec![(copy.clone(), a, LEN)];
        for _ in 0..8 {
            submit(&all);
        }
        assert!(!certified(&copy), "a copy of bytes shown elsewhere is not certified");
        // SAFETY: the other view of the test's own section.
        unsafe { ((b + PAGE + 40) as *mut u8).write_volatile(9) };
        for _ in 0..2 {
            submit(&all);
        }
        assert!(holds(&copy, data), "the write through the other view is in the copy");

        // Two copies over write-watched memory, one inside the other.
        const BIG: usize = 8 * PAGE;
        let region = title(BIG, false);
        fill(region, BIG, 1);
        let (outer_data, inner_data) = (memory(BIG), memory(4 * PAGE));
        let outer = Shadow::unbacked(region as u64, outer_data, BIG as u64, false);
        let inner = Shadow::unbacked((region + 2 * PAGE) as u64, inner_data, (4 * PAGE) as u64, false);
        let both: Vec<Refresh> = vec![(outer.clone(), region, BIG), (inner.clone(), region + 2 * PAGE, 4 * PAGE)];
        settle(&both, &outer, "outer");
        settle(&both, &inner, "inner");
        ask(&both);
        let shaded = (region + 3 * PAGE + 64, 128);
        inner.writing(shaded.0, shaded.1);
        crate::watch::landing(shaded.0, shaded.1);
        fill(shaded.0, shaded.1, 6);
        // SAFETY: inside the inner copy.
        unsafe { std::ptr::write_bytes(inner_data.add(shaded.0 - region - 2 * PAGE), 6, shaded.1) };
        crate::watch::wrote(shaded.0, shaded.1);
        inner.copy_back_done(&[(shaded.0, shaded.0 + shaded.1)]);
        assert!(!would_skip(&outer, region, BIG), "what landed through the inner copy ends the outer one's");
        flush(&both);
        crate::watch::ask_once_end();
        assert!(holds(&outer, outer_data), "the outer copy holds what landed");
    }

    /// The layer's own tests of refreshes (`host::refresh_tests`), whose
    /// flushes go through the planner here: with `1` every refreshed range
    /// still holds title memory; with `compare` no missed write is found.
    #[test]
    fn the_layers_refresh_tests_pass_with_the_plan() {
        for mode in [Mode::On, Mode::Compare] {
            let before = missed();
            let skipped_before = skipped();
            {
                let _forced = Forced::new(mode);
                super::super::refresh_tests::refreshed_ranges_hold_title_memory();
                super::super::refresh_tests::askings_of_other_threads_beside_a_submission();
            }
            assert_eq!(missed(), before, "{mode:?}: compare found a missed write");
            assert!(skipped() > skipped_before, "{mode:?}: the plan proved some refreshes clean");
        }
    }

    /// Whatever is written, asked, refreshed, declared, landed and remapped
    /// in any order over copies that overlap: the plan never leaves out a
    /// refresh the full check would make, flushes with it (`1`) leave every
    /// copy holding title memory, and with `compare` no missed write is
    /// found.
    #[test]
    fn the_plan_never_leaves_out_what_the_full_check_would_refresh() {
        random_plan(false);
    }

    /// r33, stage 1: with the epoch, copies the card's copies declared
    /// written (the latch set) and copies shaders wrote frames ago are the
    /// planner's too; the same random steps never find it leaving out what
    /// the full check would refresh. (Epoch 0: no declaration keeps a copy
    /// out, the certificates alone decide.)
    #[test]
    fn with_the_epoch_copies_declared_written_never_hide_a_write() {
        let _epoch = crate::unified::ForcedEpoch::new(Some(0));
        random_plan(true);
    }

    /// The random steps; `latched`: every copy is declared written first
    /// (a card copy, left on the card) and shaders write the third.
    fn random_plan(latched: bool) {
        for mode in [Mode::On, Mode::Compare] {
            for view_memory in [false, true] {
                let _one = one_submission();
                let _forced = Forced::new(mode);
                let missed_before = missed();
                const PAGES: usize = 12;
                const LEN: usize = PAGES * PAGE;
                let (region, section) = if view_memory { view(LEN, 0) } else { (title(LEN, false), 0) };
                fill(region, LEN, 1);
                // Three copies over one another, none on a page line at its
                // ends; the last one is the one shaders write.
                let shapes = [(0, LEN), (3 * PAGE + 200, 6 * PAGE), (5 * PAGE + 40, 3 * PAGE)];
                let copies: Vec<(Arc<Shadow>, *mut u8, usize, usize)> = shapes
                    .iter()
                    .map(|&(off, len)| {
                        let data = memory(len);
                        (Shadow::unbacked((region + off) as u64, data, len as u64, false), data, region + off, len)
                    })
                    .collect();
                let every: Vec<Refresh> = copies.iter().map(|c| (c.0.clone(), c.2, c.3)).collect();
                if latched {
                    for (copy, _, start, len) in &copies {
                        copy.left_on_card(*start as u64, *len as u64, false);
                        assert!(copy.dirty_facts().latched, "the latch is set");
                    }
                    copies[2].0.note_declared(true, false);
                    assert!(!copies[2].0.dirty_facts().gpu_written, "epoch 0: written for no frame");
                }
                let mut random = Random(0x5EED_D1E7_0000_0001 ^ (view_memory as u64) << 7 ^ (mode == Mode::On) as u64 ^ (latched as u64) << 9);
                let (mut left_out, mut settled) = (0, 0);
                let mut asking = false;
                // A shader write of the third copy declared and not landed.
                let mut shading: Option<(usize, usize)> = None;
                for step in 0..3000 {
                    let k = random.below(copies.len());
                    let (copy, data, start, len) = &copies[k];
                    let (start, len) = (*start, *len);
                    let (a, b) = if random.below(4) == 0 {
                        let a = start + random.below(len);
                        (a, (a + 1 + random.below(start + len - a)).min(start + len))
                    } else {
                        let a = start + random.below(4) * len / 5 + 300;
                        (a, a + len / 4)
                    };
                    match random.below(14) {
                        0 | 1 => {
                            // SAFETY: the test's own memory.
                            unsafe { ((region + random.below(LEN)) as *mut u8).write_volatile(step as u8) };
                        }
                        2 => {
                            if asking {
                                ours(region + random.below(LEN), step as u8);
                            }
                        }
                        3 => {
                            crate::watch::ask_once_end();
                            ask(&every[..1 + random.below(every.len())]);
                            asking = true;
                        }
                        4 => {
                            crate::watch::ask_once_end();
                            asking = false;
                        }
                        5 => {
                            copy.update(a, b - a);
                        }
                        6 if asking => {
                            // Shaders write through the third copy: declared
                            // now, landed at a later step (checks come between).
                            match shading.take() {
                                None => {
                                    let (z, _, zstart, zlen) = &copies[2];
                                    let from = zstart + random.below(zlen - 512);
                                    let n = 1 + random.below(511);
                                    if latched {
                                        z.note_declared(true, false);
                                    }
                                    z.writing(from, n);
                                    shading = Some((from, n));
                                }
                                Some((from, n)) => land(&copies[2], from, n, step as u8),
                            }
                        }
                        7 => {
                            // The runtime remaps a page (the same view again).
                            let at = region + random.below(PAGES) * PAGE;
                            crate::title_memory_remapped(at, PAGE);
                            if view_memory {
                                crate::title_memory_view(region, LEN, section, 0);
                            }
                        }
                        8 => {
                            // A flush of some ranges, inside the asking or not.
                            let ranges: Vec<Refresh> = (0..1 + random.below(3))
                                .map(|_| {
                                    let c = &copies[random.below(copies.len())];
                                    let a = c.2 + random.below(c.3);
                                    (c.0.clone(), a, 1 + random.below(c.2 + c.3 - a))
                                })
                                .collect();
                            flush(&ranges);
                        }
                        9 => {
                            // A new asking of everything and a flush of it all:
                            // every copy holds title memory.
                            crate::watch::ask_once_end();
                            ask(&every);
                            asking = true;
                            if let Some((from, n)) = shading.take() {
                                land(&copies[2], from, n, step as u8);
                            }
                            flush(&every);
                            for (copy, data, ..) in &copies {
                                assert!(holds(copy, *data), "{mode:?}, view {view_memory}, step {step}: a flush left a copy behind");
                            }
                            settled += 1;
                        }
                        _ => {
                            if would_skip(copy, a, b - a) {
                                left_out += 1;
                                assert!(
                                    copy.nothing_new(a, b - a),
                                    "{mode:?}, view {view_memory}, step {step}, asking {asking}: left out where the full check would refresh"
                                );
                            }
                            let _ = data;
                        }
                    }
                }
                assert!(settled > 0);
                assert!(left_out > 0, "{mode:?}, view {view_memory}: the plan left something out");
                crate::watch::ask_once_end();
                ask(&every);
                if let Some((from, n)) = shading.take() {
                    land(&copies[2], from, n, 0xEE);
                }
                flush(&every);
                crate::watch::ask_once_end();
                for (copy, data, ..) in &copies {
                    assert!(holds(copy, *data), "{mode:?}, view {view_memory}: a copy holds title memory at the end");
                }
                assert_eq!(missed(), missed_before, "{mode:?}, view {view_memory}: compare found a missed write");
            }
        }
    }

    /// r33, stage 1: a copy the card's own copy declared written (bytes the
    /// CPU had) is the planner's with the epoch and not without it; one
    /// shaders write is kept out for the epoch's frames, then let in.
    #[test]
    fn the_epoch_lets_card_copied_copies_in_and_shader_written_ones_after_their_frames() {
        let _one = one_submission();
        let _forced = Forced::new(Mode::On);
        const LEN: usize = 2 * PAGE;
        let region = title(LEN, false);
        fill(region, LEN, 1);
        let data = memory(LEN);
        let copy = Shadow::unbacked(region as u64, data, LEN as u64, false);
        let all: Vec<Refresh> = vec![(copy.clone(), region, LEN)];
        settle(&all, &copy, "taken");
        // The card copies CPU bytes into it: r32's latch.
        copy.left_on_card(region as u64, 256, false);
        {
            let _latch = crate::unified::ForcedEpoch::new(None);
            ask(&all);
            assert!(!would_skip(&copy, region, LEN), "the latch keeps it out");
            crate::watch::ask_once_end();
        }
        let _epoch = crate::unified::ForcedEpoch::new(Some(3));
        ask(&all);
        assert!(would_skip(&copy, region, LEN), "with the epoch a card copy of CPU bytes keeps nothing out");
        crate::watch::ask_once_end();
        // Shaders write it (unordered access): out for three frames.
        copy.note_declared(true, false);
        for frame in 0..3 {
            ask(&all);
            assert!(!would_skip(&copy, region, LEN), "frame {frame}: shader-written");
            crate::watch::ask_once_end();
            crate::frame::test_advance();
        }
        ask(&all);
        assert!(would_skip(&copy, region, LEN), "three frames with no shader write: the planner's again");
        crate::watch::ask_once_end();
        // A card copy of shader-written bytes counts as a shader write.
        copy.note_declared(false, true);
        ask(&all);
        assert!(!would_skip(&copy, region, LEN), "a copy of GPU bytes is a shader write");
        crate::watch::ask_once_end();
        assert!(holds(&copy, data));
    }

    /// The planner's cost per refresh, with every copy certified (run by
    /// hand: `cargo test -p victory-gpu --lib planner_cost -- --ignored
    /// --nocapture --test-threads=1`).
    #[test]
    #[ignore = "a measurement"]
    fn planner_cost() {
        let _one = one_submission();
        let _forced = Forced::new(Mode::On);
        const COPIES: usize = 6000;
        const EACH: usize = 640;
        let len = (COPIES * EACH).next_multiple_of(PAGE);
        let region = title(len, false);
        fill(region, len, 1);
        let data = memory(len);
        let copies: Vec<Refresh> = (0..COPIES)
            .map(|i| {
                // SAFETY: inside the test's memory.
                let copy = Shadow::unbacked((region + i * EACH) as u64, unsafe { data.add(i * EACH) }, EACH as u64, false);
                (copy, region + i * EACH, EACH)
            })
            .collect();
        for _ in 0..4 {
            submit(&copies);
        }
        let certified = copies.iter().filter(|c| certified(&c.0)).count();
        let rounds = 20;
        let before = COUNT[C::PlanNs as usize].load(Ordering::Relaxed);
        let parts: Vec<u64> = [C::DrainNs, C::DecideNs, C::SettleNs, C::FinishNs].iter().map(|&c| COUNT[c as usize].load(Ordering::Relaxed)).collect();
        let skipped_before = skipped();
        let began = std::time::Instant::now();
        for round in 0..rounds {
            // A few pages written each round, as the title does.
            for k in 0..8 {
                // SAFETY: the test's own memory.
                unsafe { ((region + ((round * 8 + k) * 7919 % len)) as *mut u8).write_volatile(round as u8) };
            }
            submit(&copies);
        }
        let wall = began.elapsed().as_secs_f64() * 1e3 / rounds as f64;
        let plan = (COUNT[C::PlanNs as usize].load(Ordering::Relaxed) - before) as f64 / 1e6 / rounds as f64;
        let split: Vec<f64> = [C::DrainNs, C::DecideNs, C::SettleNs, C::FinishNs]
            .iter()
            .zip(&parts)
            .map(|(&c, &b)| (COUNT[c as usize].load(Ordering::Relaxed) - b) as f64 / 1e6 / rounds as f64)
            .collect();
        let left_out = (skipped() - skipped_before) as f64 / rounds as f64;
        // The same submissions with the planner off: every refresh checked.
        drop(_forced);
        let _off = Forced::new(Mode::Off);
        let began = std::time::Instant::now();
        for round in 0..rounds {
            for k in 0..8 {
                // SAFETY: the test's own memory.
                unsafe { ((region + ((round * 8 + k) * 7919 % len)) as *mut u8).write_volatile(round as u8 ^ 0x55) };
            }
            submit(&copies);
        }
        let off = began.elapsed().as_secs_f64() * 1e3 / rounds as f64;
        println!("without the planner the whole submission {off:.2} ms");
        println!(
            "{COPIES} refreshes, {certified} certified: planner {plan:.3} ms a submission ({:.0} ns a refresh; log {:.3}, decisions {:.3}, settle {:.3}, end {:.3}), {left_out:.0} left out; the whole submission {wall:.2} ms",
            plan * 1e6 / COPIES as f64,
            split[0],
            split[1],
            split[2],
            split[3],
        );
    }

    /// `VICTORY_POLLED_CHECK` on, every skip looked at, until dropped.
    struct PolledEvery;

    impl PolledEvery {
        fn new() -> PolledEvery {
            lean::POLLED_FORCED.store(1, Ordering::SeqCst);
            PolledEvery
        }
    }

    impl Drop for PolledEvery {
        fn drop(&mut self) {
            lean::POLLED_FORCED.store(0, Ordering::SeqCst);
        }
    }

    fn pcs() -> [u64; 5] {
        use lean::Pc::*;
        [Card, After, Missed, PrintAfter, PrintMissed].map(lean::pc_get)
    }

    /// r34: run 20261128-203028's "differs from title memory" warnings
    /// came from copies whose bytes are the card's (mapped shader-written
    /// copies). The check now tells three cases apart, on a skip of the
    /// planner's:
    /// 1. shader writes kept on the card (a mapped copy, latched, its
    ///    epoch over): the copy differs from title memory, rightly: "the
    ///    card's own", no missed write, and the title's bytes are as the
    ///    certificate found them;
    /// 2. a title write after the decision (found by the next asking):
    ///    "written after", and the next submission takes it;
    /// 3. a write nothing told of (here hidden from the write watch, as a
    ///    write through another mapping is): missed, by both looks.
    #[test]
    fn the_polled_check_tells_a_missed_write_from_the_cards_bytes_and_a_later_write() {
        use lean::{Left, Poll, Verdict};
        let _one = one_submission();
        let _forced = Forced::new(Mode::On);
        let _epoch = crate::unified::ForcedEpoch::new(Some(0));
        let _polled = PolledEvery::new();
        const LEN: usize = 4 * PAGE;

        // (1) The card's own bytes.
        let region = title(LEN, false);
        fill(region, LEN, 1);
        let data = memory(LEN);
        let copy = Shadow::unbacked_mapped(region as u64, data, LEN as u64);
        let all: Vec<Refresh> = vec![(copy.clone(), region, LEN)];
        settle(&all, &copy, "mapped, taken");
        copy.left_on_card((region + PAGE) as u64, PAGE as u64, true);
        // SAFETY: inside the test's copy: what shaders wrote, on the card.
        unsafe { std::ptr::write_bytes(data.add(PAGE), 0xab, PAGE) };
        let (before, skipped_before) = (pcs(), skipped());
        submit(&all);
        assert_eq!(skipped(), skipped_before + 1, "(1) the planner left it out");
        assert!(!holds(&copy, data), "(1) the copy differs from title memory, as the old check said");
        let after = pcs();
        assert_eq!(after[0], before[0] + 1, "(1) judged the card's own bytes");
        assert_eq!([after[2], after[4]], [before[2], before[4]], "(1) no missed write");
        assert_eq!(after[3], before[3], "(1) the title's bytes are as certified");

        // (2) A title write after the decision.
        let region = title(LEN, false);
        fill(region, LEN, 1);
        let data = memory(LEN);
        let copy = Shadow::unbacked(region as u64, data, LEN as u64, false);
        let all: Vec<Refresh> = vec![(copy.clone(), region, LEN)];
        settle(&all, &copy, "taken");
        let before = pcs();
        ask(&all);
        let asked = crate::watch::asking_now();
        // SAFETY: the test's own memory.
        unsafe { ((region + 2 * PAGE + 8) as *mut u8).write_volatile(7) };
        assert_eq!(lean::check_polled(Poll::Barrier, Left::Planner, &copy, region, LEN, asked), Some(Verdict::After), "(2) a later write");
        flush(&all);
        crate::watch::ask_once_end();
        let after = pcs();
        assert_eq!(after[1], before[1] + 2, "(2) both looks: written after");
        assert_eq!(after[3], before[3] + 1, "(2) the planner's look: written after");
        assert_eq!([after[2], after[4]], [before[2], before[4]], "(2) no missed write");
        submit(&all);
        assert!(holds(&copy, data), "(2) the next submission takes it");

        // (3) A write nothing tells of.
        settle(&all, &copy, "taken again");
        let before = pcs();
        // SAFETY: the test's own memory; its write-watch bits cleared after.
        unsafe {
            ((region + 3 * PAGE + 16) as *mut u8).write_volatile(9);
            assert_eq!(windows_sys::Win32::System::Memory::ResetWriteWatch((region + 3 * PAGE) as *const _, 4096), 0);
        }
        submit(&all);
        assert!(!holds(&copy, data), "(3) the copy missed it");
        ask(&all);
        assert!(copy.nothing_new(region, LEN), "(3) the full check would leave it out as well: not the planner's miss");
        crate::watch::ask_once_end();
        let after = pcs();
        assert_eq!(after[2], before[2] + 1, "(3) the copy's look: missed");
        assert_eq!(after[4], before[4] + 1, "(3) the planner's look: missed");
        // (Put right for the copies after: the page taken again.)
        copy.update(region, LEN);
    }

    /// r34, candidate paths of run 20261128-203028's warnings, which hold:
    /// - a shader write in the air past the r33 epoch (one frame here) and
    ///   its landing with no asking standing: the copy is never left out
    ///   while the write is in the air (its change count moved), takes the
    ///   landed bytes, and a copy around it (whose certificate the landing
    ///   does not end at once, as the full check does not see it either)
    ///   takes them at the next asking;
    /// - nothing that reads the write watch or title memory for the
    ///   checks (`watch::written_since`, the polled check, the
    ///   fingerprints) resets it: the next asking still finds the write.
    #[test]
    fn a_write_in_the_air_past_the_epoch_and_the_checks_own_reads_hide_nothing() {
        let _one = one_submission();
        let _forced = Forced::new(Mode::On);
        let _epoch = crate::unified::ForcedEpoch::new(Some(1));
        let _polled = PolledEvery::new();
        const LEN: usize = 8 * PAGE;
        let region = title(LEN, false);
        fill(region, LEN, 1);
        let (outer_data, inner_data) = (memory(LEN), memory(2 * PAGE));
        let outer = Shadow::unbacked(region as u64, outer_data, LEN as u64, false);
        let inner = Shadow::unbacked((region + 2 * PAGE) as u64, inner_data, (2 * PAGE) as u64, false);
        let both: Vec<Refresh> = vec![(outer.clone(), region, LEN), (inner.clone(), region + 2 * PAGE, 2 * PAGE)];
        settle(&both, &outer, "outer");
        settle(&both, &inner, "inner");
        let z = (inner.clone(), inner_data, region + 2 * PAGE, 2 * PAGE);
        // Shaders write the inner copy: declared, then frames pass.
        ask(&both);
        inner.note_declared(true, false);
        inner.writing(region + 2 * PAGE + 100, 64);
        crate::watch::ask_once_end();
        for frame in 0..4 {
            crate::frame::test_advance();
            ask(&both);
            assert!(!would_skip(&inner, region + 2 * PAGE, 2 * PAGE), "frame {frame}: in the air, never left out");
            crate::watch::ask_once_end();
        }
        assert!(!inner.dirty_facts().gpu_written, "the epoch is over");
        // It lands with no asking standing: title memory and the copy.
        {
            let (copy, data, start, _) = &z;
            let (from, n) = (region + 2 * PAGE + 100, 64);
            crate::watch::landing(from, n);
            fill(from, n, 0x5c);
            // SAFETY: inside the copy.
            unsafe { std::ptr::write_bytes(data.add(from - start), 0x5c, n) };
            crate::watch::wrote(from, n);
            copy.copy_back_done(&[(from, from + n)]);
        }
        submit(&both);
        assert!(holds(&inner, inner_data), "the inner copy holds what landed");
        assert!(holds(&outer, outer_data), "the outer copy takes it at the next asking");

        // The checks' own reads of title memory and the write watch.
        settle(&both, &outer, "outer again");
        // SAFETY: the test's own memory.
        unsafe { ((region + 5 * PAGE + 3) as *mut u8).write_volatile(0x77) };
        let asked = crate::watch::asking_now();
        let _ = crate::watch::written_since(region, region + LEN, asked);
        let _ = lean::check_polled(lean::Poll::Front, lean::Left::Planner, &outer, region, LEN, asked);
        let _ = lean::title_print(region, LEN);
        ask(&both);
        assert!(!would_skip(&outer, region, LEN), "the asking still finds the write");
        flush(&both);
        crate::watch::ask_once_end();
        assert!(holds(&outer, outer_data), "and the copy takes it");
    }

    /// Write-combined memory of ours (uncached reads, as card memory the CPU
    /// maps is, if faster than over the bus).
    fn write_combined(len: usize) -> *mut u8 {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_WRITECOMBINE, VirtualAlloc};
        // SAFETY: a plain allocation.
        let at = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE | PAGE_WRITECOMBINE) };
        assert!(!at.is_null());
        at.cast()
    }

    /// The counters this test reads, as they stand.
    fn counts(which: &[C]) -> Vec<u64> {
        which.iter().map(|&c| COUNT[c as usize].load(Ordering::Relaxed)).collect()
    }

    /// r34: the planner's cost in the shape of run 20261128-203028's world
    /// frames, per frame: 6,000 refreshes in 30 flushes, 2,800 of them of
    /// certified copies (2,760 small ones, 36 of 256 KiB and 4 of 8 MiB, in
    /// mapped copies of write-combined memory), 3,200 that are not the
    /// planner's (not write-tracked), a dirty log of 2,000 ranges of which
    /// 500 are remaps or views (all but a few away from the copies), and two
    /// title writes over the copies (some 30 certificates ended). Then the
    /// same with `VICTORY_POLLED_CHECK` looking at every skip (as r33 did)
    /// and at one in 64 (r34's default). Run by hand: `cargo test -p
    /// victory-gpu --lib --release planner_cost_game_shape -- --ignored
    /// --nocapture --test-threads=1`.
    #[test]
    #[ignore = "a measurement"]
    fn planner_cost_game_shape() {
        let _one = one_submission();
        let shapes: Vec<usize> =
            std::iter::repeat_n(640usize, 2760).chain(std::iter::repeat_n(256 << 10, 36)).chain(std::iter::repeat_n(8 << 20, 4)).collect();
        // (Small copies 4 KiB apart: a 64 KiB page holds 16, as buffers in
        // the title's heaps lie.)
        let place = |len: usize| if len < 4096 { 4096 } else { len.next_multiple_of(PAGE) };
        let len: usize = shapes.iter().map(|&l| place(l)).sum::<usize>().next_multiple_of(PAGE);
        let region = title(len, false);
        fill(region, len, 1);
        let data = write_combined(len);
        // SAFETY: our memory.
        unsafe { std::ptr::write_bytes(data, 1, len) };
        let mut at = 0;
        let mut planned: Vec<Refresh> = Vec::new();
        for &l in &shapes {
            // SAFETY: inside the test's memory.
            let copy = Shadow::unbacked_mapped((region + at) as u64, unsafe { data.add(at) }, l as u64);
            planned.push((copy, region + at, l));
            at += place(l);
        }
        // The others: copies of memory that is not write-watched.
        const OTHERS: usize = 3200;
        let plain = memory(OTHERS * 4096);
        let plain_data = memory(OTHERS * 4096);
        let others: Vec<Refresh> = (0..OTHERS)
            .map(|i| {
                // SAFETY: inside the test's memory.
                let copy = Shadow::unbacked(plain as u64 + (i * 4096) as u64, unsafe { plain_data.add(i * 4096) }, 640, false);
                (copy, plain as usize + i * 4096, 640)
            })
            .collect();
        // One flush's refreshes: planned and not, in turn.
        let mut all: Vec<Refresh> = Vec::with_capacity(planned.len() + others.len());
        let (mut p, mut o) = (planned.iter(), others.iter());
        loop {
            match (p.next(), o.next()) {
                (None, None) => break,
                (a, b) => all.extend(a.into_iter().chain(b).cloned()),
            }
        }
        const FLUSHES: usize = 30;
        let each = all.len().div_ceil(FLUSHES);
        // Far from any copy: where the log's other ranges are.
        let far = 0x7300_0000_0000usize;
        let mut random = Random(0x0BAD_5EED_2026_1128);
        let mut frame = |n: usize| {
            for _ in 0..n {
                for _ in 0..1500 {
                    super::noted(far / PAGE + random.below(1 << 20) * 2);
                }
                for _ in 0..500 {
                    super::changed(far + (1 << 40) + random.below(1 << 20) * 2 * PAGE, PAGE);
                }
                for _ in 0..2 {
                    // SAFETY: the test's own memory.
                    unsafe { ((region + random.below(len)) as *mut u8).write_volatile(random.below(256) as u8) };
                }
                ask(&all);
                for chunk in all.chunks(each) {
                    flush(chunk);
                }
                crate::watch::ask_once_end();
            }
        };
        let _forced = Forced::new(Mode::On);
        frame(6);
        let which = [C::PlanNs, C::DrainNs, C::DecideNs, C::SettleNs, C::CountNs, C::FinishNs, C::CheckNs, C::Skipped, C::Ranges, C::Remaps, C::Ended, C::Flushes, C::Spans];
        for every in [0u64, 1, 64] {
            lean::POLLED_FORCED.store(every, Ordering::SeqCst);
            frame(2);
            const FRAMES: usize = 10;
            let before = counts(&which);
            let looked = lean::pc_get(lean::Pc::Looked);
            let began = std::time::Instant::now();
            frame(FRAMES);
            let wall = began.elapsed().as_secs_f64() * 1e3 / FRAMES as f64;
            let d: Vec<f64> = counts(&which).iter().zip(&before).map(|(a, b)| (a - b) as f64 / FRAMES as f64).collect();
            let ms = |i: usize| d[i] / 1e6;
            let parts = ms(1) + ms(2) + ms(3) + ms(4) + ms(5);
            println!(
                "POLLED_CHECK {}: per frame {:.0} flushes, {:.0} refreshes, {:.0} left out, {} live certificates; log {:.0} ranges ({:.0} remaps/views), {:.0} certificates ended",
                match every {
                    0 => "off".to_string(),
                    1 => "every skip".to_string(),
                    n => format!("one skip in {n}"),
                },
                d[11],
                d[12],
                d[7],
                state().certs.len(),
                d[8],
                d[9],
                d[10]
            );
            println!(
                "  planner {:.3} ms (log {:.3}, decisions {:.3}, settle {:.3}, counting {:.3}, end {:.3}: parts {:.3}, other {:.3}); polled check {:.3} ms on {:.0} skips; whole frame {:.2} ms",
                ms(0),
                ms(1),
                ms(2),
                ms(3),
                ms(4),
                ms(5),
                parts,
                ms(0) - parts,
                ms(6),
                (lean::pc_get(lean::Pc::Looked) - looked) as f64 / FRAMES as f64,
                wall
            );
        }
        lean::POLLED_FORCED.store(0, Ordering::SeqCst);
    }

    /// r34: what `VICTORY_CARD_PROTECT` costs a refresh, in the shape of run
    /// 20261128-203028 (per frame some 1,700 title pages of 4 KiB written over
    /// card-only ranges: three in four "as they were", the rest with a few
    /// dwords changed), in a mapped copy of write-combined memory, against
    /// the switch off (each page copied) and `check`. The planner is off.
    /// Run by hand: `cargo test -p victory-gpu --lib --release
    /// card_protect_cost -- --ignored --nocapture --test-threads=1`.
    #[test]
    #[ignore = "a measurement"]
    fn card_protect_cost() {
        use crate::unified::Protect;
        let _one = one_submission();
        let _forced = Forced::new(Mode::Off);
        const LEN: usize = 64 << 20;
        const K4: usize = 4096;
        const WRITTEN: usize = 1700;
        for protect in [Protect::Off, Protect::Check, Protect::On] {
            let _p = crate::unified::ForcedProtect::new(protect);
            let region = title(LEN, false);
            fill(region, LEN, 0);
            let data = write_combined(LEN);
            let copy = Shadow::unbacked_mapped(region as u64, data, LEN as u64);
            let all: Vec<Refresh> = vec![(copy.clone(), region, LEN)];
            for _ in 0..2 {
                submit(&all);
            }
            copy.left_on_card(region as u64, LEN as u64, true);
            // References of the pages, as clean refreshes make them.
            // SAFETY: the test's own memory.
            unsafe { (region as *mut u8).write_volatile(0) };
            submit(&all);
            let mut random = Random(0xCA2D_0000_2026_1128);
            let mut frame = || {
                for k in 0..WRITTEN {
                    let page = region + random.below(LEN / K4) * K4;
                    let value = if k % 4 == 3 { random.below(255) as u8 + 1 } else { 0 };
                    // SAFETY: the test's own memory.
                    unsafe { ((page + random.below(K4 / 4) * 4) as *mut u8).write_volatile(value) };
                }
                submit(&all);
            };
            // (Until every page has its reference: at most 4 MiB of them are
            // made a refresh. The game's run was there, "0 made".)
            for _ in 0..24 {
                frame();
            }
            const FRAMES: usize = 10;
            let began = std::time::Instant::now();
            for _ in 0..FRAMES {
                frame();
            }
            let ms = began.elapsed().as_secs_f64() * 1e3 / FRAMES as f64;
            println!(
                "VICTORY_CARD_PROTECT {protect:?}: {WRITTEN} pages of 4 KiB written a frame over card-only ranges: the submission {ms:.2} ms a frame ({:.2} us a page); references held {:.1} MB",
                ms * 1e3 / WRITTEN as f64,
                crate::unified::PROTECT_HELD.load(Ordering::Relaxed) as f64 / 1e6
            );
        }
    }

    // ------------------------------------------------------------------
    // r33, stage 5: card-only data kept (`VICTORY_CARD_PROTECT`).

    /// Title memory of zeros (as GPU-only memory is) and a mapped copy of it
    /// whose middle two pages shaders write and the card keeps; references
    /// made by a clean refresh.
    fn card_only(protect: crate::unified::Protect) -> (crate::unified::ForcedProtect, usize, *mut u8, Arc<Shadow>, Vec<Refresh>) {
        let forced = crate::unified::ForcedProtect::new(protect);
        const LEN: usize = 4 * PAGE;
        let region = title(LEN, false);
        fill(region, LEN, 0);
        let data = memory(LEN);
        let copy = Shadow::unbacked_mapped(region as u64, data, LEN as u64);
        let all: Vec<Refresh> = vec![(copy.clone(), region, LEN)];
        for _ in 0..2 {
            submit(&all);
        }
        copy.left_on_card((region + PAGE) as u64, (2 * PAGE) as u64, true);
        // A refresh finds the owned pages clean: their references.
        // SAFETY: the test's own memory (page 0, outside the owned range).
        unsafe { (region as *mut u8).write_volatile(1) };
        submit(&all);
        (forced, region, data, copy, all)
    }

    fn at(data: *mut u8, off: usize) -> u8 {
        // SAFETY: inside the test's copy.
        unsafe { data.add(off).read() }
    }

    /// What shaders wrote and the card keeps (the copy's bytes there) is not
    /// put over by a refresh of a page the title did not change: not by a
    /// write of the same bytes (as a phantom write is), and not around the
    /// dwords the title did change, which do go in. Outside the owned range
    /// the copy is title memory, as always.
    #[test]
    fn card_only_data_stays_and_the_titles_changes_go_in() {
        use crate::unified::Protect;
        let _one = one_submission();
        let (_p, region, data, _copy, all) = card_only(Protect::On);
        // The card's results.
        // SAFETY: inside the test's copy.
        unsafe { std::ptr::write_bytes(data.add(PAGE), 0xab, 2 * PAGE) };
        // (1) The same bytes again (zeros over zeros): the write watch says
        // written, nothing changed.
        // SAFETY: the test's own memory.
        unsafe { ((region + PAGE + 0x1000) as *mut u8).write_volatile(0) };
        submit(&all);
        assert_eq!(at(data, PAGE + 0x1000), 0xab, "a page as it was puts nothing over the card's");
        // (2) The title changes one dword of an owned page.
        // SAFETY: as above.
        unsafe { ((region + PAGE + 0x2010) as *mut u32).write_volatile(0x1122_3344) };
        submit(&all);
        // SAFETY: inside the test's copy.
        assert_eq!(unsafe { data.add(PAGE + 0x2010).cast::<u32>().read() }, 0x1122_3344, "the title's change is in");
        assert_eq!(at(data, PAGE + 0x2014), 0xab, "the card's dword beside it stays");
        assert_eq!(at(data, PAGE + 0x200c), 0xab, "and before it");
        // (3) The same dword changed again later (now against the page kept).
        // SAFETY: as above.
        unsafe { ((region + PAGE + 0x2010) as *mut u32).write_volatile(0x5566_7788) };
        submit(&all);
        // SAFETY: as above.
        assert_eq!(unsafe { data.add(PAGE + 0x2010).cast::<u32>().read() }, 0x5566_7788, "the second change is in");
        assert_eq!(at(data, PAGE + 0x2020), 0xab);
        // (4) Outside: title memory, as always.
        // SAFETY: as above.
        unsafe { ((region + 3 * PAGE + 8) as *mut u8).write_volatile(9) };
        submit(&all);
        assert_eq!(at(data, 3 * PAGE + 8), 9);
    }

    /// Title memory that is not all zero: its pages' references are
    /// fingerprints. A page written with the same bytes keeps the card's;
    /// a page the title changed goes in whole (its dwords are not known
    /// apart from a fingerprint), then dword by dword against the page kept.
    #[test]
    fn card_only_over_title_bytes_keeps_by_fingerprint_and_never_loses_a_change() {
        use crate::unified::Protect;
        let _one = one_submission();
        let _p = crate::unified::ForcedProtect::new(Protect::On);
        const LEN: usize = 2 * PAGE;
        let region = title(LEN, false);
        fill(region, LEN, 7);
        let data = memory(LEN);
        let copy = Shadow::unbacked_mapped(region as u64, data, LEN as u64);
        let all: Vec<Refresh> = vec![(copy.clone(), region, LEN)];
        submit(&all);
        submit(&all);
        copy.left_on_card(region as u64, LEN as u64, true);
        // SAFETY: the test's own memory (a page that is no part of the test).
        unsafe { ((region + PAGE + 0x8000) as *mut u8).write_volatile(8) };
        submit(&all);
        // SAFETY: inside the test's copy.
        unsafe { std::ptr::write_bytes(data, 0xab, 0x3000) };
        // The same bytes: kept.
        // SAFETY: the test's own memory.
        unsafe { ((region + 0x1000) as *mut u8).write_volatile(7) };
        submit(&all);
        assert_eq!(at(data, 0x1001), 0xab, "the same bytes again keep the card's");
        // A change: the page goes in whole, the change with it.
        // SAFETY: as above.
        unsafe { ((region + 0x2000) as *mut u8).write_volatile(9) };
        submit(&all);
        assert_eq!(at(data, 0x2000), 9, "the title's change is in");
        assert_eq!(at(data, 0x2001), 7, "with a fingerprint only, the page went in whole");
        // Now against the page kept: dword by dword.
        // SAFETY: inside the test's copy, then the test's own memory.
        unsafe { std::ptr::write_bytes(data.add(0x2100), 0xcd, 0x100) };
        unsafe { ((region + 0x2180) as *mut u8).write_volatile(10) };
        submit(&all);
        assert_eq!(at(data, 0x2180), 10, "the second change is in");
        assert_eq!(at(data, 0x2184), 0xcd, "the card's beside it stays");
        assert_eq!(at(data, 0x0001), 0xab, "a page not written stays");
    }

    /// Review of r33, finding 1: the title writes a card-only page after
    /// the submission's asking and before the refresh that makes the page's
    /// reference. The refresh does not take the write (the asking did not
    /// see it), so the reference must not hold it either: else the next
    /// refresh finds the page "as it was" and the write is never in the copy.
    #[test]
    fn card_only_a_write_after_the_asking_is_not_taken_into_the_reference() {
        use crate::unified::Protect;
        for print in [false, true] {
            let _one = one_submission();
            let _p = crate::unified::ForcedProtect::new(Protect::On);
            const LEN: usize = 4 * PAGE;
            let region = title(LEN, false);
            // (Zeros: an all-zero reference; sevens: a fingerprint.)
            fill(region, LEN, if print { 7 } else { 0 });
            let data = memory(LEN);
            let copy = Shadow::unbacked_mapped(region as u64, data, LEN as u64);
            let all: Vec<Refresh> = vec![(copy.clone(), region, LEN)];
            submit(&all);
            submit(&all);
            copy.left_on_card((region + PAGE) as u64, (2 * PAGE) as u64, true);
            // The card's results.
            // SAFETY: inside the test's copy.
            unsafe { std::ptr::write_bytes(data.add(PAGE), 0xab, 2 * PAGE) };
            // A page outside the owned range written: the next flush refreshes.
            // SAFETY: the test's own memory.
            unsafe { (region as *mut u8).write_volatile(1) };
            ask(&all);
            // After the asking, before the refresh: the title writes a dword
            // of an owned page.
            // SAFETY: as above.
            unsafe { ((region + PAGE + 0x2010) as *mut u32).write_volatile(0x1122_3344) };
            flush(&all);
            crate::watch::ask_once_end();
            // The next submission's asking finds the write.
            submit(&all);
            // SAFETY: inside the test's copy.
            assert_eq!(
                unsafe { data.add(PAGE + 0x2010).cast::<u32>().read() },
                0x1122_3344,
                "print {print}: the title's write after the asking is in the copy one submission later"
            );
        }
    }

    /// With `check` nothing changes: the refresh puts title memory over the
    /// card's bytes as before (and counts what `1` would have kept).
    #[test]
    fn card_only_check_changes_nothing() {
        use crate::unified::{P, Protect};
        let _one = one_submission();
        let (_p, region, data, _copy, all) = card_only(Protect::Check);
        // SAFETY: inside the test's copy.
        unsafe { std::ptr::write_bytes(data.add(PAGE), 0xab, 2 * PAGE) };
        let same = crate::unified::tests_count(P::Same);
        // SAFETY: the test's own memory.
        unsafe { ((region + PAGE + 0x1000) as *mut u8).write_volatile(0) };
        submit(&all);
        assert_eq!(at(data, PAGE + 0x1000), 0, "check: the refresh copies as without the switch");
        assert!(crate::unified::tests_count(P::Same) > same, "check: what =1 would keep is counted");
    }

    /// Without a reference (the page was written before one was made) a
    /// page goes in whole, as without the switch; and off, nothing is kept.
    #[test]
    fn card_only_with_no_reference_or_off_copies_as_before() {
        use crate::unified::Protect;
        let _one = one_submission();
        let _p = crate::unified::ForcedProtect::new(Protect::On);
        const LEN: usize = 2 * PAGE;
        let region = title(LEN, false);
        fill(region, LEN, 0);
        let data = memory(LEN);
        let copy = Shadow::unbacked_mapped(region as u64, data, LEN as u64);
        let all: Vec<Refresh> = vec![(copy.clone(), region, LEN)];
        submit(&all);
        copy.left_on_card(region as u64, LEN as u64, true);
        // Written before any refresh made references.
        // SAFETY: the test's copy, then the test's own memory.
        unsafe { std::ptr::write_bytes(data, 0xab, LEN) };
        unsafe { ((region + 0x3000) as *mut u8).write_volatile(0) };
        submit(&all);
        assert_eq!(at(data, 0x3001), 0, "no reference: the page went in whole");
        assert_eq!(at(data, 0x4001), 0xab, "a page not written stays");
        drop(_p);
        let _off = crate::unified::ForcedProtect::new(Protect::Off);
        // SAFETY: as above.
        unsafe { std::ptr::write_bytes(data, 0xcd, LEN) };
        unsafe { ((region + 0x5000) as *mut u8).write_volatile(0) };
        submit(&all);
        assert_eq!(at(data, 0x5001), 0, "off: the page goes in whole");
    }

    /// Whatever the title and the card write, in any order, over a copy
    /// with card-only ranges: after each refresh every byte is the title's
    /// where the title changed its dword since the copy took it (or outside
    /// the card-only range), else the card's. The title's changes are never
    /// lost; the card's bytes go only under the title's changes.
    #[test]
    fn card_only_random_never_loses_a_title_change() {
        use crate::unified::Protect;
        for two_sided in [false, true] {
            let _one = one_submission();
            let _p = crate::unified::ForcedProtect::new(Protect::On);
            const LEN: usize = 4 * PAGE;
            let region = title(LEN, false);
            fill(region, LEN, 0);
            let data = memory(LEN);
            let copy = if two_sided {
                Shadow::unbacked(region as u64, data, LEN as u64, true)
            } else {
                Shadow::unbacked_mapped(region as u64, data, LEN as u64)
            };
            let all: Vec<Refresh> = vec![(copy.clone(), region, LEN)];
            // What the card holds: the copy itself (mapped), or its card side,
            // which takes what goes up after each submission (two sides).
            let mut card = vec![0u8; LEN];
            let sync = |card: &mut Vec<u8>| {
                if two_sided {
                    for (a, b) in copy.take_dirty() {
                        // SAFETY: inside the test's copy.
                        card[a..b].copy_from_slice(unsafe { std::slice::from_raw_parts(data.add(a), b - a) });
                    }
                }
            };
            let card_at = |card: &Vec<u8>, i: usize| if two_sided { card[i] } else { at(data, i) };
            submit(&all);
            submit(&all);
            sync(&mut card);
            let (own_from, own_to) = (PAGE / 2, 3 * PAGE + 100);
            copy.left_on_card((region + own_from) as u64, (own_to - own_from) as u64, true);
            submit(&all);
            sync(&mut card);
            // The expected card bytes, and the title as last taken.
            let mut expect = vec![0u8; LEN];
            let mut taken = vec![0u8; LEN];
            let mut random = Random(0xC0DE_0005 ^ two_sided as u64);
            for step in 0..400 {
                match random.below(4) {
                    0 => {
                        // The card writes inside the owned range.
                        let a = own_from + random.below(own_to - own_from - 64);
                        let n = 1 + random.below(63);
                        let v = (step % 251) as u8 | 0x80;
                        for i in a..a + n {
                            if two_sided {
                                card[i] = v;
                            } else {
                                // SAFETY: inside the test's copy.
                                unsafe { data.add(i).write(v) };
                            }
                            expect[i] = v;
                        }
                    }
                    1 | 2 => {
                        // The title writes anywhere, sometimes the same bytes.
                        let a = random.below(LEN - 16);
                        let n = 1 + random.below(15);
                        let same = random.below(3) == 0;
                        for i in a..a + n {
                            // SAFETY: the test's own memory.
                            let old = unsafe { ((region + i) as *const u8).read() };
                            let v = if same { old } else { (step % 13) as u8 + 1 };
                            unsafe { ((region + i) as *mut u8).write_volatile(v) };
                        }
                    }
                    _ => {
                        submit(&all);
                        sync(&mut card);
                        // SAFETY: the test's own memory.
                        let title = unsafe { std::slice::from_raw_parts(region as *const u8, LEN) };
                        for d in (0..LEN).step_by(4) {
                            let changed = title[d..d + 4] != taken[d..d + 4];
                            for i in d..d + 4 {
                                let owned = (own_from..own_to).contains(&i);
                                if !owned || changed {
                                    expect[i] = title[i];
                                }
                            }
                            taken[d..d + 4].copy_from_slice(&title[d..d + 4]);
                        }
                        for i in 0..LEN {
                            assert_eq!(
                                card_at(&card, i),
                                expect[i],
                                "two sides {two_sided}, step {step}, byte {i:#x}: the card holds what the title and the card wrote, in order"
                            );
                        }
                    }
                }
            }
        }
    }
}
