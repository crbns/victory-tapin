//! Texture correctness ports (2026-11-28; `docs/findings-2026-11.md`,
//! "texture correctness ports"): switches, the state some of them keep, and
//! one line of counters every five seconds. Each switch is off by default.
//!
//! From Xeltax/VIcky's streamed-texture set (`texstale.rs` there, GPL-3),
//! re-made on this tree:
//! - `VICTORY_DS_HOLD=1` ([`ds_hold`]): a slot picked by index is not
//!   uploaded while a DirectStorage request writes into its memory.
//! - `VICTORY_NO_WAIT_FALLBACK=1` ([`no_wait_fallback`]): a texture refresh
//!   that did not wait (`VICTORY_TEXTURE_NO_WAIT=1`) and took nothing (a page
//!   missing) makes the slots of that memory due again.
//! - `VICTORY_RECHECK_PARTLY=1` ([`recheck_partly`]): a texture uploaded in
//!   part is looked at with a fingerprint, not by its mapped bytes alone.
//! - `VICTORY_HEAP_RECHECK_MIPS=1` ([`recheck_mips`]) and
//!   `VICTORY_HEAP_RECHECK_EVERY=<frames>` ([`recheck_every`]): the looks
//!   after a whole upload read the start of every level, and go on.
//!
//! The line also counts the other ports of the day: `VICTORY_TEXTURE_OOM_RETRY`
//! (`crate::resource`), `VICTORY_ALIAS_TEXTURES` (`crate::watch`),
//! `VICTORY_QUEUE_TURNS` and the hold-on-reschedule fix
//! (`crate::descriptor::host`), the sRGB view casts and the BCPack fixes.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

use crate::object::This;

fn switch(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| v == "1")
}

// `VICTORY_DS_HOLD`.

/// Whether a slot picked by index waits while a DirectStorage request is
/// writing into its memory (`VICTORY_DS_HOLD=1`; off by default: uploaded
/// with what the pages held, as before, and again once the write is told).
/// After Xeltax/VIcky: 10,700-16,900 slots a run were uploaded before the
/// write that filled them, which was then only counted. Held a frame at a
/// time, at most [`DS_HOLD_MOST`] times for one write of the slot; a
/// request pending for over [`DS_PENDING_MS`] holds nothing.
pub fn ds_hold() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| switch("VICTORY_DS_HOLD"))
}

/// Holds of one write of a slot, after which it is uploaded anyway.
pub(crate) const DS_HOLD_MOST: u8 = 16;

/// A request pending longer than this holds no slot.
pub(crate) const DS_PENDING_MS: u64 = 1000;

struct Pending {
    id: u64,
    start: u64,
    end: u64,
    since: u64,
}

static PENDING: Mutex<Vec<Pending>> = Mutex::new(Vec::new());
static PENDING_N: AtomicUsize = AtomicUsize::new(0);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Holds by slot: the write held and how often.
static HOLDS: Mutex<Option<HashMap<u32, (u64, u8)>>> = Mutex::new(None);

/// `VICTORY_DS_HOLD`, since the start: requests noted; looks held; slots
/// uploaded anyway after [`DS_HOLD_MOST`] holds; looks that found only
/// requests pending over [`DS_PENDING_MS`].
pub(crate) static DS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// A DirectStorage request writing title memory: noted from its start
/// until this is dropped, after the GPU side was told the bytes are there.
pub struct PendingWrite(u64);

impl Drop for PendingWrite {
    fn drop(&mut self) {
        let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        pending.retain(|p| p.id != self.0);
        PENDING_N.store(pending.len(), Relaxed);
    }
}

/// The runtime starts a DirectStorage request that writes title memory
/// `ranges` (address, bytes): a slot picked by index there is held until
/// what this returns is dropped ([`ds_hold`]). `None` with the switch off.
pub fn title_memory_write_pending(ranges: &[(usize, usize)]) -> Option<PendingWrite> {
    if !ds_hold() || ranges.is_empty() {
        return None;
    }
    let id = NEXT_ID.fetch_add(1, Relaxed);
    let since = crate::host::coarse_ms();
    let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    for &(at, len) in ranges.iter().filter(|r| r.1 > 0) {
        pending.push(Pending { id, start: at as u64, end: at.saturating_add(len) as u64, since });
    }
    PENDING_N.store(pending.len(), Relaxed);
    DS[0].fetch_add(1, Relaxed);
    Some(PendingWrite(id))
}

