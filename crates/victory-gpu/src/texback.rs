//! Textures shaders write that the title's own code then reads on the CPU.
//! On the console the CPU and the GPU share memory, so what a compute pass
//! stores into a texture is in title memory for the CPU to read. Here it stays
//! in the texture's host copy. The title's ocean is one: its wave passes write
//! a 256x256 height map (R32_FLOAT) and a displacement map (R32G32_FLOAT), and
//! its CPU code samples both, which is what boats float on; it read memory
//! nothing had written (run rw1, `VICTORY_READ_WATCH=1`: about 30 places in
//! the title read those two kinds), and boats sank.
//!
//! For textures of the kinds in `VICTORY_TEXTURE_BACK` (comma-separated
//! `<width>x<height>f<format>`; unset or `1`: the four water formats found by
//! the upstream trace; `0`: none), a list in which shaders write one copies it
//! into a read-back buffer of ours when it closes, and once the list has run
//! the texels are tiled into the texture's title memory in the console's
//! layout, as the console's GPU would have left them.
//!
//! shortcut: by kind, not by texture: textures of those kinds the title never
//! reads are copied back too (about a megabyte per such list). The copy shows
//! what the list's last write left; a title read in between sees the frame
//! before, as it would before the console's GPU has run.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use windows::Win32::Graphics::Direct3D12::*;

use crate::object::This;

/// The kinds copied back: (width, height, format).
fn kinds() -> &'static [(u64, u32, u32)] {
    static KINDS: OnceLock<Vec<(u64, u32, u32)>> = OnceLock::new();
    KINDS.get_or_init(|| {
        const DEFAULT: &str = "256x256f41,256x256f16,64x64f16,128x128f36";
        let list = match std::env::var("VICTORY_TEXTURE_BACK").as_deref() {
            Ok("1") | Err(_) => DEFAULT.to_owned(),
            Ok(spec) => spec.to_owned(),
        };
        let kinds: Vec<(u64, u32, u32)> = list
            .split(',')
            .filter_map(|k| {
                let (size, format) = k.trim().split_once('f')?;
                let (w, h) = size.split_once('x')?;
                Some((w.parse().ok()?, h.parse().ok()?, format.parse().ok()?))
            })
            .collect();
        if !kinds.is_empty() {
            tracing::info!(?kinds, "textures of these kinds that shaders write are copied back into title memory (VICTORY_TEXTURE_BACK)");
        }
        kinds
    })
}

/// Whether title texture `resource` is of a kind copied back.
pub(crate) fn wanted(resource: This) -> bool {
    let kinds = kinds();
    !kinds.is_empty()
        && crate::resource::texture_kind(resource).is_some_and(|k| kinds.contains(&k))
}

/// An outstanding write to a specific allocation. Mapping and resource
/// changes invalidate only the writes that could touch the replaced memory.
struct Ticket {
    owner: usize,
    at: usize,
    end: usize,
    valid: AtomicBool,
}

static TICKETS: Mutex<Vec<Weak<Ticket>>> = Mutex::new(Vec::new());
static TRACKING: AtomicBool = AtomicBool::new(false);

fn track(owner: usize, at: usize, end: usize) -> Arc<Ticket> {
    let ticket = Arc::new(Ticket { owner, at, end, valid: AtomicBool::new(true) });
    let mut tickets = TICKETS.lock().unwrap_or_else(|e| e.into_inner());
    tickets.retain(|weak| weak.strong_count() != 0);
    tickets.push(Arc::downgrade(&ticket));
    TRACKING.store(true, Ordering::Relaxed);
    ticket
}

fn invalidate(matches: impl Fn(&Ticket) -> bool) {
    if !TRACKING.load(Ordering::Relaxed) {
        return;
    }
    TICKETS.lock().unwrap_or_else(|e| e.into_inner()).retain(|weak| {
        let Some(ticket) = weak.upgrade() else { return false };
        if matches(&ticket) {
            ticket.valid.store(false, Ordering::Release);
        }
        true
    });
}

pub(crate) fn released(owner: usize) {
    invalidate(|ticket| ticket.owner == owner);
}

pub(crate) fn replaced(at: usize) {
    invalidate(|ticket| ticket.at == at);
}

pub(crate) fn remapped(at: usize, len: usize) {
    let end = at.saturating_add(len);
    invalidate(|ticket| at < ticket.end && ticket.at < end);
}

