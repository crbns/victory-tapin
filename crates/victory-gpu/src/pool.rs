//! Host memory for the textures the title fills, and for their staging
//! buffers, cut from blocks made once.
//!
//! Each such texture had an allocation of its own and its staging buffer
//! another. On an RX 7900 XTX an allocation takes about 310 microseconds
//! whatever its size, on one thread (`texture::allocation_costs`), and a
//! texture cut from a block 6: the pass that makes the textures shaders
//! pick by index (`draw.rs` `heap_textures`) got through 350-500 of the
//! 24,000 queued when the world loads in each of its 250 ms turns, some
//! forty seconds of a world without its textures.
//! `VICTORY_TEXTURE_POOL=0` makes every one an allocation of its own again.
//!
//! A piece given back is used again only two seconds later (nothing the card
//! was told before that is still running: Windows resets a card that takes
//! that long over one submission), and by then no list names it (the owners' rule, as for allocations of their own): a
//! texture's piece comes back when the last reference to the host texture
//! goes (an object of ours the texture holds says so), a staging buffer's
//! when the last list that recorded its copy is reset.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// Bytes of a block; pieces of more than half of one are not pooled (with
/// blocks made ahead, [`ahead`]: of more than one).
const BLOCK: u64 = 64 << 20;
/// [`BLOCK`], for the VRAM snapshot (`crate::vram`).
pub(crate) const BLOCK_BYTES: u64 = BLOCK;
/// Blocks with nothing in them that are kept.
const SPARE: usize = 2;
/// The same while the card has room ([`room`]): 4 GiB of them.
const SPARE_KEPT: usize = 64;
/// The same of blocks of staging buffers, which are the PC's memory: run
/// crash-1 held 5.2 GB of them.
const STAGING_KEPT: usize = 8;
/// How many are kept now.
static SPARES: AtomicUsize = AtomicUsize::new(SPARE);

/// Sets how many empty blocks stay, by the card's memory (budget and use):
/// [`SPARE_KEPT`] below 85 % ([`crate::host::keep_freed`]), else [`SPARE`].
/// Asked once a second.
pub(crate) fn room(memory: Option<[u64; 4]>) {
    let pressure = crate::residency::pressured();
    let limit = spares(memory, crate::host::keep_freed() && !pressure);
    SPARES.store(limit, Ordering::Relaxed);
    let tick = now();
    // Who keeps shared depth textures (`VICTORY_DEPTH_TRACE`; off: nothing).
    crate::depthtrace::tick();
    // A full pool can become idle while another subsystem needs the VRAM.
    // A busy allocator observes the new limit on its next allocation or tick.
    if let Ok(mut pool) = TEXTURES.try_lock() {
        pool.reclaim(tick, limit, true);
        // Blocks to drain, cold blocks marked, the line every 5 s
        // (`VICTORY_POOL_DRAIN`, `VICTORY_COLD_FRAMES`).
        if drain_on() {
            pool.choose_drain(tick, memory, drain_percent(), drain_at_percent());
        }
        if cold_frames() > 0 {
            mark_cold(&mut pool);
        }
        static LINE: AtomicU64 = AtomicU64::new(0);
        if (tracking() || crate::resource::target_evict_frames() > 0) && tick >= LINE.load(Ordering::Relaxed) {
            LINE.store(tick + 5000, Ordering::Relaxed);
            drain_line(&pool);
            if drain_on() {
                pool_line(&pool, memory, tick);
            }
        }
    }
    if let Ok(mut pool) = STAGING.try_lock() {
        let staging_limit = if crate::residency::critical_commit() {
            0
        } else if pressure {
            1
        } else {
            limit
        };
        pool.reclaim(tick, staging_limit, true);
    }
}

fn spares(memory: Option<[u64; 4]>, keep: bool) -> usize {
    match memory {
        Some([budget, used, ..]) if keep && u128::from(used) * 100 < u128::from(budget) * 85 => spare_kept(),
        _ => SPARE,
    }
}

/// The empty blocks kept while the card has room ([`room`]):
/// `VICTORY_POOL_SPARE_BLOCKS=<n>` (unset: [`SPARE_KEPT`], 64 blocks, 4 GiB;
/// never fewer than [`SPARE`]). On an 8 GB card 64 empty blocks are half
/// its memory: kept while the card is under 85 % they hold it until the
/// next look finds it over, and textures made meanwhile go into new blocks.
fn spare_kept() -> usize {
    static KEPT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *KEPT.get_or_init(|| spare_kept_from(std::env::var("VICTORY_POOL_SPARE_BLOCKS").ok().as_deref()))
}

fn spare_kept_from(value: Option<&str>) -> usize {
    value.and_then(|v| v.trim().parse::<usize>().ok()).map_or(SPARE_KEPT, |n| n.clamp(SPARE, SPARE_KEPT))
}

/// Textures of more than so many bytes get an allocation of their own, not
/// a piece of a block (`VICTORY_POOL_MAX_KB=<KiB>`; unset: every texture up
/// to half a block, as before). A large texture wants one unbroken range:
/// let go, its range is taken by small ones in pieces, and the next large
/// one finds no range long enough and makes a new block beside the free
/// memory (766 MB free inside 43 blocks in run 20261128-022832). Made on
/// their own, large textures give their memory back to the card whole, and
/// the blocks hold small textures only, whose holes any small one fits.
/// What it costs: an allocation is about 0.3 ms against a few
/// microseconds for a piece, for the few large textures. Counted
/// ([`POOL_CUTS`]).
fn max_pooled() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        std::env::var("VICTORY_POOL_MAX_KB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&kb| kb > 0)
            .map_or(u64::MAX, |kb| kb << 10)
    })
}

/// Since the start: textures made on their own for [`max_pooled`], and
/// their bytes.
pub(crate) static POOL_CUTS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Milliseconds until a piece given back is used again. (It was three
/// frames, a tenth of a second while the title shows a loading screen at 30
/// a second, with up to 18 submissions in the air.)
const REST: u64 = 2500;

fn now() -> u64 {
    crate::host::now_ms()
}

pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_POOL").is_none_or(|v| v != "0"))
}

/// Whether a new block of textures is made only while the card has room for
/// it (fxceless 2eade68c, ported; here off by default: `VICTORY_POOL_GATE=1`
/// turns it on; unset or `0`: whenever no block has room, as before).
///
/// A block is 64 MiB and goes back to the card only when its last texture
/// does ([`Pool::reclaim`]). The texture queue and the sweep
/// (`crate::resource::room`, `let_go_idle`) weighed the card's use *less the
/// free part of the blocks*, so whenever a texture fitted no free piece
/// (pieces rest for 2.5 s, and a large texture wants one unbroken range) a
/// new block was made beside them and the card's use went up for good: run
/// 423 stood 0.8 to 1.0 GB over its budget for seven minutes with 1.5 to
/// 2.6 GB free inside the blocks, frames of 162 ms where sessions under the
/// budget had 90. With this a block is made only while the card's whole
/// use, with that block and with what is still to come of render targets
/// and buffer copies, stays under the queue's line
/// (`crate::resource::block_room`). Without that room a texture goes into a
/// free piece of a block there is, or it waits: the texture pass leaves its
/// slot due (`draw.rs` `heap_textures`; the slot shows what it showed), and
/// the queue and the sweep then go by the free part of the blocks
/// (`crate::resource::weighed`). A texture that cannot wait (a draw reads it
/// through a table now, or a bake) still gets its block ([`PAST`]). Nothing
/// is moved, and nothing is given back that was not before.
pub(crate) fn gate() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_GATE").is_some_and(|v| v == "1"))
}

/// Whether a piece is cut from the fullest block that has room for it
/// (`VICTORY_POOL_FULLEST=1`; off by default here, as fxceless's launcher
/// keeps it: from the first, as before).
///
/// Once no block can be made ([`gate`]) the blocks there are must do. A
/// block that holds little gets nothing new while a fuller one has room: it
/// keeps its long free ranges for the large textures, and it empties as its
/// textures go, and an empty block goes back to the card by the rule there
/// was ([`Pool::reclaim`]). From the first block with room, every block got
/// small textures into its holes and stayed.
fn fullest() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_FULLEST").is_some_and(|v| v == "1"))
}

// Blocks that drain (`VICTORY_POOL_DRAIN`) and cold blocks
// (`VICTORY_COLD_FRAMES`). Run 20261128-033706 (r26) stood over the card's
// budget for the whole second half of 22 minutes with its 45 blocks
// (2,880 MB) holding 1,706 MB of textures: 993 MB free and 181 MB resting
// in ranges of at most 64 MB, most blocks' longest free range under 2 MB.
// The pieces left in a block keep it, and the spare rule lets go only of
// empty blocks. The snapshots had 4 to 12 blocks under a quarter full at
// every minute (6 blocks holding 12.6 MB at the last).

/// Whether texture blocks that hold little are drained
/// (`VICTORY_POOL_DRAIN=1`; off by default: as before). Once a second
/// ([`room`]), while the card's use is at [`drain_at_percent`] of its
/// budget or more, or the blocks hold under 60 % of themselves, and the
/// blocks have two blocks' worth free or resting, up to [`DRAIN_AT_ONCE`]
/// blocks that hold under [`drain_percent`] % of a block are marked, the
/// emptiest first, as long as the other blocks have twice their textures'
/// bytes free. A marked block takes no new piece, and the texture pass lets
/// go of the host copies of its textures as `crate::resource::regrow` lets
/// go of copies made smaller (`crate::resource::drain_moves`, up to
/// [`drain_bytes`] a second): the slots go on showing the old copy until
/// the new one, made in another block from title memory, is uploaded; the
/// old copy is dropped once no submission can use it, and its piece rests
/// before it counts as free. A block emptied so goes back to the card at
/// once. Textures the card wrote into (they are not title memory's) are not
/// moved: a block that holds one does not empty, and after
/// [`DRAIN_GIVE_UP_MS`] it is given up and not chosen again for
/// [`DRAIN_AGAIN_MS`].
pub(crate) fn drain_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_DRAIN").is_some_and(|v| v == "1")) || compact_on()
}

// Compaction to the live bytes (`VICTORY_POOL_COMPACT`), r31. Runs
// 20261128-151531 and -145459 (r30) kept 50 and 44 blocks from the world's
// load to the end: all of them made within ten seconds of the load (25 to
// 36 s), when the title made some 2.7 GB of textures, after which it and the
// sweep let go of 1.5 GB of them, a piece here and a piece there, so that no
// block emptied. 151531 then held 1,400 MB free in its blocks for half an hour
// while the card stood 900 to 1,400 MB over its budget. The drain at 25 %
// (above) gives back the nearly empty blocks; this gives back every block
// that the live bytes and a headroom do not need.

/// Whether texture blocks are drained until they hold the live bytes and a
/// headroom, not only those under [`drain_percent`] (`VICTORY_POOL_COMPACT=1`;
/// off by default: as before). It turns on the drain ([`drain_on`]) and its
/// way of moving textures (`crate::resource::drain_moves`), and replaces its
/// choice ([`Pool::choose_drain`], [`compact_choice`]): once a second, the
/// emptiest blocks are chosen, as many as can go while the other blocks keep
/// free (with what rests in them) the bytes to be moved there and the
/// headroom ([`compact_headroom`]). The headroom is
/// `VICTORY_POOL_HEADROOM_MB` (256) while the card's use is at
/// [`drain_at_percent`] of its budget or more, less what the card is over its
/// budget (never under one block), and twice it below that line. Nothing is
/// chosen while the pool grows (a block made in the last
/// [`COMPACT_HOLD_MS`]: a world loading), nor a block whose largest texture
/// fits no free range of another. Textures are moved faster the further the
/// card is over its budget ([`move_budget`]).
pub(crate) fn compact_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_COMPACT").is_some_and(|v| v == "1"))
}

/// `VICTORY_POOL_HEADROOM_MB` (256, 64 to 4096), in bytes ([`compact_on`]).
fn headroom() -> u64 {
    static MB: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MB.get_or_init(|| number_from(std::env::var("VICTORY_POOL_HEADROOM_MB").ok().as_deref(), 256, 64, 4096)) << 20
}

/// The free bytes the blocks keep beyond their live bytes ([`compact_on`]),
/// of `headroom` bytes, with the card's memory `memory` (budget, use) and the
/// share of its budget from which it is tight (`at_percent`): tight, the
/// headroom less what the card is over its budget, never under one block;
/// not tight, twice the headroom; without the system's numbers, the headroom.
fn compact_headroom(headroom: u64, memory: Option<[u64; 4]>, at_percent: u64) -> u64 {
    match memory {
        Some([budget, used, ..]) if u128::from(used) * 100 >= u128::from(budget) * u128::from(at_percent) => {
            headroom.saturating_sub(used.saturating_sub(budget)).max(BLOCK)
        }
        Some(_) => headroom.saturating_mul(2),
        None => headroom,
    }
}

/// Bytes of host copies the texture pass lets go a second to move them
/// (`crate::resource::drain_moves`): [`drain_bytes`], and with compaction
/// ([`compact_on`]) once more for each 256 MiB the card is over its budget,
/// at most four times it.
pub(crate) fn move_budget(memory: Option<[u64; 4]>) -> u64 {
    move_budget_of(drain_bytes(), compact_on(), memory)
}

