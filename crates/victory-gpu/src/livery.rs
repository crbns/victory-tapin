//! The livery probe (`VICTORY_LIVERY_PROBE=1`: on; unset or 0: off): about
//! every five seconds, for the vehicles one frame draws with the title's
//! paint shaders that have decals (`PS_VehicleLiveryOn*`), what decides their
//! body colour, read from title memory as the shader reads it, and what the
//! host shows in its place. An instrument: nothing a draw reads is changed.
//!
//! Ported from fxceless/victory-fork de57b010 (`livery.rs`, there on unless
//! `=0`; here off unless set), for the lime-green vehicles of our fox2 runs
//! (`docs/findings-2026-11.md`). Changes: off by default, no per-shader
//! cache field in `Translated` (the decal test runs only in the probed
//! frame), and `texture_slot_state` without the diagnostics feature.
//!
//! Why (fxceless's reading): vehicles drawn by those shaders come out flat
//! lime green (their runs 416 to 430, and upstream's issue 218). The green
//! is no arithmetic of the shader: it is the colour of a paint (three bytes
//! of a paint's record, or a row of the paint ramp picture when those are
//! zero), picked by a number a mask texture gives. The lines below name
//! which input is wrong during a normal drive.
//!
//! What the shader reads (from the native code of
//! `PS_VehicleLiveryOnDetailMapsOffDeferred_NoDeform` 4b3d2c8f7a15e7a1; the
//! 24 programs with decals read the same records, their per-draw buffers at
//! other places of table 1, found here by their element sizes):
//! - word 5 of the draw's own 68-byte record names its entity; the high half
//!   of the word at 36 of an entity's 48 bytes its vehicle; of a vehicle's
//!   1,580 bytes the word at 936 is its first decal (0: none), the float at
//!   212 the level bias of the mask samples, the 8 words at 876 zones off;
//! - a vertex's zone names up to two decals ([`zone_decals`]);
//! - a decal is 64 bytes: byte 0 and 1 of word 0 pick the texture
//!   coordinates, words 1 to 3 hold a transform in halves, the words at 16,
//!   20, 24, 28 are sets of the 16 paints, the word at 32 the first paint,
//!   36 the heap slot of a colour picture, 40 and 44 of two masks, 48 to 56
//!   their scales;
//! - a mask's red is a distance, its blue times 16 a paint of the 16
//!   ([`mask_reading`]); a paint is three 76-byte records (colour bytes at
//!   16, ramp row and slice at 20) and one 100-byte record.
//!
//! Our layer's stand-in for a texture not uploaded yet is a 1x1 texture of
//! 0x80 in every channel (`VICTORY_NEUTRAL_RGBA` changes it): read as a mask
//! it is paint 8 with full cover on every pixel of the decal.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use victory_shader::{ResourceType, RootType, UsedResource};

use crate::descriptor::View;

/// Whether the probe runs (`VICTORY_LIVERY_PROBE=1`; unset or 0: no).
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_LIVERY_PROBE").is_ok_and(|v| !v.trim().is_empty() && v.trim() != "0");
        if on {
            tracing::info!(
                every_ms = EVERY_MS,
                "livery probe on: the vehicle paint shaders with decals, one frame every few seconds (VICTORY_LIVERY_PROBE)"
            );
        }
        on
    })
}

/// Milliseconds between two frames looked at.
const EVERY_MS: u64 = 5000;
/// Vehicles looked at in one frame (as many again of those told lately),
/// decals of one vehicle.
const VEHICLES: usize = 6;
const DECALS: usize = 4;
/// A vehicle whose lines are the same as its last ones is told again after
/// this long.
const AGAIN_MS: u64 = 60_000;

/// The frame being looked at and when it began; the entities seen in it
/// and how many of them were looked at, those told lately and the others
/// (so that a street of vehicles is gone through, six new ones a frame);
/// per entity the hash of its last lines and when they were printed.
#[derive(Default)]
struct Window {
    frame: u64,
    at: u64,
    seen: Vec<u32>,
    looked: [usize; 2],
    told: std::collections::HashMap<u32, (u64, u64)>,
    draws: u32,
    reports: u32,
}

static WINDOW: Mutex<Option<Window>> = Mutex::new(None);
/// The frame the window last refused or took (a draw of another frame asks
/// the clock again), and whether it took it.
static ASKED: AtomicU64 = AtomicU64::new(u64::MAX);
static TAKEN: AtomicU64 = AtomicU64::new(u64::MAX);

/// Whether draws of `frame` may be looked at: one frame in 64 asks the
/// clock, and one every [`EVERY_MS`] is taken. (An integer test for the
/// other draws.)
pub(crate) fn due(frame: u64) -> bool {
    // A frame the lime catcher armed (`VICTORY_LIME_CATCH`): every draw.
    if CATCH_FRAME.load(Ordering::Relaxed) == frame {
        return true;
    }
    if frame & 63 != 0 || !on() {
        return false;
    }
    if TAKEN.load(Ordering::Relaxed) == frame {
        return true;
    }
    if ASKED.swap(frame, Ordering::Relaxed) == frame {
        return false;
    }
    let now = crate::host::now_ms();
    let mut window = WINDOW.lock().unwrap_or_else(|e| e.into_inner());
    let w = window.get_or_insert_with(Window::default);
    if w.at != 0 && now.saturating_sub(w.at) < EVERY_MS {
        return false;
    }
    if w.draws > 0 {
        tracing::info!(
            frame = w.frame,
            draws = w.draws,
            vehicles = w.seen.len(),
            reports = w.reports,
            "livery probe: the frame looked at last (vehicles not reported had the same lines as before)"
        );
    }
    w.frame = frame;
    w.at = now.max(1);
    w.seen.clear();
    w.looked = [0; 2];
    w.draws = 0;
    w.reports = 0;
    w.told
        .retain(|_, (_, at)| now.saturating_sub(*at) < 10 * AGAIN_MS);
    TAKEN.store(frame, Ordering::Relaxed);
    true
}

/// Where a decal shader's buffers are in its tables: (root parameter, dword).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Places {
    pub(crate) paints: (u8, u32),
    pub(crate) paints_more: Option<(u8, u32)>,
    pub(crate) decals: (u8, u32),
    pub(crate) vehicles: (u8, u32),
    pub(crate) entities: (u8, u32),
    pub(crate) global: Option<(u8, u32)>,
    pub(crate) own: (u8, u32),
    pub(crate) zones: Option<(u8, u32)>,
    pub(crate) first_paint: Option<(u8, u32)>,
    /// Whether the shader has the decal code (it reads the 12-byte gradient
    /// origin of the draw's table): the probe's own frames look only at
    /// those; the lime catcher at every vehicle paint shader.
    pub(crate) decal_code: bool,
}

/// The places of a pixel shader's decal buffers, by their element sizes (the
/// title's layout: the world's buffers in table 0, the draw's in table 1);
/// `None` for a shader without decals. (Measured on the title's 55
/// `PS_VehicleLiveryOn*` programs and one `LiveryOff`: exactly the 24 that
/// sample the masks have all of these.)
#[cfg(test)]
pub(crate) fn places(used: &[UsedResource]) -> Option<Places> {
    vehicle_places(used).filter(|p| p.decal_code)
}

/// As [`places`], for any of the title's vehicle paint shaders, with the
/// decal code or not (the lime catcher looks at all of them).
pub(crate) fn vehicle_places(used: &[UsedResource]) -> Option<Places> {
    let find = |slot: u8, stride: u32| {
        used.iter()
            .find(|u| {
                u.root == RootType::Table
                    && u.kind == ResourceType::Srv
                    && u.slot == slot
                    && u.stride == stride
            })
            .map(|u| (u.slot, u.table_offset_dwords))
    };
    // The decal code alone reads a gradient's origin (12 bytes) from the
    // draw's table: the paint shaders without it read the other buffers too
    // (the 64-byte records hold more than the decals).
    let decal_code = find(1, 12).is_some();
    Some(Places {
        decal_code,
        decals: find(0, 64)?,
        paints: find(0, 76)?,
        vehicles: find(0, 1580)?,
        entities: find(0, 48)?,
        own: find(1, 68)?,
        paints_more: find(0, 100),
        global: find(0, 1),
        zones: find(1, 16),
        first_paint: find(1, 4),
    })
}

/// The decals the zones of a vehicle name: `zones` is its table of 16 bytes
/// a zone, whose word at 12 holds two decal numbers, each plus one, in its
/// two low bytes (0: none). Each number once, in the order met, `most` at
/// most.
pub(crate) fn zone_decals(zones: &[u8], most: usize) -> Vec<u32> {
    let mut numbers = Vec::new();
    for zone in zones.chunks_exact(16) {
        let word = u32::from_le_bytes([zone[12], zone[13], zone[14], zone[15]]);
        for byte in [word & 0xFF, word >> 8 & 0xFF] {
            if byte != 0 && !numbers.contains(&(byte - 1)) && numbers.len() < most {
                numbers.push(byte - 1);
            }
        }
    }
    numbers
}