/// Whether slot `index` (handed out with `write`), a placed texture in
/// title memory `[at, at + len)`, is held a frame because a DirectStorage
/// request writes there ([`ds_hold`]).
pub(crate) fn ds_holds(index: u32, write: u64, at: u64, len: u64) -> bool {
    if !ds_hold() || PENDING_N.load(Relaxed) == 0 {
        return false;
    }
    let end = at.saturating_add(len);
    let (now, mut stale) = (crate::host::coarse_ms(), false);
    let under = {
        let pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        pending.iter().filter(|p| p.start < end && at < p.end).any(|p| {
            let fresh = now.saturating_sub(p.since) <= DS_PENDING_MS;
            stale |= !fresh;
            fresh
        })
    };
    if !under {
        if stale {
            DS[3].fetch_add(1, Relaxed);
        }
        return false;
    }
    let mut holds = HOLDS.lock().unwrap_or_else(|e| e.into_inner());
    let holds = holds.get_or_insert_with(HashMap::new);
    if holds.len() >= 1 << 16 {
        holds.clear();
    }
    let entry = holds.entry(index).or_insert((write, 0));
    if entry.0 != write {
        *entry = (write, 0);
    }
    if entry.1 >= DS_HOLD_MOST {
        DS[2].fetch_add(1, Relaxed);
        return false;
    }
    entry.1 += 1;
    DS[1].fetch_add(1, Relaxed);
    true
}

// `VICTORY_NO_WAIT_FALLBACK`.

/// Whether a texture refresh that did not wait (`VICTORY_TEXTURE_NO_WAIT=1`)
/// and took nothing because a page was missing (a staging buffer filled
/// before keeps its old bytes) makes the slots of placed textures in that
/// memory due again (`VICTORY_NO_WAIT_FALLBACK=1`; off by default: left as
/// it was, as before). A texture picked by index has no next refresh: its
/// staging buffer goes with the upload, so nothing read it again (after
/// Xeltax/VIcky, on fxceless PR #1392). Bounded by the queue's own count of
/// short fillings in a row (`crate::descriptor::host::read_short`). The
/// fill of a staging buffer never filled is `VICTORY_TEXTURE_FILL` (on).
pub(crate) fn no_wait_fallback() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| switch("VICTORY_NO_WAIT_FALLBACK"))
}

/// `VICTORY_NO_WAIT_FALLBACK`, since the start: refreshes that took nothing
/// and made their slots due again.
pub(crate) static NO_WAIT_DUE: AtomicU64 = AtomicU64::new(0);

// `VICTORY_RECHECK_PARTLY`.

/// Whether a placed texture uploaded in part has a fingerprint of its
/// memory noted (every level's start read too), and a look that finds no
/// more of it mapped asks that fingerprint: changed, the slot is uploaded
/// although no more is mapped (`VICTORY_RECHECK_PARTLY=1`; off by default:
/// by its mapped bytes alone, as before). Bytes that land in pages already
/// mapped were never uploaded (after Xeltax/VIcky). At most
/// [`PARTLY_A_FRAME`] such fingerprints a frame.
pub(crate) fn recheck_partly() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| switch("VICTORY_RECHECK_PARTLY"))
}

/// Fingerprints of textures uploaded in part asked at most this often a frame.
pub(crate) const PARTLY_A_FRAME: u64 = 256;

struct Partly {
    write: u64,
    at: u64,
    len: u64,
    ranges: Vec<(u64, u64)>,
    print: u64,
}

static PARTLY: Mutex<Option<HashMap<u32, Partly>>> = Mutex::new(None);

/// (frame, fingerprints asked in it) for [`PARTLY_A_FRAME`].
static PARTLY_FRAME: Mutex<(u64, u64)> = Mutex::new((0, 0));

/// `VICTORY_RECHECK_PARTLY`, since the start: uploads that noted a
/// fingerprint; looks that found it the same; found it changed (uploaded
/// again); looks past the budget of a frame (by the mapping alone).
pub(crate) static PARTLY_COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Slot `index` (with `write`) was uploaded with only part of its memory
/// `[at, at + len)` mapped: its fingerprint is noted ([`recheck_partly`]).
pub(crate) fn note_partly(index: u32, write: u64, at: u64, len: u64, resource: This) {
    let ranges = crate::texture::level_samples(resource, at, len, 1 << 10, 64);
    let print = crate::texture::fingerprint_with(at, len, &ranges);
    let mut partly = PARTLY.lock().unwrap_or_else(|e| e.into_inner());
    let partly = partly.get_or_insert_with(HashMap::new);
    if partly.len() >= 1 << 16 {
        partly.clear();
    }
    partly.insert(index, Partly { write, at, len, ranges, print });
    PARTLY_COUNTS[0].fetch_add(1, Relaxed);
}