pub(crate) struct Target {
    pub(crate) copy: Arc<crate::resource::HostTexture>,
    layout: victory_formats::texture::Layout,
    ticket: Arc<Ticket>,
}

impl Target {
    pub(crate) fn new(resource: This) -> Option<Self> {
        // Keep the host copy independently of the title's resource lifetime.
        let copy = crate::resource::host_copy(resource)?;
        let _mapping = crate::watch::title_memory_reading();
        let (layout, at, size) = crate::resource::title_texture(resource)?;
        let end = at.checked_add(size).filter(|&end| at != 0 && end > at)?;
        let ticket = track(resource as usize, at, end);
        Some(Self { copy, layout, ticket })
    }

    pub(crate) fn owner(&self) -> usize { self.ticket.owner }
}

/// The readback resources and the allocation the pixels belong to.
pub(crate) struct Back {
    buffer: ID3D12Resource,
    footprints: Vec<D3D12_PLACED_SUBRESOURCE_FOOTPRINT>,
    rows: Vec<u32>,
    mips: u32,
    layout: victory_formats::texture::Layout,
    ticket: Arc<Ticket>,
}

impl Back {
    pub(crate) fn range(&self) -> (usize, usize) {
        (self.ticket.at, self.ticket.end)
    }
}

/// Records a host copy from a texture already in COPY_SOURCE.
pub(crate) fn record(list: &ID3D12GraphicsCommandList, target: Target) -> Option<Back> {
    if !target.ticket.valid.load(Ordering::Acquire) {
        return None;
    }
    let host = crate::host::host()?;
    let texture = &target.copy.texture;
    // SAFETY: a live texture kept through the command list's state tracking.
    let desc = unsafe { texture.GetDesc() };
    let mips = u32::from(desc.MipLevels.max(1));
    let subresources = mips * u32::from(desc.DepthOrArraySize.max(1));
    let n = subresources as usize;
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); n];
    let mut rows = vec![0u32; n];
    let mut total = 0u64;
    // SAFETY: out arrays of `n` entries.
    unsafe {
        host.device.GetCopyableFootprints(
            &desc,
            0,
            subresources,
            0,
            Some(footprints.as_mut_ptr()),
            Some(rows.as_mut_ptr()),
            None,
            Some(&mut total),
        )
    };
    // The last footprint's advertised extent can omit row-end padding.
    // The tiler reads a pitched slice, so the mapped buffer must include it.
    for (footprint, &rows) in footprints.iter().zip(&rows) {
        let format = footprint.Footprint;
        let pitched = u64::from(format.RowPitch)
            .checked_mul(u64::from(rows))?
            .checked_mul(u64::from(format.Depth))?;
        total = total.max(footprint.Offset.checked_add(pitched)?);
    }
    let buffer = host.read_back_buffer(total)?;
    for (i, footprint) in footprints.iter().enumerate() {
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(&buffer) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: *footprint },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: i as u32 },
        };
        // SAFETY: an open list; the texture is in the copy-source state.
        unsafe { list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
    }
    Some(Back { buffer, footprints, rows, mips, layout: target.layout, ticket: target.ticket })
}

/// Read-backs landed, and those skipped because their allocation changed.
static COPIED: AtomicU64 = AtomicU64::new(0);
static STALE: AtomicU64 = AtomicU64::new(0);

/// Counts a read-back skipped because its title allocation changed.
fn stale() {
    let skipped = STALE.fetch_add(1, Ordering::Relaxed) + 1;
    if skipped.is_power_of_two() {
        tracing::info!(skipped, "skipping texture readbacks whose title allocation changed");
    }
}

/// Counts a read-back landed.
fn copied(size: usize) {
    let copied = COPIED.fetch_add(1, Ordering::Relaxed) + 1;
    if copied == 1 || copied.is_multiple_of(128) {
        tracing::info!(copied, bytes = size, "texture readback landed");
    }
}