/// What the decal code makes of a mask texel (`red`, `blue`) for a decal
/// whose paint sets are the words at 16, 20 and 28 (`sets`), with or
/// without a colour picture: the paint of the 16 it picks, how much of the
/// surface that paint covers, and how much the picture does.
///
/// The shader (lines 0x2684 to 0x2740 of the program named in the module's
/// text, the decal a vertex names second, with its mask at 44): paint =
/// truncate(16 x blue); with the paint's bit in the set at 20 the cover is
/// saturate(2.5 x (red - 0.1)); else with bit 16 + paint in the set at 28
/// it is saturate(2.084 x (red - 0.52)); else the picture's, which is that
/// second value where the set at 16 holds the paint and a picture is there.
/// The decal named first (mask at 40, lines 0x297c to 0x2a14) has no set at
/// 28 and takes the other decal's cut-outs off; for one texel value over the
/// whole mask, as the grey stand-in gives, both come to the same.
pub(crate) fn mask_reading(red: f32, blue: f32, sets: [u32; 3], picture: bool) -> (u32, f32, f32) {
    let [set16, set20, set28] = sets;
    let paint = (16.0 * blue).max(0.0) as u32;
    let bit = 1u32 << (paint & 31);
    let high = 1u32 << ((paint + 16) & 31);
    let soft = (2.5 * (red - 0.1)).clamp(0.0, 1.0);
    let hard = (2.084 * (red - 0.52)).clamp(0.0, 1.0);
    let by_picture = if picture && set16 & bit != 0 {
        hard
    } else {
        0.0
    };
    let cover = if set20 & bit != 0 {
        soft
    } else if set28 & high != 0 {
        hard
    } else {
        by_picture
    };
    (paint, cover, by_picture)
}

/// The texel of the layer's 1x1 stand-in texture (0x80 in every channel by
/// default).
#[cfg(test)]
pub(crate) const GREY: f32 = 128.0 / 255.0;


/// A paint's colour word (bytes red, green, blue from the low one) in a few
/// letters: `none` for no colour (the ramp row decides), `GREEN` for the
/// green the fault shows (green above 200, red and blue under 48).
pub(crate) fn colour_word(word: u32) -> String {
    let [r, g, b, _] = word.to_le_bytes();
    let mark = if word & 0x00FF_FFFF == 0 {
        " none"
    } else if g >= 200 && r < 48 && b < 48 {
        " GREEN"
    } else {
        ""
    };
    format!("{r:02x}{g:02x}{b:02x}{mark}")
}

/// A buffer of the draw: its title memory, the view it is read through, and
/// the host copy that view is made on (the one the draw's own binding found
/// a moment ago), once asked.
struct Buffer {
    range: (u64, u64),
    view: View,
    copy: std::cell::OnceCell<Option<std::sync::Arc<crate::shadow::Shadow>>>,
}

impl Buffer {
    fn of(view: Option<View>) -> Option<Buffer> {
        let view = view?;
        let range = crate::descriptor::host::buffer_range(&view)?;
        Some(Buffer {
            range,
            view,
            copy: std::cell::OnceCell::new(),
        })
    }

    /// `len` bytes at `at` of the title's memory.
    fn bytes(&self, at: u64, len: usize) -> Option<Vec<u8>> {
        let mut bytes = vec![0u8; len];
        let there = at + len as u64 <= self.range.1
            && crate::host::read_into((self.range.0 + at) as *const u8, &mut bytes);
        there.then_some(bytes)
    }

