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
//!
//! Interiors (`docs/findings-2026-11.md`), all off by default:
//! - `VICTORY_AMBIENT_ROOM=<strength>[,<radius>]`: a wider occlusion (1 m)
//!   on the estimate and the fills, and on the reflection estimate
//!   ([`room`]);
//! - `VICTORY_AMBIENT_INDOOR=<share>`: the sky's fill and the title's own
//!   sky light only where the sky is seen ([`indoor`]);
//! - `VICTORY_AMBIENT_SPECULAR_BOUND=<multiple>`: reflections no brighter
//!   than a multiple of the screen's light, also where the stand-in for
//!   reflections cannot run ([`spec_bound`]).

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
    (set() != Set::Off || specular().is_some() || spec_bound() > 0.0) && !crate::pipeline::builder_runs()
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
/// Why (`docs/findings-2026-11.md`): the fixed bound of 20 is a daytime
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
/// the sky, not with the screen (`docs/findings-2026-11.md`).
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

/// `VICTORY_AMBIENT_ROOM=<strength>[,<radius in metres>]`: a second, wider
/// occlusion from the scene's depth (8 samples, the same horizon test as the
/// creases, radius 1 m if not given; r25 had 2 m), on the estimate only (and, with
/// `VICTORY_AMBIENT_SPECULAR`, on the reflection estimate). Strength 0 to 1
/// (more is 1): at 1 the estimate keeps no less than 0.4 of itself
/// (`ROOM_LEAST`); faded out from 30 to 60 m. Unset or 0: off, as before.
///
/// Why (shop interior, run 20261128-025448 80-110 s): the estimate weighs
/// all of the room's cells about alike (each counts for about the share of
/// the view it covers), so every point of a room gets about the room's mean;
/// the only occlusion is the creases' (0.6 m). On the console the title's
/// rays hit the shelves, the counter and the walls around a point: darker
/// under and beside them, in corners and behind objects. This is that part
/// of it that the depth on screen can tell.
///
/// First version (r25, run 20261128-032058): unbounded, and on the fills
/// and the title's own light as well; with the creases it took faces to
/// black round the eyes, the nose and under the chin, and far house fronts
/// under their eaves.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Room {
    strength: f32,
    radius: f32,
}

fn parse_room(set: &str) -> Option<Room> {
    let mut parts = set.split(',').map(|t| t.trim().parse::<f32>().ok().filter(|v| v.is_finite()));
    let strength = parts.next().flatten().filter(|v| *v > 0.0)?.min(1.0);
    let radius = parts.next().flatten().filter(|v| *v > 0.0).map_or(1.0, |v| v.clamp(0.25, 8.0));
    Some(Room { strength, radius })
}

fn room() -> Option<Room> {
    static SET: OnceLock<Option<Room>> = OnceLock::new();
    *SET.get_or_init(|| parse_room(&std::env::var("VICTORY_AMBIENT_ROOM").unwrap_or_default()))
}

/// `VICTORY_AMBIENT_INDOOR=<share>`: indoors, neither the sky's fill
/// (`VICTORY_AMBIENT_SKY_FILL`) nor the title's own light above the
/// estimate. Unset or 0: off, as before. `<share>` is the share of a
/// point's surroundings on screen that must be sky for it to count as open
/// (0.2 if 1 or more is given; 0.1 to 0.3 are the values to try).
///
/// Why: with the title's rays finding nothing, its probes give the sky's
/// light wherever they miss, and in a room they all miss (with
/// `VICTORY_ACTIVATE_RAYS=1` they are traced every frame); the sky's fill
/// takes its level from that light and drifts down slowly. Both light a
/// room evenly. Two measures say where the sky is:
/// - the screen: the share of it that is sky (6% or more: outdoors) or
///   ground over 40 m away (13% or more: a street under trees, the aerial
///   views), up in about half a second, down in about five; and a point
///   over 25 m away is open by 50 m;
/// - each point: the share of the cells around it, by the part of its view
///   they cover, that are sky (taken with the estimate, by its normal), so
///   that a window's light still comes in.
/// The fill is scaled by the larger of the two, and the title's own light
/// passes up to `VICTORY_AMBIENT_MOST` times the estimate outdoors, up to
/// the estimate indoors.
fn indoor() -> f32 {
    static SET: OnceLock<f32> = OnceLock::new();
    *SET.get_or_init(|| parse_indoor(&std::env::var("VICTORY_AMBIENT_INDOOR").unwrap_or_default()))
}

fn parse_indoor(set: &str) -> f32 {
    let v = parse_share(set);
    if v >= 1.0 { 0.2 } else { v }
}

/// `VICTORY_AMBIENT_SPECULAR_BOUND=<multiple>`: the reflected light of rays
/// that found nothing is no brighter than this multiple of the screen's
/// slow mean (the light all visible surfaces send out). Unset or 0: off.
///
/// Why (shop interior, run 20261128-025448): from 80 s on, every opaque
/// dispatch of `CS_RayMiss` (06bb6e728c7c99bf) in the shop bound no depth
/// the stand-in for reflections could use ("0 frames ... 178 before a
/// frame's light was kept"; "a miss program whose rays' image or depth was
/// not found": a 1x1 texture at the depth's place), so the floor kept the
/// title's sky light from its cube maps (10 to 30 against 0.01 to 0.1 for
/// a room): white, bluish patches wherever the floor is glossy. With this
/// switch:
/// - where the stand-in cannot run (no depth), or with no stand-in at all
///   (`VICTORY_AMBIENT_SPECULAR` unset), the title's miss light is scaled
///   down to the bound (no depth needed);
/// - where it runs, its estimate is bounded the same way.
/// 10 is the value to try (r25 had 3: the floor's wet, darker patches then
/// reflected too little and read as dark blotches): outdoors the screen's
/// mean holds the sky, so the sky's reflection keeps its light. With
/// `VICTORY_AMBIENT_INDOOR`, indoors the bounded light takes the room's
/// colour instead of the sky's blue.
fn spec_bound() -> f32 {
    static SET: OnceLock<f32> = OnceLock::new();
    *SET.get_or_init(|| parse_share(&std::env::var("VICTORY_AMBIENT_SPECULAR_BOUND").unwrap_or_default()))
}

/// `VICTORY_AMBIENT_GROUND=<share>`: light from below, for surfaces that
/// face down or sideways: awning undersides, soffits, walls and faces in
/// shade, a room's ceiling and walls over its lit floor. Unset or 0: off.
/// 1 is the value to try (0.5 to 1).
///
/// Why (`docs/findings-2026-11.md`, 04 and 05): awning undersides
/// were black (p10 0; the console's 22 to 30), faces in shade grey where the
/// console's are warm from the sunlit pavement. The estimate takes one
/// direction a point (first-order), and next to the sky's light the
/// ground's is lost for a surface facing down; the sky's fill gives such a
/// surface nothing (it sees no sky). Here each point also keeps the light
/// of the cells below it (by the scene's up, found from the ground on
/// screen), by their nearness; a surface gets `share` times that by how much
/// of the lower half it faces ((1 - n.up) / 2). With it the creases' shade
/// never takes more than 0.65 off (a corner is half open, not black).
fn ground() -> f32 {
    static SET: OnceLock<f32> = OnceLock::new();
    *SET.get_or_init(|| parse_share(&std::env::var("VICTORY_AMBIENT_GROUND").unwrap_or_default()).min(2.0))
}

/// `VICTORY_AMBIENT_SPECULAR_LOCAL=<multiple>`: the reflection estimate is
/// no brighter than this multiple of the diffuse light around the point,
/// and takes none of the screen's mean. Unset or 0: off. 2 is the value to
/// try.
///
/// Why (42.png, r26): white trims in deep shade under an awning glowed near
/// white alike on every face. The reflection estimate took a fifth of the
/// screen's mean (outdoors, the sky's light) on every surface, however
/// enclosed, and the bound by the screen's light let that through.
fn spec_local() -> f32 {
    static SET: OnceLock<f32> = OnceLock::new();
    *SET.get_or_init(|| parse_share(&std::env::var("VICTORY_AMBIENT_SPECULAR_LOCAL").unwrap_or_default()))
}

/// `VICTORY_AMBIENT_EDGE=1`: the estimate between the points is not taken
/// across a depth edge (a point a tenth of the depth nearer or farther); a
/// texel with all four across one takes the nearest in depth of the 4x4
/// around. Unset: as before.
///
/// Why (43.png, r26 cutscene): a fixed white speckle along a door's frame
/// and Jason's hair against a bright window. The four points around a texel
/// are dithered, and at an edge some texels took points of the far side
/// (the sunlit outdoors), weighed down but not out.
fn edge() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_AMBIENT_EDGE").is_some_and(|v| v == "1"))
}

/// `VICTORY_AMBIENT_SPECULAR_SKY=<share>`: with the stand-in for reflections
/// (`VICTORY_AMBIENT_SPECULAR`), where the reflected direction is open to
/// the sky, keep up to `share` (0 to 1) of the title's own light of rays
/// that found nothing (its sky and probe light) instead of cutting it down
/// to the estimate. Unset or 0: off. 1 is the value to try.
///
/// Why (`docs/findings-2026-11.md`, "Car paint"): with
/// `VICTORY_AMBIENT_SPECULAR=1,0` every reflection the screen-space march
/// does not resolve is the screen-average estimate, and the title's sky is
/// capped at it: car paint is matte where the console's clear coat shows
/// the sky. How open the direction is comes from the share of sky cells
/// around the point (`gather`), taken along the reflected ray; the kept light
/// is bounded by `VICTORY_AMBIENT_SPECULAR_BOUND` and shaded by
/// `VICTORY_AMBIENT_ROOM`, so trims under an awning and the shop's floor
/// (no sky around) stay as they are.
fn spec_sky() -> f32 {
    static SET: OnceLock<f32> = OnceLock::new();
    *SET.get_or_init(|| parse_share(&std::env::var("VICTORY_AMBIENT_SPECULAR_SKY").unwrap_or_default()).min(1.0))
}

/// Whether the miss program's output is only to be bounded
/// ([`bound_miss`]): the bound is set, and there is no stand-in for
/// reflections or it cannot run (no depth found).
pub(crate) fn miss_bound_wanted(depth_found: bool) -> bool {
    spec_bound() > 0.0 && (specular().is_none() || !depth_found)
}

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
#define RS "RootConstants(num32BitConstants=28, b0), DescriptorTable(SRV(t0)), DescriptorTable(UAV(u0)), UAV(u1), UAV(u2)"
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
    // `VICTORY_AMBIENT_ROOM` ([`room`]): the wider occlusion's strength (0:
    // off) and radius; `VICTORY_AMBIENT_SPECULAR_BOUND` ([`spec_bound`]):
    // reflections no brighter than this multiple of the slow mean (0: off);
    // `VICTORY_AMBIENT_INDOOR` ([`indoor`]): the share of sky around a point
    // that makes it open (0: off).
    float room; float room_radius; float spec_bound; float indoor;
    // `VICTORY_AMBIENT_GROUND` ([`ground`]): the share of the light from
    // below (0: off); `VICTORY_AMBIENT_SPECULAR_LOCAL` ([`spec_local`]):
    // reflections no brighter than this multiple of the light around the
    // point (0: off); `VICTORY_AMBIENT_EDGE` ([`edge`]): 1 the points are
    // not taken across a depth edge; `VICTORY_AMBIENT_SPECULAR_SKY`
    // ([`spec_sky`]): how much of the title's own reflected light is kept
    // where the reflected direction is open to the sky (0: off).
    float ground; float spec_local; float edge; float spec_sky;
};
Texture2D<float> depth : register(t0);
// Cells: the light they send out (then, at CELLS, the slow mean), from
// CELLS + 1 on where they are, from SHARES on the share of the title's own
// light at each of the 25 places of a cell the keep reads (x; y: written),
// from SKY on the title's resolved light in each cell (a: 1 if any) and at
// SKY + CELLS the sky's level, followed slowly (a: 1 once set), and at
// OUTDOORS how much the screen shows the sky, followed slowly (x; a: 1 once
// set; `VICTORY_AMBIENT_INDOOR`).
#define SHARES (2 * CELLS + 1)
#define SKY (SHARES + 25 * CELLS)
#define OUTDOORS (SKY + CELLS + 1)
// The scene's up, in the eye's space, from the ground on screen, followed
// slowly (`VICTORY_AMBIENT_GROUND`; a: 1 once set).
#define UP (OUTDOORS + 1)
RWStructuredBuffer<float4> cells : register(u1);
// Three a point: red, green and blue, each a mean and a direction; from
// SKYPT on, one a point: the share of the sky around it (w) and its
// direction (`VICTORY_AMBIENT_INDOOR`).
#define SKYPT (3 * PX * PY)
// From GRDPT on, one a point: the light from below it (rgb) and the share
// of its surroundings below it (a) (`VICTORY_AMBIENT_GROUND`).
#define GRDPT (4 * PX * PY)
// A point's depth this far from the texel's (a share of it) is across an
// edge (`VICTORY_AMBIENT_EDGE`).
#define EDGE_REL 0.1
// `VICTORY_AMBIENT_GROUND`: the creases never take more than this share off
// (a corner is half open, not black: awning undersides and soffits went to
// 0, r26 311 s and r25 481 s).
#define CREASE_LEAST 0.35
float3 scene_up() {
    float4 u = cells[UP];
    float3 v = u.a > 0.0 && !any(isnan(u.xyz)) ? u.xyz : float3(0.0, 1.0, 0.0);
    return v / max(length(v), 1e-6);
}
RWStructuredBuffer<float4> points : register(u2);
static const float3 LUMA = float3(0.2126, 0.7152, 0.0722);

