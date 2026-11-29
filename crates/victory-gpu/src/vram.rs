//! What lies in the card's memory, object by object
//! (`VICTORY_VRAM_SNAPSHOT=<seconds>`; off by default).
//!
//! The texture stats line (`crate::texstats`) splits the card's use into a
//! few kinds from counters, and some of those count what was ever made,
//! not what is alive (`crate::host::MADE`: run 20261128-022832 printed
//! "buffers the CPU maps on the card 1440 MB (9859 made)", the bytes of
//! every card buffer made since the start). Here every heap, buffer,
//! texture and descriptor heap of ours that matters is noted when it is
//! made, with its kind, and leaves the ledger when the system frees it (an
//! object of ours the D3D12 object holds as private data says so, as in
//! `crate::book` and `crate::pool`). A snapshot then writes:
//!
//! - `vram-<n>-<seconds>s.csv` in the run's folder (the folder of
//!   `VICTORY_STATS`, else the one above `VICTORY_SHOTS`, else
//!   `VICTORY_VRAM_DIR`, else the working folder): one row per object, with
//!   its kind, where it lies (card or PC, inside a texture block or not),
//!   bytes, dimensions, format and levels of textures, the title address
//!   and bytes it copies, the frame it was made, the frames since it was
//!   last asked for (title textures and title buffer copies), the residency
//!   priority given to it, and for texture blocks what is free in them;
//! - a few rows a snapshot in `vram-summary.csv` (totals by kind, the
//!   system's budget and use, and what of the use no object of ours
//!   accounts for: "unaccounted");
//! - one line in the log: the ten biggest kinds and the twenty biggest
//!   objects.
//!
//! `VICTORY_VRAM_SNAPSHOT=30`: every 30 s, and when F9 is pressed with one
//! of our windows in front. `=0` or `=key`: on F9 only. The ledger costs a
//! lock and a small allocation per object made while it is on and nothing
//! when off; a snapshot runs on a thread of its own (some milliseconds for
//! the walk of title textures and copies, under their locks).
//!
//! Not counted (they show in "unaccounted"): the driver's own memory
//! (pipelines' code, command allocators, ray structures the driver keeps),
//! resources the upscalers make for themselves (DLSS's own, inside
//! Streamline) and of debugging, and what the D3D12 runtime rounds up
//! beyond `GetResourceAllocationInfo`. Counted since r31: the swap chain's
//! buffers (their bytes, "swap chain buffer") and the pipelines alive (their
//! count alone, "pipeline": what the driver keeps of each is not known; the
//! count beside "unaccounted" across snapshots is what can be weighed).

use std::collections::HashMap;
use std::ffi::c_void;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

/// What an object of ours is.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub(crate) enum Kind {
    TitleTexture,
    RenderTarget,
    Depth,
    UnorderedTexture,
    OtherTitleTexture,
    DepthTwin,
    CardCopy,
    CardCopyHashes,
    WcBar,
    Arena,
    CardWindow,
    BuffersAhead,
    TitleBufferPc,
    CpuSide,
    Upload,
    Staging,
    Readback,
    DescriptorHeap,
    ViewMap,
    TextureBlock,
    TileHeap,
    Indirect,
    Ambient,
    Upscaler,
    SwapChain,
    Pipeline,
    CardBuffer,
    MappedCardBuffer,
    SharedBuffer,
    Other,
}

const KINDS: usize = Kind::Other as usize + 1;

impl Kind {
    const ALL: [Kind; KINDS] = [
        Kind::TitleTexture,
        Kind::RenderTarget,
        Kind::Depth,
        Kind::UnorderedTexture,
        Kind::OtherTitleTexture,
        Kind::DepthTwin,
        Kind::CardCopy,
        Kind::CardCopyHashes,
        Kind::WcBar,
        Kind::Arena,
        Kind::CardWindow,
        Kind::BuffersAhead,
        Kind::TitleBufferPc,
        Kind::CpuSide,
        Kind::Upload,
        Kind::Staging,
        Kind::Readback,
        Kind::DescriptorHeap,
        Kind::ViewMap,
        Kind::TextureBlock,
        Kind::TileHeap,
        Kind::Indirect,
        Kind::Ambient,
        Kind::Upscaler,
        Kind::SwapChain,
        Kind::Pipeline,
        Kind::CardBuffer,
        Kind::MappedCardBuffer,
        Kind::SharedBuffer,
        Kind::Other,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Kind::TitleTexture => "title texture",
            Kind::RenderTarget => "render target",
            Kind::Depth => "depth",
            Kind::UnorderedTexture => "unordered texture",
            Kind::OtherTitleTexture => "title texture the host writes (no target flags)",
            Kind::DepthTwin => "depth twin",
            Kind::CardCopy => "card copy of title buffer",
            Kind::CardCopyHashes => "card copy hashes (before)",
            Kind::WcBar => "WC-BAR mapped title buffer",
            Kind::Arena => "memory by address (arenas)",
            Kind::CardWindow => "card copy of a window",
            Kind::BuffersAhead => "buffer made ahead",
            Kind::TitleBufferPc => "title buffer copy in PC memory",
            Kind::CpuSide => "CPU side of a card copy",
            Kind::Upload => "upload buffer",
            Kind::Staging => "texture staging block",
            Kind::Readback => "readback buffer",
            Kind::DescriptorHeap => "descriptor heap",
            Kind::ViewMap => "view map",
            Kind::TextureBlock => "texture block",
            Kind::TileHeap => "tile heap",
            Kind::Indirect => "indirect",
            Kind::Ambient => "ambient light pass",
            Kind::Upscaler => "upscaler or frame generation texture",
            Kind::SwapChain => "swap chain buffer",
            Kind::Pipeline => "pipeline (count only: the driver's code for it is not known)",
            Kind::CardBuffer => "card buffer (other)",
            Kind::MappedCardBuffer => "card buffer the CPU maps (other)",
            Kind::SharedBuffer => "PC buffer the card reads (other)",
            Kind::Other => "other",
        }
    }

    /// Whether a kind is one the makers in `crate::host` give and a caller
    /// may name better: a later name replaces it, a generic one never
    /// replaces a better one.
    fn generic(self) -> bool {
        matches!(self, Kind::CardBuffer | Kind::MappedCardBuffer | Kind::SharedBuffer | Kind::Upload | Kind::Readback | Kind::Other)
    }
}

