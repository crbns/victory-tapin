//! The title's waits on the card, as host barriers: counted, and with
//! switches (all off by default) that record fewer of them where that is
//! provably the same.
//!
//! What becomes a wait (`crate::list`): each call of the title's enhanced
//! barriers (`barrier_groups`, groups not read) and each pipeline sync
//! (`sync`) is one legacy unordered-access barrier on no resource, which
//! drivers run as a wait for all earlier work of the queue (NVIDIA: a wait
//! for idle). A legacy barrier call that names a buffer adds one more (the
//! host has no resource for a title buffer). The host's own texture state
//! moves (`ensure_state`, at each use) are transitions of their own.
//!
//! Switches:
//! - `VICTORY_SYNC_MERGE=1`: a title wait is recorded at the next command
//!   recorded into the list (the next title call that records, the next
//!   indirect execution, the list's close), not at once; title waits with
//!   nothing recorded between them are one. Two waits for all earlier work
//!   with nothing between them wait for the same work: the same.
//! - `VICTORY_SYNC_GROUPS=stats|log|skip`: the title's barrier groups are
//!   read at its call (layout of the PC's `D3D12_BARRIER_GROUP`; read with
//!   the fault-safe copy, a group that does not look like one counts as
//!   unread). `stats`: counted by kind, sync and access, on the line.
//!   `log`: also the first calls logged barrier by barrier, and the first
//!   shapes of pipeline syncs. `skip`: also a call whose every barrier has
//!   `SyncBefore` NONE (no earlier work to wait for, the title says so; a
//!   barrier that does wait comes with the call before) records no wait.
//!   Our texture moves are made at each use, whatever the groups say, so
//!   their layouts do not matter here. Run `log` once first: if the logged
//!   values are not the PC's enums, the layout is not the PC's and `skip`
//!   must stay off.
//! - `VICTORY_SYNC_NARROW=1` (needs the safe copy; reads the groups as
//!   `VICTORY_SYNC_GROUPS=stats` does): a call of the title's barrier groups
//!   is read barrier by barrier ([`need`]) and keeps its wait for all
//!   earlier work unless every barrier in it is one of:
//!   - no earlier work (`SyncBefore` NONE, `AccessBefore` NO_ACCESS);
//!   - reads before and reads after (buffer, texture or global): nothing to
//!     order;
//!   - a texture the host writes (target, depth or unordered access flag:
//!     its host copy is the only copy, `crate::resource::fills`) whose
//!     earlier and later accesses map to different host states: our state
//!     move at the later use (`crate::list::ensure_state`, at every use)
//!     is the wait. Render target after render target and depth write
//!     after depth write are ordered by the raster pipeline as recorded.
//!     Unordered access after unordered access (no state move) gets an
//!     unordered-access barrier on that host texture instead.
//!
//!   Anything else keeps the wait: buffers (ranges of shared host copies)
//!   with a write on either side, global barriers with writes, textures the
//!   title fills, depth textures written as unordered access (twins), copy
//!   or resolve destination after the same, `COMMON` or NO_ACCESS before,
//!   bits the PC's enums lack, resources not ours, calls not readable.
//!   The texture case leans on our state moves, which only see views that
//!   draws and dispatches take from their tables: so it also keeps the wait
//!   at a list's first such barrier and after any work whose shaders pick
//!   views from the heap, and a list that leaned on them gets one wait for
//!   all earlier work before the next such work and at its close.
//!   Pipeline syncs and legacy barriers stay as they are (the syncs seen
//!   name no range: address 0, size 0xffffffffff00).
//! - `VICTORY_SYNC_UPPER=1`: measuring only, never for play. The title's
//!   barrier groups and pipeline syncs record no wait at all (an upper
//!   bound on what scoped barriers could give). Shaders may read what is
//!   not written yet: flicker, garbage, maybe a device removal.
//!
//! The line (every second, under the frame line) and the `sync_*` columns of
//! `VICTORY_STATS` count per frame: title waits by origin, waits recorded,
//! merged, skipped; our texture state moves, argument clamp passes (each two
//! waits), waits around copies placed in lists, lists cut at value waits.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;

use super::HostList;

/// What is counted ([`add`]).
#[derive(Clone, Copy)]
pub(crate) enum C {
    /// Calls of the title's barrier groups (count > 0).
    GroupCalls,
    /// Groups in them.
    Groups,
    /// Pipeline syncs.
    Syncs,
    /// Legacy barrier calls, and in them transitions, unordered access
    /// barriers, aliasing barriers; calls that name a buffer (a wait for
    /// all earlier work each).
    Legacy,
    LegacyTransitions,
    LegacyUav,
    LegacyAliasing,
    LegacyBuffers,
    /// Waits for all earlier work recorded for the title's calls.
    Recorded,
    /// Title waits that were one with a wait before them (`VICTORY_SYNC_MERGE`).
    Merged,
    /// Title waits not recorded: groups that wait for nothing
    /// (`VICTORY_SYNC_GROUPS=skip`), and all (`VICTORY_SYNC_UPPER`).
    SkippedNone,
    SkippedUpper,
    /// Our texture state moves at a use (`crate::list::ensure_state`).
    StateMoves,
    /// Argument clamp passes (a wait before each, and a transition after).
    ClampPasses,
    /// Waits for all earlier work around copies placed in lists.
    PlaceWaits,
    /// Lists cut at waits for memory values (or at value writes).
    Cuts,
    /// Of the groups read (`VICTORY_SYNC_GROUPS`): calls read, calls not
    /// readable; barriers read by type; barriers whose `SyncBefore` is NONE;
    /// whose `AccessBefore` has unordered access, other writes, only reads;
    /// texture barriers that change the layout; values with bits the PC's
    /// enums do not have; calls in which no barrier waits.
    ReadCalls,
    Unread,
    Global,
    Texture,
    Buffer,
    SyncNone,
    BeforeUav,
    BeforeWrite,
    BeforeRead,
    LayoutMoves,
    OddBits,
    CallsNoWait,
    /// `VICTORY_SYNC_NARROW`: calls that recorded no wait (nothing to order;
    /// covered by our state moves) or unordered-access barriers on named
    /// host textures instead, and those barriers.
    NarrowedNone,
    NarrowedCovered,
    NarrowedUav,
    NarrowUavBarriers,
    /// Calls that kept the wait, by [`Why`] (in its order), and at the
    /// recording: the list's first leaning call, after work that picks
    /// views, a texture with no host copy.
    KeptUnread,
    KeptOdd,
    KeptUnknownBefore,
    KeptGlobalWrites,
    KeptBufferWrites,
    KeptNotOurs,
    KeptFilled,
    KeptSameState,
    KeptDepthUav,
    KeptManyUav,
    KeptListStart,
    KeptPicks,
    KeptUnresolved,
    /// Waits for all earlier work recorded for calls that leaned on our
    /// state moves: before work that picks views, at the list's close.
    OwedAtPicks,
    OwedAtClose,
}

const COUNTED: usize = C::OwedAtClose as usize + 1;
static COUNTS: [AtomicU64; COUNTED] = [const { AtomicU64::new(0) }; COUNTED];

