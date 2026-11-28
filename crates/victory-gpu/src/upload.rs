//! Memory `allocate_upload` (`list.rs`) hands out: the title's CPU writes
//! it and its shaders read it at the same address (the structure builder's
//! instance descriptions lie there).
//!
//! The console's GPU addresses have 40 bits, and a translated shader that
//! reads by address has no more (`victory_shader`'s `Lower::memory`): memory
//! from the process heap lies above 2^40 and was read at another address, as
//! zeros. So this memory is taken in blocks of 64 KiB out of arenas in
//! [4 GiB, 2^37), as upstream VIctory 0f637570 and 6d021fe3 place it (there
//! an allocation of its own each). An arena is a title buffer to the host
//! copies ([`crate::shadow`]) and lives as long as the process: the directory
//! of memory by address ([`crate::memory`]) keeps the copy it found at an
//! address for good, so the same addresses must stay the same copy.
//! `VICTORY_UPLOAD_LOW=0`: from the process heap, as before.

use std::sync::{Mutex, OnceLock};

/// What blocks are cut on: a page of the directory of memory by address.
const BLOCK: usize = 64 << 10;
/// An arena's size, if one request does not need more.
const ARENA: usize = 4 << 20;

struct Arena {
    at: usize,
    /// Per block whether it is handed out.
    taken: Vec<bool>,
}

static ARENAS: Mutex<Vec<Arena>> = Mutex::new(Vec::new());

/// Upload memory of one request, zeroed, given back when dropped.
pub(crate) struct Upload(Kind);

enum Kind {
    /// Address, bytes.
    Low(usize, usize),
    Heap(Vec<u8>),
}

fn low() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_UPLOAD_LOW").is_none_or(|v| v != "0"))
}

/// The first place of `n` free blocks side by side.
fn gap(taken: &[bool], n: usize) -> Option<usize> {
    let mut free = 0;
    for (i, &t) in taken.iter().enumerate() {
        free = if t { 0 } else { free + 1 };
        if free == n {
            return Some(i + 1 - n);
        }
    }
    None
}

// The upload room reserved at the start and the failed search not repeated:
// Kemerd e69e39c5 (with PR #88), ported.

/// The size of a piece of [`POOL`].
const POOL_PIECE: usize = 64 << 20;

/// Address space reserved at the start ([`reserve_space`]), at the top of
/// [4 GiB, 2^37): per piece of [`POOL_PIECE`] (one reservation each, so the
/// write-watch askings do not walk all of it at once), its start and how
/// much of it is handed out. On players' PCs that window was full by the
/// first ray-traced frame, the first upload failed and the title threw
/// "D3D12 XDXR Error: Failed to allocate upload buffer" (RTX 4090, 5080,
/// 5090, 11-27).
static POOL: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

/// The pieces reserved at the start: `VICTORY_UPLOAD_POOL_MB` / 64 (0, the
/// default here: none, as before; Kemerd reserves 2,048 MB always). Address
/// space only: nothing is committed until handed out.
fn pool_pieces() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("VICTORY_UPLOAD_POOL_MB").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0).min(8192) / 64
    })
}

/// Reserves [`POOL`] ([`pool_pieces`]), once: at host creation, before the
/// world's memory fills the window.
pub(crate) fn reserve_space() {
    use windows_sys::Win32::System::Memory::{
        MEM_ADDRESS_REQUIREMENTS, MEM_EXTENDED_PARAMETER, MEM_RESERVE, MemExtendedParameterAddressRequirements, PAGE_READWRITE,
        VirtualAlloc2,
    };
    const MEM_WRITE_WATCH: u32 = 0x20_0000;
    const MEM_TOP_DOWN: u32 = 0x10_0000;
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let n = pool_pieces();
        if n == 0 {
            return;
        }
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        for _ in 0..n {
            let mut requirements = MEM_ADDRESS_REQUIREMENTS {
                LowestStartingAddress: (1usize << 32) as *mut _,
                HighestEndingAddress: ((1usize << 37) - 1) as *mut _,
                Alignment: 0,
            };
            let mut parameter = MEM_EXTENDED_PARAMETER::default();
            parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
            parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
            // SAFETY: a fresh reservation; the parameter points at
            // `requirements`, which outlives the call.
            let at = unsafe {
                VirtualAlloc2(
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    POOL_PIECE,
                    MEM_RESERVE | MEM_WRITE_WATCH | MEM_TOP_DOWN,
                    PAGE_READWRITE,
                    &mut parameter,
                    1,
                )
            } as usize;
            if at == 0 {
                break;
            }
            pool.push((at, 0));
        }
        let lowest = pool.iter().map(|p| p.0).min().unwrap_or(0);
        tracing::info!(
            pieces = pool.len(),
            lowest = format_args!("{lowest:#x}"),
            "address space for lists' uploads reserved at the start (VICTORY_UPLOAD_POOL_MB)"
        );
    });
}