// The point seen at a texel, in metres from the eye (x right, y up, z away).
float3 seen(int2 p, float2 size) {
    float d = depth.Load(int3(clamp(p, int2(0, 0), int2(size) - 1), 0));
    float z = min(near / max(d, 1e-7), 1000.0);
    float2 ndc = (float2(p) + 0.5) / size * 2.0 - 1.0;
    return float3(ndc.x * tan_y * size.x / size.y * z, -ndc.y * tan_y * z, z);
}

// `VICTORY_AMBIENT_ROOM`: how open a point is over `reach` metres (the
// creases' horizon test, 8 samples), 1 where nothing on screen rises over
// its plane. `turn` turns the samples' spiral off the creases' one.
// Never under ROOM_LEAST (it is a share of the estimate, not a shadow: run
// 20261128-032058 had faces black round the eyes, the nose and under the
// chin, where it reached 0 times the creases), and faded out from 30 to
// 60 m (from afar a few pixels span the reach and the plane's bias is
// metres: house fronts under their eaves went black in the flyover).
#define ROOM_LEAST 0.4
float wide_open(int2 p, float3 c, float3 n, float2 size, float noise, float reach, float strength, float turn) {
    float pr = min(reach * size.y / (2.0 * tan_y * max(c.z, 0.01)), 256.0);
    strength = saturate(strength) * saturate((60.0 - c.z) / 30.0);
    float result = 1.0;
    if (strength > 0.0 && pr >= 1.5 && c.z < 400.0) {
        float sum = 0.0;
        const int R = 8;
        for (int i = 0; i < R; i++) {
            float a = i * 2.399963 + noise * 6.2831853 + turn;
            float2 o = float2(cos(a), sin(a)) * (sqrt((i + 0.5) / R) * pr);
            float3 v = seen(p + int2(round(o)), size) - c;
            float vv = dot(v, v);
            float over = dot(v, n) - 0.004 * c.z - 0.005;
            sum += max(over, 0.0) / sqrt(vv + 1e-6) * saturate(1.0 - vv / max(reach * reach, 1e-4));
        }
        float occluded = saturate(2.0 * sum / R);
        result = 1.0 - (1.0 - ROOM_LEAST) * strength * occluded;
    }
    return isnan(result) ? 1.0 : clamp(result, ROOM_LEAST, 1.0);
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
    // `VICTORY_AMBIENT_INDOOR`: the cells that are sky (as far as the depth
    // goes), weighed alike.
    float open_sky = 0;
    float3 sky_dir = 0;
    // `VICTORY_AMBIENT_GROUND`: the cells below the point (by the scene's
    // up), each by how far below it they are.
    float3 up = scene_up();
    float3 below = 0;
    float below_w = 0;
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
        if ((indoor > 0.0 || spec_sky > 0.0) && c.z >= 999.0) {
            open_sky += w;
            sky_dir += w * dir;
        }
        if (ground > 0.0 && c.z < 999.0) {
            float down = saturate(-dot(dir, up));
            below += w * down * L;
            below_w += w * down;
        }
    }
    whole = max(whole, 1e-6);
    light /= whole;
    toward /= whole;
    uint at0 = (at.y * PX + at.x) * 3;
    points[at0] = float4(red / whole - light.r * toward, light.r);
    points[at0 + 1] = float4(green / whole - light.g * toward, light.g);
    points[at0 + 2] = float4(blue / whole - light.b * toward, light.b);
    if (indoor > 0.0 || spec_sky > 0.0) {
        open_sky /= whole;
        points[SKYPT + at.y * PX + at.x] = float4(sky_dir / whole - open_sky * toward, open_sky);
    }
    if (ground > 0.0) {
        float3 b = below / max(below_w, 1e-6);
        b = any(isnan(b)) || any(isinf(b)) ? 0.0 : max(b, 0.0);
        points[GRDPT + at.y * PX + at.x] = float4(b, below_w / whole);
    }
}
// `VICTORY_AMBIENT_GROUND`: the scene's up, from the cells' points (`place`):
// the mean normal of the cells whose normal points up within some 70
// degrees of the eye's up, followed slowly; kept when under 30 are found
// (looking at the sky, a wall).
float3 cell_point(int x, int y) {
    return cells[CELLS + 1 + clamp(y, 0, CY - 1) * CX + clamp(x, 0, CX - 1)].xyz;
}
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void scene_up_level() {
    float3 sum = 0;
    float count = 0;
    for (int y = 0; y < CY - 1; y++) for (int x = 0; x < CX - 1; x++) {
        float3 p = cell_point(x, y), px = cell_point(x + 1, y), py = cell_point(x, y + 1);
        if (p.z >= 999.0 || px.z >= 999.0 || py.z >= 999.0) continue;
        float3 a = px - p, b = py - p;
        if (abs(a.z) > 0.25 * p.z || abs(b.z) > 0.25 * p.z) continue;
        float3 nrm = cross(a, b);
        float len = length(nrm);
        if (len < 1e-8) continue;
        nrm /= len;
        if (dot(nrm, p) > 0.0) nrm = -nrm;
        if (nrm.y > 0.35) {
            sum += nrm;
            count += 1.0;
        }
    }
    if (count < 30.0) return;
    float3 now = sum / max(length(sum), 1e-6);
    float4 was = cells[UP];
    float3 up = was.a > 0.0 && !any(isnan(was.xyz)) ? lerp(was.xyz, now, 0.1) : now;
    cells[UP] = float4(up / max(length(up), 1e-6), 1.0);
}
#endif

#ifdef AIR
RWTexture3D<float3> scattered : register(u0);
#define AIR_INDOORS 0.25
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
    // `VICTORY_AMBIENT_INDOOR`: indoors the air holds the probes' sky light
    // too (blue-grey haze over the shop, run 20261128-032058 331-361 s):
    // a quarter of the bound there, and the room's colour, not the sky's.
    float outdoors = 1.0;
    if (indoor > 0.0) {
        float4 shown = cells[OUTDOORS];
        outdoors = shown.a > 0.0 && !isnan(shown.x) ? saturate(shown.x) : 1.0;
        cap *= lerp(AIR_INDOORS, 1.0, outdoors);
    }
    float has = dot(c, LUMA);
    if (outdoors < 1.0) {
        c = any(isnan(c)) || any(isinf(c)) ? 0.0 : max(c, 0.0);
        has = dot(c, LUMA);
        float3 room = max(cells[CELLS].rgb, 0.0);
        float3 tint = room / max(dot(room, LUMA), 1e-6);
        c = lerp(tint * has, c, outdoors);
        scattered[at] = c * min(1.0, cap / max(has, 1e-6));
    } else if (has > cap) scattered[at] = c * (cap / has);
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
    float4 sr = 0, sg = 0, sb = 0, ss = 0;
    float sum = 0;
    for (int k = 0; k < 4; k++) {
        int2 q = clamp(g0 + int2(k & 1, k >> 1), int2(0, 0), int2(PX, PY) - 1);
        float z = seen(int2((float2(q) + 0.5) * size / float2(PX, PY)), size).z;
        float2 b = float2(k & 1 ? f.x : 1 - f.x, k >> 1 ? f.y : 1 - f.y);
        float rel = abs(z - c.z) / c.z;
        float wgt = (b.x * b.y + 1e-3) / (0.02 + rel);
        // `VICTORY_AMBIENT_EDGE`: not across a depth edge (unless all are).
        if (edge > 0.0 && rel >= EDGE_REL) wgt *= 1e-4;
        uint at0 = (q.y * PX + q.x) * 3;
        sr += wgt * points[at0];
        sg += wgt * points[at0 + 1];
        sb += wgt * points[at0 + 2];
        if (spec_sky > 0.0) ss += wgt * points[SKYPT + q.y * PX + q.x];
        sum += wgt;
    }
    float3 all = float3(sr.w, sg.w, sb.w) / sum;
    // Radiance from the first moments: three times the direction's share
    // for an even spread of directions, a little less for a smooth image.
    float3 found = all + 2.0 * float3(dot(sr.xyz, ray), dot(sg.xyz, ray), dot(sb.xyz, ray)) / sum;
    found = clamp(found, 0.1 * all, 3.0 * all);
    // (`VICTORY_AMBIENT_SPECULAR_LOCAL`: none of the screen's mean, which
    // outdoors holds the sky and lit every surface in shade alike.)
    found = lerp(found, cells[CELLS].rgb, spec_local > 0.0 ? 0.0 : 0.2) * level;
    found = any(isnan(found)) || any(isinf(found)) ? 0.0 : max(found, 0.0);
    // `VICTORY_AMBIENT_SPECULAR_LOCAL`: no brighter than a multiple of the
    // light around the point (white trims in shade glowed alike on every
    // face, 42.png).
    if (spec_local > 0.0) {
        float bl = spec_local * max(dot(max(all, 0.0), LUMA), 1e-5);
        found *= min(1.0, bl / max(dot(found, LUMA), 1e-6));
    }
    // `VICTORY_AMBIENT_ROOM`: what the reflected ray would meet first, as far
    // as the depth on screen tells (shelves, walls, the counter).
    float wide = 1.0;
    if (room > 0.0) {
        float noise = frac(52.9829189 * frac(dot(float2(p), float2(0.06711056, 0.00583715))));
        wide = wide_open(p, c, n, size, noise, room_radius, room, 2.0);
        found *= wide;
    }
    // `VICTORY_AMBIENT_SPECULAR_BOUND`: no brighter than a multiple of the
    // screen's light.
    if (spec_bound > 0.0) {
        float b = spec_bound * max(dot(cells[CELLS].rgb, LUMA), 1e-4);
        found *= min(1.0, b / max(dot(found, LUMA), 1e-6));
    }
    float3 was = reflected[at.xy];
    was = any(isnan(was)) || any(isinf(was)) ? 0.0 : max(was, 0.0);
    float3 title = was;
    float has = dot(was, LUMA);
    was *= min(1.0, dot(found, LUMA) / max(has, 1e-6));
    float3 now = lerp(found, was, constant);
    // `VICTORY_AMBIENT_SPECULAR_SKY`: where the reflected direction is open
    // to the sky (the share of sky cells around the point along it, from
    // the gather's sky moments), the title's own light of rays that found
    // nothing (its sky and probes: a car's clear coat, a roof) is kept, not
    // cut down to the estimate (car paint looked matte, notes    // reflections-20261128.md); towards walls, an awning, a room's ceiling
    // the estimate stays. Its share is `spec_sky`, shaded by the room's term
    // and bounded as the estimate is by `VICTORY_AMBIENT_SPECULAR_BOUND`
    // (the screen's light), so trims in shade and the shop's floor do not
    // flare: they see no sky.
    if (spec_sky > 0.0) {
        float4 around = ss / max(sum, 1e-6);
        float along = around.w + 1.5 * dot(around.xyz, ray);
        float open_dir = isnan(along) ? 0.0 : saturate(along / 0.25) * saturate(spec_sky) * wide;
        if (spec_bound > 0.0) {
            float bt = spec_bound * max(dot(cells[CELLS].rgb, LUMA), 1e-4);
            title *= min(1.0, bt / max(dot(title, LUMA), 1e-6));
        }
        now = lerp(now, title, open_dir);
    }
    reflected[at.xy] = now;
}
// `VICTORY_AMBIENT_SPECULAR_BOUND` where the stand-in cannot run (the miss
// program bound no depth it can use) or is not asked for: the title's light
// of rays that found nothing (the sky's, from its cube maps, indoors too)
// scaled down to a multiple of the screen's slow mean. Reads no depth.
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void bound_reflect(uint3 at : SV_DispatchThreadID) {
    uint w, h;
    reflected.GetDimensions(w, h);
    if (at.x >= w || at.y >= h) return;
    float4 slow = cells[CELLS];
    if (slow.a <= 0.0 || spec_bound <= 0.0) return;
    float3 c = reflected[at.xy];
    c = any(isnan(c)) || any(isinf(c)) ? 0.0 : max(c, 0.0);
    float b = spec_bound * max(dot(slow.rgb, LUMA), 1e-4);
    float l = dot(c, LUMA);
    c *= min(1.0, b / max(l, 1e-6));
    // With `VICTORY_AMBIENT_INDOOR`, indoors the room's colour, not the
    // sky's (the cube maps' blue).
    if (indoor > 0.0) {
        float4 shown = cells[OUTDOORS];
        float outdoors = shown.a > 0.0 && !isnan(shown.x) ? saturate(shown.x) : 1.0;
        float3 tint = max(slow.rgb, 0.0) / max(dot(max(slow.rgb, 0.0), LUMA), 1e-6);
        c = lerp(tint * dot(c, LUMA), c, outdoors);
    }
    reflected[at.xy] = c;
}
#endif