/// Whether slot `index` (with `write`), uploaded in part from
/// `[at, at + len)` and found with no more of it mapped, has changed since
/// ([`note_partly`]); false without a fingerprint or past the frame's
/// budget.
pub(crate) fn partly_changed(index: u32, write: u64, at: u64, len: u64, frame: u64) -> bool {
    let noted = {
        let partly = PARTLY.lock().unwrap_or_else(|e| e.into_inner());
        partly
            .as_ref()
            .and_then(|p| p.get(&index))
            .filter(|p| p.write == write && p.at == at && p.len == len)
            .map(|p| (p.ranges.clone(), p.print))
    };
    let Some((ranges, print)) = noted else {
        return false;
    };
    {
        let mut asked = PARTLY_FRAME.lock().unwrap_or_else(|e| e.into_inner());
        if asked.0 != frame {
            *asked = (frame, 0);
        }
        if asked.1 >= PARTLY_A_FRAME {
            PARTLY_COUNTS[3].fetch_add(1, Relaxed);
            return false;
        }
        asked.1 += 1;
    }
    let changed = crate::texture::fingerprint_with(at, len, &ranges) != print;
    PARTLY_COUNTS[if changed { 2 } else { 1 }].fetch_add(1, Relaxed);
    changed
}

// `VICTORY_HEAP_RECHECK_MIPS`, `VICTORY_HEAP_RECHECK_EVERY`.

/// Whether the looks again at a slot uploaded whole also read the first
/// KiB of every level of every slice, at most 64 ranges
/// (`VICTORY_HEAP_RECHECK_MIPS=1`; off by default: three windows of 16 KiB,
/// as before). A level 1 to 3 that streams in alone changes none of the
/// windows (fxceless 262625e33, fork PR #559, as Xeltax/VIcky ported it).
pub(crate) fn recheck_mips() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| switch("VICTORY_HEAP_RECHECK_MIPS"))
}

/// After the last of the looks again at a slot uploaded whole
/// (`crate::draw` `RECHECK_FRAMES`, 400 frames after the one before), it is
/// looked at again every this many frames for as long as it holds its view
/// (`VICTORY_HEAP_RECHECK_EVERY=<frames>`, at least 60; unset: no more
/// looks, as before). Xeltax/VIcky measured 960 with the mips at no fps
/// cost (RTX 4080).
pub(crate) fn recheck_every() -> Option<u64> {
    static EVERY: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *EVERY.get_or_init(|| {
        let every = std::env::var("VICTORY_HEAP_RECHECK_EVERY").ok()?.trim().parse::<u64>().ok().filter(|&n| n > 0)?;
        Some(every.max(60))
    })
}

/// The level ranges noted per slot (write, ranges) for the looks again.
static MIPS: Mutex<Option<HashMap<u32, (u64, Vec<(u64, u64)>)>>> = Mutex::new(None);

/// `VICTORY_HEAP_RECHECK_MIPS`, since the start: fingerprints made with the
/// levels; level ranges read; looks with no ranges noted (read as before).
pub(crate) static MIPS_COUNTS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// The fingerprint of slot `index`'s texture `resource` uploaded whole from
/// `[at, at + len)`, for its looks again: with every level's start
/// ([`recheck_mips`]; noted for the looks) or as before.
pub(crate) fn upload_print(index: u32, write: u64, at: u64, len: u64, resource: This) -> u64 {
    if !recheck_mips() {
        return crate::texture::fingerprint(at, len);
    }
    let ranges = crate::texture::level_samples(resource, at, len, 1 << 10, 64);
    let print = crate::texture::fingerprint_with(at, len, &ranges);
    MIPS_COUNTS[0].fetch_add(1, Relaxed);
    MIPS_COUNTS[1].fetch_add(ranges.len() as u64, Relaxed);
    let mut mips = MIPS.lock().unwrap_or_else(|e| e.into_inner());
    let mips = mips.get_or_insert_with(HashMap::new);
    if mips.len() >= 1 << 17 {
        mips.clear();
    }
    mips.insert(index, (write, ranges));
    print
}

