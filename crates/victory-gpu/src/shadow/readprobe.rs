//! `VICTORY_CPU_READ_PROBE=1` (or a number of pages): which host copies'
//! title memory the CPU reads, measured by sampling (memory plan, the
//! "one shared backing" question). Off by default; off, every hook is one
//! relaxed load, and the fault handler's one look is behind the exception
//! code.
//!
//! A copy's title memory could take one backing that the CPU writes and the
//! card reads (card memory the CPU maps) only if the CPU does not read it:
//! the CPU reads card memory at 10-32 MB/s (`docs/findings-2026-11.md`).
//! So for the copies refreshes copy bytes into, this finds out, per class
//! ([`super::classmeter`]'s) and per copy:
//! 1. whether the CPU reads their pages, and how often, apart from writes;
//! 2. who writes them: the CPU (the title, the runtime), the card (shaders
//!    declared to write it, copy-back, our writes of what shaders wrote);
//! 3. how: bytes refreshed per frame against the copy's size, and how many
//!    refreshes took (nearly) the whole copy;
//! 4. size, alignment, other views of the same pages
//!    (`crate::inplace::shown_elsewhere`), remaps over it, copies made anew
//!    at the same address.
//!
//! How (the probe thread, every [`TICK`]):
//! - Every [`ROUND`], a sample of 4 KiB pages ([`budget`], 128 by default)
//!   of the copies refreshes copied bytes into since the last round: the
//!   top copies by bytes two pages each, the rest picked with their bytes as
//!   weight, at least a few in every class; in a copy, half the time from a
//!   range lately refreshed, else anywhere in it. Never the first page of a
//!   64 KiB block, whose protection the guards read back as the block's.
//! - Each page is made a guard page (`PAGE_GUARD` on the protection it has),
//!   with the guards' lock held alone ([`crate::watch::probe_arm`]), so no
//!   guard changes it meanwhile; the protection must be what the guards keep
//!   there (read-write, or read-only while guarded).
//! - The first access to it faults once: Windows takes the guard off itself
//!   and the access is made again as it would have been. The handler
//!   ([`fired`]) notes the access's kind (read, write, execute) from the
//!   exception record, and for a write whether the instruction reads too
//!   (`crate::titlewrite::store_reads`: arithmetic, exchanges), whose code
//!   did it (ours copying a refresh, ours copying otherwise, the runtime's
//!   own code, the title's or the system's), and whether the address is in
//!   the copy or beside it on the page. A write goes on to what tracks it
//!   (the kernel's write watch, or the guards' fault), untouched by this.
//!   A write to a read-only guard page (a guarded block) is an access
//!   violation ahead of the guard (Windows checks the protection first):
//!   noted from that path ([`wrote_read_only`]), and the guards' opening of
//!   the block takes the guard bit off with the rest.
//! - A page that faulted is made a guard page again at the next tick, up
//!   to [`SHOTS`] times a round: a read soon after a write is seen too.
//! - At the round's end the pages that did not fault are let go by reading
//!   a byte of each ourselves (the fault takes the guard off: no protection
//!   is set by us, so none can be set over a guard's).
//!
//! A page all of whose bytes are zero is never made a guard page
//! ([`zero_page`]): Windows reports such a page of write-watched memory as
//! written after a guard fault on it, though nothing wrote it, and the
//! refresh then takes the title's zeros over what the card wrote in copies
//! whose shader writes stay on the card (run 20261128-170300: no vehicle
//! lights). Left-out pages are counted, and every page let go with nothing
//! written is checked against the write watch ([`let_go`]): a write the
//! watch reports that was not made is counted, and its copy is probed no
//! more.
//!
//! Everything that would make a guard page fail without a fault is taken
//! care of first: a kernel write into title memory the runtime announces
//! (`crate::watch::kernel_writing`: file reads, DirectStorage) lets go of
//! the pages in it, and the guards keep none there until it ends; a heap
//! opened on title memory (`crate::inplace::open`) lets go of those in it;
//! a mapping change or a free forgets those in it (the protection went with
//! the mapping). A guard page that faults with nothing noted of it, in a
//! block ever probed, is taken as ours. Needs the copies of `safecopy` (on
//! by default): copies through the kernel would fail at a guard page.
//!
//! Output: about every [`LINE`] a log line per class; every [`RANK`] and at
//! the end the [`TOP`] copies by bytes refreshed, one line each; columns in
//! `VICTORY_STATS` ([`columns`], [`fields`]).

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use super::Shadow;
use super::classmeter::{BUFFERS, NAMES};

/// The kernel's page, what a guard covers.
const K4: usize = 4096;
/// The guards' block.
const BLOCK: usize = crate::watch::PAGE;
/// How often the probe thread looks at what faulted.
const TICK: Duration = Duration::from_millis(5);
/// A sample's life: picked, probed, let go.
const ROUND: Duration = Duration::from_secs(1);
/// How often the class line is logged.
const LINE: Duration = Duration::from_secs(5);
/// How often the ranked list is logged.
const RANK: Duration = Duration::from_secs(60);
/// The copies the ranked list names.
const TOP: usize = 30;
/// Faults a page may have in one round (it is made a guard page again after
/// each but the last).
const SHOTS: u8 = 6;
/// Pages taken of a copy and not let go or faulted that a copy may have
/// noted before it counts as decided ([`Seen::decided`]).
const DECIDED: u32 = 4;
/// Events kept between two ticks; more are dropped (counted).
const EVENTS: usize = 1 << 14;

/// Who made an access, by its code's address.
const TITLE: usize = 0;
/// The runtime's own code (ours, not a copy): also the title's imports we
/// implement.
const RUNTIME: usize = 1;
/// One of our fault-tolerant copies (`crate::safecopy`), not a refresh's:
/// what shaders wrote put back, texture refreshes, reads of title tables.
const COPY: usize = 2;
/// A refresh's copy of the copy itself ([`refreshing`]): none with one
/// shared backing.
const REFRESH: usize = 3;
const NW: usize = 4;
const WHO: [&str; NW] = ["title", "runtime", "copy", "refresh"];

/// What an access did.
const READ: usize = 0;
/// A plain store.
const STORE: usize = 1;
/// A store that reads first (arithmetic with memory, exchanges).
const RMW: usize = 2;
/// A store not understood (vector, string): no read known.
const WRITE: usize = 3;
const EXEC: usize = 4;
const NK: usize = 5;

/// 0: not read yet, 1: off, 2: on.
static STATE: AtomicU8 = AtomicU8::new(0);
/// Pages a round, with the switch's value.
static BUDGET: AtomicU64 = AtomicU64::new(128);

/// Whether `VICTORY_CPU_READ_PROBE` is set (`1`, or a number of pages a
/// round from 2 up). Off without `crate::safecopy`.
#[inline]
pub(crate) fn on() -> bool {
    match STATE.load(Relaxed) {
        2 => true,
        1 => false,
        _ => read_switch(),
    }
}

#[cold]
fn read_switch() -> bool {
    let value = std::env::var("VICTORY_CPU_READ_PROBE").unwrap_or_default();
    let pages = match value.trim() {
        "" | "0" => 0,
        "1" => 128,
        n => n.parse::<u64>().unwrap_or(0).clamp(0, 4096),
    };
    let on = pages > 0 && crate::safecopy::on();
    if pages > 0 && !on {
        tracing::warn!("VICTORY_CPU_READ_PROBE: off, it needs the runtime's own copies (VICTORY_SAFE_COPY=0 is set)");
    }
    if on {
        BUDGET.store(pages, Relaxed);
        image();
        crate::watch::install();
    }
    // (Who stores 2 first starts the thread: once.)
    if STATE.compare_exchange(0, if on { 2 } else { 1 }, Relaxed, Relaxed).is_ok() && on {
        let spawned = std::thread::Builder::new().name("victory read probe".into()).spawn(run);
        if let Err(e) = spawned {
            tracing::warn!("VICTORY_CPU_READ_PROBE: no thread ({e}): nothing is probed");
        } else {
            tracing::info!(
                pages,
                "VICTORY_CPU_READ_PROBE: probing which title memory of host copies the CPU reads ({pages} pages a second)"
            );
        }
    }
    STATE.load(Relaxed) == 2
}

/// Pages a round.
fn budget() -> usize {
    BUDGET.load(Relaxed) as usize
}

/// Our image (the runtime's code, and the title's imports we implement):
/// first byte and past the last.
static IMAGE: std::sync::OnceLock<(usize, usize)> = std::sync::OnceLock::new();

fn image() -> (usize, usize) {
    *IMAGE.get_or_init(|| {
        unsafe extern "C" {
            /// The linker's symbol at our image's first byte.
            safe static __ImageBase: u8;
        }
        let base = &raw const __ImageBase as usize;
        // SAFETY: our own mapped image: its headers are there (the DOS
        // header's offset of the PE header, and that header's size of the
        // image).
        let size = unsafe {
            let pe = base + ((base + 0x3c) as *const u32).read_unaligned() as usize;
            ((pe + 0x50) as *const u32).read_unaligned() as usize
        };
        (base, base + size)
    })
}

thread_local! {
    /// In a refresh of a copy on this thread ([`refreshing`]).
    static REFRESHING: Cell<u32> = const { Cell::new(0) };
    /// This thread is letting go of probed pages by reading them.
    static TOUCHING: Cell<bool> = const { Cell::new(false) };
    /// Shader writes declared on this thread now are unordered access's
    /// ([`uav`]), not the card's own copies'.
    static UAV: Cell<bool> = const { Cell::new(false) };
}

// ---------------------------------------------------------------- the copies

/// What is known of a copy (by its number, [`Shadow::id`]).
#[derive(Clone, Copy, Default)]
struct Buf {
    start: usize,
    len: usize,
    class: u8,
    /// Shaders were declared to write it, made with unordered access.
    declared: bool,
    unordered: bool,
    /// Bytes refreshed since the probe thread last picked pages.
    bytes_round: u64,
    /// Since the last ranked list: bytes, refreshes, refreshes of 90% of the
    /// copy or more.
    win: [u64; 3],
    /// Since the start, the same.
    all: [u64; 3],
    /// The most one refresh copied.
    most: u64,
    /// Bytes of shader writes put back into its title memory.
    back: u64,
    /// Its shader write declarations ([`super::classmeter::Slot`]'s).
    decl: [u64; 6],
    /// The last ranges refreshes copied bytes from (title addresses).
    ranges: [(usize, usize); 4],
    next_range: u8,
    /// Seconds into the probe: first and last refresh.
    first: u32,
    last: u32,
    seen: Seen,
}

