//! What the card's time goes to, by kind of list (`VICTORY_CARD_METER=1`;
//! off by default, in any build).
//!
//! The card's clock of the frame line (`card_clock_line`) says how long the
//! card had work of ours queued, not which work. Here a list gets one
//! timestamp where it begins and one where it ends, both resolved into a
//! read-back buffer by the list itself at its close; the lengths go to sums
//! by kind. The title's lists are split by the type the title made them
//! with (graphics, compute, copy); the lists the layer adds have kinds of
//! their own: the preludes of state moves (and twin copies, uploads decided
//! at submission), the list that brings copies in the card's memory up to
//! date and hashes their pieces again, the compare after a submission's
//! lists, the steps done on the card (`card_steps`), the fetches of pieces
//! shaders wrote (with the relay, on its copy queue or the drawing queue),
//! the present's copy and the rest of ours (saved pictures, bakes). Inside
//! the title's lists some work of ours gets a pair of its own and is shown
//! as "of which": texture uploads, the clamps of indirect arguments, depth
//! twins' copies, the light stand-ins (`crate::ambient`) and the DLSS
//! upscaling recorded in place of the title's (`crate::streamline`).
//!
//! The pairs are read when the frame-rate line after the one they were
//! recorded under comes (every list has long run by then), so the line and
//! the stats columns are of the second before: right for the usual frame,
//! not for placing one long frame. The copy queues (the relay's, the uploads
//! ahead) run beside the drawing queue on a clock of their own and are
//! summed apart; "busy" is the time some list of the queue was running
//! (pairs that overlap counted once), so the sum by kind may be above it.
//!
//! Cost: two timestamps and a resolve a list (and two more for each piece of
//! ours inside the title's lists): a little card time, and a timestamp may
//! keep the card from starting a list before the one ahead of it ends. Unset,
//! every hook is one cached check.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;

use super::HostList;

/// What a timed list (or a piece of one) is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum Kind {
    /// The title's lists, by the type it made them with.
    TitleGraphics,
    TitleCompute,
    TitleCopy,
    /// Inside a list (the title's mostly): texture uploads recorded there.
    Uploads,
    /// Inside: clamps of indirect arguments (`crate::indirect`).
    Clamps,
    /// Inside: copies between depth textures and their colour twins.
    Twins,
    /// Inside: the light stand-ins (`crate::ambient`).
    Ambient,
    /// A list's prelude: state moves, twin copies, uploads decided at
    /// submission.
    Prelude,
    /// Copies in the card's memory brought up to date and their pieces
    /// hashed again (`Host::card_before`).
    Refresh,
    /// The compare after a submission's lists.
    Compare,
    /// Steps done on the card instead of waiting for flights.
    Steps,
    /// The pieces the compare flagged fetched (`Host::card_back`).
    Fetch,
    /// The same with the relay, on the drawing queue.
    Relay,
    /// The present's copy (with the panel and menu drawn on it).
    Present,
    /// Any other list of ours (saved pictures, bakes, compositions).
    Own,
    /// The relay's fetches on its copy queue.
    CopyRelay,
    /// Texture uploads ahead on their copy queue (`VICTORY_UPLOAD_AHEAD`).
    CopyUploads,
    /// Inside the title's list: the DLSS upscaling recorded in place of the
    /// title's own (`crate::streamline`).
    Dlss,
    /// The card's copies out of title memory into copies in its memory
    /// (`crate::dma`), a list of ours behind the refresh's.
    Dma,
}

const KINDS: usize = 19;

const ALL: [Kind; KINDS] = [
    Kind::TitleGraphics,
    Kind::TitleCompute,
    Kind::TitleCopy,
    Kind::Uploads,
    Kind::Clamps,
    Kind::Twins,
    Kind::Ambient,
    Kind::Prelude,
    Kind::Refresh,
    Kind::Compare,
    Kind::Steps,
    Kind::Fetch,
    Kind::Relay,
    Kind::Present,
    Kind::Own,
    Kind::CopyRelay,
    Kind::CopyUploads,
    Kind::Dlss,
    Kind::Dma,
];