#ifdef RAISE
RWTexture2D<uint> light : register(u0);
// `VICTORY_AMBIENT_INDOOR`: indoors, the share of the room's light that is
// the floor of the light, and how far the title's own light passes over the
// estimate (outdoors `most`).
#define INDOOR_FILL 1.0
#define INDOOR_MOST 2.0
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
    // (a: the share of the 16 places that are not sky; 0 if none.)
    cells[SKY + at.y * CX + at.x] = n > 0.0 ? float4(sum / n, n / 16.0) : 0.0;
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
    float ground = 0.0;
    for (uint i = 0; i < CELLS; i++) {
        float4 c = cells[SKY + i];
        if (c.a > 0.0) {
            hist[sky_bin(dot(c.rgb, LUMA))] += 1;
            n += 1;
            ground += c.a;
        }
    }
    // `VICTORY_AMBIENT_INDOOR`: how much the screen shows the sky (1 from
    // 6% of it on) or far ground (1 from 13% on), up in some seven frames,
    // down in some thirty.
    if (indoor > 0.0) {
        // And the share of cells whose point (`place`) is over 40 m away and
        // not sky: a street under trees, the aerial views (a room holds
        // little of it but through its windows).
        float far = 0.0;
        for (uint f = 0; f < CELLS; f++) {
            float z = cells[CELLS + 1 + f].z;
            if (z > 40.0 && z < 999.0) far += 1.0;
        }
        float shown = max(saturate((1.0 - ground / CELLS - 0.01) / 0.05), saturate((far / CELLS - 0.03) / 0.1));
        float4 was_out = cells[OUTDOORS];
        // (Up 0.15, down 0.03 a frame: about a second and a half into a
        // room at 20 fps; r25's 0.01 took some five seconds.)
        float rate = shown > was_out.x ? 0.15 : 0.03;
        cells[OUTDOORS] = float4(was_out.a > 0.0 ? lerp(was_out.x, shown, rate) : shown, 0.0, 0.0, 1.0);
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
    if (ground > 0.0) open = max(open, CREASE_LEAST);
    // `VICTORY_AMBIENT_ROOM`: and over a room's reach (shelves, the counter,
    // corners), on the estimate only (the fills and the title's own light
    // keep the creases' `open` alone: with both, faces went black).
    float room_open = 1.0;
    if (room > 0.0) room_open = wide_open(p, c, n, size, noise, room_radius, room, 2.0);
    // `VICTORY_AMBIENT_INDOOR`: 1 outdoors (the screen shows the sky), else
    // the share of the sky around this point by its normal over `indoor`
    // (a window's light), 0 where none is seen.
    float outdoors = 1.0;
    if (indoor > 0.0) {
        float4 shown = cells[OUTDOORS];
        float2 gs = (float2(p) + 0.5) / size * float2(PX, PY) - 0.5;
        int2 gs0 = int2(floor(gs));
        float2 fs = gs - float2(gs0);
        float4 around = 0;
        float ws = 0;
        for (int k = 0; k < 4; k++) {
            int2 q = clamp(gs0 + int2(k & 1, k >> 1), int2(0, 0), int2(PX, PY) - 1);
            float z = seen(int2((float2(q) + 0.5) * size / float2(PX, PY)), size).z;
            float2 b = float2(k & 1 ? fs.x : 1 - fs.x, k >> 1 ? fs.y : 1 - fs.y);
            float w = (b.x * b.y + 1e-3) / (0.02 + abs(z - c.z) / c.z);
            around += w * points[SKYPT + q.y * PX + q.x];
            ws += w;
        }
        around /= max(ws, 1e-6);
        float local = around.w + 1.2 * dot(around.xyz, n);
        local = isnan(local) ? 1.0 : saturate(local / max(indoor, 1e-3));
        float screen = shown.a > 0.0 && !isnan(shown.x) ? saturate(shown.x) : 1.0;
        // A point over 25 m away is not in a room with the eye (the aerial
        // views, the far side of a street): open by 50 m.
        outdoors = max(max(screen, local), saturate((c.z - 25.0) / 25.0));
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
        sky_light = max(sky_at.rgb, 0.0) * sky * open * vis * outdoors;
    }
    // `VICTORY_AMBIENT_INDOOR`: indoors, instead of the sky's fill, a share
    // of the room's own light (in constant mode the screen's slow mean;
    // with the estimate the light around the point, below), shaded by the
    // creases only. Without it a room is darker than the console's (where the rays
    // carry that light), the title's exposure rises, and what is seen
    // through windows and doors clips (r25, the second shop).
    float3 room_fill = 0.0;
    if (indoor > 0.0) room_fill = max(cells[CELLS].rgb, 0.0) * INDOOR_FILL * open * (1.0 - outdoors);
    float3 found;
    if (constant > 0.0) {
        found = float3(1.0, 0.98, 0.94) * constant * open * room_open;
        if (fill) found = max(found, sky_light);
        if (indoor > 0.0) found = max(found, room_fill);
        light[p] = pack(found);
        return;
    }
    // Between the four points around, those at its own depth first; which
    // four is dithered a little.
    float2 g = (float2(p) + 0.5) / size * float2(PX, PY) - 0.5 + (noise - 0.5) * 0.5;
    int2 g0 = int2(floor(g));
    float2 f = g - float2(g0);
    float4 sr = 0, sg = 0, sb = 0, sd = 0;
    float sum = 0;
    // `VICTORY_AMBIENT_EDGE`: the point of the 4x4 around nearest in depth,
    // for when all four are across an edge (hair, a door's frame against a
    // bright window: a fixed speckle of the far side's light, 43.png).
    int2 alone = clamp(g0, int2(0, 0), int2(PX, PY) - 1);
    float alone_rel = 1e9;
    for (int k = 0; k < 4; k++) {
        int2 q = clamp(g0 + int2(k & 1, k >> 1), int2(0, 0), int2(PX, PY) - 1);
        float z = seen(int2((float2(q) + 0.5) * size / float2(PX, PY)), size).z;
        float2 b = float2(k & 1 ? f.x : 1 - f.x, k >> 1 ? f.y : 1 - f.y);
        float rel = abs(z - c.z) / c.z;
        float w = (b.x * b.y + 1e-3) / (0.02 + rel);
        if (edge > 0.0) {
            if (rel < alone_rel) { alone_rel = rel; alone = q; }
            if (rel >= EDGE_REL) w = 0.0;
        }
        uint at0 = (q.y * PX + q.x) * 3;
        sr += w * points[at0];
        sg += w * points[at0 + 1];
        sb += w * points[at0 + 2];
        if (ground > 0.0) sd += w * points[GRDPT + q.y * PX + q.x];
        sum += w;
    }
    if (edge > 0.0 && sum <= 0.0) {
        for (int j = 0; j < 16; j++) {
            int2 q = clamp(g0 + int2(j & 3, j >> 2) - 1, int2(0, 0), int2(PX, PY) - 1);
            float rel = abs(seen(int2((float2(q) + 0.5) * size / float2(PX, PY)), size).z - c.z) / c.z;
            if (rel < alone_rel) { alone_rel = rel; alone = q; }
        }
        uint at1 = (alone.y * PX + alone.x) * 3;
        sr = points[at1];
        sg = points[at1 + 1];
        sb = points[at1 + 2];
        if (ground > 0.0) sd = points[GRDPT + alone.y * PX + alone.x];
        sum = 1.0;
    }
    float3 all = float3(sr.w, sg.w, sb.w) / sum;
    found = all + 1.2 * float3(dot(sr.xyz, n), dot(sg.xyz, n), dot(sb.xyz, n)) / sum;
    found = clamp(found, 0.2 * all, 2.5 * all);
    found = lerp(found, cells[CELLS].rgb, 0.2) * level * open * room_open;
    // `VICTORY_AMBIENT_FLOOR`: a covered place whose surroundings on screen
    // are dark (the underside of a house, a porch, a car's side in shade)
    // gets no less than a share of what the whole screen sends out (the
    // sunlit ground and the sky outdoors, the room indoors), shaded by its
    // creases. Sunlit surfaces keep the sun's light on top, so they change
    // little; a dark room's mean is low, so it stays dark.
    if (lift > 0.0) found = max(found, cells[CELLS].rgb * lift * level * open * room_open);
    // `VICTORY_AMBIENT_GROUND`: the light from below (the sunlit pavement
    // under an awning, a room's floor), by how much of the lower half a
    // surface faces: all of it for an awning's underside, half for a wall
    // or a face, none for the ground. The console's rays bring it; the
    // estimate's one direction a point loses it next to the sky's light.
    if (ground > 0.0) {
        float3 from_below = max(sd.rgb / max(sum, 1e-6), 0.0);
        float3 bounce = from_below * ground * saturate(0.5 * (1.0 - dot(n, scene_up()))) * open;
        if (!any(isnan(bounce)) && !any(isinf(bounce))) found = max(found, bounce);
    }
    // `VICTORY_AMBIENT_INDOOR`: indoors, the light around the point (the
    // estimate's mean there, not the screen's: a window on screen lit every
    // room alike).
    if (indoor > 0.0) room_fill = max(all, 0.0) * INDOOR_FILL * open * (1.0 - outdoors);
    float3 was = clean(unpack(light[p]));
    // What the program left counts as far as it can be true: the sky's light
    // outdoors, not the blocks of other memory.
    // (`VICTORY_AMBIENT_INDOOR`: indoors no more than the estimate: there it
    // is the sky's light of rays that would have met the room.)
    float top = max(dot(found, LUMA) * (indoor > 0.0 ? lerp(INDOOR_MOST, most, outdoors) : most), 1e-6);
    if (indoor > 0.0) top = max(top, dot(room_fill, LUMA));
    // `VICTORY_AMBIENT_SKY_FILL`: and up to the share of the sky's level
    // (shaded by the creases), however dark the estimate is in shade.
    if (fill) top = max(top, dot(max(sky_at.rgb, 0.0), LUMA) * sky * open * outdoors);
    float has = dot(was, LUMA);
    was *= min(1.0, top / max(has, 1e-6));
    float3 now = max(was, found);
    // And no less than that share where it is open (`sky_light`).
    if (fill) now = max(now, sky_light);
    if (indoor > 0.0) now = max(now, room_fill);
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

/// `VICTORY_AMBIENT_FAST=1` (off by default): faster compute kernels and
/// narrower UAV barriers for the indirect-light stand-ins (run 20261128-170821:
/// 3.13 ms/frame on RTX 3070). Uses 64-thread groupshared tiling in `gather`
/// (was 16 threads = half warp with uncached global reads), parallel 64-thread
/// reductions in `mean`/`sky_level`, 2D rotation stepping + precomputed spiral
/// radii in `raise`/`reflect_light`, and resource-targeted UAV barriers.
fn fast() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_AMBIENT_FAST").is_some_and(|v| v == "1"))
}

const SOURCE_FAST: &str = r#"
#define RS "RootConstants(num32BitConstants=28, b0), DescriptorTable(SRV(t0)), DescriptorTable(UAV(u0)), UAV(u1), UAV(u2)"
#define CX 64
#define CY 36
#define CELLS (CX * CY)
#define PX 160
#define PY 90
cbuffer Set : register(b0) {
    float level; float constant; float strength; float radius;
    float near; float tan_y; uint width; uint height;
    float follow; float most; float air; float once;
    float violet;
    float lift;
    float lamps;
    float sky; float sky_vis; float sky_follow;
    float room; float room_radius; float spec_bound; float indoor;
    float ground; float spec_local; float edge; float spec_sky;
};
Texture2D<float> depth : register(t0);
#define SHARES (2 * CELLS + 1)
#define SKY (SHARES + 25 * CELLS)
#define OUTDOORS (SKY + CELLS + 1)
#define UP (OUTDOORS + 1)
RWStructuredBuffer<float4> cells : register(u1);
#define SKYPT (3 * PX * PY)
#define GRDPT (4 * PX * PY)
#define EDGE_REL 0.1
#define CREASE_LEAST 0.35
#define ROOM_LEAST 0.4
RWStructuredBuffer<float4> points : register(u2);
static const float3 LUMA = float3(0.2126, 0.7152, 0.0722);
// cos/sin(2.399963), cos/sin(1.0), cos/sin(2.0) for spiral rotation without per-tap trig.
static const float CA = -0.7373688780783201;
static const float SA =  0.6754902942615237;
static const float C1 =  0.5403023058681398;
static const float S1 =  0.8414709848078965;
static const float C2 = -0.4161468365471424;
static const float S2 =  0.9092974268256817;

float3 scene_up() {
    float4 u = cells[UP];
    float3 v = u.a > 0.0 && !any(isnan(u.xyz)) ? u.xyz : float3(0.0, 1.0, 0.0);
    return v * rsqrt(max(dot(v, v), 1e-12));
}

float3 seen_fast(int2 p, int2 max_p, float2 inv_size, float tan_x) {
    float d = depth.Load(int3(clamp(p, int2(0, 0), max_p), 0));
    float z = min(near / max(d, 1e-7), 1000.0);
    float2 ndc = (float2(p) + 0.5) * inv_size * 2.0 - 1.0;
    return float3(ndc.x * tan_x * z, -ndc.y * tan_y * z, z);
}

float seen_z(int2 p, int2 max_p) {
    float d = depth.Load(int3(clamp(p, int2(0, 0), max_p), 0));
    return min(near / max(d, 1e-7), 1000.0);
}

float wide_open_fast(int2 p, float3 c, float3 n, int2 max_p, float2 inv_size, float tan_x, float size_y, float2 dir0, float reach, float strength_in) {
    float pr = min(reach * size_y / (2.0 * tan_y * max(c.z, 0.01)), 256.0);
    float str = saturate(strength_in) * saturate((60.0 - c.z) * (1.0 / 30.0));
    float result = 1.0;
    if (str > 0.0 && pr >= 1.5 && c.z < 400.0) {
        float sum = 0.0;
        float inv_r2 = 1.0 / max(reach * reach, 1e-4);
        float bias = 0.004 * c.z + 0.005;
        float2 dir = float2(dir0.x * C2 - dir0.y * S2, dir0.x * S2 + dir0.y * C2);
        for (int i = 0; i < 8; i++) {
            float2 o = dir * (sqrt((i + 0.5) * 0.125) * pr);
            float3 v = seen_fast(p + int2(round(o)), max_p, inv_size, tan_x) - c;
            float vv = dot(v, v);
            float over = dot(v, n) - bias;
            sum += max(over, 0.0) * rsqrt(vv + 1e-6) * saturate(1.0 - vv * inv_r2);
            dir = float2(dir.x * CA - dir.y * SA, dir.x * SA + dir.y * CA);
        }
        float occluded = saturate(0.25 * sum);
        result = 1.0 - (1.0 - ROOM_LEAST) * str * occluded;
    }
    return isnan(result) ? 1.0 : clamp(result, ROOM_LEAST, 1.0);
}

