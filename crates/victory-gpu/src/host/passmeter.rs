//! Which pipelines and passes the card's time in the title's lists goes to
//! (`VICTORY_PASS_METER=1`; off by default, in any build).
//!
//! The card meter (`super::cardmeter`) says how long the title's lists ran
//! a frame, not what in them. Here one frame every few seconds
//! (`VICTORY_PASS_METER_EVERY_S`, default 2) is sampled: the host lists
//! whose first draw or dispatch is recorded between two presents get a
//! timestamp wherever the pipeline or the render targets of the next draw
//! or dispatch differ from the one before, and one where they close. Each
//! span between two stamps belongs to one pipeline (its shaders' hashes, as
//! the "host pipeline shaders=[...]" lines log them) and one set of render
//! targets (formats and sizes; "compute" for a dispatch), with the draws,
//! dispatches and indirect executions recorded in it. Other frames get no
//! stamps: a list outside a sample costs one load a draw.
//!
//! The spans of a sampled frame are read half a second after it (its lists
//! have long run then), summed by pipeline and targets, and every
//! `VICTORY_PASS_METER_LOG_S` seconds (default 10) logged as the top
//! pipelines and the top passes by card milliseconds per sampled frame, with
//! the total timed beside the card meter's title time (`VICTORY_CARD_METER=1`
//! too) so the coverage shows. `VICTORY_PASS_METER_FILE=<file.csv>`: the
//! whole table, a row per pipeline and targets, each log period.
//!
//! What a span holds: from the end of the work before its first stamp to
//! the end of its own (timestamps are written when the work ahead of them is
//! done), so what the layer records for its draws (state moves, uploads,
//! argument clamps, depth twins' copies, light stand-ins; the card meter's
//! "of which") counts in the span of the draw it is for. Lists' preludes and
//! the layer's own lists are not in any span, nor the title's copy lists.
//! Stamps between draws may keep the card from overlapping them, so a
//! sampled frame is slower than the others: the numbers are per sampled
//! frame, the whole is what to compare, not the frame rate.
//!
//! Cost when on: a stamp for each change of pipeline or targets in a
//! sampled frame (some thousands), a resolve per 64 stamps of a list, and a
//! label made per change (the shaders' hashes, the targets' descriptions).
//! Unset, every hook is one cached check.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;

use super::HostList;
use crate::pipeline::host::HostPipeline;

/// Whether sampled frames are timed by pipeline (`VICTORY_PASS_METER=1`).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PASS_METER").is_some_and(|v| v == "1"))
}

/// Seconds from the variable `name`, else `default`.
fn seconds(name: &str, default: f64) -> Duration {
    let s = std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(default);
    Duration::from_secs_f64(s.clamp(0.05, 3600.0))
}

/// Between sampled frames (`VICTORY_PASS_METER_EVERY_S`).
fn every() -> Duration {
    static EVERY: OnceLock<Duration> = OnceLock::new();
    *EVERY.get_or_init(|| seconds("VICTORY_PASS_METER_EVERY_S", 2.0))
}

/// Between log lines (`VICTORY_PASS_METER_LOG_S`).
fn period() -> Duration {
    static PERIOD: OnceLock<Duration> = OnceLock::new();
    *PERIOD.get_or_init(|| seconds("VICTORY_PASS_METER_LOG_S", 10.0))
}

/// Stamps a sampled frame has: the heap has two halves, the frame before's
/// being read while the next is recorded. A frame of the night drive has
/// some 5,500 draws and a few thousand changes of pipeline.
const HALF: u32 = 32768;
/// Stamps a list takes at once: its first, then the rest.
const FIRST_CHUNK: u32 = 16;
const CHUNK: u32 = 64;
/// How long after its frame a sample is read: its lists have run by then.
const SETTLE: Duration = Duration::from_millis(500);
/// A span longer than this is a stamp left from another sample.
const LONGEST_US: f64 = 250_000.0;
const TOP_PIPELINES: usize = 25;
const TOP_PASSES: usize = 15;

struct Heap {
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
    /// The read-back buffer, mapped for good: a tick a stamp.
    mapped: usize,
    /// Ticks a second of the drawing queue's clock.
    frequency: u64,
}

// SAFETY: host objects (free-threaded), and a mapping read and cleared only
// under `WINDOWS`' lock, for samples whose lists have run.
unsafe impl Send for Heap {}
// SAFETY: as above.
unsafe impl Sync for Heap {}

static HEAP: OnceLock<Option<Heap>> = OnceLock::new();

fn heap() -> Option<&'static Heap> {
    HEAP.get()?.as_ref()
}