/// The fingerprint a look again at slot `index` (with `write`) takes of
/// `[at, at + len)`: as [`upload_print`] made it.
pub(crate) fn look_print(index: u32, write: u64, at: u64, len: u64) -> u64 {
    if !recheck_mips() {
        return crate::texture::fingerprint(at, len);
    }
    let ranges = {
        let mips = MIPS.lock().unwrap_or_else(|e| e.into_inner());
        mips.as_ref().and_then(|m| m.get(&index)).filter(|m| m.0 == write).map(|m| m.1.clone())
    };
    let Some(ranges) = ranges else {
        // (Noted before the map was cleared: read with no ranges, which
        // differs from the print noted and uploads the slot once more.)
        MIPS_COUNTS[2].fetch_add(1, Relaxed);
        return crate::texture::fingerprint_with(at, len, &[]);
    };
    MIPS_COUNTS[0].fetch_add(1, Relaxed);
    MIPS_COUNTS[1].fetch_add(ranges.len() as u64, Relaxed);
    crate::texture::fingerprint_with(at, len, &ranges)
}

/// Looks again past the schedule (`VICTORY_HEAP_RECHECK_EVERY`), since the start.
pub(crate) static EVERY_LOOKS: AtomicU64 = AtomicU64::new(0);

// The line.

/// Every five seconds (called with the texture queue's room line): what
/// the ports of `docs/findings-2026-11.md` "texture correctness ports" did
/// since the start. Said only when one of their switches is on or one of
/// the always-on fixes did something.
pub(crate) fn line() {
    use crate::resource::{OOM_MADE, OOM_REFUSED, OOM_RETRY, OOM_TEXTURES, OOM_WAITED};
    let load = |a: &AtomicU64| a.load(Relaxed);
    let oom = OOM_RETRY.each_ref().map(load);
    let alias = crate::watch::ALIAS_TEXTURES.each_ref().map(load);
    let ds = DS.each_ref().map(load);
    let partly = PARTLY_COUNTS.each_ref().map(load);
    let mips = MIPS_COUNTS.each_ref().map(load);
    let bc = victory_formats::bcpack::FIX_COUNTS.each_ref().map(load);
    let replaced = load(&crate::descriptor::host::HOLDS_REPLACED);
    let srgb = load(&crate::descriptor::host::SRGB_VIEWS_KEPT);
    let any_switch = crate::resource::oom_retry()
        || crate::watch::alias_textures()
        || crate::descriptor::host::queue_turns()
        || ds_hold()
        || no_wait_fallback()
        || recheck_partly()
        || recheck_mips()
        || recheck_every().is_some()
        || bc[0] > 0;
    if !any_switch && replaced == 0 && srgb == 0 {
        return;
    }
    tracing::info!(
        "texture correctness (since the start): out of memory (VICTORY_TEXTURE_OOM_RETRY {}): {} refusals of {} textures, {} \
         asks within the wait, {} made after, {} slots held for it; other addresses told (VICTORY_ALIAS_TEXTURES {}): {} \
         times, {} pages; queue turns (VICTORY_QUEUE_TURNS {}); holds dropped for a newer time {replaced}; sRGB views \
         kept {srgb}; DirectStorage holds (VICTORY_DS_HOLD {}): {} requests, {} looks held, {} uploaded anyway, {} found \
         only stale requests; no-wait refreshes that took nothing made due again (VICTORY_NO_WAIT_FALLBACK {}): {}; \
         uploaded in part (VICTORY_RECHECK_PARTLY {}): {} noted, {} the same, {} changed and uploaded, {} past the \
         frame's budget; level looks (VICTORY_HEAP_RECHECK_MIPS {}): {} fingerprints, {} ranges, {} without ranges; \
         looks past the schedule (VICTORY_HEAP_RECHECK_EVERY {:?}): {}; BCPack fixes (VICTORY_BCPACK_FIXES): {} \
         streams, {} finished lanes, {} refills kept, {} BC7 blocks on entry 0",
        u8::from(crate::resource::oom_retry()),
        oom[OOM_REFUSED],
        oom[OOM_TEXTURES],
        oom[OOM_WAITED],
        oom[OOM_MADE],
        load(&crate::draw::HEAP_TEXTURES_OOM_HELD),
        u8::from(crate::watch::alias_textures()),
        alias[0],
        alias[1],
        u8::from(crate::descriptor::host::queue_turns()),
        u8::from(ds_hold()),
        ds[0],
        ds[1],
        ds[2],
        ds[3],
        u8::from(no_wait_fallback()),
        load(&NO_WAIT_DUE),
        u8::from(recheck_partly()),
        partly[0],
        partly[1],
        partly[2],
        partly[3],
        u8::from(recheck_mips()),
        mips[0],
        mips[1],
        mips[2],
        recheck_every(),
        load(&EVERY_LOOKS),
        bc[0],
        bc[1],
        bc[2],
        bc[3],
    );
}