/// What the probe saw of a copy's pages.
#[derive(Clone, Copy, Default)]
struct Seen {
    /// Pages made guard pages.
    shots: u32,
    /// Let go at the round's end with no fault.
    untouched: u32,
    /// Found with no guard (a guard of ours or a mapping took it), forgotten
    /// for a mapping change, or let go for a kernel write.
    lost: u32,
    kernel: u32,
    /// Faults at an address of the page outside the copy.
    beside: u32,
    /// Faults in the copy, by who and what.
    by: [[u32; NK]; NW],
    /// Its pages were seen in a view of a section, in private memory.
    view: bool,
    private: bool,
    /// Mapping changes over it.
    remaps: u32,
    /// Pages left out as all zero ([`zero_page`]); writes the watch
    /// reported that were not made ([`G_PHANTOM`]).
    zero: u32,
    phantom: u32,
}

impl Seen {
    /// CPU reads that a shared backing would make reads of card memory: the
    /// title's and the runtime's reads and reading stores, and our copies'
    /// reads that are not a refresh's.
    fn reads(&self) -> u32 {
        let [t, r, c, _] = self.by;
        t[READ] + t[RMW] + r[READ] + r[RMW] + c[READ]
    }

    /// Writes of the title's and the runtime's.
    fn writes(&self) -> u32 {
        let [t, r, ..] = self.by;
        t[STORE] + t[RMW] + t[WRITE] + r[STORE] + r[RMW] + r[WRITE]
    }

    /// Faults of every kind.
    fn faults(&self) -> u32 {
        self.by.iter().flatten().sum::<u32>() + self.beside
    }

    /// Enough of its pages were looked at to say whether it is read.
    fn decided(&self) -> bool {
        self.untouched + self.faults() >= DECIDED
    }
}

const SHARDS: usize = 16;
static BOOK: [Mutex<Option<HashMap<u64, Buf>>>; SHARDS] = [const { Mutex::new(None) }; SHARDS];

fn shard(id: u64) -> std::sync::MutexGuard<'static, Option<HashMap<u64, Buf>>> {
    BOOK[(id as usize).wrapping_mul(0x9e37_79b9) >> 8 & (SHARDS - 1)].lock().unwrap_or_else(|e| e.into_inner())
}

/// Seconds since the probe began.
fn seconds() -> u32 {
    static BEGAN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    BEGAN.get_or_init(Instant::now).elapsed().as_secs() as u32
}

fn declared_of(s: &Shadow) -> [u64; 6] {
    std::array::from_fn(|i| s.meter.declared[i].load(Relaxed))
}

fn buf_of(s: &Shadow) -> Buf {
    Buf {
        start: s.start as usize,
        len: s.len as usize,
        class: super::classmeter::class_of(s) as u8,
        declared: s.written.load(Relaxed),
        unordered: s.meter.unordered(),
        first: seconds(),
        ..Buf::default()
    }
}

/// A refresh of a copy is under way on this thread until this is dropped
/// ([`refreshing`]).
pub(crate) struct Refreshing(());

impl Drop for Refreshing {
    fn drop(&mut self) {
        REFRESHING.with(|r| r.set(r.get().saturating_sub(1)));
    }
}

/// From `Shadow::update`: a refresh begins (its reads of title memory are a
/// refresh's). `None` with the probe off.
#[inline]
pub(crate) fn refreshing() -> Option<Refreshing> {
    if !on() {
        return None;
    }
    REFRESHING.with(|r| r.set(r.get() + 1));
    Some(Refreshing(()))
}

/// The refresh of `[at, at + len)` of `s` ([`refreshing`]) copied `bytes`.
pub(crate) fn refreshed(s: &Shadow, at: usize, len: usize, bytes: usize, refresh: Refreshing) {
    drop(refresh);
    let class = super::classmeter::class_of(s).min(BUFFERS - 1);
    if s.written.load(Relaxed) {
        // A refresh of a copy declared written (what `VICTORY_REFRESH_DIRTY`
        // leaves out as "shader-written"), by what is known of its writes.
        let [n, _, whole, to_end, left, copies] = declared_of(s);
        let c = &CLASS[class];
        c[C_DREF].fetch_add(1, Relaxed);
        if s.meter.back.load(Relaxed) > 0 {
            c[C_DREF_ACTUAL].fetch_add(1, Relaxed);
        } else if left > 0 {
            c[C_DREF_LEFT].fetch_add(1, Relaxed);
        }
        // Declared only by unordered access that names the whole copy or runs
        // to its end, or only by the card's own copies.
        if n > copies && whole + to_end >= n - copies {
            c[C_DREF_WIDE].fetch_add(1, Relaxed);
        }
        if n > 0 && copies == n {
            c[C_DREF_COPIES].fetch_add(1, Relaxed);
        }
    }
    if bytes == 0 {
        return;
    }
    let (start, end) = (s.start as usize, (s.start + s.len) as usize);
    let (from, to) = (at.max(start), at.saturating_add(len).min(end));
    CLASS[class.min(BUFFERS - 1)][C_BYTES].fetch_add(bytes as u64, Relaxed);
    let mut book = shard(s.id);
    let buf = book.get_or_insert_with(HashMap::new).entry(s.id).or_insert_with(|| buf_of(s));
    buf.class = class as u8;
    buf.declared |= s.written.load(Relaxed);
    buf.decl = declared_of(s);
    let bytes = bytes as u64;
    let whole = u64::from(bytes.saturating_mul(10) >= s.len.saturating_mul(9));
    buf.bytes_round += bytes;
    for (i, n) in [bytes, 1, whole].into_iter().enumerate() {
        buf.win[i] += n;
        buf.all[i] += n;
    }
    buf.most = buf.most.max(bytes);
    if from < to {
        buf.ranges[usize::from(buf.next_range) % 4] = (from, to);
        buf.next_range = buf.next_range.wrapping_add(1);
    }
    buf.last = seconds();
}

/// `bytes` of shader writes in `s` went back into title memory.
#[inline]
pub(crate) fn back(s: &Shadow, bytes: u64) {
    if !on() || bytes == 0 {
        return;
    }
    s.meter.back.fetch_add(bytes, Relaxed);
    CLASS[super::classmeter::class_of(s).min(BUFFERS - 1)][C_BACK].fetch_add(bytes, Relaxed);
    let mut book = shard(s.id);
    let buf = book.get_or_insert_with(HashMap::new).entry(s.id).or_insert_with(|| buf_of(s));
    buf.back += bytes;
    buf.decl = declared_of(s);
}

/// Declared by unordered access until this is dropped ([`uav`]).
pub(crate) struct Uav(bool);

impl Drop for Uav {
    fn drop(&mut self) {
        UAV.with(|u| u.set(self.0));
    }
}

/// From `Shadow::shader_writes`: what it declares is unordered access's.
/// `None` with the probe off.
#[inline]
pub(crate) fn uav() -> Option<Uav> {
    on().then(|| Uav(UAV.with(|u| u.replace(true))))
}

/// From `Shadow::gpu_writes_all`: shaders of a list may write `len` bytes at
/// `address` of `s` (cut to the copy); `left`: what they write stays on the
/// card, never compared or put back (so never known to be written).
#[inline]
pub(crate) fn declared(s: &Shadow, address: u64, len: u64, left: bool) {
    if !on() {
        return;
    }
    let d = &s.meter.declared;
    let uav = UAV.with(Cell::get);
    let whole = uav && s.len >= 1 << 20 && len.saturating_mul(10) >= s.len.saturating_mul(9);
    let to_end = uav && !whole && address.saturating_add(len) >= s.start + s.len;
    d[0].fetch_add(1, Relaxed);
    d[1].fetch_add(len, Relaxed);
    d[2].fetch_add(u64::from(whole), Relaxed);
    d[3].fetch_add(u64::from(to_end), Relaxed);
    if left {
        d[4].fetch_add(len, Relaxed);
    }
    d[5].fetch_add(u64::from(!uav), Relaxed);
    let c = &CLASS[super::classmeter::class_of(s).min(BUFFERS - 1)];
    c[C_DECLS].fetch_add(1, Relaxed);
    c[C_DECL_BYTES].fetch_add(len, Relaxed);
    c[C_DECL_WHOLE].fetch_add(u64::from(whole), Relaxed);
    c[C_DECL_TO_END].fetch_add(u64::from(to_end), Relaxed);
    c[C_DECL_LEFT].fetch_add(if left { len } else { 0 }, Relaxed);
    c[C_DECL_COPIES].fetch_add(u64::from(!uav), Relaxed);
}

/// From `Shadow::shader_writes` (`VICTORY_GPU_RO_SKIP=1`): `bytes` of a
/// declaration of `s` were left out as GPU-read-only.
#[inline]
pub(crate) fn clipped(s: &Shadow, bytes: u64) {
    if on() {
        CLASS[super::classmeter::class_of(s).min(BUFFERS - 1)][C_CLIPPED].fetch_add(bytes, Relaxed);
    }
}

// ------------------------------------------------------------- the guard pages

/// A page made a guard page.
#[derive(Clone, Copy)]
struct Armed {
    buf: u64,
    class: u8,
    start: usize,
    end: usize,
    /// Write-watched memory the watch reported clean when it was made a
    /// guard page ([`arm_chunk`]): let go with nothing written, it must be
    /// clean still ([`let_go`]).
    clean: bool,
}

/// A fault the handler took.
#[derive(Clone, Copy)]
struct Event {
    page: usize,
    armed: Armed,
    who: u8,
    kind: u8,
    inside: bool,
}

struct Arms {
    pages: BTreeMap<usize, Armed>,
    /// Blocks a page of which was ever made a guard page: a guard fault there
    /// with nothing noted is ours (forgotten for a mapping change, or let go
    /// as it faulted).
    ever: HashSet<usize>,
    /// For the probe thread; room made once (none made in the handler).
    events: Vec<Event>,
    /// Copies a page of which the write watch reported written after we
    /// let it go with nothing written ([`G_PHANTOM`]): probed no more.
    phantom: HashSet<u64>,
}

static ARMED: Mutex<Option<Arms>> = Mutex::new(None);

fn arms() -> std::sync::MutexGuard<'static, Option<Arms>> {
    ARMED.lock().unwrap_or_else(|e| e.into_inner())
}

fn with_arms<R>(f: impl FnOnce(&mut Arms) -> R) -> R {
    let mut a = arms();
    let a = a.get_or_insert_with(|| Arms {
        pages: BTreeMap::new(),
        ever: HashSet::new(),
        events: Vec::with_capacity(EVENTS),
        phantom: HashSet::new(),
    });
    f(a)
}

