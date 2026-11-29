//! r33, "unified memory" (`docs/findings-2026-11.md`): the stages that
//! bring the Xbox's one memory closer on a PC with two, each behind its own
//! switch (default off), and a master switch, `VICTORY_UNIFIED=1`, that turns
//! on those judged safe. A stage's own switch, when set, always wins over the
//! master's choice for it.
//!
//! 1. **"Written" as an epoch** (`VICTORY_WRITTEN_EPOCH=<frames>`): the
//!    dirty-range planner (`host/dirty.rs`) kept every copy shaders were ever
//!    declared to write out of its reach (`Shadow::written`, a latch). Most of
//!    those declarations were the card's own copies (`CopyBufferRegion`
//!    destinations, the title's uploads into its write-combined buffers), of
//!    bytes the CPU had. With the epoch only unordered-access declarations
//!    (and card copies whose source is itself GPU-written) keep a copy out,
//!    and only for `<frames>` frames after the last one. The latch itself is
//!    unchanged for everything else that reads it (DMA refresh, placed
//!    copies, the livery). Master: on, [`DEFAULT_EPOCH`] frames.
//! 2. **The dirty planner** (`VICTORY_REFRESH_DIRTY`, `host/dirty.rs`): with
//!    the epoch it reaches the bulk of the refreshes. Master: `1` (left out
//!    when proven clean); `compare` stays the verification run.
//! 3. **In place** (`VICTORY_UNIFIED_INPLACE=1`, route (a)): write-combined
//!    title buffers that shaders cannot write are read by the card from title
//!    memory itself (`crate::inplace`), with no copy and no refresh. Not in
//!    the master: on an RTX 3070 the card reads them across PCIe (a report on
//!    the same card, fx#1083: the card's lists went from 52-58 to 119-134 ms
//!    with constants in place), and this title is GPU-bound.
//! 4. **Redirect at allocation** (route (b)): what is learned here
//!    ([`title_memory_allocation`], [`learn`]) is the list of read-free
//!    allocations, kept under the cache folder; `VICTORY_UNIFIED_REDIRECT=meter`
//!    says at each allocation what would be redirected and what it would
//!    cost the card. The redirect itself is not built (see the notes).
//! 5. **Card-only data kept** (`VICTORY_CARD_PROTECT=check|1|2`): where a
//!    refresh would put title memory over bytes shaders wrote that stay on
//!    the card (`VICTORY_WC_NO_BACK`, `VICTORY_WC_BAR` mapped copies), only
//!    the title's changed dwords go in. Master: `check` (counted, nothing
//!    changed).

use std::sync::OnceLock;
#[cfg(test)]
use std::sync::atomic::AtomicU8;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Frames a shader write keeps its copy out of the planner, with the master
/// switch and no `VICTORY_WRITTEN_EPOCH`.
pub(crate) const DEFAULT_EPOCH: u64 = 8;

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

/// `VICTORY_UNIFIED=1`.
pub(crate) fn master() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    #[cfg(test)]
    if FORCED_MASTER.load(Relaxed) != 0 {
        return FORCED_MASTER.load(Relaxed) == 2;
    }
    *ON.get_or_init(|| {
        let on = env("VICTORY_UNIFIED").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                "VICTORY_UNIFIED=1: written as an epoch ({} frames unless VICTORY_WRITTEN_EPOCH), the dirty planner on \
                 (VICTORY_REFRESH_DIRTY=1 unless set), card-only data counted (VICTORY_CARD_PROTECT=check unless set); \
                 in place and the redirect stay off",
                DEFAULT_EPOCH
            );
        }
        on
    })
}

#[cfg(test)]
static FORCED_MASTER: AtomicU8 = AtomicU8::new(0);

// ---------------------------------------------------------------------------
// Stage 1: "written" as an epoch.

fn parse_epoch(value: Option<&str>, master: bool) -> Option<u64> {
    match value {
        None => master.then_some(DEFAULT_EPOCH),
        Some("0") | Some("off") | Some("no") => None,
        Some(v) => v.parse::<u64>().ok().map(|n| n.clamp(1, 1 << 20)),
    }
}