/// Once the list has run, tile its texels back into the same title allocation.
pub(crate) fn land(back: &Back) {
    if crate::cuts::texback_covered() && land_covered(back) {
        return;
    }
    let _mapping = crate::watch::title_memory_reading();
    let _ticket_guard = TICKETS.lock().unwrap_or_else(|e| e.into_inner());
    if !back.ticket.valid.load(Ordering::Acquire) {
        stale();
        return;
    }
    let (at, end) = back.range();
    let size = end - at;
    let mut tiled = vec![0u8; size];
    // Keep title bytes the subresources do not cover.
    if !crate::host::read_into(at as *const u8, &mut tiled) {
        return;
    }
    let mut data = std::ptr::null_mut();
    // SAFETY: our read-back buffer, written by the list that has run.
    unsafe {
        if back.buffer.Map(0, None, Some(&mut data)).is_err() || data.is_null() {
            return;
        }
    }
    for (i, (footprint, &rows)) in back.footprints.iter().zip(&back.rows).enumerate() {
        let (mip, slice) = (i as u32 % back.mips, i as u32 / back.mips);
        let f = footprint.Footprint;
        let pitch = f.RowPitch as usize;
        let len = pitch * rows as usize * f.Depth as usize;
        // SAFETY: the subresource's part of the mapped buffer.
        let linear = unsafe { std::slice::from_raw_parts(data.cast::<u8>().add(footprint.Offset as usize), len) };
        if let Err(e) = back.layout.tile(&mut tiled, mip, slice, linear, pitch, pitch * rows as usize) {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!(?e, mip, slice, "a texture copied back could not be tiled"));
            // SAFETY: mapped above.
            unsafe { back.buffer.Unmap(0, None) };
            return;
        }
    }
    // SAFETY: mapped above.
    unsafe { back.buffer.Unmap(0, None) };
    crate::host::copy_mapped(at as *mut u8, tiled.as_ptr(), size, true);
    copied(size);
}

/// The texels of every subresource of `back`, tiled into `tiled` (the
/// allocation's bytes, from its start), out of the read-back buffer. False
/// if the buffer does not map or a subresource does not tile (warned once),
/// where [`land`] gives up.
fn tile_all(back: &Back, tiled: &mut [u8]) -> bool {
    let mut data = std::ptr::null_mut();
    // SAFETY: our read-back buffer, written by the list that has run.
    unsafe {
        if back.buffer.Map(0, None, Some(&mut data)).is_err() || data.is_null() {
            return false;
        }
    }
    let mut whole = true;
    for (i, (footprint, &rows)) in back.footprints.iter().zip(&back.rows).enumerate() {
        let (mip, slice) = (i as u32 % back.mips, i as u32 / back.mips);
        let f = footprint.Footprint;
        let pitch = f.RowPitch as usize;
        let len = pitch * rows as usize * f.Depth as usize;
        // SAFETY: the subresource's part of the mapped buffer.
        let linear = unsafe { std::slice::from_raw_parts(data.cast::<u8>().add(footprint.Offset as usize), len) };
        if let Err(e) = back.layout.tile(tiled, mip, slice, linear, pitch, pitch * rows as usize) {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!(?e, mip, slice, "a texture copied back could not be tiled"));
            whole = false;
            break;
        }
    }
    // SAFETY: mapped above.
    unsafe { back.buffer.Unmap(0, None) };
    whole
}

/// What tiling every subresource of a read-back leaves of its allocation's
/// bytes: the runs (from, to) no subresource covers. `None` where the
/// subresources do not tile.
type Gaps = Option<Arc<Vec<(usize, usize)>>>;

/// The key of [`gaps`]: the layout, the allocation's bytes, (pitch, rows,
/// depth) of each footprint, and the mips.
type GapKey = (victory_formats::texture::Layout, usize, Vec<(u32, u32, u32)>, u32);

/// The [`Gaps`] of `back` (`size`: its allocation's bytes), worked out once
/// per kind (a handful of kinds: the list is searched in order). What
/// `Layout::tile` writes depends on the layout, the subresource and the row
/// pitch alone, never on the texels: tiling bytes of 0xff into zeros marks
/// every byte it writes.
fn gaps(back: &Back, size: usize) -> Gaps {
    static KNOWN: Mutex<Vec<(GapKey, Gaps)>> = Mutex::new(Vec::new());
    let key: GapKey = (
        back.layout.clone(),
        size,
        back.footprints
            .iter()
            .zip(&back.rows)
            .map(|(f, &rows)| (f.Footprint.RowPitch, rows, f.Footprint.Depth))
            .collect(),
        back.mips,
    );
    if let Some((_, gaps)) = KNOWN.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(k, _)| *k == key) {
        return gaps.clone();
    }
    let gaps = gaps_of(&key.0, size, &key.2, key.3).map(Arc::new);
    if let Some(gaps) = &gaps {
        tracing::info!(
            bytes = size,
            gaps = gaps.len(),
            uncovered = gaps.iter().map(|(a, b)| b - a).sum::<usize>(),
            "texture read-backs of this kind read only the title bytes the tiling leaves (VICTORY_TEXBACK_COVERED=1)"
        );
    }
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    if !known.iter().any(|(k, _)| *k == key) {
        known.push((key, gaps.clone()));
    }
    gaps
}