fn make_heap() -> Option<&'static Heap> {
    if let Some(heap) = HEAP.get() {
        return heap.as_ref();
    }
    let host = super::host()?;
    HEAP.get_or_init(|| {
        // SAFETY: plain queries and object creation; the buffer is mapped
        // once and stays so.
        let made = unsafe {
            (|| {
                let frequency = host.queue.GetTimestampFrequency().ok()?;
                let mut heap: Option<ID3D12QueryHeap> = None;
                host.device
                    .CreateQueryHeap(
                        &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: HALF * 2, NodeMask: 0 },
                        &mut heap,
                    )
                    .ok()?;
                let back = host.read_back_buffer(u64::from(HALF) * 2 * 8)?;
                let mut mapped = std::ptr::null_mut();
                back.Map(0, None, Some(&mut mapped)).ok()?;
                if mapped.is_null() || frequency == 0 {
                    return None;
                }
                std::ptr::write_bytes(mapped.cast::<u64>(), 0, HALF as usize * 2);
                Some(Heap { heap: heap?, back, mapped: mapped as usize, frequency })
            })()
        };
        match &made {
            Some(_) => tracing::info!(
                every_s = every().as_secs_f64(),
                log_s = period().as_secs_f64(),
                "the card's time in the title's lists is measured by pipeline and render targets in one frame every \
                 few seconds, a timestamp at each change (VICTORY_PASS_METER=1)"
            ),
            None => tracing::warn!("VICTORY_PASS_METER: no timestamp heap; nothing is measured"),
        }
        made
    })
    .as_ref()
}

/// The sample being recorded (0: none), the sample each half of the heap
/// is for, and the stamps taken in each half.
static CURRENT: AtomicU64 = AtomicU64::new(0);
static OWNER: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static NEXT: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];

/// `n` stamps for a list of sample `window`: the first's number; `None` if
/// the half is full or another sample's now.
fn alloc(window: u64, n: u32) -> Option<u32> {
    let half = (window % 2) as u32;
    if OWNER[half as usize].load(Ordering::Acquire) != window {
        return None;
    }
    let start = NEXT[half as usize].fetch_add(n, Ordering::Relaxed);
    (start.checked_add(n)? <= HALF).then_some(half * HALF + start)
}

fn owns(window: u64) -> bool {
    OWNER[(window % 2) as usize].load(Ordering::Acquire) == window
}

/// What a span counts.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub(crate) struct Counts {
    pub(crate) draws: u64,
    pub(crate) dispatches: u64,
    /// Indirect executions (joined ones too), and the records they may run
    /// at most (the count the card reads is not known here).
    pub(crate) indirect: u64,
    pub(crate) records: u64,
}

impl Counts {
    fn add(&mut self, o: Counts) {
        self.draws += o.draws;
        self.dispatches += o.dispatches;
        self.indirect += o.indirect;
        self.records += o.records;
    }

    fn ops(&self) -> u64 {
        self.draws + self.dispatches + self.indirect
    }
}

/// What was recorded.
#[derive(Clone, Copy)]
pub(crate) enum Op {
    /// A draw (indexed or not) or a mesh dispatch.
    Draw,
    Dispatch,
    /// An indirect execution of at most this many records.
    Indirect(u32),
}

impl Op {
    fn counts(self) -> Counts {
        match self {
            Op::Draw => Counts { draws: 1, ..Counts::default() },
            Op::Dispatch => Counts { dispatches: 1, ..Counts::default() },
            Op::Indirect(records) => Counts { indirect: 1, records: u64::from(records), ..Counts::default() },
        }
    }
}

/// A span of a list: its first stamp, what it is of, what it counts.
struct Span {
    place: u32,
    pipeline: Arc<str>,
    pass: Arc<str>,
    counts: Counts,
}

/// The stamps a list has taken and not yet used up.
#[derive(Clone, Copy, Default)]
struct Chunk {
    start: u32,
    used: u32,
    cap: u32,
}

/// A sampled list's recording.
#[derive(Default)]
struct Rec {
    window: u64,
    /// Pipeline and targets of the span being recorded.
    key: Option<(usize, u64)>,
    chunk: Chunk,
    /// Stamps taken, as runs to resolve at the close.
    runs: Vec<(u32, u32)>,
    spans: Vec<Span>,
    /// Changes not split for want of stamps (their draws count in the span
    /// before).
    unsplit: u64,
}

impl Rec {
    /// A stamp for a new span, one always kept for the list's end; `alloc`
    /// gives that many more.
    fn place(&mut self, alloc: impl FnOnce(u32) -> Option<u32>) -> Option<u32> {
        let c = &mut self.chunk;
        if c.used + 1 < c.cap {
            c.used += 1;
            return Some(c.start + c.used - 1);
        }
        let n = if c.cap == 0 { FIRST_CHUNK } else { CHUNK };
        let start = alloc(n)?;
        self.close_chunk();
        self.chunk = Chunk { start, used: 1, cap: n };
        Some(start)
    }

    /// The stamp kept for the end.
    fn end_place(&mut self) -> Option<u32> {
        let c = &mut self.chunk;
        if c.cap == 0 || c.used >= c.cap {
            return None;
        }
        c.used += 1;
        let place = c.start + c.used - 1;
        self.close_chunk();
        Some(place)
    }

