//! Refreshes of host copies in the card's memory moved by the card itself,
//! out of title memory (`VICTORY_DMA_REFRESH=1`; off by default).
//!
//! What a refresh did: the pages of title memory written since their last
//! copy were copied by the CPU into the copy's CPU side (upload memory),
//! taken out of it again into memory of the submission's own
//! (`VICTORY_SEND_OWN`), and copied by the card from there into the card
//! side before the submission's lists. In run D (logs\20261127-015019) that
//! was the submitting thread's biggest part: refreshes 23.5 ms a frame
//! (median), bytes-bound at ~0.3 ms per MB, of which ~46 MB a frame went to
//! copies in the card's memory, plus 4.7 ms taking the sends out of the CPU
//! sides.
//!
//! With the switch, a run of such a refresh (the same runs, decided the same
//! way and at the same place: `Shadow::copy_stale`) is not copied on the CPU
//! if the title memory is one stretch of a section of physical pages
//! (`crate::inplace::cover`). A view of ours of that part of the section is
//! opened as a host heap (`OpenExistingHeapFromAddress1`, as renderer port
//! #1 does: on our view, so the title's own views stay free to be guarded,
//! unmapped and mapped elsewhere), a buffer is placed over it, and the card
//! copies the run from there into the card side, in a list of ours run on
//! the drawing queue right behind the list that sends what the CPU sides
//! changed (`Host::card_before`). The CPU records a copy command per run.
//!
//! What is left to the CPU, as before (and counted on the line, by why):
//! copies in the PC's memory, copies whose CPU side is compared with title
//! memory or the card (shader writes ever declared for them, a "before" twin,
//! only changed words going up), memory that is not one stretch of a section
//! (private memory, scattered views), pages not committed, refusals of the
//! host, more than [`most`] MB of title memory opened, and runs shorter than
//! [`min_bytes`]. Also everything while a diagnostic compares CPU sides with
//! title memory (`VICTORY_UPCOPY_CHECK`, `VICTORY_REFRESH_CHECK`) or the 32:9
//! patch rewrites sends (`VICTORY_ASPECT`).
//!
//! What it assumes:
//!
//! - The card copies title memory when it reaches the list, not when the
//!   submission was prepared: later than the CPU's copy was. What the title's
//!   CPU writes between is what the console's card would read as well (the
//!   title is told of the submission only when the card has run it, so it
//!   does not write what the card still reads). The write watch's asking was
//!   before both, so a write in between is copied again next time.
//! - Our own CPU writes to title memory while preparing later submissions
//!   (title buffer copies done on the CPU, copies at their place,
//!   `CopyMemoryToMemoryX`) must not reach a copy the card has not run yet:
//!   [`before_title_write`] takes runs of the submission being prepared back
//!   to the CPU, and waits for the card to pass the lists of submissions
//!   already sent whose runs it overlaps (counted on the line).
//! - The CPU side of such a copy no longer holds what the card side holds
//!   where the card copied. Nothing reads it there while the copy is never
//!   written by shaders and never compared; the moment that changes (shader
//!   writes declared, a "before" twin made, only changed words going up) the
//!   runs the card copied are taken into the CPU side again and sent up
//!   ([`Shadow::dma_resync`]), and the copy is refreshed on the CPU from then
//!   on.
//!
//! shortcut: opening a heap on memory locks its pages into the PC's memory
//! while it stands (the regions are never let go but with their section);
//! [`most`] bounds it. Regions are cut on [`CHUNK`] of the section, so pages
//! the title never touched beside a copy may be locked too.
//!
//! shortcut: a run whose title memory the title maps other pages at after
//! it was recorded is still copied out of the old pages (the section's); the
//! remapping notes the range changed, and the next refresh copies it again.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows_sys::Win32::System::Memory as mem;

use crate::shadow::Shadow;

const K64: u64 = 64 << 10;

/// The size and alignment, in the section, of the regions opened when a
/// run's pages allow it; else the run's own 64 KiB pages are opened.
const CHUNK: u64 = 2 << 20;

/// How long a region the host refused stays refused before it is asked for
/// again (pages may be committed meanwhile).
const RETRY_MS: u64 = 10_000;