    fn word(&self, at: u64) -> Option<u32> {
        self.bytes(at, 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// Whether the host's copy holds `title` at `at`: "same", "DIFFERS"
    /// with the copy's bytes as words, "in place" (shaders read the title's
    /// own memory), "no copy".
    fn copy(&self, at: u64, title: &[u8], label: &str, checks: &Checks) -> String {
        let copy = self.copy.get_or_init(|| {
            crate::descriptor::host::buffer_copy_peek(&self.view).map(|(shadow, _, _)| shadow)
        });
        let Some(shadow) = copy else {
            return "no copy".into();
        };
        if shadow.in_place() {
            return "in place".into();
        }
        // Looked at again once the submission's refreshes ran ([`after_refreshes`]).
        checks.borrow_mut().push(Check {
            label: label.to_owned(),
            shadow: shadow.clone(),
            address: self.range.0 + at,
            then: title.to_vec(),
            held_then: shadow.held_at(self.range.0 + at, title.len()),
        });
        match shadow.held_at(self.range.0 + at, title.len()) {
            None => "not in its copy".into(),
            Some(held) if held == title => "same".into(),
            Some(held) => {
                let words: Vec<String> = held
                    .chunks_exact(4)
                    .take(16)
                    .map(|w| format!("{:08x}", u32::from_le_bytes([w[0], w[1], w[2], w[3]])))
                    .collect();
                format!("DIFFERS host=[{}]", words.join(" "))
            }
        }
    }
}

/// One texture slot a record names: what the title's heap holds there and
/// what the host slot shows.
fn slot_text(heap: &crate::descriptor::Heap, index: u32) -> (String, &'static str) {
    if index == 0 {
        return ("slot 0 (none)".into(), "none");
    }
    let handle = heap.handle(index);
    let title = handle.and_then(crate::descriptor::view);
    let title_text = match &title {
        None => "no view".to_owned(),
        Some(View::Placed(false, r, d)) if r[0] != 1 => {
            let address = u64::from(d[10]) | u64::from(d[11]) << 32;
            let first = crate::resource::first_mip(d);
            let len = crate::resource::placed_bytes_from(r, first).unwrap_or(0);
            let mapped = crate::texture::mapped_bytes(address as *const u8, len as usize);
            // (The view's channel mapping is 5768 when it is the plain one;
            // its lowest level of detail is a float.)
            format!(
                "placed {}x{} f{} levels {} view f{} mapping {} from level {} count {} min_lod {} at {address:#x} mapped {mapped} of {len}",
                u64::from(r[4]) | u64::from(r[5]) << 32,
                r[6],
                r[8],
                r[7] >> 16,
                d[0],
                d[2],
                d[4],
                d[5] as i32,
                f32::from_bits(d[7])
            )
        }
        Some(View::Shader(r, d)) => format!(
            "object {r:#x} view (format, dimension, mapping, first level, count) {:?}",
            d.map(|d| (d[0], d[1], d[2], d[4], d[5] as i32))
        ),
        Some(other) => format!(
            "NOT A TEXTURE {}",
            format!("{other:?}").chars().take(60).collect::<String>()
        ),
    };
    let (shown, kind) = match (heap.host(), handle) {
        (Some(host), Some(handle)) => host.slot_probe(index, handle),
        _ => ("no host slot".to_owned(), "none"),
    };
    let queue = heap.host().map_or_else(String::new, |h| {
        h.texture_slot_state(index, crate::frame::current())
    });
    (
        format!("slot {index} title=[{title_text}] host=[{shown}] queue=[{queue}]"),
        kind,
    )
}

/// A probe line without its `queue=[...]` parts.
fn without_queue(line: &str) -> String {
    let mut text = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.find("queue=[") {
        text.push_str(&rest[..at]);
        rest = rest[at..].find(']').map_or("", |end| &rest[at + end + 1..]);
    }
    text.push_str(rest);
    text
}

/// The probe of one draw of a decal shader in a frame [`due`] took: finds
/// the vehicle, and prints its lines unless they are its last ones again.
/// `view` gives the view at a place of the draw's tables, `record` the byte
/// offset its root constants name in the world's material buffer.
#[allow(clippy::too_many_arguments)]
pub(crate) fn probe(
    frame: u64,
    pixel: &str,
    heap: &crate::descriptor::Heap,
    places: &Places,
    view: &dyn Fn((u8, u32)) -> Option<View>,
    record: Option<u32>,
    list: usize,
    pipeline: &str,
    chain: Option<Chain>,
    cbvs: &str,
) {
    let catching = CATCH_FRAME.load(Ordering::Relaxed) == frame;
    let tag = if catching { "LIME CATCH" } else { "livery probe" };
    let checks: Checks = std::cell::RefCell::new(Vec::new());
    let buffer = |place: (u8, u32)| Buffer::of(view(place));
    let (Some(own), Some(entities), Some(vehicles), Some(decals), Some(paints)) = (
        buffer(places.own),
        buffer(places.entities),
        buffer(places.vehicles),
        buffer(places.decals),
        buffer(places.paints),
    ) else {
        return;
    };
    let Some(entity) = own.word(20) else {
        return;
    };
    // The lime catcher: every vehicle paint draw of the frame, once per
    // vehicle and pixel shader.
    if catching {
        let mut guard = CATCH_SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_none_or(|(at, _)| *at != frame) {
            *guard = Some((frame, std::collections::HashSet::new()));
        }
        let Some((_, seen)) = guard.as_mut() else {
            return;
        };
        if seen.len() >= CATCH_MOST || !seen.insert((entity, pixel.to_owned())) {
            return;
        }
    }
    // One report a vehicle a frame; a bounded number of vehicles.
    if !catching {
        let mut window = WINDOW.lock().unwrap_or_else(|e| e.into_inner());
        let Some(w) = window.as_mut().filter(|w| w.frame == frame) else {
            return;
        };
        w.draws += 1;
        if w.seen.contains(&entity) || w.seen.len() >= 512 {
            return;
        }
        w.seen.push(entity);
        let now = crate::host::now_ms();
        let lately = w
            .told
            .get(&entity)
            .is_some_and(|&(_, at)| now.saturating_sub(at) < AGAIN_MS);
        let looked = &mut w.looked[usize::from(lately)];
        if *looked >= VEHICLES {
            return;
        }
        *looked += 1;
    }
    let mut lines: Vec<String> = Vec::new();
    let Some(vehicle) = entities.word(u64::from(entity) * 48 + 36).map(|w| w >> 16) else {
        tracing::info!(
            frame,
            pixel,
            entity,
            tag,
            "livery probe: the entity is not in the entities' buffer"
        );
        return;
    };
    let at = u64::from(vehicle) * 1580;
    let first = vehicles.word(at + 936).unwrap_or(0);
    let bias = vehicles.word(at + 212).unwrap_or(0);
    let off: Vec<u32> = (0..8)
        .map(|k| vehicles.word(at + 876 + 4 * k).unwrap_or(0))
        .collect();
    // Whether the host's copies hold what the title's memory does, of the
    // records read above: the draw's own, the entity's, the vehicle's words
    // at 200 to 215 (the bias among them) and at 876 to 939.
    let same = |b: &Buffer, at: u64, len: usize, label: &str| -> String {
        b.bytes(at, len)
            .map_or_else(|| "unreadable".into(), |title| b.copy(at, &title, label, &checks))
    };
    let own_copy = same(&own, 0, 68, "own");
    let entity_copy = same(&entities, u64::from(entity) * 48, 48, "entity");
    let vehicle_copy = match (same(&vehicles, at + 200, 16, "vehicle@200"), same(&vehicles, at + 876, 64, "vehicle@876")) {
        (a, b) if a == b => a,
        (a, b) => format!("at 200: {a}, at 876: {b}"),
    };
    let zones = places.zones.and_then(buffer);
    let numbers = match &zones {
        Some(z) => match z.bytes(0, z.range.1.min(4096) as usize & !15) {
            Some(bytes) => zone_decals(&bytes, 24),
            None => Vec::new(),
        },
        None => Vec::new(),
    };
    let zones_copy = match &zones {
        Some(z) => z.bytes(0, z.range.1.min(4096) as usize & !15).map_or_else(
            || "unreadable".into(),
            |b| z.copy(0, &b, "zones", &checks).chars().take(12).collect::<String>(),
        ),
        None => "no zones buffer".into(),
    };
    let own_paint = places
        .first_paint
        .and_then(buffer)
        .and_then(|b| b.word(1024));
    // The paint ramp picture (an array: a paint without colour bytes takes
    // its colour from a row of it): its slot is the word at 32 of the
    // material record in 15 of the 24 decal programs, the word at 24 in the
    // other 9.
    let global = places.global.and_then(buffer);
    let ramp = match (record, &global) {
        (Some(record), Some(g)) => {
            let word = |at: u64| {
                g.word(u64::from(record) + at)
                    .map_or_else(|| "unreadable".into(), |slot| slot_text(heap, slot).0)
            };
            Some(format!(
                "material word 32: {} / word 24: {}",
                word(32),
                word(24)
            ))
        }
        _ => None,
    };
    lines.push(format!(
        "{tag} vehicle: pixel={pixel} pipeline={pipeline} cbvs=[{cbvs}] entity={entity} vehicle={vehicle} first_decal={first} zone_decals={numbers:?} zones_off={off:x?} \
         mask_bias={} ({bias:#010x}) own_first_paint={own_paint:?} copies: own={own_copy} entity={entity_copy} vehicle={vehicle_copy} zones={zones_copy} | ramp picture, {}",
        f32::from_bits(bias),
        ramp.unwrap_or_else(|| "not found".into()),
    ));
    let paints_more = places.paints_more.and_then(buffer);
    // A paint in a few words: colour, ramp row and slice, the flags of its
    // 100-byte record; and whether the host's copy of its colour word is the
    // title's.
    let paint = |number: u32| -> String {
        let at = u64::from(number) * 3 * 76;
        let Some(bytes) = paints.bytes(at + 16, 8) else {
            return "unreadable".into();
        };
        let colour = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let ramp = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let flags = paints_more
            .as_ref()
            .and_then(|m| m.word(u64::from(number) * 100 + 48));
        let copy = paints.copy(at + 16, &bytes, &format!("paint {number}"), &checks);
        let copy = if copy == "same" || copy == "in place" {
            String::new()
        } else {
            format!(" COPY {copy}")
        };
        format!(
            "{} ramp row {} slice {} flags {}{copy}",
            colour_word(colour),
            ramp & 0xFF,
            ramp >> 8 & 0xFF,
            flags.map_or_else(|| "?".into(), |f| format!("{f:08x}"))
        )
    };
    // The lime catcher: the draw's own record in words (title, and whether
    // the host's copy holds it), and the paints from the draw's first paint
    // on (a paint shader without decals takes its body colour there).
    if catching {
        let words = |b: &[u8]| -> String {
            b.chunks_exact(4)
                .map(|w| format!("{:08x}", u32::from_le_bytes([w[0], w[1], w[2], w[3]])))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let own_title = own.bytes(0, 68).map_or_else(|| "unreadable".into(), |b| words(&b));
        let mut text = String::new();
        if let Some(first_paint) = own_paint {
            for k in 0..8u32 {
                text.push_str(&format!(" [{}: {}]", first_paint.wrapping_add(k), paint(first_paint.wrapping_add(k))));
            }
        }
        lines.push(format!(
            "{tag} draw: entity={entity} pixel={pixel} own record=[{own_title}] own copy {own_copy} | copies {} | paints from the draw's first paint:{text}",
            chain.as_ref().map_or_else(|| "?".into(), Chain::kinds)
        ));
    }
    if first != 0 {
        for &number in numbers.iter().take(DECALS) {
            let at = (u64::from(first) + u64::from(number)) * 64;
            let Some(bytes) = decals.bytes(at, 64) else {
                lines.push(format!("{tag} decal: entity={entity} n={number} record unreadable or past the decals' buffer"));
                continue;
            };
            let w: Vec<u32> = bytes
                .chunks_exact(4)
                .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
                .collect();
            let copy = decals.copy(at, &bytes, &format!("decal {number}"), &checks);
            let sets = [w[4], w[5], w[7]];
            let (picture, picture_kind) = slot_text(heap, w[9]);
            let (mask_a, a_kind) = slot_text(heap, w[10]);
            let (mask_b, b_kind) = slot_text(heap, w[11]);
            // The paints its sets hold, and paint 8, which a grey mask picks.
            let used = w[4] | w[5] | w[6] | w[6] >> 16 | w[7] >> 16;
            let mut paints_text = String::new();
            for k in (0..16u32).filter(|k| used >> k & 1 != 0 || *k == 8) {
                paints_text.push_str(&format!(" [{k}: {}]", paint(w[8].wrapping_add(k))));
            }
            // What a mask that is not its own texture makes of this decal.
            let mut reads = String::new();
            for (name, kind) in [("mask_a", a_kind), ("mask_b", b_kind)] {
                match kind {
                    "stand-in" => {
                        // (The stand-in's red and blue, `VICTORY_NEUTRAL_RGBA`.)
                        let [red, _, blue, _] = crate::descriptor::host::neutral_texel().map(|c| f32::from(c) / 255.0);
                        let (k, cover, _) = mask_reading(red, blue, sets, w[9] != 0);
                        reads.push_str(&format!(
                            " {name} ON THE GREY STAND-IN: the shader takes paint {k} with cover {cover:.2} everywhere = {};",
                            paint(w[8].wrapping_add(k))
                        ));
                    }
                    "null" => reads.push_str(&format!(" {name} null: reads zeros, no cover;")),
                    "other" => {
                        reads.push_str(&format!(" {name} SHOWS ANOTHER VIEW than the title's;"))
                    }
                    _ => {}
                }
            }
            if picture_kind == "stand-in" || picture_kind == "other" {
                reads.push_str(" picture not its own;");
            }
            lines.push(format!(
                "{tag} decal: entity={entity} n={number} record={:08x?} copy={copy} uv_sets=({},{}) scales=({},{},{}) \
                 sets16/20/24/28=({:08x},{:08x},{:08x},{:08x}) first_paint={} | picture {picture} | mask_a {mask_a} | mask_b {mask_b} | \
                 paints{paints_text} | reads:{}",
                &w[..4],
                w[0] & 0xFF,
                w[0] >> 8 & 0xFF,
                f32::from_bits(w[12]),
                f32::from_bits(w[13]),
                f32::from_bits(w[14]),
                w[4],
                w[5],
                w[6],
                w[7],
                w[8],
                if reads.is_empty() { " every mask is its own texture" } else { reads.as_str() },
            ));
        }
    }
    // The same lines as this vehicle's last ones: not again for a while.
    // (But for what the texture queue says: its frame numbers move while a
    // slot waits for its looks again, and nothing else does.)
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    for line in &lines {
        std::hash::Hash::hash(&without_queue(line), &mut hash);
    }
    let hash = std::hash::Hasher::finish(&hash);
    let now = crate::host::now_ms();
    if !catching {
        let mut window = WINDOW.lock().unwrap_or_else(|e| e.into_inner());
        let Some(w) = window.as_mut() else {
            return;
        };
        match w.told.get(&entity) {
            Some(&(was, at)) if was == hash && now.saturating_sub(at) < AGAIN_MS => return,
            _ => {}
        }
        w.told.insert(entity, (hash, now));
        w.reports += 1;
    }
    for line in lines {
        tracing::info!(frame, "{line}");
    }
    // What the card will read: the same records once the submission that
    // sends this draw's list has run its refreshes ([`after_refreshes`]).
    let checks = checks.into_inner();
    if !checks.is_empty() || chain.is_some() {
        let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        // (Lists never sent are dropped after a while.)
        pending.retain(|p| frame.saturating_sub(p.frame) < 600);
        if pending.len() < PENDING_MOST {
            pending.push(Pending {
                list,
                frame,
                entity,
                tag,
                pixel: pixel.to_owned(),
                checks,
                chain,
            });
        }
        // (Under the lock, as every change of the list: see [`PENDING_ANY`].)
        PENDING_ANY.store(!pending.is_empty(), Ordering::Release);
    }
}

/// The bytes of a record the probe compared, to look at again once the
/// submission's refreshes ran: its name, the host copy, the title address,
/// the title's bytes and the copy's bytes when the draw was recorded.
pub(crate) struct Check {
    label: String,
    shadow: std::sync::Arc<crate::shadow::Shadow>,
    address: u64,
    then: Vec<u8>,
    held_then: Option<Vec<u8>>,
}

type Checks = std::cell::RefCell<Vec<Check>>;

/// A probed draw's records, waiting for the submission of its list.
struct Pending {
    list: usize,
    frame: u64,
    entity: u32,
    tag: &'static str,
    pixel: String,
    checks: Vec<Check>,
    /// The draw's buffers, to resolve its colours again at submission from
    /// title memory and from the copies.
    chain: Option<Chain>,
}

// SAFETY: host copies are shared between threads everywhere else too
// (`Arc<Shadow>` in the lists' steps); the probe only reads them.
unsafe impl Send for Pending {}

static PENDING: Mutex<Vec<Pending>> = Mutex::new(Vec::new());
/// Whether [`PENDING`] holds anything. Stored only with `PENDING`'s lock
/// held, after the change, so it always says what the list holds; and
/// [`JOBS_ANY`] the same of [`JOBS`]. One flag for both, stored after both
/// locks were let go (as it was), lost a job queued in between: the flag
/// went false with the job in `JOBS`, the next submission of its list
/// skipped `after_refreshes`, and that draw's refresh never ran.
static PENDING_ANY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const PENDING_MOST: usize = 4096;

/// Whether probed draws or refresh jobs wait for their submission
/// ([`after_refreshes`]).
pub(crate) fn waiting() -> bool {
    PENDING_ANY.load(Ordering::Acquire) || JOBS_ANY.load(Ordering::Acquire)
}

/// What a check finds once the submission's refreshes ran: the copy's bytes
/// against the title's now and when the draw was recorded.
pub(crate) fn verdict(now: &[u8], then: &[u8], held: Option<&[u8]>) -> &'static str {
    match held {
        None => "not in its copy",
        Some(held) if held == now => "same",
        Some(held) if held == then => "record-time bytes (the title wrote since)",
        Some(_) => "STALE",
    }
}

/// Called by a submission once its lists' refreshes ran (`host.rs`, after the
/// last flush), with the lists it sends (their addresses): for each probed
/// draw of those lists, whether the host copies of its records hold the
/// title's bytes now, which is what the card reads. One line per draw, with
/// the records that do not match in words. One atomic load when nothing
/// waits.
pub(crate) fn after_refreshes(lists: &[usize]) {
    if !waiting() {
        return;
    }
    let mine = {
        let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        let (mine, rest): (Vec<Pending>, Vec<Pending>) = pending.drain(..).partition(|p| lists.contains(&p.list));
        *pending = rest;
        PENDING_ANY.store(!pending.is_empty(), Ordering::Release);
        mine
    };
    report_checks(mine);
    // Then `VICTORY_LIVERY_REFRESH`'s copies, before the card side goes up.
    run_jobs(lists);
}

/// The probe's lines at submission for the probed draws `mine`.
fn report_checks(mine: Vec<Pending>) {
    let words = |b: &[u8]| -> String {
        b.chunks_exact(4)
            .take(16)
            .map(|w| format!("{:08x}", u32::from_le_bytes([w[0], w[1], w[2], w[3]])))
            .collect::<Vec<_>>()
            .join(" ")
    };
    for p in mine {
        let (mut stale, mut moved, mut same, mut fixed) = (0, 0, 0, 0);
        let mut text = String::new();
        for c in &p.checks {
            let mut now = vec![0u8; c.then.len()];
            if !crate::host::read_into(c.address as *const u8, &mut now) {
                continue;
            }
            let held = c.shadow.held_at(c.address, c.then.len());
            let v = verdict(&now, &c.then, held.as_deref());
            match v {
                "same" => {
                    same += 1;
                    if c.held_then.as_deref() != Some(&c.then[..]) {
                        fixed += 1;
                    }
                    continue;
                }
                "STALE" => stale += 1,
                _ => moved += 1,
            }
            text.push_str(&format!(
                " | {}: {v} title=[{}] host=[{}]",
                c.label,
                words(&now),
                held.as_deref().map_or_else(|| "-".into(), words)
            ));
        }
        // The draw's colours resolved again now: through title memory, and
        // through the copies, which is what the card reads.
        let resolved = match &p.chain {
            Some(chain) => {
                let (title, card) = (chain.resolve(false), chain.resolve(true));
                let mut marks = String::new();
                if card != title {
                    marks.push_str(" CARD DIFFERS FROM TITLE");
                }
                if card.paints_zero() {
                    marks.push_str(" CARD PAINTS ZERO");
                }
                if title.paints_zero() {
                    marks.push_str(" TITLE PAINTS ZERO");
                }
                format!(" | chain{marks}: title {} | card {} | copies {}", title.text(), card.text(), chain.kinds())
            }
            None => String::new(),
        };
        tracing::info!(
            frame = p.frame,
            "{} at submit: entity={} pixel={} records same={same} (differing when recorded, refreshed since={fixed}) stale={stale} title-wrote-since={moved}{resolved}{text}",
            p.tag,
            p.entity,
            p.pixel
        );
    }
}

/// `VICTORY_LIME_CATCH=1`: the presented frames the shots read back (and
/// every `VICTORY_LIME_CATCH_EVERY_S` seconds one more) are looked at for a
/// lime blob; when one is found, the picture is saved as `lime-<frame>.png`
/// and a whole later frame's vehicle paint draws are all probed (`LIME
/// CATCH` lines), each followed by its `at submit` line.
pub(crate) fn catch_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_LIME_CATCH").is_ok_and(|v| !v.trim().is_empty() && v.trim() != "0");
        if on {
            tracing::info!(
                every_s = catch_every_ms() as f64 / 1000.0,
                "lime catcher on: read-back frames are looked at for lime; a find saves lime-<frame>.png and probes every vehicle paint draw of a later frame (VICTORY_LIME_CATCH; every_s 0: the shots' frames only)"
            );
        }
        on
    })
}