    fn close_chunk(&mut self) {
        if self.chunk.used > 0 {
            self.runs.push((self.chunk.start, self.chunk.used));
        }
        self.chunk = Chunk::default();
    }
}

const UNKNOWN: u8 = 0;
const NOT: u8 = 1;
const SAMPLED: u8 = 2;

/// A host list's part ([`HostList`]): whether its recording is in a sampled
/// frame, and if so its spans.
#[derive(Default)]
pub(crate) struct ListPass {
    state: AtomicU8,
    rec: Mutex<Rec>,
}

impl ListPass {
    fn rec(&self) -> std::sync::MutexGuard<'_, Rec> {
        self.rec.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Whether `list`'s recording is in a sampled frame: decided at its first
/// draw or dispatch, by whether a sample was open then. Only with [`on`].
pub(crate) fn sampled(list: &HostList) -> bool {
    match list.pass.state.load(Ordering::Relaxed) {
        SAMPLED => true,
        NOT => false,
        _ => {
            let window = CURRENT.load(Ordering::Acquire);
            if window == 0 || heap().is_none() {
                list.pass.state.store(NOT, Ordering::Relaxed);
                return false;
            }
            *list.pass.rec() = Rec { window, ..Rec::default() };
            list.pass.state.store(SAMPLED, Ordering::Relaxed);
            true
        }
    }
}

/// A draw or dispatch of pipeline and targets `key` is to be recorded into
/// a sampled `list` (before what is recorded for it): a new span begins if
/// they differ from the span's before; `label` names them (pipeline,
/// targets).
pub(crate) fn at(list: &HostList, key: (usize, u64), label: impl FnOnce() -> (Arc<str>, Arc<str>)) {
    if list.pass.rec().key == Some(key) {
        return;
    }
    // The indirect execution held back belongs to the span before
    // (`crate::indirect::merge`): recorded before the stamp. It could not
    // join the next one, of other pipeline or targets.
    list.flush_indirect();
    let Some(heap) = heap() else {
        return;
    };
    let mut rec = list.pass.rec();
    rec.key = Some(key);
    let window = rec.window;
    let place = if owns(window) { rec.place(|n| alloc(window, n)) } else { None };
    let Some(place) = place else {
        rec.unsplit += 1;
        return;
    };
    // SAFETY: an open direct list and our query heap.
    unsafe { list.list.EndQuery(&heap.heap, D3D12_QUERY_TYPE_TIMESTAMP, place) };
    let (pipeline, pass) = label();
    rec.spans.push(Span { place, pipeline, pass, counts: Counts::default() });
}

/// What was recorded in the span ([`at`]).
pub(crate) fn count(list: &HostList, op: Op) {
    if list.pass.state.load(Ordering::Relaxed) != SAMPLED {
        return;
    }
    if let Some(span) = list.pass.rec().spans.last_mut() {
        span.counts.add(op.counts());
    }
}

/// A list's spans, closed and resolved, waiting for their sample's reading.
struct Done {
    window: u64,
    spans: Vec<Span>,
    end: u32,
    unsplit: u64,
}

static PENDING: Mutex<Vec<Done>> = Mutex::new(Vec::new());

impl HostList {
    /// Before the list closes: the last span ends, the stamps are resolved.
    pub(super) fn pass_end(&self) {
        if !on() || self.pass.state.load(Ordering::Relaxed) != SAMPLED {
            return;
        }
        let mut rec = std::mem::take(&mut *self.pass.rec());
        self.pass.state.store(NOT, Ordering::Relaxed);
        let Some(heap) = heap() else {
            return;
        };
        if rec.spans.is_empty() || !owns(rec.window) {
            return;
        }
        let Some(end) = rec.end_place() else {
            return;
        };
        // SAFETY: an open direct list, our heap and read-back buffer, the
        // stamps' own bytes of it.
        unsafe {
            self.list.EndQuery(&heap.heap, D3D12_QUERY_TYPE_TIMESTAMP, end);
            for &(start, n) in &rec.runs {
                self.list.ResolveQueryData(&heap.heap, D3D12_QUERY_TYPE_TIMESTAMP, start, n, &heap.back, u64::from(start) * 8);
            }
        }
        PENDING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Done { window: rec.window, spans: rec.spans, end, unsplit: rec.unsplit });
    }

    /// The list is reset: its next recording is sampled or not anew.
    pub(super) fn pass_reset(&self) {
        if on() && self.pass.state.swap(UNKNOWN, Ordering::Relaxed) == SAMPLED {
            *self.pass.rec() = Rec::default();
        }
    }
}

/// The pipeline's name in the table: its stages' kinds and hashes, as the
/// host pipeline lines log them, and "rects" if it has the rectangle
/// geometry stage of ours. A pipeline from pieces (`VICTORY_PIPELINE_PIECES`)
/// is named by the title's hashes of the programs it carries
/// (`Shader::title_hash`), so it shares a row with the title's own.
pub(crate) fn pipeline_label(p: &HostPipeline) -> Arc<str> {
    let mut parts: Vec<String> = p.stages.iter().map(|s| format!("{} {}", s.shader.stage, s.shader.title_hash())).collect();
    if p.rects {
        parts.push("rects".to_owned());
    }
    if parts.is_empty() {
        parts.push(if p.compute { "compute ?" } else { "graphics ?" }.to_owned());
    }
    parts.join(", ").into()
}