/// One object in the ledger.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Entry {
    id: u64,
    pub(crate) kind: Option<Kind>,
    pub(crate) bytes: u64,
    /// In the card's own memory (else the PC's).
    pub(crate) local: bool,
    /// Placed in a texture block: its bytes are the block's.
    pub(crate) in_block: bool,
    pub(crate) width: u64,
    pub(crate) height: u32,
    pub(crate) depth: u32,
    pub(crate) mips: u32,
    pub(crate) format: u32,
    pub(crate) flags: u32,
    /// The title memory it copies or stands for, and its bytes (0: none).
    pub(crate) title: u64,
    pub(crate) title_bytes: u64,
    pub(crate) made_frame: u64,
    pub(crate) made_ms: u64,
    /// The residency priority given (0: none given, the system's normal).
    pub(crate) priority: u32,
    /// Evicted by us (`VICTORY_TARGET_EVICT`): written "no" in the
    /// snapshot's `resident` column. Its bytes are still counted.
    pub(crate) evicted: bool,
}

impl Entry {
    fn kind(&self) -> Kind {
        self.kind.unwrap_or(Kind::Other)
    }
}

#[derive(Default)]
struct Ledger {
    next: u64,
    live: HashMap<usize, Entry>,
    /// Since the start, by kind: made, gone, and the bytes gone.
    made: [u64; KINDS],
    gone: [u64; KINDS],
    gone_bytes: [u64; KINDS],
}

static LEDGER: Mutex<Option<Ledger>> = Mutex::new(None);

fn with<T>(f: impl FnOnce(&mut Ledger) -> T) -> T {
    f(LEDGER.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Ledger::default))
}

/// `VICTORY_VRAM_SNAPSHOT`: `None` off; `Some(0)` on F9 only; else every
/// so many seconds (and on F9).
fn every() -> Option<u64> {
    static EVERY: OnceLock<Option<u64>> = OnceLock::new();
    *EVERY.get_or_init(|| parse_every(std::env::var("VICTORY_VRAM_SNAPSHOT").ok().as_deref()))
}

fn parse_every(value: Option<&str>) -> Option<u64> {
    let v = value?.trim();
    if v.is_empty() || v.eq_ignore_ascii_case("off") {
        return None;
    }
    if v.eq_ignore_ascii_case("key") {
        return Some(0);
    }
    v.parse::<u64>().ok()
}

/// Whether objects are noted.
pub(crate) fn on() -> bool {
    #[cfg(test)]
    if FORCED.load(Relaxed) {
        return true;
    }
    every().is_some()
}

/// Tests that want the ledger.
#[cfg(test)]
static FORCED: AtomicBool = AtomicBool::new(false);

// The object an object of ours holds, released when the system frees it.
#[repr(C)]
struct Notice {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    object: usize,
    id: u64,
}

struct Methods([*const (); 3]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}
static NOTICE: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

unsafe extern "system" fn query(this: *mut c_void, iid: *const windows::core::GUID, out: *mut *mut c_void) -> windows::core::HRESULT {
    use windows::core::Interface;
    // SAFETY: COM's arguments.
    unsafe {
        if out.is_null() {
            return windows::core::HRESULT(0x8000_4003_u32 as i32);
        }
        if iid.as_ref().is_some_and(|iid| *iid == windows::core::IUnknown::IID) {
            add_ref(this);
            *out = this;
            return windows::core::HRESULT(0);
        }
        *out = std::ptr::null_mut();
    }
    windows::core::HRESULT(0x8000_4002_u32 as i32)
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: one of ours, alive while a reference to it is.
    unsafe { (*this.cast::<Notice>()).references.fetch_add(1, Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Notice>()).references.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Notice>());
            with(|l| l.remove(gone.object, gone.id));
        }
        left
    }
}

impl Ledger {
    /// Adds `entry` for `object` or names the one there; whether it is new
    /// (it then needs its notice).
    fn note(&mut self, object: usize, mut entry: Entry) -> Option<u64> {
        if let Some(there) = self.live.get_mut(&object) {
            there.merge(entry);
            return None;
        }
        self.next += 1;
        entry.id = self.next;
        self.made[entry.kind() as usize] += 1;
        self.live.insert(object, entry);
        Some(self.next)
    }

