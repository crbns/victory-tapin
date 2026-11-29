//! The texture stats line (`VICTORY_TEXTURE_STATS=1`; off by default):
//! every five seconds, with the other texture lines, where the card's memory
//! is by kind, what lies in the PC's memory the card reads, and how the
//! queue of textures picked by index serves: its length and age, upload
//! rates, the frames from a slot's write to its first upload, the slots
//! showing another texture or the neutral one, the host copies let go and
//! made again, and the copies made smaller for want of room
//! (`VICTORY_TEXTURE_PRESSURE_SKIP`).
//!
//! Release builds have no memory census (`copystat` is a diagnostics
//! module): run 20261127-234842 said 6.9 GB of the card were in use and
//! nothing said by what. Everything here is read from counters that are
//! kept anyway; the line costs a few locks every five seconds.

use std::sync::atomic::Ordering::Relaxed;

/// Whether the line is printed.
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_STATS").is_some_and(|v| v == "1"))
}

/// The counters whose change since the last line is printed: textures
/// uploaded by the pass and their bytes; host copies let go and their
/// bytes, made again and their bytes, made in all; slots kept showing
/// another texture, given the neutral one; copies made smaller, their
/// bytes, the bytes they would have had, let go to be made whole, slots
/// made with the card full and held back all the same, slots made due to be
/// made whole; the first-upload buckets (7).
const COUNTERS: usize = 23;

fn counters() -> [u64; COUNTERS] {
    let kinds = |i: usize| crate::resource::KINDS[i].load(Relaxed);
    let press = |i: usize| crate::resource::PRESSURE[i].load(Relaxed);
    let [kept, neutral] = crate::descriptor::host::kept_and_neutral();
    let mut c = [
        crate::draw::HEAP_TEXTURES.load(Relaxed),
        crate::draw::HEAP_TEXTURE_BYTES.load(Relaxed),
        kinds(2),
        kinds(3),
        kinds(4),
        kinds(5),
        kinds(6),
        kept,
        neutral,
        press(crate::resource::P_MADE),
        press(crate::resource::P_MADE_BYTES),
        press(crate::resource::P_WHOLE_BYTES),
        press(crate::resource::P_REGROWN),
        press(crate::resource::P_ADMITTED),
        press(crate::resource::P_REFUSED),
        crate::draw::HEAP_TEXTURES_REGROWN.load(Relaxed),
        0,
        0,
        0,
        0,
        0,
        0,
        0,
    ];
    for (i, bucket) in crate::descriptor::host::FIRST_SHOWN.iter().enumerate() {
        c[16 + i] = bucket.load(Relaxed);
    }
    c
}

/// The counters at the last line and when (ms).
static BEFORE: std::sync::Mutex<Option<(u64, [u64; COUNTERS])>> = std::sync::Mutex::new(None);

/// `now - before`, each.
fn since(now: &[u64; COUNTERS], before: &[u64; COUNTERS]) -> [u64; COUNTERS] {
    std::array::from_fn(|i| now[i].saturating_sub(before[i]))
}

/// What of the card's use (`used`) the kinds named account for, and the
/// rest: none of these is counted twice (the free part of the texture
/// blocks is the blocks less what textures in them hold; textures not in a
/// block are counted with their kind alone).
fn rest_of(used: u64, named: &[u64]) -> u64 {
    used.saturating_sub(named.iter().sum())
}