/// The stages of a pipeline label ([`pipeline_label`]): "vertex+pixel".
fn stages_of(label: &str) -> String {
    label.split(", ").filter_map(|part| part.split(' ').next()).collect::<Vec<_>>().join("+")
}

/// A render target or depth view: host format (DXGI numbering), size of
/// its mip.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Target {
    pub(crate) format: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

/// The pass's name in the table: its colour targets (`None`: a null view)
/// and depth, "1280x720 R16G16B16A16_FLOAT; R8G8B8A8_UNORM + depth
/// D32_FLOAT_S8X24_UINT" when they share a size.
pub(crate) fn targets_label(colour: &[Option<Target>], depth: Option<Target>) -> Arc<str> {
    let all: Vec<Target> = colour.iter().flatten().copied().chain(depth).collect();
    let Some(first) = all.first() else {
        return if colour.is_empty() { "no targets".into() } else { "null targets".into() };
    };
    let one_size = all.iter().all(|t| (t.width, t.height) == (first.width, first.height));
    let name = |t: &Target| {
        if one_size {
            format_name(t.format)
        } else {
            format!("{} {}x{}", format_name(t.format), t.width, t.height)
        }
    };
    let mut text = if one_size { format!("{}x{} ", first.width, first.height) } else { String::new() };
    let colours: Vec<String> = colour.iter().map(|t| t.as_ref().map_or_else(|| "null".to_owned(), name)).collect();
    text.push_str(&colours.join("; "));
    if let Some(d) = depth {
        if !colours.is_empty() {
            text.push_str(" + ");
        }
        text.push_str("depth ");
        text.push_str(&name(&d));
    }
    text.into()
}

/// A DXGI format's name without its prefix (the number if not a usual one).
fn format_name(format: u32) -> String {
    let name = match format {
        0 => "UNKNOWN",
        2 => "R32G32B32A32_FLOAT",
        3 => "R32G32B32A32_UINT",
        9 => "R16G16B16A16_TYPELESS",
        10 => "R16G16B16A16_FLOAT",
        11 => "R16G16B16A16_UNORM",
        12 => "R16G16B16A16_UINT",
        13 => "R16G16B16A16_SNORM",
        16 => "R32G32_FLOAT",
        17 => "R32G32_UINT",
        19 => "R32G8X24_TYPELESS",
        20 => "D32_FLOAT_S8X24_UINT",
        23 => "R10G10B10A2_TYPELESS",
        24 => "R10G10B10A2_UNORM",
        25 => "R10G10B10A2_UINT",
        26 => "R11G11B10_FLOAT",
        27 => "R8G8B8A8_TYPELESS",
        28 => "R8G8B8A8_UNORM",
        29 => "R8G8B8A8_UNORM_SRGB",
        30 => "R8G8B8A8_UINT",
        31 => "R8G8B8A8_SNORM",
        34 => "R16G16_FLOAT",
        35 => "R16G16_UNORM",
        36 => "R16G16_UINT",
        37 => "R16G16_SNORM",
        39 => "R32_TYPELESS",
        40 => "D32_FLOAT",
        41 => "R32_FLOAT",
        42 => "R32_UINT",
        43 => "R32_SINT",
        44 => "R24G8_TYPELESS",
        45 => "D24_UNORM_S8_UINT",
        49 => "R8G8_UNORM",
        50 => "R8G8_UINT",
        53 => "R16_TYPELESS",
        54 => "R16_FLOAT",
        55 => "D16_UNORM",
        56 => "R16_UNORM",
        57 => "R16_UINT",
        58 => "R16_SNORM",
        61 => "R8_UNORM",
        62 => "R8_UINT",
        87 => "B8G8R8A8_UNORM",
        88 => "B8G8R8X8_UNORM",
        91 => "B8G8R8A8_UNORM_SRGB",
        _ => return format!("FORMAT_{format}"),
    };
    name.to_owned()
}

/// Microseconds between two stamps; `None` if not written, the wrong way
/// round, or too long to be one span.
fn micros(begin: u64, end: u64, frequency: u64) -> Option<f64> {
    if begin == 0 || end == 0 || end < begin || frequency == 0 {
        return None;
    }
    let us = (end - begin) as f64 * 1e6 / frequency as f64;
    (us <= LONGEST_US).then_some(us)
}

/// The card's time and counts of one pipeline with one set of targets.
#[derive(Clone, Copy, Default, Debug)]
struct Cell {
    us: f64,
    counts: Counts,
    spans: u64,
}

/// What a log period's samples came to.
#[derive(Default)]
struct Period {
    cells: HashMap<(Arc<str>, Arc<str>), Cell>,
    /// Sampled frames read.
    frames: u64,
    lists: u64,
    /// Spans whose stamps were not written (their lists did not run).
    unread: u64,
    unsplit: u64,
}