/// Counts `n` of `c`.
pub(crate) fn add(c: C, n: u64) {
    COUNTS[c as usize].fetch_add(n, Ordering::Relaxed);
}

fn flag(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| v == "1")
}

/// `VICTORY_SYNC_MERGE=1`.
pub(crate) fn merge() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| flag("VICTORY_SYNC_MERGE"))
}

/// `VICTORY_SYNC_UPPER=1`.
fn upper() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = flag("VICTORY_SYNC_UPPER");
        if on {
            tracing::warn!(
                "VICTORY_SYNC_UPPER=1: the title's barrier groups and pipeline syncs record no wait (measuring only; the picture may break)"
            );
        }
        on
    })
}

/// `VICTORY_SYNC_NARROW=1` (with the safe copy: the groups are read).
pub(crate) fn narrow() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = flag("VICTORY_SYNC_NARROW");
        if on && !crate::safecopy::on() {
            tracing::warn!("VICTORY_SYNC_NARROW needs the safe copy (VICTORY_SAFE_COPY not 0): off");
            return false;
        }
        if on {
            tracing::info!("VICTORY_SYNC_NARROW=1: the title's barrier groups are read and narrowed where our texture state moves or nothing order the same");
        }
        on
    })
}

const READ_GROUPS: u8 = 1;
const LOG_GROUPS: u8 = 2;
const SKIP_GROUPS: u8 = 4;

/// `VICTORY_SYNC_GROUPS`: bits [`READ_GROUPS`], [`LOG_GROUPS`], [`SKIP_GROUPS`]
/// (and [`READ_GROUPS`] with [`narrow`]).
fn groups_mode() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mut mode = match std::env::var("VICTORY_SYNC_GROUPS").as_deref() {
            Ok("stats") => READ_GROUPS,
            Ok("log") => READ_GROUPS | LOG_GROUPS,
            Ok("skip") => READ_GROUPS | SKIP_GROUPS,
            Ok("skip-log") => READ_GROUPS | LOG_GROUPS | SKIP_GROUPS,
            _ => 0,
        };
        if narrow() {
            mode |= READ_GROUPS;
        }
        // Read with the fault-safe copy only.
        if mode != 0 && !crate::safecopy::on() {
            tracing::warn!("VICTORY_SYNC_GROUPS needs the safe copy (VICTORY_SAFE_COPY not 0): groups are not read");
            return 0;
        }
        mode
    })
}

/// A call of the title's barrier groups waits for earlier work (or was not
/// read: then it is taken to). Bits of a call's class ([`Plan::class`]).
pub(crate) const NEEDS_WAIT: u32 = 1;
/// (`VICTORY_SYNC_NARROW`) The call needs no wait for all earlier work.
const NARROW: u32 = 2;
/// (`VICTORY_SYNC_NARROW`) ... because our texture state moves at the later
/// uses order it: only where the list has no untracked use since its last
/// wait, and the list owes one wait afterwards ([`HostList::picking_work`],
/// [`HostList::settle_owed`]).
const COVERED: u32 = 4;
/// [`Why`] a call kept its wait, from this bit on.
const WHY_SHIFT: u32 = 8;

/// The most groups, and barriers in a group, read in a call; more are not
/// read (the call waits).
const MOST_GROUPS: u32 = 64;
const MOST_BARRIERS: u32 = 1024;

/// `SyncBefore` NONE, and the bits the PC's sync and access enums have.
const SYNC_NONE: u32 = 0;
const SYNC_KNOWN: u32 = 0x01f0_ffff | 0x8000_0000;
const ACCESS_KNOWN: u32 = 0x00ff_ffff | 0x8000_0000;
const ACCESS_NO_ACCESS: u32 = 0x8000_0000;
const ACCESS_UAV: u32 = 0x10;
/// Render target, depth write, stream output, copy and resolve
/// destinations, ray-tracing structure writes, video writes.
const ACCESS_WRITES: u32 = 0x8 | 0x20 | 0x100 | 0x400 | 0x1000 | 0x8000 | 0x0054_0000;
/// `D3D12_BARRIER_ACCESS_COMMON`: any access the layout allows.
const ACCESS_COMMON: u32 = 0;
/// Every access but NO_ACCESS (what an unknown later access may be).
const ACCESS_ANY: u32 = ACCESS_KNOWN & !ACCESS_NO_ACCESS;
const ACCESS_RENDER_TARGET: u32 = 0x8;
const ACCESS_DEPTH_WRITE: u32 = 0x20;
/// The accesses a texture has on the host, each with a host state of its
/// own (`crate::host::texture_state`, `legal_for`): render target 0x4,
/// unordered 0x8, depth write 0x10, depth read 0x20, shader resource 0xc0,
/// copy dest 0x400 and source 0x800, resolve dest 0x1000 and source 0x2000,
/// shading rate source. Of them, writes: render target, unordered, depth
/// write, copy and resolve destinations.
const TEXTURE_ACCESS: u32 = 0x8 | 0x10 | 0x20 | 0x40 | 0x80 | 0x400 | 0x800 | 0x1000 | 0x2000 | 0x10000;
const TEXTURE_WRITES: u32 = 0x8 | 0x10 | 0x20 | 0x400 | 0x1000;

/// What a barrier's resource is to the host ([`named`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Named {
    /// Not a resource of ours (or none).
    Unknown,
    /// A title buffer: a range of a shared host copy.
    Buffer,
    /// A texture the title fills from its memory (no target, depth or
    /// unordered access flag).
    Filled,
    /// A texture the host writes, its host copy the only one.
    Written,
    /// A depth texture (written as unordered access through a colour twin).
    Depth,
}

/// What the resource at `p` is ([`Named`]).
fn named(p: usize) -> Named {
    const TARGET: u32 = 0x1;
    const DEPTH: u32 = 0x2;
    const UNORDERED: u32 = 0x4;
    match crate::resource::barrier_target(p as crate::object::This) {
        None => Named::Unknown,
        Some((true, _)) => Named::Buffer,
        Some((false, f)) if f & DEPTH != 0 => Named::Depth,
        Some((false, f)) if f & (TARGET | UNORDERED) != 0 => Named::Written,
        Some(_) => Named::Filled,
    }
}

/// Why a call keeps its wait for all earlier work (`VICTORY_SYNC_NARROW`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum Why {
    /// The groups did not read.
    Unread = 1,
    /// Bits the PC's enums lack, NONE with an access, an access that is no
    /// texture's on a texture, an unknown barrier type.
    Odd,
    /// `AccessBefore` COMMON, or NO_ACCESS with a sync: what came before is
    /// not said.
    UnknownBefore,
    /// A global barrier with a write on either side.
    GlobalWrites,
    /// A buffer barrier with a write on either side.
    BufferWrites,
    /// A buffer or texture barrier whose resource is not ours (or of the
    /// other kind).
    NotOurs,
    /// A texture the title fills, with a write on either side.
    Filled,
    /// A write followed by the same access the raster pipeline does not
    /// order (copy or resolve destination).
    SameState,
    /// Unordered access after unordered access on a depth texture (twins).
    DepthUav,
    /// More textures to put unordered-access barriers on than [`MOST_UAVS`].
    ManyUav,
}

