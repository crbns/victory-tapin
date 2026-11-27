//! Refresh copies streamed past the caches (`VICTORY_REFRESH_FAST=1`; off by
//! default: every copy as before).
//!
//! A refresh reads title memory into a host copy's CPU side (`Shadow::copy`)
//! or into upload memory (`Batch::fill`), and nothing on the CPU reads that
//! destination after: the card does, over the bus. A plain copy
//! (`crate::safecopy::copy`, one `rep movsb`) reads every destination line
//! into the cache before it writes it (a read for ownership) and leaves it
//! dirty there, so each byte moves three times through memory, and the
//! card's read of the line has to snoop it out of a core's cache. The copy
//! here loads 32 bytes at a time and stores them with non-temporal stores
//! (`vmovntdq`), which go to memory whole lines at a time and read nothing
//! of the destination; into write-combined memory (upload heaps) that is the
//! store it was made for. A fault in it (title memory unmapped by the title
//! meanwhile) leaves it through its failing exit, as `safecopy`'s copies do
//! (the vectored handler of `crate::watch` asks [`failing_exit`]).
//!
//! The switch also makes the copies and the refreshes counted, for a line a
//! second ([`line`]): what the copy kernel moved and how fast, and where the
//! rest of a refresh's time goes (the write watch and the guards, landed
//! pages compared, the rest). Measured beside the game (`stream_costs`, an
//! ignored test) the kernel is not the refreshes' bound; the line is there to
//! say what is.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

std::arch::global_asm!(
    ".globl victory_stream_copy",
    ".globl victory_stream_copy_at",
    ".globl victory_stream_copy_after",
    ".globl victory_stream_copy_failed",
    // rcx destination, rdx source, r8 bytes (256 or more); eax: whether all
    // were copied. A leaf that leaves the stack alone, rsi and rdi kept in
    // volatile registers (as `victory_safe_copy` does), ymm0-ymm3 only (the
    // others' low halves are the caller's).
    "victory_stream_copy:",
    "mov r10, rsi",
    "mov r11, rdi",
    "mov rdi, rcx",
    "mov rsi, rdx",
    "mov rcx, r8",
    "victory_stream_copy_at:",
    // The head: 32 bytes stored plainly, and on from the first destination
    // byte on a 32-byte line (the bytes between are stored again, the same).
    "mov rax, rdi",
    "neg rax",
    "and rax, 31",
    "jz 2f",
    "vmovdqu ymm0, ymmword ptr [rsi]",
    "vmovdqu ymmword ptr [rdi], ymm0",
    "add rsi, rax",
    "add rdi, rax",
    "sub rcx, rax",
    "2:",
    // 128 bytes a turn, streamed.
    "mov rax, rcx",
    "shr rax, 7",
    "jz 4f",
    "3:",
    "vmovdqu ymm0, ymmword ptr [rsi]",
    "vmovdqu ymm1, ymmword ptr [rsi + 32]",
    "vmovdqu ymm2, ymmword ptr [rsi + 64]",
    "vmovdqu ymm3, ymmword ptr [rsi + 96]",
    "vmovntdq ymmword ptr [rdi], ymm0",
    "vmovntdq ymmword ptr [rdi + 32], ymm1",
    "vmovntdq ymmword ptr [rdi + 64], ymm2",
    "vmovntdq ymmword ptr [rdi + 96], ymm3",
    "add rsi, 128",
    "add rdi, 128",
    "dec rax",
    "jnz 3b",
    "4:",
    // The tail, under 128 bytes: plainly.
    "and rcx, 127",
    "rep movsb",
    "victory_stream_copy_after:",
    "sfence",
    "vzeroupper",
    "mov eax, 1",
    "mov rsi, r10",
    "mov rdi, r11",
    "ret",
    "victory_stream_copy_failed:",
    "sfence",
    "vzeroupper",
    "xor eax, eax",
    "mov rsi, r10",
    "mov rdi, r11",
    "ret",
);

unsafe extern "system" {
    fn victory_stream_copy(dst: *mut u8, src: *const u8, len: usize) -> u32;
    fn victory_stream_copy_at();
    fn victory_stream_copy_after();
    fn victory_stream_copy_failed();
}

