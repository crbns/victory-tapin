//! Buffers of 64 KiB made ahead of the title's need for them (Kemerd 2be0a9f6,
//! trustno1's `ahead.rs`, ported; GPL-3.0).
//!
//! Every title buffer gets a host copy rounded up to 64 KiB, and with
//! `VICTORY_CARD_BUFFERS_MIN_KB=64` a second one in the card's memory. Making
//! one pair takes about 0.8 ms (two committed resources, each waited for until
//! its memory is there), and the title asks for thousands in the frame a scene
//! starts in: the first frame with a 3D scene of a new game made 3,450 of them
//! and stood for 2.8 s of its 4 s over them alone (Kemerd run full1,
//! 2026-11-27, RTX 4070 SUPER + 7800X3D), and while a scene streams in about a
//! thousand a second are made by the threads a frame waits for.
//!
//! A thread of low priority makes them while the title shows its logos and
//! keeps some in store afterwards (`VICTORY_BUFFERS_AHEAD=<n>`: that many at
//! first, at most 1024 kept afterwards; 0, the default here: none, every
//! buffer is made when it is asked for, as before; Kemerd's default is 4096).
//! Of those on the card, at most `VICTORY_BUFFERS_AHEAD_CARD=<n>` (the same
//! number unless given; 0: none on the card): on an 8 GB card 4096 of them
//! are 256 MB, which sit unused if the title wants fewer. A buffer taken from
//! here is what [`crate::host::Host::shared_buffer`] or
//! [`crate::host::Host::uav_buffer`] would have made then: new, zeroed, its
//! memory there.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

/// The size of the buffers made ahead: what a title buffer of up to 64 KiB
/// is rounded to.
pub(crate) const SIZE: u64 = 1 << 16;

/// Kept in store once the first lot is made.
const KEPT: usize = 1024;

/// A buffer the CPU maps, and where.
struct Shared(ID3D12Resource, usize);

// SAFETY: D3D12 objects are free-threaded; the address is of the buffer's
// own mapping, which lives as long as it does.
unsafe impl Send for Shared {}

struct Card(ID3D12Resource);

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Card {}

static SHARED: Mutex<Vec<Shared>> = Mutex::new(Vec::new());
static CARD: Mutex<Vec<Card>> = Mutex::new(Vec::new());
/// Whether the title's buffers get a side in the card's memory (seen by
/// `crate::shadow`).
static CARD_WANTED: AtomicBool = AtomicBool::new(false);
/// Taken from the store: buffers the CPU maps, buffers on the card.
static TAKEN: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];

fn first() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("VICTORY_BUFFERS_AHEAD").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0).min(16384)
    })
}

/// The most made ahead on the card ([`first`] unless
/// `VICTORY_BUFFERS_AHEAD_CARD` says less).
fn first_card() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("VICTORY_BUFFERS_AHEAD_CARD")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map_or(first(), |n| n.min(first()))
    })
}

/// Starts the thread that makes the buffers, once. Called when the first
/// title buffer of any size gets a copy in the card's memory ([`want_card`]),
/// which is in a run's first second: the store is full long before the first
/// frame with a scene. Not at the first buffer of ours of any kind: the tools
/// make such buffers too.
pub(crate) fn start() {
    if first() == 0 {
        return;
    }
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        if std::thread::Builder::new().name("victory-ahead".into()).spawn(fill).is_err() {
            tracing::warn!("no thread for the buffers made ahead: each is made when it is asked for");
        }
    });
}

/// Says that the title's buffers get a side in the card's memory, so such
/// buffers are made ahead from now on.
pub(crate) fn want_card() {
    if first() == 0 {
        return;
    }
    CARD_WANTED.store(true, Ordering::Relaxed);
    start();
}

/// A buffer of [`SIZE`] the CPU maps, if one is in store.
pub(crate) fn shared() -> Option<(ID3D12Resource, *mut u8)> {
    if first() == 0 {
        return None;
    }
    let made = SHARED.lock().unwrap_or_else(|e| e.into_inner()).pop()?;
    TAKEN[0].fetch_add(1, Ordering::Relaxed);
    Some((made.0, made.1 as *mut u8))
}

/// A buffer of [`SIZE`] in the card's memory, if one is in store.
pub(crate) fn card() -> Option<ID3D12Resource> {
    if first() == 0 {
        return None;
    }
    CARD_WANTED.store(true, Ordering::Relaxed);
    let made = CARD.lock().unwrap_or_else(|e| e.into_inner()).pop()?;
    TAKEN[1].fetch_add(1, Ordering::Relaxed);
    Some(made.0)
}

fn fill() {
    {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
        // SAFETY: this thread's own priority.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    }
    // (The first buffer may be asked for while the host is still being set up.)
    let mut waited = 0;
    let host = loop {
        if let Some(host) = crate::host::host() {
            break host;
        }
        waited += 1;
        if waited > 1200 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let began = std::time::Instant::now();
    let (mut want, mut want_card) = (first(), first_card());
    let mut said = false;
    loop {
        let shared = SHARED.lock().unwrap_or_else(|e| e.into_inner()).len();
        let card = CARD.lock().unwrap_or_else(|e| e.into_inner()).len();
        let card_wanted = CARD_WANTED.load(Ordering::Relaxed);
        // On the card only while it has room to spare: a store there must
        // not take what textures need (seven tenths of the budget).
        let card_room = card_wanted
            && want_card > 0
            && host.video_memory().is_none_or(|[budget, used, ..]| used + SIZE <= budget / 100 * 70);
        let (more_shared, more_card) = (shared < want, card < want_card && card_room);
        if !more_shared && !more_card {
            if !said && shared >= want && (card >= want_card || !card_room) && card_wanted {
                said = true;
                tracing::info!(
                    "buffers of 64 KiB made ahead (VICTORY_BUFFERS_AHEAD={}, _CARD={}): {} the CPU maps, {} on the card, in store \
                     {:.1} s after the first title buffer got its copy on the card; taken meanwhile {} and {}; from now on {} and {} are kept",
                    first(),
                    first_card(),
                    shared,
                    card,
                    began.elapsed().as_secs_f64(),
                    TAKEN[0].load(Ordering::Relaxed),
                    TAKEN[1].load(Ordering::Relaxed),
                    first().min(KEPT),
                    first_card().min(KEPT)
                );
                (want, want_card) = (first().min(KEPT), first_card().min(KEPT));
            }
            std::thread::sleep(std::time::Duration::from_millis(if said { 20 } else { 50 }));
            continue;
        }
        let mut made = false;
        if more_shared && let Some((buffer, data)) = host.shared_buffer_now(SIZE) {
            crate::vram::resource(&buffer, crate::vram::Kind::BuffersAhead, 0);
            SHARED.lock().unwrap_or_else(|e| e.into_inner()).push(Shared(buffer, data as usize));
            made = true;
        }
        if more_card && let Some(buffer) = host.uav_buffer(SIZE) {
            crate::vram::resource(&buffer, crate::vram::Kind::BuffersAhead, 0);
            CARD.lock().unwrap_or_else(|e| e.into_inner()).push(Card(buffer));
            made = true;
        }
        if !made {
            // None could be made now: not asked again at once.
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}