const KEPT: [C; 10] = [
    C::KeptUnread,
    C::KeptOdd,
    C::KeptUnknownBefore,
    C::KeptGlobalWrites,
    C::KeptBufferWrites,
    C::KeptNotOurs,
    C::KeptFilled,
    C::KeptSameState,
    C::KeptDepthUav,
    C::KeptManyUav,
];

/// What one barrier needs on the host ([`need`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Need {
    /// Nothing: no earlier work, or reads on both sides.
    Nothing,
    /// Our state moves at the later uses of its texture.
    Covered,
    /// As `Covered`, and an unordered-access barrier on its texture.
    Uav,
    /// A wait for all earlier work.
    Global(Why),
}

/// What barrier `r` (on a resource that is `what`) needs on the host. See
/// the module's `VICTORY_SYNC_NARROW` for the rules; anything not shown to
/// be safe is [`Need::Global`].
fn need(r: &Read, what: Named) -> Need {
    use Need::*;
    if r.sync.iter().any(|s| s & !SYNC_KNOWN != 0) || r.access.iter().any(|a| a & !ACCESS_KNOWN != 0) {
        return Global(Why::Odd);
    }
    let [before, after] = r.access;
    // NO_ACCESS is alone or it is odd.
    if r.access.iter().any(|&a| a & ACCESS_NO_ACCESS != 0 && a != ACCESS_NO_ACCESS) {
        return Global(Why::Odd);
    }
    if r.sync[0] == SYNC_NONE {
        // No earlier work to wait for (the barrier before it, with
        // `SyncAfter` NONE, was decided for any later access).
        return if before == ACCESS_NO_ACCESS { Nothing } else { Global(Why::Odd) };
    }
    if before == ACCESS_COMMON || before == ACCESS_NO_ACCESS {
        return Global(Why::UnknownBefore);
    }
    // NO_ACCESS (or COMMON) after: the resource's next access comes after
    // another barrier, or is any the layout allows: taken to be any.
    let after = if after == ACCESS_COMMON || after == ACCESS_NO_ACCESS { ACCESS_ANY } else { after };
    let writes = |a: u32| a & (ACCESS_UAV | ACCESS_WRITES) != 0;
    match r.kind {
        0 => {
            if writes(before) || writes(after) {
                Global(Why::GlobalWrites)
            } else {
                Nothing
            }
        }
        2 => {
            if what != Named::Buffer {
                Global(Why::NotOurs)
            } else if writes(before) || writes(after) {
                Global(Why::BufferWrites)
            } else {
                Nothing
            }
        }
        1 => {
            let after = if after == ACCESS_ANY { TEXTURE_ACCESS } else { after };
            if (before | after) & !TEXTURE_ACCESS != 0 {
                return Global(Why::Odd);
            }
            if !matches!(what, Named::Filled | Named::Written | Named::Depth) {
                return Global(Why::NotOurs);
            }
            if before & TEXTURE_WRITES == 0 && after & TEXTURE_WRITES == 0 {
                return Nothing;
            }
            if what == Named::Filled {
                return Global(Why::Filled);
            }
            // Reads before, writes after: a read state is never a write
            // state, so the later use moves the state. Writes before: each
            // later access in another state is a move; the same state is
            // ordered by the raster pipeline (targets, depth writes), needs
            // an unordered-access barrier (unordered access), or keeps the
            // wait (copy, resolve destinations).
            let mut uav = false;
            for w in (0..32).map(|i| 1u32 << i).filter(|b| before & TEXTURE_WRITES & b != 0) {
                if after & w == 0 || w == ACCESS_RENDER_TARGET || w == ACCESS_DEPTH_WRITE {
                    continue;
                }
                if w != ACCESS_UAV {
                    return Global(Why::SameState);
                }
                uav = true;
            }
            match (uav, what) {
                (true, Named::Depth) => Global(Why::DepthUav),
                (true, _) => Uav,
                (false, _) => Covered,
            }
        }
        _ => Global(Why::Odd),
    }
}

/// The most textures one call puts unordered-access barriers on.
pub(crate) const MOST_UAVS: usize = 8;

/// A call of the title's barrier groups as read at its call: its class
/// ([`NEEDS_WAIT`], [`NARROW`], [`COVERED`], [`Why`] from [`WHY_SHIFT`])
/// and the title textures to put unordered-access barriers on.
#[derive(Clone, Copy)]
pub(crate) struct Plan {
    pub(crate) class: u32,
    uavs: [u64; MOST_UAVS],
    n: usize,
}

impl Plan {
    fn of(class: u32) -> Plan {
        Plan { class, uavs: [0; MOST_UAVS], n: 0 }
    }

    fn kept(why: Why) -> Plan {
        Plan::of(NEEDS_WAIT | u32::from(why as u8) << WHY_SHIFT)
    }

    /// The title textures for unordered-access barriers.
    pub(crate) fn uavs(&self) -> &[u64] {
        &self.uavs[..self.n]
    }
}

/// The plan of a call whose barriers are `read` ([`need`] each; `what`
/// says what a resource is).
fn plan(read: &[Read], what: impl Fn(usize) -> Named) -> Plan {
    let mut p = Plan::of(NARROW);
    for r in read {
        // (No lookup for global barriers and those with no earlier work.)
        let named = if r.kind == 0 || r.sync[0] == SYNC_NONE { Named::Unknown } else { what(r.resource) };
        match need(r, named) {
            Need::Nothing => {}
            Need::Covered => p.class |= COVERED,
            Need::Uav => {
                p.class |= COVERED;
                let at = r.resource as u64;
                if !p.uavs().contains(&at) {
                    if p.n == MOST_UAVS {
                        return Plan::kept(Why::ManyUav);
                    }
                    p.uavs[p.n] = at;
                    p.n += 1;
                }
            }
            Need::Global(why) => return Plan::kept(why),
        }
    }
    p
}

/// One barrier's sync and access, as read.
#[derive(Clone, Copy, Default)]
struct Read {
    kind: i32,
    sync: [u32; 2],
    access: [u32; 2],
    layout: Option<[u32; 2]>,
    resource: usize,
}

/// `len` bytes at `at` (title memory), if every byte reads.
fn read_bytes(at: *const u8, len: usize) -> Option<Vec<u8>> {
    if at.is_null() || len == 0 || (at as usize) % 4 != 0 || (at as usize) < 0x10000 || (at as usize) > 0x7fff_ffff_ffff {
        return None;
    }
    let mut out = vec![0u8; len];
    // SAFETY: our own buffer of `len`; the title side is read fault-safe.
    unsafe { crate::safecopy::copy(out.as_mut_ptr(), at, len) }.then_some(out)
}

fn word(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap_or_default())
}
fn wide(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap_or_default())
}