/// `len` bytes of [`POOL`] committed, from the first piece with room.
fn from_pool(len: usize) -> Option<usize> {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, PAGE_READWRITE, VirtualAlloc};
    if pool_pieces() == 0 {
        return None;
    }
    let len = len.div_ceil(BLOCK) * BLOCK;
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    let (start, used) = pool.iter_mut().find(|(_, used)| POOL_PIECE - *used >= len)?;
    let want = *start + *used;
    // SAFETY: committing pages of our own reservation, none handed out before.
    let at = unsafe { VirtualAlloc(want as *const _, len, MEM_COMMIT, PAGE_READWRITE) } as usize;
    (at == want).then(|| {
        *used += len;
        at
    })
}

/// Fresh zeroed memory in [4 GiB, 2^37) (where the directory of memory by
/// address reaches, `MEMORY_PAGES`), write-watched as the title's own
/// pools are (copies then take only written pages). From [`POOL`] first,
/// if one was reserved. A search of a full window takes long in the
/// kernel: after one failed, none is made for a second (Kemerd e69e39c5,
/// PR #88: thousands of searches a frame, 30 s frames, the title's
/// watchdog).
pub(crate) fn reserve(len: usize) -> Option<usize> {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static FAILED_AT_MS: AtomicU64 = AtomicU64::new(0);
    static FAILURES: AtomicU64 = AtomicU64::new(0);
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    if let Some(at) = from_pool(len) {
        return Some(at);
    }
    let now = START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64 + 1;
    let failed = FAILED_AT_MS.load(Relaxed);
    if failed != 0 && now < failed + 1000 {
        return None;
    }
    let at = reserve_between(len, 1 << 32, 1 << 37);
    if at.is_none() {
        let error = last_error();
        FAILED_AT_MS.store(now, Relaxed);
        let n = FAILURES.fetch_add(1, Relaxed) + 1;
        if n.is_power_of_two() {
            tracing::warn!(
                bytes = len,
                error,
                times = n,
                "no room left below 2^37 for memory shaders read by address; none looked for again for a second"
            );
        }
    }
    at
}

/// Whether an upload that finds no room where shaders reach it by address
/// comes from the process heap instead of failing (on by default;
/// `VICTORY_UPLOAD_HEAP_FALLBACK=0`: null, as before). A null ends the run
/// in the title's structure builder ("Failed to allocate upload buffer");
/// from the heap, its shaders may read zeros from it (Kemerd e69e39c5).
fn heap_fallback() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_UPLOAD_HEAP_FALLBACK").is_none_or(|v| v != "0"))
}