/// `VICTORY_LIME_CATCH_EVERY_S`: frames read back for the catcher alone
/// (unset or 0: only the shots' own, every `VICTORY_SHOTS_EVERY_S`). Each
/// costs a wait for the card at that present.
fn catch_every_ms() -> u64 {
    static MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MS.get_or_init(|| {
        std::env::var("VICTORY_LIME_CATCH_EVERY_S")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|s| s.is_finite() && *s > 0.0)
            .map_or(0, |s| (s.max(0.5) * 1000.0) as u64)
    })
}

/// Whether `frame` is the one the lime catcher armed.
pub(crate) fn catching(frame: u64) -> bool {
    CATCH_FRAME.load(Ordering::Relaxed) == frame
}

/// The frame armed for a full probe, and what it has seen (vehicle, pixel
/// shader).
static CATCH_FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
static CATCH_SEEN: Mutex<Option<(u64, std::collections::HashSet<(u32, String)>)>> = Mutex::new(None);
/// At most this many draws reported in a caught frame.
const CATCH_MOST: usize = 2000;
/// Catches in a run, and the least time between two.
const CATCHES_MOST: u64 = 40;
const CATCH_GAP_MS: u64 = 8000;

/// Whether presented frame `n` is read back for the catcher alone. Asked
/// more than once for a frame, it answers the same.
pub(crate) fn catch_due(n: u64) -> bool {
    static FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
    static LAST: AtomicU64 = AtomicU64::new(0);
    let every = catch_every_ms();
    if every == 0 || !catch_on() {
        return false;
    }
    if FRAME.load(Ordering::Relaxed) == n {
        return true;
    }
    let now = crate::host::now_ms();
    let last = LAST.load(Ordering::Relaxed);
    if now >= last + every && LAST.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        FRAME.store(n, Ordering::Relaxed);
        return true;
    }
    false
}

/// A lime blob in a picture: the densest cell's count of lime samples (of
/// 256), its place in samples (every other pixel of every other row), all
/// lime samples, and their mean colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Blob {
    pub(crate) densest: u32,
    pub(crate) at: (u32, u32),
    pub(crate) samples: u32,
    pub(crate) mean: [u8; 3],
}

/// Whether a colour is the lime of the fault: green 150 or more, green past
/// red by 50 and past blue by 110, red 60 or more. (Tuned on the shots of
/// the 27-28 November runs: the lime vehicles' means are about (85-145,
/// 180-220, 20-90); foliage, green signs and the HUD fall outside.)
pub(crate) fn lime(r: u8, g: u8, b: u8) -> bool {
    let (r, g, b) = (i32::from(r), i32::from(g), i32::from(b));
    g >= 150 && g - r >= 50 && g - b >= 110 && r >= 60
}

