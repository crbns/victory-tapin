//! Reflections of glass and water from the title's own probes
//! (`VICTORY_REFLECT_FALLBACK`), for `docs/findings-2026-11.md`.
//!
//! The title traces reflections in three layers, each with its own image of
//! the reflected light (`u31`) and of what each texel is (`u37`, R32_UINT, at
//! half the picture's size): opaque surfaces, the alpha layer (glass, foam,
//! wakes) and water. A texel's class word holds its normal (bits 0 to 23),
//! a few flags, and in its top bits how it is lit:
//! - `01` in bits 31..30 (`0x4000_0000`): a fallback texel. No ray is traced
//!   for it; `CS_DeferredFallbacksAlpha_SkyProbe` (b7953a05b189dfc1, test
//!   `(word & 0xE000_0000) == 0x4000_0000`) and
//!   `CS_DeferredFallbacksWater_SkyProbe` (8673201660135e58, test
//!   `(word & 0xF000_0000) == 0x4000_0000`) write the title's own sky probe
//!   and reflection probes into `u31` and a hit distance of 10000 into `u32`;
//!   `CS_RayMiss` (`(word >> 30) != 1`) and the screen-space resolve leave it.
//! - anything else (but `0xFFFF_FFFF`, no surface): traced. Without the
//!   structure builder its rays find nothing usable, and on our build the
//!   glass is black and the water dark brown (console-vs-ours #1).
//!
//! With the switch, right before the title's fallback program of a layer
//! runs, every traced texel of that layer is made a fallback texel, so the
//! fallback program, the title's own, lights it from the title's probes, as
//! the console does for texels it does not trace. What the trace would have
//! found off screen (the street behind the camera) is not there; the
//! probes hold the sky and the baked surroundings.
//!
//! `VICTORY_REFLECT_FALLBACK`:
//! - unset, `0`, `off`: nothing.
//! - `log`: only the lines naming what those programs and the alpha and
//!   water dispatches of `CS_RayMiss` bind (once per program and layer).
//! - `1`, `on`, `both`: glass and water; `alpha`: the alpha layer only;
//!   `water`: the water only. The lines are written too.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::s;

use crate::host::{HostList, host};
use crate::pipeline::Shader;

/// The title's two fallback programs, by the hashes of its containers.
pub(crate) const FALLBACK_ALPHA: &str = "b7953a05b189dfc1";
pub(crate) const FALLBACK_WATER: &str = "8673201660135e58";
/// Where both bind the class image (`u37`; the reflected light `u31` is at
/// (1, 48)).
pub(crate) const CLASS: (u8, u32) = (1, 64);
/// A fallback texel's top bits.
#[cfg_attr(not(test), allow(dead_code))]
const FALLBACK: u32 = 0x4000_0000;
/// No surface.
#[cfg_attr(not(test), allow(dead_code))]
const NONE: u32 = 0xFFFF_FFFF;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub(crate) enum Layer {
    Alpha,
    Water,
}

impl Layer {
    /// The bits of a class word that stay: the alpha program tests bits
    /// 31..29, the water program 31..28.
    pub(crate) fn keep(self) -> u32 {
        match self {
            Layer::Alpha => 0x1FFF_FFFF,
            Layer::Water => 0x0FFF_FFFF,
        }
    }

    fn index(self) -> usize {
        match self {
            Layer::Alpha => 0,
            Layer::Water => 1,
        }
    }
}

/// A class word made a fallback texel's (as the pass, `to_fallback`,
/// does): no surface (all ones) and an empty word (0) stay.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn reclass(word: u32, layer: Layer) -> u32 {
    if word == NONE || word == 0 { word } else { (word & layer.keep()) | FALLBACK }
}

/// Whether the title's fallback program of `layer` takes the word as its
/// own (its test, as its native code has it).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn is_fallback(word: u32, layer: Layer) -> bool {
    word != NONE && (word & !layer.keep()) == FALLBACK
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
struct Set {
    log: bool,
    alpha: bool,
    water: bool,
}

fn parse(set: &str) -> Set {
    match set.trim().to_ascii_lowercase().as_str() {
        "" | "0" | "off" => Set::default(),
        "log" => Set { log: true, ..Set::default() },
        "alpha" => Set { log: true, alpha: true, water: false },
        "water" => Set { log: true, alpha: false, water: true },
        "1" | "on" | "both" => Set { log: true, alpha: true, water: true },
        _ => Set::default(),
    }
}

fn set() -> Set {
    static SET: OnceLock<Set> = OnceLock::new();
    *SET.get_or_init(|| {
        let set = parse(&std::env::var("VICTORY_REFLECT_FALLBACK").unwrap_or_default());
        if set.log {
            tracing::info!(
                alpha = set.alpha,
                water = set.water,
                "reflections of glass and water from the title's probes (VICTORY_REFLECT_FALLBACK): traced texels of these layers made fallback texels before the title's fallback program"
            );
        }
        set
    })
}