/// The barriers of `count` groups at `groups`, or `None` if they do not
/// read as groups.
fn read_groups(count: u32, groups: *const u8) -> Option<Vec<Read>> {
    const GROUP: usize = size_of::<D3D12_BARRIER_GROUP>();
    const GLOBAL: usize = size_of::<D3D12_GLOBAL_BARRIER>();
    const TEXTURE: usize = size_of::<D3D12_TEXTURE_BARRIER>();
    const BUFFER: usize = size_of::<D3D12_BUFFER_BARRIER>();
    const _: () = assert!(GROUP == 16 && GLOBAL == 16 && TEXTURE == 64 && BUFFER == 40);
    if count > MOST_GROUPS {
        return None;
    }
    let all = read_bytes(groups, count as usize * GROUP)?;
    let mut out = Vec::new();
    for g in all.chunks_exact(GROUP) {
        let (kind, n, items) = (word(g, 0) as i32, word(g, 4), wide(g, 8) as *const u8);
        if n == 0 {
            continue;
        }
        if n > MOST_BARRIERS {
            return None;
        }
        let size = match kind {
            0 => GLOBAL,
            1 => TEXTURE,
            2 => BUFFER,
            _ => return None,
        };
        let bytes = read_bytes(items, n as usize * size)?;
        for b in bytes.chunks_exact(size) {
            let mut r = Read {
                kind,
                sync: [word(b, 0), word(b, 4)],
                access: [word(b, 8), word(b, 12)],
                ..Default::default()
            };
            match kind {
                1 => {
                    r.layout = Some([word(b, 16), word(b, 20)]);
                    r.resource = wide(b, 24) as usize;
                }
                2 => r.resource = wide(b, 16) as usize,
                _ => {}
            }
            out.push(r);
        }
    }
    Some(out)
}

/// Whether a barrier, as read, waits for earlier work: not if its
/// `SyncBefore` is NONE with no access before (the enhanced barriers' rule
/// for NONE). Anything odd waits.
fn waits(r: &Read) -> bool {
    !(r.sync[0] == SYNC_NONE && r.access[0] == ACCESS_NO_ACCESS)
        || r.sync[0] & !SYNC_KNOWN != 0
        || r.access[0] & !ACCESS_KNOWN != 0
}

/// Calls logged barrier by barrier (`VICTORY_SYNC_GROUPS=log`).
static LOGGED: AtomicU64 = AtomicU64::new(0);
const LOG_MOST: u64 = 64;

/// The plan of a call of the title's barrier groups: [`NEEDS_WAIT`] unless
/// the groups were read (`VICTORY_SYNC_GROUPS`) and none of their barriers
/// waits; with `VICTORY_SYNC_NARROW` what [`plan`] makes of them. Read at
/// the title's call, while its groups (and their resources) are there;
/// counted.
pub(crate) fn classify_groups(count: u32, groups: *const u8) -> Plan {
    let mode = groups_mode();
    if mode == 0 || count == 0 {
        return Plan::of(NEEDS_WAIT);
    }
    let Some(read) = read_groups(count, groups) else {
        add(C::Unread, 1);
        return if narrow() { Plan::kept(Why::Unread) } else { Plan::of(NEEDS_WAIT) };
    };
    add(C::ReadCalls, 1);
    let mut wait = false;
    for r in &read {
        add(
            match r.kind {
                0 => C::Global,
                1 => C::Texture,
                _ => C::Buffer,
            },
            1,
        );
        if r.sync[0] == SYNC_NONE {
            add(C::SyncNone, 1);
        }
        let before = r.access[0];
        if before & ACCESS_NO_ACCESS == 0 {
            if before & ACCESS_UAV != 0 {
                add(C::BeforeUav, 1);
            } else if before & ACCESS_WRITES != 0 {
                add(C::BeforeWrite, 1);
            } else {
                add(C::BeforeRead, 1);
            }
        }
        if r.layout.is_some_and(|[a, b]| a != b) {
            add(C::LayoutMoves, 1);
        }
        if r.sync.iter().any(|s| s & !SYNC_KNOWN != 0) || r.access.iter().any(|a| a & !ACCESS_KNOWN != 0) {
            add(C::OddBits, 1);
        }
        wait |= waits(r);
    }
    if !wait {
        add(C::CallsNoWait, 1);
    }
    if mode & LOG_GROUPS != 0 && LOGGED.fetch_add(1, Ordering::Relaxed) < LOG_MOST {
        let text: Vec<String> = read
            .iter()
            .map(|r| {
                let kind = ["global", "texture", "buffer"].get(r.kind as usize).copied().unwrap_or("?");
                let what = match r.resource {
                    0 => String::new(),
                    p => {
                        let p = p as crate::object::This;
                        let of = if crate::resource::buffer_bytes(p).is_some() {
                            "buffer"
                        } else if crate::resource::host_copy(p).is_some() {
                            "texture"
                        } else {
                            "unknown"
                        };
                        format!(" {of} {:#x}", r.resource)
                    }
                };
                let layout = r.layout.map(|[a, b]| format!(" layout {a:#x}->{b:#x}")).unwrap_or_default();
                format!(
                    "[{kind}{what} sync {:#x}->{:#x} access {:#x}->{:#x}{layout}]",
                    r.sync[0], r.sync[1], r.access[0], r.access[1]
                )
            })
            .collect();
        tracing::info!(
            groups = count,
            waits = wait,
            "the title's barrier groups (VICTORY_SYNC_GROUPS=log): {}",
            text.join(" ")
        );
    }
    if narrow() {
        return plan(&read, named);
    }
    Plan::of(if wait { NEEDS_WAIT } else { 0 })
}

/// Logs the first shapes of the title's pipeline syncs
/// (`VICTORY_SYNC_GROUPS=log`).
pub(crate) fn note_sync(flags: u32, control: u32, address: u64, size: u64) {
    add(C::Syncs, 1);
    if groups_mode() & LOG_GROUPS == 0 {
        return;
    }
    static SEEN: Mutex<Vec<(u32, u32, bool, bool)>> = Mutex::new(Vec::new());
    let shape = (flags, control, address == 0, size == 0);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen.len() < 32 && !seen.contains(&shape) {
        seen.push(shape);
        tracing::info!(
            flags = format_args!("{flags:#x}"),
            control = format_args!("{control:#x}"),
            address = format_args!("{address:#x}"),
            size = format_args!("{size:#x}"),
            "a pipeline sync of a new shape (VICTORY_SYNC_GROUPS=log)"
        );
    }
}

/// A host list's title wait not recorded yet (`VICTORY_SYNC_MERGE`).
#[derive(Default)]
pub(crate) struct ListSync {
    pending: AtomicBool,
    /// (`VICTORY_SYNC_NARROW`) A wait for all earlier work was recorded (or
    /// left for the next command) since the list's reset, and no work whose
    /// shaders pick views from the heap came after the last one: every use
    /// of a title texture since went through our state moves.
    clean: AtomicBool,
    /// A wait was recorded (or left) since the reset.
    waited: AtomicBool,
    /// A call leaned on our state moves ([`COVERED`]) since the last wait:
    /// one wait is owed before work that picks views, and at the close.
    owed: AtomicBool,
}

