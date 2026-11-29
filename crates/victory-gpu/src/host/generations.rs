//! Stable backing for each submission of the root constant views the title
//! binds in GPU-read-only memory (`VICTORY_BAR_GENERATIONS=1`; off by
//! default, and off nothing here runs: the bindings are r29's). Checkpoint 2
//! of the memory plan (`docs/findings-2026-11.md`).
//!
//! **The race it closes.** A root constant view points the card at a host
//! copy of title memory, and the copy is refreshed in place on the CPU when a
//! later submission is prepared. A submission still running reads what the
//! next one put there (r28's review, finding 2, remaining risk (a): "closing
//! it needs a copy per submission"). Here each list that binds such a view
//! gets its own range ("generation") in a small pool of card memory the CPU
//! maps (`D3D12_HEAP_TYPE_GPU_UPLOAD`, a resizable BAR), filled from title
//! memory at the list's own step of its submission, and nothing writes that
//! range again until every submission that can read it has finished.
//!
//! **The one class it takes, and the evidence.** A root constant buffer view
//! (`draw.rs` `root_view`, not a shader or unordered view) whose whole window
//! (`[address, address + len)`, the most the view reads: 64 KiB or the title
//! buffer's end) lies in title memory the title mapped GPU-read-only
//! (`crate::shadow::inside_gpu_readonly`, from `PAGE_GRAPHICS_READONLY` /
//! `EXECUTE` / `EXECUTE_READ`), on a host copy that is not title memory in
//! place. In this title that is the constant ring at the start of the 174 MB
//! graphics heap: run 20261128-113545 noted 0x90f0000+0x1b00000 GPU-read-only,
//! and the heap's copy is 0x90f0000+0xae00000.
//! - Read-only: a constant view cannot be written by shaders, and the
//!   console's GPU page tables refuse every GPU write (stores, copies) to
//!   GPU-read-only pages, so the title's CPU is the only writer: title memory
//!   is the bytes. (Shader write declarations over the whole heap that
//!   include the ring, `VICTORY_GPU_RO_SKIP=0`, are not writes there.)
//! - Backing resolvable at submission: a generation is filled from title
//!   memory on the CPU (write-back RAM; never a read of the write-combined
//!   mapping), at the list's step, by the safe copy refreshes use
//!   (`copy_mapped_streamed`), not from any host copy.
//! - No escaping address: the generation's address goes into the list's root
//!   argument only; no descriptor and nothing the title sees holds it.
//! - No ambiguous aliasing: nothing is read from a host copy, so other copies
//!   of the same bytes, their refresh state and their sides do not matter.
//!
//! Left on the existing path: views in place (title memory itself), root
//! shader and unordered views (unbounded, or written), descriptor tables'
//! constant buffers (filled into upload memory already), vertex and index
//! buffers (the next candidates), and every view when the pool is full, the
//! card has no GPU upload heaps, or the budget refuses a chunk. That path is
//! untouched: the same `Shadow::refresh`, the same steps, COPY_ORDER's
//! restore in front of the submission's own lists as r28 put it.
//!
//! **Filling.** Binds of a list go into segments of
//! [`WINDOW`] + [`SLACK`] bytes, each the title range starting at its first
//! view's address: a later view of the list on the same 256-byte phase whose
//! window fits takes the same segment, and only the bytes not filled yet are
//! filled. Every generation is new (there is no proven base generation to
//! fill dirty spans against), so the whole window is filled. A step of the
//! list that writes title memory (`Deferred::title_written`: a buffer copy
//! done on the CPU, a step of ours that may write, a copy at its place)
//! closes the segments: views after it take new ones, filled after the write,
//! as each fill is a `Step::Host` at the bind's place among the list's steps
//! (read range: exactly the bytes it fills; card steps and copies at their
//! place see it as a read; flights' waits do not, as for refreshes).
//!
//! **Lifetime rules** (each an assumption about the code around it):
//! 1. A host list is submitted at most once: `crate::list::detach` takes it
//!    from the title's list at its submission ("submitted again without a
//!    reset: it runs closed, empty"), and a list named twice by one
//!    submission runs in that one. So a generation has one submission of
//!    consumers, and is filled once.
//! 2. Every host list the title records goes to the card through
//!    `Host::submit`, on the one drawing queue (`two_queues` is a plan only;
//!    the copy queue only fetches from host copies). `submit` notes the
//!    submission's fence value on its lists ([`submitting`]) before their
//!    steps run, and again (the larger kept) with the value its signal
//!    behind them sets: the late path's job, right before it is handed to
//!    the queue or the send thread; the waited path's last group. That fence
//!    is the completion of every consumer. A list named twice by one
//!    submission runs its steps twice, the later fill wins, and both runs
//!    on the card read it, as both read the host copy on the existing path.
//! 3. Unsubmitted lists pin their generations by their recording: the
//!    generations live in the list's `Deferred` ([`ListGens`]), so they go
//!    when the list is reset (`HostList::reset`: only after its submission
//!    has run, or never submitted) or dropped (a failed or abandoned
//!    submission's `Detached`, a part, an idle list trimmed).
//! 4. Release: a list's ranges are given back when its `ListGens` goes, at
//!    once if its fence has completed, else they wait ("draining") and are
//!    taken back when a later take or the frame line finds the fence there.
//!    Nothing ever waits for them. A list let go without a fence noted
//!    (reset before submission) drains to the fence of the next submission
//!    after the latest one prepared: under rule 2 it never ran, and the wait
//!    is only a safety net if rule 2 is ever broken.
//! 5. A fence that never completes (a removed device) keeps its ranges; the
//!    pool is bounded, so binds fall back to the existing path.
//! 6. The pool's chunks are made on demand, [`CHUNK`] at a time, up to
//!    `VICTORY_BAR_GENERATIONS_MB` (default 32), each taken from the budget
//!    mapped copies are made under (`crate::shadow::card_room_take`: under
//!    eight tenths of the card's budget, counted with card copies); so what
//!    is reserved follows the peak of what was live at once. Chunks are kept
//!    for the process (the pool is small).

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use super::{Deferred, HostList, Step};