impl Kind {
    /// One of the title's lists of `list_type` (the host's numbering).
    pub(crate) fn title(list_type: u32) -> Kind {
        match list_type {
            2 => Kind::TitleCompute,
            3 => Kind::TitleCopy,
            _ => Kind::TitleGraphics,
        }
    }

    fn from_u8(v: u8) -> Kind {
        ALL.get(usize::from(v)).copied().unwrap_or(Kind::Own)
    }

    /// A piece inside a list: its time is also its list's.
    fn inside(self) -> bool {
        matches!(self, Kind::Uploads | Kind::Clamps | Kind::Twins | Kind::Ambient | Kind::Dlss)
    }

    /// The stats file's column.
    fn column(self) -> &'static str {
        match self {
            Kind::TitleGraphics => "card_title_graphics_ms",
            Kind::TitleCompute => "card_title_compute_ms",
            Kind::TitleCopy => "card_title_copy_ms",
            Kind::Uploads => "card_in_uploads_ms",
            Kind::Clamps => "card_in_clamps_ms",
            Kind::Twins => "card_in_twins_ms",
            Kind::Ambient => "card_in_ambient_ms",
            Kind::Prelude => "card_prelude_ms",
            Kind::Refresh => "card_refresh_hash_ms",
            Kind::Compare => "card_compare_ms",
            Kind::Steps => "card_steps_ms",
            Kind::Fetch => "card_fetch_ms",
            Kind::Relay => "card_relay_ms",
            Kind::Present => "card_present_ms",
            Kind::Own => "card_own_ms",
            Kind::CopyRelay => "card_copyq_relay_ms",
            Kind::CopyUploads => "card_copyq_uploads_ms",
            Kind::Dlss => "card_in_dlss_ms",
            Kind::Dma => "card_dma_refresh_ms",
        }
    }
}

/// The two clocks: the drawing queue's and the copy queues'.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lane {
    Direct = 0,
    Copy = 1,
}

/// Pairs in each lane's ring. A pair is read one to two seconds after its
/// list closed, and its place used again only when the ring comes round.
/// The drawing queue takes up to about 30,000 pairs a second; 262,144 holds
/// some 8 s of that, so the freshness checks (half and a quarter of the
/// ring) keep 2-4 s. Each pair is two timestamps in the heap and 16 bytes
/// of read-back: 4 MiB of each for the drawing queue.
const PAIRS: [u32; 2] = [262_144, 4096];

struct Ring {
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
    /// The read-back buffer's bytes, mapped for good: two ticks a pair.
    mapped: usize,
    /// Ticks a second of the lane's clock.
    frequency: u64,
    pairs: u32,
    /// Pairs taken since the start.
    next: AtomicU64,
}

// SAFETY: host objects (free-threaded) and a mapping read and cleared only
// under `STATE`'s lock, by places no list of the time writes.
unsafe impl Send for Ring {}
// SAFETY: as above.
unsafe impl Sync for Ring {}

static RINGS: OnceLock<[Option<Ring>; 2]> = OnceLock::new();

/// Whether lists are timed (`VICTORY_CARD_METER=1`).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_METER").is_some_and(|v| v == "1"))
}

fn rings() -> Option<&'static [Option<Ring>; 2]> {
    if let Some(rings) = RINGS.get() {
        return Some(rings);
    }
    let host = super::host()?;
    Some(RINGS.get_or_init(|| {
        let direct = make_ring(host, Lane::Direct);
        let copy = make_ring(host, Lane::Copy);
        tracing::info!(
            copy_queues = copy.is_some(),
            "the card's time is measured by kind of list, a timestamp where each list begins and ends (VICTORY_CARD_METER=1)"
        );
        [direct, copy]
    }))
}

fn ring(lane: Lane) -> Option<&'static Ring> {
    rings()?[lane as usize].as_ref()
}