/// The runs no subresource covers when every one of `subresources` (pitch,
/// rows, depth; mip-major within a slice, as the footprints are) is tiled
/// into `size` bytes of `layout`; `None` if one does not tile.
fn gaps_of(layout: &victory_formats::texture::Layout, size: usize, subresources: &[(u32, u32, u32)], mips: u32) -> Option<Vec<(usize, usize)>> {
    let mut mask = vec![0u8; size];
    for (i, &(pitch, rows, depth)) in subresources.iter().enumerate() {
        let (mip, slice) = (i as u32 % mips, i as u32 / mips);
        let (pitch, rows) = (pitch as usize, rows as usize);
        let ones = vec![0xffu8; pitch * rows * depth as usize];
        layout.tile(&mut mask, mip, slice, &ones, pitch, pitch * rows).ok()?;
    }
    Some(runs_of_zeros(&mask))
}

/// The runs (from, to) of zero bytes in `mask`.
fn runs_of_zeros(mask: &[u8]) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut i = 0;
    while i < mask.len() {
        if mask[i] != 0 {
            i += 1;
            continue;
        }
        let from = i;
        while i < mask.len() && mask[i] == 0 {
            i += 1;
        }
        runs.push((from, i));
    }
    runs
}

/// Gaps up to this many are read one by one; more, the whole range once.
const GAPS_ONE_BY_ONE: usize = 16;