/// `VICTORY_BAR_GENERATIONS=1`.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BAR_GENERATIONS").is_some_and(|v| v == "1"))
}

/// The pool's most bytes (`VICTORY_BAR_GENERATIONS_MB`, default 32).
fn cap() -> u64 {
    static CAP: OnceLock<u64> = OnceLock::new();
    *CAP.get_or_init(|| {
        std::env::var("VICTORY_BAR_GENERATIONS_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(32).max(1) << 20
    })
}

/// The bytes of one chunk of the pool (less if the cap is less).
const CHUNK: u64 = 4 << 20;
/// Generations start on 256 bytes, as a constant view must.
const ALIGN: u64 = 256;
/// The most a constant view reads from its address.
const WINDOW: u64 = 64 << 10;
/// A segment's room beyond one window, for the views after its first.
const SLACK: u64 = 64 << 10;

/// Since the last frame line: views bound to generations, segments made,
/// bytes filled, fill steps; views left on the existing path because their
/// window is not all GPU-read-only, because they are in place, because the
/// pool was full; chunks the budget or the device refused; ranges let go of
/// while their submission could still run; draining ranges taken back.
static STATS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
const BINDS: usize = 0;
const SEGMENTS: usize = 1;
const FILLED: usize = 2;
const STEPS: usize = 3;
const NOT_READONLY: usize = 4;
const IN_PLACE: usize = 5;
const FULL: usize = 6;
const REFUSED: usize = 7;
const LATE: usize = 8;
const RECLAIMED: usize = 9;

/// A range of a chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Range {
    chunk: usize,
    at: u64,
    len: u64,
}

/// The pool's bookkeeping, without the memory: free ranges by chunk, what is
/// held, and what waits for a fence.
struct Core {
    /// Each chunk's free ranges, sorted, apart and joined.
    free: Vec<Vec<(u64, u64)>>,
    chunk: u64,
    most_chunks: usize,
    /// Bytes not free (held by lists, or draining).
    live: u64,
    peak: u64,
    /// Ranges let go of before the fence of their submission: (fence, range).
    draining: Vec<(u64, Range)>,
    draining_bytes: u64,
}

impl Core {
    fn new(chunk: u64, cap: u64) -> Core {
        let chunk = chunk.min(cap).next_multiple_of(ALIGN);
        Core {
            free: Vec::new(),
            chunk,
            most_chunks: (cap / chunk).max(1) as usize,
            live: 0,
            peak: 0,
            draining: Vec::new(),
            draining_bytes: 0,
        }
    }

    fn reserved(&self) -> u64 {
        self.free.len() as u64 * self.chunk
    }

    /// `len` bytes (rounded to [`ALIGN`]): from what is free, else from a new
    /// chunk `grow` makes (it gets the chunk's number), else none. What
    /// drained by `completed` is taken back first.
    fn take(&mut self, len: u64, completed: u64, grow: impl FnOnce(usize) -> bool) -> Option<Range> {
        let len = len.max(1).next_multiple_of(ALIGN);
        if len > self.chunk {
            return None;
        }
        self.reclaim(completed);
        let range = match self.first_fit(len) {
            Some(range) => range,
            None if self.free.len() < self.most_chunks && grow(self.free.len()) => {
                self.free.push(vec![(0, self.chunk)]);
                self.first_fit(len)?
            }
            None => return None,
        };
        self.live += range.len;
        self.peak = self.peak.max(self.live);
        Some(range)
    }

    fn first_fit(&mut self, len: u64) -> Option<Range> {
        for (chunk, ranges) in self.free.iter_mut().enumerate() {
            if let Some(i) = ranges.iter().position(|&(a, b)| b - a >= len) {
                let (a, b) = ranges[i];
                if b - a == len {
                    ranges.remove(i);
                } else {
                    ranges[i].0 = a + len;
                }
                return Some(Range { chunk, at: a, len });
            }
        }
        None
    }

    /// `range` is free again.
    fn give(&mut self, range: Range) {
        self.live -= range.len;
        let ranges = &mut self.free[range.chunk];
        let i = ranges.partition_point(|&(a, _)| a < range.at);
        debug_assert!(i == 0 || ranges[i - 1].1 <= range.at, "a range given back twice");
        debug_assert!(i == ranges.len() || range.at + range.len <= ranges[i].0, "a range given back twice");
        ranges.insert(i, (range.at, range.at + range.len));
        if i + 1 < ranges.len() && ranges[i].1 == ranges[i + 1].0 {
            ranges[i].1 = ranges[i + 1].1;
            ranges.remove(i + 1);
        }
        if i > 0 && ranges[i - 1].1 == ranges[i].0 {
            ranges[i - 1].1 = ranges[i].1;
            ranges.remove(i);
        }
    }

    /// `range` is let go of; the last of its readers is behind `fence`, and
    /// the queue's fence is at `completed`. Whether it is free at once.
    fn retire(&mut self, range: Range, fence: u64, completed: u64) -> bool {
        if fence <= completed {
            self.give(range);
            return true;
        }
        self.draining.push((fence, range));
        self.draining_bytes += range.len;
        false
    }

    /// Takes back what drained by `completed`; how many ranges.
    fn reclaim(&mut self, completed: u64) -> u64 {
        let mut n = 0;
        let mut i = 0;
        while i < self.draining.len() {
            if self.draining[i].0 <= completed {
                let (_, range) = self.draining.swap_remove(i);
                self.draining_bytes -= range.len;
                self.give(range);
                n += 1;
            } else {
                i += 1;
            }
        }
        n
    }
}

/// A chunk of the pool: its buffer (none in tests of the bookkeeping), the
/// mapping, the card's address of its first byte.
pub(super) struct Chunk {
    _buffer: Option<ID3D12Resource>,
    data: *mut u8,
    gpu: u64,
    /// Memory of the tests' own that `data` points into.
    _owned: Option<Box<[u8]>>,
}

/// The pool's totals: reserved, live (held or draining), its peak,
/// draining, chunks, cap; bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Totals {
    reserved: u64,
    live: u64,
    peak: u64,
    draining: u64,
    chunks: u64,
    cap: u64,
}