fn make_ring(host: &super::Host, lane: Lane) -> Option<Ring> {
    let device = &host.device;
    let pairs = PAIRS[lane as usize];
    // SAFETY: plain queries and object creation; the buffer is mapped once
    // and stays so.
    unsafe {
        let (kind, frequency) = match lane {
            Lane::Direct => (D3D12_QUERY_HEAP_TYPE_TIMESTAMP, host.queue.GetTimestampFrequency().ok()?),
            Lane::Copy => {
                let mut o3 = D3D12_FEATURE_DATA_D3D12_OPTIONS3::default();
                device
                    .CheckFeatureSupport(
                        D3D12_FEATURE_D3D12_OPTIONS3,
                        (&raw mut o3).cast(),
                        size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS3>() as u32,
                    )
                    .ok()?;
                if !o3.CopyQueueTimestampQueriesSupported.as_bool() {
                    tracing::info!("the copy queues' time is not measured: the card has no timestamps there");
                    return None;
                }
                // (A queue of the type only for its clock's rate.)
                let queue: ID3D12CommandQueue = device
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_COPY, ..Default::default() })
                    .ok()?;
                (D3D12_QUERY_HEAP_TYPE_COPY_QUEUE_TIMESTAMP, queue.GetTimestampFrequency().ok()?)
            }
        };
        let mut heap: Option<ID3D12QueryHeap> = None;
        device
            .CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: kind, Count: pairs * 2, NodeMask: 0 }, &mut heap)
            .ok()?;
        let back = host.read_back_buffer(u64::from(pairs) * 16)?;
        let mut mapped = std::ptr::null_mut();
        back.Map(0, None, Some(&mut mapped)).ok()?;
        if mapped.is_null() || frequency == 0 {
            return None;
        }
        std::ptr::write_bytes(mapped.cast::<u8>(), 0, pairs as usize * 16);
        Some(Ring { heap: heap?, back, mapped: mapped as usize, frequency, pairs, next: AtomicU64::new(0) })
    }
}

/// A pair being recorded: its lane and number, or none.
#[derive(Clone, Copy)]
pub(crate) struct Span {
    lane: Lane,
    number: u64,
}

impl Span {
    const NONE: Span = Span { lane: Lane::Direct, number: u64::MAX };

    fn is_none(self) -> bool {
        self.number == u64::MAX
    }
}

/// A pair recorded and not read yet.
struct Pending {
    lane: Lane,
    kind: Kind,
    place: u32,
    /// The frame-rate line it was recorded under ([`EPOCH`]).
    epoch: u64,
}

/// Frame-rate lines so far.
static EPOCH: AtomicU64 = AtomicU64::new(0);

struct State {
    pending: Vec<Pending>,
    /// The lines' frames and frame times, by epoch, until read.
    frames: std::collections::VecDeque<(u64, f64, f64)>,
}

static STATE: Mutex<State> = Mutex::new(State { pending: Vec::new(), frames: std::collections::VecDeque::new() });

/// A list on `lane` begins here (an open list, recorded on one thread): the
/// pair's first timestamp.
pub(crate) fn begin(list: &ID3D12GraphicsCommandList, lane: Lane) -> Span {
    if !on() {
        return Span::NONE;
    }
    let Some(ring) = ring(lane) else {
        return Span::NONE;
    };
    let number = ring.next.fetch_add(1, Ordering::Relaxed);
    let place = (number % u64::from(ring.pairs)) as u32;
    // SAFETY: an open list of the lane's type and our query heap.
    unsafe { list.EndQuery(&ring.heap, D3D12_QUERY_TYPE_TIMESTAMP, place * 2) };
    Span { lane, number }
}

/// The pair's second timestamp, not resolved yet ([`resolve`]); `None` if
/// there is none or its place may have been taken again.
fn stop(list: &ID3D12GraphicsCommandList, span: Span) -> Option<(&'static Ring, u32)> {
    if span.is_none() {
        return None;
    }
    let ring = ring(span.lane)?;
    // Begun so long ago that the ring may come round to it: not counted.
    if ring.next.load(Ordering::Relaxed).saturating_sub(span.number) > u64::from(ring.pairs / 2) {
        return None;
    }
    let place = (span.number % u64::from(ring.pairs)) as u32;
    // SAFETY: an open list of the lane's type and our query heap.
    unsafe { list.EndQuery(&ring.heap, D3D12_QUERY_TYPE_TIMESTAMP, place * 2 + 1) };
    Some((ring, place))
}