    fn remove(&mut self, object: usize, id: u64) {
        if self.live.get(&object).is_some_and(|e| e.id == id)
            && let Some(e) = self.live.remove(&object)
        {
            self.gone[e.kind() as usize] += 1;
            self.gone_bytes[e.kind() as usize] += e.bytes;
        }
    }
}

impl Entry {
    /// What `newer` says of the same object: its kind if better, its title
    /// address if one, sizes it knows, the block it lies in.
    fn merge(&mut self, newer: Entry) {
        let better = match (self.kind, newer.kind) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(old), Some(new)) => !new.generic() || old.generic(),
        };
        if better {
            self.kind = newer.kind;
        }
        if newer.title != 0 {
            self.title = newer.title;
        }
        if newer.title_bytes != 0 {
            self.title_bytes = newer.title_bytes;
        }
        if newer.bytes != 0 && !self.in_block {
            self.bytes = newer.bytes;
        }
        if newer.in_block {
            self.in_block = true;
            self.bytes = newer.bytes;
        }
        if newer.priority != 0 {
            self.priority = newer.priority;
        }
    }
}

/// Notes `object` (a D3D12 object: heap, resource, descriptor heap) with
/// what is known of it.
fn note(object: &impl windows::core::Interface, entry: Entry) {
    use windows::core::Interface;
    const KEY: windows::core::GUID = windows::core::GUID::from_u128(0x8b6e3d21_4c7a_4f0e_9d52_13a7c0e6f4b9);
    let raw = object.as_raw() as usize;
    let Some(id) = with(|l| l.note(raw, entry)) else { return };
    let Ok(d3d) = object.cast::<windows::Win32::Graphics::Direct3D12::ID3D12Object>() else {
        with(|l| l.remove(raw, id));
        return;
    };
    let notice = Box::into_raw(Box::new(Notice { methods: &NOTICE.0, references: AtomicU32::new(1), object: raw, id }));
    // SAFETY: a COM object of ours with one reference, which this drops at
    // the end; the object takes its own.
    unsafe {
        let notice = windows::core::IUnknown::from_raw(notice.cast());
        if d3d.SetPrivateDataInterface(&KEY, &notice).is_err() {
            // Not told when it goes: left out (forgotten, so that its
            // release does not take the ledger's lock here for nothing).
            std::mem::forget(notice);
            with(|l| l.remove(raw, id));
        }
    }
}

/// What a resource is, from its description and heap: bytes (`bytes` if
/// known, else asked), where it lies, its sizes.
fn described(resource: &windows::Win32::Graphics::Direct3D12::ID3D12Resource, kind: Option<Kind>, bytes: Option<u64>) -> Entry {
    use windows::Win32::Graphics::Direct3D12::*;
    // SAFETY: plain queries on a live resource.
    let desc = unsafe { resource.GetDesc() };
    let mut props = D3D12_HEAP_PROPERTIES::default();
    // SAFETY: as above; a reserved resource has no heap (an error).
    let committed = unsafe { resource.GetHeapProperties(Some(&mut props), None) }.is_ok();
    let local = !committed
        || match props.Type {
            D3D12_HEAP_TYPE_UPLOAD | D3D12_HEAP_TYPE_READBACK => false,
            D3D12_HEAP_TYPE_CUSTOM => props.MemoryPoolPreference != D3D12_MEMORY_POOL_L0,
            _ => true,
        };
    let buffer = desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER;
    let bytes = match bytes {
        Some(b) => b,
        // (Its tiles are counted with the tile heaps.)
        None if !committed => 0,
        None if buffer => desc.Width.next_multiple_of(1 << 16),
        None => crate::host::made_host()
            // SAFETY: a plain query of a valid description.
            .map(|h| unsafe { h.device.GetResourceAllocationInfo(0, &[desc]) }.SizeInBytes)
            .filter(|&b| b != u64::MAX)
            .unwrap_or(0),
    };
    Entry {
        kind,
        bytes,
        local,
        width: desc.Width,
        height: if buffer { 0 } else { desc.Height },
        depth: if buffer { 0 } else { u32::from(desc.DepthOrArraySize) },
        mips: if buffer { 0 } else { u32::from(desc.MipLevels) },
        format: desc.Format.0 as u32,
        flags: desc.Flags.0 as u32,
        made_frame: crate::frame::current(),
        made_ms: crate::host::now_ms(),
        ..Entry::default()
    }
}

/// A resource of ours was made, or is named better: `kind`, the title
/// memory it copies (`title`, 0: none).
pub(crate) fn resource(resource: &windows::Win32::Graphics::Direct3D12::ID3D12Resource, kind: Kind, title: u64) {
    if !on() {
        return;
    }
    named(resource, kind, title, 0, None);
}

/// [`resource`] with the title bytes it copies, and its own bytes if known
/// (asked of the system otherwise, once, when it is first noted).
pub(crate) fn named(
    resource: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    kind: Kind,
    title: u64,
    title_bytes: u64,
    bytes: Option<u64>,
) {
    use windows::core::Interface;
    if !on() {
        return;
    }
    let raw = resource.as_raw() as usize;
    // Named again: no queries.
    let known = with(|l| {
        l.live.get_mut(&raw).map(|there| {
            there.merge(Entry { kind: Some(kind), title, title_bytes, bytes: bytes.unwrap_or(0), ..Entry::default() });
        })
    });
    if known.is_some() {
        return;
    }
    let mut entry = described(resource, Some(kind), bytes);
    entry.title = title;
    entry.title_bytes = title_bytes;
    note(resource, entry);
}