/// Global counters since the start.
const G_PROTECTS: usize = 0;
const G_PROTECT_NS: usize = 1;
const G_FAULTS: usize = 2;
const G_HANDLER_NS: usize = 3;
const G_TOUCHES: usize = 4;
const G_STRAY: usize = 5;
const G_DROPPED: usize = 6;
/// Left out: blocks the guards were changing, protection not as the
/// guards keep it (or not committed: views in the books alone), already a
/// guard page, refused by Windows.
const G_LEFT_GUARDS: usize = 7;
const G_LEFT_PROTECTION: usize = 8;
const G_LEFT_REFUSED: usize = 9;
const G_KERNEL: usize = 10;
const G_FORGOTTEN: usize = 11;
/// Left out: pages all of whose bytes were zero ([`zero_page`]: a guard
/// fault there makes the write watch report the page written).
const G_LEFT_ZERO: usize = 12;
/// Pages of write-watched memory, clean when made guard pages, that the
/// write watch reported written after we let them go with nothing written
/// ([`let_go`]): the probe told the watch of a write that was not made.
/// Should stay 0; a copy that had one is probed no more.
const G_PHANTOM: usize = 13;
/// Pages left out because their copy had such a write ([`G_PHANTOM`]).
const G_LEFT_PHANTOM: usize = 14;
const NG: usize = 15;
static G: [AtomicU64; NG] = [const { AtomicU64::new(0) }; NG];

/// Per class, since the start.
const C_SHOTS: usize = 0;
const C_READS: usize = 1;
const C_WRITES: usize = 2;
const C_REFRESH_READS: usize = 3;
const C_BESIDE: usize = 4;
const C_UNTOUCHED: usize = 5;
const C_BYTES: usize = 6;
/// Shader write declarations ([`declared`]): how many, bytes, of (nearly) the
/// whole copy, to the copy's end, bytes left on the card; bytes clipped as
/// GPU-read-only ([`clipped`]); bytes found written and put back ([`back`]).
const C_DECLS: usize = 7;
const C_DECL_BYTES: usize = 8;
const C_DECL_WHOLE: usize = 9;
const C_DECL_TO_END: usize = 10;
const C_DECL_LEFT: usize = 11;
const C_CLIPPED: usize = 12;
const C_BACK: usize = 13;
/// Refreshes of copies declared written; of those, copies with shader writes
/// found and put back; with none found and writes left on the card (not
/// known); copies all of whose declarations were of the whole copy or to its
/// end.
const C_DREF: usize = 14;
const C_DREF_ACTUAL: usize = 15;
const C_DREF_LEFT: usize = 16;
const C_DREF_WIDE: usize = 17;
/// Declarations by the card's own copies; refreshes of copies declared only
/// by those.
const C_DECL_COPIES: usize = 18;
const C_DREF_COPIES: usize = 19;
const NC: usize = 20;
static CLASS: [[AtomicU64; NC]; BUFFERS] = [const { [const { AtomicU64::new(0) }; NC] }; BUFFERS];
/// Per class, from the last line: per mille of the decided copies' bytes
/// that no CPU read was seen in, and of the class's bytes decided.
static FREE: [[AtomicU64; 2]; BUFFERS] = [const { [const { AtomicU64::new(0) }; 2] }; BUFFERS];

/// From the fault handler (`crate::watch`), first, for a guard page's fault:
/// whether it is ours (then the access is made again: Windows took the
/// guard off). `kind`: the exception record's (0 read, 1 write, 8
/// execute); `at`: the address; `ours`: the code is one of our
/// fault-tolerant copies.
pub(crate) fn fired(
    kind: usize,
    at: usize,
    context: &windows_sys::Win32::System::Diagnostics::Debug::CONTEXT,
    ours: bool,
) -> bool {
    if STATE.load(Relaxed) != 2 {
        return false;
    }
    let began = Instant::now();
    let page = at & !(K4 - 1);
    // (Nothing made here: no book yet, no guard page of ours.)
    let (armed, mine) = match arms().as_mut() {
        Some(a) => match a.pages.remove(&page) {
            Some(armed) => (Some(armed), true),
            None => (None, a.ever.contains(&(at / BLOCK))),
        },
        None => (None, false),
    };
    let touching = TOUCHING.with(Cell::get);
    let Some(armed) = armed.filter(|_| !touching) else {
        if mine {
            G[if touching { G_TOUCHES } else { G_STRAY }].fetch_add(1, Relaxed);
        }
        return mine;
    };
    record(armed, page, kind, at, context, ours);
    G[G_HANDLER_NS].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
    true
}

/// From the fault handler, for a write that faulted as an access violation:
/// a write to a read-only guard page of ours does so ahead of the guard
/// (Windows checks the protection first). Noted if the page is ours; the
/// fault goes on to the guards, whose opening of the block takes the guard
/// bit off with the rest.
pub(crate) fn wrote_read_only(
    at: usize,
    context: &windows_sys::Win32::System::Diagnostics::Debug::CONTEXT,
    ours: bool,
) {
    if STATE.load(Relaxed) != 2 || TOUCHING.with(Cell::get) {
        return;
    }
    let began = Instant::now();
    let page = at & !(K4 - 1);
    let Some(armed) = arms().as_mut().and_then(|a| a.pages.remove(&page)) else {
        return;
    };
    record(armed, page, 1, at, context, ours);
    G[G_HANDLER_NS].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
}

/// A fault of `kind` at `at` of a page of ours, classified and queued.
fn record(
    armed: Armed,
    page: usize,
    kind: usize,
    at: usize,
    context: &windows_sys::Win32::System::Diagnostics::Debug::CONTEXT,
    ours: bool,
) {
    let rip = context.Rip as usize;
    let who = if ours {
        if REFRESHING.with(Cell::get) > 0 { REFRESH } else { COPY }
    } else {
        let (from, to) = IMAGE.get().copied().unwrap_or_default();
        if (from..to).contains(&rip) { RUNTIME } else { TITLE }
    };
    let kind = match kind {
        0 => READ,
        8 => EXEC,
        _ if ours => WRITE,
        _ => match crate::titlewrite::store_reads(context, at) {
            Some(true) => RMW,
            Some(false) => STORE,
            None => WRITE,
        },
    };
    let event = Event { page, armed, who: who as u8, kind: kind as u8, inside: (armed.start..armed.end).contains(&at) };
    if let Some(a) = arms().as_mut()
        && a.events.len() < a.events.capacity()
    {
        a.events.push(event);
    } else {
        G[G_DROPPED].fetch_add(1, Relaxed);
    }
    G[G_FAULTS].fetch_add(1, Relaxed);
}

/// What VirtualQuery says of a page: committed, its protection, a view.
fn query(page: usize) -> Option<(u32, bool)> {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_MAPPED, MEMORY_BASIC_INFORMATION, VirtualQuery};
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let n = unsafe { VirtualQuery(page as *const _, &mut info, size_of_val(&info)) };
    (n != 0 && info.State == MEM_COMMIT).then_some((info.Protect, info.Type == MEM_MAPPED))
}

/// Pages made guard pages under one holding of the guards' lock (some 5 to
/// 15 us each).
const UNDER_LOCK: usize = 8;

/// Makes `pages` guard pages, each for its copy, under the guards' lock
/// ([`crate::watch::probe_arm`], [`UNDER_LOCK`] at a time): those made, and
/// whether each is a view's page (else private memory).
fn arm(pages: &[(usize, Armed)]) -> Vec<(usize, bool)> {
    let mut made = Vec::new();
    for chunk in pages.chunks(UNDER_LOCK) {
        arm_chunk(chunk, &mut made);
    }
    made
}

/// Whether all 4 KiB of `page` are zero (`None`: it could not be read).
///
/// Such a page is never made a guard page. Windows reports a page of
/// write-watched memory as written when a guard fault is taken on it while
/// every byte of it is zero, though nothing wrote it (a read, the title's or
/// our letting go of it; measured, and the test
/// `a_zero_page_read_through_a_guard_is_no_write`). The refresh then takes
/// the title's bytes over the copy's: where shaders' writes stay on the
/// card and title memory keeps zeros (`VICTORY_WC_NO_BACK`, `VICTORY_WC_BAR`
/// shader-writable copies), what the card wrote is lost, and reads that
/// would wait for shader writes take the title's bytes (`VICTORY_FILL_TITLE`,
/// "the title wrote them since"). Run 20261128-170300: no vehicle lights at
/// night. A page with one byte not zero, a page made read-only and a guard
/// (a guarded view's), and a write all leave the watch as they should.
/// The read is a plain read of committed memory: it changes no protection
/// and tells the watch nothing.
fn zero_page(page: usize) -> Option<bool> {
    let mut words = [0u64; K4 / 8];
    // SAFETY: a buffer of ours of 4 KiB; a page that is not there fails
    // the copy.
    let read = unsafe { crate::safecopy::copy(words.as_mut_ptr().cast(), page as *const u8, K4) };
    read.then(|| words.iter().all(|&w| w == 0))
}

/// What the write watch says of `page` now, without resetting it: `None`
/// if it is not write-watched memory.
fn watch_says_written(page: usize) -> Option<bool> {
    use windows_sys::Win32::System::Memory::GetWriteWatch;
    let mut found = [0usize; 1];
    let (mut count, mut granularity) = (1usize, 0u32);
    // SAFETY: room for one entry; flags 0 leave the watch as it is.
    let failed = unsafe { GetWriteWatch(0, page as *const _, K4, found.as_mut_ptr().cast(), &mut count, &mut granularity) };
    (failed == 0).then_some(count > 0)
}