/// How long a CPU write of ours waits for the card to pass a copy of the
/// same bytes before it goes on all the same (and says so).
const WAIT_MS: u32 = 2_000;

/// Whether refreshes of copies in the card's memory are moved by the card
/// (`VICTORY_DMA_REFRESH=1`). Read once; off with the diagnostics that
/// compare CPU sides with title memory, with the 32:9 patch, and without
/// copies in the card's memory.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        if !std::env::var("VICTORY_DMA_REFRESH").is_ok_and(|v| v.trim() == "1") {
            return false;
        }
        let refresh_check = std::env::var_os("VICTORY_REFRESH_CHECK").is_some_and(|v| v == "1");
        let left_out = if !crate::shadow::cards() {
            Some("VICTORY_CARD_BUFFERS=0: no copies in the card's memory")
        } else if crate::host::upcheck::on() {
            Some("VICTORY_UPCOPY_CHECK=1 compares the CPU sides")
        } else if refresh_check {
            Some("VICTORY_REFRESH_CHECK=1 compares the CPU sides")
        } else if crate::aspect::target().is_some() {
            Some("VICTORY_ASPECT rewrites what goes up")
        } else {
            None
        };
        match left_out {
            Some(why) => {
                tracing::warn!(why, "VICTORY_DMA_REFRESH=1 is off");
                false
            }
            None => {
                tracing::info!(
                    min_kb = min_bytes() >> 10,
                    most_mb = most() >> 20,
                    "refreshes of copies in the card's memory are copied by the card out of title memory where it is a stretch of a \
                     section (VICTORY_DMA_REFRESH=1)"
                );
                true
            }
        }
    })
}

/// The shortest run the card copies (`VICTORY_DMA_REFRESH_MIN_KB`, 4):
/// shorter ones are few bytes, cheap on the CPU, and a copy command each on
/// the card.
pub(crate) fn min_bytes() -> usize {
    static MIN: OnceLock<usize> = OnceLock::new();
    *MIN.get_or_init(|| std::env::var("VICTORY_DMA_REFRESH_MIN_KB").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(4) << 10)
}

