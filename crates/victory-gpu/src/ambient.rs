//! A stand-in for the indirect light the title traces rays for.
//!
//! With the ray-tracing structure builder off (`crate::pipeline::builder_runs`)
//! the title's rays find nothing. Its program that resolves the diffuse light
//! of its screen probes (`CS_ScreenProbes_TemporalResolve_*`) then leaves the
//! sky's light outdoors, nothing indoors (walls are black where no lamp or
//! sun reaches) and, in blocks of the picture's tiles, what the probes'
//! memory held. Right after that program the light is raised to an estimate
//! and bounded by a multiple of it.
//!
//! That a stand-in can be put there, and in which of the program's images,
//! is beloooo's find (VIctory-Belobug-AMD, 06031237, 4f45ab88, cd9f78ce,
//! GPL-3.0-or-later), which puts a constant there, shaded in creases from the
//! scene's depth. The estimate here is worked out from the frame instead, so
//! it follows the hour, the room and its lamps by itself: the light the
//! visible surfaces send out (the title keeps it for its own screen traces:
//! `CS_CacheScreenSpaceRadiance`, the frame before) is averaged in 64x36
//! cells, and every point gets the mean of the cells weighted by the share of
//! its surroundings they cover, as a directional value (first-order harmonics
//! at 160x90 points, taken between them by depth).
//!
//! What it assumes: what is not on screen sends out what is (with a slow
//! mean of the last seconds, so that turning into a dark corner is not black
//! at once). No occlusion but the creases'.
//!
//! `VICTORY_AMBIENT`:
//! - unset or `0`/`off`: the title's own output.
//! - a number: that share of the estimate (1: all of it).
//! - `constant:<level>`: the constant, as beloooo's fork has it.
//!
//! `VICTORY_AMBIENT_SHADE=<strength>,<radius in metres>` sets the creases.
//! `VICTORY_AMBIENT_ONCE=1`: one bounce of the title's own light, without the
//! stand-in's light coming back to it ([`once`]).
//!
//! The air of a room is lit by the same probes: without rays they hold the
//! sky's light indoors too, a brown veil at sunset. `VICTORY_AMBIENT_AIR`
//! bounds what the air scatters by a multiple of the light around.
//!
//! Reflections are traced too, at half the picture's size: rays the
//! title's screen-space march resolves (`CS_ResolveScreenSpace`) take the
//! light seen on screen; the others go to the structures, find nothing, and
//! `CS_RayMiss` gives each the sky's light from the sky's cube maps (in a
//! cutscene frame, capture haze2: 10 to 30 against 0.01 to 0.1 for the room
//! the eyes and floors are in, and blue). `VICTORY_AMBIENT_SPECULAR` puts in,
//! right after that program, the same estimate taken along the reflected
//! direction ([`Role::Miss`]); the screen-space resolve that comes next
//! still writes what it found over it.

use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::s;

use crate::host::{HostList, host};

/// Programs of the title the stand-in follows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Role {
    /// Resolves the diffuse light.
    Resolve,
    /// Keeps the light visible surfaces send out.
    Radiance,
    /// Adds the lamps' light to what the air scatters (the last program
    /// that writes that volume before it is summed up along the view).
    Air,
    /// Gives the reflection rays that found nothing the sky's light
    /// (`CS_RayMiss`, not `CS_RayMiss_Volumetrics` nor the screen probes').
    Miss,
}

/// The program's part in this, by its name in the container.
pub(crate) fn role(container: &[u8]) -> Option<Role> {
    let has = |name: &[u8]| container.windows(name.len()).any(|w| w == name);
    if has(b"CS_ScreenProbes_TemporalResolve") {
        Some(Role::Resolve)
    } else if has(b"CS_CacheScreenSpaceRadiance") {
        Some(Role::Radiance)
    } else if has(b"CS_AccumulateLocalLightInscatteringVolume") {
        Some(Role::Air)
    } else if is_miss(container) {
        Some(Role::Miss)
    } else {
        None
    }
}

/// `CS_RayMiss_` and the eight hex digits of a variant's hash.
fn is_miss(container: &[u8]) -> bool {
    const NAME: &[u8] = b"CS_RayMiss_";
    container.windows(NAME.len() + 9).any(|w| {
        w.starts_with(NAME) && w[NAME.len()..NAME.len() + 8].iter().all(u8::is_ascii_hexdigit) && w[NAME.len() + 8] == b'_'
    })
}

/// Where the resolve writes the diffuse light (R9G9B9E5 as 32-bit integers)
/// and reads the scene's depth, and where the other writes the light of
/// visible surfaces: root parameter and place in its table, in dwords.
pub(crate) const LIGHT: (u8, u32) = (1, 176);
pub(crate) const DEPTH: (u8, u32) = (0, 464);
pub(crate) const RADIANCE: (u8, u32) = (1, 16);
/// Where the light the air scatters is.
pub(crate) const AIR: (u8, u32) = (1, 32);
/// Where the miss program writes the reflected light (R11G11B10, half the
/// picture's size) and where it reads the depth it is given (a 32-bit depth
/// of the picture's size).
pub(crate) const MISS_LIGHT: (u8, u32) = (1, 104);
pub(crate) const MISS_DEPTH: (u8, u32) = (0, 1000);
/// The miss program's first root constant: which surfaces its rays are of.
pub(crate) const MISS_OPAQUE: u32 = 0;
pub(crate) const MISS_ALPHA: u32 = 1;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Set {
    Off,
    Estimate(f32),
    Constant(f32),
}

fn parse(set: &str) -> Set {
    let set = set.trim();
    let number = |t: &str| t.trim().parse::<f32>().ok().filter(|v| v.is_finite() && *v > 0.0);
    match set.strip_prefix("constant:") {
        Some(level) => number(level).map_or(Set::Off, Set::Constant),
        None => number(set).map_or(Set::Off, Set::Estimate),
    }
}

fn set() -> Set {
    static SET: OnceLock<Set> = OnceLock::new();
    *SET.get_or_init(|| parse(&std::env::var("VICTORY_AMBIENT").unwrap_or_default()))
}

/// Whether a stand-in is on (for the diffuse light or for reflections):
/// set, and the title's rays find nothing.
pub(crate) fn on() -> bool {
    (set() != Set::Off || specular().is_some()) && !crate::pipeline::builder_runs()
}

/// `VICTORY_AMBIENT_SPECULAR=<share>[,<sky>]`: reflections whose rays found
/// nothing take `share` of the estimate along the reflected direction
/// instead of the sky's light; `sky` (0 to 1, 0 if not given) of them stays
/// the title's sky, made no brighter than the estimate. Unset or 0: the
/// title's sky.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Specular {
    share: f32,
    sky: f32,
}

fn parse_specular(set: &str) -> Option<Specular> {
    let mut parts = set.split(',').map(|t| t.trim().parse::<f32>().ok().filter(|v| v.is_finite()));
    let share = parts.next().flatten().filter(|v| *v > 0.0)?;
    let sky = parts.next().flatten().map_or(0.0, |v| v.clamp(0.0, 1.0));
    Some(Specular { share, sky })
}

fn specular() -> Option<Specular> {
    static SET: OnceLock<Option<Specular>> = OnceLock::new();
    *SET.get_or_init(|| parse_specular(&std::env::var("VICTORY_AMBIENT_SPECULAR").unwrap_or_default()))
}