/// As [`reserve`], for memory of ours that no shader finds by its address
/// (the arenas of memory by address and its directory: a shader is given a
/// copy's number and an offset, never where our side of the copy lies):
/// where shaders reach if there is room, else anywhere below 2^40, which is
/// as far as the write watch keeps its bits.
///
/// The title's own memory fills [4 GiB, 2^37): with the world streamed in
/// there was no hole of 64 MiB left in it in two runs of three (rt-2 and
/// rt-4), the twentieth arena could not be had, and every builder dispatch
/// asked for it again.
///
/// `VICTORY_DISPLAY_WIDE` (read once, see [`wide`]) tries above 2^37 first: at
/// 5120x1440 the title's screen-sized memory leaves about 150 MiB of room in
/// the reachable window, and the arenas of memory by address (64 MiB each,
/// which no shader finds by address) took 80 MiB of it, so the upload arenas
/// ran out at the nineteenth and `allocate_upload` answered null to the
/// structure builder, which then ended the run. Unset, the order is as it was.
pub(crate) fn reserve_out_of_reach(len: usize) -> Option<usize> {
    let [first, second] = out_of_reach_order(wide());
    reserve_between(len, first.0, first.1).or_else(|| reserve_between(len, second.0, second.1))
}

/// The two windows [`reserve_out_of_reach`] tries, in order.
fn out_of_reach_order(wide: bool) -> [(usize, usize); 2] {
    let (near, far) = ((1 << 32, 1 << 37), (1 << 37, 1 << 40));
    if wide { [far, near] } else { [near, far] }
}

/// Whether `VICTORY_DISPLAY_WIDE` is set (the launcher keeps it in the
/// title's process): a wide output, whose bigger buffers leave the reachable
/// window short of room. Read once.
pub(crate) fn wide() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_DISPLAY_WIDE").is_some())
}

/// The last error of this thread, for a log line after a failed call.
pub(crate) fn last_error() -> u32 {
    // SAFETY: a plain query of the calling thread's state.
    unsafe { windows_sys::Win32::Foundation::GetLastError() }
}

/// Gives memory of [`reserve`]'s back (all of it, from its start).
pub(crate) fn release(at: usize) {
    use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
    if at != 0 {
        // SAFETY: a reservation of ours that nothing uses any more.
        unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
    }
}

/// Fresh zeroed write-watched memory of `len` bytes in `[lowest, end)`.
fn reserve_between(len: usize, lowest: usize, end: usize) -> Option<usize> {
    use windows_sys::Win32::System::Memory::{
        MEM_ADDRESS_REQUIREMENTS, MEM_COMMIT, MEM_EXTENDED_PARAMETER, MEM_RESERVE, MemExtendedParameterAddressRequirements,
        PAGE_READWRITE, VirtualAlloc2,
    };
    const MEM_WRITE_WATCH: u32 = 0x20_0000;
    let mut requirements = MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: lowest as *mut _,
        HighestEndingAddress: (end - 1) as *mut _,
        Alignment: 0,
    };
    let mut parameter = MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    // SAFETY: a fresh allocation; the parameter points at `requirements`,
    // which outlives the call.
    let at = unsafe {
        VirtualAlloc2(
            std::ptr::null_mut(),
            std::ptr::null(),
            len,
            MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
            PAGE_READWRITE,
            &mut parameter,
            1,
        )
    } as usize;
    (at != 0).then_some(at)
}

impl Upload {
    pub(crate) fn new(len: usize) -> Option<Upload> {
        if !low() {
            return Some(Upload(Kind::Heap(vec![0; len])));
        }
        let n = len.max(1).div_ceil(BLOCK);
        let mut arenas = ARENAS.lock().unwrap_or_else(|e| e.into_inner());
        let found = arenas.iter().enumerate().find_map(|(a, arena)| Some((a, gap(&arena.taken, n)?)));
        let (a, first) = match found {
            Some(place) => place,
            None => {
                let blocks = n.max(ARENA / BLOCK);
                let Some(at) = reserve(blocks * BLOCK) else {
                    // the caller answers null and the title's structure builder ends the run on it
                    // ("Failed to allocate upload buffer"): what Windows said goes in the log first
                    // (1455: the PC's memory and page file are used up; 8: no free range left)
                    let error = last_error();
                    tracing::error!(
                        bytes = blocks * BLOCK,
                        error,
                        arenas = arenas.len(),
                        "no memory for lists' uploads where shaders reach it by address (between 4 GiB and 128 GiB)"
                    );
                    if heap_fallback() {
                        drop(arenas);
                        static TOLD: std::sync::Once = std::sync::Once::new();
                        TOLD.call_once(|| {
                            tracing::warn!(bytes = len, "an upload from the process heap instead (VICTORY_UPLOAD_HEAP_FALLBACK): ray tracing may miss some of it")
                        });
                        return Some(Upload(Kind::Heap(vec![0; len])));
                    }
                    return None;
                };
                crate::shadow::register(at, at as u64, (blocks * BLOCK) as u64);
                tracing::info!(at = format_args!("{at:#x}"), bytes = blocks * BLOCK, "memory for lists' uploads, where shaders reach it by address");
                arenas.push(Arena { at, taken: vec![false; blocks] });
                (arenas.len() - 1, 0)
            }
        };
        let arena = &mut arenas[a];
        arena.taken[first..first + n].fill(true);
        let at = arena.at + first * BLOCK;
        // SAFETY: the blocks are the arena's and nobody else's now.
        unsafe { std::ptr::write_bytes(at as *mut u8, 0, len) };
        Some(Upload(Kind::Low(at, len)))
    }