/// The epoch in frames, or `None`: the latch decides, as in r32.
pub(crate) fn epoch() -> Option<u64> {
    #[cfg(test)]
    match FORCED_EPOCH.load(Relaxed) {
        0 => {}
        1 => return None,
        n => return Some(n - 2),
    }
    static EPOCH: OnceLock<Option<u64>> = OnceLock::new();
    *EPOCH.get_or_init(|| {
        let epoch = parse_epoch(env("VICTORY_WRITTEN_EPOCH").as_deref(), master());
        if let Some(n) = epoch {
            tracing::info!(
                "VICTORY_WRITTEN_EPOCH: a copy is shader-written for the dirty planner for {n} frames after an unordered-access \
                 declaration (or a card copy of GPU-written bytes); the card's copies of CPU bytes do not count"
            );
        }
        epoch
    })
}

/// Tests: the epoch as given (`None` off; `Some(n)`, n frames, 0 allowed:
/// declarations never keep a copy out) until the guard goes.
#[cfg(test)]
static FORCED_EPOCH: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
pub(crate) struct ForcedEpoch;

#[cfg(test)]
impl ForcedEpoch {
    pub(crate) fn new(epoch: Option<u64>) -> ForcedEpoch {
        FORCED_EPOCH.store(epoch.map_or(1, |n| n + 2), Relaxed);
        ForcedEpoch
    }
}

#[cfg(test)]
impl Drop for ForcedEpoch {
    fn drop(&mut self) {
        FORCED_EPOCH.store(0, Relaxed);
    }
}

/// The stamp a shader write leaves (`Shadow::uav_frame`): the frame, plus one
/// so that 0 stays "never".
pub(crate) fn stamp_now() -> u64 {
    crate::frame::current() + 1
}

/// Whether a write stamped `stamp` still keeps its copy out.
pub(crate) fn recent(stamp: u64) -> bool {
    match epoch() {
        None => stamp != 0,
        Some(n) => stamp != 0 && stamp_now().saturating_sub(stamp) < n,
    }
}

/// Declarations since the last line: by unordered access, by the card's
/// copies of CPU bytes, by the card's copies of GPU-written bytes.
static DECLARED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// From `Shadow::gpu_writes_all`.
pub(crate) fn declared(uav: bool, gpu_source: bool) {
    let at = if uav {
        0
    } else if gpu_source {
        2
    } else {
        1
    };
    DECLARED[at].fetch_add(1, Relaxed);
}

// ---------------------------------------------------------------------------
// Stage 5: card-only data kept.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Protect {
    Off,
    /// Counted: what `1` would do, with the refresh as before.
    Check,
    /// Ranges unordered access leaves on the card.
    On,
    /// And the card's own copies' ranges.
    OnCopies,
}

fn parse_protect(value: Option<&str>, master: bool) -> Protect {
    match value {
        None => {
            if master {
                Protect::Check
            } else {
                Protect::Off
            }
        }
        Some("check") => Protect::Check,
        Some("1") | Some("on") => Protect::On,
        Some("2") => Protect::OnCopies,
        _ => Protect::Off,
    }
}

pub(crate) fn protect() -> Protect {
    #[cfg(test)]
    match FORCED_PROTECT.load(Relaxed) {
        0 => {}
        1 => return Protect::Off,
        2 => return Protect::Check,
        3 => return Protect::On,
        _ => return Protect::OnCopies,
    }
    static P: OnceLock<Protect> = OnceLock::new();
    *P.get_or_init(|| {
        let p = parse_protect(env("VICTORY_CARD_PROTECT").as_deref(), master());
        match p {
            Protect::Off => {}
            Protect::Check => tracing::info!(
                "VICTORY_CARD_PROTECT=check: refreshes over shader writes left on the card are counted (what =1 would keep); they copy as before"
            ),
            Protect::On | Protect::OnCopies => tracing::info!(
                "VICTORY_CARD_PROTECT={}: a refresh over shader writes left on the card puts in only the dwords the title changed",
                if p == Protect::On { "1" } else { "2" }
            ),
        }
        p
    })
}