/// `VICTORY_AMBIENT_ONCE=1`: the estimate is one bounce of the light the
/// title's own lighting put there, not of the stand-in's too.
///
/// The light the visible surfaces send out (the estimate's source) is that of
/// the frame before, which the stand-in had raised: its own light comes back
/// to it, reflected. With a share `level` of what surfaces send out, and
/// surfaces sending out a share `a` of the light they get (`e` their own),
/// the light settles at `level * e / (1 - level * a)` instead of
/// `level * (a * l + e)`: at 0.8 and walls that send out 0.6, 1.9 times
/// one bounce, more near pale surfaces and lamps (the overexposed rooms).
/// With this switch the raise notes, at the 25 places of each cell that the
/// next keep reads, which share of the light there is the title's own; the
/// keep counts each place's light by that share. Light that is the
/// surface's own (lamps) is counted down as well where the stand-in raised
/// it: shortcut, no albedo to tell the two apart.
fn once() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_AMBIENT_ONCE").is_some_and(|v| v == "1"))
}

/// The most the air scatters, as a multiple of the light around
/// (`VICTORY_AMBIENT_AIR=<multiple>`; unset or 0: what the title has).
fn air() -> f32 {
    static SET: OnceLock<f32> = OnceLock::new();
    *SET.get_or_init(|| {
        let set = std::env::var("VICTORY_AMBIENT_AIR").unwrap_or_default();
        set.trim().parse().ok().filter(|v: &f32| v.is_finite() && *v > 0.0).unwrap_or(0.0)
    })
}

/// What the raise does with violet light the title's probes left
/// (`VICTORY_AMBIENT_VIOLET`), for the A/B of 826ba150: that filter took the
/// purple foliage and the blue floor blotches away, and with them light the
/// shade had (fox2 runs 20261127-151018 to -155317: shade near black where
/// fox runs had it teal-blue and readable).
/// - unset or `drop`: dropped, as 826ba150 does (magenta and the bluer kind).
/// - `keep`: left as the title had it (fox, before 826ba150).
/// - `magenta`: only the magenta kind dropped; the bluer kind kept (it is the
///   test that could take sky light: blue over 2.5x green).
/// - `grey`: both kinds keep their luminance and lose their colour (the
///   usual bound by a multiple of the estimate still applies).
#[derive(Clone, Copy, PartialEq, Debug)]
enum Violet {
    Drop,
    Keep,
    Magenta,
    Grey,
}

impl Violet {
    /// The value the raise compares with.
    fn word(self) -> f32 {
        match self {
            Violet::Drop => 0.0,
            Violet::Keep => 1.0,
            Violet::Magenta => 2.0,
            Violet::Grey => 3.0,
        }
    }
}

fn parse_violet(set: &str) -> Violet {
    match set.trim().to_ascii_lowercase().as_str() {
        "keep" | "0" | "off" => Violet::Keep,
        "magenta" => Violet::Magenta,
        "grey" | "gray" => Violet::Grey,
        _ => Violet::Drop,
    }
}

/// `VICTORY_AMBIENT_FLOOR=<share>`: the estimate in `raise` is no less than
/// `share` of the screen's slow mean (the light all visible surfaces send
/// out, the sky among them outdoors), times the level and the creases'
/// shading. Unset or 0: no floor (as before). The estimate weighs the cells
/// by their nearness, so a place under a house sees mostly the dark
/// underside around it and is lit by little more than that: fox2's black
/// porches and walls in shade (2026-11-27). 0.5 to 1 are the values to try.
fn lift() -> f32 {
    static SET: OnceLock<f32> = OnceLock::new();
    *SET.get_or_init(|| parse_share(&std::env::var("VICTORY_AMBIENT_FLOOR").unwrap_or_default()))
}

/// `VICTORY_AMBIENT_MOST=<multiple>`: what the title's resolve left (the
/// sky's light where its rays found nothing) is bounded by this multiple of
/// the estimate (unset: 4, as before). The bound is there for the blocks of
/// other memory the probes held; in shade it also cuts the sky's light down
/// to 4x a dark estimate. A larger bound lets the sky's light through there.
fn most() -> f32 {
    static SET: OnceLock<f32> = OnceLock::new();
    *SET.get_or_init(|| {
        let v = parse_share(&std::env::var("VICTORY_AMBIENT_MOST").unwrap_or_default());
        if v > 0.0 { v } else { 4.0 }
    })
}

/// `VICTORY_AMBIENT_LAMPS=<multiple>`: in `keep`, no texel of what the
/// surfaces send out counts for more than this multiple of the screen's
/// slow mean (and never more than the fixed 20 it has without the switch).
/// Unset or 0: only the fixed bound (as before).
///
/// Why (notes\lights-fox2-20261127.md): the fixed bound of 20 is a daytime
/// number (the sky's light is 10 to 30). At night the lit ground is well
/// under 1 and a lamp's bulb or a neon tube far over 20, so one of the 25
/// places the keep reads in a cell that lands on a bulb makes that cell
/// brighter than the lamp's whole pool, and the estimate lights the walls
/// and ground around every lamp on screen with no occlusion: a second,
/// broad light round each lamp, fed back frame after frame. A bound relative
/// to the frame (4 to 8 are the values to try) leaves daytime as it is
/// (the sunlit ground is near the mean) and takes the bulbs out at night.
fn lamps() -> f32 {
    static SET: OnceLock<f32> = OnceLock::new();
    *SET.get_or_init(|| parse_share(&std::env::var("VICTORY_AMBIENT_LAMPS").unwrap_or_default()))
}

/// `VICTORY_AMBIENT_SKY_FILL=<k>[,<vis>]`: a fill for shade that scales with
/// the sky, not with the screen (notes\shade-fill-20261127.md).
///
/// Why: shade was 0.6 to 1% of sunlit (p25/p95 of linear luma) where daylight
/// shade is 10 to 25%, and a flat `constant:2` (run 20261127-192058) left it
/// as dark: the sun is some 30 to 100 in the units of the title's light, the
/// sky's light 10 to 30. The screen-mean floor (`VICTORY_AMBIENT_FLOOR`)
/// failed because the screen's mean is low where shade fills the view.
///
/// The sky's light `S` is taken from the title's own resolve output (where
/// its rays found nothing it is the sky's light, in the title's units, of the
/// hour, outdoors only): its cells between the 70th and the 95th percentile,
/// followed slowly (up in about a second, down in about five, so that walking
/// into shade keeps it). Then in `raise`:
/// - the title's own light there passes up to `k * S * creases` (not only up
///   to `VICTORY_AMBIENT_MOST` times the dark estimate in shade);
/// - the light is no less than `k * S * creases * vis`, `vis` a screen-space
///   openness over 6 m (walls, ceilings and canopies on screen), `vis` (0 to
///   1, 0.5 if not given) its strength, 0 none.
///
/// `k` is 0 to 1 (more is taken as 1: the fill comes back to the title's
/// output, through its history, and must not feed itself). Unset or 0: off,
/// byte for byte as before.
#[derive(Clone, Copy, PartialEq, Debug)]
struct SkyFill {
    k: f32,
    vis: f32,
}

fn parse_sky_fill(set: &str) -> Option<SkyFill> {
    let mut parts = set.split(',').map(|t| t.trim().parse::<f32>().ok().filter(|v| v.is_finite()));
    let k = parts.next().flatten().filter(|v| *v > 0.0)?.min(1.0);
    let vis = parts.next().flatten().map_or(0.5, |v| v.clamp(0.0, 1.0));
    Some(SkyFill { k, vis })
}