/// An unordered access barrier on host texture `texture` (borrowed).
fn uav_barrier(texture: &windows::Win32::Graphics::Direct3D12::ID3D12Resource) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                // SAFETY: a borrowed pointer; the barrier never releases it.
                pResource: unsafe { std::mem::transmute_copy(texture) },
            }),
        },
    }
}

/// A wait for every earlier write of shaders: a legacy unordered-access
/// barrier on no resource.
fn global_barrier() -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                pResource: std::mem::ManuallyDrop::new(None),
            }),
        },
    }
}

impl HostList {
    /// A title call that waits (barriers, pipeline syncs): counted as a
    /// title call, and the indirect execution held back recorded first, as
    /// [`HostList::title_call`] does; a wait not recorded yet stays so.
    pub(crate) fn title_wait_call(&self) {
        self.title_calls.fetch_add(1, Ordering::Relaxed);
        self.flush_indirect();
    }

    /// The title waits for all earlier work here (`class`: of its barrier
    /// groups, [`classify_groups`]; [`NEEDS_WAIT`] for others): recorded,
    /// left for the next command (`VICTORY_SYNC_MERGE`), or not at all.
    pub(crate) fn title_wait(&self, class: u32, upper_too: bool) {
        if upper_too && upper() {
            add(C::SkippedUpper, 1);
            return;
        }
        if class & NEEDS_WAIT == 0 && groups_mode() & SKIP_GROUPS != 0 {
            add(C::SkippedNone, 1);
            return;
        }
        self.global_wait();
    }

    /// A wait for all earlier work: recorded, or left for the next command
    /// (`VICTORY_SYNC_MERGE`).
    fn global_wait(&self) {
        if narrow() {
            self.waits.clean.store(true, Ordering::Relaxed);
            self.waits.waited.store(true, Ordering::Relaxed);
            self.waits.owed.store(false, Ordering::Relaxed);
        }
        if merge() {
            if self.defer_wait() {
                add(C::Merged, 1);
            }
            return;
        }
        self.record_wait();
    }

    /// A call of the title's barrier groups with its plan ([`classify_groups`];
    /// `uavs` its title textures for unordered-access barriers): as
    /// [`HostList::title_wait`], or narrowed (`VICTORY_SYNC_NARROW`).
    pub(crate) fn title_groups(&self, class: u32, uavs: &[u64]) {
        if !narrow() || class & NARROW == 0 || upper() {
            if narrow() && !upper() {
                let why = (class >> WHY_SHIFT) as usize & 0xff;
                if let Some(&c) = why.checked_sub(1).and_then(|i| KEPT.get(i)) {
                    add(c, 1);
                }
            }
            self.title_wait(class, true);
            return;
        }
        let covered = class & COVERED != 0;
        if covered && !self.waits.clean.load(Ordering::Relaxed) {
            add(if self.waits.waited.load(Ordering::Relaxed) { C::KeptPicks } else { C::KeptListStart }, 1);
            self.global_wait();
            return;
        }
        if !uavs.is_empty() {
            let mut barriers = Vec::with_capacity(uavs.len());
            for &title in uavs {
                let Some(texture) = crate::resource::host_resource(title as crate::object::This) else {
                    add(C::KeptUnresolved, 1);
                    self.global_wait();
                    return;
                };
                // (Alive until the list is reset, as the barrier needs.)
                self.keep(texture);
                barriers.push(uav_barrier(texture));
            }
            // A wait left for the next command stands for them.
            if !self.waits.pending.load(Ordering::Relaxed) {
                add(C::NarrowUavBarriers, barriers.len() as u64);
                // SAFETY: an open list and live textures (kept above).
                unsafe { self.list.ResourceBarrier(&barriers) };
            }
            add(C::NarrowedUav, 1);
        } else if covered {
            add(C::NarrowedCovered, 1);
        } else {
            add(C::NarrowedNone, 1);
        }
        if covered {
            self.waits.owed.store(true, Ordering::Relaxed);
        }
    }

    /// (`VICTORY_SYNC_NARROW`) A draw or dispatch whose shaders pick views
    /// from the heap is about to be recorded: their texture uses pass no
    /// state move of ours, so a wait owed is recorded first, and the list
    /// is not clean from here on.
    pub(crate) fn picking_work(&self) {
        if self.waits.owed.swap(false, Ordering::Relaxed) {
            add(C::OwedAtPicks, 1);
            // (One left for the next command is this one.)
            let _ = self.take_wait();
            self.record_wait();
            self.waits.waited.store(true, Ordering::Relaxed);
        }
        self.waits.clean.store(false, Ordering::Relaxed);
    }

    /// (`VICTORY_SYNC_NARROW`) At the close, after [`HostList::flush_waits`]:
    /// a wait owed is recorded, for what the next lists do untracked.
    pub(crate) fn settle_owed(&self) {
        if narrow() && self.waits.owed.swap(false, Ordering::Relaxed) {
            add(C::OwedAtClose, 1);
            self.record_wait();
        }
    }

    /// Leaves a title wait for the next command; whether one was left
    /// already (then the two are one).
    fn defer_wait(&self) -> bool {
        self.waits.pending.swap(true, Ordering::Relaxed)
    }

    /// Takes the title wait not recorded yet, if there is one: the caller
    /// records it (in front of barriers of its own, in the same call).
    pub(crate) fn take_wait(&self) -> bool {
        self.waits.pending.load(Ordering::Relaxed) && self.waits.pending.swap(false, Ordering::Relaxed)
    }

    /// Records the title wait not recorded yet, if there is one: before
    /// anything else is recorded into the list.
    pub(crate) fn flush_waits(&self) {
        if self.take_wait() {
            self.record_wait();
        }
    }

    /// The list is reset: what was not recorded goes with it.
    pub(crate) fn forget_waits(&self) {
        self.waits.pending.store(false, Ordering::Relaxed);
        self.waits.clean.store(false, Ordering::Relaxed);
        self.waits.waited.store(false, Ordering::Relaxed);
        self.waits.owed.store(false, Ordering::Relaxed);
    }

    fn record_wait(&self) {
        add(C::Recorded, 1);
        // SAFETY: an open list; the barrier names no resource.
        unsafe { self.list.ResourceBarrier(&[global_barrier()]) };
    }
}

/// A second's counts, per frame ([`take`]).
#[derive(Clone, Copy)]
pub(crate) struct Taken {
    per_frame: [f64; COUNTED],
}

impl Default for Taken {
    fn default() -> Taken {
        Taken { per_frame: [0.0; COUNTED] }
    }
}

/// The counts of the second, per frame, for the line and the stats row
/// ([`fields`]).
static LAST: Mutex<Option<Taken>> = Mutex::new(None);

/// Takes the second's counts (`frames` frames).
pub(crate) fn take(frames: f64) -> Taken {
    let mut t = Taken::default();
    for (i, c) in COUNTS.iter().enumerate() {
        t.per_frame[i] = c.swap(0, Ordering::Relaxed) as f64 / frames.max(1.0);
    }
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(t);
    t
}