/// The pool: chunks of card memory the CPU maps, cut into generations.
pub(super) struct Pool {
    inner: Mutex<(Core, Vec<Chunk>, u64)>,
    /// Makes a chunk of so many bytes.
    make: Box<dyn Fn(u64) -> Option<Chunk> + Send + Sync>,
    /// Takes (true) or gives back (false) so many bytes of the budget.
    room: Box<dyn Fn(u64, bool) -> bool + Send + Sync>,
    /// What the drawing queue's fence has reached.
    completed: Box<dyn Fn() -> u64 + Send + Sync>,
    /// Copies title memory into a generation (safe for title memory that
    /// went away; writes only).
    copy: fn(*mut u8, *const u8, usize),
    /// The fence value of the latest submission prepared ([`submitting`]).
    prepared: AtomicU64,
}

// SAFETY: the chunks' mappings are written only by fills of the lists that
// hold their ranges (one list's steps at a time), and the buffers are
// free-threaded; everything else is under the lock.
unsafe impl Send for Pool {}
// SAFETY: as above.
unsafe impl Sync for Pool {}

impl Pool {
    fn new(
        chunk: u64,
        cap: u64,
        make: Box<dyn Fn(u64) -> Option<Chunk> + Send + Sync>,
        room: Box<dyn Fn(u64, bool) -> bool + Send + Sync>,
        completed: Box<dyn Fn() -> u64 + Send + Sync>,
        copy: fn(*mut u8, *const u8, usize),
    ) -> Pool {
        Pool {
            inner: Mutex::new((Core::new(chunk, cap), Vec::new(), 0)),
            make,
            room,
            completed,
            copy,
            prepared: AtomicU64::new(0),
        }
    }

    /// A range of `len` bytes, its card address and its mapping. Never
    /// waits: what is not free now is no range.
    fn take(&self, len: u64) -> Option<(Range, u64, *mut u8)> {
        let completed = (self.completed)();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (core, chunks, retry_at) = &mut *inner;
        let size = core.chunk;
        let before = core.draining.len();
        let range = core.take(len, completed, |n| {
            // (After a refusal, not asked again for a second.)
            let now = super::coarse_ms();
            if now < *retry_at {
                return false;
            }
            let made = (self.room)(size, true)
                && match (self.make)(size) {
                    Some(chunk) => {
                        debug_assert_eq!(chunks.len(), n);
                        chunks.push(chunk);
                        true
                    }
                    None => {
                        (self.room)(size, false);
                        false
                    }
                };
            if !made {
                *retry_at = now + 1000;
                STATS[REFUSED].fetch_add(1, Relaxed);
            }
            made
        });
        STATS[RECLAIMED].fetch_add((before - core.draining.len().min(before)) as u64, Relaxed);
        let range = range?;
        let chunk = &chunks[range.chunk];
        // SAFETY: inside the chunk's mapping.
        Some((range, chunk.gpu + range.at, unsafe { chunk.data.add(range.at as usize) }))
    }

    /// `ranges` are let go of; their readers are behind `fence`.
    fn retire(&self, ranges: impl Iterator<Item = Range>, fence: u64) {
        let completed = (self.completed)();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for range in ranges {
            if !inner.0.retire(range, fence, completed) {
                STATS[LATE].fetch_add(1, Relaxed);
            }
        }
    }

    /// Takes back what drained, and says the totals.
    fn totals(&self) -> Totals {
        let completed = (self.completed)();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let core = &mut inner.0;
        STATS[RECLAIMED].fetch_add(core.reclaim(completed), Relaxed);
        Totals {
            reserved: core.reserved(),
            live: core.live,
            peak: core.peak,
            draining: core.draining_bytes,
            chunks: core.free.len() as u64,
            cap: core.most_chunks as u64 * core.chunk,
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        let inner = self.inner.get_mut().unwrap_or_else(|e| e.into_inner());
        let reserved = inner.0.reserved();
        if reserved > 0 {
            (self.room)(reserved, false);
        }
    }
}

/// The process's pool, once the host is up and the switch is on; none where
/// the card offers no GPU upload heaps.
fn pool() -> Option<&'static Arc<Pool>> {
    static POOL: OnceLock<Option<Arc<Pool>>> = OnceLock::new();
    if let Some(pool) = POOL.get() {
        return pool.as_ref();
    }
    // (Only asked from a list being recorded: the host is up.)
    let host = super::host()?;
    POOL.get_or_init(|| {
        if !host.mapped_card_memory() {
            tracing::warn!("VICTORY_BAR_GENERATIONS: the card offers no memory the CPU maps; root constant views stay as they are");
            return None;
        }
        tracing::info!(
            cap_mb = cap() >> 20,
            chunk_mb = CHUNK.min(cap()) >> 20,
            "VICTORY_BAR_GENERATIONS: root constant views in GPU-read-only memory get a generation per list"
        );
        Some(Arc::new(Pool::new(
            CHUNK,
            cap(),
            Box::new(move |size| {
                let (buffer, data) = host.mapped_card_buffer(size, false)?;
                super::name(&buffer, || "BAR generations (VICTORY_BAR_GENERATIONS)".into());
                // SAFETY: a live buffer.
                let gpu = unsafe { buffer.GetGPUVirtualAddress() };
                Some(Chunk { _buffer: Some(buffer), data, gpu, _owned: None })
            }),
            Box::new(|size, take| {
                if take {
                    crate::shadow::card_room_take(size)
                } else {
                    crate::shadow::card_room_give(size);
                    true
                }
            }),
            // SAFETY: a plain query of our own fence.
            Box::new(move || unsafe { host.fence.GetCompletedValue() }),
            super::copy_mapped_streamed,
        )))
    })
    .as_ref()
}

/// A raw pointer a fill step carries to another thread.
struct To(*mut u8);
// SAFETY: it points into a chunk's mapping that lives as long as the pool,
// at a range the list holds until its fills are done and its submission has
// run.
unsafe impl Send for To {}

