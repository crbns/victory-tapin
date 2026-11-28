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
}

const COUNTED: usize = C::CallsNoWait as usize + 1;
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

const READ_GROUPS: u8 = 1;
const LOG_GROUPS: u8 = 2;
const SKIP_GROUPS: u8 = 4;

/// `VICTORY_SYNC_GROUPS`: bits [`READ_GROUPS`], [`LOG_GROUPS`], [`SKIP_GROUPS`].
fn groups_mode() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = match std::env::var("VICTORY_SYNC_GROUPS").as_deref() {
            Ok("stats") => READ_GROUPS,
            Ok("log") => READ_GROUPS | LOG_GROUPS,
            Ok("skip") => READ_GROUPS | SKIP_GROUPS,
            Ok("skip-log") => READ_GROUPS | LOG_GROUPS | SKIP_GROUPS,
            _ => 0,
        };
        // Read with the fault-safe copy only.
        if mode != 0 && !crate::safecopy::on() {
            tracing::warn!("VICTORY_SYNC_GROUPS needs the safe copy (VICTORY_SAFE_COPY not 0): groups are not read");
            return 0;
        }
        mode
    })
}

/// A call of the title's barrier groups waits for earlier work (or was not
/// read: then it is taken to).
pub(crate) const NEEDS_WAIT: u8 = 1;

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

/// The class of a call of the title's barrier groups: [`NEEDS_WAIT`] unless
/// the groups were read (`VICTORY_SYNC_GROUPS`) and none of their barriers
/// waits. Read at the title's call, while its groups are there; counted.
pub(crate) fn classify_groups(count: u32, groups: *const u8) -> u8 {
    let mode = groups_mode();
    if mode == 0 || count == 0 {
        return NEEDS_WAIT;
    }
    let Some(read) = read_groups(count, groups) else {
        add(C::Unread, 1);
        return NEEDS_WAIT;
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
    if wait { NEEDS_WAIT } else { 0 }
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
    pub(crate) fn title_wait(&self, class: u8, upper_too: bool) {
        if upper_too && upper() {
            add(C::SkippedUpper, 1);
            return;
        }
        if class & NEEDS_WAIT == 0 && groups_mode() & SKIP_GROUPS != 0 {
            add(C::SkippedNone, 1);
            return;
        }
        if merge() {
            if self.defer_wait() {
                add(C::Merged, 1);
            }
            return;
        }
        self.record_wait();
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
    }

    fn record_wait(&self) {
        add(C::Recorded, 1);
        // SAFETY: an open list; the barrier names no resource.
        unsafe { self.list.ResourceBarrier(&[global_barrier()]) };
    }
}

/// A second's counts, per frame ([`take`]).
#[derive(Clone, Copy, Default)]
pub(crate) struct Taken {
    per_frame: [f64; COUNTED],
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
    "sync_title_waits,sync_recorded,sync_merged,sync_skipped,sync_state_moves,sync_clamp_passes,sync_place_waits,sync_cuts"
}

/// The last second's values for [`columns`] (empty before the first).
pub(super) fn fields() -> String {
    let Some(t) = *LAST.lock().unwrap_or_else(|e| e.into_inner()) else {
        return ",".repeat(columns().split(',').count() - 1);
    };
    let v = |c: C| t.per_frame[c as usize];
    format!(
        "{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.2}",
        v(C::GroupCalls) + v(C::Syncs) + v(C::LegacyBuffers),
        v(C::Recorded),
        v(C::Merged),
        v(C::SkippedNone) + v(C::SkippedUpper),
        v(C::StateMoves),
        v(C::ClampPasses),
        v(C::PlaceWaits),
        v(C::Cuts),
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