/// A line of a top list: a pipeline (or targets), what it came to, how
/// many targets (pipelines) it was with and the one it took most time with.
#[derive(Debug)]
struct Group {
    name: Arc<str>,
    cell: Cell,
    parts: usize,
    most: Arc<str>,
}

impl Period {
    /// A list's spans, its stamps read with `read`.
    fn add(&mut self, done: &Done, read: impl Fn(u32) -> u64, frequency: u64) {
        self.lists += 1;
        self.unsplit += done.unsplit;
        for (i, span) in done.spans.iter().enumerate() {
            let next = done.spans.get(i + 1).map_or(done.end, |s| s.place);
            let cell = self.cells.entry((span.pipeline.clone(), span.pass.clone())).or_default();
            cell.counts.add(span.counts);
            cell.spans += 1;
            match micros(read(span.place), read(next), frequency) {
                Some(us) => cell.us += us,
                None => self.unread += 1,
            }
        }
    }

    fn total(&self) -> Cell {
        let mut total = Cell::default();
        for c in self.cells.values() {
            total.us += c.us;
            total.counts.add(c.counts);
            total.spans += c.spans;
        }
        total
    }

    /// Every pipeline and targets, most time first.
    fn rows(&self) -> Vec<(&Arc<str>, &Arc<str>, Cell)> {
        let mut rows: Vec<_> = self.cells.iter().map(|((p, t), c)| (p, t, *c)).collect();
        rows.sort_by(|a, b| b.2.us.total_cmp(&a.2.us).then_with(|| a.0.cmp(b.0)).then_with(|| a.1.cmp(b.1)));
        rows
    }

    /// Summed by pipeline (`by_pass` false) or by targets, most time first.
    fn groups(&self, by_pass: bool) -> Vec<Group> {
        let mut groups: HashMap<Arc<str>, (Cell, Vec<(f64, Arc<str>)>)> = HashMap::new();
        for ((pipeline, pass), c) in &self.cells {
            let (name, part) = if by_pass { (pass, pipeline) } else { (pipeline, pass) };
            let g = groups.entry(name.clone()).or_default();
            g.0.us += c.us;
            g.0.counts.add(c.counts);
            g.0.spans += c.spans;
            g.1.push((c.us, part.clone()));
        }
        let mut list: Vec<Group> = groups
            .into_iter()
            .map(|(name, (cell, mut parts))| {
                parts.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                Group { name, cell, parts: parts.len(), most: parts[0].1.clone() }
            })
            .collect();
        list.sort_by(|a, b| b.cell.us.total_cmp(&a.cell.us).then_with(|| a.name.cmp(&b.name)));
        list
    }
}

/// The CSV file's header.
const CSV_HEADER: &str =
    "seconds,frames_sampled,rank,ms_per_frame,share_pct,draws,dispatches,indirect,indirect_records,spans,us_per_op,stages,shaders,targets";

/// The period's rows for the CSV file, `seconds` into the meter: per
/// pipeline and targets, per sampled frame.
fn csv_rows(period: &Period, seconds: f64) -> String {
    use std::fmt::Write as _;
    let frames = period.frames.max(1) as f64;
    let total = period.total().us.max(1e-9);
    let mut text = String::new();
    for (rank, (pipeline, pass, c)) in period.rows().into_iter().enumerate() {
        let per = |n: u64| n as f64 / frames;
        let _ = writeln!(
            text,
            "{seconds:.1},{},{},{:.4},{:.2},{:.1},{:.1},{:.1},{:.1},{:.1},{:.2},\"{}\",\"{}\",\"{}\"",
            period.frames,
            rank + 1,
            c.us / 1e3 / frames,
            100.0 * c.us / total,
            per(c.counts.draws),
            per(c.counts.dispatches),
            per(c.counts.indirect),
            per(c.counts.records),
            per(c.spans),
            c.us / c.counts.ops().max(1) as f64,
            stages_of(pipeline),
            pipeline.replace('"', "'"),
            pass.replace('"', "'"),
        );
    }
    text
}

/// The samples' state, for the presents and the frame-rate lines.
struct Windows {
    next_id: u64,
    last_open: Option<Instant>,
    /// Samples recorded, waiting to be read.
    closed: VecDeque<(u64, Instant)>,
    /// The last sample read.
    read_upto: u64,
    period: Period,
    period_start: Option<Instant>,
    /// The card meter's title time a frame, summed over the period's lines.
    title: (f64, u32),
    first: Option<Instant>,
    file: Option<std::io::BufWriter<std::fs::File>>,
    file_tried: bool,
}

impl Windows {
    fn new() -> Windows {
        Windows {
            next_id: 1,
            last_open: None,
            closed: VecDeque::new(),
            read_upto: 0,
            period: Period::default(),
            period_start: None,
            title: (0.0, 0),
            first: None,
            file: None,
            file_tried: false,
        }
    }
}