/// Whether anything here runs (the lines at least).
pub(crate) fn on() -> bool {
    set().log
}

/// Whether the texels of `layer` are made fallback texels.
pub(crate) fn wanted(layer: Layer) -> bool {
    let s = set();
    match layer {
        Layer::Alpha => s.alpha,
        Layer::Water => s.water,
    }
}

/// The layer whose fallback program `shader` is, if it is one: by the hash
/// of the title's container, or by the program's name (other variants).
/// Asked once per shader.
pub(crate) fn layer_of(shader: &Shader) -> Option<Layer> {
    if shader.stage != "compute" {
        return None;
    }
    static SEEN: Mutex<Option<HashMap<String, Option<Layer>>>> = Mutex::new(None);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let seen = seen.get_or_insert_with(HashMap::new);
    if let Some(layer) = seen.get(shader.hash.as_str()) {
        return *layer;
    }
    let layer = if shader.is(FALLBACK_ALPHA) || shader.has_name(b"CS_DeferredFallbacksAlpha_SkyProbe") {
        Some(Layer::Alpha)
    } else if shader.is(FALLBACK_WATER) || shader.has_name(b"CS_DeferredFallbacksWater_SkyProbe") {
        Some(Layer::Water)
    } else {
        None
    };
    if seen.len() < 65536 {
        seen.insert(shader.hash.clone(), layer);
    }
    layer
}

/// What came of a dispatch of a fallback program, counted for the line.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Note {
    /// Its traced texels made fallback texels.
    Made(Layer),
    /// Its class image was not found (or not a 32-bit integer image).
    NoImage(Layer),
    /// Joined to the indirect run before it: nothing could be put before it.
    Joined(Layer),
}

static MADE: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
static MISSED: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
static JOINED: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
static DISPATCHES: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// Counts a dispatch of a fallback program; every ten seconds a line.
pub(crate) fn note(note: Note) {
    let (to, layer) = match note {
        Note::Made(l) => (&MADE, l),
        Note::NoImage(l) => (&MISSED, l),
        Note::Joined(l) => (&JOINED, l),
    };
    to[layer.index()].fetch_add(1, Relaxed);
    DISPATCHES[layer.index()].fetch_add(1, Relaxed);
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    let Some(since) = *last else {
        *last = Some(now);
        return;
    };
    if now.duration_since(since).as_secs_f32() < 10.0 {
        return;
    }
    *last = Some(now);
    let take = |a: &[AtomicU64; 2], i: usize| a[i].swap(0, Relaxed);
    tracing::info!(
        "reflections from the title's probes (VICTORY_REFLECT_FALLBACK) in the last {:.0} s: glass/alpha layer {} dispatches of its fallback program, {} with traced texels made fallback texels, {} with no class image found, {} joined (left); water {} dispatches, {} made, {} no class image, {} joined",
        now.duration_since(since).as_secs_f32(),
        take(&DISPATCHES, 0),
        take(&MADE, 0),
        take(&MISSED, 0),
        take(&JOINED, 0),
        take(&DISPATCHES, 1),
        take(&MADE, 1),
        take(&MISSED, 1),
        take(&JOINED, 1),
    );
}

/// Once per `what` and layer: the line naming what a program binds
/// (`tables`, made by draw.rs as the stand-in's line of tables is).
pub(crate) fn note_tables(what: &str, layer: u32, tables: &str) {
    if !on() {
        return;
    }
    static SEEN: Mutex<Vec<(String, u32)>> = Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen.len() >= 32 || seen.iter().any(|(w, l)| w == what && *l == layer) {
        return;
    }
    seen.push((what.to_owned(), layer));
    tracing::info!(program = what, layer, %tables, "reflections: what a program of the glass or water layer binds (VICTORY_REFLECT_FALLBACK)");
}

const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), DescriptorTable(UAV(u0))"
cbuffer Set : register(b0) { uint keep; uint pad0; uint pad1; uint pad2; };
RWTexture2D<uint> classes : register(u0);
// As `reclass` in reflect.rs.
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void to_fallback(uint3 at : SV_DispatchThreadID) {
    uint w, h;
    classes.GetDimensions(w, h);
    if (at.x >= w || at.y >= h) return;
    uint v = classes[at.xy];
    if (v == 0xFFFFFFFFu || v == 0u) return;
    uint now = (v & keep) | 0x40000000u;
    if (now != v) classes[at.xy] = now;
}
"#;