/// Both timestamps of the pair at `place` go to the read-back buffer when
/// the card has run the list, and the pair is read later as `kind`.
fn resolve(list: &ID3D12GraphicsCommandList, lane: Lane, (ring, place): (&Ring, u32), kind: Kind, pending: &mut Vec<Pending>) {
    // SAFETY: an open list, our heap and read-back buffer, the pair's own
    // sixteen bytes of it.
    unsafe {
        list.ResolveQueryData(&ring.heap, D3D12_QUERY_TYPE_TIMESTAMP, place * 2, 2, &ring.back, u64::from(place) * 16);
    }
    pending.push(Pending { lane, kind, place, epoch: EPOCH.load(Ordering::Relaxed) });
}

/// The list ends here (before its close): the pair's second timestamp, and
/// both are read as `kind`.
pub(crate) fn end(list: &ID3D12GraphicsCommandList, span: Span, kind: Kind) {
    let Some(stopped) = stop(list, span) else {
        return;
    };
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    resolve(list, span.lane, stopped, kind, &mut state.pending);
}

/// A piece of ours begins inside `list`: [`inside_end`] closes it.
pub(crate) fn inside(list: &HostList) -> Span {
    begin(&list.list, Lane::Direct)
}

/// The piece begun with [`inside`] ends here; it is resolved when the list
/// closes.
pub(crate) fn inside_end(list: &HostList, span: Span, kind: Kind) {
    if span.is_none() {
        return;
    }
    if let Some(ring) = ring(span.lane) {
        let place = (span.number % u64::from(ring.pairs)) as u32;
        // SAFETY: an open list and our query heap (as `stop`, without the
        // look at the ring: that is made at the close).
        unsafe { list.list.EndQuery(&ring.heap, D3D12_QUERY_TYPE_TIMESTAMP, place * 2 + 1) };
        list.meter_inside.lock().unwrap_or_else(|e| e.into_inner()).push((span.number, kind as u8));
    }
}

impl HostList {
    /// What the list counts as ([`Kind::Own`] unless said).
    pub(crate) fn meter_as(&self, kind: Kind) {
        if on() {
            self.meter_kind.store(kind as u8, Ordering::Relaxed);
        }
    }

    /// The list is open and empty (made or reset): its pair begins.
    pub(super) fn meter_begin(&self) {
        if !on() {
            return;
        }
        self.meter_inside.lock().unwrap_or_else(|e| e.into_inner()).clear();
        let span = begin(&self.list, Lane::Direct);
        self.meter.store(if span.is_none() { 0 } else { span.number + 1 }, Ordering::Relaxed);
    }

    /// An open list kept empty for later (left open for the title's reset,
    /// or idle in the pool): if its pair began so long ago that the ring may
    /// come round to it before the list runs, the list is made again empty
    /// and begins a new one. Only while nothing of it is on the card.
    pub(crate) fn meter_fresh(&self) {
        if !on() {
            return;
        }
        let Some(ring) = ring(Lane::Direct) else {
            return;
        };
        let begun = self.meter.load(Ordering::Relaxed);
        let now = ring.next.load(Ordering::Relaxed);
        if begun != 0 && now.saturating_sub(begun - 1) < u64::from(ring.pairs / 4) {
            return;
        }
        // SAFETY: the list is open and holds nothing but its first stamp;
        // nothing of its allocator is on the card.
        let reset = unsafe {
            let allocator = self.allocator.lock().unwrap_or_else(|e| e.into_inner());
            let allocator = &allocator.0;
            self.list
                .Close()
                .and_then(|()| allocator.Reset())
                .and_then(|()| self.list.Reset(allocator, None))
        };
        if let Err(e) = reset {
            super::fail(format_args!("a host command list did not reset for the card meter ({e})"));
        }
        self.meter_begin();
    }