fn arm_chunk(pages: &[(usize, Armed)], made: &mut Vec<(usize, bool)>) {
    use windows_sys::Win32::System::Memory::{PAGE_GUARD, VirtualProtect};
    let of: HashMap<usize, Armed> = pages.iter().copied().collect();
    let list: Vec<usize> = pages.iter().map(|p| p.0).collect();
    // Copies with pages left out as all zero, noted after the guards' lock.
    let mut zeros: Vec<u64> = Vec::new();
    let left = crate::watch::probe_arm(&list, |page, protection| {
        let armed = of[&page];
        let Some((now, view)) = query(page).filter(|q| q.0 == protection) else {
            G[G_LEFT_PROTECTION].fetch_add(1, Relaxed);
            return;
        };
        if with_arms(|a| a.phantom.contains(&armed.buf)) {
            G[G_LEFT_PHANTOM].fetch_add(1, Relaxed);
            return;
        }
        // (No title write is missed between this look and the guard: one
        // that comes is a write, which the watch notes in any case.)
        match zero_page(page) {
            Some(false) => {}
            Some(true) => {
                G[G_LEFT_ZERO].fetch_add(1, Relaxed);
                zeros.push(armed.buf);
                return;
            }
            None => {
                G[G_LEFT_PROTECTION].fetch_add(1, Relaxed);
                return;
            }
        }
        let armed = Armed { clean: watch_says_written(page) == Some(false), ..armed };
        let fresh = with_arms(|a| {
            if a.pages.contains_key(&page) {
                return false;
            }
            a.pages.insert(page, armed);
            a.ever.insert(page / BLOCK);
            true
        });
        if !fresh {
            return;
        }
        let began = Instant::now();
        let mut old = 0;
        // SAFETY: title memory of `protection` now, which no guard changes
        // while their lock is held; only the guard bit is added.
        let done = unsafe { VirtualProtect(page as *const _, K4, now | PAGE_GUARD, &mut old) } != 0;
        let undone = done && old != now;
        if undone {
            // Not what was asked about: as it was. (Under the lock no guard
            // changed it; another caller did.)
            // SAFETY: as above.
            unsafe { VirtualProtect(page as *const _, K4, old, &mut old) };
        }
        G[G_PROTECTS].fetch_add(1 + u64::from(undone), Relaxed);
        G[G_PROTECT_NS].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
        if !done || undone {
            with_arms(|a| a.pages.remove(&page));
            G[G_LEFT_REFUSED].fetch_add(1, Relaxed);
            return;
        }
        made.push((page, view));
    });
    G[G_LEFT_GUARDS].fetch_add(left as u64, Relaxed);
    for id in zeros {
        let mut book = shard(id);
        if let Some(buf) = book.as_mut().and_then(|b| b.get_mut(&id)) {
            buf.seen.zero += 1;
        }
    }
}

/// Lets go of the round's guard pages ([`touch`]) and checks the write
/// watch of those that were clean when made guard pages and are let go
/// with nothing having faulted on them: nothing wrote them, so the watch
/// must say clean still. One it reports written is a write the probe told
/// of ([`G_PHANTOM`], said the first times): its copy is probed no more.
/// (A title write in the microseconds between the letting go and the look
/// counts too: then a copy is left out for nothing, which is safe.)
fn let_go(pages: &[(usize, Armed)]) -> Vec<bool> {
    let there = touch(&pages.iter().map(|p| p.0).collect::<Vec<_>>());
    for (&(page, armed), &there) in pages.iter().zip(&there) {
        if !there || !armed.clean || watch_says_written(page) != Some(true) {
            continue;
        }
        let n = G[G_PHANTOM].fetch_add(1, Relaxed) + 1;
        with_arms(|a| a.phantom.insert(armed.buf));
        let mut book = shard(armed.buf);
        if let Some(buf) = book.as_mut().and_then(|b| b.get_mut(&armed.buf)) {
            buf.seen.phantom += 1;
        }
        if n <= 16 {
            tracing::warn!(
                page = format_args!("{page:#x}"),
                copy = armed.buf,
                class = NAMES[usize::from(armed.class).min(BUFFERS - 1)],
                "VICTORY_CPU_READ_PROBE: the write watch reports a page written that nothing wrote, after the probe let it go; \
                 its copy is probed no more"
            );
        }
    }
    there
}

/// Lets go of guard pages by reading a byte of each on this thread (the
/// fault takes the guard off, [`TOUCHING`]); those found with no guard are
/// `false`.
fn touch(pages: &[usize]) -> Vec<bool> {
    use windows_sys::Win32::System::Memory::PAGE_GUARD;
    TOUCHING.with(|t| t.set(true));
    let out = pages
        .iter()
        .map(|&page| {
            let guarded = query(page).is_some_and(|q| q.0 & PAGE_GUARD != 0);
            if guarded {
                let mut byte = 0u8;
                // SAFETY: a byte of ours; a page that is not there fails the
                // copy.
                unsafe { crate::safecopy::copy(&mut byte, page as *const u8, 1) };
            }
            guarded
        })
        .collect();
    TOUCHING.with(|t| t.set(false));
    out
}

/// The guard pages in `[from, to)`, taken out of the book.
fn take_range(from: usize, to: usize) -> Vec<(usize, Armed)> {
    if from >= to {
        return Vec::new();
    }
    with_arms(|a| {
        let pages: Vec<(usize, Armed)> = a.pages.range(from & !(K4 - 1)..to).map(|(&p, &v)| (p, v)).collect();
        for (page, _) in &pages {
            a.pages.remove(page);
        }
        pages
    })
}

/// Lost pages, noted in their copies.
fn note_lost(pages: &[(usize, Armed)], kernel: bool) {
    for (_, armed) in pages {
        let mut book = shard(armed.buf);
        if let Some(buf) = book.as_mut().and_then(|b| b.get_mut(&armed.buf)) {
            buf.seen.lost += 1;
            buf.seen.kernel += u32::from(kernel);
        }
    }
}

/// From `crate::watch::kernel_writing`, with the guards' lock held: the
/// kernel is about to write `[at, at + len)` and must find no guard page
/// there (it would fail, not fault). The guards keep none there until the
/// write ends (their `kernel` ranges, which [`crate::watch::probe_arm`]
/// leaves out).
pub(crate) fn kernel_writing(at: usize, len: usize) {
    if !on() || len == 0 {
        return;
    }
    let pages = take_range(at, at.saturating_add(len));
    if pages.is_empty() {
        return;
    }
    G[G_KERNEL].fetch_add(pages.len() as u64, Relaxed);
    touch(&pages.iter().map(|p| p.0).collect::<Vec<_>>());
    note_lost(&pages, true);
}

/// From `crate::inplace::open`: a heap is to be opened on `[at, at + len)`
/// (`None`: anywhere, a whole allocation or a section), whose pages must have
/// one protection.
pub(crate) fn opening_heap(range: Option<(usize, usize)>) {
    if !on() {
        return;
    }
    let (from, to) = range.map_or((0, usize::MAX), |(at, len)| (at, at.saturating_add(len)));
    let pages = take_range(from, to);
    if !pages.is_empty() {
        touch(&pages.iter().map(|p| p.0).collect::<Vec<_>>());
        note_lost(&pages, true);
    }
}

/// Mapping changes over title memory not yet matched with the copies.
static REMAPS: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

/// From `crate::watch`: the mapping of `[at, at + len)` changed (`remap`),
/// or the memory is to be freed: what was a guard page there is forgotten
/// (its protection went with the mapping; one that stays faults as ours).
pub(crate) fn forget(at: usize, len: usize, remap: bool) {
    if !on() || len == 0 {
        return;
    }
    let pages = take_range(at, at.saturating_add(len));
    if !pages.is_empty() {
        G[G_FORGOTTEN].fetch_add(pages.len() as u64, Relaxed);
        note_lost(&pages, false);
    }
    if remap {
        let mut remaps = REMAPS.lock().unwrap_or_else(|e| e.into_inner());
        if remaps.len() < 1 << 16 {
            remaps.push((at, len));
        }
    }
}

// ------------------------------------------------------------- the probe thread

/// A page of the round.
struct Probe {
    page: usize,
    armed: Armed,
    shots: u8,
    /// A guard page now (as the probe thread knows).
    live: bool,
}

struct Run {
    round: Vec<Probe>,
    by_page: HashMap<usize, usize>,
    rng: u64,
    /// The class counters at the last line, and when.
    line_from: [[u64; NC]; BUFFERS],
    line_g: [u64; NG],
    line_at: Instant,
    line_frames: u64,
    /// Copies probed since the last line, by class.
    probed: [HashSet<u64>; BUFFERS],
    rank_at: Instant,
    round_at: Instant,
}

/// Frames counted (thousandths), from the frame meter ([`take`]).
static FRAMES: AtomicU64 = AtomicU64::new(0);

fn run() {
    let now = Instant::now();
    let mut run = Run {
        round: Vec::new(),
        by_page: HashMap::new(),
        rng: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64 | 1)
            ^ 0x9e37_79b9_7f4a_7c15,
        line_from: [[0; NC]; BUFFERS],
        line_g: [0; NG],
        line_at: now,
        line_frames: 0,
        probed: std::array::from_fn(|_| HashSet::new()),
        rank_at: now,
        round_at: now,
    };
    let mut rank_frames = 0u64;
    loop {
        std::thread::sleep(TICK);
        drain(&mut run);
        rearm(&mut run);
        if run.round_at.elapsed() >= ROUND {
            end_round(&mut run);
            remaps();
            pick(&mut run);
            run.round_at = Instant::now();
        }
        if run.line_at.elapsed() >= LINE {
            line(&mut run);
        }
        if run.rank_at.elapsed() >= RANK {
            let frames = FRAMES.load(Relaxed);
            ranked("last 60 s", (frames - rank_frames) as f64 / 1e3, true);
            rank_frames = frames;
            run.rank_at = Instant::now();
        }
    }
}

/// The handler's events into the copies and the classes.
fn drain(run: &mut Run) {
    let events = with_arms(|a| {
        let mut taken = Vec::with_capacity(EVENTS);
        std::mem::swap(&mut taken, &mut a.events);
        taken
    });
    for e in events {
        if let Some(&i) = run.by_page.get(&e.page) {
            run.round[i].live = false;
        }
        apply(&e);
    }
}

/// An event noted in its copy and class.
fn apply(e: &Event) {
    let (class, who, kind) = (usize::from(e.armed.class), usize::from(e.who), usize::from(e.kind));
    if e.inside {
        let cpu_read = matches!((who, kind), (TITLE | RUNTIME, READ | RMW) | (COPY, READ));
        let cpu_write = matches!((who, kind), (TITLE | RUNTIME, STORE | RMW | WRITE));
        CLASS[class][C_READS].fetch_add(u64::from(cpu_read), Relaxed);
        CLASS[class][C_WRITES].fetch_add(u64::from(cpu_write), Relaxed);
        CLASS[class][C_REFRESH_READS].fetch_add(u64::from(who == REFRESH && kind == READ), Relaxed);
    } else {
        CLASS[class][C_BESIDE].fetch_add(1, Relaxed);
    }
    let mut book = shard(e.armed.buf);
    if let Some(buf) = book.as_mut().and_then(|b| b.get_mut(&e.armed.buf)) {
        if e.inside {
            buf.seen.by[who][kind] += 1;
        } else {
            buf.seen.beside += 1;
        }
    }
}