/// Prints the line (`video`: the card's budget and use, then the PC's
/// shared memory's, as `Host::video_memory`).
pub(crate) fn line(video: Option<[u64; 4]>) {
    if !on() {
        return;
    }
    let mb = |b: u64| b >> 20;
    let [budget, used, shared_budget, shared_used] = video.unwrap_or_default();
    let filled = [0, 1].map(|i| crate::resource::KINDS[i].load(Relaxed));
    let host = [0, 1].map(|i| crate::resource::HOST_TEXTURES[i].load(Relaxed));
    let others = [host[0].saturating_sub(filled[0]), host[1].saturating_sub(filled[1])];
    let tiles = crate::tiles::given_total();
    let [blocks, staging_blocks] = crate::pool::blocks_bytes();
    let free = crate::pool::texture_room();
    let card_copies = crate::shadow::live_span_bytes();
    // (Made since the start, not alive: `crate::host::MADE` is never
    // counted down. Run 20261128-022832 printed these 1,440 MB as if they
    // were the card's now, and took them off "the rest". The mapped copies
    // of write-combined title buffers alive are counted with the card
    // copies, `crate::shadow::wc_bar_live`.)
    let mapped = [4, 5].map(|i| crate::host::MADE[i].load(Relaxed));
    let wc = crate::shadow::wc_bar_live();
    let cuts = crate::pool::POOL_CUTS.each_ref().map(|c| c.load(Relaxed));
    // Alive, with the VRAM snapshot's ledger on (`VICTORY_VRAM_SNAPSHOT`):
    // card buffers of ours that are no card copy of title memory.
    let ours = crate::vram::live_bytes(&[
        crate::vram::Kind::CardBuffer,
        crate::vram::Kind::MappedCardBuffer,
        crate::vram::Kind::Indirect,
        crate::vram::Kind::Ambient,
        crate::vram::Kind::BuffersAhead,
        crate::vram::Kind::CardCopyHashes,
        crate::vram::Kind::ViewMap,
        crate::vram::Kind::DescriptorHeap,
    ])
    .map_or(String::new(), |[n, b]| format!("; alive now (VICTORY_VRAM_SNAPSHOT): {} MB in {n}", mb(b)));
    let [copies, copied] = crate::shadow::live_copies();
    let staging = crate::texture::live_staging_bytes();
    let rest = rest_of(used, &[filled[1], others[1], tiles, free, card_copies]);
    let [queued, due, away, partly, oldest, again] = crate::draw::HEAP_TEXTURES_QUEUE.each_ref().map(|q| q.load(Relaxed));
    let alive = [crate::resource::P_ALIVE, crate::resource::P_ALIVE_BYTES].map(|i| crate::resource::PRESSURE[i].load(Relaxed));
    let waiting = crate::resource::pressured_waiting();
    let now_ms = crate::host::now_ms();
    let now = counters();
    let (ms, d) = {
        let mut before = BEFORE.lock().unwrap_or_else(|e| e.into_inner());
        let (at, then) = before.unwrap_or((0, [0; COUNTERS]));
        *before = Some((now_ms, now));
        (now_ms.saturating_sub(at).max(1), since(&now, &then))
    };
    let per_s = |v: u64| v as f64 * 1000.0 / ms as f64;
    let first: Vec<String> = d[16..23].iter().map(u64::to_string).collect();
    tracing::info!(
        "texture stats (VICTORY_TEXTURE_STATS) over {:.1} s: the card {} MB in use of {} MB: textures the title fills {} MB ({}), \
         host textures the host writes (targets, depth, unordered) {} MB ({}), tiles {} MB, texture blocks {} MB of which {} MB \
         free, card copies of title buffers {} MB (of them write-combined ones mapped on the card {} MB in {} buffers; {} not mapped \
         for VICTORY_WC_BAR_MB ({} MB), {} of those in the PC's memory alone), the rest {} MB (lists, descriptor heaps, pipelines, \
         ray structures, the swap chain, card buffers of ours and what is not counted; card buffers made since the start, alive or \
         not: {} MB in {}{ours}); textures made on their own for VICTORY_POOL_MAX_KB {} ({} MB); the PC's memory shared with the card \
         {} MB in use of {} MB: host copies of title buffers {} ({} MB of title memory, each with a side there), staging {} MB, \
         blocks of staging {} MB; the queue: {queued} slots, {due} due, the oldest due written {oldest} frames ago, {away} \
         waiting for their memory, {partly} uploaded in part, {again} waiting for a look again; uploads {:.0} a second {:.1} MB/s; \
         slots first uploaded after their write by frames (<=1, <=4, <=16, <=64, <=256, <=1024, more): {}; slots that kept \
         showing another texture {:.0} a second (VICTORY_KEEP_SHOWN), given the neutral one {:.0} a second; host copies let go \
         {:.0} a second ({:.1} MB/s), made again {:.0} a second ({:.1} MB/s), made {:.0} a second; made smaller for want of room \
         (VICTORY_TEXTURE_PRESSURE_SKIP={}): {} ({} MB, whole {} MB), {} alive ({} MB), {} waiting to be made whole, {} let go to \
         be made whole ({} slots made due), slots made with the card full {} and held back all the same {}",
        ms as f64 / 1000.0,
        mb(used),
        mb(budget),
        mb(filled[1]),
        filled[0],
        mb(others[1]),
        others[0],
        mb(tiles),
        mb(blocks),
        mb(free),
        mb(card_copies),
        mb(wc[1]),
        wc[0],
        wc[2],
        mb(wc[3]),
        wc[4],
        mb(rest),
        mb(mapped[1]),
        mapped[0],
        cuts[0],
        mb(cuts[1]),
        mb(shared_used),
        mb(shared_budget),
        copies,
        mb(copied),
        mb(staging),
        mb(staging_blocks),
        per_s(d[0]),
        per_s(d[1]) / (1u64 << 20) as f64,
        first.join("/"),
        per_s(d[7]),
        per_s(d[8]),
        per_s(d[2]),
        per_s(d[3]) / (1u64 << 20) as f64,
        per_s(d[4]),
        per_s(d[5]) / (1u64 << 20) as f64,
        per_s(d[6]),
        crate::resource::pressure_skip(),
        d[9],
        mb(d[10]),
        mb(d[11]),
        alive[0],
        mb(alive[1]),
        waiting,
        d[12],
        d[15],
        d[13],
        d[14],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rest_is_what_the_kinds_leave_and_never_below_nothing() {
        assert_eq!(rest_of(100, &[10, 20, 30]), 40);
        assert_eq!(rest_of(10, &[10, 20]), 0);
        let now = [5u64; COUNTERS];
        let mut then = [2u64; COUNTERS];
        then[3] = 9;
        let d = since(&now, &then);
        assert_eq!((d[0], d[3]), (3, 0));
    }
}
