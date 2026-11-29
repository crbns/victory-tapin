//! The title's exposure as it computes it (`VICTORY_EXPOSURE_LOG=2`; off by
//! default, a log-only diagnostic): day, night and indoors told apart by the
//! value the picture is exposed with, for tuning `VICTORY_EXPOSURE_MAX_OPEN`
//! (`victory_shader::retouch`; `docs/findings-2026-11.md`).
//!
//! `PS_CalculateExposure` (each frame) and `PS_ResetExposure` (after a cut)
//! draw one texel into a 1x1 R32G32B32A32_FLOAT target: 2^EV (the
//! multiplier), EV, the target EV the adaptation moves toward, and one more
//! value. Right after such a draw that texel is copied into one of 8 slots of
//! a read-back buffer of ours: a copy of 16 bytes and a barrier, no wait. The
//! CPU reads the slot written [`AGE`] draws before, without waiting: the card
//! has run that list by then; if it has not, the line shows an older frame.
//! Once a second a line gives those values and the title's own range, bias
//! and mode from the program's constants as they are when the draw is
//! recorded (the title may write them later in the frame: then they are the
//! frame before's).
//!
//! `VICTORY_EXPOSURE_LOG` unset or `1` keeps the lines of the title's
//! metering read-back as before (`ambient::note_exposure`); `0` none.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use crate::object::This;

/// Slots of the ring.
const SLOTS: u64 = 8;
/// Bytes a slot (a placed footprint's alignment).
const SLOT_BYTES: u64 = 512;
/// Draws between a slot's copy and its read.
const AGE: u64 = 4;
/// The first byte of the program's constants read for the line, and how many.
const CONSTANTS_FROM: u64 = 0x360;
const CONSTANTS_LEN: usize = 0x4e8 - 0x360;

/// `VICTORY_EXPOSURE_LOG=2`.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_EXPOSURE_LOG").is_ok_and(|v| v.trim() == "2"))
}

/// Which of the title's exposure programs `p` is (its pixel stage), if one.
pub(crate) fn program(p: &crate::pipeline::host::HostPipeline) -> Option<&'static str> {
    use victory_shader::retouch::{EXPOSURE_CALCULATE, EXPOSURE_PREVIOUS, EXPOSURE_RESET};
    let stage = p.stages.last()?;
    if stage.shader.is(EXPOSURE_CALCULATE) {
        Some("calculate")
    } else if stage.shader.is(EXPOSURE_RESET) {
        Some("reset")
    } else if stage.shader.is(EXPOSURE_PREVIOUS) {
        Some("previous")
    } else {
        None
    }
}

/// The ring, mapped.
struct Ring {
    buffer: ID3D12Resource,
    data: *const u8,
}

// SAFETY: the mapping is of memory the buffer owns, which lives as long as
// the process; it is only read, through volatile loads.
unsafe impl Send for Ring {}
// SAFETY: as above.
unsafe impl Sync for Ring {}

static RING: OnceLock<Option<Ring>> = OnceLock::new();
/// Exposure draws copied so far.
static DRAWS: AtomicU64 = AtomicU64::new(0);
/// Which program drew into each slot (an index into `NAMES`).
static WHICH: [AtomicU8; SLOTS as usize] = [const { AtomicU8::new(0) }; SLOTS as usize];
const NAMES: [&str; 4] = ["?", "calculate", "reset", "previous"];
/// The time of the last line, in ms since the first draw (plus 1000).
static LAST: AtomicU64 = AtomicU64::new(0);

fn ring() -> Option<&'static Ring> {
    RING.get_or_init(|| {
        let host = crate::host::host()?;
        let buffer = host.read_back_buffer(SLOTS * SLOT_BYTES)?;
        let mut data = std::ptr::null_mut();
        // SAFETY: a read-back buffer, mapped whole for reading and kept mapped.
        unsafe { buffer.Map(0, None, Some(&mut data)) }.ok()?;
        tracing::info!(
            "VICTORY_EXPOSURE_LOG=2: the title's exposure target is copied after each exposure draw (16 bytes, no wait) and logged once a second"
        );
        Some(Ring { buffer, data: data.cast_const().cast() })
    })
    .as_ref()
}