/// The round's pages that faulted made guard pages again (to [`SHOTS`]).
fn rearm(run: &mut Run) {
    let due: Vec<(usize, Armed)> =
        run.round.iter().filter(|p| !p.live && p.shots < SHOTS).map(|p| (p.page, p.armed)).collect();
    if due.is_empty() {
        return;
    }
    // (Even those not made again use a shot: a page that cannot be made one
    // is not asked about at every tick.)
    for p in run.round.iter_mut().filter(|p| !p.live && p.shots < SHOTS) {
        p.shots += 1;
    }
    let mut made: HashSet<usize> = HashSet::new();
    arm_noting(&due, &mut made);
    for p in run.round.iter_mut() {
        if made.contains(&p.page) {
            p.live = true;
        }
    }
}

/// [`arm`], noting the shots in the copies and classes; the pages made.
fn arm_noting(pages: &[(usize, Armed)], made: &mut HashSet<usize>) {
    let of: HashMap<usize, Armed> = pages.iter().copied().collect();
    for (page, view) in arm(pages) {
        let armed = of[&page];
        CLASS[usize::from(armed.class)][C_SHOTS].fetch_add(1, Relaxed);
        let mut book = shard(armed.buf);
        if let Some(buf) = book.as_mut().and_then(|b| b.get_mut(&armed.buf)) {
            buf.seen.shots += 1;
            if view {
                buf.seen.view = true;
            } else {
                buf.seen.private = true;
            }
        }
        made.insert(page);
    }
}

/// The round's guard pages that did not fault are let go.
fn end_round(run: &mut Run) {
    drain(run);
    let pages: Vec<(usize, Armed)> = with_arms(|a| {
        run.round.iter().filter_map(|p| a.pages.remove(&p.page).map(|armed| (p.page, armed))).collect()
    });
    let there = let_go(&pages);
    // (Faults of the last moment are in the next drain; their pages were
    // not taken above.)
    drain(run);
    for (&(_, armed), &there) in pages.iter().zip(&there) {
        if there {
            CLASS[usize::from(armed.class)][C_UNTOUCHED].fetch_add(1, Relaxed);
        }
        let mut book = shard(armed.buf);
        if let Some(buf) = book.as_mut().and_then(|b| b.get_mut(&armed.buf)) {
            if there {
                buf.seen.untouched += 1;
            } else {
                buf.seen.lost += 1;
            }
        }
    }
    run.round.clear();
    run.by_page.clear();
}

/// The mapping changes since the last round, counted at the copies they
/// were over.
fn remaps() {
    let remaps = std::mem::take(&mut *REMAPS.lock().unwrap_or_else(|e| e.into_inner()));
    if remaps.is_empty() {
        return;
    }
    let mut spans: Vec<(usize, usize, u64)> = Vec::new();
    for s in &BOOK {
        let book = s.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(book) = book.as_ref() {
            spans.extend(book.iter().map(|(&id, b)| (b.start, b.start + b.len, id)));
        }
    }
    spans.sort_unstable();
    let longest = spans.iter().map(|s| s.1 - s.0).max().unwrap_or(0);
    let mut hits: HashMap<u64, u32> = HashMap::new();
    for (at, len) in remaps {
        let end = at.saturating_add(len);
        // Spans starting before `end` and no further back than the longest.
        let lo = spans.partition_point(|s| s.0 < at.saturating_sub(longest));
        let hi = spans.partition_point(|s| s.0 < end);
        for s in &spans[lo..hi] {
            if s.1 > at {
                *hits.entry(s.2).or_default() += 1;
            }
        }
    }
    for (id, n) in hits {
        let mut book = shard(id);
        if let Some(buf) = book.as_mut().and_then(|b| b.get_mut(&id)) {
            buf.seen.remaps += n;
        }
    }
}

fn next(rng: &mut u64) -> u64 {
    *rng ^= *rng << 13;
    *rng ^= *rng >> 7;
    *rng ^= *rng << 17;
    *rng
}

/// A copy that refreshes copied bytes into since the last round.
#[derive(Clone, Copy)]
struct Candidate {
    id: u64,
    start: usize,
    len: usize,
    class: u8,
    bytes: u64,
    ranges: [(usize, usize); 4],
}

/// A page of `c` to probe: in a range lately refreshed half the time, else
/// anywhere in it; never a block's first page. `None` if it has none.
pub(crate) fn page_of(start: usize, len: usize, ranges: &[(usize, usize)], r: u64) -> Option<usize> {
    let end = start + len;
    let ranges: Vec<&(usize, usize)> = ranges.iter().filter(|r| r.0 < r.1).collect();
    let (from, to) = if r & 1 == 0 && !ranges.is_empty() {
        *ranges[(r >> 1) as usize % ranges.len()]
    } else {
        (start, end)
    };
    // Pages wholly in the range, or the one it begins in.
    let (lo, hi) = (from.div_ceil(K4) * K4, to / K4 * K4);
    let pages = if hi > lo { (hi - lo) / K4 } else { 0 };
    let mut page = if pages > 0 { lo + (r >> 8) as usize % pages * K4 } else { from / K4 * K4 };
    if page % BLOCK == 0 {
        // The next page, if the copy is there; else the one before, if it is.
        if page + K4 < end {
            page += K4;
        } else if page > start {
            page -= K4;
        } else {
            return None;
        }
    }
    Some(page)
}

/// The round's sample: picked and made guard pages.
fn pick(run: &mut Run) {
    let mut all: Vec<Candidate> = Vec::new();
    for s in &BOOK {
        let mut book = s.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(book) = book.as_mut() {
            for (&id, b) in book.iter_mut() {
                if b.bytes_round > 0 && usize::from(b.class) != super::classmeter::PLACED {
                    all.push(Candidate {
                        id,
                        start: b.start,
                        len: b.len,
                        class: b.class,
                        bytes: b.bytes_round,
                        ranges: b.ranges,
                    });
                }
                b.bytes_round = 0;
            }
        }
    }
    if all.is_empty() {
        return;
    }
    all.sort_unstable_by_key(|c| std::cmp::Reverse(c.bytes));
    let budget = budget();
    let mut chosen: Vec<(usize, Candidate)> = Vec::new();
    let take = |c: &Candidate, rng: &mut u64, chosen: &mut Vec<(usize, Candidate)>| {
        if let Some(page) = page_of(c.start, c.len, &c.ranges, next(rng)) {
            chosen.push((page, *c));
        }
    };
    // The top copies, two pages each.
    let top = (budget / 8).min(all.len());
    for c in &all[..top] {
        take(c, &mut run.rng, &mut chosen);
        take(c, &mut run.rng, &mut chosen);
    }
    // A few in every class, by bytes.
    for class in 0..BUFFERS {
        let of: Vec<&Candidate> = all.iter().filter(|c| usize::from(c.class) == class).collect();
        let sum: u64 = of.iter().map(|c| c.bytes).sum();
        for _ in 0..of.len().min(4) {
            if let Some(c) = weighted(&of, sum, next(&mut run.rng)) {
                take(c, &mut run.rng, &mut chosen);
            }
        }
    }
    // The rest by bytes.
    let refs: Vec<&Candidate> = all.iter().collect();
    let sum: u64 = all.iter().map(|c| c.bytes).sum();
    let mut tries = 0;
    while chosen.len() < budget && tries < 4 * budget {
        tries += 1;
        if let Some(c) = weighted(&refs, sum, next(&mut run.rng)) {
            take(c, &mut run.rng, &mut chosen);
        }
    }
    chosen.sort_unstable_by_key(|c| c.0);
    chosen.dedup_by_key(|c| c.0);
    chosen.truncate(budget.max(1) * 2);
    let pages: Vec<(usize, Armed)> = chosen
        .iter()
        .map(|&(page, c)| (page, Armed { buf: c.id, class: c.class, start: c.start, end: c.start + c.len, clean: false }))
        .collect();
    let mut made = HashSet::new();
    arm_noting(&pages, &mut made);
    for &(page, armed) in &pages {
        if !made.contains(&page) {
            continue;
        }
        run.probed[usize::from(armed.class)].insert(armed.buf);
        run.by_page.insert(page, run.round.len());
        run.round.push(Probe { page, armed, shots: 1, live: true });
    }
}

/// A candidate picked with bytes as weight.
fn weighted<'a>(of: &[&'a Candidate], sum: u64, r: u64) -> Option<&'a Candidate> {
    if sum == 0 {
        return None;
    }
    let mut at = r % sum;
    for c in of {
        if at < c.bytes {
            return Some(c);
        }
        at -= c.bytes;
    }
    None
}

/// Per class: copies, their bytes, of those decided, and of those read-free
/// (since the start).
fn shares() -> [[u64; 4]; BUFFERS] {
    let mut out = [[0u64; 4]; BUFFERS];
    for s in &BOOK {
        let book = s.lock().unwrap_or_else(|e| e.into_inner());
        for b in book.iter().flat_map(|b| b.values()) {
            let c = &mut out[usize::from(b.class).min(BUFFERS - 1)];
            c[0] += 1;
            c[1] += b.all[0];
            if b.seen.decided() {
                c[2] += b.all[0];
                if b.seen.reads() == 0 {
                    c[3] += b.all[0];
                }
            }
        }
    }
    out
}