#[cfg(test)]
static FORCED_PROTECT: AtomicU8 = AtomicU8::new(0);

#[cfg(test)]
pub(crate) struct ForcedProtect;

#[cfg(test)]
impl ForcedProtect {
    pub(crate) fn new(p: Protect) -> ForcedProtect {
        FORCED_PROTECT.store(
            match p {
                Protect::Off => 1,
                Protect::Check => 2,
                Protect::On => 3,
                Protect::OnCopies => 4,
            },
            Relaxed,
        );
        ForcedProtect
    }
}

#[cfg(test)]
impl Drop for ForcedProtect {
    fn drop(&mut self) {
        FORCED_PROTECT.store(0, Relaxed);
    }
}

/// Whether a declaration left on the card is protected: `uav`, or a card
/// copy with `2`.
pub(crate) fn protects(uav: bool) -> bool {
    match protect() {
        Protect::Off => false,
        Protect::Check | Protect::On => uav,
        Protect::OnCopies => true,
    }
}

/// The most bytes of title pages kept as references (`VICTORY_CARD_PROTECT_MB`,
/// 256): past it pages keep a 64-bit fingerprint only.
pub(crate) fn protect_most() -> u64 {
    static MOST: OnceLock<u64> = OnceLock::new();
    *MOST.get_or_init(|| env("VICTORY_CARD_PROTECT_MB").and_then(|v| v.parse::<u64>().ok()).unwrap_or(256) << 20)
}

/// Bytes kept as references now.
pub(crate) static PROTECT_HELD: AtomicU64 = AtomicU64::new(0);

/// Counters of stage 5 since the last line.
#[derive(Clone, Copy)]
pub(crate) enum P {
    /// Ranges made card-only, and their bytes.
    Owned,
    OwnedBytes,
    /// Title pages (4 KiB pieces) a refresh was to copy over card-only data.
    Pieces,
    PieceBytes,
    /// Of those: title bytes as they were (a phantom write, or the same bytes
    /// written again): refused (with `1`), or would be (with `check`).
    Same,
    SameBytes,
    /// Changed in part: the dwords that changed go in.
    Merged,
    /// Bytes put in, bytes of the card's kept beside them.
    MergedIn,
    MergedKept,
    /// No reference (the page was written before one was made): copied whole.
    Whole,
    WholeBytes,
    /// References made: fingerprints, all-zero pages, pages kept.
    Prints,
    Zeros,
    Kept,
    /// References past `VICTORY_CARD_PROTECT_MB` (a fingerprint only).
    Over,
    /// References dropped for a mapping change.
    Dropped,
    /// References not made: the page may have been written after the
    /// asking (review of r33, finding 1).
    Unquiet,
    /// Two-sided copies switched to "changed dwords only".
    Sided,
}

const PN: usize = P::Sided as usize + 1;
static PCOUNT: [AtomicU64; PN] = [const { AtomicU64::new(0) }; PN];

pub(crate) fn pcount(c: P, n: u64) {
    if n != 0 {
        PCOUNT[c as usize].fetch_add(n, Relaxed);
    }
}

/// Tests: a stage 5 counter, not taken.
#[cfg(test)]
pub(crate) fn tests_count(c: P) -> u64 {
    PCOUNT[c as usize].load(Relaxed)
}