/// Below this many bytes a copy is `safecopy`'s: the fence and the head cost
/// more than the stores save (`stream_costs`).
pub(crate) const STREAM_MIN: usize = 2048;

/// Whether `VICTORY_REFRESH_FAST=1` (and the processor has AVX2).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let asked = std::env::var_os("VICTORY_REFRESH_FAST").is_some_and(|v| v == "1");
        // (Unasked, nothing is looked at: `safecopy::on` installs the fault
        // handler, which the switch off must not do at another time.)
        let can = asked && std::arch::is_x86_feature_detected!("avx2") && crate::safecopy::on();
        if asked {
            tracing::info!(
                streamed = can,
                "refresh copies stream past the caches (VICTORY_REFRESH_FAST=1){}",
                if can { "" } else { ": not on this processor, or VICTORY_SAFE_COPY=0" }
            );
        }
        asked && can
    })
}

/// Copies `len` bytes with stores that pass the caches (short copies as
/// `crate::safecopy::copy`). False if a page of the source cannot be read
/// or one of the destination cannot be written; then some of the bytes may
/// have been copied.
///
/// # Safety
/// As `crate::safecopy::copy`'s; besides, nothing but this copy writes the
/// destination meanwhile (its first line may be stored twice), and the
/// processor has AVX2 ([`on`] says so).
pub(crate) unsafe fn copy(dst: *mut u8, src: *const u8, len: usize) -> bool {
    if len < STREAM_MIN.max(256) {
        // SAFETY: the caller's.
        return unsafe { crate::safecopy::copy(dst, src, len) };
    }
    // SAFETY: a fault on either side leaves through the failing exit; the
    // rest is the caller's.
    unsafe { victory_stream_copy(dst, src, len) != 0 }
}

/// For the fault handler: where a fault at instruction `at` is to go on, if
/// it is this copy's.
pub(crate) fn failing_exit(at: usize) -> Option<usize> {
    let (from, to) = (victory_stream_copy_at as *const () as usize, victory_stream_copy_after as *const () as usize);
    (from..to).contains(&at).then_some(victory_stream_copy_failed as *const () as usize)
}

/// What is counted, since the last line ([`line`]).
#[derive(Clone, Copy)]
pub(crate) enum C {
    /// Bytes the stream copy moved, its calls, its nanoseconds (all threads).
    StreamBytes,
    StreamCalls,
    StreamNs,
    /// Bytes of streamed copies read from views in the runtime's books alone
    /// (`VICTORY_SOFT_VIEWS`): copied by the runtime, not streamed.
    SoftBytes,
    /// Refreshes of host copies (`Shadow::update`'s free ranges): their
    /// count and nanoseconds on all threads, and of those the nanoseconds
    /// asking the write watch and the guards.
    Refreshes,
    RefreshNs,
    WatchNs,
    /// Pages a landing was noted in, compared ([`crate::shadow`]'s
    /// `take_landed`): bytes and nanoseconds.
    LandedBytes,
    LandedNs,
    /// Nanoseconds of the copies into host copies (`Shadow::copy`), all of
    /// them, the stream copy's included, and their bytes.
    CopyNs,
    CopyBytes,
}

const COUNTS: usize = 11;
static COUNTED: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];

/// Adds `n` to what `c` counts.
pub(crate) fn add(c: C, n: u64) {
    COUNTED[c as usize].fetch_add(n, Ordering::Relaxed);
}