/// The class line.
fn line(run: &mut Run) {
    use std::fmt::Write as _;
    let seconds = run.line_at.elapsed().as_secs_f64().max(1e-3);
    let now: [[u64; NC]; BUFFERS] = std::array::from_fn(|c| std::array::from_fn(|i| CLASS[c][i].load(Relaxed)));
    let g: [u64; NG] = std::array::from_fn(|i| G[i].load(Relaxed));
    let shares = shares();
    let frames_now = FRAMES.load(Relaxed);
    let frames = (frames_now - run.line_frames) as f64 / 1e3;
    run.line_frames = frames_now;
    let mut text = format!("cpu read probe (VICTORY_CPU_READ_PROBE), last {seconds:.1} s ({frames:.0} frames):");
    let (mut all_bytes, mut decided, mut free) = (0u64, 0u64, 0u64);
    for c in 0..BUFFERS {
        let d: [u64; NC] = std::array::from_fn(|i| now[c][i] - run.line_from[c][i]);
        let [_, bytes, dec, fr] = shares[c];
        FREE[c][0].store(if dec > 0 { fr * 1000 / dec } else { 0 }, Relaxed);
        FREE[c][1].store(if bytes > 0 { dec * 1000 / bytes } else { 0 }, Relaxed);
        all_bytes += bytes;
        decided += dec;
        free += fr;
        if d.iter().all(|&v| v == 0) && run.probed[c].is_empty() {
            continue;
        }
        let per = |v: u64| v as f64 / seconds;
        let _ = write!(
            text,
            " {} {} copies probed, {} page shots ({} not touched), CPU reads {:.1}/s, CPU writes {:.1}/s, refresh reads \
             {:.1}/s, beside the copy {:.1}/s, {:.2} MB/s refreshed; read-free {:.0}% of the bytes of copies decided ({:.0}% \
             of the class's bytes decided);",
            NAMES[c],
            run.probed[c].len(),
            d[C_SHOTS],
            d[C_UNTOUCHED],
            per(d[C_READS]),
            per(d[C_WRITES]),
            per(d[C_REFRESH_READS]),
            per(d[C_BESIDE]),
            per(d[C_BYTES]) / 1e6,
            if dec > 0 { fr as f64 / dec as f64 * 100.0 } else { 0.0 },
            if bytes > 0 { dec as f64 / bytes as f64 * 100.0 } else { 0.0 },
        );
        run.probed[c].clear();
        if d[C_DECLS] + d[C_DREF] + d[C_BACK] > 0 {
            let f = frames.max(1.0);
            let pf = |v: u64| v as f64 / f;
            let pc = |v: u64, of: u64| if of > 0 { v as f64 / of as f64 * 100.0 } else { 0.0 };
            let _ = write!(
                text,
                " {} declared shader writes: {:.1} declarations a frame ({:.0}% by the card's own copies, {:.0}% \
                 unordered access of the whole of a copy of 1 MiB or more, {:.0}% unordered access to the copy's end), \
                 {:.2} MB a frame declared, {:.2} MB of it left on the card, {:.2} MB clipped GPU-read-only; {:.3} MB a \
                 frame found written and put back; {:.0} refreshes a frame of copies declared written: {:.0}% of copies \
                 with writes found, {:.0}% with writes left on the card and none found (not known), {:.0}% of copies \
                 declared only by whole-copy or to-the-end views, {:.0}% only by the card's copies;",
                NAMES[c],
                pf(d[C_DECLS]),
                pc(d[C_DECL_COPIES], d[C_DECLS]),
                pc(d[C_DECL_WHOLE], d[C_DECLS]),
                pc(d[C_DECL_TO_END], d[C_DECLS]),
                pf(d[C_DECL_BYTES]) / 1e6,
                pf(d[C_DECL_LEFT]) / 1e6,
                pf(d[C_CLIPPED]) / 1e6,
                pf(d[C_BACK]) / 1e6,
                pf(d[C_DREF]),
                pc(d[C_DREF_ACTUAL], d[C_DREF]),
                pc(d[C_DREF_LEFT], d[C_DREF]),
                pc(d[C_DREF_WIDE], d[C_DREF]),
                pc(d[C_DREF_COPIES], d[C_DREF]),
            );
        }
    }
    let dg: [u64; NG] = std::array::from_fn(|i| g[i] - run.line_g[i]);
    let _ = write!(
        text,
        " all: read-free {:.0}% of decided bytes ({:.0}% decided); cost: {} protection changes {:.1} ms, {} faults {:.2} ms \
         in the handler (and some 3 us each in the kernel), {} let go by reading; left out: {} blocks the guards were \
         changing, {} of another protection or not committed, {} refused, {} all zero (a guard fault there tells the \
         write watch of a write), {} of copies with a phantom write; {} phantom writes (the write watch reported a page \
         written that nothing wrote: should be 0); {} let go for kernel writes, {} forgotten for mapping changes, {} stray \
         faults, {} events dropped",
        if decided > 0 { free as f64 / decided as f64 * 100.0 } else { 0.0 },
        if all_bytes > 0 { decided as f64 / all_bytes as f64 * 100.0 } else { 0.0 },
        dg[G_PROTECTS],
        dg[G_PROTECT_NS] as f64 / 1e6,
        dg[G_FAULTS],
        dg[G_HANDLER_NS] as f64 / 1e6,
        dg[G_TOUCHES],
        dg[G_LEFT_GUARDS],
        dg[G_LEFT_PROTECTION],
        dg[G_LEFT_REFUSED],
        dg[G_LEFT_ZERO],
        dg[G_LEFT_PHANTOM],
        dg[G_PHANTOM],
        dg[G_KERNEL],
        dg[G_FORGOTTEN],
        dg[G_STRAY],
        dg[G_DROPPED],
    );
    run.line_from = now;
    run.line_g = g;
    run.line_at = Instant::now();
    tracing::info!("{text}");
}

/// The [`TOP`] copies by bytes refreshed, one line each: over the window
/// since the last list (`window`), else since the start. Copies not
/// refreshed for two minutes are let go after a windowed list.
fn ranked(what: &str, frames: f64, window: bool) {
    let mut all: Vec<(u64, Buf)> = Vec::new();
    for s in &BOOK {
        let book = s.lock().unwrap_or_else(|e| e.into_inner());
        all.extend(book.iter().flat_map(|b| b.iter()).map(|(&id, &b)| (id, b)));
    }
    let key = |b: &Buf| if window { b.win[0] } else { b.all[0] };
    all.retain(|(_, b)| key(b) > 0);
    all.sort_unstable_by_key(|(_, b)| std::cmp::Reverse(key(b)));
    all.truncate(TOP);
    // Other views of their pages, now.
    let aliased: Vec<(u32, u32)> = all
        .iter()
        .map(|(_, b)| {
            let blocks = (b.start + b.len).div_ceil(BLOCK) - b.start / BLOCK;
            (crate::inplace::shown_elsewhere(b.start, b.start + b.len).len() as u32, blocks as u32)
        })
        .collect();
    // The allocation each lies in (a shared backing is had per allocation).
    let bases: Vec<usize> = all.iter().map(|(_, b)| allocation_base(b.start)).collect();
    let total: u64 = all.iter().map(|(_, b)| key(b)).sum();
    tracing::info!(
        "cpu read probe: the {} copies with the most bytes refreshed, {what} ({:.0} frames, {:.1} MB a frame among them); \
         reads, writes: faults in the copy by the title (t), the runtime (r), our other copies (c), refreshes (f); \
         R/S/M/W/X: read, store, reading store, other store, execute",
        all.len(),
        frames,
        total as f64 / 1e6 / frames.max(1.0),
    );
    for (rank, (((id, b), (aliased, blocks)), base)) in all.iter().zip(aliased).zip(bases).enumerate() {
        let s = &b.seen;
        let by = |w: usize| {
            let k = s.by[w];
            format!("{}:{}R{}S{}M{}W{}X", WHO[w], k[READ], k[STORE], k[RMW], k[WRITE], k[EXEC])
        };
        let [bytes, refreshes, whole] = if window { b.win } else { b.all };
        let verdict = if !s.decided() {
            "undecided"
        } else if s.reads() == 0 {
            "read-free"
        } else {
            "read"
        };
        let gpu = b.declared || b.unordered || b.back > 0;
        tracing::info!(
            "cpu read probe top {:2}: copy {id} at {:#x} (allocation {base:#x}), {} bytes ({} aligned), {}: {:.3} MB a frame refreshed in {:.1} \
             refreshes a frame ({:.0}% whole, most at once {} bytes); {verdict}: {} CPU reads, {} CPU writes in {} shots ({} \
             not touched, {} lost, {} for kernel writes, {} faults beside the copy, {} all-zero pages left out, {} phantom \
             writes) [{} {} {} {}]; GPU: {} (declared \
             written {}, unordered {}, {:.2} MB put back; {} declarations, {} by the card's copies, {} of the whole copy, \
             {} to its end, {:.2} MB \
             declared, {:.2} MB left on the card); {}{}view memory, {aliased} of {blocks} blocks shown elsewhere, {} mapping \
             changes over it, refreshed from {} s to {} s",
            rank + 1,
            b.start,
            b.len,
            align(b.start),
            NAMES[usize::from(b.class).min(BUFFERS - 1)],
            bytes as f64 / 1e6 / frames.max(1.0),
            refreshes as f64 / frames.max(1.0),
            if refreshes > 0 { whole as f64 / refreshes as f64 * 100.0 } else { 0.0 },
            b.most,
            s.reads(),
            s.writes(),
            s.shots,
            s.untouched,
            s.lost,
            s.kernel,
            s.beside,
            s.zero,
            s.phantom,
            by(TITLE),
            by(RUNTIME),
            by(COPY),
            by(REFRESH),
            if gpu { "yes" } else { "no" },
            b.declared,
            b.unordered,
            b.back as f64 / 1e6,
            b.decl[0],
            b.decl[5],
            b.decl[2],
            b.decl[3],
            b.decl[1] as f64 / 1e6,
            b.decl[4] as f64 / 1e6,
            if s.private { "private memory, " } else { "" },
            if s.view { "" } else { "no " },
            s.remaps,
            b.first,
            b.last,
        );
    }
    // r33, stage 4: what is learned of whole allocations, kept for the next run.
    learn();
    if window {
        let now = seconds();
        for s in &BOOK {
            let mut book = s.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(book) = book.as_mut() {
                book.retain(|_, b| now.saturating_sub(b.last) < 120 || b.back > 0 && now.saturating_sub(b.first) < 120);
                for b in book.values_mut() {
                    b.win = [0; 3];
                }
            }
        }
    }
}

/// r33, stage 4 (`crate::unified::learn`): every copy the book knows, by
/// allocation, into the learned list of read-free allocations.
fn learn() {
    if !crate::unified::learning() {
        return;
    }
    let mut copies = Vec::new();
    for s in &BOOK {
        let book = s.lock().unwrap_or_else(|e| e.into_inner());
        copies.extend(book.iter().flat_map(|b| b.values()).map(|b| crate::unified::Probed {
            start: b.start,
            len: b.len,
            decided: b.seen.decided(),
            reads: b.seen.reads(),
            refreshed: b.all[0],
            view: b.seen.view,
        }));
    }
    if let Some(said) = crate::unified::learn(&copies, FRAMES.load(Relaxed) as f64 / 1e3) {
        tracing::info!("{said}");
    }
}

/// The base of the allocation (or view) `at` lies in; 0 if none.
fn allocation_base(at: usize) -> usize {
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let n = unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
    if n == 0 { 0 } else { info.AllocationBase as usize }
}

/// The largest power of two up to 64 KiB that `at` is a multiple of.
fn align(at: usize) -> String {
    let a = 1usize << at.trailing_zeros().min(16);
    if a >= 1024 { format!("{} KiB", a >> 10) } else { format!("{a} B") }
}