/// A texture was placed in a texture block (`crate::pool`): its `bytes`
/// are the piece's, counted with the block.
pub(crate) fn placed(resource: &windows::Win32::Graphics::Direct3D12::ID3D12Resource, bytes: u64) {
    if !on() {
        return;
    }
    let mut entry = described(resource, None, Some(bytes));
    entry.in_block = true;
    entry.local = true;
    note(resource, entry);
}

/// A heap of ours was made (texture blocks, tile heaps).
pub(crate) fn heap(heap: &windows::Win32::Graphics::Direct3D12::ID3D12Heap, kind: Kind) {
    use windows::Win32::Graphics::Direct3D12::*;
    if !on() {
        return;
    }
    // SAFETY: a live heap.
    let desc = unsafe { heap.GetDesc() };
    let local = match desc.Properties.Type {
        D3D12_HEAP_TYPE_UPLOAD | D3D12_HEAP_TYPE_READBACK => false,
        D3D12_HEAP_TYPE_CUSTOM => desc.Properties.MemoryPoolPreference != D3D12_MEMORY_POOL_L0,
        _ => true,
    };
    note(
        heap,
        Entry {
            kind: Some(kind),
            bytes: desc.SizeInBytes,
            local,
            made_frame: crate::frame::current(),
            made_ms: crate::host::now_ms(),
            ..Entry::default()
        },
    );
}

/// A descriptor heap of ours was made: `count` descriptors of `step` bytes,
/// shader visible (on the card) or not.
pub(crate) fn descriptors(heap: &windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap, kind: Kind, count: u32, step: u32, visible: bool) {
    if !on() {
        return;
    }
    note(
        heap,
        Entry {
            kind: Some(kind),
            bytes: u64::from(count) * u64::from(step),
            local: visible,
            width: u64::from(count),
            made_frame: crate::frame::current(),
            made_ms: crate::host::now_ms(),
            ..Entry::default()
        },
    );
}

/// A pipeline was made (`crate::pipeline::library::pipeline`): counted, with
/// no bytes. The driver keeps each one's code in the card's memory, which no
/// call tells; the count beside "unaccounted" across snapshots is what can
/// be weighed of it. Not written in the per-object rows.
pub(crate) fn pipeline(pipeline: &windows::Win32::Graphics::Direct3D12::ID3D12PipelineState) {
    if !on() {
        return;
    }
    note(
        pipeline,
        Entry {
            kind: Some(Kind::Pipeline),
            local: true,
            made_frame: crate::frame::current(),
            made_ms: crate::host::now_ms(),
            ..Entry::default()
        },
    );
}

/// `object` was given residency priority `priority` (`crate::host::keep_high`).
pub(crate) fn priority(object: usize, priority: u32) {
    if !on() {
        return;
    }
    with(|l| {
        if let Some(e) = l.live.get_mut(&object) {
            e.priority = priority;
        }
    });
}

/// `object` was evicted (`crate::resource`, `VICTORY_TARGET_EVICT`) or made
/// resident again.
pub(crate) fn evicted(object: usize, evicted: bool) {
    if !on() {
        return;
    }
    with(|l| {
        if let Some(e) = l.live.get_mut(&object) {
            e.evicted = evicted;
        }
    });
}

/// Bytes of live objects of `kinds` (for the texture stats line), if the
/// ledger is kept.
pub(crate) fn live_bytes(kinds: &[Kind]) -> Option<[u64; 2]> {
    if !on() {
        return None;
    }
    Some(with(|l| {
        l.live.values().filter(|e| kinds.contains(&e.kind())).fold([0, 0], |[n, b], e| [n + 1, b + e.bytes])
    }))
}

// ---------------------------------------------------------------- snapshot

/// A texture block as `crate::pool` sees it: bytes free in it (resting
/// pieces not counted), the longest free range, bytes resting (given back,
/// not usable for 2.5 s).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct BlockFill {
    pub(crate) free: u64,
    pub(crate) longest: u64,
    pub(crate) resting: u64,
}

/// Totals of one kind in one snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Total {
    count: u64,
    card: u64,
    in_blocks: u64,
    pc: u64,
}

/// The totals by kind of `entries`, and the card's and the PC's sums
/// (objects in blocks are not added: their block is).
fn totals<'a>(entries: impl Iterator<Item = &'a Entry>) -> ([Total; KINDS], u64, u64) {
    let mut t = [Total::default(); KINDS];
    let (mut card, mut pc) = (0, 0);
    for e in entries {
        let k = &mut t[e.kind() as usize];
        k.count += 1;
        if e.in_block {
            k.in_blocks += e.bytes;
        } else if e.local {
            k.card += e.bytes;
            card += e.bytes;
        } else {
            k.pc += e.bytes;
            pc += e.bytes;
        }
    }
    (t, card, pc)
}