/// A 64-bit fingerprint of bytes (change detection, not security).
pub(crate) fn fingerprint(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0x243f_6a88_85a3_08d3 ^ bytes.len() as u64;
    let mut words = bytes.chunks_exact(8);
    for w in &mut words {
        let v = u64::from_le_bytes(w.try_into().unwrap_or([0; 8]));
        h = (h ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(29);
    }
    for &b in words.remainder() {
        h = (h ^ u64::from(b)).wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(29);
    }
    h ^ h >> 31
}

/// Mapping changes over card-only ranges since the start: a reference made
/// before one is of other bytes (`Shadow`'s references keep the count they
/// were made at).
pub(crate) static PROTECT_REMAPS: AtomicU64 = AtomicU64::new(0);

/// Card-only ranges of protected copies, by title start: their ends (for the
/// mapping hooks to tell whether a change is over one).
static OWNED_SPANS: std::sync::Mutex<std::collections::BTreeMap<usize, usize>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

pub(crate) fn owned_span(from: usize, to: usize) {
    let mut spans = OWNED_SPANS.lock().unwrap_or_else(|e| e.into_inner());
    // Kept apart and in order: joined with every span it touches.
    let (mut from, mut to) = (from, to);
    let touching: Vec<(usize, usize)> = spans
        .range(..=to)
        .rev()
        .take_while(|&(_, &e)| e >= from)
        .map(|(&a, &e)| (a, e))
        .collect();
    for (a, e) in touching {
        spans.remove(&a);
        from = from.min(a);
        to = to.max(e);
    }
    spans.insert(from, to);
}

/// Title memory `[at, at + len)` shows other bytes now (remap, unmap,
/// free): references over it no longer hold.
pub(crate) fn mapping_changed(at: usize, len: usize) {
    if protect() == Protect::Off {
        return;
    }
    let end = at.saturating_add(len);
    let spans = OWNED_SPANS.lock().unwrap_or_else(|e| e.into_inner());
    // The spans are apart and in order: the last one that begins before
    // `end` overlaps if any does.
    if spans.range(..end).next_back().is_some_and(|(_, &e)| at < e) {
        PROTECT_REMAPS.fetch_add(1, Relaxed);
    }
}

// ---------------------------------------------------------------------------
// Stage 3: in place.

/// `VICTORY_UNIFIED_INPLACE=1`, and the sizes it takes
/// (`VICTORY_UNIFIED_INPLACE_MIN_KB`, 0; `_MAX_KB`, 1024).
pub(crate) fn inplace_wc() -> Option<(u64, u64)> {
    static ON: OnceLock<Option<(u64, u64)>> = OnceLock::new();
    *ON.get_or_init(|| {
        if !env("VICTORY_UNIFIED_INPLACE").is_some_and(|v| v == "1") {
            return None;
        }
        let kb = |name: &str, or: u64| env(name).and_then(|v| v.parse::<u64>().ok()).unwrap_or(or) << 10;
        let (min, max) = (kb("VICTORY_UNIFIED_INPLACE_MIN_KB", 0), kb("VICTORY_UNIFIED_INPLACE_MAX_KB", 1024));
        tracing::info!(
            min_kb = min >> 10,
            max_kb = max >> 10,
            "VICTORY_UNIFIED_INPLACE=1: write-combined title buffers shaders cannot write are read by the card in title memory \
             (no copy, no refresh); the card reads them across PCIe"
        );
        Some((min, max))
    })
}

/// In place since the start: buffers, bytes; asked and turned down.
pub(crate) static INPLACE: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

// ---------------------------------------------------------------------------
// Stage 4: what allocations are read-free, learned; the redirect, metered.

/// The cache folder's `unified` folder, from the runtime ([`use_dir`]).
static DIR: OnceLock<std::path::PathBuf> = OnceLock::new();

/// Where the learned list is kept (the cache folder, never the repository).
pub fn use_dir(dir: std::path::PathBuf) {
    let _ = DIR.set(dir);
}

fn learned_path() -> Option<std::path::PathBuf> {
    DIR.get().map(|d| d.join("allocations.txt"))
}

/// What the title asked for in an allocation: its size, kind, XMem flags,
/// console protection, and how many such allocations came before it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub(crate) struct Call {
    pub(crate) size: usize,
    pub(crate) kind: u32,
    pub(crate) flags: u64,
    pub(crate) protect: u32,
    pub(crate) nth: u32,
}

#[derive(Default)]
struct Allocations {
    /// By address: its end and its call.
    at: std::collections::BTreeMap<usize, (usize, Call)>,
    /// Calls seen, for `nth`.
    seen: std::collections::HashMap<(usize, u32, u64, u32), u32>,
    /// The learned list, loaded once (`None`: not yet).
    learned: Option<std::collections::HashSet<Call>>,
}

static ALLOCATIONS: std::sync::Mutex<Option<Allocations>> = std::sync::Mutex::new(None);