#ifdef KEEP
RWTexture2D<float3> radiance : register(u0);
[RootSignature(RS)]
[numthreads(8, 4, 1)]
void keep(uint3 at : SV_DispatchThreadID) {
    uint w, h;
    radiance.GetDimensions(w, h);
    float bound = 20.0;
    float4 slow = cells[CELLS];
    if (lamps > 0.0 && slow.a > 0.0) bound = clamp(lamps * dot(slow.rgb, LUMA), 1e-4, 20.0);
    float inv_bound = 1.0 / bound;
    uint cell_base = SHARES + (at.y * CX + at.x) * 25;
    float3 sum = 0;
    for (uint y = 0; y < 5; y++) for (uint x = 0; x < 5; x++) {
        uint2 p = uint2((float2(at.xy) + (float2(x, y) + 0.5) / 5.0) * float2(w, h) / float2(CX, CY));
        float3 c = max(radiance[p], 0.0);
        c = any(isnan(c)) || any(isinf(c)) ? 0.0 : c;
        c /= max(1.0, dot(c, LUMA) * inv_bound);
        if (once > 0.0) {
            float4 share = cells[cell_base + y * 5 + x];
            sum += share.y > 0.0 ? c * saturate(share.x) : c;
        } else {
            sum += c;
        }
    }
    cells[at.y * CX + at.x] = float4(sum * 0.04, 1.0);
}
groupshared float3 g_mean_sum[64];
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void mean(uint gid : SV_GroupIndex) {
    float3 s = 0;
    for (uint i = gid; i < CELLS; i += 64) s += cells[i].rgb;
    g_mean_sum[gid] = s;
    GroupMemoryBarrierWithGroupSync();
    for (uint stride = 32; stride > 0; stride >>= 1) {
        if (gid < stride) g_mean_sum[gid] += g_mean_sum[gid + stride];
        GroupMemoryBarrierWithGroupSync();
    }
    if (gid == 0) {
        float4 was = cells[CELLS];
        float3 now = g_mean_sum[0] * (1.0 / CELLS);
        cells[CELLS] = float4(was.a > 0.0 ? lerp(was.rgb, now, follow) : now, 1.0);
    }
}
#endif

#ifdef PLACE
[RootSignature(RS)]
[numthreads(8, 4, 1)]
void place(uint3 at : SV_DispatchThreadID) {
    float2 size = float2(width, height);
    float2 inv_size = 1.0 / size;
    int2 max_p = int2(width, height) - 1;
    float tan_x = tan_y * size.x * inv_size.y;
    float3 p = seen_fast(int2((float2(at.xy) + 0.5) * size / float2(CX, CY)), max_p, inv_size, tan_x);
    cells[CELLS + 1 + at.y * CX + at.x] = float4(p, p.z * p.z);
}
#endif

#ifdef GATHER
groupshared float4 g_lit[128];
groupshared float4 g_pos[128];
[RootSignature(RS)]
[numthreads(16, 8, 1)]
void gather(uint3 at : SV_DispatchThreadID, uint gid : SV_GroupIndex) {
    bool active = at.x < PX && at.y < PY;
    float3 p = 0;
    float r2 = 0.25;
    float quarter_r2 = 0.0625;
    if (active) {
        float2 size = float2(width, height);
        float2 inv_size = 1.0 / size;
        int2 max_p = int2(width, height) - 1;
        float tan_x = tan_y * size.x * inv_size.y;
        p = seen_fast(int2((float2(at.xy) + 0.5) * size / float2(PX, PY)), max_p, inv_size, tan_x);
        r2 = 0.25 + 0.0025 * p.z * p.z;
        quarter_r2 = 0.25 * r2;
    }
    bool do_sky = (indoor > 0.0 || spec_sky > 0.0);
    bool do_ground = (ground > 0.0);
    float3 up = do_ground ? scene_up() : float3(0.0, 1.0, 0.0);
    float whole = 0;
    float3 toward = 0, light = 0, red = 0, green = 0, blue = 0;
    float open_sky = 0;
    float3 sky_dir = 0;
    float3 below = 0;
    float below_w = 0;
    for (uint base = 0; base < CELLS; base += 128) {
        g_lit[gid] = cells[base + gid];
        g_pos[gid] = cells[CELLS + 1 + base + gid];
        GroupMemoryBarrierWithGroupSync();
        if (active) {
            [loop]
            for (uint j = 0; j < 128; j++) {
                float4 c = g_pos[j];
                float3 L = g_lit[j].rgb;
                float3 d = c.xyz - p;
                float dd = dot(d, d);
                float w = c.w / (dd + r2);
                float3 dir = d * rsqrt(dd + quarter_r2);
                float3 wdir = w * dir;
                whole += w;
                toward += wdir;
                light += w * L;
                red += L.r * wdir;
                green += L.g * wdir;
                blue += L.b * wdir;
                if (do_sky && c.z >= 999.0) {
                    open_sky += w;
                    sky_dir += wdir;
                }
                if (do_ground && c.z < 999.0) {
                    float down = saturate(-dot(dir, up));
                    float wd = w * down;
                    below += wd * L;
                    below_w += wd;
                }
            }
        }
        GroupMemoryBarrierWithGroupSync();
    }
    if (!active) return;
    float inv_whole = 1.0 / max(whole, 1e-6);
    light *= inv_whole;
    toward *= inv_whole;
    uint at0 = (at.y * PX + at.x) * 3;
    points[at0] = float4(red * inv_whole - light.r * toward, light.r);
    points[at0 + 1] = float4(green * inv_whole - light.g * toward, light.g);
    points[at0 + 2] = float4(blue * inv_whole - light.b * toward, light.b);
    if (do_sky) {
        open_sky *= inv_whole;
        points[SKYPT + at.y * PX + at.x] = float4(sky_dir * inv_whole - open_sky * toward, open_sky);
    }
    if (do_ground) {
        float3 b = below / max(below_w, 1e-6);
        b = any(isnan(b)) || any(isinf(b)) ? 0.0 : max(b, 0.0);
        points[GRDPT + at.y * PX + at.x] = float4(b, below_w * inv_whole);
    }
}
float3 cell_point(int x, int y) {
    return cells[CELLS + 1 + clamp(y, 0, CY - 1) * CX + clamp(x, 0, CX - 1)].xyz;
}
groupshared float4 g_up_sum[64];
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void scene_up_level(uint gid : SV_GroupIndex) {
    float3 sum = 0;
    float count = 0;
    const uint total = (CY - 1) * (CX - 1);
    for (uint idx = gid; idx < total; idx += 64) {
        int y = int(idx / (CX - 1));
        int x = int(idx % (CX - 1));
        float3 p = cell_point(x, y), px = cell_point(x + 1, y), py = cell_point(x, y + 1);
        if (p.z >= 999.0 || px.z >= 999.0 || py.z >= 999.0) continue;
        float3 a = px - p, b = py - p;
        if (abs(a.z) > 0.25 * p.z || abs(b.z) > 0.25 * p.z) continue;
        float3 nrm = cross(a, b);
        float len2 = dot(nrm, nrm);
        if (len2 < 1e-16) continue;
        nrm *= rsqrt(len2);
        if (dot(nrm, p) > 0.0) nrm = -nrm;
        if (nrm.y > 0.35) {
            sum += nrm;
            count += 1.0;
        }
    }
    g_up_sum[gid] = float4(sum, count);
    GroupMemoryBarrierWithGroupSync();
    for (uint stride = 32; stride > 0; stride >>= 1) {
        if (gid < stride) g_up_sum[gid] += g_up_sum[gid + stride];
        GroupMemoryBarrierWithGroupSync();
    }
    if (gid == 0) {
        float4 tot = g_up_sum[0];
        if (tot.w < 30.0) return;
        float3 now = tot.xyz * rsqrt(max(dot(tot.xyz, tot.xyz), 1e-12));
        float4 was = cells[UP];
        float3 up = was.a > 0.0 && !any(isnan(was.xyz)) ? lerp(was.xyz, now, 0.1) : now;
        cells[UP] = float4(up * rsqrt(max(dot(up, up), 1e-12)), 1.0);
    }
}
#endif

#ifdef AIR
RWTexture3D<float3> scattered : register(u0);
#define AIR_INDOORS 0.25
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
    float3 room_rgb = cells[CELLS].rgb;
    float cap = air * lerp(dot(room_rgb, LUMA), dot(seen_there, LUMA), far);
    float3 c = scattered[at];
    float outdoors = 1.0;
    if (indoor > 0.0) {
        float4 shown = cells[OUTDOORS];
        outdoors = shown.a > 0.0 && !isnan(shown.x) ? saturate(shown.x) : 1.0;
        cap *= lerp(AIR_INDOORS, 1.0, outdoors);
    }
    float has = dot(c, LUMA);
    if (outdoors < 1.0) {
        c = any(isnan(c)) || any(isinf(c)) ? 0.0 : max(c, 0.0);
        has = dot(c, LUMA);
        float3 room = max(room_rgb, 0.0);
        float3 tint = room / max(dot(room, LUMA), 1e-6);
        c = lerp(tint * has, c, outdoors);
        scattered[at] = c * min(1.0, cap / max(has, 1e-6));
    } else if (has > cap) scattered[at] = c * (cap / has);
}
#endif

#ifdef REFLECT
RWTexture2D<float3> reflected : register(u0);
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void reflect_light(uint3 at : SV_DispatchThreadID) {
    uint w, h;
    reflected.GetDimensions(w, h);
    if (at.x >= w || at.y >= h) return;
    float2 size = float2(width, height);
    float2 inv_size = 1.0 / size;
    int2 max_p = int2(width, height) - 1;
    float tan_x = tan_y * size.x * inv_size.y;
    int2 p = int2((float2(at.xy) + 0.5) * size / float2(w, h));
    float3 c = seen_fast(p, max_p, inv_size, tan_x);
    if (c.z >= 999.0) return;
    float3 l = seen_fast(p + int2(-1, 0), max_p, inv_size, tan_x);
    float3 r = seen_fast(p + int2(1, 0), max_p, inv_size, tan_x);
    float3 u = seen_fast(p + int2(0, -1), max_p, inv_size, tan_x);
    float3 d = seen_fast(p + int2(0, 1), max_p, inv_size, tan_x);
    float3 dx = abs(l.z - c.z) < abs(r.z - c.z) ? c - l : r - c;
    float3 dy = abs(u.z - c.z) < abs(d.z - c.z) ? c - u : d - c;
    float3 n = normalize(cross(dy, dx) + float3(0, 0, -1e-9));
    if (dot(n, c) > 0.0) n = -n;
    float3 v = normalize(c);
    float3 ray = v - 2.0 * dot(v, n) * n;
    float2 g = (float2(p) + 0.5) * inv_size * float2(PX, PY) - 0.5;
    int2 g0 = int2(floor(g));
    float2 f = g - float2(g0);
    float inv_cz = 1.0 / c.z;
    float4 sr = 0, sg = 0, sb = 0, ss = 0;
    float sum = 0;
    [unroll]
    for (int k = 0; k < 4; k++) {
        int2 q = clamp(g0 + int2(k & 1, k >> 1), int2(0, 0), int2(PX, PY) - 1);
        float z = seen_z(int2((float2(q) + 0.5) * size / float2(PX, PY)), max_p);
        float2 b = float2(k & 1 ? f.x : 1 - f.x, k >> 1 ? f.y : 1 - f.y);
        float rel = abs(z - c.z) * inv_cz;
        float wgt = (b.x * b.y + 1e-3) / (0.02 + rel);
        if (edge > 0.0 && rel >= EDGE_REL) wgt *= 1e-4;
        uint at0 = (q.y * PX + q.x) * 3;
        sr += wgt * points[at0];
        sg += wgt * points[at0 + 1];
        sb += wgt * points[at0 + 2];
        if (spec_sky > 0.0) ss += wgt * points[SKYPT + q.y * PX + q.x];
        sum += wgt;
    }
    float inv_sum = 1.0 / sum;
    float3 all = float3(sr.w, sg.w, sb.w) * inv_sum;
    float3 found = all + 2.0 * float3(dot(sr.xyz, ray), dot(sg.xyz, ray), dot(sb.xyz, ray)) * inv_sum;
    found = clamp(found, 0.1 * all, 3.0 * all);
    float3 slow_rgb = cells[CELLS].rgb;
    found = lerp(found, slow_rgb, spec_local > 0.0 ? 0.0 : 0.2) * level;
    found = any(isnan(found)) || any(isinf(found)) ? 0.0 : max(found, 0.0);
    if (spec_local > 0.0) {
        float bl = spec_local * max(dot(max(all, 0.0), LUMA), 1e-5);
        found *= min(1.0, bl / max(dot(found, LUMA), 1e-6));
    }
    float wide = 1.0;
    if (room > 0.0) {
        float noise = frac(52.9829189 * frac(dot(float2(p), float2(0.06711056, 0.00583715))));
        float s0, c0;
        sincos(noise * 6.2831853, s0, c0);
        wide = wide_open_fast(p, c, n, max_p, inv_size, tan_x, size.y, float2(c0, s0), room_radius, room);
        found *= wide;
    }
    float slow_luma = max(dot(slow_rgb, LUMA), 1e-4);
    if (spec_bound > 0.0) {
        float b = spec_bound * slow_luma;
        found *= min(1.0, b / max(dot(found, LUMA), 1e-6));
    }
    float3 was = reflected[at.xy];
    was = any(isnan(was)) || any(isinf(was)) ? 0.0 : max(was, 0.0);
    float3 title = was;
    float has = dot(was, LUMA);
    was *= min(1.0, dot(found, LUMA) / max(has, 1e-6));
    float3 now = lerp(found, was, constant);
    if (spec_sky > 0.0) {
        float4 around = ss / max(sum, 1e-6);
        float along = around.w + 1.5 * dot(around.xyz, ray);
        float open_dir = isnan(along) ? 0.0 : saturate(along * 4.0) * saturate(spec_sky) * wide;
        if (spec_bound > 0.0) {
            float bt = spec_bound * slow_luma;
            title *= min(1.0, bt / max(dot(title, LUMA), 1e-6));
        }
        now = lerp(now, title, open_dir);
    }
    reflected[at.xy] = now;
}
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void bound_reflect(uint3 at : SV_DispatchThreadID) {
    uint w, h;
    reflected.GetDimensions(w, h);
    if (at.x >= w || at.y >= h) return;
    float4 slow = cells[CELLS];
    if (slow.a <= 0.0 || spec_bound <= 0.0) return;
    float3 c = reflected[at.xy];
    c = any(isnan(c)) || any(isinf(c)) ? 0.0 : max(c, 0.0);
    float b = spec_bound * max(dot(slow.rgb, LUMA), 1e-4);
    float l = dot(c, LUMA);
    c *= min(1.0, b / max(l, 1e-6));
    if (indoor > 0.0) {
        float4 shown = cells[OUTDOORS];
        float outdoors = shown.a > 0.0 && !isnan(shown.x) ? saturate(shown.x) : 1.0;
        float3 tint = max(slow.rgb, 0.0) / max(dot(max(slow.rgb, 0.0), LUMA), 1e-6);
        c = lerp(tint * dot(c, LUMA), c, outdoors);
    }
    reflected[at.xy] = c;
}
#endif