/// Of objects asked for (title textures, title buffer copies): bytes by
/// frames since they were last asked for: within 30, 300, 3,000, more, and
/// never asked since they were noted.
fn age_buckets(ages: impl Iterator<Item = (Option<u64>, u64)>) -> [u64; 5] {
    let mut b = [0u64; 5];
    for (age, bytes) in ages {
        let i = match age {
            Some(0..=30) => 0,
            Some(31..=300) => 1,
            Some(301..=3000) => 2,
            Some(_) => 3,
            None => 4,
        };
        b[i] += bytes;
    }
    b
}

/// Of host textures the host writes (targets, depth, unordered access),
/// those that share their title address with another: count and bytes.
/// The console has one memory there; we have a texture each.
fn shared_title_addresses<'a>(entries: impl Iterator<Item = &'a Entry>) -> (u64, u64) {
    let mut by: HashMap<u64, (u64, u64)> = HashMap::new();
    for e in entries {
        if e.title != 0 && matches!(e.kind(), Kind::RenderTarget | Kind::Depth | Kind::UnorderedTexture | Kind::OtherTitleTexture) {
            let s = by.entry(e.title).or_default();
            s.0 += 1;
            s.1 += e.bytes;
        }
    }
    by.values().filter(|s| s.0 > 1).fold((0, 0), |(n, b), s| (n + s.0, b + s.1))
}

/// What buffers of title memory take beyond the title's bytes (rounded up
/// to 64 KiB): of card copies and WC-BAR buffers.
fn rounding(entries: &[(usize, Entry)]) -> u64 {
    entries
        .iter()
        .filter(|(_, e)| matches!(e.kind(), Kind::CardCopy | Kind::WcBar) && e.title_bytes != 0)
        .map(|(_, e)| e.bytes.saturating_sub(e.title_bytes))
        .sum()
}

fn mb(b: u64) -> f64 {
    b as f64 / (1u64 << 20) as f64
}

/// The run's folder for the files.
fn folder() -> std::path::PathBuf {
    use std::path::PathBuf;
    let var = |n: &str| std::env::var_os(n).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(d) = var("VICTORY_VRAM_DIR") {
        return d;
    }
    if let Some(p) = var("VICTORY_STATS").and_then(|p| p.parent().map(PathBuf::from)) {
        return p;
    }
    if let Some(p) = var("VICTORY_SHOTS").and_then(|p| p.parent().map(PathBuf::from)) {
        return p;
    }
    PathBuf::from(".")
}

/// One object's CSV row.
fn row(out: &mut String, n: u64, raw: usize, e: &Entry, frame: u64, asked: Option<u64>, block: Option<BlockFill>) {
    let since = asked.map_or(String::new(), |a| frame.saturating_sub(a).to_string());
    let b = block.unwrap_or_default();
    let (bf, bl, br) = if block.is_some() {
        (b.free.to_string(), b.longest.to_string(), b.resting.to_string())
    } else {
        Default::default()
    };
    let _ = writeln!(
        out,
        "{n},{},{},{},{},{},{},{},{},{},{:#x},{:#x},{},{},{:.1},{since},{},{},{bf},{bl},{br},{raw:#x}",
        e.kind().name(),
        if e.local { "card" } else { "pc" },
        u8::from(e.in_block),
        e.bytes,
        e.width,
        e.height,
        e.depth,
        e.mips,
        e.format,
        e.flags,
        e.title,
        e.title_bytes,
        e.made_frame,
        e.made_ms as f64 / 1000.0,
        e.priority,
        if e.evicted { "no" } else { "yes" },
    );
}

const HEADER: &str = "snapshot,kind,memory,in_block,bytes,width,height,depth_or_layers,mips,format,flags,title_address,title_bytes,\
                      made_frame,made_s,frames_since_asked,priority,resident,block_free,block_longest_free,block_resting,object";

static BUSY: AtomicBool = AtomicBool::new(false);
static TAKEN: AtomicU64 = AtomicU64::new(0);
static NEXT_MS: AtomicU64 = AtomicU64::new(0);

/// Called once a presented frame: a snapshot when it is due or F9 was
/// pressed.
pub(crate) fn frame() {
    let Some(every) = every() else { return };
    let now = crate::host::now_ms();
    let key = pressed();
    let due = every > 0 && {
        let next = NEXT_MS.load(Relaxed);
        if next == 0 {
            NEXT_MS.store(now + every * 1000, Relaxed);
            false
        } else {
            now >= next
        }
    };
    if !(key || due) {
        return;
    }
    if due {
        NEXT_MS.store(now + every * 1000, Relaxed);
    }
    take(if key { "F9" } else { "timer" });
}

/// F9 went down since the last call, with one of our windows in front.
fn pressed() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F9};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    static DOWN: AtomicBool = AtomicBool::new(false);
    // SAFETY: a plain query.
    let down = unsafe { GetAsyncKeyState(i32::from(VK_F9)) } < 0;
    if DOWN.swap(down, Relaxed) || !down {
        return false;
    }
    let mut process = 0;
    // SAFETY: plain queries; room for the answer.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    process == std::process::id()
}