fn move_budget_of(base: u64, compact: bool, memory: Option<[u64; 4]>) -> u64 {
    let over = match memory {
        Some([budget, used, ..]) if compact => used.saturating_sub(budget),
        _ => 0,
    };
    base.saturating_mul((1 + over / (256 << 20)).min(4))
}

/// Blocks chosen to drain at once, at most, with compaction ([`compact_on`]):
/// the bytes moved a second are bounded by [`move_budget`] whatever this is.
const COMPACT_AT_ONCE: usize = 16;
/// No block is chosen ([`compact_on`]) while one was made this recently.
const COMPACT_HOLD_MS: u64 = 10_000;

/// A block as [`compact_choice`] weighs it: bytes its textures hold, bytes
/// free and resting, its largest texture's piece and its longest free range,
/// whether it drains already, whether it may be chosen.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct CompactFill {
    live: u64,
    room: u64,
    resting: u64,
    largest: u64,
    longest: u64,
    draining: bool,
    may: bool,
}

/// Of `fills` (blocks by index, `None` for a place without one): up to
/// `most` blocks to drain, the emptiest first, each only while the blocks
/// that neither drain nor are chosen keep free (resting pieces count) the
/// live bytes of every block that drains or is chosen, and `headroom` more;
/// and only if its largest texture fits the longest free range of one of
/// them. Never an empty block (the spare rule keeps or lets go of those) nor
/// one that may not be chosen. With the pieces of a block 64 KiB or less the
/// sum is what counts; the range test keeps a large texture from making a
/// block for itself.
fn compact_choice(fills: &[Option<CompactFill>], headroom: u64, most: usize) -> Vec<usize> {
    let mut free: u64 = fills.iter().flatten().filter(|f| !f.draining).map(|f| f.room + f.resting).sum();
    let mut moving: u64 = fills.iter().flatten().filter(|f| f.draining).map(|f| f.live).sum();
    let mut candidates: Vec<(u64, usize)> = fills
        .iter()
        .enumerate()
        .filter_map(|(i, f)| {
            let f = (*f)?;
            (f.may && !f.draining && f.live > 0).then_some((f.live, i))
        })
        .collect();
    candidates.sort_unstable();
    let mut chosen: Vec<usize> = Vec::new();
    for (live, i) in candidates {
        if chosen.len() >= most {
            break;
        }
        let Some(f) = fills[i] else { continue };
        let rest = free.saturating_sub(f.room + f.resting);
        // (The same for every candidate: `rest` less `live` is the free
        // bytes less a block.)
        if rest < moving + live + headroom {
            break;
        }
        let fits = fills.iter().enumerate().any(|(j, g)| {
            j != i && !chosen.contains(&j) && g.is_some_and(|g| !g.draining && g.longest >= f.largest)
        });
        if !fits {
            continue;
        }
        free = rest;
        moving += live;
        chosen.push(i);
    }
    chosen
}

/// The share of a block, in percent, under which a block is drained
/// ([`drain_on`]): `VICTORY_POOL_DRAIN_PCT` (25, 5 to 75).
fn drain_percent() -> u64 {
    static P: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *P.get_or_init(|| number_from(std::env::var("VICTORY_POOL_DRAIN_PCT").ok().as_deref(), 25, 5, 75))
}

/// The card's use, in percent of its budget, from which blocks are drained
/// though they hold 60 % of themselves or more ([`drain_on`]):
/// `VICTORY_POOL_DRAIN_AT_PCT` (90, 50 to 100).
fn drain_at_percent() -> u64 {
    static P: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *P.get_or_init(|| number_from(std::env::var("VICTORY_POOL_DRAIN_AT_PCT").ok().as_deref(), 90, 50, 100))
}

fn number_from(value: Option<&str>, unset: u64, least: u64, most: u64) -> u64 {
    value.and_then(|v| v.trim().parse::<u64>().ok()).map_or(unset, |p| p.clamp(least, most))
}

/// Bytes of host copies the texture pass lets go a second to be made again
/// elsewhere ([`drain_on`], [`cold_frames`]): `VICTORY_POOL_DRAIN_MB` (32,
/// 4 to 512). They are uploaded again: r26 uploaded 6 to 9 MB a frame.
pub(crate) fn drain_bytes() -> u64 {
    static MB: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MB.get_or_init(|| number_from(std::env::var("VICTORY_POOL_DRAIN_MB").ok().as_deref(), 32, 4, 512)) << 20
}

/// Blocks marked to drain at once, at most.
const DRAIN_AT_ONCE: usize = 4;
/// A block that drained this long and did not empty is given up.
const DRAIN_GIVE_UP_MS: u64 = 30_000;
/// A block given up is not chosen again for this long.
const DRAIN_AGAIN_MS: u64 = 120_000;
/// A block younger than this is filling: not chosen.
const DRAIN_YOUNG_MS: u64 = 10_000;

/// A block as [`drain_choice`] weighs it: bytes its textures hold, bytes
/// free, whether it drains already, whether it may be chosen.
#[derive(Clone, Copy, Debug, PartialEq)]
struct DrainFill {
    live: u64,
    room: u64,
    draining: bool,
    may: bool,
}

/// Of `fills` (blocks by index, `None` for a place without one): up to
/// `most` to drain, those that may be chosen, are not empty and hold under
/// `percent` % of a block, the emptiest first, each only while the blocks
/// that neither drain nor are chosen have twice the bytes of the textures
/// to be moved free (a texture needs one unbroken range there).
fn drain_choice(fills: &[Option<DrainFill>], most: usize, percent: u64) -> Vec<usize> {
    let mut candidates: Vec<(u64, usize)> = fills
        .iter()
        .enumerate()
        .filter_map(|(i, f)| {
            let f = (*f)?;
            (f.may && !f.draining && f.live > 0 && f.live * 100 < BLOCK * percent).then_some((f.live, i))
        })
        .collect();
    candidates.sort_unstable();
    let mut room: u64 = fills.iter().flatten().filter(|f| !f.draining).map(|f| f.room).sum();
    let (mut moved, mut chosen) = (0u64, Vec::new());
    for (live, i) in candidates {
        if chosen.len() >= most {
            break;
        }
        let Some(f) = fills[i] else { continue };
        let others = room.saturating_sub(f.room);
        if (moved + live) * 2 > others {
            continue;
        }
        room = others;
        moved += live;
        chosen.push(i);
    }
    chosen
}

/// Since the start ([`drain_on`]): blocks chosen to drain, emptied and
/// given back, given up; host copies let go to be made again elsewhere, and
/// their bytes, of them those moved into cold blocks ([`cold_frames`]);
/// textures left because the card wrote into them; slots made due.
pub(crate) static DRAIN: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
const D_CHOSEN: usize = 0;
const D_EMPTIED: usize = 1;
const D_GIVEN_UP: usize = 2;
const D_MOVED: usize = 3;
const D_MOVED_BYTES: usize = 4;
const D_MOVED_COLD: usize = 5;
const D_WROTE: usize = 6;
const D_SLOTS: usize = 7;

/// The texture pass let go of `n` host copies (`bytes`), `cold` of them to
/// cold blocks, passed `wrote` the card wrote into, and made `slots` due
/// (`crate::resource::drain_moves`).
pub(crate) fn note_moves(n: u64, bytes: u64, cold: u64, wrote: u64, slots: u64) {
    for (i, v) in [(D_MOVED, n), (D_MOVED_BYTES, bytes), (D_MOVED_COLD, cold), (D_WROTE, wrote), (D_SLOTS, slots)] {
        DRAIN[i].fetch_add(v, Ordering::Relaxed);
    }
}

/// The textures to make again elsewhere now, by host texture address: 1 in
/// a block that drains, 2 (with `hot_too`) in a block that is not cold.
/// Empty if nothing drains and not `hot_too`.
pub(crate) fn moving(hot_too: bool) -> std::collections::HashMap<usize, u8> {
    if !tracking() {
        return Default::default();
    }
    lock(&TEXTURES).moving(hot_too)
}

/// Cold blocks (`VICTORY_COLD_FRAMES=<frames>`, at least 300; unset or 0:
/// off, as before). The system moves memory of a process over its budget
/// to the PC's by residency priority, and texture blocks mix textures read
/// every frame with textures not asked for in minutes (r26: 548 MB of title
/// textures not asked for in more than 3,000 frames). With this:
/// - a host copy made again for a texture not asked for in so many frames
///   (`crate::resource::drain_moves` marks it) is cut from a cold block;
///   others keep out of cold blocks while another has a place;
/// - while the card is over its budget, the texture pass also lets go of
///   such textures in blocks that are not cold (with the drained ones,
///   [`drain_bytes`] a second), and they are made again in cold blocks;
/// - cold blocks are marked low residency priority ([`room`]), so an
///   overshoot moves them first, not the blocks textures on screen lie in.
///
/// Nothing is evicted by us: a texture in a cold block that a shader reads
/// is read from wherever the system put it. "Asked for" is when the title
/// last wrote a slot or a draw named the texture: a texture read through a
/// slot written long ago is cold by this, and slower to read once moved.
/// At most [`cold_blocks_most`] cold blocks.
pub(crate) fn cold_frames() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("VICTORY_COLD_FRAMES").ok().and_then(|v| v.trim().parse::<u64>().ok()).map_or(0, |n| if n == 0 { 0 } else { n.max(300) })
    })
}

/// Cold blocks kept at most ([`cold_frames`]): `VICTORY_COLD_BLOCKS` (8,
/// 1 to 32); past them cold textures go into any block.
fn cold_blocks_most() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| number_from(std::env::var("VICTORY_COLD_BLOCKS").ok().as_deref(), 8, 1, 32) as usize)
}

/// Whether the block of each texture is noted ([`Pool::live`]).
fn tracking() -> bool {
    drain_on() || cold_frames() > 0
}

thread_local! {
    /// The texture being made on this thread is a cold one ([`as_cold`]).
    static COLD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `make`, which may make a host texture, as for a cold texture if
/// `cold` ([`cold_frames`]).
pub(crate) fn as_cold<T>(cold: bool, make: impl FnOnce() -> T) -> T {
    let was = COLD.replace(cold);
    let made = make();
    COLD.set(was);
    made
}

/// Since the start ([`cold_frames`]): cold blocks made; cold textures cut
/// from cold blocks; hot textures cut from cold blocks for want of a place
/// in another; cold blocks marked low priority, and marks refused.
pub(crate) static COLD_COUNTS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
const COLD_BLOCKS_MADE: usize = 0;
const COLD_PLACED: usize = 1;
const COLD_HOT_IN_COLD: usize = 2;
const COLD_LOW: usize = 3;
const COLD_LOW_REFUSED: usize = 4;

/// Tells the system the cold blocks may be moved first (low residency
/// priority), once each.
fn mark_cold(pool: &mut Pool<ID3D12Heap>) {
    let Some(host) = crate::host::host() else { return };
    let Ok(device) = host.device.cast::<ID3D12Device1>() else { return };
    for block in pool.blocks.iter_mut().flatten().filter(|b| b.cold && !b.low) {
        block.low = true;
        let Ok(object) = block.memory.cast::<ID3D12Pageable>() else { continue };
        let objects = [Some(object)];
        let priorities = [D3D12_RESIDENCY_PRIORITY_LOW];
        // SAFETY: one live heap of the device's and its priority.
        let done = unsafe { device.SetResidencyPriority(1, objects.as_ptr(), priorities.as_ptr()) };
        COLD_COUNTS[if done.is_ok() { COLD_LOW } else { COLD_LOW_REFUSED }].fetch_add(1, Ordering::Relaxed);
        if done.is_ok() {
            crate::vram::priority(block.memory.as_raw() as usize, D3D12_RESIDENCY_PRIORITY_LOW.0 as u32);
        }
    }
}

/// The drain's and the cold blocks' line, every 5 s while one is on.
fn drain_line(pool: &Pool<ID3D12Heap>) {
    let d = |i: usize| DRAIN[i].load(Ordering::Relaxed);
    let c = |i: usize| COLD_COUNTS[i].load(Ordering::Relaxed);
    let blocks = pool.blocks();
    let draining = pool.blocks.iter().flatten().filter(|b| b.draining != 0).count();
    let cold = pool.cold_blocks();
    let [evicted, evicted_mb, back, back_mb, lost, unmapped] =
        std::array::from_fn(|i| crate::resource::TARGET_EVICT[i].load(Ordering::Relaxed));
    tracing::info!(
        "texture blocks drained (VICTORY_POOL_DRAIN) and cold (VICTORY_COLD_FRAMES), since the start: {blocks} blocks now, \
         {draining} draining, {} chosen, {} emptied and given back ({} MB), {} given up; host copies let go to be made again \
         elsewhere {} ({} MB), {} of them into cold blocks, {} passed (the card wrote into them), {} slots made due; cold blocks \
         {cold} now, {} made, {} marked low priority ({} refused), {} cold textures cut from them, {} hot ones for want of \
         another place; render targets, depth and unordered textures evicted idle (VICTORY_TARGET_EVICT) {evicted} \
         ({} MB), made resident again {back} ({} MB), {lost} that could not be and were made anew, {unmapped} evicted with \
         their title memory not mapped",
        d(D_CHOSEN),
        d(D_EMPTIED),
        d(D_EMPTIED) * (BLOCK >> 20),
        d(D_GIVEN_UP),
        d(D_MOVED),
        d(D_MOVED_BYTES) >> 20,
        d(D_MOVED_COLD),
        d(D_WROTE),
        d(D_SLOTS),
        c(COLD_BLOCKS_MADE),
        c(COLD_LOW),
        c(COLD_LOW_REFUSED),
        c(COLD_PLACED),
        c(COLD_HOT_IN_COLD),
        evicted_mb >> 20,
        back_mb >> 20,
    );
}

/// The texture pool as its line ([`pool_line`]) and the VRAM snapshot
/// (`crate::vram`) give it, in bytes: see [`Pool::state`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct PoolState {
    pub(crate) blocks: u64,
    pub(crate) free: u64,
    pub(crate) resting: u64,
    pub(crate) live: u64,
    pub(crate) draining: u64,
    pub(crate) headroom: u64,
    /// Blocks given back since the start (by the spare rule too).
    pub(crate) given: u64,
}