    /// Before the list closes: the pieces inside it and its own pair are
    /// resolved.
    pub(super) fn meter_end(&self) {
        if !on() {
            return;
        }
        let inside = std::mem::take(&mut *self.meter_inside.lock().unwrap_or_else(|e| e.into_inner()));
        let begun = self.meter.swap(0, Ordering::Relaxed);
        if inside.is_empty() && begun == 0 {
            return;
        }
        let Some(ring) = ring(Lane::Direct) else {
            return;
        };
        let now = ring.next.load(Ordering::Relaxed);
        let fresh = |number: u64| now.saturating_sub(number) <= u64::from(ring.pairs / 2);
        let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
        for (number, kind) in inside {
            if fresh(number) {
                let place = (number % u64::from(ring.pairs)) as u32;
                resolve(&self.list, Lane::Direct, (ring, place), Kind::from_u8(kind), &mut state.pending);
            }
        }
        if begun != 0 {
            let span = Span { lane: Lane::Direct, number: begun - 1 };
            if let Some(stopped) = stop(&self.list, span) {
                resolve(&self.list, Lane::Direct, stopped, Kind::from_u8(self.meter_kind.load(Ordering::Relaxed)), &mut state.pending);
            }
        }
    }
}

/// What the pairs of one second came to, per frame.
pub(super) struct Taken {
    /// Milliseconds a frame by kind, in [`ALL`]'s order.
    ms: [f64; KINDS],
    /// Milliseconds a frame some list of the lane ran.
    busy: [f64; 2],
    frames: f64,
    frame_ms: f64,
    /// Pairs the card never wrote (lists closed and not run, or not yet).
    unread: u64,
    copy_lane: bool,
}

impl Taken {
    /// Milliseconds a frame in the title's graphics and compute lists (for
    /// the pass meter's coverage, `super::passmeter`).
    pub(super) fn title_ms(&self) -> f64 {
        self.ms[Kind::TitleGraphics as usize] + self.ms[Kind::TitleCompute as usize]
    }
}

/// Microseconds between two timestamps of a clock of `frequency` ticks a
/// second; `None` if not written, or not the right way round.
fn micros(begin: u64, end: u64, frequency: u64) -> Option<f64> {
    if begin == 0 || end < begin || frequency == 0 {
        return None;
    }
    // (A stale second stamp from the ring's last round cannot add hours.)
    Some(((end - begin) as f64 * 1e6 / frequency as f64).min(1e7))
}

/// Ticks covered by `spans` (begin, end), each tick once.
fn covered(mut spans: Vec<(u64, u64)>) -> u64 {
    spans.sort_unstable();
    let mut total = 0;
    let mut current: Option<(u64, u64)> = None;
    for (a, b) in spans {
        match current.as_mut() {
            Some(c) if a <= c.1 => c.1 = c.1.max(b),
            _ => {
                if let Some(c) = current.replace((a, b)) {
                    total += c.1 - c.0;
                }
            }
        }
    }
    total + current.map_or(0, |c| c.1 - c.0)
}

/// At a frame-rate line of `frames` frames of `frame_ms`: the pairs recorded
/// under the line before are read. `None` if off, or nothing to say yet.
pub(super) fn take(frames: f64, frame_ms: f64) -> Option<Taken> {
    if !on() {
        return None;
    }
    let rings = RINGS.get()?;
    let epoch = EPOCH.fetch_add(1, Ordering::Relaxed);
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    state.frames.push_back((epoch, frames, frame_ms));
    let target = epoch.checked_sub(1)?;
    let mut sums = [0.0; KINDS];
    let mut spans: [Vec<(u64, u64)>; 2] = [Vec::new(), Vec::new()];
    let mut unread = 0;
    let pending = std::mem::take(&mut state.pending);
    for p in pending {
        if p.epoch > target {
            state.pending.push(p);
            continue;
        }
        let Some(ring) = rings[p.lane as usize].as_ref() else {
            continue;
        };
        // SAFETY: the pair's sixteen bytes of the mapped read-back buffer;
        // its list ran a second ago or never, and the place is not taken
        // again before the ring comes round.
        let (begin, end) = unsafe {
            let at = (ring.mapped as *mut u64).add(p.place as usize * 2);
            let read = (at.read_volatile(), at.add(1).read_volatile());
            at.write_volatile(0);
            at.add(1).write_volatile(0);
            read
        };
        let Some(us) = micros(begin, end, ring.frequency) else {
            unread += 1;
            continue;
        };
        sums[p.kind as usize] += us;
        if !p.kind.inside() {
            spans[p.lane as usize].push((begin, end));
        }
    }
    // The frames of that line.
    let mut of = None;
    while let Some(&(e, f, ms)) = state.frames.front() {
        if e > target {
            break;
        }
        state.frames.pop_front();
        if e == target {
            of = Some((f, ms));
        }
    }
    let (frames, frame_ms) = of?;
    if frames <= 0.0 {
        return None;
    }
    let per_frame = |us: f64| us / 1e3 / frames;
    let busy = [0, 1].map(|lane| match rings[lane].as_ref() {
        Some(ring) => per_frame(covered(std::mem::take(&mut spans[lane])) as f64 * 1e6 / ring.frequency as f64),
        None => 0.0,
    });
    Some(Taken { ms: sums.map(per_frame), busy, frames, frame_ms, unread, copy_lane: rings[1].is_some() })
}