static WINDOWS: Mutex<Option<Windows>> = Mutex::new(None);

/// At each present: the sample being recorded ends; or, every few seconds,
/// one begins (the lists that first draw until the next present).
pub(super) fn presented() {
    if !on() {
        return;
    }
    let now = Instant::now();
    let mut guard = WINDOWS.lock().unwrap_or_else(|e| e.into_inner());
    let w = guard.get_or_insert_with(Windows::new);
    let current = CURRENT.load(Ordering::Acquire);
    if current != 0 {
        CURRENT.store(0, Ordering::Release);
        w.closed.push_back((current, now));
        return;
    }
    if w.last_open.is_some_and(|t| now - t < every()) {
        return;
    }
    let id = w.next_id;
    // Its half is the sample's two before, which must have been read.
    if id > 2 && w.read_upto < id - 2 {
        return;
    }
    if make_heap().is_none() {
        return;
    }
    let half = (id % 2) as usize;
    NEXT[half].store(0, Ordering::Relaxed);
    OWNER[half].store(id, Ordering::Release);
    w.next_id += 1;
    w.last_open = Some(now);
    if w.first.is_none() {
        w.first = Some(now);
    }
    CURRENT.store(id, Ordering::Release);
}

/// At the frame-rate line, with the card meter's title time a frame if it
/// measures: samples whose lists have run are read; every period the top
/// lists are logged (and the table written).
pub(super) fn line(title_ms: Option<f64>) {
    if !on() {
        return;
    }
    let Some(heap) = heap() else {
        return;
    };
    let mut guard = WINDOWS.lock().unwrap_or_else(|e| e.into_inner());
    let w = guard.get_or_insert_with(Windows::new);
    if let Some(ms) = title_ms {
        w.title.0 += ms;
        w.title.1 += 1;
    }
    while let Some(&(id, closed)) = w.closed.front() {
        if closed.elapsed() < SETTLE {
            break;
        }
        w.closed.pop_front();
        let mine: Vec<Done> = {
            let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
            let (mine, rest): (Vec<Done>, Vec<Done>) = std::mem::take(&mut *pending).into_iter().partition(|d| d.window == id);
            // (Lists of samples read before, closed late: left out.)
            *pending = rest.into_iter().filter(|d| d.window > id).collect();
            mine
        };
        let half = (id % 2) as usize;
        let read = |place: u32| {
            // SAFETY: a stamp of the mapped read-back buffer; its list ran
            // half a second ago or never.
            unsafe { (heap.mapped as *const u64).add(place as usize).read_volatile() }
        };
        for done in &mine {
            w.period.add(done, read, heap.frequency);
        }
        w.period.frames += 1;
        let used = NEXT[half].load(Ordering::Relaxed).min(HALF) as usize;
        // SAFETY: the half's stamps taken, of the mapped buffer.
        unsafe { std::ptr::write_bytes((heap.mapped as *mut u64).add(half * HALF as usize), 0, used) };
        w.read_upto = id;
    }
    let start = *w.period_start.get_or_insert_with(Instant::now);
    if start.elapsed() < period() || w.period.frames == 0 {
        return;
    }
    report(w, start.elapsed().as_secs_f64());
    w.period = Period::default();
    w.period_start = Some(Instant::now());
    w.title = (0.0, 0);
}

/// The period's lines, and its rows in the file.
fn report(w: &mut Windows, secs: f64) {
    let p = &w.period;
    let frames = p.frames as f64;
    let total = p.total();
    let ms = |c: &Cell| c.us / 1e3 / frames;
    let per = |n: u64| n as f64 / frames;
    let total_ms = ms(&total);
    let coverage = if w.title.1 > 0 {
        let title = w.title.0 / f64::from(w.title.1);
        format!(
            "of the card meter's title graphics+compute {title:.1} ms a frame (all frames, {:.0}%)",
            if title > 0.0 { 100.0 * total_ms / title } else { 0.0 }
        )
    } else {
        "(VICTORY_CARD_METER=1 for the title lists' whole time to compare)".to_owned()
    };
    tracing::info!(
        "pass meter (VICTORY_PASS_METER; card ms per SAMPLED frame, {} frames sampled in {secs:.0} s, stamps between \
         spans slow those frames): timed {total_ms:.1} ms {coverage}; {:.0} draws, {:.0} dispatches, {:.0} indirect \
         executions a frame in {:.0} spans of {:.0} lists; {} spans not read, {} changes not split (stamps ran out)",
        p.frames,
        per(total.counts.draws),
        per(total.counts.dispatches),
        per(total.counts.indirect),
        per(total.spans),
        per(p.lists),
        p.unread,
        p.unsplit
    );
    let share = |c: &Cell| if total.us > 0.0 { 100.0 * c.us / total.us } else { 0.0 };
    for (i, g) in p.groups(false).iter().take(TOP_PIPELINES).enumerate() {
        let c = &g.cell;
        tracing::info!(
            "pass meter pipeline {:>2}: {:.2} ms ({:.1}%), {:.0} draws, {:.0} dispatches, {:.0} indirect ({:.0} records \
             at most), {:.1} us each, {:.0} spans, {} target sets, most in {}: {}",
            i + 1,
            ms(c),
            share(c),
            per(c.counts.draws),
            per(c.counts.dispatches),
            per(c.counts.indirect),
            per(c.counts.records),
            c.us / c.counts.ops().max(1) as f64,
            per(c.spans),
            g.parts,
            g.most,
            g.name
        );
    }
    for (i, g) in p.groups(true).iter().take(TOP_PASSES).enumerate() {
        let c = &g.cell;
        tracing::info!(
            "pass meter targets {:>2}: {:.2} ms ({:.1}%), {:.0} draws, {:.0} dispatches, {:.0} indirect, {:.1} us each, \
             {} pipelines, most {}: {}",
            i + 1,
            ms(c),
            share(c),
            per(c.counts.draws),
            per(c.counts.dispatches),
            per(c.counts.indirect),
            c.us / c.counts.ops().max(1) as f64,
            g.parts,
            g.most,
            g.name
        );
    }
    write_file(w);
}