/// `VICTORY_UNIFIED_REDIRECT`: 0 off, 1 `meter`.
fn redirect() -> u8 {
    static R: OnceLock<u8> = OnceLock::new();
    *R.get_or_init(|| match env("VICTORY_UNIFIED_REDIRECT").as_deref() {
        Some("meter") => {
            tracing::info!(
                "VICTORY_UNIFIED_REDIRECT=meter: each title allocation on the learned read-free list is said (what a redirect \
                 into card memory the CPU maps would take); nothing is redirected"
            );
            1
        }
        Some(v) if v != "0" => {
            tracing::warn!(
                "VICTORY_UNIFIED_REDIRECT={v}: only 'meter' is built; the redirect into card memory is not (`docs/findings-2026-11.md`)"
            );
            1
        }
        _ => 0,
    })
}

/// Whether the read probe's findings are learned per allocation and kept
/// (`VICTORY_CPU_READ_PROBE` on, with `VICTORY_UNIFIED_LEARN=1`, the master
/// switch, or the redirect meter).
pub(crate) fn learning() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    crate::shadow::readprobe::on()
        && *ON.get_or_init(|| master() || redirect() != 0 || env("VICTORY_UNIFIED_LEARN").is_some_and(|v| v == "1"))
}

/// Whether allocations are noted: for the read probe's learning, or the meter.
pub(crate) fn noting() -> bool {
    redirect() != 0 || learning()
}

/// Would-be redirects since the start: allocations, bytes.
static WOULD: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// From the runtime's `XMemVirtualAlloc`: the title got `[at, at + size)` for
/// the call it made (constrained reservations, not placeholders).
pub fn title_memory_allocation(at: usize, size: usize, kind: u32, flags: u64, protect: u32) {
    if at == 0 || size == 0 || !noting() {
        return;
    }
    let mut a = ALLOCATIONS.lock().unwrap_or_else(|e| e.into_inner());
    let a = a.get_or_insert_with(Allocations::default);
    let nth = {
        let n = a.seen.entry((size, kind, flags, protect)).or_insert(0);
        *n += 1;
        *n - 1
    };
    let call = Call { size, kind, flags, protect, nth };
    // (One allocation at an address: a new one there replaces the old.)
    a.at.insert(at, (at + size, call));
    if redirect() == 0 {
        return;
    }
    let learned = a.learned.get_or_insert_with(load);
    if learned.contains(&call) {
        let n = WOULD[0].fetch_add(1, Relaxed) + 1;
        WOULD[1].fetch_add(size as u64, Relaxed);
        if n <= 32 || n.is_power_of_two() {
            tracing::info!(
                n,
                at = format_args!("{at:#x}"),
                size,
                kind = format_args!("{kind:#x}"),
                flags = format_args!("{flags:#x}"),
                protect = format_args!("{protect:#x}"),
                nth,
                in_range = (1usize << 32..1usize << 40).contains(&at),
                "VICTORY_UNIFIED_REDIRECT=meter: a read-free allocation on the learned list: it would go to card memory the CPU maps"
            );
        }
    }
}

/// The title let go of `[at, at + len)`: allocations inside are forgotten.
pub(crate) fn title_memory_released(at: usize, len: usize) {
    if !noting() {
        return;
    }
    let mut a = ALLOCATIONS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(a) = a.as_mut() {
        let gone: Vec<usize> = a.at.range(at..at.saturating_add(len.max(1))).map(|(&k, _)| k).collect();
        for k in gone {
            a.at.remove(&k);
        }
    }
}

/// The allocation `at` lies in: its start, end and call.
fn allocation_of(a: &Allocations, at: usize) -> Option<(usize, usize, Call)> {
    a.at.range(..=at).next_back().filter(|(_, (end, _))| at < *end).map(|(&s, &(e, c))| (s, e, c))
}

fn parse_line(line: &str) -> Option<Call> {
    let mut f = line.split_whitespace();
    let hex = |s: Option<&str>| s.and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok());
    if f.next()? != "read-free" {
        return None;
    }
    Some(Call {
        size: hex(f.next())? as usize,
        kind: hex(f.next())? as u32,
        flags: hex(f.next())?,
        protect: hex(f.next())? as u32,
        nth: f.next()?.parse().ok()?,
    })
}

