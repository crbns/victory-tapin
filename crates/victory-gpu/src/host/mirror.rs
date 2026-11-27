//! Renderer port #1's mirror (`VICTORY_PORT_MIRROR=1`, only with
//! `VICTORY_PORT_CONSTANTS=1`; off by default): the title's constants read
//! by root constant buffer views out of the card's own memory, the rest of
//! the ported heap left where port #1 put it.
//!
//! Why: with port #1 ([`crate::port`]) the title's 32-bit graphics heap (the
//! 174 MB buffer at 0x34e10000 with its ring of constants) is the PC's memory
//! opened as a heap, and every draw reads it over the bus. Run 20261127-012727
//! (port on, card meter) against 20261127-015019 (port off), matched draws:
//! the title's graphics lists took ~65 ms of the card's time against ~38 ms,
//! while the CPU spent 5-18 ms less preparing. Root constant views are read
//! at the start of every wave of every draw, each read a trip over the bus.
//!
//! What is done: a root constant view the title binds (`draw.rs`
//! `root_view`) into ported memory, in place and on 256 bytes, is pointed at
//! the same offset of a mirror in the card's memory instead, and the list
//! notes the range (from the view's address to 64 KiB on or the end of its
//! buffer: the most a shader can read through it). At submission the ranges
//! of the lists are merged and copied, in bulk, from the ported heap into
//! the mirror by the prelude of the first list that reads them
//! (`HostList::prelude`), on the drawing queue, so everything ahead of it on
//! the queue has run: what earlier submissions' shaders wrote there is in
//! title memory already, as port #1's draws would have found it. Nothing is
//! tracked, hashed, compared or sent piecewise; the CPU's share is a vector
//! push per view and a sort per submission. The mirror is cut into pieces of
//! 2 MiB (each 64 KiB longer, so a view that starts in one fits in it),
//! made when a view first lands in them, kept for good (shortcut), at most
//! `VICTORY_PORT_MIRROR_MB` (192 unless set: all of the 185 MB heap). Its
//! copies' card time shows among the card meter's preludes.
//!
//! What is not redirected, and why: shader views, unordered views, vertex
//! and index buffers and reads by address stay in place, and so do the
//! constant buffers of descriptor tables (those are filled into upload
//! memory on the CPU, as before). The skinning passes write the heap through
//! one view of all of it at places no bound is known of before they ran
//! (`card_steps`); reads of what shaders wrote must see it, and a copy of
//! title bytes over it could not be undone. Constants alone are copied, and
//! nothing but our copies writes the mirror.
//!
//! What it assumes, the same as port #1's fills of descriptor tables' constant
//! buffers (which read title memory on the CPU at submission, before any of
//! the submission runs): the bytes a root constant view reads are the title
//! CPU's, written before it submitted, or written by earlier submissions; not
//! by shaders of the same submission ahead of the draw. Where a shader write
//! into ported memory is declared (`Shadow::gpu_writes`: views in tables and
//! root views; not those picked from the heap by index, which nothing
//! declares in place), the views the same list binds after it are left in
//! place, and the lists after it get their copies behind it: in a call to the
//! queue of their own when the submission is sent ahead, else behind a
//! barrier for all unordered writes. Shortcut: a shader that writes constants
//! through a view picked by index, read by a root view later in the same
//! submission, finds them in place but the draw reads the mirror's older
//! bytes.
//!
//! States: the mirror's pieces are buffers, which start every call to the
//! queue in the common state (decayed); the first copy promotes them, and the
//! prelude leaves them readable as constants, as the lists that read them
//! promote them in a call without a copy. A later copy in the same call moves
//! them back first ([`plan`] follows the calls).

use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use super::*;
use crate::shadow::Shadow;

/// `VICTORY_PORT_MIRROR`: `1` (with `VICTORY_PORT_CONSTANTS=1`) reads root
/// constant views of ported memory out of a mirror in the card's memory (see
/// the file); unset or anything else: off, nothing of this runs.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    // Read once, here: the switch of the mirror.
    *ON.get_or_init(|| {
        let asked = std::env::var("VICTORY_PORT_MIRROR").is_ok_and(|v| v.trim() == "1");
        if asked && !crate::port::on() {
            tracing::warn!("VICTORY_PORT_MIRROR=1 without VICTORY_PORT_CONSTANTS=1: nothing is ported, so nothing is mirrored");
        }
        asked && crate::port::on()
    })
}

