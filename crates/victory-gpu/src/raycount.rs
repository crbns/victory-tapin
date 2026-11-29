//! What the title's ray-tracing node tests find on the PC (`VICTORY_RAY_COUNT=1`; off by
//! default, in any build). A log-only diagnostic.
//!
//! The layer does not run the title's structure builder, but it does translate the node test
//! (`image_bvh*_intersect_ray`, `victory_shader`'s `intersect.rs`), so each ray walks whatever
//! memory is at the structure's address. With the switch on, every translated node test also
//! counts, per wave, the lanes that ran it and of them those that hit something (a box child or
//! the triangle), those whose node lay in a page of title memory the host has no copy of
//! (read as zeros: "unmapped"), those that read a node of zeros, and those that read one that
//! does not decode ("odd"); the counts go into this buffer (in the PC's memory, as the fault
//! notes of title memory by address do), in a record per program by its container's hash
//! (`victory_shader::emit::ray_count_slot`). The CPU reads it once a second without waiting for
//! anything (the counts wrap at 2^32 per record and dword; a second's difference is taken) and
//! logs a line every five seconds and one for the whole run when the title ends:
//!
//! `ray count (5.0 s, 300 frames): calls N (n a frame), hit H (x%), miss M (x%), unmapped U
//! (x%), zero-filled Z (x%), odd O (x%); top programs: <hash> C calls (n a frame) hit x%
//! unmapped x% zero x% odd x%, ...`
//!
//! Percentages are of the calls. miss = calls - hit - unmapped (a node test on a page without a
//! copy cannot hit). Zero-filled and odd are of the mapped calls and may overlap hit and miss.
//! "calls" are node tests (lanes), not rays: a ray makes one per node it visits.
//!
//! Unset, no shader names the buffer and nothing here runs: every hook is one cached check.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use victory_shader::emit::{RAY_CALLS, RAY_COUNT_SLOTS, RAY_COUNT_STRIDE, RAY_HIT, RAY_ODD, RAY_UNMAPPED, RAY_ZERO};
use windows::Win32::Graphics::Direct3D12::*;

/// Dwords of the buffer.
const DWORDS: usize = (RAY_COUNT_SLOTS * RAY_COUNT_STRIDE) as usize;
/// Counts kept of a record, in the order of the record's dwords.
const KINDS: usize = 5;
/// Between log lines.
const PERIOD: Duration = Duration::from_secs(5);
/// Programs named in a line.
const TOP: usize = 8;

/// The buffer the translated node tests count into, mapped.
struct Buffer {
    _buffer: ID3D12Resource,
    data: *const u32,
    gpu: u64,
}

// SAFETY: the mapping is of memory the buffer owns, which lives as long as the process; it is
// only read through volatile loads.
unsafe impl Send for Buffer {}
// SAFETY: as above.
unsafe impl Sync for Buffer {}

static BUFFER: OnceLock<Option<Buffer>> = OnceLock::new();

/// The buffer's card address for a shader that counts (made at the first ask), or none if it
/// could not be made.
pub(crate) fn gpu() -> Option<u64> {
    BUFFER
        .get_or_init(|| {
            let host = crate::host::host()?;
            let (buffer, data) = host.shared_buffer_now((DWORDS * 4) as u64)?;
            crate::host::name(&buffer, || "VICTORY_RAY_COUNT: node test counts".into());
            // SAFETY: a fresh mapping of at least that many bytes.
            unsafe { std::ptr::write_bytes(data, 0, DWORDS * 4) };
            // SAFETY: a live buffer.
            let gpu = unsafe { buffer.GetGPUVirtualAddress() };
            tracing::info!(
                "VICTORY_RAY_COUNT=1: the ray-tracing node tests count what they find (a \"ray count\" line every {} s)",
                PERIOD.as_secs()
            );
            Some(Buffer { _buffer: buffer, data: data.cast::<u32>().cast_const(), gpu })
        })
        .as_ref()
        .map(|b| b.gpu)
}

/// What the log keeps.
struct State {
    /// The dwords as last read.
    last: Vec<u32>,
    /// By record: the counts since the last line, and since the start.
    period: HashMap<u32, [u64; KINDS]>,
    run: HashMap<u32, [u64; KINDS]>,
    /// Frames since the last line, and since the start.
    frames: [f64; 2],
    since: Instant,
    started: Instant,
    /// The programs that count, by record ([`register`]).
    names: HashMap<u32, Vec<String>>,
    /// The line for the whole run is written.
    ended: bool,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(State {
            last: vec![0; DWORDS],
            period: HashMap::new(),
            run: HashMap::new(),
            frames: [0.0; 2],
            since: Instant::now(),
            started: Instant::now(),
            names: HashMap::new(),
            ended: false,
        })
    })
}

/// A host pipeline was made with `shader`, which counts: its record is named by it (its
/// title's hash, as the pass meter names programs).
pub(crate) fn register(shader: &crate::pipeline::Shader) {
    let slot = victory_shader::emit::ray_count_slot(&shader.hash);
    let name = shader.title_hash().into_owned();
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    let names = s.names.entry(slot).or_default();
    if !names.contains(&name) {
        names.push(name);
    }
}