fn sky_fill() -> Option<SkyFill> {
    static SET: OnceLock<Option<SkyFill>> = OnceLock::new();
    *SET.get_or_init(|| parse_sky_fill(&std::env::var("VICTORY_AMBIENT_SKY_FILL").unwrap_or_default()))
}

/// How fast the sky's level follows upwards, a share a frame (downwards
/// 0.15 of it).
const SKY_FOLLOW: f32 = 0.05;

/// A positive finite number, else 0.
fn parse_share(set: &str) -> f32 {
    set.trim().parse::<f32>().ok().filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0)
}

fn violet() -> Violet {
    static SET: OnceLock<Violet> = OnceLock::new();
    *SET.get_or_init(|| parse_violet(&std::env::var("VICTORY_AMBIENT_VIOLET").unwrap_or_default()))
}

/// Strength and radius of the creases' shade.
fn shade() -> [f32; 2] {
    static SET: OnceLock<[f32; 2]> = OnceLock::new();
    *SET.get_or_init(|| {
        let mut shade = [1.0, 0.6];
        let set = std::env::var("VICTORY_AMBIENT_SHADE").unwrap_or_default();
        for (to, v) in shade.iter_mut().zip(set.split(',')) {
            if let Ok(v) = v.trim().parse() {
                *to = v;
            }
        }
        shade
    })
}

const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=20, b0), DescriptorTable(SRV(t0)), DescriptorTable(UAV(u0)), UAV(u1), UAV(u2)"
#define CX 64
#define CY 36
#define CELLS (CX * CY)
#define PX 160
#define PY 90
cbuffer Set : register(b0) {
    float level; float constant; float strength; float radius;
    float near; float tan_y; uint width; uint height;
    float follow; float most; float air; float once;
    // `VICTORY_AMBIENT_VIOLET` ([`Violet::word`]): 0 drop, 1 keep, 2 magenta, 3 grey.
    float violet;
    // `VICTORY_AMBIENT_FLOOR` ([`lift`]): the estimate is no less than this
    // share of the screen's slow mean (0: no floor).
    float lift;
    // `VICTORY_AMBIENT_LAMPS` ([`lamps`]): a texel the keep reads counts for
    // no more than this multiple of the slow mean (0: the fixed 20 only).
    float lamps;
    // `VICTORY_AMBIENT_SKY_FILL` ([`sky_fill`]): the share of the sky's light
    // (0: off), the strength of the openness, how fast the sky's level
    // follows upwards.
    float sky; float sky_vis; float sky_follow;
};
Texture2D<float> depth : register(t0);
// Cells: the light they send out (then, at CELLS, the slow mean), from
// CELLS + 1 on where they are, from SHARES on the share of the title's own
// light at each of the 25 places of a cell the keep reads (x; y: written),
// from SKY on the title's resolved light in each cell (a: 1 if any) and at
// SKY + CELLS the sky's level, followed slowly (a: 1 once set).
#define SHARES (2 * CELLS + 1)
#define SKY (SHARES + 25 * CELLS)
RWStructuredBuffer<float4> cells : register(u1);
// Three a point: red, green and blue, each a mean and a direction.
RWStructuredBuffer<float4> points : register(u2);
static const float3 LUMA = float3(0.2126, 0.7152, 0.0722);

// The point seen at a texel, in metres from the eye (x right, y up, z away).
float3 seen(int2 p, float2 size) {
    float d = depth.Load(int3(clamp(p, int2(0, 0), int2(size) - 1), 0));
    float z = min(near / max(d, 1e-7), 1000.0);
    float2 ndc = (float2(p) + 0.5) / size * 2.0 - 1.0;
    return float3(ndc.x * tan_y * size.x / size.y * z, -ndc.y * tan_y * z, z);
}

#ifdef KEEP
RWTexture2D<float3> radiance : register(u0);
[RootSignature(RS)]
[numthreads(8, 4, 1)]
void keep(uint3 at : SV_DispatchThreadID) {
    uint w, h;
    radiance.GetDimensions(w, h);
    // Lamps and glints count, but not for everything: 20, or with `lamps`
    // that multiple of the slow mean (the last frames') if it is less.
    float bound = 20.0;
    float4 slow = cells[CELLS];
    if (lamps > 0.0 && slow.a > 0.0) bound = clamp(lamps * dot(slow.rgb, LUMA), 1e-4, 20.0);
    float3 sum = 0;
    for (uint y = 0; y < 5; y++) for (uint x = 0; x < 5; x++) {
        uint2 p = uint2((float2(at.xy) + (float2(x, y) + 0.5) / 5.0) * float2(w, h) / float2(CX, CY));
        float3 c = max(radiance[p], 0.0);
        c = any(isnan(c)) || any(isinf(c)) ? 0.0 : c;
        c /= max(1.0, dot(c, LUMA) / bound);
        // Not the stand-in's own light, reflected (`once`).
        float4 share = cells[SHARES + (at.y * CX + at.x) * 25 + y * 5 + x];
        sum += once > 0.0 && share.y > 0.0 ? c * saturate(share.x) : c;
    }
    cells[at.y * CX + at.x] = float4(sum / 25.0, 1.0);
}
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void mean() {
    float3 sum = 0;
    for (uint i = 0; i < CELLS; i++) sum += cells[i].rgb;
    float4 was = cells[CELLS];
    float3 now = sum / CELLS;
    cells[CELLS] = float4(was.a > 0.0 ? lerp(was.rgb, now, follow) : now, 1.0);
}
#endif

#ifdef PLACE
[RootSignature(RS)]
[numthreads(8, 4, 1)]
void place(uint3 at : SV_DispatchThreadID) {
    float2 size = float2(width, height);
    float3 p = seen(int2((float2(at.xy) + 0.5) * size / float2(CX, CY)), size);
    cells[CELLS + 1 + at.y * CX + at.x] = float4(p, p.z * p.z);
}
#endif

#ifdef GATHER
[RootSignature(RS)]
[numthreads(8, 2, 1)]
void gather(uint3 at : SV_DispatchThreadID) {
    float2 size = float2(width, height);
    float3 p = seen(int2((float2(at.xy) + 0.5) * size / float2(PX, PY)), size);
    float r2 = 0.25 + 0.0025 * p.z * p.z;
    float whole = 0;
    float3 toward = 0, light = 0, red = 0, green = 0, blue = 0;
    for (uint i = 0; i < CELLS; i++) {
        float4 c = cells[CELLS + 1 + i];
        float3 L = cells[i].rgb;
        float3 d = c.xyz - p;
        float dd = dot(d, d);
        float w = c.w / (dd + r2);
        float3 dir = d / sqrt(dd + 0.25 * r2);
        whole += w;
        toward += w * dir;
        light += w * L;
        red += w * L.r * dir;
        green += w * L.g * dir;
        blue += w * L.b * dir;
    }
    whole = max(whole, 1e-6);
    light /= whole;
    toward /= whole;
    uint at0 = (at.y * PX + at.x) * 3;
    points[at0] = float4(red / whole - light.r * toward, light.r);
    points[at0 + 1] = float4(green / whole - light.g * toward, light.g);
    points[at0 + 2] = float4(blue / whole - light.b * toward, light.b);
}
#endif