/// [`land`] with `VICTORY_TEXBACK_COVERED=1` (`crate::cuts`); false if it
/// did nothing and the old way is to be taken (the kind does not tile).
///
/// The same bytes reach title memory. [`land`] reads the whole range, tiles
/// every subresource over it and writes the whole range. Here the tiling is
/// done first, into a buffer of ours, before the mapping lock (it reads only
/// our read-back buffer, and the texels do not depend on the lock); then,
/// under the mapping lock and the tickets as before, the ticket is checked,
/// the bytes the tiling does not cover ([`gaps`]: none for kinds of one mip
/// that fill their blocks; tails and padding otherwise) are read from title
/// memory into their places, and the whole range is written. The tiled bytes
/// are those the old way writes over what it read; the rest is what it read,
/// read under the same lock.
///
/// Where nothing is left to read, the range is not read first. The old read
/// failing (memory not all there) made it give up; now the write finds it:
/// `copy_mapped` into title memory leaves a destination that is not all
/// committed alone, as for every copy-back (the allocation is as recorded: a
/// remap or release invalidates the ticket, checked under the mapping lock).
/// The first and the last byte are still read, so that a range whose ends
/// went away is left alone as before.
fn land_covered(back: &Back) -> bool {
    let (at, end) = back.range();
    let size = end - at;
    let Some(gaps) = gaps(back, size) else {
        return false;
    };
    let mut tiled = vec![0u8; size];
    if !tile_all(back, &mut tiled) {
        // (As `land` gives up when the buffer does not map or a
        // subresource does not tile.)
        return true;
    }
    let _mapping = crate::watch::title_memory_reading();
    let _ticket_guard = TICKETS.lock().unwrap_or_else(|e| e.into_inner());
    if !back.ticket.valid.load(Ordering::Acquire) {
        stale();
        return true;
    }
    let mut read = 0usize;
    if gaps.is_empty() {
        let mut one = [0u8; 1];
        if !crate::host::read_into(at as *const u8, &mut one) || !crate::host::read_into((end - 1) as *const u8, &mut one) {
            return true;
        }
        read = 2;
    } else if gaps.len() <= GAPS_ONE_BY_ONE {
        for &(from, to) in gaps.iter() {
            if !crate::host::read_into((at + from) as *const u8, &mut tiled[from..to]) {
                return true;
            }
            read += to - from;
        }
    } else {
        let mut title = vec![0u8; size];
        if !crate::host::read_into(at as *const u8, &mut title) {
            return true;
        }
        for &(from, to) in gaps.iter() {
            tiled[from..to].copy_from_slice(&title[from..to]);
        }
        read = size;
    }
    crate::host::copy_mapped(at as *mut u8, tiled.as_ptr(), size, true);
    crate::cuts::add(crate::cuts::C::COVERED_LANDED, 1);
    crate::cuts::add(crate::cuts::C::COVERED_READ, read as u64);
    crate::cuts::add(crate::cuts::C::COVERED_WHOLE, size as u64);
    copied(size);
    true
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_of_zeros_are_found_at_both_ends_and_between() {
        assert_eq!(runs_of_zeros(&[]), Vec::<(usize, usize)>::new());
        assert_eq!(runs_of_zeros(&[1, 1]), Vec::<(usize, usize)>::new());
        assert_eq!(runs_of_zeros(&[0, 0, 1, 0, 1, 1, 0]), vec![(0, 2), (3, 4), (6, 7)]);
    }

    /// The covered path's premise: what `Layout::tile` writes depends on the
    /// layout and the subresource alone. Tiling texels over the title's bytes
    /// (the old way) equals tiling them over zeros and putting the title's
    /// bytes into the gaps the 0xff mask finds (the new way), for swizzled
    /// textures with and without a mip chain, and a linear one.
    #[test]
    fn tiling_over_gaps_equals_tiling_over_what_was_read() {
        use victory_formats::texture::{Desc, Dimension, Layout, Swizzle};
        let mut checked = Vec::new();
        'layouts: for (swizzle, mips, depth) in [
            (Swizzle::SW_4KB_S, 3u32, 1u32),
            (Swizzle::SW_4KB_S, 1, 1),
            (Swizzle::SW_64KB_S, 4, 2),
            (Swizzle::SW_64KB_S_X, 1, 1),
            (Swizzle::SW_64KB_S_X, 4, 2),
            (Swizzle::SW_64KB_R_X, 7, 1),
            (Swizzle::LINEAR, 1, 1),
        ] {
            let desc = Desc {
                dimension: Dimension::Tex2d,
                width: 64,
                height: 64,
                depth,
                mips,
                element_bytes: 4,
                block: 1,
                samples: 1,
                swizzle,
            };
            let Ok(layout) = Layout::new(&desc) else { continue };
            let size = layout.size as usize;
            let title: Vec<u8> = (0..size).map(|i| (i * 7 + 3) as u8).collect();
            let mut old = title.clone();
            let mut new = vec![0u8; size];
            let mut subresources = Vec::new();
            for slice in 0..depth {
                for mip in 0..mips {
                    let side = (64usize >> mip).max(1);
                    let pitch = (side * 4).next_multiple_of(256);
                    let texels: Vec<u8> = (0..pitch * side).map(|i| (i * 13 + mip as usize) as u8 | 1).collect();
                    // (A mode the tiler does not address is not this test's.)
                    if layout.tile(&mut old, mip, slice, &texels, pitch, pitch * side).is_err() {
                        continue 'layouts;
                    }
                    layout.tile(&mut new, mip, slice, &texels, pitch, pitch * side).unwrap();
                    subresources.push((pitch as u32, side as u32, 1u32));
                }
            }
            let gaps = gaps_of(&layout, size, &subresources, mips).expect("tiles");
            for &(from, to) in &gaps {
                new[from..to].copy_from_slice(&title[from..to]);
            }
            assert_eq!(old, new, "{swizzle:?}, {mips} mips, {depth} slices");
            checked.push((swizzle.0, mips, depth, gaps.len()));
        }
        assert!(checked.len() >= 3, "only these layouts tiled: {checked:?}");
        // (Both cases are among them: layouts the tiling covers whole, and
        // layouts with bytes it leaves.)
        assert!(checked.iter().any(|c| c.3 == 0) && checked.iter().any(|c| c.3 > 0), "{checked:?}");
    }

    #[test]
    fn only_readbacks_for_changed_allocations_are_invalidated() {
        let first = track(91, 0x1000, 0x2000);
        let next = track(92, 0x2000, 0x3000);
        let far = track(93, 0x4000, 0x5000);

        remapped(0x0f00, 0x200);
        assert!(!first.valid.load(Ordering::Acquire));
        assert!(next.valid.load(Ordering::Acquire));
        replaced(0x2000);
        assert!(!next.valid.load(Ordering::Acquire));
        assert!(far.valid.load(Ordering::Acquire));

        released(93);
        assert!(!far.valid.load(Ordering::Acquire));
        assert!(track(94, 0x2000, 0x3000).valid.load(Ordering::Acquire));
    }
}