/// The table to `VICTORY_PASS_METER_FILE`, if set.
fn write_file(w: &mut Windows) {
    use std::io::Write as _;
    if !w.file_tried {
        w.file_tried = true;
        if let Some(path) = std::env::var_os("VICTORY_PASS_METER_FILE").filter(|p| !p.is_empty()) {
            let shown = std::path::Path::new(&path).display().to_string();
            match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
                Ok(file) => {
                    let mut out = std::io::BufWriter::new(file);
                    let _ = writeln!(out, "{CSV_HEADER}");
                    w.file = Some(out);
                    tracing::info!("VICTORY_PASS_METER_FILE: the pass meter's table to {shown}");
                }
                Err(e) => tracing::warn!("VICTORY_PASS_METER_FILE: cannot open {shown}: {e}"),
            }
        }
    }
    let seconds = w.first.map_or(0.0, |t| t.elapsed().as_secs_f64());
    if let Some(out) = w.file.as_mut() {
        let _ = out.write_all(csv_rows(&w.period, seconds).as_bytes());
        let _ = out.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(place: u32, pipeline: &str, pass: &str, draws: u64) -> Span {
        Span { place, pipeline: pipeline.into(), pass: pass.into(), counts: Counts { draws, ..Counts::default() } }
    }

    #[test]
    fn a_span_lasts_until_the_next_stamp_or_the_end() {
        // Stamps at 100, 300, 700, end 1000 (a clock of 1 MHz: microseconds).
        let stamps: HashMap<u32, u64> = [(5, 100), (6, 300), (9, 700), (10, 1000)].into_iter().collect();
        let done = Done {
            window: 1,
            spans: vec![span(5, "vertex a, pixel b", "t", 2), span(6, "compute c", "compute", 0), span(9, "vertex a, pixel b", "t", 3)],
            end: 10,
            unsplit: 1,
        };
        let mut p = Period::default();
        p.add(&done, |place| stamps.get(&place).copied().unwrap_or(0), 1_000_000);
        p.frames = 1;
        let ab = p.cells[&(Arc::from("vertex a, pixel b"), Arc::from("t"))];
        assert_eq!(ab.us, 200.0 + 300.0);
        assert_eq!(ab.counts.draws, 5);
        assert_eq!(ab.spans, 2);
        assert_eq!(p.cells[&(Arc::from("compute c"), Arc::from("compute"))].us, 400.0);
        assert_eq!(p.total().us, 900.0);
        assert_eq!((p.unread, p.unsplit, p.lists), (0, 1, 1));
    }

    #[test]
    fn stamps_not_written_are_not_counted() {
        let done = Done { window: 1, spans: vec![span(0, "p", "t", 1)], end: 1, unsplit: 0 };
        let mut p = Period::default();
        p.add(&done, |_| 0, 1_000_000);
        assert_eq!(p.unread, 1);
        assert_eq!(p.total().us, 0.0);
        assert_eq!(p.total().counts.draws, 1);
        assert_eq!(micros(10, 5, 1), None);
        assert_eq!(micros(1, 2, 0), None);
        assert_eq!(micros(1_000, 11_000, 10_000_000), Some(1_000.0));
        assert_eq!(micros(1, 1 + 10_000_000, 1_000_000), None, "ten seconds is no span");
    }

    #[test]
    fn groups_sum_by_pipeline_and_by_targets() {
        let mut p = Period { frames: 2, ..Period::default() };
        let mut put = |pipe: &str, pass: &str, us: f64, draws: u64| {
            let c = p.cells.entry((pipe.into(), pass.into())).or_default();
            c.us += us;
            c.counts.draws += draws;
            c.spans += 1;
        };
        put("A", "main", 500.0, 10);
        put("A", "shadow", 100.0, 5);
        put("B", "main", 550.0, 1);
        put("C", "post", 50.0, 1);
        let pipes = p.groups(false);
        assert_eq!(pipes.iter().map(|g| &*g.name).collect::<Vec<_>>(), ["A", "B", "C"]);
        assert_eq!(pipes[0].cell.us, 600.0);
        assert_eq!(pipes[0].cell.counts.draws, 15);
        assert_eq!((pipes[0].parts, &*pipes[0].most), (2, "main"));
        let passes = p.groups(true);
        assert_eq!(passes.iter().map(|g| &*g.name).collect::<Vec<_>>(), ["main", "shadow", "post"]);
        assert_eq!(passes[0].cell.us, 1050.0);
        assert_eq!((passes[0].parts, &*passes[0].most), (2, "B"));
        let rows = p.rows();
        assert_eq!((&**rows[0].0, &**rows[0].1), ("B", "main"));
        assert_eq!(rows.len(), 4);
    }

    #[test]
    fn a_csv_row_is_per_sampled_frame() {
        let mut p = Period { frames: 2, ..Period::default() };
        p.cells.insert(
            ("vertex 2da4beb386509b77, pixel 0123456789abcdef".into(), "1280x720 R8G8B8A8_UNORM + depth D32_FLOAT".into()),
            Cell { us: 4000.0, counts: Counts { draws: 20, dispatches: 0, indirect: 0, records: 0 }, spans: 4 },
        );
        let text = csv_rows(&p, 12.0);
        let header = CSV_HEADER.split(',').count();
        let line = text.lines().next().unwrap();
        assert_eq!(
            line,
            "12.0,2,1,2.0000,100.00,10.0,0.0,0.0,0.0,2.0,200.00,\"vertex+pixel\",\"vertex 2da4beb386509b77, pixel \
             0123456789abcdef\",\"1280x720 R8G8B8A8_UNORM + depth D32_FLOAT\""
        );
        // Quoted fields hold no commas but the shaders'.
        let unquoted: Vec<&str> = line.split('"').step_by(2).collect();
        assert_eq!(unquoted.concat().split(',').count(), header);
    }

    #[test]
    fn targets_are_named_by_format_and_size() {
        let t = |format, width, height| Target { format, width, height };
        assert_eq!(&*targets_label(&[], None), "no targets");
        assert_eq!(&*targets_label(&[None], None), "null targets");
        assert_eq!(
            &*targets_label(&[Some(t(10, 1280, 720)), None, Some(t(28, 1280, 720))], Some(t(20, 1280, 720))),
            "1280x720 R16G16B16A16_FLOAT; null; R8G8B8A8_UNORM + depth D32_FLOAT_S8X24_UINT"
        );
        assert_eq!(&*targets_label(&[], Some(t(40, 2048, 2048))), "2048x2048 depth D32_FLOAT");
        assert_eq!(
            &*targets_label(&[Some(t(26, 640, 360)), Some(t(999, 1280, 720))], None),
            "R11G11B10_FLOAT 640x360; FORMAT_999 1280x720"
        );
        assert_eq!(stages_of("vertex 1, pixel 2, rects"), "vertex+pixel+rects");
        assert_eq!(stages_of("compute 3"), "compute");
    }

    #[test]
    fn a_list_keeps_a_stamp_for_its_end() {
        let mut given = 0;
        let mut rec = Rec::default();
        let mut alloc = |n: u32| {
            let start = given;
            given += n;
            Some(start)
        };
        // The first chunk: FIRST_CHUNK - 1 spans, its last stamp kept.
        let places: Vec<u32> = (0..FIRST_CHUNK).map(|_| rec.place(&mut alloc).unwrap()).collect();
        assert_eq!(places[..FIRST_CHUNK as usize - 1], (0..FIRST_CHUNK - 1).collect::<Vec<_>>()[..]);
        // The next span took a new chunk: the first is resolved as used.
        assert_eq!(places[FIRST_CHUNK as usize - 1], FIRST_CHUNK);
        assert_eq!(rec.runs, [(0, FIRST_CHUNK - 1)]);
        assert_eq!(rec.end_place(), Some(FIRST_CHUNK + 1));
        assert_eq!(rec.runs, [(0, FIRST_CHUNK - 1), (FIRST_CHUNK, 2)]);
        // None left, none given: no span, no end.
        let mut rec = Rec::default();
        assert_eq!(rec.place(|_| None), None);
        assert_eq!(rec.end_place(), None);
        assert!(rec.runs.is_empty());
    }

    #[test]
    fn a_half_is_only_its_samples() {
        // (Samples far from the ones a run could have.)
        let window = 1_000_001;
        OWNER[1].store(window, Ordering::Release);
        NEXT[1].store(0, Ordering::Relaxed);
        assert_eq!(alloc(window, 16), Some(HALF));
        assert_eq!(alloc(window, 16), Some(HALF + 16));
        assert_eq!(alloc(window + 2, 16), None);
        NEXT[1].store(HALF - 8, Ordering::Relaxed);
        assert_eq!(alloc(window, 16), None);
        OWNER[1].store(0, Ordering::Release);
    }
}