/// A piece of the mirror holds the title addresses that start in one of
/// these (and [`TAIL`] more).
const PIECE_BITS: u32 = 21;
const PIECE: u64 = 1 << PIECE_BITS;
/// The most bytes a root constant view reads.
const TAIL: u64 = 64 << 10;
/// Pieces of the ported memory: below 4 GiB.
const PIECES: usize = ((1u64 << 32) >> PIECE_BITS) as usize;
/// Ranges of one piece and source this close are copied as one.
const GAP: u64 = 4 << 10;

const D3D12_RESOURCE_STATE_CONSTANTS: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER;

/// The most bytes of the card's memory the mirror takes
/// (`VICTORY_PORT_MIRROR_MB`, 192 unless set).
fn most() -> u64 {
    static MOST: OnceLock<u64> = OnceLock::new();
    *MOST.get_or_init(|| std::env::var("VICTORY_PORT_MIRROR_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(192) << 20)
}

struct Piece {
    buffer: ID3D12Resource,
    gpu: u64,
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for Piece {}
unsafe impl Sync for Piece {}

/// The pieces, by title address >> [`PIECE_BITS`]; `None`: refused (no
/// room), for good.
static MADE: [OnceLock<Option<Piece>>; PIECES] = [const { OnceLock::new() }; PIECES];

/// Bytes of the card's memory the pieces take.
static MADE_BYTES: AtomicU64 = AtomicU64::new(0);

/// Since the last line: root constant views read from the mirror; left in
/// place behind a shader write of their list; left in place for want of room;
/// root shader views of ported memory (in place); copies, their bytes;
/// submissions with copies; copies behind a declared shader write; calls cut
/// for them.
static STATS: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
const REDIRECTED: usize = 0;
const BEHIND_WRITE: usize = 1;
const NO_ROOM: usize = 2;
const ROOT_SRVS: usize = 3;
const COPIES: usize = 4;
const BYTES: usize = 5;
const SUBMISSIONS: usize = 6;
const AFTER_WRITE: usize = 7;
const CUTS: usize = 8;

/// The piece for title addresses starting in piece `index`, made if it is not.
fn piece(index: usize) -> Option<&'static Piece> {
    MADE.get(index)?
        .get_or_init(|| {
            let bytes = PIECE + TAIL;
            if MADE_BYTES.load(Ordering::Relaxed) + bytes > most() {
                tracing::warn!(index, "renderer port 1's mirror: no room for another piece (VICTORY_PORT_MIRROR_MB); its views are read in place");
                return None;
            }
            let buffer = host()?.uav_buffer(bytes)?;
            let at = (index as u64) << PIECE_BITS;
            name(&buffer, || format!("renderer port 1's mirror of {at:#x}+{bytes:#x}"));
            MADE_BYTES.fetch_add(bytes, Ordering::Relaxed);
            // SAFETY: a live buffer.
            let gpu = unsafe { buffer.GetGPUVirtualAddress() };
            tracing::info!(start = format_args!("{at:#x}"), bytes, "renderer port 1's mirror: a piece in the card's memory");
            Some(Piece { buffer, gpu })
        })
        .as_ref()
}

/// What a list's root constant views read from the mirror.
#[derive(Default)]
pub(super) struct Wanted {
    /// Title address, bytes, source (in `sources`).
    ranges: Vec<(u64, u32, u32)>,
    /// The ported memory's copies the ranges lie in (in place).
    sources: Vec<Arc<Shadow>>,
    /// Whether a shader of the list was declared to write ported memory: the
    /// views bound after that are read in place.
    wrote: bool,
}

/// A shader of `list` writes ported memory at `address` (in place: nothing
/// else of ours is told).
pub(crate) fn wrote(list: &HostList, address: u64) {
    if on() && address < 1 << 32 {
        list.deferred().mirror.wrote = true;
    }
}

/// A root shader view of in-place memory was bound (counted for the line).
pub(crate) fn root_srv(shadow: &Shadow, address: u64) {
    if on() && shadow.in_place() && address < 1 << 32 {
        STATS[ROOT_SRVS].fetch_add(1, Ordering::Relaxed);
    }
}

impl HostList {
    /// A root constant view of `len` bytes at `address` in `shadow`: where in
    /// the mirror the list reads it, if it does (see the file). The range is
    /// noted for the submission's copy.
    pub(crate) fn mirror_constants(&self, shadow: &Arc<Shadow>, address: u64, len: u64) -> Option<u64> {
        if !on() || !shadow.in_place() || !crate::port::wanted(address, len) || len > TAIL {
            return None;
        }
        let index = (address >> PIECE_BITS) as usize;
        if self.deferred().mirror.wrote {
            STATS[BEHIND_WRITE].fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let Some(piece) = piece(index) else {
            STATS[NO_ROOM].fetch_add(1, Ordering::Relaxed);
            return None;
        };
        let mut deferred = self.deferred();
        let wanted = &mut deferred.mirror;
        let source = match wanted.sources.iter().rposition(|s| Arc::ptr_eq(s, shadow)) {
            Some(i) => i,
            None => {
                wanted.sources.push(shadow.clone());
                wanted.sources.len() - 1
            }
        } as u32;
        // (The same view again, draw after draw: once.)
        let range = (address, len as u32, source);
        if wanted.ranges.last() != Some(&range) {
            wanted.ranges.push(range);
        }
        drop(deferred);
        STATS[REDIRECTED].fetch_add(1, Ordering::Relaxed);
        Some(piece.gpu + (address - ((index as u64) << PIECE_BITS)))
    }
}

/// A range to copy: piece, source, title addresses.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Item {
    piece: u32,
    source: u32,
    at: u64,
    end: u64,
}

/// `items` sorted and merged: ranges of the same piece and source that
/// overlap or lie within [`GAP`] of each other become one.
fn merge(items: &mut [Item]) -> Vec<Item> {
    items.sort_unstable_by_key(|i| (i.piece, i.source, i.at));
    let mut out: Vec<Item> = Vec::with_capacity(items.len().min(64));
    for &item in items.iter() {
        match out.last_mut() {
            Some(last) if last.piece == item.piece && last.source == item.source && item.at <= last.end + GAP => {
                last.end = last.end.max(item.end);
            }
            _ => out.push(item),
        }
    }
    out
}

/// Of runs that read the mirror or not, and wrote ported memory or not, the
/// segments: (the run whose prelude copies, the first run, the end), and
/// whether a run before the segment wrote. A segment ends behind a run that
/// wrote; one whose runs read nothing is left out.
fn segments(runs: &[(bool, bool)]) -> Vec<(usize, usize, usize, bool)> {
    let mut out = Vec::new();
    let mut first = 0;
    let mut reader = None;
    let mut after_write = false;
    for (r, &(reads, wrote)) in runs.iter().enumerate() {
        if reads && reader.is_none() {
            reader = Some(r);
        }
        if wrote || r + 1 == runs.len() {
            if let Some(at) = reader {
                out.push((at, first, r + 1, after_write));
            }
            after_write |= wrote;
            first = r + 1;
            reader = None;
        }
    }
    out
}

/// A copy into the mirror.
struct Copy {
    piece: &'static Piece,
    dst: u64,
    source: ID3D12Resource,
    src: u64,
    len: u64,
}

/// What a run's prelude does for the mirror.
pub(super) struct Segment {
    /// The run whose prelude it is.
    run: usize,
    /// A barrier for all unordered writes first: a run of the same call
    /// ahead of it wrote ported memory.
    barrier: bool,
    /// The pieces it writes, and whether each was named before in the same
    /// call (then readable as constants, else common).
    pieces: Vec<(&'static Piece, bool)>,
    copies: Vec<Copy>,
}

/// What a submission does for the mirror.
pub(super) struct Plan {
    segments: Vec<Segment>,
    /// Runs before which another call to the queue begins.
    cuts: Vec<usize>,
}

impl Plan {
    pub(super) fn at(&self, run: usize) -> Option<&Segment> {
        self.segments.iter().find(|s| s.run == run)
    }

    pub(super) fn cuts(&self) -> &[usize] {
        &self.cuts
    }
}

/// The calls a submission of `runs` lists goes in (runs before which one
/// begins): `parts` if it is sent ahead, else one call (each run in its own
/// with `VICTORY_GPU_TIMING`).
pub(super) fn calls(late: bool, parts: &[usize], runs: usize) -> Vec<usize> {
    if late {
        return parts.to_vec();
    }
    #[cfg(feature = "diagnostics")]
    if timing() {
        return (1..runs).collect();
    }
    let _ = runs;
    Vec::new()
}

/// The mirror's copies of a submission of `runs`, sent in calls beginning at
/// `calls`; `late`: the submission is sent ahead, and its calls may be cut
/// ([`Plan::cuts`]). `None`: nothing to do (or the switch is off).
pub(super) fn plan(runs: &[&HostList], calls: &[usize], late: bool) -> Option<Plan> {
    if !on() {
        return None;
    }
    let mut sources: Vec<Arc<Shadow>> = Vec::new();
    let mut asked: Vec<Vec<Item>> = Vec::with_capacity(runs.len());
    let mut kinds = Vec::with_capacity(runs.len());
    for list in runs {
        let deferred = list.deferred();
        let w = &deferred.mirror;
        let local: Vec<u32> = w
            .sources
            .iter()
            .map(|s| match sources.iter().position(|t| Arc::ptr_eq(s, t)) {
                Some(i) => i as u32,
                None => {
                    sources.push(s.clone());
                    (sources.len() - 1) as u32
                }
            })
            .collect();
        let items: Vec<Item> = w
            .ranges
            .iter()
            .map(|&(at, len, source)| Item {
                piece: (at >> PIECE_BITS) as u32,
                source: local[source as usize],
                at,
                end: at + u64::from(len),
            })
            .collect();
        kinds.push((!items.is_empty(), w.wrote));
        asked.push(items);
    }
    let found = segments(&kinds);
    if found.is_empty() {
        return None;
    }
    let mut plan = Plan { segments: Vec::with_capacity(found.len()), cuts: Vec::new() };
    for &(run, first, end, after_write) in &found {
        let mut items: Vec<Item> = asked[first..end].iter().flatten().copied().collect();
        let merged = merge(&mut items);
        let mut copies = Vec::with_capacity(merged.len());
        let mut bytes = 0;
        for item in &merged {
            let index = item.piece as usize;
            // (Made when the view was bound.)
            let Some(piece) = MADE.get(index).and_then(|m| m.get()).and_then(Option::as_ref) else {
                continue;
            };
            let shadow = &sources[item.source as usize];
            let len = item.end - item.at;
            copies.push(Copy {
                piece,
                dst: item.at - ((index as u64) << PIECE_BITS),
                source: shadow.buffer.clone(),
                src: shadow.offset(item.at),
                len,
            });
            bytes += len;
        }
        STATS[COPIES].fetch_add(copies.len() as u64, Ordering::Relaxed);
        STATS[BYTES].fetch_add(bytes, Ordering::Relaxed);
        let cut = after_write && late && run > 0 && !calls.contains(&run);
        if cut {
            plan.cuts.push(run);
            STATS[CUTS].fetch_add(1, Ordering::Relaxed);
        }
        if after_write {
            STATS[AFTER_WRITE].fetch_add(1, Ordering::Relaxed);
        }
        let barrier = after_write && !cut && !calls.contains(&run);
        plan.segments.push(Segment { run, barrier, pieces: Vec::new(), copies });
    }
    STATS[SUBMISSIONS].fetch_add(1, Ordering::Relaxed);
    // The pieces' states, call by call: named before in the same call (by a
    // copy or a read), or common.
    let mut named: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for (r, items) in asked.iter().enumerate() {
        if calls.contains(&r) || plan.cuts.contains(&r) {
            named.clear();
        }
        if let Some(segment) = plan.segments.iter_mut().find(|s| s.run == r) {
            let mut pieces: Vec<(&'static Piece, bool)> = Vec::new();
            for copy in &segment.copies {
                let key = std::ptr::from_ref(copy.piece) as usize;
                if !pieces.iter().any(|(p, _)| std::ptr::eq(*p, copy.piece)) {
                    pieces.push((copy.piece, named.contains(&key)));
                }
            }
            named.extend(pieces.iter().map(|(p, _)| std::ptr::from_ref(*p) as usize));
            segment.pieces = pieces;
        }
        for item in items {
            if let Some(Some(piece)) = MADE.get(item.piece as usize).and_then(|m| m.get()) {
                named.insert(std::ptr::from_ref(piece) as usize);
            }
        }
    }
    Some(plan)
}

impl Segment {
    /// Records the copies into `list` (an open prelude, ahead of its run's
    /// list in the same call).
    pub(super) fn record(&self, list: &ID3D12GraphicsCommandList) {
        if self.copies.is_empty() {
            return;
        }
        let dest = D3D12_RESOURCE_STATE_COPY_DEST;
        let to_dest: Vec<D3D12_RESOURCE_BARRIER> =
            self.pieces.iter().filter(|(_, named)| *named).map(|(p, _)| transition(&p.buffer, D3D12_RESOURCE_STATE_CONSTANTS, dest)).collect();
        let back: Vec<D3D12_RESOURCE_BARRIER> = self.pieces.iter().map(|(p, _)| transition(&p.buffer, dest, D3D12_RESOURCE_STATE_CONSTANTS)).collect();
        // SAFETY: an open list; live buffers (the pieces stay for good, the
        // sources are held by the lists that bound them), the ranges inside
        // them.
        unsafe {
            if self.barrier {
                list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                            pResource: std::mem::ManuallyDrop::new(None),
                        }),
                    },
                }]);
            }
            if !to_dest.is_empty() {
                list.ResourceBarrier(&to_dest);
            }
            for copy in &self.copies {
                list.CopyBufferRegion(&copy.piece.buffer, copy.dst, &copy.source, copy.src, copy.len);
            }
            list.ResourceBarrier(&back);
        }
    }
}