/// [`Pool::state`] of the texture pool.
pub(crate) fn texture_state() -> PoolState {
    lock(&TEXTURES).state()
}

/// The bytes moved ([`DRAIN`]) and the time (ms) at the last pool line.
static LINE_MOVED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The pool's line, every 5 s while the drain is on ([`drain_on`]): blocks,
/// bytes reserved, live, free and resting, the target (live and headroom,
/// [`compact_on`]), blocks made and given back since the start, bytes moved a
/// second since the last line and in all, blocks given up, the card's use.
fn pool_line(pool: &Pool<ID3D12Heap>, memory: Option<[u64; 4]>, now: u64) {
    let s = pool.state();
    let mb = |b: u64| b >> 20;
    let moved = DRAIN[D_MOVED_BYTES].load(Ordering::Relaxed);
    let [was, at] = std::array::from_fn(|i| LINE_MOVED[i].swap(if i == 0 { moved } else { now }, Ordering::Relaxed));
    let per_second = if at > 0 && now > at { (moved.saturating_sub(was)) as f64 / ((now - at) as f64 / 1000.0) } else { 0.0 };
    let [budget, used] = memory.map_or([0, 0], |[b, u, ..]| [b, u]);
    let target = if compact_on() {
        format!("{} MB (live and a headroom of {} MB)", mb(s.live + s.headroom), mb(s.headroom))
    } else {
        "none (VICTORY_POOL_COMPACT off)".into()
    };
    tracing::info!(
        "texture pool: {} blocks, {} MB reserved, {} MB live, {} MB free and {} MB resting; target {target}; since the \
         start {} blocks made, {} given back ({} MB; {} of them drained), {} given up; moved {:.1} MB/s since the last \
         line, {} MB in all ({} copies), {} blocks draining now, budget {} MB a second; the card {} MB in use of {} MB",
        s.blocks,
        mb(s.blocks * BLOCK),
        mb(s.live),
        mb(s.free),
        mb(s.resting),
        BLOCKS[MADE].load(Ordering::Relaxed),
        s.given,
        mb(s.given * BLOCK),
        DRAIN[D_EMPTIED].load(Ordering::Relaxed),
        DRAIN[D_GIVEN_UP].load(Ordering::Relaxed),
        per_second / f64::from(1 << 20),
        mb(moved),
        DRAIN[D_MOVED].load(Ordering::Relaxed),
        s.draining,
        mb(move_budget(memory)),
        mb(used),
        mb(budget),
    );
}

/// What had no place: `known` if a piece of `len` bytes at `align` would
/// have none where that had none, else this one.
fn smaller(known: Option<(u64, u64)>, len: u64, align: u64) -> (u64, u64) {
    match known {
        Some((l, a)) if l <= len && a <= align => (l, a),
        _ => (len, align),
    }
}

/// Whether a block may be made for a piece that fits none ([`gate`]).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Grow {
    /// The card has room: as before, and blocks ahead too.
    Yes,
    /// It has none, and the texture cannot wait: a block for it, none ahead.
    Must,
    /// It has none, and the texture can wait ([`waiting`]): no block.
    No,
}

/// Since the start: blocks of textures made; times a block was not made for
/// want of room on the card (a texture then waited); blocks made without
/// that room for a texture that could not wait.
pub(crate) static BLOCKS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
const MADE: usize = 0;
const NOT_MADE: usize = 1;
const PAST: usize = 2;

/// Whether the card had no room for a new block when last asked
/// (`crate::resource::block_room`): the free pieces of the blocks are then
/// all the room there is for textures.
static FULL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// See [`FULL`].
pub(crate) fn full() -> bool {
    gate() && FULL.load(Ordering::Relaxed)
}

/// `crate::resource::block_room`'s answer, for [`full`].
pub(crate) fn note_full(full: bool) {
    FULL.store(full, Ordering::Relaxed);
}

/// Whether the card has room for a new block of textures
/// (`crate::resource::block_room`), as it was at most a tenth of a second
/// ago.
fn may_grow() -> bool {
    if !gate() {
        return true;
    }
    // The tenth of a second of the last asking, counted from 1, and its
    // answer in the lowest bit (as `crate::resource::room_lately`).
    static LAST: AtomicU64 = AtomicU64::new(0);
    let tenth = now() / 100 + 1;
    let last = LAST.load(Ordering::Relaxed);
    if last >> 1 == tenth {
        return last & 1 != 0;
    }
    let room = crate::resource::block_room(crate::host::host().and_then(|h| h.video_memory()));
    LAST.store((tenth << 1) | u64::from(room), Ordering::Relaxed);
    room
}