/// The lime blob of 8-bit RGBA or BGRA rows, if one cell of 16x16 samples
/// (every other pixel of every other row, as the shots are saved) holds
/// 100 lime samples or more. The top tenth (the HUD's compass and money) is
/// left out.
pub(crate) fn lime_blob(width: u32, height: u32, pitch: usize, bgra: bool, rows: &[u8]) -> Option<Blob> {
    const CELL: usize = 16;
    const DENSE: u32 = 100;
    let (w, h) = ((width / 2) as usize, (height / 2) as usize);
    let (cw, ch) = (w / CELL, h / CELL);
    if cw == 0 || ch == 0 {
        return None;
    }
    let top = h / 10;
    let mut cells = vec![0u32; cw * ch];
    let (mut samples, mut sum) = (0u32, [0u64; 3]);
    for y in top..ch * CELL {
        let Some(row) = rows.get(2 * y * pitch..) else { break };
        for x in 0..cw * CELL {
            let Some(p) = row.get(2 * x * 4..2 * x * 4 + 3) else { break };
            let (r, g, b) = if bgra { (p[2], p[1], p[0]) } else { (p[0], p[1], p[2]) };
            if lime(r, g, b) {
                cells[y / CELL * cw + x / CELL] += 1;
                samples += 1;
                sum[0] += u64::from(r);
                sum[1] += u64::from(g);
                sum[2] += u64::from(b);
            }
        }
    }
    // (The first of the densest cells, in reading order.)
    let (i, &densest) = cells.iter().enumerate().max_by_key(|(i, c)| (**c, std::cmp::Reverse(*i)))?;
    (densest >= DENSE).then(|| Blob {
        densest,
        at: ((i % cw * CELL) as u32, (i / cw * CELL) as u32),
        samples,
        mean: sum.map(|s| (s / u64::from(samples.max(1))) as u8),
    })
}

/// Looks at presented frame `n` (the rows `capture::save` has) for lime; on
/// a find (at most [`CATCHES_MOST`] a run, [`CATCH_GAP_MS`] apart), arms a
/// whole later frame for a full probe and returns the blob, for
/// `lime-<n>.png`.
pub(crate) fn look_for_lime(n: u64, width: u32, height: u32, pitch: usize, bgra: bool, rows: &[u8]) -> Option<Blob> {
    static CATCHES: AtomicU64 = AtomicU64::new(0);
    static LAST: AtomicU64 = AtomicU64::new(0);
    if !catch_on() {
        return None;
    }
    let blob = lime_blob(width, height, pitch, bgra, rows)?;
    let now = crate::host::now_ms();
    let last = LAST.load(Ordering::Relaxed);
    if (last != 0 && now < last + CATCH_GAP_MS) || CATCHES.load(Ordering::Relaxed) >= CATCHES_MOST {
        return None;
    }
    LAST.store(now.max(1), Ordering::Relaxed);
    let caught = CATCHES.fetch_add(1, Ordering::Relaxed) + 1;
    // The frame after the one being recorded now: a whole frame of draws.
    let armed = crate::frame::current() + 2;
    CATCH_FRAME.store(armed, Ordering::Relaxed);
    tracing::info!(
        presented = n,
        armed,
        caught,
        densest = blob.densest,
        at = ?blob.at,
        samples = blob.samples,
        mean = ?blob.mean,
        "LIME CATCH: a lime blob in the presented frame; every vehicle paint draw of the armed frame is probed (VICTORY_LIME_CATCH)"
    );
    Some(blob)
}

/// A buffer of a vehicle paint draw as the card reads it: its host copy, and
/// the title range (address, bytes) the draw's view reads.
#[derive(Clone)]
pub(crate) struct Part {
    shadow: std::sync::Arc<crate::shadow::Shadow>,
    address: u64,
    len: u64,
    /// What the draw's slot shows against the copy the view's range finds
    /// ([`Bound`]).
    bound: Bound,
}

/// Which copy the card reads for a part: the host descriptor in the draw's
/// slot shows a host buffer, made when the slot was made. The review of
/// 28 November (A4) asked whether it can be an older copy than the one the
/// view's range finds now (`descriptor::host::buffer_copy`), which is the
/// one the draw's binding brings up to date.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Bound {
    /// The slot shows the copy the range finds (or the slot is not known:
    /// a root view, a table not in the view heap).
    Same,
    /// The slot shows another live copy of the same title memory: the part
    /// uses that one, which is what the card reads.
    Other,
    /// The slot shows a host buffer that is no live copy of this memory
    /// (one let go, or an exact copy of an off-element view).
    Unknown,
}

/// Parts whose slot showed another copy than the range finds, and those
/// whose shown buffer was no known copy, since the start.
static BOUND_ELSEWHERE: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

impl Part {
    /// The part of a draw's view, with `shown`, the host resource its slot
    /// shows. Never makes a copy (`buffer_copy_peek`).
    fn of(view: Option<View>, shown: Option<windows::Win32::Graphics::Direct3D12::ID3D12Resource>, name: &str) -> Option<Part> {
        let (shadow, address, len) = crate::descriptor::host::buffer_copy_peek(&view?)?;
        if shadow.in_place() {
            return None;
        }
        let looked = windows::core::Interface::as_raw(&shadow.buffer) as usize;
        let shown = shown.map(|r| windows::core::Interface::as_raw(&r) as usize);
        let (shadow, bound) = match shown {
            Some(raw) if raw != looked => match crate::shadow::peek_by_buffer(address, raw) {
                Some(other) => (other, Bound::Other),
                None => (shadow, Bound::Unknown),
            },
            _ => (shadow, Bound::Same),
        };
        if bound != Bound::Same {
            let n = BOUND_ELSEWHERE[usize::from(bound == Bound::Unknown)].fetch_add(1, Ordering::Relaxed) + 1;
            if n <= 64 || n.is_power_of_two() {
                tracing::info!(
                    n,
                    part = name,
                    address = format_args!("{address:#x}"),
                    len,
                    bound = ?bound,
                    used_copy = shadow.id(),
                    "livery: BOUND COPY IS NOT THE LOOKED-UP COPY: the draw's slot shows another host buffer than the copy the view's range finds (Other: that copy is used; Unknown: no live copy of this memory has it)"
                );
            }
        }
        Some(Part { shadow, address, len, bound })
    }

    /// `len` bytes at `at` of the view, from title memory or from the copy.
    fn bytes(&self, at: u64, len: usize, card: bool) -> Option<Vec<u8>> {
        if at.checked_add(len as u64)? > self.len {
            return None;
        }
        if card {
            return self.shadow.held_at(self.address + at, len);
        }
        let mut bytes = vec![0u8; len];
        crate::host::read_into((self.address + at) as *const u8, &mut bytes).then_some(bytes)
    }

    fn word(&self, at: u64, card: bool) -> Option<u32> {
        self.bytes(at, 4, card).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// Copies `len` bytes at `at` of the view into the copy, whatever the
    /// write watch says (`Shadow::copy_forced`); the bytes copied.
    fn force(&self, at: u64, len: u64, label: &str) -> usize {
        let len = len.min(self.len.saturating_sub(at));
        if len == 0 {
            return 0;
        }
        // Whether the copy held other bytes than title memory before: what
        // the card would have read without this refresh.
        if let (Some(title), Some(held)) = (self.bytes(at, len as usize, false), self.bytes(at, len as usize, true))
            && title != held
        {
            let n = REFRESHED[5].fetch_add(1, Ordering::Relaxed) + 1;
            let first = title.iter().zip(&held).position(|(a, b)| a != b).unwrap_or(0);
            let words = |b: &[u8]| -> String {
                b[first & !3..]
                    .chunks_exact(4)
                    .take(8)
                    .map(|w| format!("{:08x}", u32::from_le_bytes([w[0], w[1], w[2], w[3]])))
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            if n <= 200 || n.is_power_of_two() {
                tracing::info!(
                    n,
                    part = label,
                    offset = at + first as u64,
                    copy = self.shadow.id(),
                    kind = %self.kind(),
                    "livery refresh: the copy of a paint record differed from title memory at submission (VICTORY_LIVERY_REFRESH): title=[{}] card=[{}]",
                    words(&title),
                    words(&held)
                );
            }
        }
        // A copy shaders write: its bytes may be newer than title memory
        // (not copied back yet); left alone unless asked.
        if self.shadow.written() && !refresh_written() {
            REFRESHED[4].fetch_add(1, Ordering::Relaxed);
            return 0;
        }
        self.shadow.copy_forced((self.address + at) as usize, len as usize)
    }

    /// The copy in a few letters: `w` shaders were declared to write it,
    /// `c` it is in the card's own memory, `p` writes not yet copied back.
    fn kind(&self) -> String {
        let mut k = String::new();
        if self.shadow.written() {
            k.push('w');
        }
        if self.shadow.carded() {
            k.push('c');
        }
        if self.shadow.writes_pending() {
            k.push('p');
        }
        match self.bound {
            Bound::Same => {}
            Bound::Other => k.push_str("[bound:other]"),
            Bound::Unknown => k.push_str("[bound:unknown]"),
        }
        if k.is_empty() {
            k.push('-');
        }
        k
    }
}

/// The buffers a vehicle paint draw resolves its colours through (the
/// places of [`Places`]): the draw's own record, the entities, the
/// vehicles, the paints (three 76-byte records each) and their 100-byte
/// records, the decals, the zones and the first-paint word.
#[derive(Clone, Default)]
pub(crate) struct Chain {
    own: Option<Part>,
    entities: Option<Part>,
    vehicles: Option<Part>,
    paints: Option<Part>,
    paints_more: Option<Part>,
    decals: Option<Part>,
    zones: Option<Part>,
    first_paint: Option<Part>,
}

/// What a draw's colours resolve to, read from title memory or from the
/// host copies (what the card reads).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Resolved {
    entity: Option<u32>,
    vehicle: Option<u32>,
    first_decal: Option<u32>,
    first_paint: Option<u32>,
    /// The colour and ramp words of the first four paints from the first
    /// paint.
    paints: Vec<(u32, u32)>,
}

impl Resolved {
    /// Whether every paint read is zero (no colour bytes, ramp row 0 of
    /// slice 0): what the lime vehicles' draws had in the catches.
    pub(crate) fn paints_zero(&self) -> bool {
        !self.paints.is_empty() && self.paints.iter().all(|&(c, r)| c & 0x00FF_FFFF == 0 && r & 0xFFFF == 0)
    }