/// The line next to the frame-rate line.
pub(super) fn log(taken: &Taken) {
    let ms = |kind: Kind| taken.ms[kind as usize];
    let sum = |kinds: &[Kind]| kinds.iter().map(|&k| ms(k)).sum::<f64>();
    let direct: f64 = ALL.iter().filter(|k| !k.inside() && !matches!(k, Kind::CopyRelay | Kind::CopyUploads)).map(|&k| ms(k)).sum();
    let titles = sum(&[Kind::TitleGraphics, Kind::TitleCompute, Kind::TitleCopy]);
    let ours = direct - titles;
    let copy = if taken.copy_lane {
        format!(
            "copy queues: relay fetches {:.2}, uploads ahead {:.2}, busy {:.1} ms",
            ms(Kind::CopyRelay),
            ms(Kind::CopyUploads),
            taken.busy[1]
        )
    } else {
        "copy queues: not measured (no timestamps there)".to_string()
    };
    tracing::info!(
        "card time per frame by kind (VICTORY_CARD_METER, the second before, {:.0} frames of {:.1} ms): title graphics {:.1} ms, \
         title compute {:.1}, title copy {:.2} (in the title's lists, of ours: texture uploads {:.2}, argument clamps {:.2}, \
         depth twins {:.2}, light stand-ins {:.2}, DLSS {:.2}); ours {:.1}: refresh+hash {:.2}, DMA refresh {:.2}, compare {:.2}, preludes {:.2}, card steps \
         {:.2}, fetches {:.2}, relay fetches {:.2}, present {:.2}, other {:.2}; direct queue: lists {:.1} ms, busy {:.1} of the \
         frame's {:.1} ({:.0}%); {copy}; {} stamps not written",
        taken.frames,
        taken.frame_ms,
        ms(Kind::TitleGraphics),
        ms(Kind::TitleCompute),
        ms(Kind::TitleCopy),
        ms(Kind::Uploads),
        ms(Kind::Clamps),
        ms(Kind::Twins),
        ms(Kind::Ambient),
        ms(Kind::Dlss),
        ours,
        ms(Kind::Refresh),
        ms(Kind::Dma),
        ms(Kind::Compare),
        ms(Kind::Prelude),
        ms(Kind::Steps),
        ms(Kind::Fetch),
        ms(Kind::Relay),
        ms(Kind::Present),
        ms(Kind::Own),
        direct,
        taken.busy[0],
        taken.frame_ms,
        if taken.frame_ms > 0.0 { 100.0 * taken.busy[0] / taken.frame_ms } else { 0.0 },
        taken.unread
    );
}

/// The stats file's columns, after its others.
pub(super) fn columns() -> String {
    let mut text: Vec<&str> = ALL.iter().map(|k| k.column()).collect();
    text.extend(["card_direct_busy_ms", "card_copyq_busy_ms"]);
    text.join(",")
}