/// The most title memory opened as regions at once, in bytes
/// (`VICTORY_DMA_REFRESH_MB`, 768): their pages are locked into the PC's
/// memory.
fn most() -> u64 {
    static MOST: OnceLock<u64> = OnceLock::new();
    *MOST.get_or_init(|| std::env::var("VICTORY_DMA_REFRESH_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(768) << 20)
}

/// Why a run is left to the CPU.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum Why {
    /// Shaders write the copy, or the card compares it (a "before" twin).
    Written,
    /// The copy is in the PC's memory, or the CPU maps its card side.
    PcMemory,
    /// Only the words that changed go up (compared with the CPU side).
    Changes,
    /// Not one stretch of a section: private memory, or scattered views.
    NoRun,
    /// Pages of the region are not committed.
    Uncommitted,
    /// The host refused the view, the heap or the buffer.
    Host,
    /// Over [`most`].
    Cap,
    /// Shorter than [`min_bytes`].
    Small,
}

const WHYS: usize = 8;

/// Since the last line: bytes left to the CPU, by [`Why`].
static REFUSED: [AtomicU64; WHYS] = [const { AtomicU64::new(0) }; WHYS];

/// Since the last line: bytes the card copied, copies, lists; bytes taken
/// back to the CPU before a write of ours and how many runs; bytes taken
/// into CPU sides when a copy began to be written and how many copies;
/// waits for the card before a CPU write of ours and their microseconds.
static STATS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

/// Regions open and their bytes; since the start: opened, refused, waits
/// that timed out.
static REGIONS_NOW: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static TOTALS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// A run left to the CPU.
pub(crate) fn refused(why: Why, bytes: usize) {
    REFUSED[why as usize].fetch_add(bytes as u64, Ordering::Relaxed);
}

/// What a copy in the card's memory keeps of this ([`Shadow`]'s field).
#[derive(Default)]
pub(crate) struct Side {
    /// Offsets of the copy the card copied into its card side, which its
    /// CPU side may not hold (joined, in order).
    pub(crate) stale: Mutex<Vec<(usize, usize)>>,
    /// The copy is refreshed on the CPU from now on.
    pub(crate) off: AtomicBool,
    /// `stale` may hold something.
    pub(crate) any: AtomicBool,
}

/// Part of a section opened as a host heap through a view of ours, and one
/// buffer placed over all of it.
pub(crate) struct Region {
    /// Offsets in the section (the map's key says which).
    start: u64,
    end: u64,
    buffer: Option<ID3D12Resource>,
    heap: Option<ID3D12Heap>,
    /// Our view's address.
    view: usize,
}

// SAFETY: D3D12 objects are free-threaded; the view is ours and nothing
// writes through it.
unsafe impl Send for Region {}
// SAFETY: as above.
unsafe impl Sync for Region {}

impl Region {
    fn buffer(&self) -> &ID3D12Resource {
        self.buffer.as_ref().expect("a region's buffer lives as long as the region")
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        // The buffer, then the heap, then the pages they were opened on.
        self.buffer.take();
        self.heap.take();
        // SAFETY: our own view; the heap on it is gone.
        unsafe { mem::UnmapViewOfFile(mem::MEMORY_MAPPED_VIEW_ADDRESS { Value: self.view as *mut _ }) };
        REGIONS_NOW[0].fetch_sub(1, Ordering::Relaxed);
        REGIONS_NOW[1].fetch_sub(self.end - self.start, Ordering::Relaxed);
    }
}

struct Regions {
    /// By (section, start).
    by: BTreeMap<(usize, u64), Arc<Region>>,
    /// Regions refused, by (section, start, end): when, and why.
    refused: BTreeMap<(usize, u64, u64), (u64, Why)>,
    /// How many times [`section_gone`] ran: a region opened across one is
    /// not kept (its handle's number may name another section by then).
    gone: u64,
}

static REGIONS: Mutex<Regions> = Mutex::new(Regions { by: BTreeMap::new(), refused: BTreeMap::new(), gone: 0 });

fn regions() -> std::sync::MutexGuard<'static, Regions> {
    REGIONS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The region of `section` that holds offsets `[from, to)`, if one is open.
fn find(section: usize, from: u64, to: u64) -> Option<Arc<Region>> {
    let r = regions();
    // (Regions on the grid hold the most; a few cut to a copy's pages may
    // overlap them.)
    r.by.range((section, 0)..=(section, from)).rev().take(16).find(|(_, g)| g.end >= to).map(|(_, g)| g.clone())
}

/// The region and the offset in its buffer of title memory `[at, at + len)`,
/// opened on `device` if none holds it yet.
fn source(device: &ID3D12Device, at: usize, len: usize) -> Result<(Arc<Region>, u64), Why> {
    // Before the views are looked at: a section let go (and its handle's
    // number given out again) from here on keeps what is opened out of the
    // table.
    let epoch = regions().gone;
    let crate::inplace::Cover::Run(section, offset) = crate::inplace::cover(at, len) else {
        return Err(Why::NoRun);
    };
    let end = offset + len as u64;
    if let Some(region) = find(section, offset, end) {
        return Ok((region.clone(), offset - region.start));
    }
    let bytes = crate::inplace::section_bytes(section).ok_or(Why::Host)?;
    let chunked = (offset & !(CHUNK - 1), end.next_multiple_of(CHUNK).min(bytes));
    let exact = (offset & !(K64 - 1), end.next_multiple_of(K64).min(bytes));
    let mut why = Why::Host;
    for (from, to) in [chunked, exact] {
        if from > offset || to < end {
            continue;
        }
        match open(device, section, from, to, epoch) {
            Ok(region) => return Ok((region.clone(), offset - region.start)),
            Err(w) => why = w,
        }
        if chunked == exact {
            break;
        }
    }
    Err(why)
}

/// Opens offsets `[from, to)` of `section` (64 KiB aligned) as a region;
/// `epoch`: [`Regions::gone`] before the section was found in the views.
fn open(device: &ID3D12Device, section: usize, from: u64, to: u64, epoch: u64) -> Result<Arc<Region>, Why> {
    let now = crate::host::now_ms();
    if let Some(&(when, why)) = regions().refused.get(&(section, from, to))
        && now < when + RETRY_MS
    {
        return Err(why);
    }
    let bytes = to - from;
    if REGIONS_NOW[1].load(Ordering::Relaxed) + bytes > most() {
        return Err(Why::Cap);
    }
    let refuse = |why: Why, what: String| {
        let n = TOTALS[1].fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 8 || n.is_power_of_two() {
            tracing::warn!(
                section = format_args!("{section:#x}"),
                from = format_args!("{from:#x}"),
                bytes,
                refused = n,
                what,
                "DMA refresh: a region of title memory not opened, its runs are copied on the CPU"
            );
        }
        let mut r = regions();
        if r.refused.len() > 4096 {
            r.refused.clear();
        }
        r.refused.insert((section, from, to), (now, why));
        why
    };
    let Some(view) = crate::inplace::map_section(section, from, bytes as usize) else {
        return Err(refuse(Why::Host, format!("no view of the section: {}", std::io::Error::last_os_error())));
    };
    let unmap = || {
        // SAFETY: our own view, nothing opened on it.
        unsafe { mem::UnmapViewOfFile(mem::MEMORY_MAPPED_VIEW_ADDRESS { Value: view as *mut _ }) };
    };
    if !committed(view, bytes as usize) {
        unmap();
        return Err(refuse(Why::Uncommitted, "pages not committed".to_owned()));
    }
    let heap = match crate::inplace::open(device, crate::inplace::From::Part(view, bytes as usize)) {
        Ok(heap) => heap,
        Err(e) => {
            unmap();
            return Err(refuse(Why::Host, format!("no heap: {e}")));
        }
    };
    let buffer = match crate::inplace::place(device, &heap, 0, bytes) {
        Ok(buffer) => buffer,
        Err(e) => {
            drop(heap);
            unmap();
            return Err(refuse(Why::Host, format!("no buffer: {e}")));
        }
    };
    crate::host::name(&buffer, || format!("title memory of section {section:#x} +{from:#x}..{to:#x}, a source of DMA refreshes"));
    REGIONS_NOW[0].fetch_add(1, Ordering::Relaxed);
    REGIONS_NOW[1].fetch_add(bytes, Ordering::Relaxed);
    let opened = TOTALS[0].fetch_add(1, Ordering::Relaxed) + 1;
    if opened <= 16 || opened.is_power_of_two() {
        tracing::info!(
            section = format_args!("{section:#x}"),
            from = format_args!("{from:#x}"),
            bytes,
            opened,
            open_mb = REGIONS_NOW[1].load(Ordering::Relaxed) >> 20,
            "DMA refresh: a part of a section of title memory opened as a host heap through a view of ours"
        );
    }
    let region = Arc::new(Region { start: from, end: to, buffer: Some(buffer), heap: Some(heap), view });
    let mut r = regions();
    // A section went meanwhile: the view may be of the one that had the
    // handle's number before, which a table entry must not name (dropped
    // after the lock: it unmaps).
    if r.gone != epoch {
        return Err(Why::Host);
    }
    // Another thread may have opened the same meanwhile: the first stays.
    if let Some(there) = r.by.get(&(section, from))
        && there.end >= to
    {
        return Ok(there.clone());
    }
    r.by.insert((section, from), region.clone());
    Ok(region)
}

/// Whether every page of `[at, at + len)` is committed.
fn committed(at: usize, len: usize) -> bool {
    let mut here = at;
    while here < at + len {
        // SAFETY: plain data filled in by the query.
        let mut info: mem::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        if unsafe { mem::VirtualQuery(here as *const _, &mut info, size_of_val(&info)) } == 0 || info.State != mem::MEM_COMMIT {
            return false;
        }
        here = (info.BaseAddress as usize).saturating_add(info.RegionSize);
    }
    true
}

/// The runtime let go of `section`, or gave its handle's number to a new one:
/// its regions are forgotten (copies still in the air keep theirs alive).
pub(crate) fn section_gone(section: usize) {
    let gone: Vec<Arc<Region>> = {
        let mut r = regions();
        r.gone += 1;
        let keys: Vec<(usize, u64)> = r.by.range((section, 0)..=(section, u64::MAX)).map(|(k, _)| *k).collect();
        r.refused.retain(|k, _| k.0 != section);
        keys.into_iter().filter_map(|k| r.by.remove(&k)).collect()
    };
    // (Dropped outside the lock: the last one unmaps.)
    drop(gone);
}

/// A run recorded for the submission being prepared.
struct Pending {
    copy: Weak<Shadow>,
    id: u64,
    /// Offset in the copy, bytes.
    at: u64,
    len: u64,
    /// Its title address.
    title: usize,
    region: Arc<Region>,
    /// Offset in the region's buffer.
    src: u64,
}

static PENDING: Mutex<Vec<Pending>> = Mutex::new(Vec::new());
/// Whether `PENDING` may hold something.
static WAITING: AtomicBool = AtomicBool::new(false);

fn pending() -> std::sync::MutexGuard<'static, Vec<Pending>> {
    PENDING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Title memory `[from, to)` of the copy `copy` (number `id`, its title
/// memory starting at `start`) is to be copied by the card into its card
/// side before the submission being prepared runs. `Err` leaves it to the
/// CPU. The caller holds the copy's `Side::stale` lock.
pub(crate) fn queue(copy: &Weak<Shadow>, id: u64, start: usize, from: usize, to: usize) -> Result<(), Why> {
    let len = to - from;
    if len < min_bytes() {
        return Err(Why::Small);
    }
    let host = crate::host::host().ok_or(Why::Host)?;
    let (region, src) = source(&host.device, from, len)?;
    pending().push(Pending { copy: copy.clone(), id, at: (from - start) as u64, len: len as u64, title: from, region, src });
    WAITING.store(true, Ordering::Release);
    Ok(())
}

/// Whether runs wait to be recorded.
pub(crate) fn waiting() -> bool {
    WAITING.load(Ordering::Acquire)
}

/// The copy numbered `id` is refreshed on the CPU from now on: its runs not
/// recorded yet are dropped (the caller takes them into the CPU side with
/// the rest of what the card copied). Bytes dropped.
pub(crate) fn cut(id: u64) -> u64 {
    if !waiting() {
        return 0;
    }
    let mut p = pending();
    let mut bytes = 0;
    p.retain(|e| {
        let hit = e.id == id;
        if hit {
            bytes += e.len;
        }
        !hit
    });
    WAITING.store(!p.is_empty(), Ordering::Release);
    bytes
}

/// A run taken for a list.
pub(crate) struct Taken {
    pub(crate) copy: Arc<Shadow>,
    at: u64,
    len: u64,
    title: usize,
    region: Arc<Region>,
    src: u64,
}

/// The runs recorded for the submission being prepared, taken (those of
/// copies let go meanwhile are dropped: nothing reads their card side).
pub(crate) fn take() -> Vec<Taken> {
    if !waiting() {
        return Vec::new();
    }
    let mut p = pending();
    WAITING.store(false, Ordering::Release);
    std::mem::take(&mut *p)
        .into_iter()
        .filter_map(|e| Some(Taken { copy: e.copy.upgrade()?, at: e.at, len: e.len, title: e.title, region: e.region, src: e.src }))
        .collect()
}

/// Copies the runs into their card sides.
///
/// # Safety
/// An open direct list of ours; the card sides and regions are alive (the
/// runs hold them) until the list has run.
pub(crate) unsafe fn record(list: &ID3D12GraphicsCommandList, taken: &[Taken]) {
    for t in taken {
        // SAFETY: the caller's; both ranges lie in their buffers (a run lies
        // in its copy, and the card side has the copy's bytes at least).
        unsafe { list.CopyBufferRegion(&t.copy.buffer, t.at, t.region.buffer(), t.src, t.len) };
    }
}

/// The fence our lists of runs are signalled on, and an event to wait with.
struct Gate {
    fence: ID3D12Fence,
    event: HANDLE,
    /// One waiter on the event at a time.
    waiting: Mutex<()>,
}

// SAFETY: a free-threaded D3D12 object and an event handle used under the
// lock.
unsafe impl Send for Gate {}
// SAFETY: as above.
unsafe impl Sync for Gate {}

fn gate() -> Option<&'static Gate> {
    static GATE: OnceLock<Option<Gate>> = OnceLock::new();
    GATE.get_or_init(|| {
        let host = crate::host::host()?;
        // SAFETY: plain creation of objects of our own.
        unsafe {
            let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
            let event = CreateEventW(None, false, false, None).ok()?;
            Some(Gate { fence, event, waiting: Mutex::new(()) })
        }
    })
    .as_ref()
}

/// Runs on the queue, by the value signalled behind their list: their title
/// memory (joined, in order) and the regions they read.
struct Batch {
    ticket: u64,
    ranges: Vec<(usize, usize)>,
    _regions: Vec<Arc<Region>>,
}

static AIR: Mutex<Vec<Batch>> = Mutex::new(Vec::new());
static TICKETS: AtomicU64 = AtomicU64::new(0);

fn air() -> std::sync::MutexGuard<'static, Vec<Batch>> {
    AIR.lock().unwrap_or_else(|e| e.into_inner())
}