/// Whether the device has enhanced barriers (logged once).
fn enhanced() -> &'static str {
    static KNOWN: OnceLock<&'static str> = OnceLock::new();
    KNOWN.get_or_init(|| {
        let Some(host) = super::host() else { return "unknown" };
        let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
        // SAFETY: a feature structure of its size.
        let known = unsafe {
            host.device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS12,
                (&raw mut o).cast(),
                size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS12>() as u32,
            )
        };
        match (known.is_ok(), o.EnhancedBarriersSupported.as_bool()) {
            (true, true) => "yes",
            (true, false) => "no",
            _ => "unknown",
        }
    })
}

/// The second's line.
pub(crate) fn log(t: &Taken) {
    let v = |c: C| t.per_frame[c as usize];
    let title = v(C::GroupCalls) + v(C::Syncs) + v(C::LegacyBuffers);
    if title + v(C::StateMoves) + v(C::ClampPasses) < 0.5 {
        return;
    }
    tracing::info!(
        "waits on the card per frame: the title's {title:.0} (barrier group calls {:.0} with {:.0} groups, pipeline syncs {:.0}, \
         legacy barrier calls {:.0} naming buffers {:.0}; legacy transitions {:.0}, unordered {:.0}, aliasing {:.0}) \
         -> {:.0} recorded, {:.0} merged (VICTORY_SYNC_MERGE {}), {:.0} skipped as waiting for nothing, {:.0} left out (VICTORY_SYNC_UPPER); \
         ours: {:.0} texture state moves, {:.0} argument clamp passes, {:.0} waits around placed copies; {:.1} lists cut at value waits; \
         enhanced barriers on the card: {}",
        v(C::GroupCalls),
        v(C::Groups),
        v(C::Syncs),
        v(C::Legacy),
        v(C::LegacyBuffers),
        v(C::LegacyTransitions),
        v(C::LegacyUav),
        v(C::LegacyAliasing),
        v(C::Recorded),
        v(C::Merged),
        if merge() { "on" } else { "off" },
        v(C::SkippedNone),
        v(C::SkippedUpper),
        v(C::StateMoves),
        v(C::ClampPasses),
        v(C::PlaceWaits),
        v(C::Cuts),
        enhanced(),
    );
    if narrow() {
        let kept: f64 = KEPT.iter().map(|&c| v(c)).sum::<f64>()
            + v(C::KeptListStart)
            + v(C::KeptPicks)
            + v(C::KeptUnresolved);
        tracing::info!(
            "the title's barrier group calls narrowed per frame (VICTORY_SYNC_NARROW): {:.0} narrowed ({:.0} with nothing to order, \
             {:.0} on our texture state moves, {:.0} to {:.0} unordered-access barriers on textures); {kept:.0} kept the wait: \
             unread {:.0}, odd values {:.0}, access before not said {:.0}, global with writes {:.0}, buffers with writes {:.0}, \
             resource not ours {:.0}, textures the title fills {:.0}, same state {:.0}, depth unordered {:.0}, too many textures {:.0}, \
             list's first {:.0}, after work that picks views {:.0}, no host copy {:.0}; waits owed by narrowed calls {:.0} before \
             work that picks views, {:.0} at closes; {:.0} skipped as waiting for nothing",
            v(C::NarrowedNone) + v(C::NarrowedCovered) + v(C::NarrowedUav),
            v(C::NarrowedNone),
            v(C::NarrowedCovered),
            v(C::NarrowedUav),
            v(C::NarrowUavBarriers),
            v(C::KeptUnread),
            v(C::KeptOdd),
            v(C::KeptUnknownBefore),
            v(C::KeptGlobalWrites),
            v(C::KeptBufferWrites),
            v(C::KeptNotOurs),
            v(C::KeptFilled),
            v(C::KeptSameState),
            v(C::KeptDepthUav),
            v(C::KeptManyUav),
            v(C::KeptListStart),
            v(C::KeptPicks),
            v(C::KeptUnresolved),
            v(C::OwedAtPicks),
            v(C::OwedAtClose),
            v(C::SkippedNone) + v(C::SkippedUpper),
        );
    }
    if groups_mode() != 0 {
        tracing::info!(
            "the title's barrier groups read per frame (VICTORY_SYNC_GROUPS): {:.0} calls read, {:.0} not readable, {:.0} calls \
             with no barrier that waits; barriers: {:.0} global, {:.0} texture, {:.0} buffer; SyncBefore NONE {:.0}; access before: \
             unordered {:.0}, other writes {:.0}, reads only {:.0}; layout moves {:.0}; with bits the PC's enums lack {:.0}",
            v(C::ReadCalls),
            v(C::Unread),
            v(C::CallsNoWait),
            v(C::Global),
            v(C::Texture),
            v(C::Buffer),
            v(C::SyncNone),
            v(C::BeforeUav),
            v(C::BeforeWrite),
            v(C::BeforeRead),
            v(C::LayoutMoves),
            v(C::OddBits),
        );
    }
}

/// The stats file's columns of this ([`fields`]).
pub(super) fn columns() -> &'static str {
    "sync_title_waits,sync_recorded,sync_merged,sync_skipped,sync_state_moves,sync_clamp_passes,sync_place_waits,sync_cuts,\
     sync_narrowed,sync_kept,sync_owed"
}