    fn text(&self) -> String {
        let paints: Vec<String> = self
            .paints
            .iter()
            .map(|&(c, r)| format!("{}/{}.{}", colour_word(c), r & 0xFF, r >> 8 & 0xFF))
            .collect();
        format!(
            "entity {:?} vehicle {:?} first_decal {:?} first_paint {:?} paints [{}]",
            self.entity,
            self.vehicle,
            self.first_decal,
            self.first_paint,
            paints.join(" ")
        )
    }
}

impl Chain {
    /// The chain of a draw whose tables `view` reads, at `places`.
    pub(crate) fn of(
        places: &Places,
        view: &dyn Fn((u8, u32)) -> Option<View>,
        shown: &dyn Fn((u8, u32)) -> Option<windows::Win32::Graphics::Direct3D12::ID3D12Resource>,
    ) -> Chain {
        let part = |place: Option<(u8, u32)>, name: &str| place.and_then(|p| Part::of(view(p), shown(p), name));
        Chain {
            own: part(Some(places.own), "own"),
            entities: part(Some(places.entities), "entities"),
            vehicles: part(Some(places.vehicles), "vehicles"),
            paints: part(Some(places.paints), "paints"),
            paints_more: part(places.paints_more, "paints100"),
            decals: part(Some(places.decals), "decals"),
            zones: part(places.zones, "zones"),
            first_paint: part(places.first_paint, "first_paint"),
        }
    }

    /// The draw's entity, vehicle, first decal, first paint and its first
    /// four paints, from title memory (`card` false) or the host copies.
    pub(crate) fn resolve(&self, card: bool) -> Resolved {
        let mut r = Resolved::default();
        r.entity = self.own.as_ref().and_then(|p| p.word(20, card));
        r.vehicle = match (&self.entities, r.entity) {
            (Some(p), Some(e)) => p.word(u64::from(e) * 48 + 36, card).map(|w| w >> 16),
            _ => None,
        };
        r.first_decal = match (&self.vehicles, r.vehicle) {
            (Some(p), Some(v)) => p.word(u64::from(v) * 1580 + 936, card),
            _ => None,
        };
        r.first_paint = self.first_paint.as_ref().and_then(|p| p.word(1024, card));
        if let (Some(p), Some(first)) = (&self.paints, r.first_paint) {
            for k in 0..4u64 {
                let at = (u64::from(first) + k) * 3 * 76 + 16;
                if let (Some(c), Some(ramp)) = (p.word(at, card), p.word(at + 4, card)) {
                    r.paints.push((c, ramp));
                }
            }
        }
        r
    }

    /// `VICTORY_LIVERY_REFRESH=1`: at submission, the records this draw
    /// resolves its colours through (as title memory has them now) are
    /// copied into the host copies whatever the write watch says: the
    /// draw's own record, its entity's, its vehicle's (1,580 bytes), the
    /// first-paint word, 16 paints from the first paint (and their 100-byte
    /// records), the vehicle's decals (24 records) and 16 paints from each
    /// decal's first paint, the zones (up to 4 KiB). The bytes copied.
    pub(crate) fn force(&self) -> usize {
        const PAINTS: u64 = 16;
        const DECALS: u64 = 24;
        let mut bytes = 0;
        if let Some(own) = &self.own {
            bytes += own.force(0, 68, "own");
        }
        let entity = self.own.as_ref().and_then(|p| p.word(20, false));
        let vehicle = match (&self.entities, entity) {
            (Some(p), Some(e)) => {
                bytes += p.force(u64::from(e) * 48, 48, "entity");
                p.word(u64::from(e) * 48 + 36, false).map(|w| w >> 16)
            }
            _ => None,
        };
        let first_decal = match (&self.vehicles, vehicle) {
            (Some(p), Some(v)) => {
                bytes += p.force(u64::from(v) * 1580, 1580, "vehicle");
                p.word(u64::from(v) * 1580 + 936, false)
            }
            _ => None,
        };
        let mut paint_runs = Vec::new();
        if let Some(fp) = &self.first_paint {
            bytes += fp.force(1024, 4, "first_paint");
            if let Some(first) = fp.word(1024, false) {
                paint_runs.push(first);
            }
        }
        if let (Some(d), Some(first)) = (&self.decals, first_decal.filter(|&f| f != 0)) {
            bytes += d.force(u64::from(first) * 64, DECALS * 64, "decals");
            for n in 0..DECALS {
                if let Some(w8) = d.word((u64::from(first) + n) * 64 + 32, false)
                    && w8 != 0
                    && !paint_runs.contains(&w8)
                {
                    paint_runs.push(w8);
                }
            }
        }
        for first in paint_runs {
            if let Some(p) = &self.paints {
                bytes += p.force(u64::from(first) * 3 * 76, PAINTS * 3 * 76, "paints");
            }
            if let Some(p) = &self.paints_more {
                bytes += p.force(u64::from(first) * 100, PAINTS * 100, "paints100");
            }
        }
        if let Some(z) = &self.zones {
            bytes += z.force(0, 4096, "zones");
        }
        bytes
    }

    /// What kind of copy each part is ([`Part::kind`]), for the probe's lines.
    pub(crate) fn kinds(&self) -> String {
        let named = [
            ("own", &self.own),
            ("entities", &self.entities),
            ("vehicles", &self.vehicles),
            ("paints", &self.paints),
            ("paints100", &self.paints_more),
            ("decals", &self.decals),
            ("zones", &self.zones),
            ("first_paint", &self.first_paint),
        ];
        named
            .iter()
            .map(|(name, part)| match part {
                Some(p) => format!("{name}={}", p.kind()),
                None => format!("{name}=none"),
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The parts' whole views (`VICTORY_LIVERY_REFRESH=2`).
    fn parts(&self) -> impl Iterator<Item = &Part> {
        [&self.own, &self.entities, &self.vehicles, &self.paints, &self.paints_more, &self.decals, &self.zones, &self.first_paint]
            .into_iter()
            .flatten()
    }
}

/// `VICTORY_LIVERY_REFRESH` (unset or 0: off): for every draw of a vehicle
/// paint shader, at its submission, the host copies of the records it reads
/// its colours through are brought up to date whatever the write watch
/// says. 1: the records the draw resolves to ([`Chain::force`]); 2: the
/// whole views of those buffers, each once a frame, at most
/// [`WHOLE_MB_A_FRAME`] a frame. A test of "the card reads a stale copy of
/// the paint records" (lime vehicles, `docs/findings-2026-11.md`).
pub(crate) fn refresh_mode() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = std::env::var("VICTORY_LIVERY_REFRESH").ok().and_then(|v| v.trim().parse::<u8>().ok()).unwrap_or(0).min(2);
        if mode != 0 {
            tracing::info!(
                mode,
                "vehicle paint records are copied to the card at each submission whatever the write watch says: {} (VICTORY_LIVERY_REFRESH)",
                if mode == 1 { "the records each draw resolves to" } else { "the whole buffers, once a frame" }
            );
        }
        mode
    })
}

/// At most this many MB of whole views a frame with `VICTORY_LIVERY_REFRESH=2`.
const WHOLE_MB_A_FRAME: u64 = 96;

/// Draws refreshed, bytes copied, whole views skipped over the budget, when
/// the last line was said, and records left alone in copies shaders write.
/// (And records whose copy differed from title memory before the copy.)
static REFRESHED: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// `VICTORY_LIVERY_REFRESH_WRITTEN=1`: the refresh also copies over copies
/// shaders were declared to write (by default they are left alone: their
/// bytes may be shader results not yet in title memory).
fn refresh_written() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LIVERY_REFRESH_WRITTEN").is_some_and(|v| v == "1"))
}

/// Says what `VICTORY_LIVERY_REFRESH` did, every 5 s.
fn refresh_line() {
    let now = crate::host::now_ms();
    let last = REFRESHED[3].load(Ordering::Relaxed);
    if now < last + 5000 || REFRESHED[3].compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err() {
        return;
    }
    tracing::info!(
        draws = REFRESHED[0].swap(0, Ordering::Relaxed),
        kb = REFRESHED[1].swap(0, Ordering::Relaxed) / 1024,
        whole_views_over_budget = REFRESHED[2].swap(0, Ordering::Relaxed),
        left_in_shader_written_copies = REFRESHED[4].swap(0, Ordering::Relaxed),
        differed_since_start = REFRESHED[5].load(Ordering::Relaxed),
        bound_other_since_start = BOUND_ELSEWHERE[0].load(Ordering::Relaxed),
        bound_unknown_since_start = BOUND_ELSEWHERE[1].load(Ordering::Relaxed),
        "vehicle paint records copied at submission in the last 5 s (VICTORY_LIVERY_REFRESH)"
    );
}