#ifdef AIR
RWTexture3D<float3> scattered : register(u0);
// No more than a multiple of the light around: of the room as the last
// seconds showed it, and of the surface seen in this direction (towards a
// window the air outside may be as bright as the sky is).
[RootSignature(RS)]
[numthreads(8, 8, 2)]
void clear_air(uint3 at : SV_DispatchThreadID) {
    uint w, h, d;
    scattered.GetDimensions(w, h, d);
    if (at.x >= w || at.y >= h || at.z >= d) return;
    uint2 q = min(uint2((float2(at.xy) + 0.5) / float2(w, h) * float2(PX, PY)), uint2(PX - 1, PY - 1));
    uint at0 = (q.y * PX + q.x) * 3;
    float3 seen_there = float3(points[at0].w, points[at0 + 1].w, points[at0 + 2].w);
    float far = float(at.z) / float(d);
    float cap = air * lerp(dot(cells[CELLS].rgb, LUMA), dot(seen_there, LUMA), far);
    float3 c = scattered[at];
    float has = dot(c, LUMA);
    if (has > cap) scattered[at] = c * (cap / has);
}
#endif

#ifdef REFLECT
RWTexture2D<float3> reflected : register(u0);
// Each texel of the reflections' image (half the picture's size): the light
// the points around send along the reflected direction, as `raise` takes it
// along the normal; `level` is the share, `constant` the share of the
// title's sky kept, made no brighter than that.
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void reflect_light(uint3 at : SV_DispatchThreadID) {
    uint w, h;
    reflected.GetDimensions(w, h);
    if (at.x >= w || at.y >= h) return;
    float2 size = float2(width, height);
    int2 p = int2((float2(at.xy) + 0.5) * size / float2(w, h));
    float3 c = seen(p, size);
    // Nothing is reflected by the sky.
    if (c.z >= 999.0) return;
    float3 l = seen(p + int2(-1, 0), size), r = seen(p + int2(1, 0), size);
    float3 u = seen(p + int2(0, -1), size), d = seen(p + int2(0, 1), size);
    float3 dx = abs(l.z - c.z) < abs(r.z - c.z) ? c - l : r - c;
    float3 dy = abs(u.z - c.z) < abs(d.z - c.z) ? c - u : d - c;
    float3 n = normalize(cross(dy, dx) + float3(0, 0, -1e-9));
    if (dot(n, c) > 0.0) n = -n;
    float3 v = normalize(c);
    float3 ray = v - 2.0 * dot(v, n) * n;
    float2 g = (float2(p) + 0.5) / size * float2(PX, PY) - 0.5;
    int2 g0 = int2(floor(g));
    float2 f = g - float2(g0);
    float4 sr = 0, sg = 0, sb = 0;
    float sum = 0;
    for (int k = 0; k < 4; k++) {
        int2 q = clamp(g0 + int2(k & 1, k >> 1), int2(0, 0), int2(PX, PY) - 1);
        float z = seen(int2((float2(q) + 0.5) * size / float2(PX, PY)), size).z;
        float2 b = float2(k & 1 ? f.x : 1 - f.x, k >> 1 ? f.y : 1 - f.y);
        float wgt = (b.x * b.y + 1e-3) / (0.02 + abs(z - c.z) / c.z);
        uint at0 = (q.y * PX + q.x) * 3;
        sr += wgt * points[at0];
        sg += wgt * points[at0 + 1];
        sb += wgt * points[at0 + 2];
        sum += wgt;
    }
    float3 all = float3(sr.w, sg.w, sb.w) / sum;
    // Radiance from the first moments: three times the direction's share
    // for an even spread of directions, a little less for a smooth image.
    float3 found = all + 2.0 * float3(dot(sr.xyz, ray), dot(sg.xyz, ray), dot(sb.xyz, ray)) / sum;
    found = clamp(found, 0.1 * all, 3.0 * all);
    found = lerp(found, cells[CELLS].rgb, 0.2) * level;
    found = any(isnan(found)) || any(isinf(found)) ? 0.0 : max(found, 0.0);
    float3 was = reflected[at.xy];
    was = any(isnan(was)) || any(isinf(was)) ? 0.0 : max(was, 0.0);
    float has = dot(was, LUMA);
    was *= min(1.0, dot(found, LUMA) / max(has, 1e-6));
    reflected[at.xy] = lerp(found, was, constant);
}
#endif