fn load() -> std::collections::HashSet<Call> {
    let Some(path) = learned_path() else {
        return Default::default();
    };
    let set: std::collections::HashSet<Call> =
        std::fs::read_to_string(&path).map(|text| text.lines().filter_map(parse_line).collect()).unwrap_or_default();
    tracing::info!(path = %path.display(), allocations = set.len(), "the learned list of read-free allocations");
    set
}

/// A copy as the read probe knows it: title start and bytes, decided, CPU
/// reads seen, bytes refreshed since the start, and whether view memory.
pub(crate) struct Probed {
    pub(crate) start: usize,
    pub(crate) len: usize,
    pub(crate) decided: bool,
    pub(crate) reads: u32,
    pub(crate) refreshed: u64,
    pub(crate) view: bool,
}

/// Per allocation, what was learned of the copies inside it.
#[derive(Default, Clone, Copy)]
struct Verdict {
    copies: u32,
    bytes: u64,
    decided: u64,
    read: u64,
    refreshed: u64,
    view: bool,
}

/// From the read probe (every ranked list, and at the end): the copies it
/// knows, grouped by allocation; allocations whose copies were all looked at
/// enough and never read by the CPU, are written to the learned list (the
/// whole list again, each time). Returns the line said.
pub(crate) fn learn(copies: &[Probed], frames: f64) -> Option<String> {
    #[cfg(not(test))]
    if !learning() {
        return None;
    }
    let mut by: std::collections::BTreeMap<Call, Verdict> = std::collections::BTreeMap::new();
    let mut outside = 0u64;
    {
        let a = ALLOCATIONS.lock().unwrap_or_else(|e| e.into_inner());
        let a = a.as_ref()?;
        for c in copies {
            let Some((_, _, call)) = allocation_of(a, c.start) else {
                outside += c.len as u64;
                continue;
            };
            let v = by.entry(call).or_default();
            v.copies += 1;
            v.bytes += c.len as u64;
            if c.decided {
                v.decided += c.len as u64;
                if c.reads > 0 {
                    v.read += c.len as u64;
                }
            }
            v.refreshed += c.refreshed;
            v.view |= c.view;
        }
    }
    let mut text = String::from(
        "# victory r33: title allocations the CPU read probe found read-free (VICTORY_CPU_READ_PROBE), learned for \
         VICTORY_UNIFIED_REDIRECT.\n# verdict size kind flags protect nth | copies, MB of copies, % decided, MB refreshed a frame\n",
    );
    let (mut free, mut free_bytes, mut read) = (0u32, 0u64, 0u32);
    for (call, v) in &by {
        // Read-free: no copy read, at least half of the copies' bytes
        // decided, no view memory (physical pages cannot be card memory).
        let verdict = if v.read > 0 {
            read += 1;
            "read"
        } else if v.decided * 2 >= v.bytes && !v.view && v.decided > 0 {
            free += 1;
            free_bytes += call.size as u64;
            "read-free"
        } else {
            "undecided"
        };
        text.push_str(&format!(
            "{verdict} {:#x} {:#x} {:#x} {:#x} {} | {} {:.2} {:.0} {:.3}\n",
            call.size,
            call.kind,
            call.flags,
            call.protect,
            call.nth,
            v.copies,
            v.bytes as f64 / 1e6,
            if v.bytes > 0 { v.decided as f64 / v.bytes as f64 * 100.0 } else { 0.0 },
            v.refreshed as f64 / 1e6 / frames.max(1.0),
        ));
    }
    let wrote = learned_path().map(|path| {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        std::fs::write(&path, &text).is_ok()
    });
    Some(format!(
        "unified (stage 4): {} allocations with copies the probe knows: {free} read-free ({:.1} MB of allocations, the card \
         memory a redirect would take), {read} read, {} undecided; {:.1} MB of copies outside any allocation noted; learned list {}",
        by.len(),
        free_bytes as f64 / 1e6,
        by.len() as u32 - free - read,
        outside as f64 / 1e6,
        match wrote {
            Some(true) => "written",
            Some(false) => "NOT written (the cache folder refused)",
            None => "not written (no cache folder)",
        }
    ))
}