/// When the title ends: the ranked list for the whole run.
pub(crate) fn at_exit() {
    if STATE.load(Relaxed) != 2 {
        return;
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| ranked("since the start", FRAMES.load(Relaxed) as f64 / 1e3, false));
}

// ---------------------------------------------------------------- the stats file

/// The per-second state for the row.
struct Second {
    prev: [[u64; NC]; BUFFERS],
    prev_g: [u64; NG],
    last: Option<([[f64; NF]; BUFFERS], [f64; 3])>,
}

static SECOND: Mutex<Second> = Mutex::new(Second { prev: [[0; NC]; BUFFERS], prev_g: [0; NG], last: None });

/// From the frame meter, once a second with `frames` frames in it.
pub(crate) fn take(frames: f64) {
    if !on() {
        return;
    }
    FRAMES.fetch_add((frames * 1e3) as u64, Relaxed);
    let now: [[u64; NC]; BUFFERS] = std::array::from_fn(|c| std::array::from_fn(|i| CLASS[c][i].load(Relaxed)));
    let g: [u64; NG] = std::array::from_fn(|i| G[i].load(Relaxed));
    let mut s = SECOND.lock().unwrap_or_else(|e| e.into_inner());
    let f = frames.max(1.0);
    let per_class = std::array::from_fn(|c| {
        let d = |i: usize| now[c][i].wrapping_sub(s.prev[c][i]) as f64;
        let actual = if d(C_DREF) > 0.0 { d(C_DREF_ACTUAL) / d(C_DREF) * 100.0 } else { 0.0 };
        [
            d(C_SHOTS),
            d(C_READS),
            d(C_WRITES),
            FREE[c][0].load(Relaxed) as f64 / 10.0,
            d(C_DECL_BYTES) / 1e6 / f,
            d(C_BACK) / 1e6 / f,
            d(C_DREF) / f,
            actual,
        ]
    });
    let dg = |i: usize| g[i].wrapping_sub(s.prev_g[i]) as f64;
    let global = [dg(G_FAULTS), dg(G_PROTECT_NS) / 1e6, dg(G_HANDLER_NS) / 1e6];
    (s.prev, s.prev_g) = (now, g);
    s.last = Some((per_class, global));
}

/// Per class, per second: page shots, CPU reads, CPU writes; read-free share
/// of decided bytes (since the start); per frame: MB declared shader-written,
/// MB found written and put back, refreshes of copies declared written; of
/// those, the share of copies with writes found.
const NF: usize = 8;
const FIELDS: [&str; NF] =
    ["shots", "reads", "writes", "free_pct", "decl_mb", "back_mb", "decl_refreshes", "decl_actual_pct"];

/// The column names the probe adds to the stats file.
pub(crate) fn columns() -> String {
    let mut names = Vec::new();
    for name in &NAMES[..BUFFERS] {
        for f in FIELDS {
            names.push(format!("rp_{name}_{f}"));
        }
    }
    names.extend(["rp_faults", "rp_protect_ms", "rp_handler_ms"].map(String::from));
    names.join(",")
}

/// The last second's values for [`columns`]: empty with the probe off.
pub(crate) fn fields() -> String {
    let last = if STATE.load(Relaxed) == 2 { SECOND.lock().unwrap_or_else(|e| e.into_inner()).last } else { None };
    fields_of(last)
}

fn fields_of(last: Option<([[f64; NF]; BUFFERS], [f64; 3])>) -> String {
    use std::fmt::Write as _;
    let Some((per_class, global)) = last else {
        return ",".repeat(columns().split(',').count() - 1);
    };
    let mut out = String::new();
    for c in per_class {
        for v in c {
            let _ = write!(out, "{v:.2},");
        }
    }
    let _ = write!(out, "{:.0},{:.2},{:.2}", global[0], global[1], global[2]);
    out
}

/// For other modules' tests: the probe on with no thread, a page made a
/// guard page for a copy, and the faults noted at a page (kind, who).
#[cfg(test)]
pub(crate) mod for_tests {
    use super::*;

    pub(crate) struct On(u8);

    impl Drop for On {
        fn drop(&mut self) {
            STATE.store(self.0, Relaxed);
        }
    }

    pub(crate) fn on() -> On {
        image();
        assert!(crate::safecopy::on());
        crate::watch::install();
        On(STATE.swap(2, Relaxed))
    }

    pub(crate) fn arm_page(page: usize, start: usize, len: usize) -> bool {
        let armed = Armed { buf: 99, class: super::super::classmeter::GUARDED as u8, start, end: start + len, clean: false };
        arm(&[(page, armed)]).len() == 1
    }

    /// Faults at `page` since the last call: (read, write) counts.
    pub(crate) fn faults(page: usize) -> (usize, usize) {
        with_arms(|a| {
            let (mine, rest): (Vec<Event>, Vec<Event>) = a.events.drain(..).partition(|e| e.page == page);
            a.events.extend(rest);
            let reads = mine.iter().filter(|e| usize::from(e.kind) == READ).count();
            (reads, mine.len() - reads)
        })
    }