#ifdef RAISE
RWTexture2D<uint> light : register(u0);
float3 unpack(uint v) {
    return float3(v & 511, (v >> 9) & 511, (v >> 18) & 511) * exp2(float(v >> 27) - 24.0);
}
uint pack(float3 c) {
    c = clamp(c, 0.0, 65408.0);
    float top = max(c.r, max(c.g, c.b));
    int e = clamp(int(floor(log2(max(top, 1e-9)))) + 16, 0, 31);
    float scale = exp2(float(24 - e));
    if (top * scale >= 511.5) { e = min(e + 1, 31); scale = exp2(float(24 - e)); }
    uint3 m = min(uint3(c * scale + 0.5), 511u);
    return m.r | (m.g << 9) | (m.b << 18) | (uint(e) << 27);
}
float3 clean(float3 was) {
    // Magenta/violet garbage the probes' memory held (green far under red and
    // blue): dropped, as VIctory-Belobug-AMD does (ambient.rs, "Filter magenta
    // garbage probes"). Seen on an RTX 5080 as a purple-blue glow on a lit
    // sheet of paper in the prison cell; not an AMD-only fault.
    bool magenta = was.g < 0.5 * min(was.r, was.b) && max(was.r, was.b) > 0.02;
    // And the bluer kind of it (blue over 2.5x green and over red): left as
    // a faint violet by the line above. The sky's light keeps green above
    // 0.4x blue, sunsets keep blue low, so neither is touched.
    bool bluer = was.b > 2.5 * was.g && was.b > was.r && was.b > 0.02;
    // `VICTORY_AMBIENT_VIOLET`: 0 drop both (as 826ba150), 1 keep (as
    // before it), 2 drop the magenta kind only, 3 both kinds made grey.
    if (violet < 0.5) {
        if (magenta || bluer) was = 0.0;
    } else if (violet < 1.5) {
    } else if (violet < 2.5) {
        if (magenta) was = 0.0;
    } else if (magenta || bluer) {
        was = dot(was, LUMA);
    }
    return was;
}
// `VICTORY_AMBIENT_SKY_FILL`, before the raise: the title's resolved light
// in each of the 64x36 cells, at 4x4 places, leaving out the sky's own
// pixels, what is not a number and the violet garbage.
[RootSignature(RS)]
[numthreads(8, 4, 1)]
void sky_cells(uint3 at : SV_DispatchThreadID) {
    float2 size = float2(width, height);
    float3 sum = 0;
    float n = 0;
    for (uint y = 0; y < 4; y++) for (uint x = 0; x < 4; x++) {
        int2 p = int2((float2(at.xy) + (float2(x, y) + 0.5) / 4.0) * size / float2(CX, CY));
        if (seen(p, size).z >= 999.0) continue;
        // (R9G9B9E5: always a finite number.)
        float3 c = clean(unpack(light[p]));
        c /= max(1.0, dot(c, LUMA) / 1000.0);
        sum += c;
        n += 1.0;
    }
    cells[SKY + at.y * CX + at.x] = n > 0.0 ? float4(sum / n, 1.0) : 0.0;
}
// The sky's level: the cells between the 70th and the 95th percentile of
// their luminance (half-octave bins), so that the title's sky light outdoors
// counts and neither the dark indoors nor a few blocks of probe memory do.
// Followed slowly, up faster than down; kept as it was when less than a
// tenth of the screen is ground (looking at the sky).
uint sky_bin(float l) {
    return uint(clamp(int(floor(2.0 * log2(max(l, 1e-6)))) + 40, 0, 63));
}
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void sky_level() {
    uint hist[64];
    for (uint b = 0; b < 64; b++) hist[b] = 0;
    uint n = 0;
    for (uint i = 0; i < CELLS; i++) {
        float4 c = cells[SKY + i];
        if (c.a > 0.0) {
            hist[sky_bin(dot(c.rgb, LUMA))] += 1;
            n += 1;
        }
    }
    if (n < CELLS / 10) return;
    uint lo = 63, hi = 63, below = 0;
    bool found_lo = false;
    for (uint k = 0; k < 64; k++) {
        below += hist[k];
        if (!found_lo && below * 10 >= n * 7) { lo = k; found_lo = true; }
        if (below * 20 >= n * 19) { hi = k; break; }
    }
    float3 sum = 0;
    float m = 0;
    for (uint j = 0; j < CELLS; j++) {
        float4 c = cells[SKY + j];
        uint at = sky_bin(dot(c.rgb, LUMA));
        if (c.a > 0.0 && at >= lo && at <= hi) {
            sum += c.rgb;
            m += 1.0;
        }
    }
    float3 now = sum / max(m, 1.0);
    float4 was = cells[SKY + CELLS];
    float rate = dot(now, LUMA) > dot(was.rgb, LUMA) ? sky_follow : 0.15 * sky_follow;
    cells[SKY + CELLS] = float4(was.a > 0.0 ? lerp(was.rgb, now, rate) : now, 1.0);
}
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void raise(uint3 at : SV_DispatchThreadID) {
    float2 size = float2(width, height);
    if (at.x >= width || at.y >= height) return;
    int2 p = int2(at.xy);
    float3 c = seen(p, size);
    float3 l = seen(p + int2(-1, 0), size), r = seen(p + int2(1, 0), size);
    float3 u = seen(p + int2(0, -1), size), d = seen(p + int2(0, 1), size);
    float3 dx = abs(l.z - c.z) < abs(r.z - c.z) ? c - l : r - c;
    float3 dy = abs(u.z - c.z) < abs(d.z - c.z) ? c - u : d - c;
    float3 n = normalize(cross(dy, dx) + float3(0, 0, -1e-9));
    if (dot(n, c) > 0.0) n = -n;
    // How open it is (as in beloooo's cd9f78ce).
    float open = 1.0;
    float px = min(radius * size.y / (2.0 * tan_y * c.z), 128.0);
    float noise = frac(52.9829189 * frac(dot(float2(p), float2(0.06711056, 0.00583715))));
    if (strength > 0.0 && px >= 1.5 && c.z < 400.0) {
        float sum = 0.0;
        const int N = 12;
        for (int i = 0; i < N; i++) {
            float a = i * 2.399963 + noise * 6.2831853;
            float2 o = float2(cos(a), sin(a)) * (sqrt((i + 0.5) / N) * px);
            float3 v = seen(p + int2(round(o)), size) - c;
            float vv = dot(v, v);
            float over = dot(v, n) - 0.004 * c.z - 0.005;
            sum += max(over, 0.0) / sqrt(vv + 1e-6) * saturate(1.0 - vv / (radius * radius));
        }
        open = saturate(1.0 - strength * 2.0 * sum / N);
    }
    // `VICTORY_AMBIENT_SKY_FILL`: the sky's level, and how open the place is
    // over 6 m on screen (walls, a ceiling, a canopy).
    float4 sky_at = cells[SKY + CELLS];
    bool fill = sky > 0.0 && sky_at.a > 0.0;
    float3 sky_light = 0.0;
    if (fill) {
        float vis = 1.0;
        float pv = min(6.0 * size.y / (2.0 * tan_y * c.z), 256.0);
        if (sky_vis > 0.0 && pv >= 1.5 && c.z < 400.0) {
            float sum = 0.0;
            const int M = 8;
            for (int i = 0; i < M; i++) {
                float a = i * 2.399963 + noise * 6.2831853 + 1.0;
                float2 o = float2(cos(a), sin(a)) * (sqrt((i + 0.5) / M) * pv);
                float3 v = seen(p + int2(round(o)), size) - c;
                float vv = dot(v, v);
                float over = dot(v, n) - 0.004 * c.z - 0.005;
                sum += max(over, 0.0) / sqrt(vv + 1e-6) * saturate(1.0 - vv / 36.0);
            }
            vis = saturate(1.0 - sky_vis * 2.0 * sum / M);
        }
        sky_light = max(sky_at.rgb, 0.0) * sky * open * vis;
    }
    float3 found;
    if (constant > 0.0) {
        found = float3(1.0, 0.98, 0.94) * constant * open;
        if (fill) found = max(found, sky_light);
        light[p] = pack(found);
        return;
    }
    // Between the four points around, those at its own depth first; which
    // four is dithered a little.
    float2 g = (float2(p) + 0.5) / size * float2(PX, PY) - 0.5 + (noise - 0.5) * 0.5;
    int2 g0 = int2(floor(g));
    float2 f = g - float2(g0);
    float4 sr = 0, sg = 0, sb = 0;
    float sum = 0;
    for (int k = 0; k < 4; k++) {
        int2 q = clamp(g0 + int2(k & 1, k >> 1), int2(0, 0), int2(PX, PY) - 1);
        float z = seen(int2((float2(q) + 0.5) * size / float2(PX, PY)), size).z;
        float2 b = float2(k & 1 ? f.x : 1 - f.x, k >> 1 ? f.y : 1 - f.y);
        float w = (b.x * b.y + 1e-3) / (0.02 + abs(z - c.z) / c.z);
        uint at0 = (q.y * PX + q.x) * 3;
        sr += w * points[at0];
        sg += w * points[at0 + 1];
        sb += w * points[at0 + 2];
        sum += w;
    }
    float3 all = float3(sr.w, sg.w, sb.w) / sum;
    found = all + 1.2 * float3(dot(sr.xyz, n), dot(sg.xyz, n), dot(sb.xyz, n)) / sum;
    found = clamp(found, 0.2 * all, 2.5 * all);
    found = lerp(found, cells[CELLS].rgb, 0.2) * level * open;
    // `VICTORY_AMBIENT_FLOOR`: a covered place whose surroundings on screen
    // are dark (the underside of a house, a porch, a car's side in shade)
    // gets no less than a share of what the whole screen sends out (the
    // sunlit ground and the sky outdoors, the room indoors), shaded by its
    // creases. Sunlit surfaces keep the sun's light on top, so they change
    // little; a dark room's mean is low, so it stays dark.
    if (lift > 0.0) found = max(found, cells[CELLS].rgb * lift * level * open);
    float3 was = clean(unpack(light[p]));
    // What the program left counts as far as it can be true: the sky's light
    // outdoors, not the blocks of other memory.
    float top = max(dot(found, LUMA) * most, 1e-6);
    // `VICTORY_AMBIENT_SKY_FILL`: and up to the share of the sky's level
    // (shaded by the creases), however dark the estimate is in shade.
    if (fill) top = max(top, dot(max(sky_at.rgb, 0.0), LUMA) * sky * open);
    float has = dot(was, LUMA);
    was *= min(1.0, top / max(has, 1e-6));
    float3 now = max(was, found);
    // And no less than that share where it is open (`sky_light`).
    if (fill) now = max(now, sky_light);
    light[p] = pack(now);
    if (once > 0.0) {
        // At the places the next keep reads, the share of the light that is
        // the title's own.
        float2 gc = (float2(p) + 0.5) / size * float2(CX, CY);
        uint2 cell = min(uint2(gc), uint2(CX - 1, CY - 1));
        uint2 k = min(uint2((gc - float2(cell)) * 5.0), uint2(4, 4));
        uint2 q = uint2((float2(cell) + (float2(k) + 0.5) / 5.0) * size / float2(CX, CY));
        if (q.x == uint(p.x) && q.y == uint(p.y)) {
            float share = dot(was, LUMA) / max(dot(now, LUMA), 1e-6);
            cells[SHARES + (cell.y * CX + cell.x) * 25 + k.y * 5 + k.x] = float4(share, 1.0, 0.0, 0.0);
        }
    }
}
#endif
"#;