/// A row's fields for [`columns`], each after a comma; empty without a
/// reading.
pub(super) fn fields_of(taken: Option<&Taken>) -> String {
    use std::fmt::Write as _;
    let mut line = String::new();
    match taken {
        Some(t) => {
            for v in t.ms.iter().chain(&t.busy[..1]) {
                let _ = write!(line, ",{v:.2}");
            }
            if t.copy_lane {
                let _ = write!(line, ",{:.2}", t.busy[1]);
            } else {
                line.push(',');
            }
        }
        None => line.push_str(&",".repeat(KINDS + 2)),
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_are_in_their_order() {
        for (i, k) in ALL.iter().enumerate() {
            assert_eq!(*k as usize, i);
            assert_eq!(Kind::from_u8(i as u8), *k);
        }
        assert_eq!(Kind::from_u8(200), Kind::Own);
        assert_eq!(Kind::title(0), Kind::TitleGraphics);
        assert_eq!(Kind::title(2), Kind::TitleCompute);
        assert_eq!(Kind::title(3), Kind::TitleCopy);
    }

    #[test]
    fn a_pairs_length_is_in_microseconds_of_its_clock() {
        assert_eq!(micros(1_000, 11_000, 10_000_000), Some(1_000.0));
        assert_eq!(micros(0, 5, 1_000), None);
        assert_eq!(micros(9, 5, 1_000), None);
        assert_eq!(micros(1, 2, 0), None);
        assert_eq!(micros(1, u64::MAX, 1), Some(1e7));
    }

    #[test]
    fn overlapping_lists_count_once() {
        assert_eq!(covered(vec![]), 0);
        assert_eq!(covered(vec![(10, 20), (15, 30), (40, 50), (41, 42)]), 30);
        assert_eq!(covered(vec![(40, 50), (10, 20)]), 20);
    }

    /// With `VICTORY_CARD_METER=1` (else nothing is tested): a list of ours
    /// that copies 64 MB on the card is read a line later, as its kind.
    #[test]
    fn a_list_run_on_the_card_is_read_a_line_later() {
        use windows::Win32::System::Threading::{INFINITE, WaitForSingleObject};
        use windows::core::Interface;
        let Some(host) = super::super::host() else {
            return;
        };
        if !on() {
            return;
        }
        let size = 64 << 20;
        let (Some(from), Some(to)) = (host.uav_buffer(size), host.uav_buffer(size)) else {
            return;
        };
        let list = host.new_list().unwrap();
        list.meter_as(Kind::Steps);
        // SAFETY: an open list and live buffers; the submission is waited
        // for under the host's lock, as `stamps`' test does.
        unsafe {
            list.list.CopyBufferRegion(&to, 0, &from, 0, size);
            list.close();
            let mut submitted = host.submitted.lock().unwrap_or_else(|e| e.into_inner());
            *submitted += 1;
            host.queue.ExecuteCommandLists(&[Some(list.list.cast().unwrap())]);
            host.queue.Signal(&host.fence, *submitted).unwrap();
            host.fence.SetEventOnCompletion(*submitted, host.event).unwrap();
            WaitForSingleObject(host.event, INFINITE);
        }
        let _ = take(1.0, 10.0);
        let taken = take(1.0, 10.0).expect("a reading of the line before");
        assert!(taken.ms[Kind::Steps as usize] > 0.0, "{:?}", taken.ms);
        assert!(taken.ms[Kind::Steps as usize] < 100.0, "{:?}", taken.ms);
        assert!(taken.busy[0] >= taken.ms[Kind::Steps as usize]);
    }

    #[test]
    fn a_row_has_a_field_for_each_column() {
        let columns = columns().split(',').count();
        assert_eq!(columns, KINDS + 2);
        assert_eq!(fields_of(None).matches(',').count(), columns);
        let taken = Taken { ms: [1.0; KINDS], busy: [2.0, 3.0], frames: 30.0, frame_ms: 33.3, unread: 0, copy_lane: false };
        let text = fields_of(Some(&taken));
        assert_eq!(text.matches(',').count(), columns);
        assert!(text.ends_with(",2.00,"));
    }
}