/// The list holding `taken` was put on `queue`: a signal behind it, and the
/// runs noted as in the air until the card passes it.
pub(crate) fn sent(queue: &ID3D12CommandQueue, taken: Vec<Taken>) -> windows::core::Result<()> {
    let Some(gate) = gate() else {
        return Err(windows::core::Error::empty());
    };
    let ticket = TICKETS.fetch_add(1, Ordering::Relaxed) + 1;
    // SAFETY: our fence, on the queue the list went to.
    unsafe { queue.Signal(&gate.fence, ticket)? };
    let bytes: u64 = taken.iter().map(|t| t.len).sum();
    STATS[0].fetch_add(bytes, Ordering::Relaxed);
    STATS[1].fetch_add(taken.len() as u64, Ordering::Relaxed);
    STATS[2].fetch_add(1, Ordering::Relaxed);
    let ranges = joined(taken.iter().map(|t| (t.title, t.title + t.len as usize)).collect());
    let mut regions: Vec<Arc<Region>> = taken.into_iter().map(|t| t.region).collect();
    regions.sort_unstable_by_key(|r| Arc::as_ptr(r) as usize);
    regions.dedup_by(|a, b| Arc::ptr_eq(a, b));
    // SAFETY: our fence.
    let done = unsafe { gate.fence.GetCompletedValue() };
    let mut air = air();
    air.retain(|b| b.ticket > done);
    air.push(Batch { ticket, ranges, _regions: regions });
    Ok(())
}