/// Asks `list` to bring the records of a vehicle paint draw (`chain`) up to
/// date at its submission ([`refresh_mode`]). The submission runs it in
/// order with the list's own steps, after the copies and refreshes the
/// draw's binding asked for.
pub(crate) fn refresh_draw(list: usize, chain: Chain, mode: u8) {
    REFRESHED[0].fetch_add(1, Ordering::Relaxed);
    let frame = crate::frame::current();
    if mode == 1 {
        queue_job(list, frame, Job::Chain(chain));
        return;
    }
    // Each whole view once a frame, within the budget.
    static SEEN: Mutex<Option<(u64, u64, std::collections::HashSet<(u64, u64)>)>> = Mutex::new(None);
    let mut wanted = Vec::new();
    {
        let mut guard = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_none_or(|(at, _, _)| *at != frame) {
            *guard = Some((frame, 0, std::collections::HashSet::new()));
        }
        let Some((_, spent, seen)) = guard.as_mut() else {
            return;
        };
        for part in chain.parts() {
            if !seen.insert((part.address, part.len)) {
                continue;
            }
            if *spent + part.len > WHOLE_MB_A_FRAME << 20 {
                REFRESHED[2].fetch_add(1, Ordering::Relaxed);
                continue;
            }
            *spent += part.len;
            wanted.push(part.clone());
        }
    }
    if wanted.is_empty() {
        return;
    }
    queue_job(list, frame, Job::Whole(wanted));
}

/// What [`refresh_draw`] asks of a submission.
enum Job {
    Chain(Chain),
    Whole(Vec<Part>),
}

// SAFETY: host copies are shared between threads everywhere else too
// (`Arc<Shadow>` in the lists' steps); a job only reads title memory and
// copies into them, as a refresh does.
unsafe impl Send for Job {}

impl Job {
    fn run(&self) -> usize {
        match self {
            Job::Chain(chain) => chain.force(),
            Job::Whole(parts) => parts.iter().map(|p| p.force(0, p.len, "whole view")).sum(),
        }
    }
}

/// Refresh jobs waiting for the submission of their list (its command
/// list's address), with their frame.
static JOBS: Mutex<Vec<(usize, u64, Job)>> = Mutex::new(Vec::new());
/// Whether [`JOBS`] holds anything; stored only under its lock
/// ([`PENDING_ANY`]).
static JOBS_ANY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const JOBS_MOST: usize = 65536;

fn queue_job(list: usize, frame: u64, job: Job) {
    let mut jobs = JOBS.lock().unwrap_or_else(|e| e.into_inner());
    if jobs.len() >= JOBS_MOST {
        jobs.retain(|j| frame.saturating_sub(j.1) < 8);
    }
    if jobs.len() < JOBS_MOST {
        jobs.push((list, frame, job));
    }
    JOBS_ANY.store(!jobs.is_empty(), Ordering::Release);
}

/// The refresh jobs of `lists`, run once the submission's own refreshes
/// ran (after the probe's checks, which see what the card would have read
/// without them). Jobs of lists never sent are dropped after 600 frames.
fn run_jobs(lists: &[usize]) -> bool {
    let (mine, left) = {
        let mut jobs = JOBS.lock().unwrap_or_else(|e| e.into_inner());
        if jobs.is_empty() {
            return false;
        }
        let now = crate::frame::current();
        let (mine, rest): (Vec<_>, Vec<_>) = jobs.drain(..).partition(|j| lists.contains(&j.0));
        *jobs = rest.into_iter().filter(|j| now.saturating_sub(j.1) < 600).collect();
        JOBS_ANY.store(!jobs.is_empty(), Ordering::Release);
        (mine, !jobs.is_empty())
    };
    if !mine.is_empty() {
        let bytes: usize = mine.iter().map(|j| j.2.run()).sum();
        REFRESHED[1].fetch_add(bytes as u64, Ordering::Relaxed);
        refresh_line();
    }
    left
}