    pub(crate) const READ_ONLY: u32 = windows_sys::Win32::System::Memory::PAGE_READONLY;
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_GUARD, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };
    const MEM_WRITE_WATCH: u32 = 0x20_0000;

    /// The probe on for the test, with no thread; off again after.
    struct On(u8);
    impl On {
        fn new() -> On {
            image();
            assert!(crate::safecopy::on());
            crate::watch::install();
            On(STATE.swap(2, Relaxed))
        }
    }
    impl Drop for On {
        fn drop(&mut self) {
            STATE.store(self.0, Relaxed);
        }
    }

    /// Two blocks of write-watched private memory, as title memory is.
    struct Memory(usize);
    impl Memory {
        fn new() -> Memory {
            // SAFETY: a fresh allocation.
            let at = unsafe { VirtualAlloc(std::ptr::null(), 2 * BLOCK, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) };
            assert!(!at.is_null());
            let m = Memory(at as usize);
            m.written();
            m
        }
        /// The 4 KiB pages written since the last asking (and reset).
        fn written(&self) -> Vec<usize> {
            use windows_sys::Win32::System::Memory::GetWriteWatch;
            let mut found = vec![0usize; 32];
            let (mut count, mut granularity) = (found.len(), 0u32);
            // SAFETY: room for `count` entries.
            let failed =
                unsafe { GetWriteWatch(1, self.0 as *const _, 2 * BLOCK, found.as_mut_ptr().cast(), &mut count, &mut granularity) };
            assert_eq!(failed, 0);
            found.truncate(count);
            found
        }
        /// A byte of `page` not zero (the probe leaves out pages all
        /// zero), and the watch reset after.
        fn not_zero(&self, page: usize) {
            // SAFETY: our memory.
            unsafe { ((page + 4000) as *mut u8).write_volatile(0xa5) };
            self.written();
        }
    }
    impl Drop for Memory {
        fn drop(&mut self) {
            forget(self.0, 2 * BLOCK, false);
            // SAFETY: our allocation.
            unsafe { VirtualFree(self.0 as *mut _, 0, MEM_RELEASE) };
        }
    }

    fn armed_for(page: usize, id: u64, start: usize, len: usize) -> (usize, Armed) {
        (page, Armed { buf: id, class: super::super::classmeter::PC as u8, start, end: start + len, clean: false })
    }

    /// Events of `page` the handler noted since the last call.
    fn events_of(page: usize) -> Vec<Event> {
        with_arms(|a| {
            let (mine, rest): (Vec<Event>, Vec<Event>) = a.events.drain(..).partition(|e| e.page == page);
            a.events.extend(rest);
            mine
        })
    }

    /// A read of a probed page is a read, a write a write, and either is
    /// made: the write reaches the kernel's write watch (the copy's refresh
    /// would take it), the read leaves no write behind. A probed page let go
    /// unread leaves no write either.
    #[test]
    fn reads_and_writes_are_told_apart_and_writes_still_reach_the_watch() {
        let _on = On::new();
        let m = Memory::new();
        let page = m.0 + 3 * K4;
        // SAFETY (all): our memory.
        unsafe { (page as *mut u32).write_volatile(7) };
        assert_eq!(m.written(), [page]);
        // A read.
        assert_eq!(arm(&[armed_for(page, 1, m.0, 2 * BLOCK)]).len(), 1);
        assert_ne!(query(page).unwrap().0 & PAGE_GUARD, 0);
        let v = unsafe { (page as *const u32).read_volatile() };
        assert_eq!(v, 7);
        let e = events_of(page);
        assert_eq!(e.len(), 1);
        assert_eq!((usize::from(e[0].kind), e[0].inside), (READ, true));
        assert_eq!(query(page).unwrap().0, PAGE_READWRITE, "the guard is gone");
        assert!(m.written().is_empty(), "a read is no write");
        // A write.
        assert_eq!(arm(&[armed_for(page, 1, m.0, 2 * BLOCK)]).len(), 1);
        unsafe { (page as *mut u32).write_volatile(9) };
        let e = events_of(page);
        assert_eq!(e.len(), 1);
        assert!(matches!(usize::from(e[0].kind), STORE | WRITE), "{}", e[0].kind);
        assert_eq!(unsafe { (page as *const u32).read_volatile() }, 9);
        assert_eq!(m.written(), [page], "the write is in the watch");
        // Made a guard page and let go, untouched: no write.
        assert_eq!(arm(&[armed_for(page, 1, m.0, 2 * BLOCK)]).len(), 1);
        with_arms(|a| a.pages.remove(&page));
        assert_eq!(touch(&[page]), [true]);
        assert!(events_of(page).is_empty(), "our letting go is no event");
        assert_eq!(query(page).unwrap().0, PAGE_READWRITE);
        assert!(m.written().is_empty());
    }

    /// Run 20261128-170300 (no vehicle lights at night with the probe on):
    /// Windows reports a page of write-watched memory as written when a
    /// guard fault is taken on it while all its bytes are zero, though
    /// nothing wrote it. The refresh then copies the title's bytes over the
    /// copy's, and where shaders' writes stay on the card (`WC_NO_BACK`,
    /// `WC_BAR` mapped copies) that takes back what the card wrote. A
    /// read of such a page, the title's or our letting it go, must leave
    /// the watch clean: such pages are not made guard pages at all.
    #[test]
    fn a_zero_page_read_through_a_guard_is_no_write() {
        let _on = On::new();
        let m = Memory::new();
        let page = m.0 + 11 * K4;
        // SAFETY (all): our memory.
        unsafe { std::ptr::write_bytes(page as *mut u8, 0, K4) };
        assert_eq!(m.written(), [page]);
        let before = G[G_LEFT_ZERO].load(Relaxed);
        let made = arm(&[armed_for(page, 5, m.0, 2 * BLOCK)]).len();
        // A read, as the title's or as our letting go of it.
        let v = unsafe { (page as *const u32).read_volatile() };
        assert_eq!(v, 0);
        assert!(m.written().is_empty(), "a read of a zero page is no write");
        assert_eq!(made, 0, "a zero page is not made a guard page");
        assert_eq!(G[G_LEFT_ZERO].load(Relaxed) - before, 1, "and is counted left out");
        // The same page, once it holds a byte, is probed, and a read of it
        // still leaves no write.
        unsafe { ((page + 100) as *mut u8).write_volatile(1) };
        assert_eq!(m.written(), [page]);
        assert_eq!(arm(&[armed_for(page, 5, m.0, 2 * BLOCK)]).len(), 1);
        assert_eq!(unsafe { ((page + 100) as *const u8).read_volatile() }, 1);
        assert_eq!(events_of(page).len(), 1);
        assert!(m.written().is_empty());
    }

    /// Should a guard page of ours make the watch report a write nothing
    /// made by some other way than a zero page, letting it go finds out
    /// (it was clean when made one, nothing faulted, and the watch says
    /// written): counted, and its copy is probed no more. A page that is
    /// clean after and a page the title wrote before are not counted.
    #[test]
    fn a_phantom_write_is_found_and_its_copy_left_out() {
        use windows_sys::Win32::System::Memory::VirtualProtect;
        let _on = On::new();
        let m = Memory::new();
        // The zero page made a guard page by hand, past the probe's look.
        let page = m.0 + 13 * K4;
        // SAFETY (all): our memory.
        unsafe { std::ptr::write_bytes(page as *mut u8, 0, K4) };
        m.written();
        let mut old = 0;
        assert_ne!(unsafe { VirtualProtect(page as *const _, K4, PAGE_READWRITE | PAGE_GUARD, &mut old) }, 0);
        with_arms(|a| a.ever.insert(page / BLOCK));
        let armed = Armed { clean: true, ..armed_for(page, 6, m.0, 2 * BLOCK).1 };
        let before = [G_PHANTOM, G_LEFT_PHANTOM].map(|i| G[i].load(Relaxed));
        assert_eq!(let_go(&[(page, armed)]), [true]);
        assert_eq!(G[G_PHANTOM].load(Relaxed) - before[0], 1, "the write the watch was told of is found");
        assert!(with_arms(|a| a.phantom.contains(&6)));
        // Its copy is left out from now on, a page not zero too.
        let other = m.0 + 14 * K4;
        m.not_zero(other);
        assert_eq!(arm(&[armed_for(other, 6, m.0, 2 * BLOCK)]).len(), 0);
        assert_eq!(G[G_LEFT_PHANTOM].load(Relaxed) - before[1], 1);
        // Another copy's page not zero, armed and let go: clean, nothing found.
        let page = m.0 + 15 * K4;
        m.not_zero(page);
        assert_eq!(arm(&[armed_for(page, 7, m.0, 2 * BLOCK)]).len(), 1);
        let armed = with_arms(|a| a.pages.remove(&page)).unwrap();
        assert!(armed.clean);
        assert_eq!(let_go(&[(page, armed)]), [true]);
        assert!(m.written().is_empty());
        // One written before it was armed is not clean: not looked at.
        unsafe { ((page + 8) as *mut u8).write_volatile(3) };
        assert_eq!(arm(&[armed_for(page, 7, m.0, 2 * BLOCK)]).len(), 1);
        let armed = with_arms(|a| a.pages.remove(&page)).unwrap();
        assert!(!armed.clean);
        assert_eq!(let_go(&[(page, armed)]), [true]);
        assert_eq!(G[G_PHANTOM].load(Relaxed) - before[0], 1);
        assert!(!with_arms(|a| a.phantom.contains(&7)));
        with_arms(|a| a.phantom.remove(&6));
    }

    /// A reading store is a read too; one of our copies is ours, and in a
    /// refresh a refresh's; an address beside the copy is told apart.
    #[test]
    fn who_and_how_are_noted() {
        let _on = On::new();
        let m = Memory::new();
        let page = m.0 + 5 * K4;
        m.not_zero(page);
        arm(&[armed_for(page, 2, m.0, 2 * BLOCK)]);
        // SAFETY (all): our memory.
        unsafe { std::arch::asm!("lock add dword ptr [{0}], 1", in(reg) page + 16) };
        let e = events_of(page);
        assert_eq!((usize::from(e[0].kind), usize::from(e[0].who)), (RMW, RUNTIME));
        assert_eq!(unsafe { ((page + 16) as *const u32).read_volatile() }, 1);
        // Our copy, in a refresh and not.
        for refresh in [false, true] {
            arm(&[armed_for(page, 2, m.0, 2 * BLOCK)]);
            let _r = refresh.then(|| {
                REFRESHING.with(|r| r.set(r.get() + 1));
                Refreshing(())
            });
            let mut out = [0u8; 64];
            assert!(unsafe { crate::safecopy::copy(out.as_mut_ptr(), (page + 16) as *const u8, 64) });
            assert_eq!(out[0], 1);
            let e = events_of(page);
            assert_eq!((usize::from(e[0].kind), usize::from(e[0].who)), (READ, if refresh { REFRESH } else { COPY }));
        }
        // Beside the copy: the copy is the page's second half.
        arm(&[armed_for(page, 2, page + K4 / 2, K4 / 2)]);
        let _ = unsafe { (page as *const u8).read_volatile() };
        assert!(!events_of(page)[0].inside);
    }

    /// The kernel writing title memory finds no guard page there (it would
    /// fail): announced, the probed pages in it are let go first.
    #[test]
    fn a_kernel_write_finds_no_guard() {
        use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let _on = On::new();
        let m = Memory::new();
        let page = m.0 + 7 * K4;
        m.not_zero(page);
        assert_eq!(arm(&[armed_for(page, 3, m.0, 2 * BLOCK)]).len(), 1);
        let from = [0x5au8; 256];
        let _writing = crate::watch::kernel_writing(page, 256);
        assert_eq!(query(page).unwrap().0, PAGE_READWRITE);
        let mut done = 0;
        // SAFETY: our memory both sides; the kernel writes the page.
        let ok = unsafe { ReadProcessMemory(GetCurrentProcess(), from.as_ptr().cast(), page as *mut _, 256, &mut done) };
        assert!(ok != 0 && done == 256);
        assert_eq!(unsafe { (page as *const u8).read_volatile() }, 0x5a);
        assert!(m.written().contains(&page));
        // And the guards keep none there until it ends.
        assert_eq!(arm(&[armed_for(page, 3, m.0, 2 * BLOCK)]).len(), 0);
    }

    /// A guard page forgotten (a mapping change said it went) that is still
    /// there faults as ours, and the access is made.
    #[test]
    fn a_forgotten_guard_page_is_still_ours() {
        let _on = On::new();
        let m = Memory::new();
        let page = m.0 + 9 * K4;
        m.not_zero(page);
        assert_eq!(arm(&[armed_for(page, 4, m.0, 2 * BLOCK)]).len(), 1);
        forget(page, K4, true);
        // SAFETY: our memory.
        unsafe { (page as *mut u32).write_volatile(3) };
        assert!(events_of(page).is_empty());
        assert_eq!(m.written(), [page]);
        REMAPS.lock().unwrap().clear();
    }

    /// Never the first page of a block (the guards read the block's
    /// protection there), and always in the copy.
    #[test]
    fn pages_picked() {
        let start = 10 * BLOCK;
        for r in 0..2000u64 {
            let r = r.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let page = page_of(start, 3 * BLOCK, &[(start, start + BLOCK)], r).unwrap();
            assert_ne!(page % BLOCK, 0);
            assert!((start..start + 3 * BLOCK).contains(&page));
            // A small copy on a block's first page has none.
            assert_eq!(page_of(start + 100, 200, &[], r), None);
            // One on its second page has that one.
            assert_eq!(page_of(start + K4 + 100, 200, &[], r), Some(start + K4));
        }
    }

    /// A refresh of a copy declared written counts by what is known of its
    /// writes: declared by a whole-copy view and none found, then found.
    #[test]
    fn declared_and_actual_writes_are_told_apart() {
        let _on = On::new();
        const LEN: usize = 2 << 20;
        let memory: &'static mut [u8] = Vec::leak(vec![0u8; LEN]);
        let s = Shadow::unbacked(memory.as_ptr() as u64, memory.as_mut_ptr(), LEN as u64, false);
        let class = super::super::classmeter::class_of(&s).min(BUFFERS - 1);
        let read = |i: usize| CLASS[class][i].load(Relaxed);
        let before = [C_DREF, C_DREF_ACTUAL, C_DREF_WIDE, C_DECLS, C_DECL_WHOLE, C_BACK].map(read);
        let refresh = || refreshed(&s, s.start as usize, 0, 0, refreshing().unwrap());
        refresh();
        // Not declared written: not counted.
        assert_eq!(read(C_DREF), before[0]);
        s.written.store(true, Relaxed);
        {
            let _uav = uav();
            declared(&s, s.start, LEN as u64, false);
        }
        assert!(!UAV.with(Cell::get));
        refresh();
        back(&s, 4096);
        refresh();
        let after = [C_DREF, C_DREF_ACTUAL, C_DREF_WIDE, C_DECLS, C_DECL_WHOLE, C_BACK].map(read);
        let d: Vec<u64> = after.iter().zip(&before).map(|(a, b)| a - b).collect();
        assert_eq!(d, [2, 1, 2, 1, 1, 4096]);
        assert_eq!(declared_of(&s), [1, LEN as u64, 1, 0, 0, 0]);
        // A card copy's declaration, to the end: not unordered access.
        declared(&s, s.start + 4096, LEN as u64 - 4096, true);
        assert_eq!(declared_of(&s), [2, 2 * LEN as u64 - 4096, 1, 0, LEN as u64 - 4096, 1]);
    }

    /// Rows have the header's number of fields, empty or not.
    #[test]
    fn fields_match_columns() {
        let n = columns().split(',').count();
        assert_eq!(n, BUFFERS * FIELDS.len() + 3);
        assert_eq!(fields_of(None).split(',').count(), n);
        assert_eq!(fields_of(Some(([[1.0; NF]; BUFFERS], [2.0; 3]))).split(',').count(), n);
    }
}