#ifdef RAISE
RWTexture2D<uint> light : register(u0);
#define INDOOR_FILL 1.0
#define INDOOR_MOST 2.0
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
    bool magenta = was.g < 0.5 * min(was.r, was.b) && max(was.r, was.b) > 0.02;
    bool bluer = was.b > 2.5 * was.g && was.b > was.r && was.b > 0.02;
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
[RootSignature(RS)]
[numthreads(8, 4, 1)]
void sky_cells(uint3 at : SV_DispatchThreadID) {
    float2 size = float2(width, height);
    int2 max_p = int2(width, height) - 1;
    float3 sum = 0;
    float n = 0;
    for (uint y = 0; y < 4; y++) for (uint x = 0; x < 4; x++) {
        int2 p = int2((float2(at.xy) + (float2(x, y) + 0.5) / 4.0) * size / float2(CX, CY));
        if (seen_z(p, max_p) >= 999.0) continue;
        float3 c = clean(unpack(light[p]));
        c /= max(1.0, dot(c, LUMA) * 0.001);
        sum += c;
        n += 1.0;
    }
    cells[SKY + at.y * CX + at.x] = n > 0.0 ? float4(sum / n, n * 0.0625) : 0.0;
}
uint sky_bin(float l) {
    return uint(clamp(int(floor(2.0 * log2(max(l, 1e-6)))) + 40, 0, 63));
}
groupshared uint g_hist[64];
groupshared uint g_sky_n;
groupshared float g_sky_ground[64];
groupshared float g_sky_far[64];
groupshared uint g_lo;
groupshared uint g_hi;
groupshared float4 g_sky_sum[64];
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void sky_level(uint gid : SV_GroupIndex) {
    g_hist[gid] = 0;
    if (gid == 0) g_sky_n = 0;
    GroupMemoryBarrierWithGroupSync();
    uint ln = 0;
    float lg = 0.0;
    float lf = 0.0;
    bool do_in = indoor > 0.0;
    for (uint i = gid; i < CELLS; i += 64) {
        float4 c = cells[SKY + i];
        if (c.a > 0.0) {
            InterlockedAdd(g_hist[sky_bin(dot(c.rgb, LUMA))], 1);
            ln += 1;
            lg += c.a;
        }
        if (do_in) {
            float z = cells[CELLS + 1 + i].z;
            if (z > 40.0 && z < 999.0) lf += 1.0;
        }
    }
    if (ln > 0) InterlockedAdd(g_sky_n, ln);
    g_sky_ground[gid] = lg;
    g_sky_far[gid] = lf;
    GroupMemoryBarrierWithGroupSync();
    for (uint stride = 32; stride > 0; stride >>= 1) {
        if (gid < stride) {
            g_sky_ground[gid] += g_sky_ground[gid + stride];
            g_sky_far[gid] += g_sky_far[gid + stride];
        }
        GroupMemoryBarrierWithGroupSync();
    }
    if (gid == 0) {
        if (do_in) {
            float shown = max(saturate((1.0 - g_sky_ground[0] * (1.0 / CELLS) - 0.01) * 20.0), saturate((g_sky_far[0] * (1.0 / CELLS) - 0.03) * 10.0));
            float4 was_out = cells[OUTDOORS];
            float rate = shown > was_out.x ? 0.15 : 0.03;
            cells[OUTDOORS] = float4(was_out.a > 0.0 ? lerp(was_out.x, shown, rate) : shown, 0.0, 0.0, 1.0);
        }
        uint n = g_sky_n;
        uint lo = 63, hi = 63, below = 0;
        bool found_lo = false;
        if (n >= CELLS / 10) {
            for (uint k = 0; k < 64; k++) {
                below += g_hist[k];
                if (!found_lo && below * 10 >= n * 7) { lo = k; found_lo = true; }
                if (below * 20 >= n * 19) { hi = k; break; }
            }
        }
        g_lo = lo;
        g_hi = hi;
    }
    GroupMemoryBarrierWithGroupSync();
    if (g_sky_n < CELLS / 10) return;
    uint lo = g_lo, hi = g_hi;
    float3 lsum = 0;
    float lm = 0.0;
    for (uint j = gid; j < CELLS; j += 64) {
        float4 c = cells[SKY + j];
        if (c.a > 0.0) {
            uint atb = sky_bin(dot(c.rgb, LUMA));
            if (atb >= lo && atb <= hi) {
                lsum += c.rgb;
                lm += 1.0;
            }
        }
    }
    g_sky_sum[gid] = float4(lsum, lm);
    GroupMemoryBarrierWithGroupSync();
    for (uint stride2 = 32; stride2 > 0; stride2 >>= 1) {
        if (gid < stride2) g_sky_sum[gid] += g_sky_sum[gid + stride2];
        GroupMemoryBarrierWithGroupSync();
    }
    if (gid == 0) {
        float4 tot = g_sky_sum[0];
        float3 now = tot.xyz / max(tot.w, 1.0);
        float4 was = cells[SKY + CELLS];
        float rate = dot(now, LUMA) > dot(was.rgb, LUMA) ? sky_follow : 0.15 * sky_follow;
        cells[SKY + CELLS] = float4(was.a > 0.0 ? lerp(was.rgb, now, rate) : now, 1.0);
    }
}
#endif
"#;

/// Bytes of the cells' buffer and of the points'.
const CELLS: u64 = 64 * 36;
const CELL_BYTES: u64 = (2 * CELLS + 1 + 25 * CELLS + CELLS + 1 + 1 + 1) * 16;
/// Three float4 a point, then one a point for the sky around it
/// (`VICTORY_AMBIENT_INDOOR`), then one for the light from below it
/// (`VICTORY_AMBIENT_GROUND`).
const POINT_BYTES: u64 = 160 * 90 * 80;

struct Pass {
    root: ID3D12RootSignature,
    keep: ID3D12PipelineState,
    mean: ID3D12PipelineState,
    place: ID3D12PipelineState,
    gather: ID3D12PipelineState,
    raise: ID3D12PipelineState,
    sky_cells: ID3D12PipelineState,
    sky_level: ID3D12PipelineState,
    scene_up: ID3D12PipelineState,
    air: ID3D12PipelineState,
    reflect: ID3D12PipelineState,
    bound_reflect: ID3D12PipelineState,
    cells: ID3D12Resource,
    points: ID3D12Resource,
}
// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Pass {}
// SAFETY: as above.
unsafe impl Sync for Pass {}

fn make(device: &ID3D12Device, buffer: impl Fn(u64) -> Option<ID3D12Resource>) -> windows::core::Result<Pass> {
    make_from(device, fast(), buffer)
}

fn make_from(
    device: &ID3D12Device,
    fast_mode: bool,
    buffer: impl Fn(u64) -> Option<ID3D12Resource>,
) -> windows::core::Result<Pass> {
    let source = if fast_mode { SOURCE_FAST } else { SOURCE };
    let mut root: Option<ID3D12RootSignature> = None;
    let mut pipeline_from = |src: &str, part: &str, entry| -> windows::core::Result<ID3D12PipelineState> {
        let code = crate::host::compile(&format!("#define {part}\n{src}"), entry, s!("cs_5_1"))?;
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
    let keep = pipeline_from(source, "KEEP", s!("keep"))?;
    let mean = pipeline_from(source, "KEEP", s!("mean"))?;
    let place = pipeline_from(source, "PLACE", s!("place"))?;
    let gather = pipeline_from(source, "GATHER", s!("gather"))?;
    // `raise` stays on baseline `SOURCE`: hoisting extra values into registers
    // pushed Ampere occupancy over a register cliff (+0.09 ms on RTX 3070).
    let raise = pipeline_from(SOURCE, "RAISE", s!("raise"))?;
    let sky_cells = pipeline_from(source, "RAISE", s!("sky_cells"))?;
    let sky_level = pipeline_from(source, "RAISE", s!("sky_level"))?;
    let scene_up = pipeline_from(source, "GATHER", s!("scene_up_level"))?;
    let air = pipeline_from(source, "AIR", s!("clear_air"))?;
    let reflect = pipeline_from(source, "REFLECT", s!("reflect_light"))?;
    let bound_reflect = pipeline_from(source, "REFLECT", s!("bound_reflect"))?;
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
        scene_up,
        air,
        reflect,
        bound_reflect,
        cells: made(CELL_BYTES)?,
        points: made(POINT_BYTES)?,
    })
}

fn pass() -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    PASS.get_or_init(|| {
        let host = host()?;
        make(&host.device, |bytes| host.uav_buffer(bytes).inspect(|b| crate::vram::resource(b, crate::vram::Kind::Ambient, 0)))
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

fn uav_barrier_on(list: &ID3D12GraphicsCommandList, resources: &[&ID3D12Resource]) {
    let mut barriers = [const {
        D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE_UAV, Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE, Anonymous: D3D12_RESOURCE_BARRIER_0 { UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: std::mem::ManuallyDrop::new(None) }) } }
    }; 2];
    let n = resources.len().min(2);
    for (i, &res) in resources.iter().take(n).enumerate() {
        barriers[i] = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                    // SAFETY: borrowed reference kept alive on `list` by `list.keep`.
                    pResource: unsafe { std::mem::transmute_copy(res) },
                }),
            },
        };
    }
    // SAFETY: an open list; resources are kept alive until list reset.
    unsafe { list.ResourceBarrier(&barriers[..n]) };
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

/// Dispatches of the miss program whose output was only bounded
/// (`VICTORY_AMBIENT_SPECULAR_BOUND`, [`bound_miss`]), for the line.
static SAID_BOUNDED: AtomicU64 = AtomicU64::new(0);

/// What came of a dispatch of the miss program, counted for the line.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum MissNote {
    Ran(u32),
    Water,
    NotReady,
    /// Its output bounded, no estimate put in ([`bound_miss`]).
    Bounded,
}

/// Counts what came of a dispatch of the miss program; every ten seconds an
/// info line says it, so a run shows that the stand-in ran and where.
pub(crate) fn note_miss(note: MissNote) {
    use AtomicOrdering::Relaxed;
    if specular().is_none() && spec_bound() <= 0.0 {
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
        MissNote::Bounded => {
            SAID_BOUNDED.fetch_add(1, Relaxed);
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
         and {} before a frame's light was kept (or with no depth found) left as the title had them; \
         {} only bounded to {} x the screen's light (VICTORY_AMBIENT_SPECULAR_BOUND)",
        now.duration_since(since).as_secs_f32(),
        s.frames.swap(0, Relaxed),
        s.ran.swap(0, Relaxed),
        if named.is_empty() { "none".to_owned() } else { named.join(", ") },
        s.water.swap(0, Relaxed),
        s.not_ready.swap(0, Relaxed),
        SAID_BOUNDED.swap(0, Relaxed),
        spec_bound(),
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
        // The bound alone needs the screen's slow mean too.
        (Role::Radiance, Set::Off, None) if spec_bound() > 0.0 => (0.0, 0.0),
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
                room = ?room(),
                indoor = indoor(),
                specular_bound = spec_bound(),
                ground = ground(),
                specular_local = spec_local(),
                edge = edge(),
                specular_sky = spec_sky(),
                "a stand-in for the indirect light"
            );
        }
    }
    list.keep(&pass.cells);
    list.keep(&pass.points);
    let words = words(level, constant, views.depth_size);
    let sky = sky_fill();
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
        if fast() {
            let run_only = |pso: &ID3D12PipelineState, x, y, z| {
                l.SetPipelineState(pso);
                l.Dispatch(x, y, z);
            };
            match role {
                Role::Radiance => {
                    run_only(&pass.keep, 8, 9, 1);
                    uav_barrier_on(l, &[&pass.cells]);
                    run_only(&pass.mean, 1, 1, 1);
                    uav_barrier_on(l, &[&pass.cells]);
                    KEPT.store(true, Ordering::Relaxed);
                }
                Role::Air => {
                    run(&pass.air, views.size[0].div_ceil(8), views.size[1].div_ceil(8), views.slices.div_ceil(2));
                }
                Role::Resolve => {
                    let do_est = constant == 0.0;
                    let do_sky = sky.is_some() || indoor() > 0.0;
                    if do_est {
                        run_only(&pass.place, 8, 9, 1);
                    }
                    if do_sky {
                        run_only(&pass.sky_cells, 8, 9, 1);
                    }
                    if do_est || do_sky {
                        uav_barrier_on(l, &[&pass.cells]);
                    }
                    if do_est {
                        run_only(&pass.gather, 10, 12, 1);
                    }
                    if do_sky {
                        run_only(&pass.sky_level, 1, 1, 1);
                    }
                    if do_est && ground() > 0.0 {
                        // `scene_up` writes `cells[UP]` which `gather` reads; wait for `gather` on `points`
                        // before updating `cells[UP]` for the next frame and `raise`.
                        uav_barrier_on(l, &[&pass.points]);
                        run_only(&pass.scene_up, 1, 1, 1);
                        uav_barrier_on(l, &[&pass.cells]);
                    } else if do_est && do_sky {
                        uav_barrier_on(l, &[&pass.cells, &pass.points]);
                    } else if do_est {
                        uav_barrier_on(l, &[&pass.points]);
                    } else if do_sky {
                        uav_barrier_on(l, &[&pass.cells]);
                    }
                    run(&pass.raise, views.size[0].div_ceil(8), views.size[1].div_ceil(8), 1);
                }
                Role::Miss => {
                    run_only(&pass.place, 8, 9, 1);
                    uav_barrier_on(l, &[&pass.cells]);
                    run_only(&pass.gather, 10, 12, 1);
                    uav_barrier_on(l, &[&pass.points]);
                    run(&pass.reflect, views.size[0].div_ceil(8), views.size[1].div_ceil(8), 1);
                }
            }
        } else {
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
                        if ground() > 0.0 {
                            // The scene's up for the next frame's gather and
                            // this raise, from this frame's points.
                            run(&pass.scene_up, 1, 1, 1);
                        }
                    }
                    if sky.is_some() || indoor() > 0.0 {
                        // The sky's level from what the title's program just
                        // wrote, before the raise changes it (and how much of
                        // the screen is sky, `VICTORY_AMBIENT_INDOOR`).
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
    }
    crate::host::cardmeter::inside_end(list, metered, crate::host::cardmeter::Kind::Ambient);
    true
}