// ---------------------------------------------------------------------------
// The line.

/// Once a second with the frame meter's lines: what each stage did, per
/// frame. Nothing when every stage is off.
pub(crate) fn line(frames: f64) {
    let epoch = epoch();
    let protect = protect();
    let inplace = inplace_wc().is_some();
    let redirect = redirect();
    if epoch.is_none() && protect == Protect::Off && !inplace && redirect == 0 {
        return;
    }
    let f = frames.max(1.0);
    let d: [f64; 3] = std::array::from_fn(|i| DECLARED[i].swap(0, Relaxed) as f64 / f);
    let p: [f64; PN] = std::array::from_fn(|i| PCOUNT[i].swap(0, Relaxed) as f64 / f);
    let v = |c: P| p[c as usize];
    let mb = |c: P| p[c as usize] / 1e6;
    tracing::info!(
        "unified memory, per frame (VICTORY_UNIFIED={}): epoch {}: declarations {:.0} by unordered access, {:.0} by the card's copies \
         of CPU bytes (no latch for the planner), {:.1} card copies of GPU-written bytes; card-only data (VICTORY_CARD_PROTECT={}): \
         {:.1} ranges made card-only ({:.2} MB), {:.1} title pages to go over them ({:.2} MB): {:.1} as they were ({:.2} MB, {}), \
         {:.1} merged ({:.3} MB put in, {:.3} MB of the card's kept), {:.1} copied whole with no reference ({:.2} MB); references \
         made {:.1} prints, {:.1} all-zero, {:.1} kept, {:.1} over the cap, {:.1} dropped for a mapping change, {:.1} not made (written after the asking), {:.2} two-sided copies \
         set to changed dwords; {:.1} MB held; in place (VICTORY_UNIFIED_INPLACE): {} buffers {:.1} MB, {} turned down; redirect \
         meter: {} allocations {:.1} MB would go to card memory",
        if master() { "1" } else { "unset" },
        match epoch {
            Some(n) => format!("{n} frames"),
            None => "off".into(),
        },
        d[0],
        d[1],
        d[2],
        match protect {
            Protect::Off => "off",
            Protect::Check => "check",
            Protect::On => "1",
            Protect::OnCopies => "2",
        },
        v(P::Owned),
        mb(P::OwnedBytes),
        v(P::Pieces),
        mb(P::PieceBytes),
        v(P::Same),
        mb(P::SameBytes),
        if matches!(protect, Protect::Check) { "would be refused" } else { "refused" },
        v(P::Merged),
        mb(P::MergedIn),
        mb(P::MergedKept),
        v(P::Whole),
        mb(P::WholeBytes),
        v(P::Prints),
        v(P::Zeros),
        v(P::Kept),
        v(P::Over),
        v(P::Dropped),
        v(P::Unquiet),
        v(P::Sided),
        PROTECT_HELD.load(Relaxed) as f64 / 1e6,
        INPLACE[0].load(Relaxed),
        INPLACE[1].load(Relaxed) as f64 / 1e6,
        INPLACE[2].load(Relaxed),
        WOULD[0].load(Relaxed),
        WOULD[1].load(Relaxed) as f64 / 1e6,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switches_read_their_values() {
        assert_eq!(parse_epoch(None, false), None);
        assert_eq!(parse_epoch(None, true), Some(DEFAULT_EPOCH));
        assert_eq!(parse_epoch(Some("0"), true), None, "its own switch wins over the master");
        assert_eq!(parse_epoch(Some("3"), false), Some(3));
        assert_eq!(parse_epoch(Some("x"), true), None);
        assert_eq!(parse_protect(None, false), Protect::Off);
        assert_eq!(parse_protect(None, true), Protect::Check);
        assert_eq!(parse_protect(Some("0"), true), Protect::Off);
        assert_eq!(parse_protect(Some("1"), false), Protect::On);
        assert_eq!(parse_protect(Some("2"), false), Protect::OnCopies);
    }

    #[test]
    fn the_epoch_expires_after_its_frames() {
        let _e = ForcedEpoch::new(Some(4));
        assert!(!recent(0), "never written");
        let s = stamp_now();
        assert!(recent(s));
        for _ in 0..3 {
            crate::frame::test_advance();
        }
        assert!(recent(s), "3 frames on: still written");
        crate::frame::test_advance();
        assert!(!recent(s), "4 frames on: expired");
        drop(_e);
        let _latch = ForcedEpoch::new(None);
        assert!(recent(s), "without the epoch the latch holds forever");
    }

    #[test]
    fn fingerprints_tell_bytes_apart() {
        let a = vec![0u8; 4096];
        let mut b = a.clone();
        assert_eq!(fingerprint(&a), fingerprint(&b));
        b[4095] = 1;
        assert_ne!(fingerprint(&a), fingerprint(&b));
        b[4095] = 0;
        b[0] = 1;
        assert_ne!(fingerprint(&a), fingerprint(&b));
        assert_ne!(fingerprint(&a[..4000]), fingerprint(&a));
    }

    #[test]
    fn owned_spans_join_and_a_change_over_any_is_seen() {
        let base = 0x7b00_0000_0000usize;
        owned_span(base + 100, base + 200);
        owned_span(base + 300, base + 400);
        owned_span(base + 150, base + 320);
        owned_span(base + 1000, base + 1100);
        let before = PROTECT_REMAPS.load(Relaxed);
        let _p = ForcedProtect::new(Protect::Check);
        mapping_changed(base + 390, 5);
        assert_eq!(PROTECT_REMAPS.load(Relaxed), before + 1, "inside the joined span");
        mapping_changed(base + 400, 600);
        assert_eq!(PROTECT_REMAPS.load(Relaxed), before + 1, "between spans: nothing");
        mapping_changed(base, 101);
        assert_eq!(PROTECT_REMAPS.load(Relaxed), before + 2, "over the first byte");
        mapping_changed(base + 900, 1000);
        assert_eq!(PROTECT_REMAPS.load(Relaxed), before + 3, "over a later span from before it");
        let spans = OWNED_SPANS.lock().unwrap();
        assert_eq!(spans.range(base..base + 2000).map(|(&a, &e)| (a - base, e - base)).collect::<Vec<_>>(), [(100, 400), (1000, 1100)]);
    }

    #[test]
    fn learned_lines_read_back() {
        let call = parse_line("read-free 0x100000 0x3000 0x3 0x404 2 | 5 1.00 100 0.100").unwrap();
        assert_eq!(call, Call { size: 0x100000, kind: 0x3000, flags: 3, protect: 0x404, nth: 2 });
        assert!(parse_line("read 0x100000 0x3000 0x3 0x404 2 | 5 1.00 100 0.100").is_none());
        assert!(parse_line("# comment").is_none());
    }

    #[test]
    fn copies_are_grouped_by_allocation_and_judged() {
        {
            let mut a = ALLOCATIONS.lock().unwrap();
            let a = a.get_or_insert_with(Allocations::default);
            a.at.insert(0x7a00_0000_0000, (0x7a00_0010_0000, Call { size: 0x10_0000, kind: 1, flags: 0, protect: 0x404, nth: 0 }));
            a.at.insert(0x7a00_0100_0000, (0x7a00_0110_0000, Call { size: 0x10_0000, kind: 1, flags: 0, protect: 0x404, nth: 1 }));
        }
        let p = |start: usize, decided: bool, reads: u32| Probed { start, len: 0x1000, decided, reads, refreshed: 0, view: false };
        let copies = [p(0x7a00_0000_1000, true, 0), p(0x7a00_0000_8000, true, 0), p(0x7a00_0100_1000, true, 3), p(0x10, true, 0)];
        let said = learn(&copies, 1.0).unwrap();
        assert!(said.contains("1 read-free"), "{said}");
        assert!(said.contains("1 read,"), "{said}");
        let mut a = ALLOCATIONS.lock().unwrap();
        a.as_mut().unwrap().at.retain(|&k, _| k < 0x7a00_0000_0000);
    }
}