/// Bytes of the cells' buffer and of the points'.
const CELLS: u64 = 64 * 36;
const CELL_BYTES: u64 = (2 * CELLS + 1 + 25 * CELLS + CELLS + 1) * 16;
const POINT_BYTES: u64 = 160 * 90 * 48;

struct Pass {
    root: ID3D12RootSignature,
    keep: ID3D12PipelineState,
    mean: ID3D12PipelineState,
    place: ID3D12PipelineState,
    gather: ID3D12PipelineState,
    raise: ID3D12PipelineState,
    sky_cells: ID3D12PipelineState,
    sky_level: ID3D12PipelineState,
    air: ID3D12PipelineState,
    reflect: ID3D12PipelineState,
    cells: ID3D12Resource,
    points: ID3D12Resource,
}
// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Pass {}
// SAFETY: as above.
unsafe impl Sync for Pass {}

fn make(device: &ID3D12Device, buffer: impl Fn(u64) -> Option<ID3D12Resource>) -> windows::core::Result<Pass> {
    let mut root: Option<ID3D12RootSignature> = None;
    let mut pipeline = |part: &str, entry| -> windows::core::Result<ID3D12PipelineState> {
        let code = crate::host::compile(&format!("#define {part}\n{SOURCE}"), entry, s!("cs_5_1"))?;
        // SAFETY: the root signature is inside the shader; plain creations.
        unsafe {
            if root.is_none() {
                root = Some(device.CreateRootSignature(0, &code)?);
            }
            let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                ..Default::default()
            };
            device.CreateComputePipelineState(&desc)
        }
    };
    let keep = pipeline("KEEP", s!("keep"))?;
    let mean = pipeline("KEEP", s!("mean"))?;
    let place = pipeline("PLACE", s!("place"))?;
    let gather = pipeline("GATHER", s!("gather"))?;
    let raise = pipeline("RAISE", s!("raise"))?;
    let sky_cells = pipeline("RAISE", s!("sky_cells"))?;
    let sky_level = pipeline("RAISE", s!("sky_level"))?;
    let air = pipeline("AIR", s!("clear_air"))?;
    let reflect = pipeline("REFLECT", s!("reflect_light"))?;
    let made = |bytes| buffer(bytes).ok_or_else(windows::core::Error::empty);
    Ok(Pass {
        root: root.ok_or_else(windows::core::Error::empty)?,
        keep,
        mean,
        place,
        gather,
        raise,
        sky_cells,
        sky_level,
        air,
        reflect,
        cells: made(CELL_BYTES)?,
        points: made(POINT_BYTES)?,
    })
}

fn pass() -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    PASS.get_or_init(|| {
        let host = host()?;
        make(&host.device, |bytes| host.uav_buffer(bytes))
            .inspect_err(|e| tracing::warn!(error = %e, "no stand-in for the indirect light"))
            .ok()
    })
    .as_ref()
}

fn uav_barrier(list: &ID3D12GraphicsCommandList) {
    let barrier = D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE_UAV, ..Default::default() };
    // SAFETY: an open list; the barrier names no resource.
    unsafe { list.ResourceBarrier(&[barrier]) };
}

/// Whether the light of a frame has been kept: the estimate has something
/// to begin with.
static KEPT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// What the passes read and write, as views in the heap the list has set.
pub(crate) struct Views {
    /// The image the title's program just wrote.
    pub(crate) image: D3D12_GPU_DESCRIPTOR_HANDLE,
    /// The scene's depth, for [`Role::Resolve`].
    pub(crate) depth: D3D12_GPU_DESCRIPTOR_HANDLE,
    /// The size of the image, and how many slices it has.
    pub(crate) size: [u32; 2],
    pub(crate) slices: u32,
    /// The size of the depth (the image's but for [`Role::Miss`]).
    pub(crate) depth_size: [u32; 2],
}

/// For the line every ten seconds: what the stand-in for reflections did.
struct Said {
    /// Dispatches of the miss program it followed, frames they were in,
    /// and those it left as they were: of water, and before a frame's
    /// light was kept (or no tables).
    ran: AtomicU64,
    frames: AtomicU64,
    water: AtomicU64,
    not_ready: AtomicU64,
    last_frame: AtomicU64,
    /// Bit 0 opaque surfaces, 1 alpha, 2 water, 3 others.
    layers: AtomicU64,
}

static SAID_MISS: Said = Said {
    ran: AtomicU64::new(0),
    frames: AtomicU64::new(0),
    water: AtomicU64::new(0),
    not_ready: AtomicU64::new(0),
    last_frame: AtomicU64::new(u64::MAX),
    layers: AtomicU64::new(0),
};

/// What came of a dispatch of the miss program, counted for the line.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum MissNote {
    Ran(u32),
    Water,
    NotReady,
}

/// Counts what came of a dispatch of the miss program; every ten seconds an
/// info line says it, so a run shows that the stand-in ran and where.
pub(crate) fn note_miss(note: MissNote) {
    use AtomicOrdering::Relaxed;
    if specular().is_none() {
        return;
    }
    let s = &SAID_MISS;
    match note {
        MissNote::Ran(layer) => {
            s.ran.fetch_add(1, Relaxed);
            s.layers.fetch_or(1 << layer.min(3), Relaxed);
            let frame = crate::frame::current();
            if s.last_frame.swap(frame, Relaxed) != frame {
                s.frames.fetch_add(1, Relaxed);
            }
        }
        MissNote::Water => {
            s.water.fetch_add(1, Relaxed);
        }
        MissNote::NotReady => {
            s.not_ready.fetch_add(1, Relaxed);
        }
    }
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
    let layers = s.layers.swap(0, Relaxed);
    let named: Vec<&str> = [(1, "opaque"), (2, "alpha"), (4, "water"), (8, "other")]
        .iter()
        .filter(|(bit, _)| layers & bit != 0)
        .map(|(_, name)| *name)
        .collect();
    let Specular { share, sky } = specular().unwrap_or(Specular { share: 0.0, sky: 0.0 });
    tracing::info!(
        "a stand-in for reflections (VICTORY_AMBIENT_SPECULAR={share},{sky}) in the last {:.0} s: \
         {} frames, {} dispatches of CS_RayMiss followed (surfaces: {}), each by an estimate along \
         the reflected direction put in right after it (before CS_ResolveScreenSpace); {} of water or the alpha layer \
         and {} before a frame's light was kept left as the title had them",
        now.duration_since(since).as_secs_f32(),
        s.frames.swap(0, Relaxed),
        s.ran.swap(0, Relaxed),
        if named.is_empty() { "none".to_owned() } else { named.join(", ") },
        s.water.swap(0, Relaxed),
        s.not_ready.swap(0, Relaxed),
    );
}