impl State {
    /// Adds what the shaders counted since the last read.
    fn read(&mut self, buffer: &Buffer) {
        for slot in 0..RAY_COUNT_SLOTS {
            let at = (slot * RAY_COUNT_STRIDE) as usize;
            let mut delta = [0u64; KINDS];
            let mut any = false;
            for (k, d) in delta.iter_mut().enumerate() {
                // SAFETY: inside the mapping; the card may be adding to it, a count added now
                // is read the next time.
                let now = unsafe { buffer.data.add(at + k).read_volatile() };
                *d = u64::from(now.wrapping_sub(self.last[at + k]));
                self.last[at + k] = now;
                any |= *d != 0;
            }
            if any {
                for sums in [&mut self.period, &mut self.run] {
                    let sum = sums.entry(slot).or_default();
                    for k in 0..KINDS {
                        sum[k] += delta[k];
                    }
                }
            }
        }
    }

    /// The name of record `slot`: the programs that count into it.
    fn name(&self, slot: u32) -> String {
        match self.names.get(&slot) {
            Some(n) if !n.is_empty() => n.join("/"),
            _ => format!("record {slot}"),
        }
    }

    /// The line for `sums` over `seconds` and `frames`.
    fn text(&self, sums: &HashMap<u32, [u64; KINDS]>, frames: f64) -> String {
        let mut total = [0u64; KINDS];
        for s in sums.values() {
            for k in 0..KINDS {
                total[k] += s[k];
            }
        }
        let k = |i: u32| i as usize;
        let pct = |x: u64, of: u64| if of == 0 { 0.0 } else { 100.0 * x as f64 / of as f64 };
        let per_frame = |x: u64| if frames > 0.0 { x as f64 / frames } else { 0.0 };
        let calls = total[k(RAY_CALLS)];
        let (hit, unmapped) = (total[k(RAY_HIT)], total[k(RAY_UNMAPPED)]);
        let miss = calls.saturating_sub(hit + unmapped);
        let (zero, odd) = (total[k(RAY_ZERO)], total[k(RAY_ODD)]);
        let mut text = format!(
            "calls {calls} ({:.0} a frame), hit {hit} ({:.2}%), miss {miss} ({:.2}%), unmapped {unmapped} ({:.2}%), \
             zero-filled {zero} ({:.2}%), odd {odd} ({:.2}%); top programs:",
            per_frame(calls),
            pct(hit, calls),
            pct(miss, calls),
            pct(unmapped, calls),
            pct(zero, calls),
            pct(odd, calls),
        );
        let mut top: Vec<(&u32, &[u64; KINDS])> = sums.iter().filter(|(_, s)| s[k(RAY_CALLS)] > 0).collect();
        top.sort_unstable_by(|a, b| b.1[k(RAY_CALLS)].cmp(&a.1[k(RAY_CALLS)]).then(a.0.cmp(b.0)));
        if top.is_empty() {
            text.push_str(" none");
        }
        for (n, &(&slot, s)) in top.iter().take(TOP).enumerate() {
            let c = s[k(RAY_CALLS)];
            text.push_str(&format!(
                "{} {} {c} calls ({:.0} a frame) hit {:.1}% unmapped {:.1}% zero {:.1}% odd {:.1}%",
                if n == 0 { "" } else { "," },
                self.name(slot),
                per_frame(c),
                pct(s[k(RAY_HIT)], c),
                pct(s[k(RAY_UNMAPPED)], c),
                pct(s[k(RAY_ZERO)], c),
                pct(s[k(RAY_ODD)], c),
            ));
        }
        if top.len() > TOP {
            text.push_str(&format!(" (+{} more)", top.len() - TOP));
        }
        text
    }
}

/// Once a second, from the frame-rate line, with the frames of that second: reads the counts,
/// and every five seconds logs them.
pub(crate) fn line(frames: f64) {
    let Some(Some(buffer)) = BUFFER.get() else { return };
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    if s.ended {
        return;
    }
    s.read(buffer);
    s.frames[0] += frames;
    s.frames[1] += frames;
    if s.since.elapsed() < PERIOD {
        return;
    }
    let seconds = s.since.elapsed().as_secs_f64();
    let text = s.text(&s.period, s.frames[0]);
    tracing::info!("ray count ({seconds:.1} s, {:.0} frames): {text}", s.frames[0]);
    s.period.clear();
    s.frames[0] = 0.0;
    s.since = Instant::now();
}

/// When the title ends: the line for the whole run (once; nothing if no shader counted).
pub fn at_exit() {
    // (The read probe's list for the whole run, `VICTORY_CPU_READ_PROBE`.)
    crate::shadow::readprobe::at_exit();
    let Some(Some(buffer)) = BUFFER.get() else { return };
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    if s.ended {
        return;
    }
    s.read(buffer);
    s.ended = true;
    let seconds = s.started.elapsed().as_secs_f64();
    let text = s.text(&s.run, s.frames[1]);
    tracing::info!("ray count, whole run ({seconds:.0} s, {:.0} frames): {text}", s.frames[1]);
}