/// One segment of a list's generations.
struct Segment {
    range: Range,
    /// The title address its first byte holds.
    start: usize,
    end: usize,
    gpu: u64,
    data: *mut u8,
    /// Title ranges a fill step of the list fills (sorted, apart).
    covered: Vec<(usize, usize)>,
}

/// The generations of one recording of a host list, in its `Deferred`: they
/// live as long as the recording (rule 3), and go back to the pool when it
/// goes (rule 4).
#[derive(Default)]
pub(super) struct ListGens {
    pool: Option<Arc<Pool>>,
    segments: Vec<Segment>,
    /// Segments from here on take more views: the list wrote no title
    /// memory since they were made.
    open_from: usize,
    /// The fence of the list's submission; 0: not submitted.
    fence: u64,
}

// SAFETY: see `To`; the segments are touched under the list's lock.
unsafe impl Send for ListGens {}

impl ListGens {
    /// The card address for a constant view of title `[address, address +
    /// len)` (`len` at most [`WINDOW`]), on a generation of this recording;
    /// `push` puts a fill of (title address, bytes, work) among the list's
    /// steps for each part of the window no earlier fill of the segment
    /// fills. `None`: the pool has no room now (nothing is pushed).
    fn bind(&mut self, pool: &Arc<Pool>, address: usize, len: usize, mut push: impl FnMut(usize, usize, Box<dyn Fn() + Send>)) -> Option<u64> {
        let end = address.checked_add(len)?;
        if len as u64 > WINDOW {
            return None;
        }
        debug_assert!(self.pool.as_ref().is_none_or(|p| Arc::ptr_eq(p, pool)), "one pool per list");
        // (Views of a list come in the ring's order: the latest segment first.)
        let fits = |s: &Segment| {
            s.start <= address && address as u64 + WINDOW <= s.end as u64 && (address - s.start) as u64 % ALIGN == 0
        };
        let i = match self.segments[self.open_from..].iter().rposition(fits) {
            Some(i) => i + self.open_from,
            None => {
                let Some((range, gpu, data)) = pool.take(WINDOW + SLACK) else {
                    STATS[FULL].fetch_add(1, Relaxed);
                    return None;
                };
                self.pool.get_or_insert_with(|| pool.clone());
                STATS[SEGMENTS].fetch_add(1, Relaxed);
                self.segments.push(Segment {
                    range,
                    start: address,
                    end: address + range.len as usize,
                    gpu,
                    data,
                    covered: Vec::new(),
                });
                self.segments.len() - 1
            }
        };
        let segment = &mut self.segments[i];
        let copy = pool.copy;
        for (from, to) in gaps(&segment.covered, address, end) {
            // SAFETY: inside the segment's range of its chunk.
            let dst = To(unsafe { segment.data.add(from - segment.start) });
            push(
                from,
                to - from,
                Box::new(move || {
                    let dst = &dst;
                    copy(dst.0, from as *const u8, to - from);
                    STATS[FILLED].fetch_add((to - from) as u64, Relaxed);
                }),
            );
            STATS[STEPS].fetch_add(1, Relaxed);
        }
        cover(&mut segment.covered, address, end);
        STATS[BINDS].fetch_add(1, Relaxed);
        Some(segment.gpu + (address - segment.start) as u64)
    }

    /// The list wrote title memory at this step: later views take new
    /// segments, filled after it.
    pub(super) fn title_written(&mut self) {
        self.open_from = self.segments.len();
    }

    /// The list goes to the card in the submission whose fence is `fence`.
    fn submitted(&mut self, fence: u64) {
        self.fence = self.fence.max(fence);
    }
}

impl Drop for ListGens {
    fn drop(&mut self) {
        let Some(pool) = self.pool.take() else {
            return;
        };
        // (Rule 4: without a fence noted the list never ran; the next
        // submission after the latest one prepared is the safety net.)
        let fence = if self.fence != 0 { self.fence } else { pool.prepared.load(Relaxed) + 1 };
        pool.retire(self.segments.drain(..).map(|s| s.range), fence);
    }
}

/// The parts of `[from, to)` that `covered` (sorted, apart) leaves out.
fn gaps(covered: &[(usize, usize)], from: usize, to: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut at = from;
    for &(a, b) in covered {
        if b <= at {
            continue;
        }
        if a >= to {
            break;
        }
        if a > at {
            out.push((at, a));
        }
        at = at.max(b);
        if at >= to {
            break;
        }
    }
    if at < to {
        out.push((at, to));
    }
    out
}

/// `[from, to)` joined into `covered` (sorted, apart).
fn cover(covered: &mut Vec<(usize, usize)>, from: usize, to: usize) {
    let i = covered.partition_point(|&(_, b)| b < from);
    let mut j = i;
    let (mut a, mut b) = (from, to);
    while j < covered.len() && covered[j].0 <= b {
        a = a.min(covered[j].0);
        b = b.max(covered[j].1);
        j += 1;
    }
    covered.splice(i..j, [(a, b)]);
}

impl HostList {
    /// `draw.rs` `root_view`, for a root constant view of title `[address,
    /// address + len)` read through host copy `shadow`: the card address of
    /// a generation of this list's recording if the view is of the class
    /// ([`self`]) and the pool has room; `None` for the existing path.
    pub(crate) fn bar_constants(&self, shadow: &crate::shadow::Shadow, address: u64, len: u64) -> Option<u64> {
        if !on() {
            return None;
        }
        if shadow.in_place() {
            STATS[IN_PLACE].fetch_add(1, Relaxed);
            return None;
        }
        if !crate::shadow::inside_gpu_readonly(address, len) {
            STATS[NOT_READONLY].fetch_add(1, Relaxed);
            return None;
        }
        let pool = pool()?;
        let mut deferred = self.deferred();
        let Deferred { copies, bar_gens, .. } = &mut *deferred;
        bar_gens.bind(pool, address as usize, len as usize, |from, n, work| copies.push(Step::Host(work, (from, from + n))))
    }
}