/// After the title's program of that role, in `list` with the program's view
/// heap set. Replaces the list's compute root signature and pipeline; false
/// if it recorded nothing.
pub(crate) fn after(list: &HostList, role: Role, views: &Views) -> bool {
    use std::sync::atomic::Ordering;
    let Some(pass) = pass() else {
        return false;
    };
    // The share of the estimate, and the constant (for reflections: the
    // share of the title's sky kept); the keep runs for either stand-in.
    let (level, constant) = match (role, set(), specular()) {
        (Role::Miss, _, Some(s)) => (s.share, s.sky),
        (Role::Miss, _, None) => return false,
        (Role::Radiance, Set::Off, Some(_)) => (0.0, 0.0),
        (_, Set::Off, _) => return false,
        (_, Set::Estimate(level), _) => (level, 0.0f32),
        (_, Set::Constant(level), _) => (0.0, level),
    };
    let estimate = role == Role::Miss || constant == 0.0;
    if role != Role::Radiance && estimate && !KEPT.load(Ordering::Relaxed) {
        if role == Role::Miss {
            note_miss(MissNote::NotReady);
        }
        return false;
    }
    if role == Role::Air && (constant > 0.0 || air() == 0.0) {
        return false;
    }
    static SAID: Mutex<u32> = Mutex::new(0);
    {
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if *said < 5 {
            *said += 1;
            tracing::info!(
                ?role,
                size = ?views.size,
                level,
                constant,
                violet = ?violet(),
                floor = lift(),
                most = most(),
                lamps = lamps(),
                sky_fill = ?sky_fill(),
                "a stand-in for the indirect light"
            );
        }
    }
    list.keep(&pass.cells);
    list.keep(&pass.points);
    let [strength, radius] = shade();
    let floats = [level, constant, strength, radius, 0.1, 0.45];
    let mut words = [0u32; 20];
    for (to, v) in words.iter_mut().zip(floats) {
        *to = v.to_bits();
    }
    words[6] = views.depth_size[0];
    words[7] = views.depth_size[1];
    words[8] = 0.04f32.to_bits();
    words[9] = most().to_bits();
    words[10] = air().to_bits();
    words[11] = if once() { 1.0f32 } else { 0.0 }.to_bits();
    words[12] = violet().word().to_bits();
    words[13] = lift().to_bits();
    words[14] = lamps().to_bits();
    let sky = sky_fill();
    if let Some(SkyFill { k, vis }) = sky {
        words[15] = k.to_bits();
        words[16] = vis.to_bits();
        words[17] = SKY_FOLLOW.to_bits();
    }
    let l = &list.list;
    let metered = crate::host::cardmeter::inside(list);
    // SAFETY: an open list with the heap of the views set; the title's
    // program has just used both views, so their textures are in the states
    // these views need; buffers the list keeps.
    unsafe {
        uav_barrier(l);
        l.SetComputeRootSignature(&pass.root);
        l.SetComputeRoot32BitConstants(0, words.len() as u32, words.as_ptr().cast(), 0);
        l.SetComputeRootDescriptorTable(1, views.depth);
        l.SetComputeRootDescriptorTable(2, views.image);
        l.SetComputeRootUnorderedAccessView(3, pass.cells.GetGPUVirtualAddress());
        l.SetComputeRootUnorderedAccessView(4, pass.points.GetGPUVirtualAddress());
        let run = |pso: &ID3D12PipelineState, x, y, z| {
            l.SetPipelineState(pso);
            l.Dispatch(x, y, z);
            uav_barrier(l);
        };
        match role {
            Role::Radiance => {
                run(&pass.keep, 8, 9, 1);
                run(&pass.mean, 1, 1, 1);
                KEPT.store(true, Ordering::Relaxed);
            }
            Role::Air => run(&pass.air, views.size[0].div_ceil(8), views.size[1].div_ceil(8), views.slices.div_ceil(2)),
            Role::Resolve => {
                if constant == 0.0 {
                    run(&pass.place, 8, 9, 1);
                    run(&pass.gather, 20, 45, 1);
                }
                if sky.is_some() {
                    // The sky's level from what the title's program just
                    // wrote, before the raise changes it.
                    run(&pass.sky_cells, 8, 9, 1);
                    run(&pass.sky_level, 1, 1, 1);
                }
                run(&pass.raise, views.size[0].div_ceil(8), views.size[1].div_ceil(8), 1);
            }
            Role::Miss => {
                // The points afresh, from this frame's depth: the diffuse
                // stand-in makes them later in the frame.
                run(&pass.place, 8, 9, 1);
                run(&pass.gather, 20, 45, 1);
                run(&pass.reflect, views.size[0].div_ceil(8), views.size[1].div_ceil(8), 1);
            }
        }
    }
    crate::host::cardmeter::inside_end(list, metered, crate::host::cardmeter::Kind::Ambient);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings() {
        assert_eq!(parse(""), Set::Off);
        assert_eq!(parse("off"), Set::Off);
        assert_eq!(parse("0"), Set::Off);
        assert_eq!(parse("0.8"), Set::Estimate(0.8));
        assert_eq!(parse("constant:0.3"), Set::Constant(0.3));
        assert_eq!(parse("constant:nan"), Set::Off);
    }

    #[test]
    fn specular_settings() {
        assert_eq!(parse_specular(""), None);
        assert_eq!(parse_specular("0"), None);
        assert_eq!(parse_specular("off"), None);
        assert_eq!(parse_specular("1"), Some(Specular { share: 1.0, sky: 0.0 }));
        assert_eq!(parse_specular("0.6, 0.25"), Some(Specular { share: 0.6, sky: 0.25 }));
        assert_eq!(parse_specular("0.6,7"), Some(Specular { share: 0.6, sky: 1.0 }));
        assert_eq!(parse_specular("0.6,x"), Some(Specular { share: 0.6, sky: 0.0 }));
    }

    #[test]
    fn violet_settings() {
        assert_eq!(parse_violet(""), Violet::Drop);
        assert_eq!(parse_violet("drop"), Violet::Drop);
        assert_eq!(parse_violet("nonsense"), Violet::Drop);
        assert_eq!(parse_violet("keep"), Violet::Keep);
        assert_eq!(parse_violet(" KEEP "), Violet::Keep);
        assert_eq!(parse_violet("0"), Violet::Keep);
        assert_eq!(parse_violet("magenta"), Violet::Magenta);
        assert_eq!(parse_violet("grey"), Violet::Grey);
        assert_eq!(parse_violet("gray"), Violet::Grey);
        // The words the raise compares with (0 drop, 1 keep, 2 magenta, 3 grey).
        assert_eq!(
            [Violet::Drop, Violet::Keep, Violet::Magenta, Violet::Grey].map(Violet::word),
            [0.0, 1.0, 2.0, 3.0]
        );
        // The root signature and the words sent agree on 20 constants (18 used, the
        // constant buffer padded to whole rows of four).
        assert!(SOURCE.contains("num32BitConstants=20"));
    }

    #[test]
    fn floor_and_most_settings() {
        assert_eq!(parse_share(""), 0.0);
        assert_eq!(parse_share("0.5"), 0.5);
        assert_eq!(parse_share(" 1 "), 1.0);
        assert_eq!(parse_share("-1"), 0.0);
        assert_eq!(parse_share("nan"), 0.0);
        assert_eq!(parse_share("x"), 0.0);
        // The floor is word 13 of the constants, after `violet`.
        assert!(SOURCE.contains("float violet;"));
        assert!(SOURCE.contains("float lift;"));
        let at = |name: &str| SOURCE.find(name).unwrap();
        assert!(at("float violet;") < at("float lift;"));
    }

    /// `VICTORY_AMBIENT_LAMPS`: word 14, after the floor; still within the 16
    /// root constants; the keep bounds by it only when it is set.
    #[test]
    fn lamps_setting() {
        assert_eq!(parse_share("6"), 6.0);
        assert_eq!(parse_share("0"), 0.0);
        let at = |name: &str| SOURCE.find(name).unwrap();
        assert!(at("float lift;") < at("float lamps;"));
        assert!(at("float lamps;") < at("};"));
        assert!(SOURCE.contains("num32BitConstants=20"));
        assert!(SOURCE.contains("if (lamps > 0.0 && slow.a > 0.0)"));
        assert!(SOURCE.contains("dot(c, LUMA) / bound"));
    }

    /// `VICTORY_AMBIENT_SKY_FILL=<k>[,<vis>]`: parse, the words (15 to 17,
    /// after `lamps`, within the 20 root constants), the cells' room for it,
    /// and that the raise uses it only when set.
    #[test]
    fn sky_fill_settings() {
        assert_eq!(parse_sky_fill(""), None);
        assert_eq!(parse_sky_fill("0"), None);
        assert_eq!(parse_sky_fill("off"), None);
        assert_eq!(parse_sky_fill("-0.5"), None);
        assert_eq!(parse_sky_fill("nan"), None);
        assert_eq!(parse_sky_fill("0.5"), Some(SkyFill { k: 0.5, vis: 0.5 }));
        assert_eq!(parse_sky_fill(" 0.3 , 0 "), Some(SkyFill { k: 0.3, vis: 0.0 }));
        assert_eq!(parse_sky_fill("0.3,1"), Some(SkyFill { k: 0.3, vis: 1.0 }));
        assert_eq!(parse_sky_fill("0.3,4"), Some(SkyFill { k: 0.3, vis: 1.0 }));
        assert_eq!(parse_sky_fill("0.3,x"), Some(SkyFill { k: 0.3, vis: 0.5 }));
        // More than 1 is taken as 1 (the fill must not feed itself).
        assert_eq!(parse_sky_fill("3"), Some(SkyFill { k: 1.0, vis: 0.5 }));
        let at = |name: &str| SOURCE.find(name).unwrap();
        assert!(at("float lamps;") < at("float sky;"));
        assert!(at("float sky;") < at("float sky_vis;"));
        assert!(at("float sky_vis;") < at("float sky_follow;"));
        assert!(at("float sky_follow;") < at("};"));
        // 18 words: level .. lamps (15), sky, sky_vis, sky_follow; the root
        // signature has 20 (whole rows of four) and the host sends 20.
        let block = &SOURCE[at("cbuffer Set")..at("};")];
        let words = block.matches("float ").count() + block.matches("uint ").count();
        assert_eq!(words, 18);
        assert!(SOURCE.contains("num32BitConstants=20"));
        // The cells' buffer has room for the sky's cells and its level.
        assert_eq!(CELL_BYTES, (2 * CELLS + 1 + 25 * CELLS + CELLS + 1) * 16);
        assert!(SOURCE.contains("#define SKY (SHARES + 25 * CELLS)"));
        // Off (sky 0): the raise neither bounds nor fills by it.
        assert!(SOURCE.contains("bool fill = sky > 0.0 && sky_at.a > 0.0;"));
        assert!(SOURCE.contains("if (fill) top = max(top,"));
        assert!(SOURCE.contains("if (fill) now = max(now, sky_light);"));
        assert!(SKY_FOLLOW > 0.0 && SKY_FOLLOW < 1.0);
    }

    #[test]
    fn roles_by_name() {
        assert_eq!(role(b"..CS_ScreenProbes_TemporalResolve_a911b49c_Wrapped.."), Some(Role::Resolve));
        assert_eq!(role(b"..CS_CacheScreenSpaceRadiance_eed2fc35.."), Some(Role::Radiance));
        assert_eq!(role(b"CS_AccumulateLocalLightInscatteringVolume_7e2f5eef"), Some(Role::Air));
        assert_eq!(role(b"CS_TemporalResolve"), None);
        assert_eq!(role(b"..CS_RayMiss_de6b91a6_Wrapped.."), Some(Role::Miss));
        assert_eq!(role(b"..CS_RayMiss_Volumetrics_3c5d8c00_Wrapped.."), None);
        assert_eq!(role(b"..CS_ScreenProbe_RayMiss_80a88544_Wrapped.."), None);
    }

    /// The keep and raise as they act on the light, frame after frame, for
    /// surfaces that send out `a` of the light they get and the title's own
    /// light `title` on each (`VICTORY_AMBIENT_ONCE`'s model): the light it
    /// settles at on each surface.
    fn settle(level: f32, a: f32, title: &[f32], once: bool) -> Vec<f32> {
        let mut light = title.to_vec();
        let mut share = vec![1.0f32; title.len()];
        for _ in 0..500 {
            // Keep: what the surfaces sent out (the frame before), counted by
            // the share of the title's own light there with `once`.
            let sent: f32 = light
                .iter()
                .zip(&share)
                .map(|(l, s)| a * l * if once { *s } else { 1.0 })
                .sum::<f32>()
                / title.len() as f32;
            // Raise: never below the title's own light.
            for (i, t) in title.iter().enumerate() {
                light[i] = t.max(level * sent);
                share[i] = t / light[i].max(1e-6);
            }
        }
        light
    }

    /// Without it the stand-in's own light comes back to it: a lit wall and a
    /// dark one settle at `level a t / 2 / (1 - level a / 2)` on the dark one,
    /// a third more than one bounce at walls that send out 0.6, three
    /// quarters more at 0.9. With it, one bounce of the title's light.
    #[test]
    fn once_is_one_bounce_of_the_titles_light() {
        for a in [0.6f32, 0.9] {
            let one_bounce = 0.8 * a * 1.0 / 2.0;
            let fed = settle(0.8, a, &[1.0, 0.0], false)[1];
            let once = settle(0.8, a, &[1.0, 0.0], true)[1];
            assert!(
                (fed - one_bounce / (1.0 - 0.8 * a / 2.0)).abs() < 1e-4,
                "a={a}: fed back {fed}"
            );
            assert!((once - one_bounce).abs() < 1e-4, "a={a}: once {once}");
            assert!(fed > 1.3 * once);
        }
        // Where the title's light is above the estimate nothing changes.
        assert_eq!(settle(0.8, 0.6, &[1.0, 1.0], true), vec![1.0, 1.0]);
    }

    /// The passes compile with the system's compiler and the host takes them.
    #[test]
    fn the_passes_build() {
        let Some(host) = host() else {
            return;
        };
        make(&host.device, |bytes| host.uav_buffer(bytes)).expect("the passes");
    }
}