/// For the frame-rate line, beside port #1's.
pub(crate) fn log(frames: f64) {
    if !on() {
        return;
    }
    let s: Vec<f64> = STATS.iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    let made = MADE_BYTES.load(Ordering::Relaxed);
    tracing::info!(
        "renderer port 1's mirror (VICTORY_PORT_MIRROR=1), per frame: {:.0} root constant views of ported memory read from the mirror in the card's memory; \
         {:.0} copies into it ({:.2} MB) in {:.1} submissions, {:.1} of them behind a declared shader write ({:.1} calls cut for those); \
         read in place: {:.0} root constant views bound behind a shader write of their list, {:.0} for want of room, {:.0} root shader views (never \
         mirrored); the mirror: {} pieces, {} MB of the card's memory (at most {} MB, VICTORY_PORT_MIRROR_MB); its copies' card time is among the meter's preludes",
        s[REDIRECTED],
        s[COPIES],
        s[BYTES] / f64::from(1 << 20),
        s[SUBMISSIONS],
        s[AFTER_WRITE],
        s[CUTS],
        s[BEHIND_WRITE],
        s[NO_ROOM],
        s[ROOT_SRVS],
        made / (PIECE + TAIL),
        made >> 20,
        most() >> 20,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(piece: u32, source: u32, at: u64, len: u64) -> Item {
        Item { piece, source, at, end: at + len }
    }

    /// Overlapping and near ranges of one piece and source become one copy;
    /// other pieces, other sources and far ranges stay apart.
    #[test]
    fn ranges_merge_by_piece_and_source() {
        let p = PIECE;
        let mut items = vec![
            item(0, 0, 0x1_0000, 0x100),
            item(0, 0, 0x1_0080, 0x200),
            item(0, 0, 0x1_0280 + GAP, 0x100),
            item(0, 0, 0x4_0000, 0x100),
            item(0, 1, 0x1_0000, 0x100),
            item(1, 0, p + 0x10, TAIL),
            item(0, 0, 0x1_0000, 0x100),
        ];
        let merged = merge(&mut items);
        assert_eq!(
            merged,
            vec![
                Item { piece: 0, source: 0, at: 0x1_0000, end: 0x1_0380 + GAP },
                item(0, 0, 0x4_0000, 0x100),
                item(0, 1, 0x1_0000, 0x100),
                item(1, 0, p + 0x10, TAIL),
            ]
        );
        // A view near a piece's end reaches into its tail: it fits.
        assert!(merged.iter().all(|i| i.end - (u64::from(i.piece) << PIECE_BITS) <= PIECE + TAIL));
        assert!(merge(&mut []).is_empty());
    }

    /// One segment unless a run writes; a segment's copy goes to the first run
    /// that reads; a segment with no readers is left out.
    #[test]
    fn segments_end_behind_writes() {
        // (reads, wrote)
        assert_eq!(segments(&[(false, false), (true, false), (true, false)]), vec![(1, 0, 3, false)]);
        assert_eq!(segments(&[(false, false), (false, false)]), vec![]);
        assert_eq!(
            segments(&[(true, false), (true, true), (false, false), (true, false), (false, true), (false, false)]),
            vec![(0, 0, 2, false), (3, 2, 5, true)]
        );
        // A run that reads and then writes is the last of its segment.
        assert_eq!(segments(&[(true, true), (true, false)]), vec![(0, 0, 1, false), (1, 1, 2, true)]);
        assert_eq!(segments(&[(false, true), (false, true), (true, false)]), vec![(2, 2, 3, true)]);
        assert_eq!(segments(&[]), vec![]);
    }

    /// Sent ahead the calls are the parts; else one (each run its own when
    /// every list is timed).
    #[test]
    fn calls_follow_the_parts() {
        assert_eq!(calls(true, &[2, 5], 7), vec![2, 5]);
        #[cfg(feature = "diagnostics")]
        if timing() {
            return;
        }
        assert!(calls(false, &[2, 5], 7).is_empty());
    }
}