/// What the title's exposure metering left, once a second: the two tiny
/// float targets it reads back every frame (5x1 and 1x1 RGBA32F, 80 and 16
/// bytes, `list::read_back`), as the title's memory holds them when the next
/// read-back is recorded (so the frame before's). Which channel is the
/// exposure is not known; runs compare indoors and outdoors by them. (They
/// are luminance statistics of the metered frame: low, middle, high. The
/// exposure itself is in a target of its own, `crate::exposure`.)
/// `VICTORY_EXPOSURE_LOG=0` turns it off; `=2` keeps it and adds the
/// exposure's lines (`crate::exposure`).
pub(crate) fn note_exposure(data: *const u8, bytes: usize) {
    use std::sync::atomic::Ordering::Relaxed;
    if bytes != 16 && bytes != 80 {
        return;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_EXPOSURE_LOG").is_none_or(|v| v != "0")) {
        return;
    }
    // The time of the last line of each size, in ms since the first call.
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    static LAST: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
    let start = START.get_or_init(std::time::Instant::now);
    let now = start.elapsed().as_millis() as u64 + 1000;
    let last = &LAST[usize::from(bytes == 80)];
    let was = last.load(Relaxed);
    if now < was + 1000 || last.compare_exchange(was, now, Relaxed, Relaxed).is_err() {
        return;
    }
    let mut buf = [0u8; 80];
    let buf = &mut buf[..bytes];
    if !crate::host::read_into(data, buf) {
        return;
    }
    let floats: Vec<f32> = buf.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
    tracing::info!(
        bytes,
        ?floats,
        indoor_switch = indoor(),
        "the title's exposure metering (its read-back of the frame before; VICTORY_EXPOSURE_LOG=0 for none)"
    );
}

/// The root constants, in the cbuffer's order (26 used, 28 sent).
fn words(level: f32, constant: f32, depth_size: [u32; 2]) -> [u32; 28] {
    let [strength, radius] = shade();
    let floats = [level, constant, strength, radius, 0.1, 0.45];
    let mut words = [0u32; 28];
    for (to, v) in words.iter_mut().zip(floats) {
        *to = v.to_bits();
    }
    words[6] = depth_size[0];
    words[7] = depth_size[1];
    words[8] = 0.04f32.to_bits();
    words[9] = most().to_bits();
    words[10] = air().to_bits();
    words[11] = if once() { 1.0f32 } else { 0.0 }.to_bits();
    words[12] = violet().word().to_bits();
    words[13] = lift().to_bits();
    words[14] = lamps().to_bits();
    if let Some(SkyFill { k, vis }) = sky_fill() {
        words[15] = k.to_bits();
        words[16] = vis.to_bits();
        words[17] = SKY_FOLLOW.to_bits();
    }
    if let Some(Room { strength, radius }) = room() {
        words[18] = strength.to_bits();
        words[19] = radius.to_bits();
    }
    words[20] = spec_bound().to_bits();
    words[21] = indoor().to_bits();
    words[22] = ground().to_bits();
    words[23] = spec_local().to_bits();
    words[24] = if edge() { 1.0f32 } else { 0.0 }.to_bits();
    words[25] = spec_sky().to_bits();
    words
}