/// `ranges` sorted and joined where they touch.
fn joined(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (a, b) in ranges {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// Whether sorted, joined `ranges` touch `[from, to)`.
fn overlaps(ranges: &[(usize, usize)], from: usize, to: usize) -> bool {
    let first = ranges.partition_point(|r| r.1 <= from);
    ranges.get(first).is_some_and(|r| r.0 < to)
}

/// A CPU step of ours (while a submission is prepared, on the submitting
/// thread) is about to write title memory `[dst, dst + len)`: runs of that
/// memory recorded for this submission are copied on the CPU now, with the
/// bytes as they are before the write (as the CPU's refresh had them), and
/// runs of earlier submissions are waited for until the card has copied
/// them.
pub(crate) fn before_title_write(dst: usize, len: usize) {
    if !on() || len == 0 {
        return;
    }
    let end = dst.saturating_add(len);
    if waiting() {
        let back: Vec<(Weak<Shadow>, usize, usize)> = {
            let mut p = pending();
            let mut back = Vec::new();
            p.retain(|e| {
                let hit = e.title < end && e.title + e.len as usize > dst;
                if hit {
                    back.push((e.copy.clone(), e.title, e.title + e.len as usize));
                }
                !hit
            });
            WAITING.store(!p.is_empty(), Ordering::Release);
            back
        };
        for (copy, from, to) in back {
            if let Some(copy) = copy.upgrade() {
                copy.dma_taken_back(from, to);
            }
            STATS[3].fetch_add((to - from) as u64, Ordering::Relaxed);
            STATS[4].fetch_add(1, Ordering::Relaxed);
        }
    }
    let Some(gate) = gate() else {
        return;
    };
    let need = {
        let mut air = air();
        if air.is_empty() {
            return;
        }
        // SAFETY: our fence.
        let done = unsafe { gate.fence.GetCompletedValue() };
        air.retain(|b| b.ticket > done);
        air.iter().filter(|b| overlaps(&b.ranges, dst, end)).map(|b| b.ticket).max()
    };
    let Some(ticket) = need else {
        return;
    };
    let began = std::time::Instant::now();
    let _one = gate.waiting.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: our fence and event. (The event may be set already by a wait
    // that timed out before, for a smaller value: the fence is asked again
    // after each wake.)
    let waited = unsafe {
        loop {
            if gate.fence.GetCompletedValue() >= ticket {
                break true;
            }
            let left = u64::from(WAIT_MS).saturating_sub(began.elapsed().as_millis() as u64) as u32;
            if left == 0 || gate.fence.SetEventOnCompletion(ticket, gate.event).is_err() {
                break false;
            }
            if WaitForSingleObject(gate.event, left).0 != 0 {
                break gate.fence.GetCompletedValue() >= ticket;
            }
        }
    };
    if !waited {
        let n = TOTALS[2].fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 8 || n.is_power_of_two() {
            tracing::warn!(
                dst = format_args!("{dst:#x}"),
                len,
                timed_out = n,
                "DMA refresh: the card did not pass a copy of title memory a CPU write of ours goes to in {WAIT_MS} ms: written all the same"
            );
        }
    }
    STATS[6].fetch_add(1, Ordering::Relaxed);
    STATS[7].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
}

/// No list will take the runs recorded (no host list to record them in):
/// they are copied on the CPU.
pub(crate) fn fall_back_all() {
    for t in take() {
        t.copy.dma_taken_back(t.title, t.title + t.len as usize);
        STATS[3].fetch_add(t.len, Ordering::Relaxed);
        STATS[4].fetch_add(1, Ordering::Relaxed);
    }
}

/// Bytes a copy took into its CPU side when it began to be written or
/// compared.
pub(crate) fn resynced(bytes: u64) {
    STATS[4 + 1].fetch_add(bytes, Ordering::Relaxed);
}

/// The line, once a second, of `frames` frames.
pub(crate) fn line(frames: f64) {
    if !on() {
        return;
    }
    let mb = |v: u64| v as f64 / 1e6 / frames.max(1.0);
    let per = |v: u64| v as f64 / frames.max(1.0);
    let s: [u64; 8] = std::array::from_fn(|i| STATS[i].swap(0, Ordering::Relaxed));
    let r: [u64; WHYS] = std::array::from_fn(|i| REFUSED[i].swap(0, Ordering::Relaxed));
    tracing::info!(
        "DMA refresh per frame (VICTORY_DMA_REFRESH=1): {:.1} MB copied by the card out of title memory in {:.0} copies ({:.1} lists); \
         left to the CPU: {:.1} MB of copies shaders write or the card compares, {:.1} MB of copies in the PC's memory, {:.1} MB sent \
         as changed words, {:.1} MB not one stretch of a section (private memory, scattered views), {:.1} MB pages not committed, \
         {:.1} MB refused by the host, {:.1} MB over VICTORY_DMA_REFRESH_MB, {:.1} MB in runs under {} KB; taken back to the CPU: \
         {:.2} MB in {:.1} runs before a CPU write of ours, {:.2} MB when copies began to be written; {:.2} waits for the card before \
         a CPU write of ours to title memory, {:.2} ms ({} timed out since the start); {} regions open ({} MB of title memory held in \
         RAM), {} opened and {} refused since the start",
        mb(s[0]),
        per(s[1]),
        per(s[2]),
        mb(r[Why::Written as usize]),
        mb(r[Why::PcMemory as usize]),
        mb(r[Why::Changes as usize]),
        mb(r[Why::NoRun as usize]),
        mb(r[Why::Uncommitted as usize]),
        mb(r[Why::Host as usize]),
        mb(r[Why::Cap as usize]),
        mb(r[Why::Small as usize]),
        min_bytes() >> 10,
        mb(s[3]),
        per(s[4]),
        mb(s[5]),
        per(s[6]),
        s[7] as f64 / 1e3 / frames.max(1.0),
        TOTALS[2].load(Ordering::Relaxed),
        REGIONS_NOW[0].load(Ordering::Relaxed),
        REGIONS_NOW[1].load(Ordering::Relaxed) >> 20,
        TOTALS[0].load(Ordering::Relaxed),
        TOTALS[1].load(Ordering::Relaxed),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_join_and_overlaps_are_found() {
        let r = joined(vec![(30, 40), (0, 10), (10, 12), (35, 50)]);
        assert_eq!(r, [(0, 12), (30, 50)]);
        assert!(overlaps(&r, 11, 13));
        assert!(!overlaps(&r, 12, 30));
        assert!(overlaps(&r, 29, 31));
        assert!(!overlaps(&r, 50, 60));
        assert!(!overlaps(&[], 0, 1));
    }

    /// A stretch of a reserved section, mapped and committed as `xmem` maps
    /// physical pages, is opened as a region through a view of ours: the
    /// card's copy out of the region's buffer reads the bytes the title's
    /// view shows; the title's view can still be guarded (made read-only)
    /// while the region stands; a second run in the same chunk takes the same
    /// region; and the section's end takes its regions with it.
    #[test]
    fn warp_a_copy_of_the_card_reads_title_memory_through_a_region() {
        let _turn = crate::indirect::tests::warp_turn();
        let Some(device) = crate::inplace::tests::warp() else { return };
        if windows::core::Interface::cast::<ID3D12Device13>(&device).is_err() {
            return;
        }
        const K: usize = 64 << 10;
        // SAFETY (the whole test): the section and view made here.
        unsafe {
            let section = mem::CreateFileMappingW(
                windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE,
                std::ptr::null(),
                mem::PAGE_READWRITE | mem::SEC_RESERVE,
                0,
                8 * K as u32,
                std::ptr::null(),
            );
            assert!(!section.is_null());
            let view = mem::MapViewOfFile(section, mem::FILE_MAP_WRITE, 0, 0, 8 * K);
            assert!(!view.Value.is_null());
            assert!(!mem::VirtualAlloc(view.Value, 8 * K, mem::MEM_COMMIT, mem::PAGE_READWRITE).is_null());
            crate::inplace::title_memory_section(section as usize, 8 * K as u64, false);
            crate::inplace::title_memory_view(view.Value as usize, 8 * K, section as usize, 0);
            let base = view.Value as usize;
            for (i, b) in std::slice::from_raw_parts_mut(base as *mut u8, 8 * K).iter_mut().enumerate() {
                *b = (i * 13 + 5) as u8;
            }
            let (at, len) = (base + K + 0x123, 3 * K + 77);
            let (region, src) = source(&device, at, len).unwrap_or_else(|why| panic!("no region: {why:?}"));
            assert_eq!(region.start, 0, "the chunk holds the whole small section");
            assert_eq!(src, (K + 0x123) as u64);
            // The title's own view stays free to be guarded.
            let mut old = 0;
            assert!(mem::VirtualProtect((base + 2 * K) as *const _, K, mem::PAGE_READONLY, &mut old) != 0, "{}", std::io::Error::last_os_error());
            assert!(mem::VirtualProtect((base + 2 * K) as *const _, K, mem::PAGE_READWRITE, &mut old) != 0);
            let mut rig = crate::inplace::Rig::new(&device).unwrap();
            let got = rig.fetch(region.buffer(), src, len).unwrap();
            assert!(got == std::slice::from_raw_parts(at as *const u8, len), "the card reads the bytes the title's view shows");
            // Written later through the title's view: the card's copy reads it.
            std::ptr::write_bytes((at + 100) as *mut u8, 0xa5, 64);
            let got = rig.fetch(region.buffer(), src + 100, 64).unwrap();
            assert!(got.iter().all(|&b| b == 0xa5));
            let (again, _) = source(&device, base + 6 * K, 100).unwrap();
            assert!(Arc::ptr_eq(&region, &again), "one region for the chunk");
            let alive = REGIONS_NOW[0].load(Ordering::Relaxed);
            section_gone(section as usize);
            assert!(find(section as usize, 0, 1).is_none());
            drop((region, again, rig));
            assert_eq!(REGIONS_NOW[0].load(Ordering::Relaxed), alive - 1, "the last holder unmaps it");
            crate::inplace::views_gone(base, 8 * K);
            crate::inplace::title_memory_section_gone(section as usize);
            mem::UnmapViewOfFile(view);
            windows_sys::Win32::Foundation::CloseHandle(section);
        }
    }
}