/// [`vehicle_places`] of the translated pixel shader at `key` (its address),
/// remembered per thread: asked at every draw while
/// `VICTORY_LIVERY_REFRESH` is on.
pub(crate) fn vehicle_places_cached(key: usize, used: &[UsedResource]) -> Option<Places> {
    thread_local! {
        static KNOWN: std::cell::RefCell<std::collections::HashMap<usize, Option<Places>>> =
            std::cell::RefCell::new(std::collections::HashMap::new());
    }
    KNOWN.with(|known| *known.borrow_mut().entry(key).or_insert_with(|| vehicle_places(used)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The decals a vehicle's zones name: the two low bytes of the word at
    /// 12 of each 16-byte zone, each minus one, 0 for none.
    #[test]
    fn zones_name_their_decals_once() {
        let zone = |word: u32| {
            let mut z = vec![0xEEu8; 16];
            z[12..].copy_from_slice(&word.to_le_bytes());
            z
        };
        let table: Vec<u8> = [0, 0x0000_0003, 0x0000_0102, 0x0000_0300, 0xFFFF_0005]
            .into_iter()
            .flat_map(zone)
            .collect();
        assert_eq!(zone_decals(&table, 24), vec![2, 1, 0, 4]);
        assert_eq!(zone_decals(&table, 2), vec![2, 1]);
        assert_eq!(zone_decals(&table[..31], 24), Vec::<u32>::new());
    }

    /// What the decal code makes of a mask texel. The layer's grey stand-in
    /// (0x80) is "inside the decal, paint 8" for a decal whose set at 20
    /// holds paint 8, and nothing for one that holds it only in the sets
    /// with the 0.52 threshold; a null view (zeros) is no cover at all; a
    /// real texel inside and outside.
    #[test]
    fn a_grey_mask_is_paint_eight_everywhere() {
        // Grey, paint 8 in the set at 20: full cover.
        let (paint, cover, by_picture) = mask_reading(GREY, GREY, [0, 1 << 8, 0], false);
        assert_eq!(paint, 8);
        assert_eq!(cover, 1.0);
        assert_eq!(by_picture, 0.0);
        // Grey, paint 8 only in the set at 28 (bit 24) or at 16 with a picture: 0.502 is under 0.52.
        assert_eq!(mask_reading(GREY, GREY, [0, 0, 1 << 24], false).1, 0.0);
        assert_eq!(
            mask_reading(GREY, GREY, [1 << 8, 0, 0], true),
            (8, 0.0, 0.0)
        );
        // Grey, paint 8 in no set.
        assert_eq!(
            mask_reading(GREY, GREY, [0xFF, 0xFF, 0x00FF_0000], true).1,
            0.0
        );
        // A null view: zeros, paint 0, no cover even with every set full.
        assert_eq!(mask_reading(0.0, 0.0, [u32::MAX; 3], true), (0, 0.0, 0.0));
        // A real texel well inside, paint 3: full cover by either threshold.
        assert_eq!(
            mask_reading(1.0, 3.2 / 16.0, [0, 1 << 3, 0], false),
            (3, 1.0, 0.0)
        );
        assert_eq!(
            mask_reading(1.0, 3.2 / 16.0, [1 << 3, 0, 0], true),
            (3, 1.0, 1.0)
        );
        // The edge of the soft threshold: red 0.3 is half covered.
        let (_, cover, _) = mask_reading(0.3, 0.0, [0, 1, 0], false);
        assert!((cover - 0.5).abs() < 1e-6);
        // Blue 1.0 is paint 16: bit 16 of the sets (as the shader's shift does).
        assert_eq!(
            mask_reading(1.0, 1.0, [0, 1 << 16, 0], false),
            (16, 1.0, 0.0)
        );
    }

    /// What a host copy holds is read at the title's address, inside the copy
    /// only: the probe compares it with the title's own bytes.
    #[test]
    fn a_copys_bytes_are_read_at_the_titles_address() {
        let mut copy: Vec<u8> = (0..=255).collect();
        let shadow = crate::shadow::Shadow::unbacked(0x10_0000, copy.as_mut_ptr(), 256, false);
        assert_eq!(
            shadow.held_at(0x10_0000 + 16, 4),
            Some(vec![16, 17, 18, 19])
        );
        assert_eq!(
            shadow.held_at(0x10_0000 + 252, 4),
            Some(vec![252, 253, 254, 255])
        );
        assert_eq!(shadow.held_at(0x10_0000 + 254, 4), None);
        assert_eq!(shadow.held_at(0x0F_FFFF, 4), None);
        assert!(!shadow.in_place());
    }

    #[test]
    fn a_line_is_compared_without_the_queues_words() {
        let a =
            "x slot 5 title=[t] host=[h] queue=[queued due=@12 written@3] | y queue=[not queued] z";
        let b = "x slot 5 title=[t] host=[h] queue=[queued due=@99 written@3] | y queue=[] z";
        assert_eq!(without_queue(a), "x slot 5 title=[t] host=[h]  | y  z");
        assert_eq!(without_queue(a), without_queue(b));
        assert_eq!(without_queue("no such part"), "no such part");
        assert_eq!(without_queue("cut queue=[open"), "cut ");
    }

    #[test]
    fn a_paints_colour_in_words() {
        assert_eq!(colour_word(0x0000_FF00), "00ff00 GREEN");
        assert_eq!(colour_word(0xFF0C_FB0D), "0dfb0c GREEN");
        assert_eq!(colour_word(0x0000_0000), "000000 none");
        assert_eq!(colour_word(0xFF00_0000), "000000 none");
        assert_eq!(colour_word(0x0020_40C0), "c04020");
    }

    /// A decal shader is known by the element sizes of its buffers, wherever
    /// its per-draw buffers lie in table 1; a paint shader without decals is
    /// none.
    #[test]
    fn a_decal_shader_is_known_by_its_buffers() {
        let srv = |slot: u8, dwords: u32, stride: u32| UsedResource {
            kind: ResourceType::Srv,
            root: RootType::Table,
            table_offset_dwords: dwords,
            lower_bound: 0,
            stride,
            dwords: 4,
            user_data: 8 + slot,
            slot,
        };
        // 4b3d2c8f7a15e7a1 (run 421's lime boat).
        let a = [
            srv(0, 336, 76),
            srv(0, 368, 64),
            srv(0, 640, 1580),
            srv(0, 680, 100),
            srv(0, 688, 1),
            srv(0, 712, 48),
            srv(1, 16, 68),
            srv(1, 24, 16),
            srv(1, 32, 12),
            srv(1, 64, 4),
        ];
        let p = places(&a).unwrap();
        assert_eq!(
            (p.decals, p.paints, p.own, p.zones, p.first_paint),
            ((0, 368), (0, 336), (1, 16), Some((1, 24)), Some((1, 64)))
        );
        // c421da89dcdc9cf2: its own record at dword 8, the zones at 16.
        let b = [
            srv(0, 336, 76),
            srv(0, 368, 64),
            srv(0, 640, 1580),
            srv(0, 680, 100),
            srv(0, 688, 1),
            srv(0, 712, 48),
            srv(1, 8, 68),
            srv(1, 16, 16),
            srv(1, 24, 12),
            srv(1, 56, 4),
        ];
        let p = places(&b).unwrap();
        assert_eq!(
            (p.own, p.zones, p.first_paint),
            ((1, 8), Some((1, 16)), Some((1, 56)))
        );
        // A paint shader without decals (19acd330dacc8f32): it reads the
        // 64-byte records and the zones too, not the gradient's origin.
        let c = [
            srv(0, 336, 76),
            srv(0, 368, 64),
            srv(0, 640, 1580),
            srv(0, 680, 100),
            srv(0, 688, 1),
            srv(0, 712, 48),
            srv(1, 16, 68),
            srv(1, 24, 16),
            srv(1, 48, 288),
            srv(1, 64, 4),
        ];
        assert_eq!(places(&c), None);
        // The lime catcher takes it: a vehicle paint shader without decals.
        assert!(vehicle_places(&c).is_some_and(|p| !p.decal_code));
        assert!(vehicle_places(&a).is_some_and(|p| p.decal_code));
    }

    /// The catcher's colour test on the lime of the shots and on colours
    /// that are not it; a blob is a dense cell, not scattered pixels, and
    /// the top tenth is left out.
    #[test]
    fn lime_is_found_in_a_dense_cell() {
        // Lime vehicles' means in the shots, and their lit and shaded parts.
        for (r, g, b) in [(115, 194, 47), (110, 190, 30), (145, 219, 91), (97, 188, 29), (86, 181, 27)] {
            assert!(lime(r, g, b), "{r} {g} {b}");
        }
        // Foliage, grass, a green road sign, sky, grey, HUD pink and teal.
        for (r, g, b) in [(60, 120, 40), (90, 140, 60), (30, 110, 70), (120, 170, 220), (128, 128, 128), (230, 90, 160), (40, 200, 170)] {
            assert!(!lime(r, g, b), "{r} {g} {b}");
        }
        let (w, h) = (256u32, 256u32);
        let pitch = w as usize * 4;
        let grey = || vec![0x60u8; pitch * h as usize];
        let paint = |rows: &mut Vec<u8>, x0: usize, y0: usize, size: usize, bgra: bool| {
            for y in y0..y0 + size {
                for x in x0..x0 + size {
                    rows[y * pitch + x * 4..][..4].copy_from_slice(&if bgra { [47, 194, 115, 255] } else { [115, 194, 47, 255] });
                }
            }
        };
        let mut rows = grey();
        assert_eq!(lime_blob(w, h, pitch, false, &rows), None);
        // A 64x64 pixel lime square: a 32x32 sample block, whole cells.
        paint(&mut rows, 64, 128, 64, false);
        let blob = lime_blob(w, h, pitch, false, &rows).unwrap();
        assert_eq!(blob.densest, 256);
        assert_eq!(blob.mean, [115, 194, 47]);
        assert_eq!(blob.at, (32, 64));
        let mut rows = grey();
        paint(&mut rows, 64, 128, 64, true);
        assert!(lime_blob(w, h, pitch, true, &rows).is_some());
        assert_eq!(lime_blob(w, h, pitch, false, &rows), None, "BGRA read as RGBA is not lime");
        // Scattered lime pixels (one sample in 9): no blob.
        let mut rows = grey();
        for y in (0..h as usize).step_by(6) {
            for x in (0..w as usize).step_by(6) {
                rows[y * pitch + x * 4..][..3].copy_from_slice(&[115, 194, 47]);
            }
        }
        assert_eq!(lime_blob(w, h, pitch, false, &rows), None);
        // In the top tenth only: left out.
        let mut rows = grey();
        paint(&mut rows, 0, 0, 24, false);
        assert_eq!(lime_blob(w, h, pitch, false, &rows), None);
    }

    /// What a record's copy is found to hold once the refreshes ran.
    #[test]
    fn a_copy_is_judged_against_the_title_now_and_then() {
        let (now, then) = ([1u8, 2, 3, 4], [9u8, 9, 9, 9]);
        assert_eq!(verdict(&now, &then, Some(&now)), "same");
        assert_eq!(verdict(&now, &then, Some(&then)), "record-time bytes (the title wrote since)");
        assert_eq!(verdict(&now, &then, Some(&[0, 0, 0, 0])), "STALE");
        assert_eq!(verdict(&now, &then, None), "not in its copy");
    }

    /// The lime catches' draws: every paint zero (no colour, ramp row 0).
    #[test]
    fn paints_that_are_all_zero_are_told() {
        let mut r = Resolved::default();
        assert!(!r.paints_zero(), "no paints read is not zero paints");
        r.paints = vec![(0, 0), (0xFF00_0000, 0xFFFF_0000)];
        assert!(r.paints_zero());
        r.paints.push((0x0000_0001, 0));
        assert!(!r.paints_zero());
        r.paints = vec![(0, 0x00dd)];
        assert!(!r.paints_zero(), "a ramp row is a colour");
    }

    /// The forced copy of the livery refresh: the asked bytes of title
    /// memory go into the copy whatever the write watch says, clipped to the
    /// copy; and a part's records are read from either side.
    #[test]
    fn a_forced_copy_takes_the_titles_bytes() {
        let title: Vec<u8> = (1..=64).collect();
        let mut copy = vec![0u8; 64];
        let start = title.as_ptr() as u64;
        let shadow = crate::shadow::Shadow::unbacked(start, copy.as_mut_ptr(), 64, false);
        assert_eq!(shadow.copy_forced(start as usize + 8, 16), 16);
        assert_eq!(&copy[8..24], &title[8..24]);
        assert!(copy[..8].iter().chain(&copy[24..]).all(|&b| b == 0));
        // Past the copy's end: clipped.
        assert_eq!(shadow.copy_forced(start as usize + 60, 16), 4);
        assert_eq!(&copy[60..], &title[60..]);
        let part = Part { shadow: shadow.clone(), address: start, len: 64, bound: Bound::Same };
        assert_eq!(part.word(8, true), part.word(8, false));
        assert_eq!(part.word(0, true), Some(0));
        assert_eq!(part.word(0, false), Some(u32::from_le_bytes([1, 2, 3, 4])));
        assert_eq!(part.word(62, false), None, "past the view");
    }

    /// `VICTORY_LIVERY_REFRESH` (review 2026-11-28, finding 5): a job queued
    /// on a recording thread while a submission of other lists takes its own
    /// is still waited for. With one flag stored after both locks were let
    /// go, the submission could store "nothing waits" over the job's "one
    /// waits", and the job's list then skipped `after_refreshes`.
    #[test]
    fn a_job_queued_during_a_submission_is_never_lost() {
        JOBS.lock().unwrap().clear();
        JOBS_ANY.store(false, Ordering::Release);
        PENDING.lock().unwrap().clear();
        PENDING_ANY.store(false, Ordering::Release);
        const ROUNDS: usize = 4000;
        const FIRST: usize = 1 << 40;
        let queuer = std::thread::spawn(|| {
            for i in 0..ROUNDS {
                queue_job(FIRST + i, crate::frame::current(), Job::Whole(Vec::new()));
                // No list of these is ever sent below: from here on
                // something waits, whatever the other thread does.
                assert!(waiting(), "a queued job was lost (round {i})");
            }
        });
        let sender = std::thread::spawn(|| {
            for _ in 0..ROUNDS {
                after_refreshes(&[7]);
            }
        });
        queuer.join().unwrap();
        sender.join().unwrap();
        assert_eq!(JOBS.lock().unwrap().len(), ROUNDS);
        assert!(waiting());
        // Their lists' submission takes them, and then nothing waits.
        let lists: Vec<usize> = (0..ROUNDS).map(|i| FIRST + i).collect();
        after_refreshes(&lists);
        assert!(JOBS.lock().unwrap().is_empty());
        assert!(!waiting());
    }
}