    pub(crate) fn start(&mut self) -> *mut u8 {
        match &mut self.0 {
            Kind::Low(at, _) => *at as *mut u8,
            Kind::Heap(block) => block.as_mut_ptr(),
        }
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        let Kind::Low(at, len) = self.0 else { return };
        let mut arenas = ARENAS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(arena) = arenas.iter_mut().find(|a| (a.at..a.at + a.taken.len() * BLOCK).contains(&at)) {
            let first = (at - arena.at) / BLOCK;
            arena.taken[first..first + len.max(1).div_ceil(BLOCK)].fill(false);
        }
    }
}

/// The block handed out that holds `address`: its start and bytes (whole
/// [`BLOCK`]s).
pub(crate) fn block(address: usize) -> Option<(usize, usize)> {
    let arenas = ARENAS.lock().unwrap_or_else(|e| e.into_inner());
    let arena = arenas.iter().find(|a| (a.at..a.at + a.taken.len() * BLOCK).contains(&address))?;
    let first = (address - arena.at) / BLOCK;
    let n = arena.taken[first..].iter().take_while(|t| **t).count();
    (n > 0).then_some((arena.at + first * BLOCK, n * BLOCK))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_lie_below_40_bits_and_are_used_again_zeroed() {
        let mut a = Upload::new(100).unwrap();
        let mut b = Upload::new(BLOCK + 1).unwrap();
        let (pa, pb) = (a.start(), b.start());
        assert!((pa as usize) >= 1 << 32 && (pb as usize) + 2 * BLOCK <= 1 << 40);
        assert!((pa as usize).is_multiple_of(BLOCK) && pa != pb);
        // SAFETY: 100 bytes were handed out.
        unsafe { pa.write_bytes(0xab, 100) };
        drop(a);
        // The lowest free place (another test may have taken it meanwhile;
        // zeroed either way).
        let mut c = Upload::new(100).unwrap();
        // SAFETY: as above.
        assert!(unsafe { std::slice::from_raw_parts(c.start(), 100) }.iter().all(|&x| x == 0));
        // More than an arena.
        let mut d = Upload::new(ARENA + 1).unwrap();
        // SAFETY: the bytes were handed out.
        unsafe { d.start().add(ARENA).write(1) };
        drop(b);
    }

    #[test]
    fn wide_tries_above_the_reach_first_and_16_9_is_unchanged() {
        assert_eq!(out_of_reach_order(false), [(1 << 32, 1 << 37), (1 << 37, 1 << 40)]);
        assert_eq!(out_of_reach_order(true), [(1 << 37, 1 << 40), (1 << 32, 1 << 37)]);
    }

    #[test]
    fn a_gap_is_blocks_side_by_side() {
        assert_eq!(gap(&[true, false, true, false, false, true], 1), Some(1));
        assert_eq!(gap(&[true, false, true, false, false, true], 2), Some(3));
        assert_eq!(gap(&[true, false, true, false, false, true], 3), None);
    }
}