/// After a draw of one of the exposure programs (`which`) into `target`:
/// the texel copied into the ring, and once a second the line.
/// `constants` gives the program's constants from byte [`CONSTANTS_FROM`]
/// on (asked only for the line).
pub(crate) fn after_draw(
    list: &crate::host::HostList,
    target: This,
    which: &'static str,
    constants: impl FnOnce() -> Option<Vec<u8>>,
) {
    const COPY_SOURCE: u32 = 0x800;
    let Some(texture) = crate::resource::host_resource(target) else {
        return;
    };
    // SAFETY: a live texture.
    let desc = unsafe { texture.GetDesc() };
    let float4 = matches!(desc.Format, DXGI_FORMAT_R32G32B32A32_FLOAT | DXGI_FORMAT_R32G32B32A32_TYPELESS);
    if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D || desc.Width != 1 || desc.Height != 1 || !float4 {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(
                which,
                width = desc.Width,
                height = desc.Height,
                format = desc.Format.0,
                "VICTORY_EXPOSURE_LOG=2: the exposure program draws into another target than the 1x1 float one expected; not read"
            )
        });
        return;
    }
    let Some(ring) = ring() else {
        return;
    };
    let n = DRAWS.fetch_add(1, Relaxed);
    let slot = n % SLOTS;
    WHICH[slot as usize].store(NAMES.iter().position(|&w| w == which).unwrap_or(0) as u8, Relaxed);
    // The target as a copy's source: the next draw's preparation makes it
    // whatever that draw needs.
    crate::list::ensure_state(list, target, COPY_SOURCE);
    let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
        Offset: slot * SLOT_BYTES,
        Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: desc.Format, Width: 1, Height: 1, Depth: 1, RowPitch: 256 },
    };
    // SAFETY: an open list; the locations name live resources (borrowed,
    // not counted: both outlive the list, which keeps the texture); the
    // texture is in the copy source state, the buffer always a copy's
    // destination; the slot holds the texel.
    unsafe {
        let to = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&ring.buffer),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(texture),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
    }
    list.keep(texture);
    if n < AGE || !due() {
        return;
    }
    let read = (n - AGE) % SLOTS;
    let mut texel = [0f32; 4];
    for (i, v) in texel.iter_mut().enumerate() {
        // SAFETY: inside the mapped ring (slot * 512 + 16 < 4096).
        *v = unsafe { ring.data.add((read * SLOT_BYTES) as usize + 4 * i).cast::<f32>().read_volatile() };
    }
    let drew = NAMES[usize::from(WHICH[read as usize].load(Relaxed)).min(NAMES.len() - 1)];
    log(drew, texel, constants().as_deref().and_then(Title::read));
}

/// Whether a second has gone since the last line.
fn due() -> bool {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    let now = START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64 + 1000;
    let was = LAST.load(Relaxed);
    now >= was + 1000 && LAST.compare_exchange(was, now, Relaxed, Relaxed).is_ok()
}

/// What the program's constants say (byte offsets in the constant buffer,
/// read off the program's code: `docs/findings-2026-11.md`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Title {
    /// The range the title clamps the exposure value to.
    pub(crate) min_ev: f32,
    pub(crate) max_ev: f32,
    /// Added to the target, and the target's scale (1 + this).
    pub(crate) bias: f32,
    pub(crate) scale: f32,
    /// Whether the target is log2(key / luminance) (else a curve of the
    /// luminance), and the key.
    pub(crate) manual: bool,
    pub(crate) key: f32,
    /// A fixed compensation instead of the title's curve of it, if set.
    pub(crate) fixed_compensation: Option<f32>,
    /// The blend between the title's two tone curves: saturate(2^EV * a + b).
    pub(crate) tone_blend: [f32; 2],
}

impl Title {
    /// From the constants at [`CONSTANTS_FROM`] on.
    pub(crate) fn read(bytes: &[u8]) -> Option<Title> {
        let word = |at: usize| -> Option<u32> {
            let i = at.checked_sub(CONSTANTS_FROM as usize)?;
            Some(u32::from_le_bytes(bytes.get(i..i + 4)?.try_into().ok()?))
        };
        let f = |at: usize| word(at).map(f32::from_bits);
        Some(Title {
            min_ev: f(0x420)?,
            max_ev: f(0x424)?,
            bias: f(0x428)?,
            scale: 1.0 + f(0x42c)?,
            manual: word(0x410)? != 0,
            key: f(0x400)?,
            fixed_compensation: (word(0x40c)? != 0).then(|| f(0x408)).flatten(),
            tone_blend: [f(0x4e0)?, f(0x4e4)?],
        })
    }
}