struct Pass {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Pass {}
// SAFETY: as above.
unsafe impl Sync for Pass {}

fn make(device: &ID3D12Device) -> windows::core::Result<Pass> {
    let code = crate::host::compile(SOURCE, s!("to_fallback"), s!("cs_5_1"))?;
    // SAFETY: the root signature is inside the shader; plain creations.
    unsafe {
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &code)?;
        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
            ..Default::default()
        };
        let pso = device.CreateComputePipelineState(&desc)?;
        Ok(Pass { root, pso })
    }
}

fn pass() -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    PASS.get_or_init(|| {
        let host = host()?;
        make(&host.device)
            .inspect_err(|e| tracing::warn!(error = %e, "no reflections from the title's probes (VICTORY_REFLECT_FALLBACK)"))
            .ok()
    })
    .as_ref()
}

fn uav_barrier(list: &ID3D12GraphicsCommandList) {
    let barrier = D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE_UAV, ..Default::default() };
    // SAFETY: an open list; the barrier names no resource.
    unsafe { list.ResourceBarrier(&[barrier]) };
}

/// Before the title's fallback program of `layer`, in `list` with the
/// title's view heap set: its class image (`classes`, a view of it in that
/// heap, `size` its size) made fallback texels where traced. Replaces the
/// list's compute root signature and pipeline; false if it recorded nothing.
pub(crate) fn before_fallback(list: &HostList, layer: Layer, classes: D3D12_GPU_DESCRIPTOR_HANDLE, size: [u32; 2]) -> bool {
    if !wanted(layer) {
        return false;
    }
    let Some(pass) = pass() else {
        return false;
    };
    let words = [layer.keep(), 0, 0, 0];
    let l = &list.list;
    let metered = crate::host::cardmeter::inside(list);
    // SAFETY: an open list with the heap of the view set; the title's
    // program is bound to use this view as an unordered view, so the image is
    // in that state (the title put it there for its own dispatch).
    unsafe {
        uav_barrier(l);
        l.SetComputeRootSignature(&pass.root);
        l.SetComputeRoot32BitConstants(0, words.len() as u32, words.as_ptr().cast(), 0);
        l.SetComputeRootDescriptorTable(1, classes);
        l.SetPipelineState(&pass.pso);
        l.Dispatch(size[0].div_ceil(8), size[1].div_ceil(8), 1);
        uav_barrier(l);
    }
    crate::host::cardmeter::inside_end(list, metered, crate::host::cardmeter::Kind::Ambient);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings() {
        assert_eq!(parse(""), Set::default());
        assert_eq!(parse("0"), Set::default());
        assert_eq!(parse("off"), Set::default());
        assert_eq!(parse("nonsense"), Set::default());
        assert_eq!(parse("log"), Set { log: true, alpha: false, water: false });
        assert_eq!(parse("1"), Set { log: true, alpha: true, water: true });
        assert_eq!(parse(" Both "), Set { log: true, alpha: true, water: true });
        assert_eq!(parse("alpha"), Set { log: true, alpha: true, water: false });
        assert_eq!(parse("water"), Set { log: true, alpha: false, water: true });
    }

    /// The made word passes the title's own test of that layer, keeps the
    /// normal and the flags the program reads, and is left as it was where
    /// there is no surface or it is a fallback texel already.
    #[test]
    fn traced_texels_become_the_programs_fallback_texels() {
        for layer in [Layer::Alpha, Layer::Water] {
            for word in [0x0123_4567u32, 0x8ABC_DEF0, 0x2000_0001, 0x1000_0FFF, 0xC000_0000, 0x6FFF_FFFF] {
                let made = reclass(word, layer);
                assert!(is_fallback(made, layer), "{layer:?} {word:#x} -> {made:#x}");
                assert_eq!(made & 0x00FF_FFFF, word & 0x00FF_FFFF, "the normal stays");
                assert_eq!(made >> 30, 1, "CS_RayMiss leaves it");
                assert_eq!(reclass(made, layer), made, "once is enough");
            }
            assert_eq!(reclass(NONE, layer), NONE);
            assert_eq!(reclass(0, layer), 0);
            assert!(!is_fallback(NONE, layer));
        }
        // The alpha program keeps flag 28; the water program tests it.
        assert_eq!(reclass(0x1000_0001, Layer::Alpha), 0x5000_0001);
        assert_eq!(reclass(0x1000_0001, Layer::Water), 0x4000_0001);
        assert!(is_fallback(0x5000_0001, Layer::Alpha));
        assert!(!is_fallback(0x5000_0001, Layer::Water));
    }

    #[test]
    fn the_pass_builds() {
        let Some(host) = host() else {
            return;
        };
        make(&host.device).expect("the pass");
    }

    #[test]
    fn the_source_compiles() {
        crate::host::compile(SOURCE, s!("to_fallback"), s!("cs_5_1")).expect("to_fallback");
    }
}