/// `Host::submit`: `runs` go to the card in the submission whose signal sets
/// the drawing queue's fence to `fence` (rule 2). Under the submission lock,
/// before the lists' steps run and before any of them is sent.
pub(super) fn submitting(runs: &[&HostList], fence: u64) {
    if !on() {
        return;
    }
    if let Some(pool) = pool() {
        pool.prepared.fetch_max(fence, Relaxed);
    }
    for list in runs {
        let mut deferred = list.deferred();
        if deferred.bar_gens.pool.is_some() {
            deferred.bar_gens.submitted(fence);
        }
    }
}

/// The frame-rate line's part (`frames` since the last).
pub(super) fn line(frames: f64) {
    if !on() {
        return;
    }
    let take = |i: usize| STATS[i].swap(0, Relaxed) as f64 / frames;
    let mb = |b: u64| b as f64 / (1 << 20) as f64;
    let totals = pool().map(|p| p.totals()).unwrap_or_default();
    let (binds, segments, filled, steps) = (take(BINDS), take(SEGMENTS), take(FILLED) / 1e6, take(STEPS));
    let (not_readonly, in_place, full) = (take(NOT_READONLY), take(IN_PLACE), take(FULL));
    let (refused, late, reclaimed) = (STATS[REFUSED].swap(0, Relaxed), STATS[LATE].swap(0, Relaxed), STATS[RECLAIMED].swap(0, Relaxed));
    tracing::info!(
        "BAR generations (VICTORY_BAR_GENERATIONS=1, root constant views in GPU-read-only memory): pool {:.0} MB reserved of {:.0} MB \
         ({} chunks), {:.1} MB live (peak {:.1} MB), {:.1} MB of it waiting for the card; per frame: {binds:.0} views on generations \
         in {segments:.0} new segments, {filled:.2} MB filled in {steps:.0} steps; left on the existing path per frame: \
         {not_readonly:.0} not all GPU-read-only, {in_place:.0} in place, {full:.1} with the pool full; since the last line: \
         {refused} chunks refused (budget or device), {late} ranges let go of while their submission could run, {reclaimed} taken back",
        mb(totals.reserved),
        mb(totals.cap),
        totals.chunks,
        mb(totals.live),
        mb(totals.peak),
        mb(totals.draining),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

    /// A D3D12 object a test pool's closures hold (free-threaded).
    struct Shared<T>(T);
    // SAFETY: D3D12 devices and fences are free-threaded.
    unsafe impl<T> Send for Shared<T> {}
    // SAFETY: as above.
    unsafe impl<T> Sync for Shared<T> {}

    /// A mapped buffer of `size` bytes on `device`.
    fn mapped_buffer(device: &ID3D12Device, size: u64, heap: D3D12_HEAP_PROPERTIES, state: D3D12_RESOURCE_STATES, uav: bool) -> (ID3D12Resource, *mut u8) {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: if uav { D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS } else { D3D12_RESOURCE_FLAG_NONE },
            ..Default::default()
        };
        let mut made: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain creation and mapping of a CPU-visible buffer.
        unsafe {
            device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut made).unwrap();
            let made = made.unwrap();
            made.Map(0, None, Some(&mut data)).unwrap();
            (made, data.cast())
        }
    }

    /// The pool's memory as the game's: GPU upload heaps where the adapter
    /// has them, else upload memory (the same for what the tests check).
    fn pool_buffer(device: &ID3D12Device, upload_heaps: bool, size: u64) -> (ID3D12Resource, *mut u8) {
        if upload_heaps {
            let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_GPU_UPLOAD, ..Default::default() };
            mapped_buffer(device, size, heap, D3D12_RESOURCE_STATE_COMMON, false)
        } else {
            let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() };
            mapped_buffer(device, size, heap, D3D12_RESOURCE_STATE_GENERIC_READ, false)
        }
    }

    /// The fence a test pool sees, and the budget it took.
    struct Rig {
        completed: Arc<AtomicU64>,
        room: Arc<AtomicU64>,
    }

    /// A pool of CPU memory (`chunks` of `chunk` bytes at most): the
    /// bookkeeping and the fills, without a card.
    fn cpu_pool(chunk: u64, chunks: u64) -> (Arc<Pool>, Rig) {
        let completed = Arc::new(AtomicU64::new(0));
        let room = Arc::new(AtomicU64::new(0));
        let (c, r) = (completed.clone(), room.clone());
        let pool = Pool::new(
            chunk,
            chunk * chunks,
            Box::new(|size| {
                let mut owned = vec![0xeeu8; size as usize].into_boxed_slice();
                let data = owned.as_mut_ptr();
                Some(Chunk { _buffer: None, data, gpu: data as u64, _owned: Some(owned) })
            }),
            Box::new(move |size, take| {
                if take {
                    r.fetch_add(size, Relaxed);
                } else {
                    r.fetch_sub(size, Relaxed);
                }
                true
            }),
            Box::new(move || c.load(Relaxed)),
            // SAFETY (tests): the source is the tests' own memory.
            |dst, src, len| unsafe { std::ptr::copy_nonoverlapping(src, dst, len) },
        );
        (Arc::new(pool), Rig { completed, room })
    }

    /// A list's steps as pushed: (title address, bytes, fill), with the
    /// steps of the existing path among them as `None`.
    type Steps = Vec<(usize, usize, Option<Box<dyn Fn() + Send>>)>;

    fn bind(gens: &mut ListGens, pool: &Arc<Pool>, steps: &mut Steps, address: usize, len: usize) -> Option<u64> {
        let gpu = gens.bind(pool, address, len, |from, n, work| steps.push((from, n, Some(work))));
        if gpu.is_none() {
            // The existing path's refresh, at the same place.
            steps.push((address, len, None));
        }
        gpu
    }

    /// The list's submission: its steps in their order.
    fn run(steps: &Steps) {
        for (_, _, work) in steps {
            if let Some(work) = work {
                work();
            }
        }
    }

    /// What a generation holds (the test pools' card address is the mapping).
    fn held(gpu: u64, len: usize) -> Vec<u8> {
        // SAFETY (tests): a CPU pool's chunk, alive.
        unsafe { std::slice::from_raw_parts(gpu as *const u8, len) }.to_vec()
    }

    fn title(len: usize, seed: u8) -> Vec<u8> {
        (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
    }

    #[test]
    fn ranges_are_aligned_apart_and_join_when_given_back() {
        let mut core = Core::new(4096, 8192);
        let a = core.take(100, 0, |_| true).unwrap();
        let b = core.take(300, 0, |_| true).unwrap();
        assert_eq!((a.at, a.len), (0, 256));
        assert_eq!((b.at, b.len), (256, 512));
        let c = core.take(4096, 0, |_| true).unwrap();
        assert_eq!(c.chunk, 1, "a second chunk for what the first cannot hold");
        assert!(core.take(4096, 0, |_| true).is_none(), "the cap holds");
        assert!(core.take(8192, 0, |_| true).is_none(), "no range is longer than a chunk");
        core.give(a);
        core.give(b);
        core.give(c);
        assert_eq!(core.free, vec![vec![(0, 4096)], vec![(0, 4096)]]);
        assert_eq!((core.live, core.peak), (0, 4096 + 768));
    }

    #[test]
    fn a_growth_refused_is_no_range() {
        let mut core = Core::new(4096, 8192);
        assert!(core.take(256, 0, |_| false).is_none());
        assert_eq!(core.reserved(), 0);
    }

    /// The plan's exit check: lists record reads of the same title bytes
    /// before either is submitted; the CPU writes version B between the two
    /// submissions; each reads its own version, whatever the order of
    /// recording.
    #[test]
    fn each_submission_reads_the_version_of_its_own_steps_out_of_order() {
        let (pool, _rig) = cpu_pool(1 << 20, 1);
        let mut memory = title(4096, 1);
        let a_version = memory[..1024].to_vec();
        let at = memory.as_ptr() as usize;
        let (mut first, mut second) = (ListGens::default(), ListGens::default());
        let (mut first_steps, mut second_steps) = (Steps::new(), Steps::new());
        // Recorded the other way round from how they are submitted.
        let b = bind(&mut second, &pool, &mut second_steps, at, 1024).unwrap();
        let a = bind(&mut first, &pool, &mut first_steps, at, 1024).unwrap();
        assert_ne!(a, b, "each recording has its own generation");
        run(&first_steps);
        first.submitted(1);
        memory[..1024].copy_from_slice(&title(1024, 99));
        run(&second_steps);
        second.submitted(2);
        assert_eq!(held(a, 1024), a_version, "the first submission keeps version A");
        assert_eq!(held(b, 1024), memory[..1024], "the second reads version B");
    }

    /// Views of a list in one segment fill only what no earlier fill did; a
    /// step that writes title memory starts a new segment, filled after it.
    #[test]
    fn a_segment_fills_each_byte_once_until_the_list_writes_title_memory() {
        let (pool, _rig) = cpu_pool(1 << 20, 1);
        let mut memory = title(256 << 10, 3);
        let at = (memory.as_ptr() as usize).next_multiple_of(256);
        let mut gens = ListGens::default();
        let mut steps = Steps::new();
        let a = bind(&mut gens, &pool, &mut steps, at, 64 << 10).unwrap();
        let b = bind(&mut gens, &pool, &mut steps, at + 512, 64 << 10).unwrap();
        assert_eq!(b, a + 512, "the next view of the ring in the same segment");
        assert_eq!(steps.iter().map(|s| (s.0 - at, s.1)).collect::<Vec<_>>(), [(0, 64 << 10), (64 << 10, 512)]);
        assert_eq!(bind(&mut gens, &pool, &mut steps, at + 256, 1024), Some(a + 256), "already filled: no step");
        assert_eq!(steps.len(), 2);
        // Off the 256-byte phase or past the segment: another segment.
        let far = bind(&mut gens, &pool, &mut steps, at + (100 << 10), 64 << 10).unwrap();
        assert_ne!(far, a + (100 << 10));
        gens.title_written();
        let again = bind(&mut gens, &pool, &mut steps, at, 1024).unwrap();
        assert_ne!(again, a, "after a title write a view takes a new segment");
        let offset = at - memory.as_ptr() as usize;
        memory[offset..offset + 1024].copy_from_slice(&title(1024, 77));
        run(&steps);
        assert_eq!(held(again, 1024), memory[offset..offset + 1024]);
    }

    /// Pool exhaustion: the view stays on the existing path, at its place
    /// among the steps, and nothing waits; once the list holding the room
    /// has run and gone, binds get it again.
    #[test]
    fn a_full_pool_leaves_views_on_the_existing_path_in_order_and_never_waits() {
        // One chunk: one segment.
        let (pool, rig) = cpu_pool(WINDOW + SLACK, 1);
        let memory = title(64 << 10, 5);
        let at = memory.as_ptr() as usize;
        let (mut holder, mut other) = (ListGens::default(), ListGens::default());
        let (mut held_steps, mut steps) = (Steps::new(), Steps::new());
        assert!(bind(&mut holder, &pool, &mut held_steps, at, 4096).is_some());
        assert!(bind(&mut other, &pool, &mut steps, at, 256).is_none());
        assert!(bind(&mut other, &pool, &mut steps, at + 256, 256).is_none());
        let kinds: Vec<(usize, bool)> = steps.iter().map(|s| (s.0 - at, s.2.is_some())).collect();
        assert_eq!(kinds, [(0, false), (256, false)], "the existing path's steps, in the order of the binds");
        holder.submitted(1);
        drop(holder);
        assert!(bind(&mut other, &pool, &mut steps, at, 256).is_none(), "its submission has not run: still taken");
        rig.completed.store(1, Relaxed);
        assert!(bind(&mut other, &pool, &mut steps, at, 256).is_some(), "taken back without a wait");
        drop(other);
        let totals = pool.totals();
        assert_eq!((totals.live, totals.draining), (0, 0), "the unsubmitted list's range is back by the next fence");
        assert_eq!(rig.room.load(Relaxed), totals.reserved);
    }

    /// A list reset before its submission gives its range back, by the
    /// fence of the next submission after the latest one prepared.
    #[test]
    fn a_list_reset_before_submission_gives_its_range_back() {
        let (pool, rig) = cpu_pool(1 << 20, 1);
        let memory = title(4096, 7);
        let mut gens = ListGens::default();
        let mut steps = Steps::new();
        pool.prepared.store(5, Relaxed);
        rig.completed.store(5, Relaxed);
        bind(&mut gens, &pool, &mut steps, memory.as_ptr() as usize, 4096).unwrap();
        drop(steps);
        drop(gens);
        assert_eq!(pool.totals().draining, WINDOW + SLACK, "the safety net: one more submission");
        rig.completed.store(6, Relaxed);
        assert_eq!(pool.totals().live, 0);
    }

    /// The title frees or remaps its memory, and the list is let go of,
    /// while the generation's submission runs: the generation keeps its
    /// bytes and its range until the fence, and binds meanwhile get others.
    #[test]
    fn a_generation_in_flight_keeps_its_bytes_and_range_through_a_free() {
        let (pool, rig) = cpu_pool(1 << 20, 1);
        let mut memory = title(4096, 9);
        let want = memory.clone();
        let mut gens = ListGens::default();
        let mut steps = Steps::new();
        let gpu = bind(&mut gens, &pool, &mut steps, memory.as_ptr() as usize, 4096).unwrap();
        run(&steps);
        gens.submitted(3);
        rig.completed.store(2, Relaxed);
        memory.fill(0);
        drop(memory);
        drop(steps);
        drop(gens);
        let mut others = Vec::new();
        let other_memory = title(4096, 11);
        for _ in 0..6 {
            let mut g = ListGens::default();
            let mut s = Steps::new();
            if let Some(other) = bind(&mut g, &pool, &mut s, other_memory.as_ptr() as usize, 4096) {
                let len = WINDOW + SLACK;
                assert!(other + len <= gpu || gpu + len <= other, "no bind takes the range in flight");
            }
            others.push(g);
        }
        assert_eq!(held(gpu, 4096), want, "the generation keeps what its submission reads");
        drop(others);
        rig.completed.store(3, Relaxed);
        let totals = pool.totals();
        assert_eq!((totals.live, totals.draining), (0, 0));
    }

    /// After every list has run and gone, nothing is live or draining, the
    /// free ranges are whole chunks, and the budget taken is the reserve.
    #[test]
    fn the_counters_reconcile_after_retirement() {
        let (pool, rig) = cpu_pool(1 << 20, 4);
        let memory = title(1 << 20, 13);
        let base = (memory.as_ptr() as usize).next_multiple_of(256);
        let mut lists: Vec<(ListGens, u64)> = Vec::new();
        let mut seed = 0x9e37_79b9_u64;
        for fence in 1..200u64 {
            let mut gens = ListGens::default();
            let mut steps = Steps::new();
            for _ in 0..(fence % 7) {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let at = base + (seed as usize % (512 << 10)) / 256 * 256;
                bind(&mut gens, &pool, &mut steps, at, 64 << 10);
                if seed % 5 == 0 {
                    gens.title_written();
                }
            }
            run(&steps);
            if seed % 3 != 0 {
                gens.submitted(fence);
            }
            pool.prepared.store(fence, Relaxed);
            lists.push((gens, fence));
            // The card runs a few submissions behind; lists go when theirs ran.
            rig.completed.store(fence.saturating_sub(3), Relaxed);
            lists.retain(|(_, f)| *f + 5 > fence);
        }
        drop(lists);
        rig.completed.store(u64::MAX, Relaxed);
        let totals = pool.totals();
        assert_eq!((totals.live, totals.draining), (0, 0));
        assert!(totals.peak > 0 && totals.peak <= totals.reserved);
        let inner = pool.inner.lock().unwrap();
        assert!(inner.0.free.iter().all(|r| *r == [(0, inner.0.chunk)]), "every chunk is whole again");
        drop(inner);
        assert_eq!(rig.room.load(Relaxed), totals.reserved, "the budget taken is what is reserved");
        drop(pool);
        assert_eq!(rig.room.load(Relaxed), 0, "and given back with the pool");
    }

    #[test]
    fn gaps_and_cover_keep_ranges_apart() {
        let mut c = Vec::new();
        cover(&mut c, 10, 20);
        cover(&mut c, 30, 40);
        assert_eq!(gaps(&c, 0, 50), [(0, 10), (20, 30), (40, 50)]);
        assert_eq!(gaps(&c, 12, 18), []);
        cover(&mut c, 15, 35);
        assert_eq!(c, [(10, 40)]);
        cover(&mut c, 40, 41);
        assert_eq!(c, [(10, 41)]);
    }

    /// The evidence: the whole window in one GPU-read-only region.
    #[test]
    fn only_a_window_all_in_gpu_read_only_memory_is_of_the_class() {
        // (Far from anything other tests note.)
        let at = 0x7e00_0000_0000usize;
        crate::shadow::title_memory_gpu_readonly(at, 1 << 20);
        assert!(crate::shadow::inside_gpu_readonly(at as u64, 64 << 10));
        assert!(crate::shadow::inside_gpu_readonly((at + (1 << 20) - 256) as u64, 256));
        assert!(!crate::shadow::inside_gpu_readonly((at + (1 << 20) - 256) as u64, 512), "a window that runs out");
        assert!(!crate::shadow::inside_gpu_readonly((at - 256) as u64, 512), "a window that starts before");
        crate::shadow::title_memory_gpu_writable(at + 4096, 4096);
        assert!(!crate::shadow::inside_gpu_readonly(at as u64, 64 << 10), "made writable in the middle");
        assert!(crate::shadow::inside_gpu_readonly(at as u64, 4096));
        crate::shadow::title_memory_gpu_writable(at, 1 << 20);
        assert!(!crate::shadow::inside_gpu_readonly(at as u64, 256));
    }

    /// On the software adapter: two lists read a root constant view of the
    /// same title bytes, both recorded before either is sent; the first
    /// waits on the card for a gate the CPU opens only after it wrote
    /// version B and the second submission was filled and sent. Each reads
    /// its own version, while a control list reading one buffer refreshed in
    /// place (as the existing path does) reads B. Meanwhile the title
    /// frees its bytes and the first list is let go of: its range is not
    /// taken until its fence, and the counters come back to zero.
    #[test]
    fn warp_each_submission_reads_its_own_generation_and_in_place_does_not() {
        use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
        use windows::core::Interface;
        let _turn = crate::indirect::tests::warp_turn();
        let Some(device) = crate::inplace::tests::warp() else { return };
        const SOURCE: &str = "#define RS \"CBV(b0), UAV(u0)\"\n\
            cbuffer C : register(b0) { uint4 v[4]; };\n\
            RWByteAddressBuffer o : register(u0);\n\
            [RootSignature(RS)] [numthreads(1, 1, 1)] void main() {\n\
                for (uint i = 0; i < 4; i++) o.Store4(i * 16, v[i]);\n\
            }\n";
        let code = crate::host::compile(SOURCE, windows::core::s!("main"), windows::core::s!("cs_5_1")).expect("the reader compiles");
        // SAFETY (the whole test): objects of this device, waited for before
        // they go; mappings of buffers alive to the end.
        unsafe {
            let root: ID3D12RootSignature = device.CreateRootSignature(0, &code).unwrap();
            let pso: ID3D12PipelineState = device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                    ..Default::default()
                })
                .unwrap();
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS16::default();
            let upload_heaps = device
                .CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS16, (&raw mut options).cast(), size_of_val(&options) as u32)
                .is_ok()
                && options.GPUUploadHeapSupported.as_bool();            let done: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let gate: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let room = Arc::new(AtomicU64::new(0));
            let r = room.clone();
            let fence = Shared(done.clone());
            let maker = Shared(device.clone());
            let pool = Arc::new(Pool::new(
                256 << 10,
                1 << 20,
                Box::new(move |size| {
                    let (b, data) = pool_buffer(&maker.0, upload_heaps, size);
                    let gpu = b.GetGPUVirtualAddress();
                    Some(Chunk { _buffer: Some(b), data, gpu, _owned: None })
                }),
                Box::new(move |size, take| {
                    if take {
                        r.fetch_add(size, Relaxed);
                    } else {
                        r.fetch_sub(size, Relaxed);
                    }
                    true
                }),
                Box::new(move || fence.0.GetCompletedValue()),
                |dst, src, len| std::ptr::copy_nonoverlapping(src, dst, len),
            ));
            let custom = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                ..Default::default()
            };
            let (out, out_data) = mapped_buffer(&device, 4096, custom, D3D12_RESOURCE_STATE_COMMON, true);
            let out_gpu = out.GetGPUVirtualAddress();
            // The existing path's one host copy, refreshed in place.
            let (in_place, in_place_data) = pool_buffer(&device, upload_heaps, 256);
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                .unwrap();
            let record = |cbv: u64, at: u64| {
                let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
                let list: ID3D12GraphicsCommandList =
                    device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, &pso).unwrap();
                list.SetComputeRootSignature(&root);
                list.SetComputeRootConstantBufferView(0, cbv);
                list.SetComputeRootUnorderedAccessView(1, out_gpu + at);
                list.Dispatch(1, 1, 1);
                list.Close().unwrap();
                (allocator, list.cast::<ID3D12CommandList>().unwrap())
            };
            let mut memory = title(4096, 21);
            let a_version = memory[..64].to_vec();
            let at = memory.as_ptr() as usize;
            let (mut first, mut second) = (ListGens::default(), ListGens::default());
            let (mut first_steps, mut second_steps) = (Steps::new(), Steps::new());
            let b_gpu = bind(&mut second, &pool, &mut second_steps, at, 64).unwrap();
            let a_gpu = bind(&mut first, &pool, &mut first_steps, at, 64).unwrap();
            let (_a_alloc, a_list) = record(a_gpu, 0);
            let (_b_alloc, b_list) = record(b_gpu, 256);
            let (_c_alloc, c_list) = record(in_place.GetGPUVirtualAddress(), 512);
            // The first submission: its steps, then the lists behind the gate.
            run(&first_steps);
            std::ptr::copy_nonoverlapping(memory.as_ptr(), in_place_data, 64);
            queue.Wait(&gate, 1).unwrap();
            queue.ExecuteCommandLists(&[Some(a_list), Some(c_list)]);
            queue.Signal(&done, 1).unwrap();
            first.submitted(1);
            // Version B, and the second submission prepared meanwhile.
            memory[..64].copy_from_slice(&title(64, 200));
            let b_version = memory[..64].to_vec();
            run(&second_steps);
            std::ptr::copy_nonoverlapping(memory.as_ptr(), in_place_data, 64);
            queue.ExecuteCommandLists(&[Some(b_list)]);
            queue.Signal(&done, 2).unwrap();
            second.submitted(2);
            // The title lets its bytes go and the first list goes, while
            // its submission waits on the card.
            memory.fill(0);
            drop(first_steps);
            drop(first);
            assert_eq!(done.GetCompletedValue(), 0, "the gate holds the card");
            let mut others = Vec::new();
            for _ in 0..4 {
                let mut g = ListGens::default();
                let mut s = Steps::new();
                if let Some(other) = bind(&mut g, &pool, &mut s, at + 1024, 64) {
                    let len = WINDOW + SLACK;
                    assert!(other + len <= a_gpu || a_gpu + len <= other, "nothing takes the range in flight");
                }
                others.push(g);
            }
            gate.Signal(1).unwrap();
            let event = CreateEventW(None, false, false, None).unwrap();
            done.SetEventOnCompletion(2, event).unwrap();
            WaitForSingleObject(event, INFINITE);
            let read = |at: usize| std::slice::from_raw_parts(out_data.add(at), 64).to_vec();
            assert_eq!(read(0), a_version, "the first submission read version A");
            assert_eq!(read(256), b_version, "the second read version B");
            assert_eq!(read(512), b_version, "in place, the first submission's reader saw B: the race this closes");
            drop(others);
            drop(second_steps);
            drop(second);
            let totals = pool.totals();
            assert_eq!((totals.live, totals.draining), (0, 0));
            assert_eq!(room.load(Relaxed), totals.reserved);
            drop(pool);
            assert_eq!(room.load(Relaxed), 0);
            let _ = windows::Win32::Foundation::CloseHandle(event);
        }
    }
}
