//! Test-only: how fast the CPU reads host copies' CPU sides, plain loads
//! against streaming loads (`movntdqa`), for `crate::shadow`'s snapshots and
//! compares of copies in card memory the CPU maps (`VICTORY_WC_BAR=1`).
//!
//! A buffer of those that shaders (or the card's copies) may write has what
//! they wrote fetched back as for a copy in the PC's memory: its declared
//! ranges are snapshotted from the mapping before the submission goes to the
//! card (`take_snapshots`) and compared with it after (`find_pieces`). A
//! plain load of that mapping is uncached and crosses the bus. Run
//! 20261128-033706 (r26): 0.1 MB of snapshots a frame took 2.3 ms of the
//! submitting thread, 0.075 MB compared took 6.5 ms of the relay.
//!
//! Measured here on the RTX 3070 / Ryzen 9 3900X (2026-11-28,
//! [`tests::mapped_read_speed`]): plain copies out of the mapping 32 MB/s,
//! streaming loads 19 MB/s (slower: Zen 2 does not fill a line per streaming
//! load from this memory); the compare as `find_pieces` does it 10 MB/s.
//! So streaming loads are no fix, and are not used outside this test; the
//! fix is not to read the mapping on a thread that paces the frame
//! (`VICTORY_SNAPSHOTS_ON_SEND`), or not to read it at all.

/// Copies `len` bytes from `src` to `dst` (plain memory) with streaming
/// loads where `src` is 16-byte aligned; the ends by plain loads.
///
/// # Safety
/// As `std::ptr::copy_nonoverlapping`: both ranges valid, not overlapping.
pub(crate) unsafe fn copy_from(dst: *mut u8, src: *const u8, len: usize) {
    if std::arch::is_x86_feature_detected!("sse4.1") {
        // SAFETY: the caller's; the CPU has SSE4.1.
        unsafe { copy_sse41(dst, src, len) }
    } else {
        // SAFETY: the caller's.
        unsafe { std::ptr::copy_nonoverlapping(src, dst, len) }
    }
}

#[target_feature(enable = "sse4.1")]
unsafe fn copy_sse41(dst: *mut u8, src: *const u8, len: usize) {
    use std::arch::x86_64::{__m128i, _mm_mfence, _mm_storeu_si128, _mm_stream_load_si128};
    if len == 0 {
        return;
    }
    _mm_mfence();
    let start = src as usize;
    // The head, up to the first 16-byte boundary, and the tail after the
    // last: plainly (nothing outside the range is read).
    let head = (start.next_multiple_of(16) - start).min(len);
    // SAFETY: inside the caller's ranges.
    unsafe { std::ptr::copy_nonoverlapping(src, dst, head) };
    let mut at = head;
    // 64 bytes a turn: the four loads of a line together.
    while at + 64 <= len {
        // SAFETY: `src + at` is 16-byte aligned, the 64 bytes are inside the
        // source range; the stores are unaligned ones inside `dst`.
        unsafe {
            let p = src.add(at) as *const __m128i;
            let a = _mm_stream_load_si128(p);
            let b = _mm_stream_load_si128(p.add(1));
            let c = _mm_stream_load_si128(p.add(2));
            let d = _mm_stream_load_si128(p.add(3));
            let o = dst.add(at) as *mut __m128i;
            _mm_storeu_si128(o, a);
            _mm_storeu_si128(o.add(1), b);
            _mm_storeu_si128(o.add(2), c);
            _mm_storeu_si128(o.add(3), d);
        }
        at += 64;
    }
    while at + 16 <= len {
        // SAFETY: as above, 16 bytes.
        unsafe {
            let v = _mm_stream_load_si128(src.add(at) as *const __m128i);
            _mm_storeu_si128(dst.add(at) as *mut __m128i, v);
        }
        at += 16;
    }
    // SAFETY: the rest of the caller's ranges.
    unsafe { std::ptr::copy_nonoverlapping(src.add(at), dst.add(at), len - at) };
}