/// Logs and clears the counts, per frame; nothing with the switch off.
pub(crate) fn line(frames: f64) {
    if !on() {
        return;
    }
    let c: [f64; COUNTS] = std::array::from_fn(|i| COUNTED[i].swap(0, Ordering::Relaxed) as f64);
    let frames = frames.max(1.0);
    let ms = |ns: f64| ns / 1e6 / frames;
    let mb = |b: f64| b / 1e6 / frames;
    let rate = |bytes: f64, ns: f64| if ns > 0.0 { bytes / ns } else { 0.0 };
    let [stream, calls, stream_ns, soft, refreshes, refresh_ns, watch_ns, landed, landed_ns, copy_ns, copy_bytes] = c;
    let rest = refresh_ns - watch_ns - landed_ns - copy_ns;
    tracing::info!(
        "refresh copies streamed past the caches, per frame (VICTORY_REFRESH_FAST=1): {:.1} MB in {:.0} copies, {:.2} ms in the copy kernel on all threads ({:.1} GB/s a thread), {:.1} MB more read from views in the runtime's books alone; refreshes on all threads {:.0} taking {:.2} ms: {:.2} asking the write watch and the guards, {:.2} copying into the copies ({:.1} MB, {:.1} GB/s with what goes around the kernel), {:.2} comparing pages landings were noted in ({:.1} MB), {:.2} the rest (notes, runs, locks)",
        mb(stream),
        calls / frames,
        ms(stream_ns),
        rate(stream, stream_ns),
        mb(soft),
        refreshes / frames,
        ms(refresh_ns),
        ms(watch_ns),
        ms(copy_ns),
        mb(copy_bytes),
        rate(copy_bytes, copy_ns),
        ms(landed_ns),
        mb(landed),
        ms(rest.max(0.0)),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        VirtualProtect,
    };

    struct Pages(*mut u8, usize);

    impl Pages {
        fn new(len: usize) -> Pages {
            // SAFETY: plain allocation.
            let at = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
            assert!(!at.is_null());
            Pages(at.cast(), len)
        }
        fn fill(&self, seed: usize) {
            for i in 0..self.1 {
                // SAFETY: inside the allocation.
                unsafe { self.0.add(i).write((i.wrapping_mul(31) ^ seed.wrapping_mul(7) ^ (i >> 8)) as u8) };
            }
        }
        fn bytes(&self) -> &[u8] {
            // SAFETY: the allocation, committed.
            unsafe { std::slice::from_raw_parts(self.0, self.1) }
        }
    }

    impl Drop for Pages {
        fn drop(&mut self) {
            // SAFETY: our allocation.
            unsafe { VirtualFree(self.0.cast(), 0, MEM_RELEASE) };
        }
    }

    fn avx2() -> bool {
        std::arch::is_x86_feature_detected!("avx2") && crate::safecopy::on()
    }

    /// Every length about the kernel's steps (head, turns of 128, tail) at
    /// every alignment of both sides: the bytes arrive, and no byte beside
    /// the destination is touched.
    #[test]
    fn streams_every_length_and_alignment() {
        if !avx2() {
            return;
        }
        let (a, b) = (Pages::new(1 << 18), Pages::new(1 << 18));
        a.fill(1);
        let mut lengths: Vec<usize> = vec![0, 1, 31, 32, 127, 128, 255, 256, 257, 383, 384, 385, 511, 512, 513];
        lengths.extend([STREAM_MIN - 1, STREAM_MIN, STREAM_MIN + 1, 4095, 4096, 4097, 65_535, 65_536, 65_537, 100_003]);
        for len in lengths {
            for da in [0usize, 1, 7, 16, 31, 32, 33, 63] {
                for sa in [0usize, 1, 3, 31, 32, 61] {
                    // SAFETY: inside the two allocations.
                    unsafe {
                        std::ptr::write_bytes(b.0, 0xEE, 1 << 12);
                        std::ptr::write_bytes(b.0.add(da + len), 0xEE, 256);
                        assert!(copy(b.0.add(da), a.0.add(sa), len), "{len} {da} {sa}");
                        assert_eq!(b.bytes()[da..da + len], a.bytes()[sa..sa + len], "{len} {da} {sa}");
                        assert!(b.bytes()[..da].iter().all(|&x| x == 0xEE), "{len} {da} {sa}: before");
                        assert!(b.bytes()[da + len..da + len + 256].iter().all(|&x| x == 0xEE), "{len} {da} {sa}: after");
                    }
                }
            }
        }
    }

    /// The kernel itself, under its floor too (lengths of 256 on up):
    /// called directly at every tail and head.
    #[test]
    fn the_kernel_copies_from_256_on() {
        if !avx2() {
            return;
        }
        let (a, b) = (Pages::new(1 << 14), Pages::new(1 << 14));
        a.fill(5);
        for len in 256..1200 {
            for (da, sa) in [(0usize, 0usize), (5, 0), (0, 9), (31, 1), (17, 17)] {
                // SAFETY: inside the two allocations.
                unsafe {
                    std::ptr::write_bytes(b.0, 0, b.1);
                    assert!(victory_stream_copy(b.0.add(da), a.0.add(sa), len) != 0);
                }
                assert_eq!(b.bytes()[da..da + len], a.bytes()[sa..sa + len], "{len} {da} {sa}");
                assert!(b.bytes()[..da].iter().chain(&b.bytes()[da + len..]).all(|&x| x == 0), "{len} {da} {sa}");
            }
        }
    }

    /// A source or destination page that is not there fails the copy, at
    /// any place in it, and the process goes on; what lies before the page
    /// is copied.
    #[test]
    fn faults_are_failures() {
        if !avx2() {
            return;
        }
        let (a, b) = (Pages::new(8 << 12), Pages::new(8 << 12));
        a.fill(9);
        let mut old = 0;
        // SAFETY: pages of our allocations.
        unsafe {
            assert!(copy(b.0, a.0, a.1));
            VirtualProtect(a.0.add(3 << 12).cast(), 4096, PAGE_NOACCESS, &mut old);
            assert!(!copy(b.0, a.0, a.1));
            // Up to the page: copied.
            std::ptr::write_bytes(b.0, 0, b.1);
            assert!(!copy(b.0, a.0, 4 << 12));
            assert_eq!(b.bytes()[..(3 << 12) - 128], a.bytes()[..(3 << 12) - 128]);
            assert!(copy(b.0, a.0, 3 << 12));
            assert!(!copy(b.0, a.0.add((3 << 12) - 100), 4096));
            VirtualProtect(a.0.add(3 << 12).cast(), 4096, PAGE_READWRITE, &mut old);
            VirtualFree(a.0.add(6 << 12).cast(), 4096, MEM_DECOMMIT);
            assert!(!copy(b.0, a.0, a.1));
            assert!(!copy(b.0, a.0.add(5 << 12), 8192));
            // The destination.
            VirtualFree(b.0.add(2 << 12).cast(), 4096, MEM_DECOMMIT);
            assert!(!copy(b.0, a.0, 4 << 12));
            VirtualAlloc(b.0.add(2 << 12).cast(), 4096, MEM_COMMIT, PAGE_READWRITE);
            assert!(copy(b.0, a.0, 4 << 12));
        }
        // Many faults, on several threads at once.
        let at = a.0 as usize;
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(move || {
                    let to = Pages::new(1 << 14);
                    for _ in 0..300 {
                        // SAFETY: a decommitted page beyond committed ones, and our own buffer.
                        assert!(!unsafe { copy(to.0, (at + (4 << 12)) as *const u8, 3 << 12) });
                    }
                });
            }
        });
    }

    /// What the copies cost (ignored: a measurement, `cargo test --release
    /// -p victory-gpu --lib -- --ignored --nocapture fastcopy::tests::stream_costs`):
    /// title-like memory (fresh pages, out of the caches) into plain memory
    /// and into what refreshes write (a buffer in the PC's memory that the
    /// card reads, write-back, `Host::shared_buffer`; and upload memory,
    /// write-combined, when a device is there), in pieces of the sizes
    /// refreshes copy, by `rep movsb` (`safecopy`, what refreshes use now),
    /// the kernel's `ReadProcessMemory` (before `safecopy`) and the stream
    /// copy. Then the same with six threads at once, as a flush spreads its
    /// refreshes, and the cost of guarding a 64 KiB block of view memory
    /// again (`VirtualProtect`), which refreshes of guarded memory pay for
    /// every block written.
    #[test]
    #[ignore]
    fn stream_costs() {
        use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        assert!(avx2());
        const N: usize = 256 << 20;
        let from = Pages::new(N);
        from.fill(3);
        let plain = Pages::new(N);
        plain.fill(4);
        let host = crate::host::host();
        let shared = host.and_then(|h| h.shared_buffer(N as u64));
        let upload = host.and_then(|h| h.upload_buffer(N as u64));
        let mut targets: Vec<(&str, usize)> = vec![("plain memory", plain.0 as usize)];
        if let Some((_, at)) = &shared {
            targets.push(("a buffer the card reads (write-back)", *at as usize));
        }
        if let Some((_, at)) = &upload {
            targets.push(("upload memory (write-combined)", *at as usize));
        }
        if host.is_none() {
            println!("no device: plain memory only");
        }
        type Kernel = fn(usize, usize, usize) -> bool;
        let kernels: [(&str, Kernel); 3] = [
            ("rep movsb", |d, s, n| unsafe { crate::safecopy::copy(d as *mut u8, s as *const u8, n) }),
            ("kernel RPM", |d, s, n| unsafe {
                let mut done = 0;
                ReadProcessMemory(GetCurrentProcess(), s as *const _, d as *mut _, n, &mut done) != 0
            }),
            ("stream", |d, s, n| unsafe { copy(d as *mut u8, s as *const u8, n) }),
        ];
        // Pieces scattered over the 256 MiB, 64 MiB a pass: out of the caches.
        let pass = |piece: usize, to: usize, kernel: Kernel, threads: usize| -> f64 {
            let count = (64 << 20) / piece;
            let slots = N / piece;
            let mut best = f64::MAX;
            for round in 0..4 {
                let t = std::time::Instant::now();
                std::thread::scope(|s| {
                    for k in 0..threads {
                        let (from, to) = (from.0 as usize, to);
                        s.spawn(move || {
                            for i in (k..count).step_by(threads) {
                                let o = ((i + round * 977) * 7919 % slots) * piece;
                                assert!(kernel(to + o, from + o, piece));
                            }
                        });
                    }
                });
                best = best.min(t.elapsed().as_secs_f64());
            }
            (64 << 20) as f64 / best / 1e9
        };
        for &(what, to) in &targets {
            for threads in [1usize, 6] {
                for piece in [4usize << 10, 64 << 10, 1 << 20] {
                    let rates: Vec<String> = kernels
                        .iter()
                        .map(|&(name, kernel)| format!("{name} {:.1}", pass(piece, to, kernel, threads)))
                        .collect();
                    println!("{piece:>8} bytes into {what}, {threads} thread(s), GB/s: {}", rates.join(", "));
                }
            }
        }
        // Guarding again: a section's view, made read-only a block at a time
        // after a write opened it, as `crate::watch::protect_here` does.
        guard_costs();
    }

    /// The cost of a `VirtualProtect` of a 64 KiB block of a view, read-only
    /// after it was written, alone and with 12 threads of the process busy
    /// on other cores (the title has dozens).
    fn guard_costs() {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, PAGE_READONLY, UnmapViewOfFile};
        const BLOCKS: usize = 512;
        const BLOCK: usize = 64 << 10;
        // SAFETY: a section of our own, its view, and its protection.
        unsafe {
            let section = CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, (BLOCKS * BLOCK) as u32, std::ptr::null());
            assert!(!section.is_null());
            let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, BLOCKS * BLOCK).Value as *mut u8;
            assert!(!view.is_null());
            let stop = std::sync::atomic::AtomicBool::new(false);
            for busy in [0usize, 12] {
                std::thread::scope(|s| {
                    for _ in 0..busy {
                        s.spawn(|| {
                            let mut x = 0u64;
                            while !stop.load(Ordering::Relaxed) {
                                x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                                std::hint::black_box(x);
                            }
                        });
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    let mut ns = 0u128;
                    let mut old = 0;
                    for round in 0..4 {
                        for b in 0..BLOCKS {
                            let at = view.add(b * BLOCK);
                            VirtualProtect(at.cast(), BLOCK, PAGE_READWRITE, &mut old);
                            // Written: as the title's write the guard caught.
                            at.write_volatile(round as u8);
                            let t = std::time::Instant::now();
                            VirtualProtect(at.cast(), BLOCK, PAGE_READONLY, &mut old);
                            ns += t.elapsed().as_nanos();
                        }
                    }
                    let us = ns as f64 / 1e3 / (4 * BLOCKS) as f64;
                    println!(
                        "guarding a written 64 KiB block of a view again: {us:.1} us ({:.3} ms per MB guarded), {busy} other threads busy",
                        us * 16.0 / 1e3
                    );
                    stop.store(true, Ordering::Relaxed);
                });
                stop.store(false, Ordering::Relaxed);
            }
            UnmapViewOfFile(windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS { Value: view.cast() });
            windows_sys::Win32::Foundation::CloseHandle(section);
        }
    }
}