/// The last second's values for [`columns`] (empty before the first).
pub(super) fn fields() -> String {
    let Some(t) = *LAST.lock().unwrap_or_else(|e| e.into_inner()) else {
        return ",".repeat(columns().split(',').count() - 1);
    };
    let v = |c: C| t.per_frame[c as usize];
    let kept: f64 =
        KEPT.iter().map(|&c| v(c)).sum::<f64>() + v(C::KeptListStart) + v(C::KeptPicks) + v(C::KeptUnresolved);
    format!(
        "{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.2},{:.1},{:.1},{:.1}",
        v(C::GroupCalls) + v(C::Syncs) + v(C::LegacyBuffers),
        v(C::Recorded),
        v(C::Merged),
        v(C::SkippedNone) + v(C::SkippedUpper),
        v(C::StateMoves),
        v(C::ClampPasses),
        v(C::PlaceWaits),
        v(C::Cuts),
        v(C::NarrowedNone) + v(C::NarrowedCovered) + v(C::NarrowedUav),
        kept,
        v(C::OwedAtPicks) + v(C::OwedAtClose),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A barrier with NONE before and no access waits for nothing; one with
    /// any sync before, or bits we do not know, waits.
    #[test]
    fn what_waits() {
        let none = Read { sync: [0, 0x80], access: [ACCESS_NO_ACCESS, 0x10], ..Default::default() };
        assert!(!waits(&none));
        let compute = Read { sync: [0x80, 0x80], access: [0x10, 0x10], ..Default::default() };
        assert!(waits(&compute));
        let none_with_access = Read { sync: [0, 0x80], access: [0x80, 0x10], ..Default::default() };
        assert!(waits(&none_with_access));
    }

    /// Groups as the PC lays them out read back; a group of an unknown type
    /// and a null array do not read.
    #[test]
    fn groups_read() {
        let _ = crate::safecopy::on();
        let global = [D3D12_GLOBAL_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC_NONE,
            SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
            AccessBefore: D3D12_BARRIER_ACCESS_NO_ACCESS,
            AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
        }];
        let groups = [D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_GLOBAL,
            NumBarriers: 1,
            Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: global.as_ptr() },
        }];
        let read = read_groups(1, groups.as_ptr().cast()).expect("groups read");
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].sync, [0, D3D12_BARRIER_SYNC_COMPUTE_SHADING.0 as u32]);
        assert!(!waits(&read[0]));
        assert!(read_groups(1, std::ptr::null()).is_none());
        let odd = [D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE(7),
            NumBarriers: 1,
            Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: global.as_ptr() },
        }];
        assert!(read_groups(1, odd.as_ptr().cast()).is_none());
    }

    /// A wait left for later is recorded once by the next title call, and
    /// one left at the end by the close; two left with nothing between them
    /// are one; one forgotten is not recorded. With the debug layer on, nothing
    /// recorded is invalid.
    #[test]
    fn waits_left_for_later() {
        let Some(host) = super::super::host() else {
            return;
        };
        let _ = host.log_messages();
        let Ok(list) = host.new_list() else {
            return;
        };
        let recorded = || COUNTS[C::Recorded as usize].load(Ordering::Relaxed);
        let start = recorded();
        assert!(!list.defer_wait());
        assert!(list.defer_wait(), "the second is one with the first");
        list.title_wait_call();
        assert_eq!(recorded(), start, "a call that waits leaves it");
        list.title_call();
        assert_eq!(recorded(), start + 1, "the next call records it");
        assert!(!list.take_wait());
        list.title_call();
        assert_eq!(recorded(), start + 1, "once");
        assert!(!list.defer_wait());
        list.close();
        assert_eq!(recorded(), start + 2, "the close records the last");
        assert_eq!(host.log_messages(), None, "the debug layer found an error");
        host.execute(&[&list]);
        list.reset();
        assert!(!list.take_wait());
        assert!(!list.defer_wait());
        // (What `reset` does with it.)
        list.forget_waits();
        assert!(!list.take_wait(), "a reset forgets it");
        list.close();
        assert_eq!(recorded(), start + 2);
    }

    fn tex(sync: [u32; 2], access: [u32; 2]) -> Read {
        Read { kind: 1, sync, access, layout: Some([0, 0]), resource: 0x1000 }
    }
    fn buf(sync: [u32; 2], access: [u32; 2]) -> Read {
        Read { kind: 2, sync, access, resource: 0x2000, ..Default::default() }
    }
    fn glob(sync: [u32; 2], access: [u32; 2]) -> Read {
        Read { kind: 0, sync, access, ..Default::default() }
    }
    const ALL_SHADING: u32 = 0x1000;
    const RT_SYNC: u32 = 0x40;
    const CS: u32 = 0x80;
    const RT: u32 = 0x8;
    const UAV: u32 = 0x10;
    const DSW: u32 = 0x20;
    const SRV: u32 = 0x80;
    const COPY_DEST: u32 = 0x400;
    const NO: u32 = ACCESS_NO_ACCESS;

    /// The access bits used are the PC's enum values.
    #[test]
    fn access_bits_are_the_pcs() {
        let v = |a: D3D12_BARRIER_ACCESS| a.0 as u32;
        assert_eq!(ACCESS_RENDER_TARGET, v(D3D12_BARRIER_ACCESS_RENDER_TARGET));
        assert_eq!(ACCESS_UAV, v(D3D12_BARRIER_ACCESS_UNORDERED_ACCESS));
        assert_eq!(ACCESS_DEPTH_WRITE, v(D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE));
        assert_eq!(ACCESS_NO_ACCESS, v(D3D12_BARRIER_ACCESS_NO_ACCESS));
        assert_eq!(ACCESS_COMMON, v(D3D12_BARRIER_ACCESS_COMMON));
        let writes = [
            D3D12_BARRIER_ACCESS_RENDER_TARGET,
            D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
            D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE,
            D3D12_BARRIER_ACCESS_COPY_DEST,
            D3D12_BARRIER_ACCESS_RESOLVE_DEST,
        ];
        let reads = [
            D3D12_BARRIER_ACCESS_DEPTH_STENCIL_READ,
            D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
            D3D12_BARRIER_ACCESS_COPY_SOURCE,
            D3D12_BARRIER_ACCESS_RESOLVE_SOURCE,
            D3D12_BARRIER_ACCESS_SHADING_RATE_SOURCE,
        ];
        assert_eq!(writes.iter().fold(0, |m, &a| m | v(a)), TEXTURE_WRITES);
        assert_eq!(writes.iter().chain(&reads).fold(0, |m, &a| m | v(a)), TEXTURE_ACCESS);
    }

    /// The title's shapes from the r26 log (`VICTORY_SYNC_GROUPS=log`) on a
    /// texture the host writes: each is ordered by our state moves or needs
    /// nothing.
    #[test]
    fn logged_shapes_narrow() {
        let w = Named::Written;
        // UAV -> render target (layout 3 -> 2).
        assert_eq!(need(&tex([ALL_SHADING, RT_SYNC], [UAV, RT]), w), Need::Covered);
        // render target -> NO_ACCESS (layout 0x1f): any later access.
        assert_eq!(need(&tex([RT_SYNC, 0], [RT, NO]), w), Need::Covered);
        // NONE -> render target: no earlier work.
        assert_eq!(need(&tex([0, RT_SYNC], [NO, RT]), w), Need::Nothing);
        // render target -> shader resource, and back; SRV -> depth write.
        assert_eq!(need(&tex([RT_SYNC, ALL_SHADING], [RT, SRV]), w), Need::Covered);
        assert_eq!(need(&tex([ALL_SHADING, RT_SYNC], [SRV, RT]), w), Need::Covered);
        assert_eq!(need(&tex([ALL_SHADING, 0x20], [SRV, DSW]), Named::Depth), Need::Covered);
        // Reads on both sides: nothing to order, of any texture.
        assert_eq!(need(&tex([ALL_SHADING, CS], [SRV, SRV | 0x800]), Named::Filled), Need::Nothing);
    }

    /// Unordered access on both sides needs a barrier on the texture (not
    /// on a depth texture's twins), also when the later access is not said.
    #[test]
    fn unordered_after_unordered() {
        assert_eq!(need(&tex([CS, CS], [UAV, UAV]), Named::Written), Need::Uav);
        assert_eq!(need(&tex([CS, CS], [UAV, UAV | SRV]), Named::Written), Need::Uav);
        assert_eq!(need(&tex([CS, 0], [UAV, NO]), Named::Written), Need::Uav);
        assert_eq!(need(&tex([CS, CS], [UAV, 0]), Named::Written), Need::Uav);
        assert_eq!(need(&tex([CS, CS], [SRV, UAV]), Named::Written), Need::Covered);
        assert_eq!(need(&tex([CS, CS], [UAV, UAV]), Named::Depth), Need::Global(Why::DepthUav));
        // Render target and depth writes after themselves: raster order.
        assert_eq!(need(&tex([RT_SYNC, RT_SYNC], [RT, RT]), Named::Written), Need::Covered);
        assert_eq!(need(&tex([0x20, 0x20], [DSW, DSW]), Named::Depth), Need::Covered);
    }

    /// Unknown or unproven means the wait: odd bits, COMMON or NO_ACCESS
    /// before, NONE with an access, resources not ours, textures the title
    /// fills with writes, copy destination after itself, buffers and global
    /// barriers with a write on either side.
    #[test]
    fn unknown_is_conservative() {
        let w = Named::Written;
        assert_eq!(need(&tex([CS, CS], [UAV, 0x0100_0000]), w), Need::Global(Why::Odd));
        assert_eq!(need(&tex([0x0200_0000, CS], [UAV, SRV]), w), Need::Global(Why::Odd));
        assert_eq!(need(&tex([0, CS], [UAV, SRV]), w), Need::Global(Why::Odd));
        assert_eq!(need(&tex([CS, CS], [NO | UAV, SRV]), w), Need::Global(Why::Odd));
        assert_eq!(need(&tex([CS, CS], [0, SRV]), w), Need::Global(Why::UnknownBefore));
        assert_eq!(need(&tex([CS, CS], [NO, SRV]), w), Need::Global(Why::UnknownBefore));
        // A vertex-buffer access on a texture.
        assert_eq!(need(&tex([CS, CS], [UAV, 0x1]), w), Need::Global(Why::Odd));
        for what in [Named::Unknown, Named::Buffer] {
            assert_eq!(need(&tex([CS, CS], [UAV, SRV]), what), Need::Global(Why::NotOurs));
            assert_eq!(need(&tex([CS, CS], [SRV, SRV]), what), Need::Global(Why::NotOurs));
        }
        assert_eq!(need(&tex([0x200, CS], [COPY_DEST, SRV]), Named::Filled), Need::Global(Why::Filled));
        assert_eq!(need(&tex([0x200, 0x200], [COPY_DEST, COPY_DEST]), w), Need::Global(Why::SameState));
        assert_eq!(need(&tex([0x200, 0], [COPY_DEST, NO]), w), Need::Global(Why::SameState));
        let b = Named::Buffer;
        assert_eq!(need(&buf([CS, CS], [UAV, UAV]), b), Need::Global(Why::BufferWrites));
        assert_eq!(need(&buf([CS, CS], [UAV, SRV]), b), Need::Global(Why::BufferWrites));
        assert_eq!(need(&buf([CS, CS], [SRV, UAV]), b), Need::Global(Why::BufferWrites));
        assert_eq!(need(&buf([CS, 0], [SRV, NO]), b), Need::Global(Why::BufferWrites));
        assert_eq!(need(&buf([CS, CS], [SRV, 0x2 | 0x200]), b), Need::Nothing);
        assert_eq!(need(&buf([CS, CS], [SRV, SRV]), Named::Written), Need::Global(Why::NotOurs));
        assert_eq!(need(&glob([CS, CS], [UAV, UAV]), Named::Unknown), Need::Global(Why::GlobalWrites));
        assert_eq!(need(&glob([CS, CS], [SRV, SRV]), Named::Unknown), Need::Nothing);
        assert_eq!(need(&glob([0, CS], [NO, UAV]), Named::Unknown), Need::Nothing);
        let odd = Read { kind: 5, sync: [CS, CS], access: [SRV, SRV], ..Default::default() };
        assert_eq!(need(&odd, Named::Written), Need::Global(Why::Odd));
    }

    /// A call keeps the wait if any barrier in it does; textures for
    /// unordered-access barriers are listed once, and too many keep it.
    #[test]
    fn calls_plan() {
        let what = |p: usize| if p >= 0x2000 { Named::Buffer } else { Named::Written };
        let none = plan(&[tex([0, RT_SYNC], [NO, RT])], what);
        assert_eq!(none.class, NARROW);
        let covered = plan(&[tex([RT_SYNC, ALL_SHADING], [RT, SRV]), tex([0, RT_SYNC], [NO, RT])], what);
        assert_eq!(covered.class, NARROW | COVERED);
        assert!(covered.uavs().is_empty());
        let mut a = tex([CS, CS], [UAV, UAV]);
        let uav = plan(&[a, a, tex([RT_SYNC, ALL_SHADING], [RT, SRV])], what);
        assert_eq!(uav.class, NARROW | COVERED);
        assert_eq!(uav.uavs(), &[0x1000]);
        let kept = plan(&[a, buf([CS, CS], [UAV, UAV])], what);
        assert_eq!(kept.class, NEEDS_WAIT | (Why::BufferWrites as u32) << WHY_SHIFT);
        assert!(kept.uavs().is_empty());
        let many: Vec<Read> = (0..=MOST_UAVS)
            .map(|i| {
                a.resource = 0x100 + i * 8;
                a
            })
            .collect();
        assert_eq!(plan(&many, what).class, NEEDS_WAIT | (Why::ManyUav as u32) << WHY_SHIFT);
        assert_eq!(plan(&many[..MOST_UAVS], what).uavs().len(), MOST_UAVS);
        // Every reason has its counter.
        for why in 1..=Why::ManyUav as usize {
            assert!(KEPT.get(why - 1).is_some());
        }
    }

    /// A list starts not clean; a wait makes it clean; work that picks views
    /// makes it not clean again, and records a wait owed first; the close
    /// records one owed. (No GPU work runs; the debug layer checks the
    /// recording.)
    #[test]
    fn owed_waits() {
        let Some(host) = super::super::host() else {
            return;
        };
        let _ = host.log_messages();
        let Ok(list) = host.new_list() else {
            return;
        };
        let recorded = || COUNTS[C::Recorded as usize].load(Ordering::Relaxed);
        assert!(!list.waits.clean.load(Ordering::Relaxed), "a new list is not clean");
        // (`global_wait` sets the flags only with the switch on; as it does.)
        list.waits.clean.store(true, Ordering::Relaxed);
        list.waits.waited.store(true, Ordering::Relaxed);
        list.waits.owed.store(true, Ordering::Relaxed);
        let start = recorded();
        list.picking_work();
        assert_eq!(recorded(), start + 1, "the owed wait goes before work that picks views");
        assert!(!list.waits.clean.load(Ordering::Relaxed));
        list.picking_work();
        assert_eq!(recorded(), start + 1, "owed once");
        list.forget_waits();
        assert!(!list.waits.waited.load(Ordering::Relaxed) && !list.waits.owed.load(Ordering::Relaxed));
        list.close();
        assert_eq!(host.log_messages(), None, "the debug layer found an error");
    }

    /// The stats fields match the columns, before and after a take.
    #[test]
    fn fields_match_columns() {
        let n = columns().split(',').count();
        assert_eq!(fields().split(',').count(), n);
        add(C::GroupCalls, 3);
        let _ = take(1.0);
        assert_eq!(fields().split(',').count(), n);
    }
}