/// The line.
fn log(drew: &str, texel: [f32; 4], title: Option<Title>) {
    let [multiplier, ev, target, _] = texel;
    let knee = victory_shader::retouch::settings().max_open;
    // What the value was before the knee, where that can be told (a slope
    // above 0).
    let before_knee = knee.filter(|k| k.slope > 0.0 && ev > k.ev).map(|k| k.ev + (ev - k.ev) / k.slope);
    let at_title_limit = title.map(|t| {
        if ev >= t.max_ev - 0.01 {
            "max"
        } else if ev <= t.min_ev + 0.01 {
            "min"
        } else {
            "inside"
        }
    });
    let tone_blend = title.map(|t| (multiplier * t.tone_blend[0] + t.tone_blend[1]).clamp(0.0, 1.0));
    tracing::info!(
        drew,
        ev,
        multiplier,
        target_ev = target,
        title_min_ev = title.map(|t| t.min_ev),
        title_max_ev = title.map(|t| t.max_ev),
        at_title_limit,
        title_bias = title.map(|t| t.bias),
        title_scale = title.map(|t| t.scale),
        manual = title.map(|t| t.manual),
        key = title.map(|t| t.key),
        fixed_compensation = title.and_then(|t| t.fixed_compensation),
        tone_blend,
        max_open = ?knee,
        before_knee,
        "the title's exposure (EV = log2 of the multiplier the picture is exposed with; VICTORY_EXPOSURE_LOG=2)"
    );
}

/// The constants' bytes [`after_draw`] reads, from the constant buffer at
/// `address` of `size` bytes in title memory.
pub(crate) fn read_constants(address: u64, size: u32) -> Option<Vec<u8>> {
    let end = CONSTANTS_FROM + CONSTANTS_LEN as u64;
    if u64::from(size) < end {
        return None;
    }
    let mut bytes = vec![0u8; CONSTANTS_LEN];
    crate::host::read_into((address + CONSTANTS_FROM) as *const u8, &mut bytes).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_read_at_the_program_offsets() {
        fn put_in(bytes: &mut [u8], at: usize, v: u32) {
            let i = at - CONSTANTS_FROM as usize;
            bytes[i..i + 4].copy_from_slice(&v.to_le_bytes());
        }
        let mut bytes = vec![0u8; CONSTANTS_LEN];
        let mut put = |at: usize, v: u32| put_in(&mut bytes, at, v);
        put(0x420, (-14.0f32).to_bits());
        put(0x424, 4.0f32.to_bits());
        put(0x428, 0.5f32.to_bits());
        put(0x42c, (-0.25f32).to_bits());
        put(0x410, 1);
        put(0x400, 0.18f32.to_bits());
        put(0x40c, 0);
        put(0x408, 3.0f32.to_bits());
        put(0x4e0, 2.0f32.to_bits());
        put(0x4e4, (-1.0f32).to_bits());
        let t = Title::read(&bytes).unwrap();
        assert_eq!(t.min_ev, -14.0);
        assert_eq!(t.max_ev, 4.0);
        assert_eq!(t.bias, 0.5);
        assert_eq!(t.scale, 0.75);
        assert!(t.manual);
        assert_eq!(t.key, 0.18);
        assert_eq!(t.fixed_compensation, None, "the flag is off");
        assert_eq!(t.tone_blend, [2.0, -1.0]);
        put_in(&mut bytes, 0x40c, 1);
        assert_eq!(Title::read(&bytes).unwrap().fixed_compensation, Some(3.0));
        assert_eq!(Title::read(&bytes[..16]), None, "too short");
    }

    #[test]
    fn slots_fit_the_ring() {
        assert!(AGE < SLOTS);
        assert!((SLOTS - 1) * SLOT_BYTES + 16 <= SLOTS * SLOT_BYTES);
        assert_eq!(SLOT_BYTES % 512, 0, "a placed footprint's alignment");
        assert_eq!(NAMES.iter().position(|&n| n == "reset"), Some(2));
    }

    #[test]
    fn constants_need_the_whole_range() {
        assert_eq!(read_constants(0x1000, 0x400), None);
    }
}