thread_local! {
    /// The texture being made on this thread can wait for a place
    /// ([`waiting`]), and the last one asked for did ([`waits`]).
    static CAN_WAIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static WAITED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `make`, which may make a host texture that can wait: if no block
/// has a place for it and the card has no room for a new block ([`gate`]),
/// it is not made, and the second value returned says so. Only the pass
/// over textures picked by index asks this way: it leaves the slot due.
pub(crate) fn waiting<T>(make: impl FnOnce() -> T) -> (T, bool) {
    let was = CAN_WAIT.replace(true);
    WAITED.set(false);
    let made = make();
    CAN_WAIT.set(was);
    (made, WAITED.replace(false))
}

/// Within [`waiting`]: whether the texture this thread just asked a block
/// for ([`texture`]) was not made for want of a place. (False outside it.)
pub(crate) fn waits() -> bool {
    WAITED.get()
}

/// For the log: the blocks of textures and the bytes of them free now; by
/// how full each is, the blocks that hold under a quarter of a block, a
/// quarter to a half, a half to three quarters, and more, each with the
/// bytes those blocks hold; and the blocks given back to the card since the
/// start. (A piece given back counts as held until it has rested.)
pub(crate) fn fill() -> [u64; 11] {
    let pool = lock(&TEXTURES);
    let mut f = [0u64; 11];
    for block in pool.blocks.iter().flatten() {
        let holds = BLOCK.saturating_sub(block.room);
        f[0] += 1;
        f[1] += block.room;
        let quarter = (holds * 4 / BLOCK).min(3) as usize;
        f[2 + 2 * quarter] += 1;
        f[3 + 2 * quarter] += holds;
    }
    f[10] = pool.given;
    f
}

/// How many blocks of textures are made ahead, so that one has been there
/// for a while when its first piece is taken (`VICTORY_RIPE_BLOCKS`, 12;
/// 0: none, and new blocks are used at once, as before).
///
/// A page fault of lists already on the card, in a texture made the same
/// tenth of a second as the first piece of a block made for it, lost the
/// device in runs n08 and n11 (2026-11-25): the title gives a slot that
/// those lists read by index a new texture. Why the card does not have the
/// new block's addresses yet is not known (n11 waited for `MakeResident`;
/// `indirect::tests::new_blocks_under_readers` never loses it). A block that
/// every submission begun before its making has left behind ([`Ripe`]) has
/// no such lists: pieces are cut from those first.
fn ahead() -> usize {
    static AHEAD: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *AHEAD.get_or_init(|| std::env::var("VICTORY_RIPE_BLOCKS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(12))
}

/// Submissions begun and finished ([`crate::host::submissions`]), and how
/// many blocks to make ahead (0: every block is ripe at once).
#[derive(Clone, Copy)]
struct Ripe {
    started: u64,
    finished: u64,
    ahead: usize,
    /// Whether a block may be made ([`gate`]), and whether the fullest
    /// block with room is taken first ([`fullest`]).
    grow: Grow,
    fullest: bool,
    /// With cold blocks ([`cold_frames`]): whether the texture is a cold
    /// one. `None`: no cold blocks, every block alike.
    cold: Option<bool>,
}

impl Ripe {
    const ALL: Ripe = Ripe { started: 0, finished: 0, ahead: 0, grow: Grow::Yes, fullest: false, cold: None };

    fn now() -> Ripe {
        let (started, finished) = crate::host::submissions();
        // Not more than are kept ([`room`]): they would go and be made again.
        Ripe {
            started,
            finished,
            ahead: ahead().min(SPARES.load(Ordering::Relaxed)),
            grow: Grow::Yes,
            fullest: fullest(),
            cold: (cold_frames() > 0).then(|| COLD.get()),
        }
    }

    /// Whether a piece of `len` bytes is cut from a block at all.
    fn pooled(self, len: u64) -> bool {
        // With blocks made ahead, what would be an allocation of its own (and
        // new when the card first reads it) lies in one of those too.
        len != 0 && len <= if self.ahead > 0 { BLOCK } else { BLOCK / 2 }
    }

    fn is<B>(self, block: &Block<B>) -> bool {
        self.ahead == 0 || block.made <= self.finished
    }
}

/// Pieces cut from blocks that were not ripe, for want of a ripe one.
static UNRIPE: AtomicU64 = AtomicU64::new(0);

/// The free ranges of a block: start and length, never two that touch.
struct Ranges(BTreeMap<u64, u64>);

impl Ranges {
    fn new(size: u64) -> Ranges {
        Ranges(BTreeMap::from([(0, size)]))
    }

    /// The lowest place for `len` bytes at a multiple of `align`.
    fn take(&mut self, len: u64, align: u64) -> Option<u64> {
        let (start, size, at) = self.0.iter().find_map(|(&start, &size)| {
            let at = start.next_multiple_of(align);
            (at + len <= start + size).then_some((start, size, at))
        })?;
        self.0.remove(&start);
        if at > start {
            self.0.insert(start, at - start);
        }
        if at + len < start + size {
            self.0.insert(at + len, start + size - at - len);
        }
        Some(at)
    }

    fn give(&mut self, mut start: u64, mut len: u64) {
        if let Some((&before, &size)) = self.0.range(..start).next_back()
            && before + size == start
        {
            self.0.remove(&before);
            (start, len) = (before, len + size);
        }
        if let Some(size) = self.0.remove(&(start + len)) {
            len += size;
        }
        self.0.insert(start, len);
    }

    fn whole(&self, size: u64) -> bool {
        self.0.get(&0) == Some(&size)
    }
}

/// A part of a block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Piece {
    block: usize,
    start: u64,
    len: u64,
}

struct Block<B> {
    memory: B,
    free: Ranges,
    /// The bytes of `free`.
    room: u64,
    /// The smallest piece (bytes, alignment) its free ranges had no place
    /// for since one last came free in it (as [`Pool::no_fit`]): a block
    /// nearly full is asked first ([`fullest`]), and was looked through
    /// for every piece.
    no_fit: Option<(u64, u64)>,
    /// The end of the highest piece ever taken: above it the memory is as
    /// it was made (zeros).
    used_to: u64,
    /// The newest submission begun when it was made ([`Ripe`]).
    made: u64,
    /// When that was (ms).
    since: u64,
    /// Since when (ms) it drains ([`drain_on`]): no piece is cut from it,
    /// its textures are made again elsewhere, and once empty it goes back
    /// to the card whatever the spare blocks. 0: it does not.
    draining: u64,
    /// Not chosen to drain again before this (ms): it drained and did not
    /// empty.
    again_at: u64,
    /// It holds textures not asked for in a long time ([`cold_frames`]),
    /// and the system is told it may move it to the PC's memory first.
    cold: bool,
    /// Whether the system was told so (low residency priority).
    low: bool,
}

struct Pool<B> {
    /// `None`: a block let go, its place to be used again.
    blocks: Vec<Option<Block<B>>>,
    /// Pieces given back, and when each may be used again.
    resting: VecDeque<(u64, Piece)>,
    /// The empty blocks it was last told to keep, and the most it keeps.
    spare: usize,
    most: usize,
    retry_growth_at: u64,
    /// The smallest piece (bytes, alignment) that fitted no block since a
    /// piece last came free or a block was made: one as long and as aligned
    /// fits none either and is not looked for again ([`gate`]: a texture
    /// that waits asks again and again).
    no_fit: Option<(u64, u64)>,
    /// Blocks given back since the start.
    given: u64,
    /// The block each texture lies in and its piece's bytes, by the
    /// texture's address, while blocks drain or cold blocks are kept
    /// ([`tracking`]).
    live: BTreeMap<usize, (usize, u64)>,
    /// The free bytes kept beyond the live ones at the last choice
    /// ([`compact_on`]; 0: none made), for the pool line.
    headroom: u64,
}

impl<B: Clone> Pool<B> {
    const fn new(most: usize) -> Pool<B> {
        Pool {
            blocks: Vec::new(),
            resting: VecDeque::new(),
            spare: 0,
            most,
            retry_growth_at: 0,
            no_fit: None,
            given: 0,
            live: BTreeMap::new(),
            headroom: 0,
        }
    }

    /// The first block (index, start) with a place for `len` bytes at
    /// `align` among those `usable` says may take it: the fullest first
    /// ([`fullest`]) or the first, as [`Pool::take_ripe`] always did.
    fn find(&mut self, len: u64, align: u64, ripe: Ripe, usable: impl Fn(&Block<B>) -> bool) -> Option<(usize, u64)> {
        if ripe.fullest {
            // The fullest block with room first ([`fullest`]); of two as
            // full, the first.
            let fits = |b: &&Block<B>| {
                usable(b) && ripe.is(b) && b.room >= len && !b.no_fit.is_some_and(|(l, a)| len >= l && align >= a)
            };
            let mut order: Vec<(u64, usize)> =
                self.blocks.iter().enumerate().filter_map(|(i, b)| b.as_ref().filter(fits).map(|b| (b.room, i))).collect();
            order.sort_unstable();
            for (_, i) in order {
                let Some(block) = self.blocks[i].as_mut() else { continue };
                if let Some(start) = block.free.take(len, align) {
                    return Some((i, start));
                }
                block.no_fit = Some(smaller(block.no_fit, len, align));
            }
            None
        } else {
            for (i, block) in self.blocks.iter_mut().enumerate() {
                if let Some(block) = block
                    && usable(block)
                    && ripe.is(block)
                    && let Some(start) = block.free.take(len, align)
                {
                    return Some((i, start));
                }
            }
            None
        }
    }

    fn cold_blocks(&self) -> usize {
        self.blocks.iter().flatten().filter(|b| b.cold).count()
    }

    /// A piece of `len` bytes and the memory it lies in, and whether that
    /// part was ever used before; `make` makes a block when none has room.
    fn take(&mut self, len: u64, align: u64, now: u64, make: impl FnMut() -> Option<B>) -> Option<(Piece, B, bool)> {
        self.take_ripe(len, align, now, Ripe::ALL, make)
    }

    /// The same from a block that is ripe, if one has room; `make` makes one
    /// ahead too, when few are empty.
    fn take_ripe(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        mut make: impl FnMut() -> Option<B>,
    ) -> Option<(Piece, B, bool)> {
        if !ripe.pooled(len) {
            return None;
        }
        self.rested(now);
        // Known to fit no block there is ([`Pool::no_fit`]).
        let known = self.no_fit.is_some_and(|(l, a)| len >= l && align >= a);
        let mut found = None;
        // Whether every block that may take a piece was looked at (with
        // cold blocks, a cold texture may not have looked at the others).
        let mut all_looked = true;
        // A new block for a cold texture is a cold one ([`cold_frames`]).
        let mut new_cold = false;
        if known {
            // Not looked for.
        } else {
            // Blocks that drain take nothing ([`drain_on`]).
            match ripe.cold {
                None => found = self.find(len, align, ripe, |b| b.draining == 0),
                Some(cold) => {
                    found = self.find(len, align, ripe, |b| b.draining == 0 && b.cold == cold);
                    if found.is_none() {
                        // A hot texture goes into a cold block before a
                        // block is made; a cold one into a hot block only
                        // once there are as many cold blocks as are kept.
                        if !cold || self.cold_blocks() >= cold_blocks_most() {
                            found = self.find(len, align, ripe, |b| b.draining == 0 && b.cold != cold);
                            if found.is_some() && !cold {
                                COLD_COUNTS[COLD_HOT_IN_COLD].fetch_add(1, Ordering::Relaxed);
                            }
                        } else {
                            all_looked = false;
                            new_cold = true;
                        }
                    }
                }
            }
        }
        if found.is_none() && !known && ripe.ahead > 0 {
            // The one that has been there the longest.
            let mut unripe: Vec<(u64, usize)> = self
                .blocks
                .iter()
                .enumerate()
                .filter_map(|(i, b)| b.as_ref().filter(|b| b.draining == 0).map(|b| (b.made, i)))
                .collect();
            unripe.sort_unstable();
            found = unripe.into_iter().find_map(|(_, i)| Some((i, self.blocks[i].as_mut()?.free.take(len, align)?)));
        }
        // A failed 64 MiB block must not trigger another driver call for each
        // small texture. Existing free ranges remain usable during backoff.
        let (i, start) = match found {
            Some(found) => found,
            None => {
                if !known && all_looked {
                    // (Every block was looked at: all are ripe without
                    // blocks ahead, and with them the oldest were asked.)
                    self.no_fit = Some(smaller(self.no_fit, len, align));
                }
                // No block without room on the card for a texture that can
                // wait ([`gate`]).
                if ripe.grow == Grow::No {
                    return None;
                }
                let memory = self.grow(now, &mut make)?;
                let i = self.add(memory, ripe.started);
                if new_cold && let Some(b) = self.blocks[i].as_mut() {
                    b.cold = true;
                    COLD_COUNTS[COLD_BLOCKS_MADE].fetch_add(1, Ordering::Relaxed);
                }
                (i, self.blocks[i].as_mut()?.free.take(len, align)?)
            }
        };
        if ripe.cold == Some(true) && self.blocks[i].as_ref().is_some_and(|b| b.cold) {
            COLD_COUNTS[COLD_PLACED].fetch_add(1, Ordering::Relaxed);
        }
        if let Some(block) = self.blocks[i].as_mut() {
            block.room -= len;
        }
        if ripe.ahead > 0 {
            if !ripe.is(self.blocks[i].as_ref()?) {
                let n = UNRIPE.fetch_add(1, Ordering::Relaxed) + 1;
                if n.is_power_of_two() {
                    tracing::info!("textures cut from blocks made while lists ran that still run: {n}");
                }
            }
            let empty = self.blocks.iter().flatten().filter(|b| b.draining == 0 && b.free.whole(BLOCK)).count();
            // (None ahead without room on the card: [`gate`].)
            if empty < ripe.ahead
                && ripe.grow == Grow::Yes
                && let Some(memory) = self.grow(now, &mut make)
            {
                self.add(memory, ripe.started);
            }
        }
        let block = self.blocks[i].as_mut()?;
        let again = start < block.used_to;
        block.used_to = block.used_to.max(start + len);
        Some((Piece { block: i, start, len }, block.memory.clone(), again))
    }

    fn grow(&mut self, now: u64, make: &mut impl FnMut() -> Option<B>) -> Option<B> {
        if now < self.retry_growth_at {
            return None;
        }
        let block = make();
        if block.is_none() {
            self.retry_growth_at = now.saturating_add(500);
        }
        block
    }

    fn add(&mut self, memory: B, made: u64) -> usize {
        let i = match self.blocks.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                self.blocks.push(None);
                self.blocks.len() - 1
            }
        };
        self.blocks[i] = Some(Block {
            memory,
            free: Ranges::new(BLOCK),
            room: BLOCK,
            no_fit: None,
            used_to: 0,
            made,
            since: crate::host::now_ms(),
            draining: 0,
            again_at: 0,
            cold: false,
            low: false,
        });
        self.no_fit = None;
        i
    }

    fn give(&mut self, piece: Piece, now: u64) {
        self.resting.push_back((now + REST, piece));
    }

    /// Makes the pieces that rested long enough free, and lets go of empty
    /// blocks past [`SPARE`].
    fn rested(&mut self, now: u64) {
        self.reclaim(now, SPARES.load(Ordering::Relaxed), false);
    }

    fn reclaim(&mut self, now: u64, limit: usize, sweep: bool) {
        let mut any = false;
        while let Some(&(ready, piece)) = self.resting.front()
            && ready <= now
        {
            self.resting.pop_front();
            if let Some(block) = self.blocks[piece.block].as_mut() {
                block.free.give(piece.start, piece.len);
                block.room += piece.len;
                block.no_fit = None;
                any |= block.free.whole(BLOCK);
            }
            self.no_fit = None;
        }
        // (Without a piece given back too, once there is less room.)
        let most = limit.min(self.most);
        let previous = std::mem::replace(&mut self.spare, most);
        if sweep || any || most < previous {
            let mut spare = 0;
            for block in &mut self.blocks {
                if block.as_ref().is_some_and(|b| b.free.whole(BLOCK)) {
                    // A block that drained goes back whatever the spare
                    // ones ([`drain_on`]): that is what it drained for.
                    if block.as_ref().is_some_and(|b| b.draining != 0) {
                        *block = None;
                        self.given += 1;
                        DRAIN[D_EMPTIED].fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    spare += 1;
                    if spare > most {
                        *block = None;
                        self.given += 1;
                    }
                }
            }
        }
    }

    /// Chooses blocks to drain ([`drain_on`]) at `now` (ms), with the card's
    /// memory `memory` (budget, use): gives up on blocks that drained for
    /// [`DRAIN_GIVE_UP_MS`] without emptying, then, while the card is tight
    /// or the blocks hold little, marks the emptiest blocks that hold under
    /// `percent` % of a block (never an empty one, which the spare rule
    /// keeps or lets go, never one younger than [`DRAIN_YOUNG_MS`]).
    fn choose_drain(&mut self, now: u64, memory: Option<[u64; 4]>, percent: u64, at_percent: u64) {
        let mut resting = vec![0u64; self.blocks.len()];
        for (_, piece) in &self.resting {
            if let Some(r) = resting.get_mut(piece.block) {
                *r += piece.len;
            }
        }
        for block in self.blocks.iter_mut().flatten() {
            if block.draining != 0 && now >= block.draining + DRAIN_GIVE_UP_MS {
                block.draining = 0;
                block.again_at = now + DRAIN_AGAIN_MS;
                DRAIN[D_GIVEN_UP].fetch_add(1, Ordering::Relaxed);
                // Its free ranges are places again.
                self.no_fit = None;
            }
        }
        // r35 (`VICTORY_POOL_BURST_HOLD=1`, `crate::texture::safe`): during a
        // load burst nothing drains. Blocks that drain take no new piece, so
        // their free room (hundreds of MB at a teleport) made new blocks
        // while the card was over its budget, and the moves' uploads and
        // second copies competed with the burst's first uploads. Called off,
        // they are places again, and may be chosen again after the burst.
        if crate::texture::safe::pool_burst_hold() && crate::texture::safe::burst_now() {
            self.call_off_drains(now);
            return;
        }
        let draining = self.blocks.iter().flatten().filter(|b| b.draining != 0).count();
        if compact_on() {
            self.choose_compact(now, memory, at_percent, &resting, draining);
            return;
        }
        let (total, free) = self
            .blocks
            .iter()
            .enumerate()
            .filter_map(|(i, b)| Some((b.as_ref()?, resting[i])))
            .fold((0, 0), |(t, f), (b, r)| (t + BLOCK, f + b.room + r));
        let tight = memory.is_some_and(|[budget, used, ..]| u128::from(used) * 100 >= u128::from(budget) * u128::from(at_percent));
        // The blocks hold under 60 % of themselves.
        let loose = free * 100 >= total * 40;
        if !(tight || loose) || free < 2 * BLOCK {
            return;
        }
        let fills: Vec<Option<DrainFill>> = self
            .blocks
            .iter()
            .enumerate()
            .map(|(i, b)| {
                let b = b.as_ref()?;
                Some(DrainFill {
                    live: BLOCK.saturating_sub(b.room + resting[i]),
                    room: b.room,
                    draining: b.draining != 0,
                    may: b.again_at <= now && b.since + DRAIN_YOUNG_MS <= now,
                })
            })
            .collect();
        for i in drain_choice(&fills, DRAIN_AT_ONCE.saturating_sub(draining), percent) {
            if let Some(b) = self.blocks[i].as_mut() {
                b.draining = now.max(1);
                DRAIN[D_CHOSEN].fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// r35: every block that drains stops draining at `now` and may be
    /// chosen again from then on; its free ranges are places again. Returns
    /// how many.
    fn call_off_drains(&mut self, now: u64) -> usize {
        let mut n = 0;
        for block in self.blocks.iter_mut().flatten() {
            if block.draining != 0 {
                block.draining = 0;
                block.again_at = now;
                n += 1;
            }
        }
        if n > 0 {
            self.no_fit = None;
            crate::texture::safe::POOL_HOLD[0].fetch_add(n as u64, Ordering::Relaxed);
        }
        n
    }

    /// [`Pool::choose_drain`] with compaction ([`compact_on`]): `resting`
    /// bytes by block, `draining` blocks draining now. Nothing while a block
    /// was made in the last [`COMPACT_HOLD_MS`]; else [`compact_choice`] with
    /// [`compact_headroom`].
    fn choose_compact(&mut self, now: u64, memory: Option<[u64; 4]>, at_percent: u64, resting: &[u64], draining: usize) {
        let headroom = compact_headroom(headroom(), memory, at_percent);
        self.headroom = headroom;
        let newest = self.blocks.iter().flatten().map(|b| b.since).max().unwrap_or(0);
        if newest + COMPACT_HOLD_MS > now {
            return;
        }
        let mut largest = vec![0u64; self.blocks.len()];
        for &(block, len) in self.live.values() {
            if let Some(l) = largest.get_mut(block) {
                *l = (*l).max(len);
            }
        }
        let fills: Vec<Option<CompactFill>> = self
            .blocks
            .iter()
            .enumerate()
            .map(|(i, b)| {
                let b = b.as_ref()?;
                Some(CompactFill {
                    live: BLOCK.saturating_sub(b.room + resting[i]),
                    room: b.room,
                    resting: resting[i],
                    largest: largest[i],
                    longest: b.free.0.values().copied().max().unwrap_or(0),
                    draining: b.draining != 0,
                    may: b.again_at <= now && b.since + DRAIN_YOUNG_MS <= now,
                })
            })
            .collect();
        for i in compact_choice(&fills, headroom, COMPACT_AT_ONCE.saturating_sub(draining)) {
            if let Some(b) = self.blocks[i].as_mut() {
                b.draining = now.max(1);
                DRAIN[D_CHOSEN].fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// For the pool line and the VRAM snapshot: blocks, bytes free, resting,
    /// and live (bytes reserved less free and resting), blocks draining now,
    /// and the headroom of the last choice ([`compact_on`]).
    fn state(&self) -> PoolState {
        let mut s = PoolState { headroom: self.headroom, given: self.given, ..PoolState::default() };
        for (_, piece) in &self.resting {
            if self.blocks.get(piece.block).is_some_and(Option::is_some) {
                s.resting += piece.len;
            }
        }
        for b in self.blocks.iter().flatten() {
            s.blocks += 1;
            s.free += b.room;
            s.draining += u64::from(b.draining != 0);
        }
        s.live = (s.blocks * BLOCK).saturating_sub(s.free + s.resting);
        s
    }

    /// The textures to make again elsewhere: by address, 1 for those in a
    /// block that drains, and with `hot_too` 2 for those in a block that is
    /// not cold (the caller moves the cold ones of them, [`cold_frames`]).
    fn moving(&self, hot_too: bool) -> std::collections::HashMap<usize, u8> {
        let draining = self.blocks.iter().flatten().any(|b| b.draining != 0);
        if !draining && !hot_too {
            return Default::default();
        }
        self.live
            .iter()
            .filter_map(|(&texture, &(i, _))| {
                let b = self.blocks.get(i)?.as_ref()?;
                if b.draining != 0 {
                    Some((texture, 1))
                } else if hot_too && !b.cold {
                    Some((texture, 2))
                } else {
                    None
                }
            })
            .collect()
    }

    fn blocks(&self) -> usize {
        self.blocks.iter().flatten().count()
    }
}

/// A mapped upload buffer's memory.
#[derive(Clone)]
struct Upload(ID3D12Resource, *mut u8);
// SAFETY: the mapping is written by the owners of its pieces, each its own.
unsafe impl Send for Upload {}

static TEXTURES: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::new(SPARE_KEPT));
static STAGING: Mutex<Pool<Upload>> = Mutex::new(Pool::new(STAGING_KEPT));

fn lock<T>(m: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Bytes of the pieces textures hold now.
static HELD: AtomicU64 = AtomicU64::new(0);

/// Bytes of the texture blocks no texture holds: the card's memory in use
/// by us that new textures take first.
pub(crate) fn texture_room() -> u64 {
    (lock(&TEXTURES).blocks() as u64 * BLOCK).saturating_sub(HELD.load(Ordering::Relaxed))
}

/// Bytes of the blocks of textures and of staging buffers there are (the
/// first the card's memory, the second the PC's), for the texture stats
/// line (`VICTORY_TEXTURE_STATS=1`).
pub(crate) fn blocks_bytes() -> [u64; 2] {
    [lock(&TEXTURES).blocks() as u64 * BLOCK, lock(&STAGING).blocks() as u64 * BLOCK]
}

/// Each texture block (its heap's address) with its free bytes, its longest
/// free range and its bytes given back but resting, for the VRAM snapshot
/// (`crate::vram`).
pub(crate) fn vram_blocks() -> Vec<(usize, crate::vram::BlockFill)> {
    let pool = lock(&TEXTURES);
    let mut resting = vec![0u64; pool.blocks.len()];
    for (_, piece) in &pool.resting {
        if let Some(r) = resting.get_mut(piece.block) {
            *r += piece.len;
        }
    }
    pool.blocks
        .iter()
        .enumerate()
        .filter_map(|(i, b)| {
            let b = b.as_ref()?;
            let fill = crate::vram::BlockFill {
                free: b.room,
                longest: b.free.0.values().copied().max().unwrap_or(0),
                resting: resting[i],
            };
            Some((b.memory.as_raw() as usize, fill))
        })
        .collect()
}

/// For the memory line: blocks of textures and of staging buffers, in MiB.
#[cfg(feature = "diagnostics")]
pub(crate) fn memory() -> [u64; 2] {
    [lock(&TEXTURES).blocks() as u64 * (BLOCK >> 20), lock(&STAGING).blocks() as u64 * (BLOCK >> 20)]
}

/// Part of a block of mapped upload memory, back in the pool when dropped.
pub(crate) struct StagingPiece(Piece);

impl Drop for StagingPiece {
    fn drop(&mut self) {
        lock(&STAGING).give(self.0, now());
    }
}

/// Whether a staging piece the detiling is known to write whole may be
/// handed out as it is, its zeros left to the detiling or to a fill where
/// a copy from it is recorded (`VICTORY_STAGING_NO_ZERO=1`, off by
/// default; see `crate::texture::Staging::zero_if_unwritten`). Without it
/// every piece cut from a part of a block used before is zero-filled when
/// it is handed out, and the detiling then writes the same bytes again:
/// upload memory written twice per texture byte (46-75 MB a frame with the
/// title's ray tracing while the world streams in), on the thread that
/// makes the staging buffer and under the texture module's staging lock.
/// It saves thread time of the texture pass and bytes written, not frame
/// time: most passes stop at their time cap, so judge it by microseconds
/// per upload, not by the totals.
pub(crate) fn no_zero() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_STAGING_NO_ZERO").is_some_and(|v| v == "1"))
}

/// `bytes` of upload memory: the buffer it lies in, where in that buffer,
/// its mapping, and whether the piece was used before. All zeros, unless
/// `leave` and it was used before ([`no_zero`]): then it holds what it held,
/// and the caller sees to every byte a copy reads from it. `None`: not
/// pooled.
pub(crate) fn staging(
    host: &crate::host::Host,
    bytes: u64,
    leave: bool,
) -> Option<(StagingPiece, ID3D12Resource, u64, *mut u8, bool)> {
    if !on() {
        return None;
    }
    // Copies from a buffer begin at multiples of 512.
    let bytes = bytes.next_multiple_of(512);
    let (piece, memory, again) = lock(&STAGING).take(bytes, 512, now(), || {
        // Only gate speculative bindless prefetch on staging-pool growth
        // headroom; table-bound textures and decoration bakes are sampled
        // immediately and would otherwise read uninitialized/reused VRAM.
        let speculative = crate::texture::PICKING.get().is_some() && !crate::texture::BAKING.get();
        if speculative && !crate::residency::allow_staging_growth(false) {
            return None;
        }
        let (buffer, data) = host.upload_buffer(BLOCK)?;
        crate::host::name(&buffer, || "staging of textures (a block)".into());
        crate::vram::resource(&buffer, crate::vram::Kind::Staging, 0);
        Some(Upload(buffer, data))
    })?;
    let owned = StagingPiece(piece);
    // SAFETY: the piece lies in the block's mapping.
    let data = unsafe { memory.1.add(piece.start as usize) };
    if again && !leave {
        // What is not detiled into it (an unmapped texture) uploads zeros,
        // as from a buffer of its own.
        // SAFETY: the piece is ours alone.
        unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
    }
    Some((owned, memory.0, piece.start, data, again))
}

/// An object the host texture holds and releases when it goes: its piece
/// is free then.
#[repr(C)]
struct Reclaim {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    piece: Piece,
    /// The texture's address, for [`Pool::live`].
    texture: usize,
}

struct Methods([*const (); 3]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}

static RECLAIM: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    const E_NOINTERFACE: HRESULT = HRESULT(0x8000_4002_u32 as i32);
    // SAFETY: COM's arguments.
    unsafe {
        if out.is_null() {
            return HRESULT(0x8000_4003_u32 as i32);
        }
        if iid.as_ref().is_some_and(|iid| *iid == IUnknown::IID) {
            add_ref(this);
            *out = this;
            return HRESULT(0);
        }
        *out = std::ptr::null_mut();
    }
    E_NOINTERFACE
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: one of ours, alive while a reference to it is.
    unsafe { (*this.cast::<Reclaim>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Reclaim>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Reclaim>());
            HELD.fetch_sub(gone.piece.len, Ordering::Relaxed);
            let mut pool = lock(&TEXTURES);
            if pool.live.get(&gone.texture).map(|&(block, _)| block) == Some(gone.piece.block) {
                pool.live.remove(&gone.texture);
            }
            pool.give(gone.piece, now());
        }
        left
    }
}

/// Whether textures of 64 KiB and less are placed at multiples of 4 KiB in
/// their block, where the host allows it (as before; `VICTORY_POOL_SMALL=0`:
/// at multiples of 64 KiB, as every other texture).
///
/// Ported from Belobug/VIctory-Belobug-AMD c278f0d, where 64 KiB multiples
/// are the default: the two device losses of the night of 2026-11-25 with
/// the pool in that fork's report (runs steps-ab2 and start-3) faulted in
/// the same kind of texture: 256x256, block-compressed, 7 levels, placed at
/// a 4 KiB multiple that is no 64 KiB one (offsets 0x406000 and 0x3fe6000 of
/// their blocks), never used before, read by the card the moment its slot
/// was made; the descriptor's base of both lies 0xa000 into the piece, on a
/// 64 KiB multiple, and its first level of 32 KiB from there ends 0x2000
/// past the piece. Why the card faulted there is not proven; textures at
/// 64 KiB multiples have none of that, for some memory (at most 60 KiB a
/// small texture).
fn small_placement() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_POOL_SMALL") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_SMALL").is_none_or(|v| v != "0"))
}

/// Diagnostics: whether the card reads a pooled texture inside the piece it
/// was placed in. A block's address is taken as the lowest of its textures'
/// descriptor bases less their pieces' starts (a texture's first level may
/// lie past its piece's start, never before it); a texture whose first level
/// the card would read from past its piece's end is said loudly. (Ported
/// from Belobug/VIctory-Belobug-AMD c278f0d.)
#[cfg(feature = "diagnostics")]
fn where_the_card_reads(heap: &ID3D12Heap, texture: &ID3D12Resource, piece: Piece) {
    static BLOCKS: Mutex<Vec<(usize, u64)>> = Mutex::new(Vec::new());
    static SAID: AtomicU64 = AtomicU64::new(0);
    let Some(base) = crate::book::address(texture) else { return };
    let Some(seen) = base.checked_sub(piece.start) else { return };
    let raw = heap.as_raw() as usize;
    let block = {
        let mut blocks = BLOCKS.lock().unwrap_or_else(|e| e.into_inner());
        match blocks.iter_mut().find(|b| b.0 == raw) {
            Some(b) => {
                b.1 = b.1.min(seen);
                b.1
            }
            None => {
                if blocks.len() >= 4096 {
                    blocks.remove(0);
                }
                blocks.push((raw, seen));
                seen
            }
        }
    };
    let into = base - block - piece.start;
    // SAFETY: a live texture.
    let desc = unsafe { texture.GetDesc() };
    // The first level's bytes, as a copy would have them.
    let mut level = 0u64;
    if let Some(host) = crate::host::made_host() {
        // SAFETY: plain query of a valid description.
        unsafe { host.device.GetCopyableFootprints(&desc, 0, 1, 0, None, None, None, Some(&raw mut level)) };
    }
    if into + level > piece.len {
        let n = SAID.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 50 || n.is_power_of_two() {
            tracing::error!(
                times = n,
                base = format_args!("{base:#x}"),
                piece_start = format_args!("{:#x}", piece.start),
                piece_len = format_args!("{:#x}", piece.len),
                into = format_args!("{into:#x}"),
                first_level_bytes = format_args!("{level:#x}"),
                width = desc.Width,
                height = desc.Height,
                levels = desc.MipLevels,
                format = desc.Format.0,
                "POOL: the card reads a pooled texture's first level past the end of the piece it was placed in"
            );
        }
    }
    // Every placement offset and where the first level lies, a few of them.
    static SHOWN: AtomicU64 = AtomicU64::new(0);
    if into > 0 && SHOWN.fetch_add(1, Ordering::Relaxed) < 40 {
        tracing::info!(
            into = format_args!("{into:#x}"),
            piece_start = format_args!("{:#x}", piece.start),
            piece_len = format_args!("{:#x}", piece.len),
            width = desc.Width,
            height = desc.Height,
            levels = desc.MipLevels,
            format = desc.Format.0,
            alignment = desc.Alignment,
            "pool: a texture's first level lies past its piece's start"
        );
    }
}

/// Textures made in the last second ([`fresh`]), and when.
static RECENT: Mutex<VecDeque<(usize, u64)>> = Mutex::new(VecDeque::new());

/// Whether `texture` was made in a block in the last second.
pub(crate) fn fresh(texture: &ID3D12Resource) -> bool {
    let raw = texture.as_raw() as usize;
    let since = now().saturating_sub(1000);
    RECENT.lock().unwrap_or_else(|e| e.into_inner()).iter().rev().take_while(|r| r.1 >= since).any(|r| r.0 == raw)
}

fn made_now(texture: &ID3D12Resource) {
    let now = now();
    let raw = texture.as_raw() as usize;
    {
        let mut recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
        while recent.front().is_some_and(|r| r.1 + 1000 < now) {
            recent.pop_front();
        }
        recent.push_back((raw, now));
    }
    if !crate::descriptor::host::show_new_later() {
        return;
    }
    let begun = crate::host::submissions().0;
    NEWEST_BEGUN.fetch_max(begun, Ordering::Relaxed);
    let mut unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    let finished = crate::host::submissions().1;
    // Those every submission begun before them has left behind are no
    // one's concern any more (and a raw pointer may come again).
    unseen.retain(|_, b| *b > finished);
    unseen.insert(raw, begun);
}

/// Pooled textures made while submissions begun before them may still run:
/// the submissions begun when each was made (with
/// `crate::descriptor::host::show_new_later` only). Ported from
/// Belobug/VIctory-Belobug-AMD 4cd2d13.
static UNSEEN: std::sync::LazyLock<Mutex<std::collections::HashMap<usize, u64>>> = std::sync::LazyLock::new(Default::default);
/// The newest of those numbers (nothing to look up once it has finished).
static NEWEST_BEGUN: AtomicU64 = AtomicU64::new(0);

/// Whether a texture was made in a block while a submission begun before
/// it may still run ([`begun_before`]).
fn any_unseen() -> bool {
    NEWEST_BEGUN.load(Ordering::Relaxed) > crate::host::submissions().1
}

/// The submissions begun when `texture` was made in a block, if one of
/// those may still be on the card: lists already sent then must not find it
/// in a slot they read by index (`crate::descriptor::host::show_new_later`).
/// Every device loss with the pool in the report of
/// Belobug/VIctory-Belobug-AMD (runs n08, n11, n15, steps-ab2, start-3 and a
/// user's play-1125-2107) was a page fault at the first byte of a texture
/// made that very millisecond, its title slot changed "at once" while lists
/// sent before it read that slot by index.
pub(crate) fn begun_before(texture: &ID3D12Resource) -> Option<u64> {
    if !any_unseen() {
        return None;
    }
    let finished = crate::host::submissions().1;
    let raw = texture.as_raw() as usize;
    let unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    unseen.get(&raw).copied().filter(|&begun| begun > finished)
}

/// Makes `texture` give `piece` back when the last reference to it goes.
fn give_back_with(texture: &ID3D12Resource, piece: Piece) {
    const KEY: GUID = GUID::from_u128(0x6f0e2f0c_5a59_4b1e_9a3f_7f4d2c9be713);
    let made = Box::into_raw(Box::new(Reclaim {
        methods: &RECLAIM.0,
        references: AtomicU32::new(1),
        piece,
        texture: texture.as_raw() as usize,
    }));
    // SAFETY: a COM object of ours with one reference, which this takes and
    // drops at the end; the texture takes its own.
    unsafe {
        let object = IUnknown::from_raw(made.cast());
        if texture.SetPrivateDataInterface(&KEY, &object).is_err() {
            // Never given back: the piece stays taken, nothing is reused
            // under a texture that may be alive.
            std::mem::forget(object);
        }
    }
}

/// A texture of `desc` (no target, depth or unordered access) in a block;
/// `None`: not pooled, or the host refused.
///
/// # Safety
/// `desc` is a valid description.
pub(crate) unsafe fn texture(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    if !on() {
        return None;
    }
    // Small textures lie at multiples of 4 KiB where the host allows it
    // (the top mip is 64 KiB at most) and [`small_placement`] says so: 64 KiB
    // each otherwise.
    // SAFETY: the caller's description.
    let mut d = unsafe { *desc };
    d.Alignment = if small_placement() { u64::from(D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT) } else { 0 };
    // SAFETY: plain queries.
    let mut info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
    if info.SizeInBytes == u64::MAX || info.Alignment != d.Alignment {
        d.Alignment = 0;
        info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
    }
    if info.SizeInBytes == u64::MAX {
        return None;
    }
    // Large ones on their own (`VICTORY_POOL_MAX_KB`): not a texture that
    // waits for a place (`waits` says no).
    if info.SizeInBytes > max_pooled() {
        WAITED.set(false);
        POOL_CUTS[0].fetch_add(1, Ordering::Relaxed);
        POOL_CUTS[1].fetch_add(info.SizeInBytes, Ordering::Relaxed);
        return None;
    }
    // Whether a block may be made for it if it fits none ([`gate`]).
    WAITED.set(false);
    let mut ripe = Ripe::now();
    ripe.grow = match (may_grow(), CAN_WAIT.get()) {
        (true, _) => Grow::Yes,
        (false, false) => Grow::Must,
        (false, true) => Grow::No,
    };
    let taken = lock(&TEXTURES).take_ripe(info.SizeInBytes, info.Alignment.max(1), now(), ripe, || {
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: BLOCK,
            Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            Alignment: 0,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | crate::host::not_resident(),
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain creation.
        if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
            crate::residency::allocation_error(&e);
            tracing::warn!(error = %e, "no block of texture memory");
        }
        if let Some(h) = &heap
            && let Err(e) = crate::host::resident(device, h).and_then(|()| crate::host::mapped(device))
        {
            tracing::warn!(error = %e, "a block of texture memory is not resident");
            return None;
        }
        if let Some(h) = &heap {
            crate::vram::heap(h, crate::vram::Kind::TextureBlock);
        }
        if heap.is_some() {
            BLOCKS[MADE].fetch_add(1, Ordering::Relaxed);
            if ripe.grow == Grow::Must {
                let n = BLOCKS[PAST].fetch_add(1, Ordering::Relaxed) + 1;
                if n.is_power_of_two() {
                    tracing::info!(
                        "blocks of textures made without room on the card, for textures that could not wait (read through a \
                         table now, or baked): {n}"
                    );
                }
            }
        }
        heap
    });
    #[cfg_attr(not(feature = "diagnostics"), allow(unused_variables))]
    let Some((piece, heap, again)) = taken else {
        // Not made for want of a place (and not for its size): it waits.
        if ripe.grow == Grow::No && ripe.pooled(info.SizeInBytes) {
            BLOCKS[NOT_MADE].fetch_add(1, Ordering::Relaxed);
            WAITED.set(true);
        }
        return None;
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: the piece is no one else's; the heap lives while a piece of
    // it is taken.
    let result = unsafe { device.CreatePlacedResource(&heap, piece.start, &d, state, None, &mut made) };
    match (result, made) {
        (Ok(()), Some(made)) => {
            HELD.fetch_add(piece.len, Ordering::Relaxed);
            if tracking() {
                lock(&TEXTURES).live.insert(made.as_raw() as usize, (piece.block, piece.len));
            }
            give_back_with(&made, piece);
            crate::vram::placed(&made, piece.len);
            made_now(&made);
            #[cfg(feature = "diagnostics")]
            {
                crate::book::made(&made, || "a texture in a block".into());
                where_the_card_reads(&heap, &made, piece);
                crate::book::block(&heap, &made, piece.start, BLOCK);
                crate::book::note(made.as_raw() as usize, || {
                    let block = lock(&TEXTURES).blocks.get(piece.block).and_then(Option::as_ref).map(|b| (b.made, b.since));
                    let (submission, since) = block.unwrap_or_default();
                    format!(
                        "; piece {:#x}+{:#x} of block {} {:#x} made {:.1} s before it at submission {submission}, used before: {again}, made at submissions {:?}",
                        piece.start,
                        piece.len,
                        piece.block,
                        heap.as_raw() as usize,
                        now().saturating_sub(since) as f64 / 1e3,
                        crate::host::submissions()
                    )
                });
            }
            Some(made)
        }
        _ => {
            lock(&TEXTURES).give(piece, now());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_are_cut_aligned_and_join_again() {
        let mut r = Ranges::new(1024);
        assert_eq!(r.take(100, 64), Some(0));
        assert_eq!(r.take(100, 64), Some(128));
        assert_eq!(r.take(28, 4), Some(100));
        assert_eq!(r.take(2000, 4), None);
        r.give(128, 100);
        r.give(0, 100);
        assert!(!r.whole(1024));
        r.give(100, 28);
        assert!(r.whole(1024));
    }

    #[test]
    fn empty_blocks_stay_while_the_card_has_room() {
        assert_eq!(spares(Some([100, 84, 0, 0]), true), SPARE_KEPT);
        assert_eq!(spares(Some([100, 85, 0, 0]), true), SPARE);
        assert_eq!(spares(Some([100, 10, 0, 0]), false), SPARE);
        assert_eq!(spares(None, true), SPARE);
    }

    #[test]
    fn the_empty_blocks_kept_are_set_within_the_spare_and_the_most() {
        assert_eq!(spare_kept_from(None), SPARE_KEPT);
        assert_eq!(spare_kept_from(Some("8")), 8);
        assert_eq!(spare_kept_from(Some("0")), SPARE);
        assert_eq!(spare_kept_from(Some("999")), SPARE_KEPT);
        assert_eq!(spare_kept_from(Some("x")), SPARE_KEPT);
    }

    /// The emptiest blocks under the share are chosen, never an empty one,
    /// one that drains or may not, and only while the other blocks have
    /// twice the bytes to move free.
    #[test]
    fn blocks_to_drain_are_the_emptiest_with_room_elsewhere() {
        let mb = 1u64 << 20;
        let f = |live_mb: u64, room_mb: u64| Some(DrainFill { live: live_mb * mb, room: room_mb * mb, draining: false, may: true });
        // The last snapshot of r26, in short: five nearly empty blocks and
        // fragmented full ones.
        let fills = vec![f(5, 58), f(60, 4), f(0, 64), f(2, 62), f(30, 30), None, f(50, 10), f(15, 49)];
        assert_eq!(drain_choice(&fills, 4, 25), vec![3, 0, 7]);
        // At most `most`.
        assert_eq!(drain_choice(&fills, 1, 25), vec![3]);
        // Under a smaller share.
        assert_eq!(drain_choice(&fills, 4, 5), vec![3]);
        // Not without room elsewhere: the others have 4 MB free.
        let tight = vec![f(10, 54), f(60, 4)];
        assert!(drain_choice(&tight, 4, 25).is_empty());
        // Blocks that drain or may not are passed, and their room does not
        // count as a place.
        let mut held = fills.clone();
        held[3] = Some(DrainFill { draining: true, ..held[3].unwrap() });
        held[0] = Some(DrainFill { may: false, ..held[0].unwrap() });
        assert_eq!(drain_choice(&held, 4, 25), vec![7]);
        assert_eq!(number_from(Some("99"), 25, 5, 75), 75);
        assert_eq!(number_from(Some("x"), 25, 5, 75), 25);
        assert_eq!(number_from(None, 90, 50, 100), 90);
    }

    /// A block that drains takes no piece, and goes back to the card once
    /// its last piece has rested, whatever the spare blocks; one that does
    /// not empty is given up.
    #[test]
    fn a_draining_block_takes_nothing_and_goes_back_once_empty() {
        let mut pool: Pool<u64> = Pool::new(SPARE_KEPT);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let eighth = BLOCK / 8;
        // Blocks 0 and 1 with two pieces each, block 2 with one: 152 MB free.
        let fill = |pool: &mut Pool<u64>| {
            let pieces: Vec<Piece> = (0..17).map(|_| pool.take(eighth, 65536, 0, make).unwrap().0).collect();
            for p in pieces.iter().filter(|p| p.block < 2).skip(2).take(12) {
                pool.give(*p, 0);
            }
            pool.reclaim(REST, SPARE_KEPT, true);
            pieces
        };
        let pieces = fill(&mut pool);
        assert_eq!(pool.blocks(), 3);
        let lone = pieces[16];
        assert_eq!(lone.block, 2);
        // (Blocks are young for `DRAIN_YOUNG_MS` from when they were made.)
        let now = pool.blocks.iter().flatten().map(|b| b.since).max().unwrap() + DRAIN_YOUNG_MS + REST;
        pool.choose_drain(now, Some([100, 95, 0, 0]), 25, 90);
        let draining: Vec<bool> = pool.blocks.iter().map(|b| b.as_ref().unwrap().draining != 0).collect();
        assert_eq!(draining, [false, false, true]);
        // New pieces go to blocks 0 and 1, not to the one that drains;
        // then a new block.
        for _ in 0..12 {
            assert!(pool.take(eighth, 65536, now, make).unwrap().0.block < 2);
        }
        assert_eq!(pool.take(eighth, 65536, now, make).unwrap().0.block, 3);
        // The lone piece goes: block 2 goes back though spares are kept.
        let given = pool.given;
        pool.give(lone, now);
        pool.rested(now + REST);
        assert!(pool.blocks[2].is_none());
        assert_eq!(pool.given, given + 1);
        // A block that drains and never empties is given up.
        let mut stuck: Pool<u64> = Pool::new(SPARE_KEPT);
        let _pieces = fill(&mut stuck);
        let now = stuck.blocks.iter().flatten().map(|b| b.since).max().unwrap() + DRAIN_YOUNG_MS + REST;
        stuck.choose_drain(now, Some([100, 95, 0, 0]), 25, 90);
        assert!(stuck.blocks[2].as_ref().unwrap().draining != 0);
        stuck.choose_drain(now + DRAIN_GIVE_UP_MS, Some([100, 95, 0, 0]), 25, 90);
        let b = stuck.blocks[2].as_ref().unwrap();
        assert_eq!((b.draining, b.again_at), (0, now + DRAIN_GIVE_UP_MS + DRAIN_AGAIN_MS));
        // Not chosen again meanwhile.
        stuck.choose_drain(now + DRAIN_GIVE_UP_MS + 1000, Some([100, 95, 0, 0]), 25, 90);
        assert_eq!(stuck.blocks[2].as_ref().unwrap().draining, 0);
        // Neither while the card has room and the blocks hold enough.
        let mut roomy: Pool<u64> = Pool::new(SPARE_KEPT);
        let _keep: Vec<Piece> = (0..17).map(|_| roomy.take(eighth, 65536, 0, make).unwrap().0).collect();
        let now = roomy.blocks.iter().flatten().map(|b| b.since).max().unwrap() + DRAIN_YOUNG_MS;
        roomy.choose_drain(now, Some([100, 50, 0, 0]), 25, 90);
        assert!(roomy.blocks.iter().flatten().all(|b| b.draining == 0));
    }

    /// r35 (`VICTORY_POOL_BURST_HOLD`): a block that drains, called off for a
    /// load burst, takes new pieces again (no new block is made while it has
    /// room) and may be chosen again from then on.
    #[test]
    fn a_drain_called_off_for_a_burst_gives_its_room_back_to_new_pieces() {
        let mut pool: Pool<u64> = Pool::new(SPARE_KEPT);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let eighth = BLOCK / 8;
        let pieces: Vec<Piece> = (0..17).map(|_| pool.take(eighth, 65536, 0, make).unwrap().0).collect();
        for p in pieces.iter().filter(|p| p.block < 2).skip(2).take(12) {
            pool.give(*p, 0);
        }
        pool.reclaim(REST, SPARE_KEPT, true);
        let now = pool.blocks.iter().flatten().map(|b| b.since).max().unwrap() + DRAIN_YOUNG_MS + REST;
        pool.choose_drain(now, Some([100, 95, 0, 0]), 25, 90);
        assert!(pool.blocks[2].as_ref().unwrap().draining != 0);
        // Nothing to call off but block 2.
        assert_eq!(pool.call_off_drains(now + 5), 1);
        assert_eq!(pool.call_off_drains(now + 6), 0);
        let b = pool.blocks[2].as_ref().unwrap();
        assert_eq!((b.draining, b.again_at), (0, now + 5));
        // Its seven free eighths take pieces again before a new block is made.
        let blocks = pool.blocks();
        let mut into_2 = 0;
        for _ in 0..19 {
            let piece = pool.take(eighth, 65536, now + 10, make).unwrap().0;
            into_2 += usize::from(piece.block == 2);
        }
        assert_eq!(into_2, 7);
        assert_eq!(pool.blocks(), blocks);
    }

    /// Compaction ([`compact_choice`]) frees the emptiest blocks while the
    /// others keep the bytes to move and the headroom free; it passes a
    /// block whose largest texture fits no free range elsewhere, counts what
    /// drains already as still to move, and chooses no empty block, none
    /// that may not be, and no more than `most`.
    #[test]
    fn compaction_keeps_the_live_bytes_and_a_headroom() {
        let mb = 1u64 << 20;
        let f = |live: u64| {
            Some(CompactFill {
                live: live * mb,
                room: (64 - live) * mb,
                resting: 0,
                largest: 64 << 10,
                longest: 2 * mb,
                draining: false,
                may: true,
            })
        };
        // The shape of run 151531's blocks: a few nearly empty, most full.
        // Free 268 MB in all.
        let fills = vec![f(60), f(4), f(13), None, f(8), f(40), f(13), f(50), f(58), f(62), f(64)];
        // 64 MB kept: 4, 8 and 13 MB moved, 3 blocks back (free 101 MB
        // left, 25 of it for the moves); the fourth would leave 50 MB for
        // 38 MB of moves and 64 MB of headroom.
        assert_eq!(compact_choice(&fills, 64 * mb, 16), vec![1, 4, 2]);
        // A headroom the free bytes do not have: nothing.
        assert!(compact_choice(&fills, 256 * mb, 16).is_empty());
        // At most `most`.
        assert_eq!(compact_choice(&fills, 64 * mb, 1), vec![1]);
        // A block whose largest texture fits no free range elsewhere is
        // passed, and the next ones taken (without its 4 MB to move, a
        // third fits: 110 MB left for 34 MB and the headroom).
        let mut large = fills.clone();
        large[1] = Some(CompactFill { largest: 4 * mb, ..large[1].unwrap() });
        assert_eq!(compact_choice(&large, 64 * mb, 16), vec![4, 2, 6]);
        // A block that drains already: its live bytes are still to move,
        // its free ones are no place; empty blocks and those that may not
        // be chosen are passed.
        let mut held = fills.clone();
        held[1] = Some(CompactFill { draining: true, ..held[1].unwrap() });
        held[4] = Some(CompactFill { may: false, ..held[4].unwrap() });
        held[0] = Some(CompactFill { live: 0, room: 64 * mb, ..held[0].unwrap() });
        // Free (not draining): 64 + 51 + 24 + 51 + 14 + 6 + 2 + 0 + 56 = 268
        // MB; 13 (block 2) leaves 217 for 4 + 13 + 64; 13 (block 6) leaves
        // 166 for 30 + 64; 40 (block 5) leaves 142 for 70 + 64; 50 (block
        // 7) leaves 128, short of 120 + 64.
        assert_eq!(compact_choice(&held, 64 * mb, 16), vec![2, 6, 5]);
    }

    /// The headroom shrinks the further the card is over its budget, down
    /// to one block; below the tight line it is twice the switch. Moves go
    /// faster the further the card is over, at most four times as fast.
    #[test]
    fn the_headroom_and_the_moves_follow_the_budget() {
        let mb = 1u64 << 20;
        let h = 256 * mb;
        let m = |budget: u64, used: u64| Some([budget * mb, used * mb, 0, 0]);
        assert_eq!(compact_headroom(h, m(7000, 6300), 90), h);
        assert_eq!(compact_headroom(h, m(7000, 7100), 90), 156 * mb);
        assert_eq!(compact_headroom(h, m(7000, 8400), 90), BLOCK);
        assert_eq!(compact_headroom(h, m(7000, 6000), 90), 2 * h);
        assert_eq!(compact_headroom(h, None, 90), h);
        let base = 32 * mb;
        assert_eq!(move_budget_of(base, true, m(7000, 6900)), base);
        assert_eq!(move_budget_of(base, true, m(7000, 7300)), 2 * base);
        assert_eq!(move_budget_of(base, true, m(7000, 8400)), 4 * base);
        assert_eq!(move_budget_of(base, false, m(7000, 8400)), base);
        assert_eq!(move_budget_of(base, true, None), base);
    }

    /// The picture's side of a move, as far as the pool goes: a block chosen
    /// to drain hands out no new piece, so a texture that still shows its
    /// old copy there (the slot holds that copy until the new one is
    /// uploaded) keeps its bytes, and no other texture is placed over them;
    /// the block goes back to the card only once every piece of it was given
    /// back and has rested. Nothing is chosen while the pool grows.
    #[test]
    fn a_compacted_block_keeps_its_textures_until_they_are_given_back() {
        let mut pool: Pool<u64> = Pool::new(SPARE_KEPT);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let piece = BLOCK / 16;
        // Five blocks: 0 to 3 full, 4 empty (kept as a spare).
        let pieces: Vec<Piece> = (0..64).map(|_| pool.take(piece, 65536, 0, make).unwrap().0).collect();
        pool.add(99, 0);
        // Kept: 1 piece of block 0, 2 of block 1, 12 of block 2, all of
        // block 3 (4, 8, 48 and 64 MB live; 196 MB free with block 4).
        let keep = |p: &Piece| match p.block {
            0 => p.start == 0,
            1 => p.start < 2 * piece,
            2 => p.start < 12 * piece,
            _ => true,
        };
        let mut live: Vec<Piece> = Vec::new();
        for p in &pieces {
            if keep(p) {
                live.push(*p);
                pool.live.insert(0x1000 + live.len(), (p.block, p.len));
            } else {
                pool.give(*p, 0);
            }
        }
        pool.reclaim(REST, SPARE_KEPT, true);
        assert_eq!(pool.blocks(), 5);
        let newest = pool.blocks.iter().flatten().map(|b| b.since).max().unwrap();
        let over = Some([1000 << 20, 1200 << 20, 0, 0]);
        // While the pool grows: nothing.
        let resting = vec![0u64; pool.blocks.len()];
        pool.choose_compact(newest + COMPACT_HOLD_MS - 1, over, 90, &resting, 0);
        assert!(pool.blocks.iter().flatten().all(|b| b.draining == 0));
        // Over the budget by 200 MB: the headroom is one block. Blocks 0
        // and 1 go (12 MB to move, 80 MB left free); block 2 would leave
        // 64 MB for 60 MB of moves and the headroom.
        let now = newest + COMPACT_HOLD_MS + DRAIN_YOUNG_MS;
        pool.choose_compact(now, over, 90, &resting, 0);
        let draining: Vec<usize> =
            pool.blocks.iter().enumerate().filter(|(_, b)| b.as_ref().is_some_and(|b| b.draining != 0)).map(|(i, _)| i).collect();
        assert_eq!(draining, [0, 1]);
        assert_eq!(pool.headroom, BLOCK);
        // New textures (the moved ones among them) go elsewhere, never over
        // a live piece; past the free bytes a block is made.
        let overlaps = |a: &Piece, b: &Piece| a.block == b.block && a.start < b.start + b.len && b.start < a.start + a.len;
        for _ in 0..20 {
            let p = pool.take(piece, 65536, now, make).unwrap().0;
            assert!(!draining.contains(&p.block), "a piece cut from a block that drains: {p:?}");
            assert!(live.iter().all(|l| !overlaps(l, &p)), "a piece over a live one: {p:?}");
            live.push(p);
        }
        assert_eq!(pool.take(piece, 65536, now, make).unwrap().0.block, 5);
        // The old copies are given back one by one (their slots show the
        // new ones): block 1 stays until its last piece has rested.
        let given = pool.given;
        let old: Vec<Piece> = live.iter().copied().filter(|p| p.block < 2).collect();
        assert_eq!(old.len(), 3);
        pool.give(old[0], now);
        pool.give(old[1], now);
        pool.rested(now + REST);
        assert!(pool.blocks[0].is_none() && pool.blocks[1].is_some(), "block 0 back, block 1 holds a texture still");
        pool.give(old[2], now + REST);
        pool.rested(now + REST + REST - 1);
        assert!(pool.blocks[1].is_some(), "back before its last piece rested");
        pool.rested(now + 2 * REST);
        assert!(pool.blocks[1].is_none());
        assert_eq!(pool.given, given + 2);
        // Blocks 2 to 5 are left: 196 MB live (block 5 holds one piece).
        let s = pool.state();
        assert_eq!((s.blocks, s.live, s.free, s.resting, s.draining), (4, 196 << 20, 60 << 20, 0, 0));
    }

    /// With cold blocks, a cold texture is cut from a cold block (one is
    /// made for it), a hot one keeps out of them while another has a place
    /// and goes into one before a block is made.
    #[test]
    fn cold_textures_go_to_cold_blocks_and_hot_ones_keep_out() {
        let mut pool: Pool<u64> = Pool::new(SPARE_KEPT);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let hot = Ripe { cold: Some(false), ..Ripe::ALL };
        let cold = Ripe { cold: Some(true), ..Ripe::ALL };
        let quarter = BLOCK / 4;
        let h = pool.take_ripe(quarter, 65536, 0, hot, make).unwrap().0;
        assert_eq!(h.block, 0);
        let c = pool.take_ripe(quarter, 65536, 0, cold, make).unwrap().0;
        assert_eq!(c.block, 1);
        assert!(pool.blocks[1].as_ref().unwrap().cold && !pool.blocks[0].as_ref().unwrap().cold);
        // Hot ones fill block 0, then block 1 before a third is made.
        for _ in 0..3 {
            assert_eq!(pool.take_ripe(quarter, 65536, 0, hot, make).unwrap().0.block, 0);
        }
        assert_eq!(pool.take_ripe(quarter, 65536, 0, hot, make).unwrap().0.block, 1);
        assert_eq!(made.get(), 2);
        // The noting of each texture's block follows the pieces: a texture
        // in a block that drains is to move, with `hot_too` those in blocks
        // that are not cold too.
        pool.live.insert(0xa0, (0, quarter));
        pool.live.insert(0xb0, (1, quarter));
        assert!(pool.moving(false).is_empty());
        assert_eq!(pool.moving(true).get(&0xa0), Some(&2));
        assert_eq!(pool.moving(true).get(&0xb0), None);
        pool.blocks[1].as_mut().unwrap().draining = 1;
        assert_eq!(pool.moving(false).get(&0xb0), Some(&1));
    }

    #[test]
    fn a_failed_block_is_not_retried_for_each_small_upload() {
        let mut pool: Pool<u32> = Pool::new(2);
        let calls = std::cell::Cell::new(0);
        let refuse = || { calls.set(calls.get() + 1); None };
        for size in [704008, 179720, 179720, 24080, 48648, 524288, 89616, 351760] {
            assert!(pool.take(size, 512, 12, refuse).is_none());
        }
        assert_eq!(calls.get(), 1);
        assert!(pool.take(24080, 512, 1012, || Some(1)).is_some());
    }

    #[test]
    fn budget_tick_reclaims_idle_blocks_without_reusing_live_or_resting_pieces() {
        let mut pool = Pool::new(STAGING_KEPT);
        let (held, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(1)).unwrap();
        let (resting, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(2)).unwrap();
        pool.give(resting, 0);
        for i in 0..12 {
            pool.add(i, 0);
        }
        pool.reclaim(0, SPARE_KEPT, true);
        assert_eq!(pool.blocks(), STAGING_KEPT + 1);
        pool.reclaim(REST - 1, SPARE, true);
        assert_eq!(pool.blocks(), SPARE + 1);
        assert_eq!(pool.resting.len(), 1);
        pool.reclaim(REST, 0, true);
        assert_eq!(pool.blocks(), 1);
        assert!(pool.resting.is_empty());
        pool.give(held, REST);
        pool.reclaim(2 * REST, 0, true);
        assert_eq!(pool.blocks(), 0);
    }

    #[test]
    fn pieces_never_overlap_and_rest_before_they_are_used_again() {
        let mut pool: Pool<u32> = Pool::new(SPARE);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let mut taken: Vec<Piece> = Vec::new();
        for i in 0..500u64 {
            let (p, _, again) = pool.take(65536 * (1 + i % 7), 65536, 0, make).unwrap();
            assert!(!again);
            assert!(taken.iter().all(|q| q.block != p.block || p.start + p.len <= q.start || q.start + q.len <= p.start));
            taken.push(p);
        }
        let blocks = pool.blocks();
        assert!(blocks >= 2);
        // Given back at 10: not used again before 10 + REST.
        let first = taken[0];
        pool.give(first, 10);
        let (p, _, _) = pool.take(first.len, 65536, 10 + REST - 1, make).unwrap();
        assert_ne!((p.block, p.start), (first.block, first.start));
        let (q, _, again) = pool.take(first.len, 65536, 10 + REST, make).unwrap();
        assert_eq!((q.block, q.start, again), (first.block, first.start, true));
        // Everything back: the empty blocks past the spare ones go.
        for p in taken.drain(1..).chain([p, q]) {
            pool.give(p, 20);
        }
        pool.rested(20 + REST);
        assert_eq!(pool.blocks(), blocks.min(SPARE));
        // Too big for a block, and a block that cannot be made.
        assert!(pool.take(BLOCK, 65536, 30, make).is_none());
        let mut none: Pool<u32> = Pool::new(SPARE);
        assert!(none.take(65536, 65536, 0, || None).is_none());
    }

    #[test]
    fn pieces_come_from_blocks_older_than_the_lists_that_run() {
        let mut pool: Pool<u64> = Pool::new(SPARE_KEPT);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let at = |started, finished| Ripe { started, finished, ahead: 2, ..Ripe::ALL };
        let take = |pool: &mut Pool<u64>, ripe| pool.take_ripe(BLOCK / 2, 65536, 0, ripe, make).unwrap().1;
        // Nothing runs: at once, and two are made ahead, one a time.
        assert_eq!(take(&mut pool, at(0, 0)), 1);
        assert_eq!(made.get(), 2);
        assert_eq!(take(&mut pool, at(0, 0)), 1);
        assert_eq!(made.get(), 3);
        // 4 is made while submission 5 runs.
        assert_eq!(take(&mut pool, at(5, 4)), 2);
        assert_eq!(made.get(), 4);
        assert_eq!(take(&mut pool, at(5, 4)), 2);
        assert_eq!(take(&mut pool, at(6, 4)), 3);
        assert_eq!(take(&mut pool, at(6, 4)), 3);
        // None is ripe: the oldest; it is ripe once 5 has finished.
        assert_eq!(take(&mut pool, at(7, 4)), 4);
        assert_eq!(take(&mut pool, at(7, 5)), 4);
        // A whole block's worth too.
        assert_eq!(pool.take_ripe(BLOCK, 65536, 0, at(8, 7), make).unwrap().1, 5);
        // Off: the first with room, whatever its age, none ahead.
        let n = made.get();
        assert_eq!(pool.take(BLOCK / 2, 65536, 0, make).unwrap().1, 6);
        assert_eq!(made.get(), n);
        assert!(pool.take(BLOCK, 65536, 0, make).is_none());
    }

    /// Without room on the card no block is made for a texture that can
    /// wait: it gets a free piece of a block there is, or none; one that
    /// cannot wait gets its block, and none is made ahead.
    #[test]
    fn no_block_is_made_without_room_for_a_texture_that_can_wait() {
        let mut pool: Pool<u64> = Pool::new(SPARE_KEPT);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let ripe = |grow| Ripe { ahead: 2, grow, ..Ripe::ALL };
        let quarter = BLOCK / 4;
        // With room: a block for it and one ahead each time, as before.
        let (first, _, _) = pool.take_ripe(quarter, 65536, 0, ripe(Grow::Yes), make).unwrap();
        assert_eq!((pool.blocks(), made.get()), (2, 2));
        // Without: the free pieces of the blocks there are, and no block
        // ahead (the second block is the only empty one).
        for _ in 0..7 {
            assert!(pool.take_ripe(quarter, 65536, 0, ripe(Grow::No), make).is_some());
        }
        assert_eq!((pool.blocks(), made.get()), (2, 2));
        // Nothing fits: it waits, and so does every piece as long, without
        // a look at the blocks ([`Pool::no_fit`]); a smaller one is looked
        // for.
        assert!(pool.take_ripe(quarter, 65536, 0, ripe(Grow::No), make).is_none());
        assert_eq!(pool.no_fit, Some((quarter, 65536)));
        assert!(pool.take_ripe(2 * quarter, 65536, 0, ripe(Grow::No), make).is_none());
        assert!(pool.take_ripe(65536, 65536, 0, ripe(Grow::No), make).is_none());
        assert_eq!(pool.no_fit, Some((65536, 65536)));
        assert_eq!((pool.blocks(), made.get()), (2, 2));
        // One that cannot wait gets a block, and none ahead.
        assert!(pool.take_ripe(quarter, 65536, 0, ripe(Grow::Must), make).is_some());
        assert_eq!((pool.blocks(), made.get()), (3, 3));
        assert_eq!(pool.no_fit, None);
        // A piece that came free is found again.
        for _ in 0..3 {
            assert!(pool.take_ripe(quarter, 65536, 0, ripe(Grow::No), make).is_some());
        }
        assert!(pool.take_ripe(quarter, 65536, 0, ripe(Grow::No), make).is_none());
        pool.give(first, 0);
        assert!(pool.take_ripe(quarter, 65536, REST - 1, ripe(Grow::No), make).is_none());
        let (again, _, _) = pool.take_ripe(quarter, 65536, REST, ripe(Grow::No), make).unwrap();
        assert_eq!((again.block, again.start), (first.block, first.start));
        assert_eq!((pool.blocks(), made.get()), (3, 3));
        // Too big for a block is not a wait.
        assert!(!ripe(Grow::No).pooled(BLOCK + 1));
        assert!(ripe(Grow::No).pooled(BLOCK));
        assert!(!Ripe::ALL.pooled(BLOCK));
    }

    /// A piece is cut from the fullest block that has room for it, so the
    /// block that holds least empties and goes back; the bytes free in each
    /// block are kept right.
    #[test]
    fn the_fullest_block_with_room_is_taken_first() {
        let mut pool: Pool<u64> = Pool::new(0);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let ripe = Ripe { fullest: true, ..Ripe::ALL };
        let piece = BLOCK / 8;
        // Three full blocks.
        let taken: Vec<Piece> = (0..24).map(|_| pool.take_ripe(piece, 65536, 0, ripe, make).unwrap().0).collect();
        assert_eq!(pool.blocks(), 3);
        // Block 0 keeps one piece, block 1 six, block 2 three.
        let mut kept = Vec::new();
        for (i, p) in taken.into_iter().enumerate() {
            let keep = match p.block {
                0 => i % 8 == 0,
                1 => i % 8 < 6,
                _ => i % 8 < 3,
            };
            if keep {
                kept.push(p);
            } else {
                pool.give(p, 0);
            }
        }
        pool.reclaim(REST, 0, true);
        let rooms = |pool: &Pool<u64>| pool.blocks.iter().map(|b| b.as_ref().map_or(u64::MAX, |b| b.room / piece)).collect::<Vec<_>>();
        assert_eq!(rooms(&pool), [7, 2, 5]);
        // The fullest that has room: block 1 twice, then block 2; block 0,
        // the first, gets nothing while they have room.
        let blocks: Vec<usize> = (0..7).map(|_| pool.take_ripe(piece, 65536, REST, ripe, make).unwrap().0.block).collect();
        assert_eq!(blocks, [1, 1, 2, 2, 2, 2, 2]);
        assert_eq!(rooms(&pool), [7, 0, 0]);
        // A piece too long for the fuller ones goes where it fits.
        assert_eq!(pool.take_ripe(4 * piece, 65536, REST, ripe, make).unwrap().0.block, 0);
        assert_eq!(made.get(), 3);
        // A block with the bytes but no unbroken range for a piece is
        // looked through once for it, until a piece comes free in it.
        let mut holes: Pool<u64> = Pool::new(0);
        let four: Vec<Piece> = (0..4).map(|_| holes.take_ripe(BLOCK / 4, 65536, 0, ripe, || Some(9)).unwrap().0).collect();
        holes.give(four[0], 0);
        holes.give(four[2], 0);
        holes.reclaim(REST, 2, true);
        assert!(holes.take_ripe(BLOCK / 2, 65536, REST, Ripe { grow: Grow::No, ..ripe }, || None).is_none());
        assert_eq!(holes.blocks[0].as_ref().unwrap().no_fit, Some((BLOCK / 2, 65536)));
        holes.give(four[1], REST);
        holes.reclaim(2 * REST, 2, true);
        assert_eq!(holes.blocks[0].as_ref().unwrap().no_fit, None);
        assert_eq!(holes.take_ripe(BLOCK / 2, 65536, 2 * REST, Ripe { grow: Grow::No, ..ripe }, || None).unwrap().0.start, 0);
        // From the first with room (off) the next piece goes to block 0.
        for p in kept.iter().filter(|p| p.block == 1).take(1) {
            pool.give(*p, REST);
        }
        pool.reclaim(2 * REST, 0, true);
        assert_eq!(rooms(&pool), [3, 1, 0]);
        assert_eq!(pool.take(piece, 65536, 2 * REST, make).unwrap().0.block, 0);
        assert_eq!(pool.take_ripe(piece, 65536, 2 * REST, ripe, make).unwrap().0.block, 1);
        // A block whose last texture went is given back and counted.
        let mut other: Pool<u64> = Pool::new(0);
        let only = other.take_ripe(piece, 65536, 0, ripe, make).unwrap().0;
        other.give(only, 0);
        other.reclaim(REST, 0, true);
        assert_eq!((other.blocks(), other.given), (0, 1));
    }

    /// A pooled texture's piece comes back when its last reference goes, not
    /// before; its staging piece begins as zeros.
    #[test]
    fn a_texture_gives_its_piece_back_when_it_goes() {
        let Some(host) = crate::host::host() else { return };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 256,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        // SAFETY: a valid description.
        let Some(t) = (unsafe { texture(&host.device, &desc, D3D12_RESOURCE_STATE_COMMON) }) else { return };
        assert_eq!(crate::host::references(&t), 1, "what the texture holds is no reference to it");
        let resting = || lock(&TEXTURES).resting.len();
        let before = resting();
        let other = t.clone();
        drop(t);
        assert_eq!(resting(), before);
        drop(other);
        assert_eq!(resting(), before + 1);
        // SAFETY: the piece's mapping, 4096 bytes of it ours.
        unsafe {
            let (piece, _, at, data, _) = staging(host, 4096, false).unwrap();
            assert!(at.is_multiple_of(512));
            std::ptr::write_bytes(data, 0xAB, 4096);
            drop(piece);
            lock(&STAGING).rested(u64::MAX);
            let (piece, _, _, data, again) = staging(host, 4096, false).unwrap();
            assert!(again);
            assert!((0..4096).all(|i| *data.add(i) == 0));
            // Left as it was (`VICTORY_STAGING_NO_ZERO`): what it held, and
            // said to have been used before.
            std::ptr::write_bytes(data, 0xCD, 4096);
            drop(piece);
            lock(&STAGING).rested(u64::MAX);
            let (_piece, _, _, data, again) = staging(host, 4096, true).unwrap();
            assert!(again);
            assert!((0..4096).all(|i| *data.add(i) == 0xCD));
            // SAFETY: plain query.
            assert!(host.device.GetDeviceRemovedReason().is_ok());
        }
    }
}