/// Takes a snapshot on a thread of its own (none while one runs).
pub(crate) fn take(reason: &'static str) {
    if BUSY.swap(true, Relaxed) {
        return;
    }
    let n = TAKEN.fetch_add(1, Relaxed) + 1;
    let frame = crate::frame::current();
    let made = std::thread::Builder::new().name("vram snapshot".into()).spawn(move || {
        write(n, frame, reason);
        BUSY.store(false, Relaxed);
    });
    if made.is_err() {
        BUSY.store(false, Relaxed);
    }
}

fn write(n: u64, frame: u64, reason: &str) {
    let began = std::time::Instant::now();
    let secs = crate::host::now_ms() as f64 / 1000.0;
    let video = crate::host::made_host().and_then(|h| h.video_memory());
    let (entries, made, gone, gone_bytes): (Vec<(usize, Entry)>, _, _, _) =
        with(|l| (l.live.iter().map(|(k, e)| (*k, e.clone())).collect(), l.made, l.gone, l.gone_bytes));
    // When each was last asked for (frames), by object.
    let mut asked: HashMap<usize, u64> = HashMap::new();
    crate::resource::vram_asked(&mut asked);
    crate::shadow::vram_asked(&mut asked);
    let blocks: HashMap<usize, BlockFill> = crate::pool::vram_blocks().into_iter().collect();
    let (by_kind, card, pc) = totals(entries.iter().map(|(_, e)| e));
    let [budget, used, pc_budget, pc_used] = video.unwrap_or_default();
    let age = |raw: usize| asked.get(&raw).map(|&a| frame.saturating_sub(a));
    let ages = |kinds: &[Kind]| {
        age_buckets(entries.iter().filter(|(_, e)| kinds.contains(&e.kind())).map(|(raw, e)| (age(*raw), e.bytes)))
    };
    let textures = ages(&[Kind::TitleTexture]);
    let copies = ages(&[Kind::CardCopy, Kind::WcBar]);
    let (aliased, aliased_bytes) = shared_title_addresses(entries.iter().map(|(_, e)| e));
    let round = rounding(&entries);
    let fill = blocks.values().fold(BlockFill::default(), |a, b| BlockFill {
        free: a.free + b.free,
        longest: a.longest.max(b.longest),
        resting: a.resting + b.resting,
    });
    let empty = blocks.values().filter(|b| b.free + b.resting >= crate::pool::BLOCK_BYTES).count();

    // The objects.
    let dir = folder();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("vram-{n:03}-{:.0}s.csv", secs));
    let mut out = String::with_capacity(entries.len() * 128 + 256);
    out.push_str(HEADER);
    out.push('\n');
    let mut sorted: Vec<&(usize, Entry)> = entries.iter().collect();
    sorted.sort_by(|a, b| (b.1.local, b.1.bytes).cmp(&(a.1.local, a.1.bytes)));
    for (raw, e) in sorted.iter().filter(|(_, e)| e.kind() != Kind::Pipeline) {
        row(&mut out, n, *raw, e, frame, asked.get(raw).copied(), blocks.get(raw).copied());
    }
    let wrote = std::fs::write(&path, out);

    // The summary rows.
    let summary = dir.join("vram-summary.csv");
    let fresh = !summary.exists();
    let mut s = String::new();
    if fresh {
        s.push_str("snapshot,seconds,frame,reason,what,count,card_mb,in_blocks_mb,pc_mb,made_since_start,gone_since_start,gone_mb_since_start\n");
    }
    let mut line = |what: &str, count: u64, card: f64, blocks: f64, pc: f64, made: u64, gone: u64, gone_mb: f64| {
        let _ = writeln!(s, "{n},{secs:.1},{frame},{reason},{what},{count},{card:.1},{blocks:.1},{pc:.1},{made},{gone},{gone_mb:.1}");
    };
    for k in Kind::ALL {
        let t = by_kind[k as usize];
        let i = k as usize;
        if t.count > 0 || made[i] > 0 {
            line(k.name(), t.count, mb(t.card), mb(t.in_blocks), mb(t.pc), made[i], gone[i], mb(gone_bytes[i]));
        }
    }
    line("dxgi card in use", 0, mb(used), 0.0, 0.0, 0, 0, 0.0);
    line("dxgi card budget", 0, mb(budget), 0.0, 0.0, 0, 0, 0.0);
    line("dxgi pc in use", 0, 0.0, 0.0, mb(pc_used), 0, 0, 0.0);
    line("dxgi pc budget", 0, 0.0, 0.0, mb(pc_budget), 0, 0, 0.0);
    line("ours counted", entries.len() as u64, mb(card), 0.0, mb(pc), 0, 0, 0.0);
    line("unaccounted", 0, mb(used.saturating_sub(card)), 0.0, mb(pc_used.saturating_sub(pc)), 0, 0, 0.0);
    line("texture blocks free (not resting)", blocks.len() as u64, mb(fill.free), 0.0, 0.0, 0, 0, 0.0);
    line("texture blocks resting", 0, mb(fill.resting), 0.0, 0.0, 0, 0, 0.0);
    line("texture blocks empty", empty as u64, 0.0, 0.0, 0.0, 0, 0, 0.0);
    line("texture blocks longest free range", 0, mb(fill.longest), 0.0, 0.0, 0, 0, 0.0);
    // The pool as its own books have it (`crate::pool::texture_state`): live
    // bytes (reserved less free and resting), blocks draining now, the
    // headroom the compaction keeps (`VICTORY_POOL_COMPACT`; 0: off), and
    // the blocks given back since the start.
    let pool = crate::pool::texture_state();
    line("texture blocks live", pool.blocks, mb(pool.live), 0.0, 0.0, 0, 0, 0.0);
    line("texture blocks draining", pool.draining, 0.0, 0.0, 0.0, 0, 0, 0.0);
    line("texture pool headroom kept", 0, mb(pool.headroom), 0.0, 0.0, 0, 0, 0.0);
    line("texture blocks given back since start", pool.given, mb(pool.given * crate::pool::BLOCK_BYTES), 0.0, 0.0, 0, 0, 0.0);
    line("targets sharing a title address", aliased, mb(aliased_bytes), 0.0, 0.0, 0, 0, 0.0);
    line("rounding of title buffers to 64 KiB", 0, mb(round), 0.0, 0.0, 0, 0, 0.0);
    for (i, what) in ["<=30", "<=300", "<=3000", ">3000", "never"].iter().enumerate() {
        line(&format!("title textures asked {what} frames ago"), 0, mb(textures[i]), 0.0, 0.0, 0, 0, 0.0);
        line(&format!("card copies asked {what} frames ago"), 0, mb(copies[i]), 0.0, 0.0, 0, 0, 0.0);
    }
    let summed = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&summary)
        .and_then(|mut f| std::io::Write::write_all(&mut f, s.as_bytes()));

    // The log line: the ten biggest kinds on the card, the twenty biggest objects.
    let mut kinds: Vec<(Kind, Total)> = Kind::ALL.iter().map(|&k| (k, by_kind[k as usize])).filter(|(_, t)| t.count > 0).collect();
    kinds.sort_by_key(|(_, t)| std::cmp::Reverse(t.card + t.in_blocks));
    let mut top = String::new();
    for (k, t) in kinds.iter().take(10) {
        let _ = write!(top, "{} {} ({:.0} MB", k.name(), t.count, mb(t.card));
        if t.in_blocks > 0 {
            let _ = write!(top, ", {:.0} MB in blocks", mb(t.in_blocks));
        }
        if t.pc > 0 {
            let _ = write!(top, ", {:.0} MB in the PC's", mb(t.pc));
        }
        top.push_str("); ");
    }
    let mut big = String::new();
    for (raw, e) in sorted.iter().filter(|(_, e)| e.local).take(20) {
        let _ = write!(big, "{} {:.1} MB", e.kind().name(), mb(e.bytes));
        if e.height > 0 {
            let _ = write!(big, " {}x{}x{} f{} {} levels", e.width, e.height, e.depth, e.format, e.mips);
        }
        if e.title != 0 {
            let _ = write!(big, " title {:#x}", e.title);
        }
        if let Some(a) = age(*raw) {
            let _ = write!(big, " asked {a} frames ago");
        }
        big.push_str("; ");
    }
    tracing::info!(
        "vram snapshot {n} ({reason}, {secs:.0} s, frame {frame}): the card {:.0} MB in use of {:.0} MB, ours counted {:.0} MB, \
         unaccounted {:.0} MB; the PC's shared {:.0} MB in use, ours {:.0} MB; texture blocks {} ({empty} empty), {:.0} MB free \
         and {:.0} MB resting in them, the longest free range {:.1} MB; targets sharing a title address {aliased} ({:.0} MB); \
         title buffers rounded to 64 KiB take {:.0} MB more; title textures by frames since asked (<=30/<=300/<=3000/more/never) \
         {:.0}/{:.0}/{:.0}/{:.0}/{:.0} MB, card copies {:.0}/{:.0}/{:.0}/{:.0}/{:.0} MB; kinds: {top}biggest: {big}to {} ({} rows, {:.0} ms){}",
        mb(used),
        mb(budget),
        mb(card),
        mb(used.saturating_sub(card)),
        mb(pc_used),
        mb(pc),
        blocks.len(),
        mb(fill.free),
        mb(fill.resting),
        mb(fill.longest),
        mb(aliased_bytes),
        mb(round),
        mb(textures[0]),
        mb(textures[1]),
        mb(textures[2]),
        mb(textures[3]),
        mb(textures[4]),
        mb(copies[0]),
        mb(copies[1]),
        mb(copies[2]),
        mb(copies[3]),
        mb(copies[4]),
        path.display(),
        entries.len(),
        began.elapsed().as_secs_f64() * 1000.0,
        match (wrote, summed) {
            (Ok(()), Ok(())) => String::new(),
            (Err(e), _) | (_, Err(e)) => format!(" (not written: {e})"),
        }
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(kind: Kind, bytes: u64, local: bool, in_block: bool) -> Entry {
        Entry { kind: Some(kind), bytes, local, in_block, ..Entry::default() }
    }

    #[test]
    fn the_switch_is_seconds_or_the_key_alone() {
        assert_eq!(parse_every(None), None);
        assert_eq!(parse_every(Some("")), None);
        assert_eq!(parse_every(Some("off")), None);
        assert_eq!(parse_every(Some("30")), Some(30));
        assert_eq!(parse_every(Some(" 0 ")), Some(0));
        assert_eq!(parse_every(Some("key")), Some(0));
        assert_eq!(parse_every(Some("x")), None);
    }

    #[test]
    fn a_better_name_replaces_a_generic_one_and_never_the_other_way() {
        let mut e = entry(Kind::CardBuffer, 1 << 16, true, false);
        e.merge(Entry { kind: Some(Kind::CardCopy), title: 0x1000, title_bytes: 100, ..Entry::default() });
        assert_eq!((e.kind(), e.title, e.title_bytes, e.bytes), (Kind::CardCopy, 0x1000, 100, 1 << 16));
        e.merge(Entry { kind: Some(Kind::CardBuffer), ..Entry::default() });
        assert_eq!(e.kind(), Kind::CardCopy);
        // A piece of a block keeps the piece's bytes.
        let mut t = entry(Kind::Other, 4096, true, true);
        t.merge(Entry { kind: Some(Kind::TitleTexture), bytes: 70_000, ..Entry::default() });
        assert_eq!((t.kind(), t.bytes, t.in_block), (Kind::TitleTexture, 4096, true));
    }

    #[test]
    fn the_ledger_forgets_what_is_freed_and_counts_it_by_kind() {
        let mut l = Ledger::default();
        let a = l.note(1, entry(Kind::WcBar, 10, true, false)).unwrap();
        assert_eq!(l.note(1, entry(Kind::WcBar, 10, true, false)), None);
        let b = l.note(2, entry(Kind::CardCopy, 20, true, false)).unwrap();
        // A stale notice (an older object at that address) removes nothing.
        l.remove(2, a);
        assert_eq!(l.live.len(), 2);
        l.remove(1, a);
        l.remove(2, b);
        assert!(l.live.is_empty());
        assert_eq!(l.made[Kind::WcBar as usize], 1);
        assert_eq!((l.gone[Kind::CardCopy as usize], l.gone_bytes[Kind::CardCopy as usize]), (1, 20));
    }

    #[test]
    fn totals_count_blocks_not_the_textures_in_them() {
        let e = [
            entry(Kind::TextureBlock, 64, true, false),
            entry(Kind::TitleTexture, 40, true, true),
            entry(Kind::TitleTexture, 7, true, false),
            entry(Kind::Upload, 5, false, false),
        ];
        let (t, card, pc) = totals(e.iter());
        assert_eq!((card, pc), (71, 5));
        assert_eq!(t[Kind::TitleTexture as usize], Total { count: 2, card: 7, in_blocks: 40, pc: 0 });
    }

    #[test]
    fn ages_fall_into_their_buckets() {
        let b = age_buckets([(Some(0), 1), (Some(30), 2), (Some(31), 4), (Some(3001), 8), (None, 16)].into_iter());
        assert_eq!(b, [3, 4, 0, 8, 16]);
    }

    #[test]
    fn targets_at_one_title_address_are_counted_together() {
        let at = |title, bytes| Entry { title, ..entry(Kind::RenderTarget, bytes, true, false) };
        let e = [at(0x10, 5), at(0x10, 7), at(0x20, 9), Entry { title: 0x20, ..entry(Kind::TitleTexture, 3, true, false) }];
        assert_eq!(shared_title_addresses(e.iter()), (2, 12));
    }

    #[test]
    fn rounding_is_what_copies_take_past_the_title_bytes() {
        let c = |kind, bytes, title_bytes| (0usize, Entry { title_bytes, ..entry(kind, bytes, true, false) });
        let e = [c(Kind::WcBar, 65536, 100), c(Kind::CardCopy, 131072, 131072), c(Kind::Upload, 65536, 1)];
        assert_eq!(rounding(&e), 65436);
    }

    /// With a host: a buffer of ours is noted when made, named better by
    /// its user, and leaves the ledger when the system frees it.
    #[test]
    fn a_buffer_is_noted_named_and_forgotten_when_freed() {
        use windows::core::Interface;
        let Some(host) = crate::host::host() else { return };
        FORCED.store(true, Relaxed);
        let (buffer, _) = host.upload_buffer(1000).expect("an upload buffer");
        let raw = buffer.as_raw() as usize;
        let get = || with(|l| l.live.get(&raw).cloned());
        let e = get().expect("noted");
        assert_eq!((e.kind(), e.bytes, e.local), (Kind::Upload, 1 << 16, false));
        resource(&buffer, Kind::Staging, 0x5000);
        assert_eq!(get().map(|e| (e.kind(), e.title)), Some((Kind::Staging, 0x5000)));
        let gone = with(|l| l.gone[Kind::Staging as usize]);
        let other = buffer.clone();
        drop(buffer);
        assert!(get().is_some(), "freed with a reference left");
        drop(other);
        FORCED.store(false, Relaxed);
        assert!(get().is_none(), "still noted after it was freed");
        assert_eq!(with(|l| l.gone[Kind::Staging as usize]), gone + 1);
    }

    #[test]
    fn a_row_has_every_column_of_the_header() {
        let mut out = String::new();
        let e = Entry { title: 0x1234, ..entry(Kind::TextureBlock, 64 << 20, true, false) };
        row(&mut out, 1, 0xabc, &e, 100, Some(90), Some(BlockFill { free: 1, longest: 2, resting: 3 }));
        assert_eq!(out.trim_end().split(',').count(), HEADER.split(',').count());
        assert!(out.contains(",10,"), "{out}");
    }
}