/// `VICTORY_AMBIENT_SPECULAR_BOUND` after a dispatch of the miss program
/// whose depth was not found (or with no stand-in for reflections): its
/// image (R11G11B10, `image` a view of it in the heap the list has set)
/// scaled down to the bound. Replaces the list's compute root signature and
/// pipeline; false if it recorded nothing.
pub(crate) fn bound_miss(list: &HostList, image: D3D12_GPU_DESCRIPTOR_HANDLE, size: [u32; 2]) -> bool {
    use std::sync::atomic::Ordering;
    if spec_bound() <= 0.0 || !KEPT.load(Ordering::Relaxed) {
        return false;
    }
    let Some(pass) = pass() else {
        return false;
    };
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !SAID.swap(true, Ordering::Relaxed) {
        tracing::info!(
            ?size,
            bound = spec_bound(),
            stand_in = specular().is_some(),
            "reflections of rays that found nothing bounded by a multiple of the screen's light \
             (VICTORY_AMBIENT_SPECULAR_BOUND), where the stand-in for reflections does not run"
        );
    }
    list.keep(&pass.cells);
    list.keep(&pass.points);
    let words = words(0.0, 0.0, size);
    let l = &list.list;
    let metered = crate::host::cardmeter::inside(list);
    // SAFETY: an open list with the heap of the view set; the title's
    // program has just written the image through this view, so it is in the
    // state the view needs. The pass reads no depth: the SRV table is given
    // the same handle only so that every parameter is set (the shader
    // declares no t0, so nothing reads it). Buffers the list keeps.
    unsafe {
        uav_barrier(l);
        l.SetComputeRootSignature(&pass.root);
        l.SetComputeRoot32BitConstants(0, words.len() as u32, words.as_ptr().cast(), 0);
        l.SetComputeRootDescriptorTable(1, image);
        l.SetComputeRootDescriptorTable(2, image);
        l.SetComputeRootUnorderedAccessView(3, pass.cells.GetGPUVirtualAddress());
        l.SetComputeRootUnorderedAccessView(4, pass.points.GetGPUVirtualAddress());
        l.SetPipelineState(&pass.bound_reflect);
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
        // The root signature and the words sent agree on 28 constants (26 used, the
        // constant buffer padded to whole rows of four).
        assert!(SOURCE.contains("num32BitConstants=28"));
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
        assert!(SOURCE.contains("num32BitConstants=28"));
        assert!(SOURCE.contains("if (lamps > 0.0 && slow.a > 0.0)"));
        assert!(SOURCE.contains("dot(c, LUMA) / bound"));
    }

    /// `VICTORY_AMBIENT_SKY_FILL=<k>[,<vis>]`: parse, the words (15 to 17,
    /// after `lamps`, within the 24 root constants), the cells' room for it,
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
        // 22 words: level .. lamps (15), sky, sky_vis, sky_follow, room,
        // room_radius, spec_bound, indoor; the root signature has 24 (whole
        // rows of four) and the host sends 24.
        let block = &SOURCE[at("cbuffer Set")..at("};")];
        let words = block.matches("float ").count() + block.matches("uint ").count();
        assert_eq!(words, 26);
        assert!(SOURCE.contains("num32BitConstants=28"));
        // The cells' buffer has room for the sky's cells, its level and how
        // much of the screen is sky.
        assert_eq!(CELL_BYTES, (2 * CELLS + 1 + 25 * CELLS + CELLS + 1 + 1 + 1) * 16);
        assert!(SOURCE.contains("#define SKY (SHARES + 25 * CELLS)"));
        // Off (sky 0): the raise neither bounds nor fills by it.
        assert!(SOURCE.contains("bool fill = sky > 0.0 && sky_at.a > 0.0;"));
        assert!(SOURCE.contains("if (fill) top = max(top,"));
        assert!(SOURCE.contains("if (fill) now = max(now, sky_light);"));
        assert!(SKY_FOLLOW > 0.0 && SKY_FOLLOW < 1.0);
    }

    /// `VICTORY_AMBIENT_ROOM`, `_INDOOR` and `_SPECULAR_BOUND`: parse, the
    /// words (18 to 21, after `sky_follow`), the buffers' room, and that
    /// each is used only when set (0 leaves the passes as before).
    #[test]
    fn interior_settings() {
        assert_eq!(parse_room(""), None);
        assert_eq!(parse_room("0"), None);
        assert_eq!(parse_room("off"), None);
        assert_eq!(parse_room("1"), Some(Room { strength: 1.0, radius: 1.0 }));
        assert_eq!(parse_room(" 0.7 , 3 "), Some(Room { strength: 0.7, radius: 3.0 }));
        assert_eq!(parse_room("5,100"), Some(Room { strength: 1.0, radius: 8.0 }));
        assert_eq!(parse_room("1,0.1"), Some(Room { strength: 1.0, radius: 0.25 }));
        assert_eq!(parse_room("1,x"), Some(Room { strength: 1.0, radius: 1.0 }));
        assert_eq!(parse_indoor(""), 0.0);
        assert_eq!(parse_indoor("0"), 0.0);
        assert_eq!(parse_indoor("1"), 0.2);
        assert_eq!(parse_indoor("0.15"), 0.15);
        assert_eq!(parse_indoor("-1"), 0.0);
        let at = |name: &str| SOURCE.find(name).unwrap();
        assert!(at("float sky_follow;") < at("float room;"));
        assert!(at("float room;") < at("float room_radius;"));
        assert!(at("float room_radius;") < at("float spec_bound;"));
        assert!(at("float spec_bound;") < at("float indoor;"));
        assert!(at("float indoor;") < at("};"));
        // The cells end with how much of the screen is sky; the points with
        // the sky around each.
        assert!(SOURCE.contains("#define OUTDOORS (SKY + CELLS + 1)"));
        assert_eq!(CELL_BYTES / 16, 2 * CELLS + 1 + 25 * CELLS + CELLS + 1 + 1 + 1);
        assert!(SOURCE.contains("#define SKYPT (3 * PX * PY)"));
        assert_eq!(POINT_BYTES, 160 * 90 * 16 * 5);
        // Unset, each leaves the passes as they were.
        assert!(SOURCE.contains("if (room > 0.0) room_open = wide_open("));
        // The room's term is bounded (never a shadow) and NaN-safe.
        assert!(SOURCE.contains("#define ROOM_LEAST 0.4"));
        assert!(SOURCE.contains("return isnan(result) ? 1.0 : clamp(result, ROOM_LEAST, 1.0);"));
        assert!(SOURCE.contains("sky * open * vis * outdoors;"));
        // Indoors the air's bound falls to a quarter (unset: as before).
        assert!(SOURCE.contains("cap *= lerp(AIR_INDOORS, 1.0, outdoors);"));
        // Indoors the room's own light is the floor, in place of the sky's.
        assert!(SOURCE.contains("if (indoor > 0.0) now = max(now, room_fill);"));
        assert!(SOURCE.contains("} else if (has > cap) scattered[at] = c * (cap / has);"));
        assert!(SOURCE.contains("if (indoor > 0.0) {"));
        assert!(SOURCE.contains("(indoor > 0.0 ? lerp(INDOOR_MOST, most, outdoors) : most)"));
        assert!(SOURCE.contains("if (spec_bound > 0.0) {"));
        assert!(SOURCE.contains("if (slow.a <= 0.0 || spec_bound <= 0.0) return;"));
        // The words: unset gives 0 in 18 to 21.
        let w = words(0.8, 0.0, [1280, 720]);
        assert_eq!(w.len(), 28);
        assert_eq!(&w[22..], &[0, 0, 0, 0, 0, 0]);
        // The new terms: words 22 to 24 after `indoor`, gated in the source.
        let at = |name: &str| SOURCE.find(name).unwrap();
        assert!(at("float indoor;") < at("float ground;"));
        assert!(at("float ground;") < at("float spec_local;"));
        assert!(at("float spec_local;") < at("float edge;"));
        assert!(at("float edge;") < at("float spec_sky;"));
        assert!(at("float spec_sky;") < at("};"));
        assert!(SOURCE.contains("if (spec_sky > 0.0) {"));
        assert!(SOURCE.contains("now = lerp(now, title, open_dir);"));
        assert!(SOURCE.contains("#define UP (OUTDOORS + 1)"));
        assert!(SOURCE.contains("#define GRDPT (4 * PX * PY)"));
        assert!(SOURCE.contains("if (ground > 0.0) open = max(open, CREASE_LEAST);"));
        assert!(SOURCE.contains("lerp(found, cells[CELLS].rgb, spec_local > 0.0 ? 0.0 : 0.2)"));
        assert!(SOURCE.contains("if (rel >= EDGE_REL) w = 0.0;"));
        assert_eq!(w[6], 1280);
        assert_eq!(w[7], 720);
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
        make_from(&host.device, true, |bytes| host.uav_buffer(bytes)).expect("the fast passes");
    }

    #[cfg(test)]
    fn run_gpu_ambient_compare(bench_iters: usize) {
        use windows::Win32::Graphics::Dxgi::Common::*;
        let Some(host) = host() else {
            return;
        };
        let dev = &host.device;
        let base = make_from(dev, false, |b| host.uav_buffer(b)).expect("base pass");
        let opt = make_from(dev, true, |b| host.uav_buffer(b)).expect("fast pass");

        let (w, h) = (1280u32, 720u32);
        let (rw, rh) = (640u32, 360u32);
        let mk_tex = |tw: u32, th: u32, fmt: DXGI_FORMAT, flags: D3D12_RESOURCE_FLAGS, state: D3D12_RESOURCE_STATES| -> ID3D12Resource {
            let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(tw),
                Height: th,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: fmt,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: flags,
                ..Default::default()
            };
            let mut r: Option<ID3D12Resource> = None;
            // SAFETY: valid device and texture desc.
            unsafe { dev.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut r).unwrap() };
            r.unwrap()
        };

        let depth = mk_tex(w, h, DXGI_FORMAT_R32_FLOAT, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
        let rad = mk_tex(w, h, DXGI_FORMAT_R16G16B16A16_FLOAT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_DEST);
        let light_base = mk_tex(w, h, DXGI_FORMAT_R32_UINT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_DEST);
        let light_fast = mk_tex(w, h, DXGI_FORMAT_R32_UINT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_DEST);
        let refl_base = mk_tex(rw, rh, DXGI_FORMAT_R16G16B16A16_FLOAT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_DEST);
        let refl_fast = mk_tex(rw, rh, DXGI_FORMAT_R16G16B16A16_FLOAT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_DEST);

        // Populate synthetic 720p scene: top sky strip, sloped ground, walls with depth edges, bright lamp patches.
        let depth_pitch = (w * 4).next_multiple_of(256);
        let (up_depth, p_depth) = host.upload_buffer(u64::from(depth_pitch * h)).unwrap();
        let rad_pitch = (w * 8).next_multiple_of(256);
        let (up_rad, p_rad) = host.upload_buffer(u64::from(rad_pitch * h)).unwrap();
        let light_pitch = (w * 4).next_multiple_of(256);
        let (up_light, p_light) = host.upload_buffer(u64::from(light_pitch * h)).unwrap();
        let refl_pitch = (rw * 8).next_multiple_of(256);
        let (up_refl, p_refl) = host.upload_buffer(u64::from(refl_pitch * rh)).unwrap();

        let f32_to_f16 = |x: f32| -> u16 {
            let b = x.to_bits();
            let s = ((b >> 16) & 0x8000) as u16;
            let e = ((b >> 23) & 0xff) as i32 - 127 + 15;
            let m = ((b >> 13) & 0x3ff) as u16;
            if e <= 0 { s } else if e >= 31 { s | 0x7c00 } else { s | ((e as u16) << 10) | m }
        };
        let pack_r9g9b9e5 = |r: f32, g: f32, b: f32| -> u32 {
            let top = r.max(g).max(b).max(1e-9);
            let mut e = (top.log2().floor() as i32 + 16).clamp(0, 31);
            let mut scale = (24 - e) as f32;
            scale = 2.0f32.powf(scale);
            if top * scale >= 511.5 { e = (e + 1).min(31); scale = 2.0f32.powf((24 - e) as f32); }
            let mr = ((r * scale + 0.5) as u32).min(511);
            let mg = ((g * scale + 0.5) as u32).min(511);
            let mb = ((b * scale + 0.5) as u32).min(511);
            mr | (mg << 9) | (mb << 18) | ((e as u32) << 27)
        };
        // SAFETY: mapped upload buffers sized for full pitch * height.
        unsafe {
            for y in 0..h {
                let drow = std::slice::from_raw_parts_mut(p_depth.add((y * depth_pitch) as usize).cast::<f32>(), w as usize);
                let rrow = std::slice::from_raw_parts_mut(p_rad.add((y * rad_pitch) as usize).cast::<[u16; 4]>(), w as usize);
                let lrow = std::slice::from_raw_parts_mut(p_light.add((y * light_pitch) as usize).cast::<u32>(), w as usize);
                for x in 0..w {
                    let z = if y < 140 {
                        10000.0f32
                    } else if x > 500 && x < 780 && y < 480 {
                        4.5 + ((x - 500) as f32) * 0.005
                    } else {
                        2.0 + ((h - y) as f32) * 0.08
                    };
                    drow[x as usize] = 0.05 / z;
                    let lamp = if (x % 160) < 8 && (y % 120) < 8 { 8.0 } else { 0.0 };
                    let rr = 0.35 + 0.4 * (x as f32 / w as f32) + lamp;
                    let rg = 0.30 + 0.3 * (y as f32 / h as f32) + lamp * 0.8;
                    let rb = 0.25 + 0.5 * ((1.0 - y as f32 / h as f32)) + lamp * 0.5;
                    rrow[x as usize] = [f32_to_f16(rr), f32_to_f16(rg), f32_to_f16(rb), f32_to_f16(1.0)];
                    lrow[x as usize] = pack_r9g9b9e5(rr * 0.5, rg * 0.5, rb * 0.5);
                }
            }
            for y in 0..rh {
                let row = std::slice::from_raw_parts_mut(p_refl.add((y * refl_pitch) as usize).cast::<[u16; 4]>(), rw as usize);
                for x in 0..rw {
                    row[x as usize] = [f32_to_f16(0.4), f32_to_f16(0.5), f32_to_f16(0.7), f32_to_f16(1.0)];
                }
            }
        }

        // Shader-visible descriptor heap: 0=depth SRV, 1=rad UAV, 2=light_base UAV, 3=light_fast UAV, 4=refl_base UAV, 5=refl_fast UAV.
        let heap: ID3D12DescriptorHeap = unsafe {
            dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 6,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            }).unwrap()
        };
        let inc = unsafe { dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) } as usize;
        let cpu0 = unsafe { heap.GetCPUDescriptorHandleForHeapStart() };
        let gpu0 = unsafe { heap.GetGPUDescriptorHandleForHeapStart() };
        let cpu = |i: usize| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu0.ptr + i * inc };
        let gpu = |i: usize| D3D12_GPU_DESCRIPTOR_HANDLE { ptr: gpu0.ptr + (i * inc) as u64 };
        unsafe {
            dev.CreateShaderResourceView(
                &depth,
                Some(&D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_FLOAT,
                    ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() },
                    },
                }),
                cpu(0),
            );
            let mk_uav = |res: &ID3D12Resource, fmt: DXGI_FORMAT, slot: usize| {
                dev.CreateUnorderedAccessView(
                    res,
                    None,
                    Some(&D3D12_UNORDERED_ACCESS_VIEW_DESC {
                        Format: fmt,
                        ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                            Texture2D: D3D12_TEX2D_UAV::default(),
                        },
                    }),
                    cpu(slot),
                );
            };
            mk_uav(&rad, DXGI_FORMAT_R16G16B16A16_FLOAT, 1);
            mk_uav(&light_base, DXGI_FORMAT_R32_UINT, 2);
            mk_uav(&light_fast, DXGI_FORMAT_R32_UINT, 3);
            mk_uav(&refl_base, DXGI_FORMAT_R16G16B16A16_FLOAT, 4);
            mk_uav(&refl_fast, DXGI_FORMAT_R16G16B16A16_FLOAT, 5);
        }

        // Fixed gameplay knobs (matching run 170821 preset: level=0.8, lamps=6, sky=0.5/0.5, room=1/1, spec_bound=10, indoor=0.2).
        let mk_words = |lvl: f32, cnst: f32| -> [u32; 28] {
            [
                lvl.to_bits(), cnst.to_bits(), 1.0f32.to_bits(), 0.6f32.to_bits(),
                0.05f32.to_bits(), 0.55f32.to_bits(), w, h,
                0.08f32.to_bits(), 10.0f32.to_bits(), 1.5f32.to_bits(), 0.0f32.to_bits(),
                0.0f32.to_bits(), 0.0f32.to_bits(), 6.0f32.to_bits(),
                0.5f32.to_bits(), 0.5f32.to_bits(), SKY_FOLLOW.to_bits(),
                1.0f32.to_bits(), 1.0f32.to_bits(), 10.0f32.to_bits(), 0.2f32.to_bits(),
                0.0f32.to_bits(), 0.0f32.to_bits(), 0.0f32.to_bits(), 0.0f32.to_bits(),
                0, 0,
            ]
        };
        let w_rad = mk_words(0.0, 0.0);
        let w_miss = mk_words(1.0, 0.0);
        let w_res = mk_words(0.8, 0.0);

        let freq = unsafe { host.queue().GetTimestampFrequency().unwrap() } as f64;
        let qcount = 64u32;
        let mut qheap: Option<ID3D12QueryHeap> = None;
        unsafe {
            dev.CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: qcount, NodeMask: 0 }, &mut qheap).unwrap();
        }
        let qheap = qheap.unwrap();
        let qback = host.read_back_buffer(u64::from(qcount) * 8).unwrap();
        let rb_light_base = host.read_back_buffer(u64::from(light_pitch * h)).unwrap();
        let rb_light_fast = host.read_back_buffer(u64::from(light_pitch * h)).unwrap();
        let rb_refl_base = host.read_back_buffer(u64::from(refl_pitch * rh)).unwrap();
        let rb_refl_fast = host.read_back_buffer(u64::from(refl_pitch * rh)).unwrap();

        let alloc: ID3D12CommandAllocator = unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap() };
        let list: ID3D12GraphicsCommandList = unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap() };
        let fence: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap() };
        let mut fval = 0u64;
        let mut exec = |l: &ID3D12GraphicsCommandList| {
            unsafe {
                l.Close().unwrap();
                host.queue().ExecuteCommandLists(&[Some(l.clone().into())]);
                fval += 1;
                host.queue().Signal(&fence, fval).unwrap();
                while fence.GetCompletedValue() < fval {
                    std::thread::yield_now();
                }
                alloc.Reset().unwrap();
                l.Reset(&alloc, None).unwrap();
            }
        };

        // Upload textures and transition to usable states.
        let copy_tex = |l: &ID3D12GraphicsCommandList, dst: &ID3D12Resource, src: &ID3D12Resource, tw: u32, th: u32, fmt: DXGI_FORMAT, pitch: u32| {
            let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(dst.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(src.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: fmt, Width: tw, Height: th, Depth: 1, RowPitch: pitch },
                    },
                },
            };
            unsafe { l.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None) };
            let _ = std::mem::ManuallyDrop::into_inner(dst_loc.pResource);
            let _ = std::mem::ManuallyDrop::into_inner(src_loc.pResource);
        };
        let trans = |res: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES| {
            crate::host::transition(res, before, after)
        };
        copy_tex(&list, &depth, &up_depth, w, h, DXGI_FORMAT_R32_FLOAT, depth_pitch);
        copy_tex(&list, &rad, &up_rad, w, h, DXGI_FORMAT_R16G16B16A16_FLOAT, rad_pitch);
        copy_tex(&list, &light_base, &up_light, w, h, DXGI_FORMAT_R32_UINT, light_pitch);
        copy_tex(&list, &light_fast, &up_light, w, h, DXGI_FORMAT_R32_UINT, light_pitch);
        copy_tex(&list, &refl_base, &up_refl, rw, rh, DXGI_FORMAT_R16G16B16A16_FLOAT, refl_pitch);
        copy_tex(&list, &refl_fast, &up_refl, rw, rh, DXGI_FORMAT_R16G16B16A16_FLOAT, refl_pitch);
        unsafe {
            list.ResourceBarrier(&[
                trans(&depth, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE),
                trans(&rad, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                trans(&light_base, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                trans(&light_fast, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                trans(&refl_base, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                trans(&refl_fast, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
            ]);
        }
        exec(&list);

        let record_one = |l: &ID3D12GraphicsCommandList, p: &Pass, is_fast: bool, light_slot: usize, refl_slot: usize, ts_base: Option<u32>| {
            let ts = |off: u32| {
                if let Some(b) = ts_base {
                    unsafe { l.EndQuery(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, b + off) };
                }
            };
            unsafe {
                l.SetDescriptorHeaps(&[Some(heap.clone())]);
                l.SetComputeRootSignature(&p.root);
                l.SetComputeRootDescriptorTable(1, gpu(0));
                l.SetComputeRootUnorderedAccessView(3, p.cells.GetGPUVirtualAddress());
                l.SetComputeRootUnorderedAccessView(4, p.points.GetGPUVirtualAddress());

                // 1) Radiance
                ts(0);
                l.SetComputeRoot32BitConstants(0, 28, w_rad.as_ptr().cast(), 0);
                l.SetComputeRootDescriptorTable(2, gpu(1));
                l.SetPipelineState(&p.keep);
                l.Dispatch(8, 9, 1);
                if is_fast { uav_barrier_on(l, &[&p.cells]); } else { uav_barrier(l); }
                ts(1);
                l.SetPipelineState(&p.mean);
                l.Dispatch(1, 1, 1);
                if is_fast { uav_barrier_on(l, &[&p.cells]); } else { uav_barrier(l); }
                ts(2);

                // 2) Miss
                l.SetComputeRoot32BitConstants(0, 28, w_miss.as_ptr().cast(), 0);
                l.SetComputeRootDescriptorTable(2, gpu(refl_slot));
                l.SetPipelineState(&p.place);
                l.Dispatch(8, 9, 1);
                if is_fast { uav_barrier_on(l, &[&p.cells]); } else { uav_barrier(l); }
                ts(3);
                l.SetPipelineState(&p.gather);
                if is_fast { l.Dispatch(10, 12, 1); uav_barrier_on(l, &[&p.points]); } else { l.Dispatch(20, 45, 1); uav_barrier(l); }
                ts(4);
                l.SetPipelineState(&p.reflect);
                l.Dispatch(rw.div_ceil(8), rh.div_ceil(8), 1);
                uav_barrier(l);
                ts(5);

                // 3) Resolve
                l.SetComputeRoot32BitConstants(0, 28, w_res.as_ptr().cast(), 0);
                l.SetComputeRootDescriptorTable(2, gpu(light_slot));
                if is_fast {
                    l.SetPipelineState(&p.place);
                    l.Dispatch(8, 9, 1);
                    l.SetPipelineState(&p.sky_cells);
                    l.Dispatch(8, 9, 1);
                    uav_barrier_on(l, &[&p.cells]);
                    ts(6);
                    l.SetPipelineState(&p.gather);
                    l.Dispatch(10, 12, 1);
                    l.SetPipelineState(&p.sky_level);
                    l.Dispatch(1, 1, 1);
                    uav_barrier_on(l, &[&p.cells, &p.points]);
                    ts(7);
                    l.SetPipelineState(&p.raise);
                    l.Dispatch(w.div_ceil(8), h.div_ceil(8), 1);
                    uav_barrier(l);
                    ts(8);
                } else {
                    l.SetPipelineState(&p.place);
                    l.Dispatch(8, 9, 1);
                    uav_barrier(l);
                    l.SetPipelineState(&p.gather);
                    l.Dispatch(20, 45, 1);
                    uav_barrier(l);
                    ts(6);
                    l.SetPipelineState(&p.sky_cells);
                    l.Dispatch(8, 9, 1);
                    uav_barrier(l);
                    l.SetPipelineState(&p.sky_level);
                    l.Dispatch(1, 1, 1);
                    uav_barrier(l);
                    ts(7);
                    l.SetPipelineState(&p.raise);
                    l.Dispatch(w.div_ceil(8), h.div_ceil(8), 1);
                    uav_barrier(l);
                    ts(8);
                }
            }
        };

        // Correctness pass: 1 frame each from identical inputs.
        record_one(&list, &base, false, 2, 4, None);
        record_one(&list, &opt, true, 3, 5, None);
        let rb_tex = |l: &ID3D12GraphicsCommandList, src: &ID3D12Resource, dst: &ID3D12Resource, tw: u32, th: u32, fmt: DXGI_FORMAT, pitch: u32| {
            let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(src.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(dst.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: fmt, Width: tw, Height: th, Depth: 1, RowPitch: pitch },
                    },
                },
            };
            unsafe { l.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None) };
            let _ = std::mem::ManuallyDrop::into_inner(src_loc.pResource);
            let _ = std::mem::ManuallyDrop::into_inner(dst_loc.pResource);
        };
        let rb_cells_base = host.read_back_buffer(CELL_BYTES).unwrap();
        let rb_cells_fast = host.read_back_buffer(CELL_BYTES).unwrap();
        let rb_pts_base = host.read_back_buffer(POINT_BYTES).unwrap();
        let rb_pts_fast = host.read_back_buffer(POINT_BYTES).unwrap();
        unsafe {
            list.ResourceBarrier(&[
                trans(&light_base, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE),
                trans(&light_fast, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE),
                trans(&refl_base, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE),
                trans(&refl_fast, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE),
                trans(&base.cells, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE),
                trans(&opt.cells, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE),
                trans(&base.points, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE),
                trans(&opt.points, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE),
            ]);
            list.CopyResource(&rb_cells_base, &base.cells);
            list.CopyResource(&rb_cells_fast, &opt.cells);
            list.CopyResource(&rb_pts_base, &base.points);
            list.CopyResource(&rb_pts_fast, &opt.points);
        }
        rb_tex(&list, &light_base, &rb_light_base, w, h, DXGI_FORMAT_R32_UINT, light_pitch);
        rb_tex(&list, &light_fast, &rb_light_fast, w, h, DXGI_FORMAT_R32_UINT, light_pitch);
        rb_tex(&list, &refl_base, &rb_refl_base, rw, rh, DXGI_FORMAT_R16G16B16A16_FLOAT, refl_pitch);
        rb_tex(&list, &refl_fast, &rb_refl_fast, rw, rh, DXGI_FORMAT_R16G16B16A16_FLOAT, refl_pitch);
        exec(&list);
        unsafe {
            let (mut cb, mut cf, mut pb, mut pf) = (std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
            rb_cells_base.Map(0, None, Some(&mut cb)).unwrap();
            rb_cells_fast.Map(0, None, Some(&mut cf)).unwrap();
            rb_pts_base.Map(0, None, Some(&mut pb)).unwrap();
            rb_pts_fast.Map(0, None, Some(&mut pf)).unwrap();
            let sb = std::slice::from_raw_parts(cb.cast::<[f32; 4]>(), (CELL_BYTES / 16) as usize);
            let sf = std::slice::from_raw_parts(cf.cast::<[f32; 4]>(), (CELL_BYTES / 16) as usize);
            let pts_b = std::slice::from_raw_parts(pb.cast::<[f32; 4]>(), (POINT_BYTES / 16) as usize);
            let pts_f = std::slice::from_raw_parts(pf.cast::<[f32; 4]>(), (POINT_BYTES / 16) as usize);
            let c = CELLS as usize;
            let sky = 2 * c + 1 + 25 * c;
            let mut diff_lit = 0usize;
            let mut diff_pos = 0usize;
            for i in 0..c {
                if (0..4).any(|k| (sb[i][k] - sf[i][k]).abs() > 1e-4) {
                    if diff_lit < 3 { eprintln!("  lit diff[{i}]: base={:?} fast={:?}", sb[i], sf[i]); }
                    diff_lit += 1;
                }
                if (0..4).any(|k| (sb[c + 1 + i][k] - sf[c + 1 + i][k]).abs() > 1e-2) {
                    if diff_pos < 3 { eprintln!("  pos diff[{i}]: base={:?} fast={:?}", sb[c + 1 + i], sf[c + 1 + i]); }
                    diff_pos += 1;
                }
            }
            let mut diff_pts = 0usize;
            for i in 0..(3 * 160 * 90) {
                if (0..4).any(|k| (pts_b[i][k] - pts_f[i][k]).abs() > 1e-3) {
                    if diff_pts < 3 { eprintln!("  pts diff[{i}]: base={:?} fast={:?}", pts_b[i], pts_f[i]); }
                    diff_pts += 1;
                }
            }
            eprintln!("diffs: lit={diff_lit}/{c} pos={diff_pos}/{c} pts={diff_pts}/43200");
            eprintln!("cells[CELLS] (mean): base={:?} fast={:?}", sb[c], sf[c]);
            eprintln!("cells[SKY+CELLS] (sky_level): base={:?} fast={:?}", sb[sky + c], sf[sky + c]);
            eprintln!("cells[OUTDOORS]: base={:?} fast={:?}", sb[sky + c + 1], sf[sky + c + 1]);
            rb_cells_base.Unmap(0, None);
            rb_cells_fast.Unmap(0, None);
            rb_pts_base.Unmap(0, None);
            rb_pts_fast.Unmap(0, None);
        }

        // Compare unpacked R9G9B9E5 light and RGBA16F reflections.
        let unpack = |v: u32| -> [f32; 3] {
            let s = 2.0f32.powf((v >> 27) as f32 - 24.0);
            [(v & 511) as f32 * s, ((v >> 9) & 511) as f32 * s, ((v >> 18) & 511) as f32 * s]
        };
        let f16_to_f32 = |h: u16| -> f32 {
            let s = u32::from(h >> 15) << 31;
            let e = ((h >> 10) & 31) as i32;
            let m = u32::from(h & 1023);
            if e == 0 { 0.0 } else { f32::from_bits(s | (((e - 15 + 127) as u32) << 23) | (m << 13)) }
        };
        let (mut max_l_err, mut l_over) = (0.0f32, 0usize);
        let (mut max_r_err, mut r_over) = (0.0f32, 0usize);
        unsafe {
            let (mut pb, mut pf) = (std::ptr::null_mut(), std::ptr::null_mut());
            rb_light_base.Map(0, None, Some(&mut pb)).unwrap();
            rb_light_fast.Map(0, None, Some(&mut pf)).unwrap();
            for y in 0..h {
                let sb = std::slice::from_raw_parts((pb as *const u8).add((y * light_pitch) as usize).cast::<u32>(), w as usize);
                let sf = std::slice::from_raw_parts((pf as *const u8).add((y * light_pitch) as usize).cast::<u32>(), w as usize);
                for x in 0..w as usize {
                    let a = unpack(sb[x]);
                    let b = unpack(sf[x]);
                    let mag = a[0].max(a[1]).max(a[2]).max(1.0);
                    let err = (a[0] - b[0]).abs().max((a[1] - b[1]).abs()).max((a[2] - b[2]).abs()) / mag;
                    if err > max_l_err { max_l_err = err; }
                    if err > 0.02 { l_over += 1; }
                }
            }
            rb_light_base.Unmap(0, None);
            rb_light_fast.Unmap(0, None);

            let (mut rb, mut rf) = (std::ptr::null_mut(), std::ptr::null_mut());
            rb_refl_base.Map(0, None, Some(&mut rb)).unwrap();
            rb_refl_fast.Map(0, None, Some(&mut rf)).unwrap();
            for y in 0..rh {
                let sb = std::slice::from_raw_parts((rb as *const u8).add((y * refl_pitch) as usize).cast::<[u16; 4]>(), rw as usize);
                let sf = std::slice::from_raw_parts((rf as *const u8).add((y * refl_pitch) as usize).cast::<[u16; 4]>(), rw as usize);
                for x in 0..rw as usize {
                    for c in 0..3 {
                        let a = f16_to_f32(sb[x][c]);
                        let b = f16_to_f32(sf[x][c]);
                        let err = (a - b).abs() / a.abs().max(1.0);
                        if err > max_r_err { max_r_err = err; }
                        if err > 0.02 { r_over += 1; }
                    }
                }
            }
            rb_refl_base.Unmap(0, None);
            rb_refl_fast.Unmap(0, None);
        }
        // Only a tiny fraction of pixels near hard depth edges can differ due to 1-ULP trig rounding on `round(o)`.
        let total_l = (w * h) as usize;
        let total_r = (rw * rh * 3) as usize;
        assert!(
            l_over * 1000 < total_l,
            "light mismatch: {l_over}/{total_l} pixels >2% err (max_rel={max_l_err:.4})"
        );
        assert!(
            r_over * 1000 < total_r,
            "reflect mismatch: {r_over}/{total_r} channels >2% err (max_rel={max_r_err:.4})"
        );
        eprintln!(
            "ambient GPU correctness: light >2% err {l_over}/{total_l} (max_rel={max_l_err:.5}); \
             reflect >2% err {r_over}/{total_r} (max_rel={max_r_err:.5})"
        );

        if bench_iters == 0 {
            return;
        }
        unsafe {
            list.ResourceBarrier(&[
                trans(&light_base, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                trans(&light_fast, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                trans(&refl_base, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                trans(&refl_fast, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                trans(&base.cells, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                trans(&opt.cells, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                trans(&base.points, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                trans(&opt.points, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
            ]);
        }
        exec(&list);

        let mut base_tot = [0.0f64; 8];
        let mut fast_tot = [0.0f64; 8];
        let warmup = 10usize;
        for it in 0..(warmup + bench_iters) {
            record_one(&list, &base, false, 2, 4, Some(0));
            record_one(&list, &opt, true, 3, 5, Some(16));
            unsafe {
                list.ResolveQueryData(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, 0, 9, &qback, 0);
                list.ResolveQueryData(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, 16, 9, &qback, 16 * 8);
            }
            exec(&list);
            if it >= warmup {
                unsafe {
                    let mut p = std::ptr::null_mut();
                    qback.Map(0, None, Some(&mut p)).unwrap();
                    let ts = std::slice::from_raw_parts(p.cast::<u64>(), 32);
                    for k in 0..8 {
                        base_tot[k] += (ts[k + 1].saturating_sub(ts[k]) as f64) * 1000.0 / freq;
                        fast_tot[k] += (ts[16 + k + 1].saturating_sub(ts[16 + k]) as f64) * 1000.0 / freq;
                    }
                    qback.Unmap(0, None);
                }
            }
        }
        let n = bench_iters as f64;
        let b_sum: f64 = base_tot.iter().sum::<f64>() / n;
        let f_sum: f64 = fast_tot.iter().sum::<f64>() / n;
        let labels = ["keep", "mean", "miss_place", "miss_gather", "reflect", "res_pre1", "res_pre2", "raise"];
        eprintln!("=== EXP-2 RTX 3070 GPU Benchmark ({bench_iters} warm iters, 1280x720 + 640x360) ===");
        for k in 0..8 {
            let bm = base_tot[k] / n;
            let fm = fast_tot[k] / n;
            eprintln!("  {:12}: base {:6.3} ms | fast {:6.3} ms | {:5.2}x", labels[k], bm, fm, bm / fm.max(1e-6));
        }
        eprintln!(
            "  TOTAL       : base {:6.3} ms | fast {:6.3} ms | {:5.2}x (saved {:+.3} ms/frame)",
            b_sum,
            f_sum,
            b_sum / f_sum.max(1e-6),
            b_sum - f_sum
        );
    }

    #[test]
    fn fast_passes_match_baseline_on_gpu() {
        run_gpu_ambient_compare(0);
    }

    #[test]
    #[ignore]
    fn exp2_ambient_gpu_bench() {
        run_gpu_ambient_compare(40);
    }
}