/// Whether `len` bytes at `now` (read with streaming loads, [`copy_from`])
/// equal those at `old` (plain memory).
///
/// # Safety
/// Both ranges valid for reads of `len` bytes.
pub(crate) unsafe fn equal(now: *const u8, old: *const u8, len: usize) -> bool {
    const CHUNK: usize = 4096;
    let mut buf = [0u8; CHUNK];
    let mut at = 0;
    while at < len {
        let n = CHUNK.min(len - at);
        // SAFETY: the caller's ranges; `buf` holds `n` bytes.
        unsafe { copy_from(buf.as_mut_ptr(), now.add(at), n) };
        // SAFETY: the caller's range.
        let theirs = unsafe { std::slice::from_raw_parts(old.add(at), n) };
        if buf[..n] != *theirs {
            return false;
        }
        at += n;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every length about the steps (head, lines, 16-byte loads, tail) at
    /// every alignment of both sides: the bytes arrive, and nothing beside
    /// the destination is touched.
    #[test]
    fn copies_every_length_and_alignment() {
        let src: Vec<u8> = (0..512u32).map(|i| (i * 7 + 3) as u8).collect();
        for s in 0..16 {
            for d in 0..16 {
                for len in (0..200).chain([255, 256, 257, 300]) {
                    let mut dst = vec![0xeeu8; 400];
                    // SAFETY: both ranges inside their vectors.
                    unsafe { copy_from(dst.as_mut_ptr().add(d), src.as_ptr().add(s), len) };
                    assert_eq!(&dst[d..d + len], &src[s..s + len], "s {s} d {d} len {len}");
                    assert!(dst[..d].iter().all(|&b| b == 0xee), "before: s {s} d {d} len {len}");
                    assert!(dst[d + len..].iter().all(|&b| b == 0xee), "after: s {s} d {d} len {len}");
                }
            }
        }
    }

    /// `equal` says equal for equal bytes and finds one byte changed
    /// anywhere, across its chunks.
    #[test]
    fn equal_finds_any_one_byte() {
        let a: Vec<u8> = (0..10_000u32).map(|i| (i * 13 + 1) as u8).collect();
        for off in [0usize, 1, 5, 15] {
            let len = a.len() - off;
            let b = a.clone();
            // SAFETY: both inside their vectors.
            assert!(unsafe { equal(a.as_ptr().add(off), b.as_ptr().add(off), len) });
            for at in [0, 1, 15, 16, 63, 64, 4095, 4096, 4097, len - 1] {
                let mut c = a.clone();
                c[off + at] ^= 0x40;
                // SAFETY: as above.
                assert!(!unsafe { equal(a.as_ptr().add(off), c.as_ptr().add(off), len) }, "off {off} at {at}");
                assert!(!unsafe { equal(c.as_ptr().add(off), a.as_ptr().add(off), len) }, "off {off} at {at}");
            }
        }
        // SAFETY: nothing is read.
        assert!(unsafe { equal(std::ptr::null(), std::ptr::null(), 0) });
    }

    /// Read speed of card memory the CPU maps (and of the write-back
    /// buffers copies in the PC's memory use), plain loads against
    /// streaming loads, in pieces the size of the r26 run's snapshots.
    /// Needs the card (`D3D12_HEAP_TYPE_GPU_UPLOAD`: a resizable BAR):
    /// `cargo test --release -p victory-gpu barread -- --ignored --nocapture --test-threads=1`.
    #[test]
    #[ignore]
    fn mapped_read_speed() {
        const N: usize = 16 << 20;
        let Some(host) = crate::host::host() else {
            println!("no device");
            return;
        };
        let mut sources: Vec<(&str, *mut u8)> = Vec::new();
        let mapped = host.mapped_card_buffer(N as u64, true);
        match &mapped {
            Some((_, at)) => sources.push(("card memory the CPU maps (GPU_UPLOAD, BAR)", *at)),
            None => println!("no card memory the CPU maps on this system"),
        }
        let shared = host.shared_buffer_now(N as u64);
        if let Some((_, at)) = &shared {
            sources.push(("a buffer in the PC's memory (write-back)", *at));
        }
        for &(what, at) in &sources {
            // The pattern, written the way refreshes write it.
            let pattern: Vec<u8> = (0..N as u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
            // SAFETY: the mapping holds N bytes.
            unsafe { std::ptr::copy_nonoverlapping(pattern.as_ptr(), at, N) };
            let mut out = vec![0u8; N];
            for piece in [4usize << 10, 64 << 10, 1 << 20] {
                let mut rate = |stream: bool| -> f64 {
                    let total = (4usize << 20).min(N);
                    let started = std::time::Instant::now();
                    let mut o = 0;
                    while o + piece <= total {
                        // SAFETY: inside the mapping and `out`.
                        unsafe {
                            if stream {
                                copy_from(out.as_mut_ptr().add(o), at.add(o), piece);
                            } else {
                                std::ptr::copy_nonoverlapping(at.add(o), out.as_mut_ptr().add(o), piece);
                            }
                        }
                        o += piece;
                    }
                    let mbps = o as f64 / started.elapsed().as_secs_f64() / 1e6;
                    assert_eq!(&out[..o], &pattern[..o]);
                    mbps
                };
                let plain = rate(false);
                let stream = rate(true);
                println!(
                    "{what}: pieces of {} KiB, plain loads {plain:.0} MB/s, streaming loads {stream:.0} MB/s ({:.1}x)",
                    piece >> 10,
                    stream / plain
                );
            }
            // The compare, as the relay's look does it (64 KiB pieces).
            let piece = 64 << 10;
            let total = 4usize << 20;
            let started = std::time::Instant::now();
            let mut same = 0;
            let mut o = 0;
            while o + piece <= total {
                // SAFETY: inside the mapping and the pattern.
                let now = unsafe { std::slice::from_raw_parts(at.add(o), piece) };
                same += usize::from(now == &pattern[o..o + piece]);
                o += piece;
            }
            let plain = total as f64 / started.elapsed().as_secs_f64() / 1e6;
            let started = std::time::Instant::now();
            let mut o = 0;
            while o + piece <= total {
                // SAFETY: as above.
                same += usize::from(unsafe { equal(at.add(o), pattern.as_ptr().add(o), piece) });
                o += piece;
            }
            let stream = total as f64 / started.elapsed().as_secs_f64() / 1e6;
            assert_eq!(same, 2 * total / piece);
            println!("{what}: compare of 64 KiB pieces, plain {plain:.0} MB/s, streaming {stream:.0} MB/s ({:.1}x)", stream / plain);
        }
    }
}
