//! Host pipelines are made by workers, not by the title thread that first
//! records a draw with them. Translating a shader and the host driver's
//! compile take from milliseconds to seconds each (structurisation of the
//! biggest compute programs ~0.4 s, some driver compiles 3.4 s), and
//! the title's first world frame wants over 1,200 new pipelines: made
//! on its recording threads, that frame took more than 30 s and the
//! title's GPU watchdog ended the run (decision 0007, "Pipelines made off
//! the title's threads").
//!
//! A first use queues the pipeline and waits for it within a budget per
//! frame, so the cheap ones (menus, one-off passes such as a colour-grading
//! bake) are there at once as before; past the budget a draw or dispatch
//! whose pipeline is not ready is dropped, as an untranslated one is.
//!
//! The default budget is half a second per title frame. A pass the title
//! runs only once and whose pipeline takes longer is lost. Passes over the
//! screen (no vertex input, no depth) have workers and a longer budget of
//! their own ([`screen_budget`]): the title fills its lighting tables with
//! such draws once, at the world's first frame, and behind a world's worth of
//! pipelines they were dropped; that run had no lamps and no diffuse light to
//! its end (run textures-d2, the first after a new translation; Belobug
//! 18e57db8 found the same).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::Shader;
use super::host::{GraphicsState, HostPipeline, TargetFormats};

/// What a host pipeline is made from, and the host pipeline once made.
pub(crate) struct Pending {
    shaders: Vec<Arc<Shader>>,
    pub(crate) graphics: Option<Box<GraphicsState>>,
    queue_state: AtomicU8,
    /// Taken by a worker from [`Queue::slow`].
    was_slow: AtomicBool,
    made: OnceLock<Option<HostPipeline>>,
    /// What identifies it across runs (shader containers and state), and
    /// whether a draw or dispatch has requested it yet.
    key: String,
    used: AtomicBool,
    /// A pass over the screen ([`GraphicsState::screen_pass`]) or a confirmed
    /// opening-scene / bake producer that must never sit behind cold RT shaders.
    screen: bool,
    /// Confirmed first-scene / bake producer prepared early even on a cold cache.
    scene_input: bool,
    /// Why this pipeline is intentionally skipped (e.g. RT resolve without BVH).
    left_out: Option<&'static str>,
    /// When a draw or dispatch first asked for it ([`stamp`]; 0: none has),
    /// and when it was put on [`Queue::requested`] (0: it was not). Both for
    /// [`skip_wait`].
    asked_ms: AtomicU64,
    queued_ms: AtomicU64,
    /// The title frame of the first ask (`u64::MAX`: none yet), and whether
    /// it was put in a front lane ([`request_front`]; set under [`QUEUE`]'s
    /// lock, read outside it only as a hint).
    asked_frame: AtomicU64,
    fronted: AtomicBool,
    /// Drawn into colour targets and a depth target alike, with at least
    /// [`colour_first_targets`] of the former: made before the other
    /// requested ones ([`Queue::colour`]).
    colour_first: bool,
    /// The formats its state declares for what a draw draws into (zeros
    /// without a graphics state), and the same shaders and state for other
    /// formats bound at a draw ([`for_formats`], `VICTORY_TARGET_VARIANTS`):
    /// a chain from the title's pipeline, one link per set of formats met.
    pub(crate) formats: TargetFormats,
    variant: OnceLock<Arc<Pending>>,
}

/// `VICTORY_PIPELINE_COLOUR_FIRST=<n>` (unset or 0: off): requested
/// pipelines that draw into `n` or more colour targets and a depth target
/// are made before the other requested ones (passes over the screen still
/// go first). 1 puts every such pipeline ahead of the depth-only ones (the
/// title's depth prepass and shadows); 3 only the G-buffer kinds.
///
/// Why (`docs/findings-2026-11.md`): with `--fox2-fast`
/// (`VICTORY_PIPELINE_WAIT_BACKLOG=64`, `VICTORY_PIPELINE_WAIT_ONCE=1`) a draw
/// whose pipeline is not made is dropped without a wait. In one line, first
/// come first made, the depth prepass pipeline of a newly streamed object is
/// asked for (and made) before its G-buffer one, so for as long as the line is
/// (20-35 s at 100 queued, run 20261127-155317) the object has its depth
/// and shadow but no G-buffer draw: it shows whatever the G-buffer held
/// there, a flat lime green on whole vehicles.
fn colour_first_targets() -> u32 {
    static N: OnceLock<u32> = OnceLock::new();
    *N.get_or_init(|| {
        let n = std::env::var("VICTORY_PIPELINE_COLOUR_FIRST").ok().and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(0);
        if n > 0 {
            tracing::info!(
                targets = n,
                "pipelines drawing into {n} or more colour targets and a depth target are made before other requested ones \
                 (VICTORY_PIPELINE_COLOUR_FIRST)"
            );
        }
        n
    })
}

/// Whether a pipeline of `graphics` goes in the colour lane when `least`
/// colour targets are asked for (0: none does): a depth target, at least
/// `least` colour targets, not a pass over the screen.
fn goes_colour_first(graphics: Option<&GraphicsState>, screen: bool, least: u32) -> bool {
    least > 0
        && !screen
        && graphics.is_some_and(|g| {
            g.depth_format != windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN
                && g.targets.NumRenderTargets >= least
        })
}

/// Pipelines put in the colour lane since the start ([`colour_first_targets`]).
static COLOUR_FIRST: AtomicU64 = AtomicU64::new(0);

/// `VICTORY_PIPELINE_REQUEST_FRONT=1` (off by default): a pipeline that a
/// draw or dispatch asks for while it is queued and no worker has begun it
/// goes into a front lane that the workers take before the other requested
/// ones ([`Queue::front`], [`Queue::front_colour`]):
/// - one queued at creation (the early or slow lane, known from earlier
///   runs to be needed) at its first ask, instead of the back of the line;
/// - one already requested that is asked for again in a later frame (it is
///   still drawn with, not a pass run once or an object gone again).
///
/// Passes over the screen keep their own lane, ahead of all. Within the
/// front, colour-and-depth pipelines ([`colour_first_targets`]) go first, as
/// in the line behind it. So that the line behind it is not starved, one of
/// every [`FRONT_RUN`] + 1 takes goes to it while both have work.
///
/// Why (`docs/findings-2026-11.md`): the title's auto-exposure computes,
/// queued at creation in the slow lane, went to the back of a requested line
/// of hundreds at the world's first frame, and with
/// `VICTORY_PIPELINE_WAIT_BACKLOG=64` every dispatch of them was dropped
/// until the line reached them (27-153 s of black world).
fn request_front() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_PIPELINE_REQUEST_FRONT").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                "requested pipelines queued at creation or asked for again go before the others \
                 (VICTORY_PIPELINE_REQUEST_FRONT)"
            );
        }
        on
    })
}

/// Takes in a row from the front lanes while the other requested lanes have
/// work, before one of theirs ([`request_front`]).
const FRONT_RUN: u32 = 3;

/// Pipelines put in a front lane since the last line of [`fronted_said`]:
/// from the early or slow lane at their first ask, and asked for again in a
/// later frame; and since the start, both together.
static FRONTED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static FRONTED_ALL: AtomicU64 = AtomicU64::new(0);

/// One line of [`FRONTED`] at most every second, from the thread that has
/// just put one in a front lane; `front` and `behind` are the front lanes'
/// and the other requested lanes' lengths then.
fn fronted_said(front: usize, behind: usize) {
    static SAID_MS: AtomicU64 = AtomicU64::new(0);
    let (now, last) = (stamp(), SAID_MS.load(Ordering::Relaxed));
    if now.saturating_sub(last) < 1_000 || SAID_MS.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err() {
        return;
    }
    let n: Vec<u64> = FRONTED.iter().map(|n| n.swap(0, Ordering::Relaxed)).collect();
    tracing::info!(
        "requested pipelines moved to the front in the last {:.1} s: {} queued at creation (early/slow), {} asked for again \
         in a later frame; {} in the front lanes, {} requested behind them, {} being made (VICTORY_PIPELINE_REQUEST_FRONT)",
        if last == 0 { 0.0 } else { now.saturating_sub(last) as f64 / 1e3 },
        n[0],
        n[1],
        front,
        behind,
        waiting(),
    );
}

/// Whether a draw or dispatch in `frame` asking again for a pipeline in
/// `state` moves it to a front lane: requested, not begun, not in a front
/// lane yet, first asked for in an earlier frame (`asked`; `u64::MAX`: not
/// noted yet).
fn fronts_again(fronted: bool, state: u8, asked: u64, frame: u64) -> bool {
    !fronted && state == REQUESTED && asked != u64::MAX && asked < frame
}

/// A draw or dispatch in `frame` asks again for `p`, which is not made
/// ([`request_front`], [`fronts_again`]).
fn ask_again(p: &Arc<Pending>, frame: u64) {
    if !fronts_again(
        p.fronted.load(Ordering::Relaxed),
        p.queue_state.load(Ordering::Relaxed),
        p.asked_frame.load(Ordering::Relaxed),
        frame,
    ) || !workers()
    {
        return;
    }
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if !queue.refront(p) {
        return;
    }
    FRONTED[1].fetch_add(1, Ordering::Relaxed);
    FRONTED_ALL.fetch_add(1, Ordering::Relaxed);
    FRONT_MS.store(queue.front_ms(), Ordering::Relaxed);
    let lengths = queue.lengths();
    drop(queue);
    fronted_said(lengths.0, lengths.1);
}

/// Whether a compute shader of the pipeline carries `name`, a pipeline from
/// pieces by the book's record of its program (`Shader::has_name`).
fn named(shaders: &[Arc<Shader>], name: &[u8]) -> bool {
    shaders.iter().any(|s| s.stage == "compute" && s.has_name(name))
}

/// Shader hashes whose pipelines are left out in every build
/// (`VICTORY_LEAVE_OUT=<16 hex digits>[,..]`; `VICTORY_SKIP_PIPELINES` does
/// the same in diagnostics builds only). The decal heap's
/// `CS_DefragHeap_ComputeRelocations` (02384a60fda6f2d0), translatable for
/// 32-lane hosts through host waves that meet by spinning, took 11.85 ms of
/// the card a frame in the first gameplay area (timing run, 2026-11-26).
/// The hashes are those of the title's own containers, and a pipeline made
/// from pieces (`VICTORY_PIPELINE_PIECES=1`) is left out when the title's
/// container of the same program is named (`Shader::is`).
fn leave_out() -> &'static [String] {
    static HASHES: OnceLock<Vec<String>> = OnceLock::new();
    HASHES.get_or_init(|| {
        std::env::var("VICTORY_LEAVE_OUT")
            .unwrap_or_default()
            .split(',')
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()))
            .collect()
    })
}

/// The light in the water's volume, in tiles (`water_shading:CS_TransmissionVolumetrics_Tiled`
/// and `_Tiled_LocalLights`, GTA VI 1.0.2.1): programs of one 64-lane wave a group, which a
/// host of 32-lane waves gets in the wave-wide form only (`victory_shader::emit`, 4 and 7
/// branches taken wave-wide). In that form they leave whole tiles of open water dark, around
/// boats, along shores and under bridges, and take about 15 ms of the card a frame (RTX 5070,
/// runs r_water1 and r_water3 of 2026-11-26: 25 fps with them, 30 without, the blocks gone;
/// fxceless/victory-fork's README of 2026-11-27 names the same two programs and form). Left
/// out there, the water has no light of its own depth (darker, bluer) and no blocks;
/// `VICTORY_WATER_LIGHT=1` runs them as before.
const WATER_LIGHT: [&str; 2] = ["5dc3b25986622949", "6f225b641c5b0708"];

fn water_light_left_out(shaders: &[Arc<Shader>]) -> bool {
    static ASKED: OnceLock<bool> = OnceLock::new();
    !*ASKED.get_or_init(|| std::env::var_os("VICTORY_WATER_LIGHT").is_some_and(|v| v == "1"))
        && victory_shader::emit::host_settings()[0] == 32
        && shaders.iter().any(|s| WATER_LIGHT.iter().any(|h| s.is(h)))
}

/// Whether the title's own ray tracing is asked for: its structure builder
/// runs (`VICTORY_BVH_BUILDER=1`), which `VICTORY_RT_NATIVE=1` asks for as
/// well (the title's calls of the builder then also go through
/// `victory_hle::modules::bvh_builder`). With neither, nothing changes.
pub(super) fn builder_asked() -> bool {
    static ASKED: OnceLock<bool> = OnceLock::new();
    *ASKED.get_or_init(|| {
        ["VICTORY_BVH_BUILDER", "VICTORY_RT_NATIVE"]
            .iter()
            .any(|name| std::env::var_os(name).is_some_and(|v| v == "1"))
    })
}

/// The title's pass that puts the air's light over the lit scene: aerial
/// perspective, the volumetric in-scattering and the atmosphere's diffusion,
/// with the heat haze's shimmer (`CS_IndirectApplyDiffusionInScattering_HeatHaze`,
/// 731a39171b568298, over the tiles the title classified; the direct one,
/// `CS_ApplyDiffusionInScattering_HeatHaze`, 2c2075d881142585, runs in a few
/// frames only). It reads the scene colour and writes it back with the haze.
/// The launchers name 731a3917 in `VICTORY_LEAVE_OUT` (foxhound, 2026-11-27:
/// "smeared blocks", "a brown haze without ray-traced light"), so the far
/// world has no haze at all: distant islands and the horizon are crisp and dark
/// where the console fades them into bright haze (`docs/findings-2026-11.md`
/// #7, `docs/findings-2026-11.md`). Two causes named then have fixes
/// since, both in the launchers' set: the glass pass's depth and motion
/// taking characters' place (`VICTORY_EARLY_DEPTH=1`, whose note names this
/// pass), and the probes' sky light filling the air indoors and at sunset
/// (`VICTORY_AMBIENT_AIR`).
const HAZE: [&str; 2] = ["731a39171b568298", "2c2075d881142585"];
const HAZE_NAME: &[u8] = b"ApplyDiffusionInScattering";

/// `VICTORY_HAZE=1` (unset or anything else: as before): the haze pass
/// ([`HAZE`]) runs even where `VICTORY_LEAVE_OUT` names it, so that the
/// launchers' list need not change for an A/B. Said once in the log.
fn haze_asked() -> bool {
    static ASKED: OnceLock<bool> = OnceLock::new();
    *ASKED.get_or_init(|| {
        let on = std::env::var_os("VICTORY_HAZE").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                early_depth = victory_shader::emit::early_depth(),
                "VICTORY_HAZE=1: the title's haze pass (aerial perspective, in-scattering, heat haze: {}) runs even if VICTORY_LEAVE_OUT names it{}",
                HAZE.join(", "),
                if victory_shader::emit::early_depth() {
                    ""
                } else {
                    "; VICTORY_EARLY_DEPTH is off, so pixels behind glass may take the glass's distance (blocks)"
                }
            );
        }
        on
    })
}

/// Whether a shader is the haze pass ([`HAZE`]): by the title's hash, or by
/// its program's name (another build of the title, or a container from pieces
/// the book has no record of).
fn is_haze(s: &Shader) -> bool {
    HAZE.iter().any(|h| s.is(h)) || (s.stage == "compute" && s.has_name(HAZE_NAME))
}

/// Whether `list` (`VICTORY_LEAVE_OUT`) names one of the pipeline's shaders,
/// leaving aside the haze pass when `haze` ([`haze_asked`]).
fn named_left_out(list: &[String], shaders: &[Arc<Shader>], haze: bool) -> bool {
    shaders
        .iter()
        .any(|s| list.iter().any(|h| s.is(h)) && !(haze && is_haze(s)))
}

fn left_out(shaders: &[Arc<Shader>]) -> Option<&'static str> {
    if !leave_out().is_empty() && named_left_out(leave_out(), shaders, haze_asked()) {
        return Some("named in VICTORY_LEAVE_OUT, left out");
    }
    if water_light_left_out(shaders) {
        return Some("the water's tiled light on a host of 32-lane waves (dark blocks; VICTORY_WATER_LIGHT=1 runs it), left out");
    }
    static SKIP_RT_RESOLVE: OnceLock<bool> = OnceLock::new();
    let skip_rt = *SKIP_RT_RESOLVE.get_or_init(|| {
        if builder_asked() {
            return false;
        }
        // Without BVH, ~1,000 CS_RaytracingResolve shaders shade no hits while
        // clogging the cold compiler queue; skip unless VICTORY_RT_RESOLVE=1.
        std::env::var_os("VICTORY_RT_RESOLVE").is_none_or(|v| v == "0")
    });
    if skip_rt && named(shaders, b"CS_RaytracingResolve") {
        return Some("shades ray-tracing hits without BVH, left out");
    }
    // The screen probes' ray activation: left out by default without the
    // structure builder; `VICTORY_ACTIVATE_RAYS=1` runs it. Kemerd 2be0a9f6
    // runs it by default (`=0` leaves it out there): a tester bisected that
    // leaving it out keeps the probes stale, with a magenta or violet cast on
    // surfaces lit mostly by them, at no frame-rate gain (an
    // upstream review of 2026-11-27). Kept off here for now so runs
    // stay comparable with the last baseline.
    static SKIP_ACTIVATE_RAYS: OnceLock<bool> = OnceLock::new();
    let skip_activate = *SKIP_ACTIVATE_RAYS.get_or_init(|| {
        if builder_asked() {
            return std::env::var_os("VICTORY_ACTIVATE_RAYS").is_some_and(|v| v == "0");
        }
        std::env::var_os("VICTORY_ACTIVATE_RAYS").is_none_or(|v| v == "0")
    });
    if skip_activate && named(shaders, b"CS_ScreenProbes_ActivateRays") {
        return Some("ray activation shader without BVH, left out");
    }
    None
}

/// The programs of the first scene's producers, by the hashes of the title's
/// own containers (`Shader::is` also matches them when made from pieces).
const SCENE_INPUT: [&str; 13] = [
    "970c4fbb3b017c0e",
    "068c90badc86f1fd",
    "e4a7e088c7780ce8",
    "ebe4e53f031f5249",
    "2cc4c197ee29e291",
    "369cbe906ea72764",
    // The title's auto-exposure (luminance downsample, then the exposure
    // value): dropped while queued, the world draws black until made
    // (2026-11-27, `docs/findings-2026-11.md`). And four other computes
    // the same notes found late in every run.
    "47d8c225abfcb246",
    "fdce2a0a9fb1521a",
    "528278df1274cb33",
    "477b52e73ddeb6f2",
    "8b437ab61d8008fe",
    "17af85f170e66f30",
    // The compute program that builds the heads' blend-shape map, which the
    // title dispatches once: a dispatch dropped while its pipeline was still
    // being made left the faces without their skin, eyes and teeth floating
    // for the session (tn1 #586 on an RTX 3070; trustno1-coder/VIctory-NVIDIA
    // pull request #703, from TaynanGT/Vice-Tay#372 and
    // avatarmanz/VIctory-7900XTX#166).
    HEAD_BLEND_SHAPE_MAP,
];

/// The compute program that builds the heads' blend-shape map ([`SCENE_INPUT`]).
const HEAD_BLEND_SHAPE_MAP: &str = "61e54e90adccaf6a";

/// Confirmed first-scene producers. Prepare these at creation even on a cold
/// launch so cutscene lighting, tiling, and bakes never miss their first frame.
fn scene_input(shaders: &[Arc<Shader>]) -> bool {
    shaders.iter().any(|s| {
        SCENE_INPUT
            .iter()
            .chain(crate::draw::BAKE_PIXEL_SHADERS.iter())
            .any(|h| s.is(h))
    })
}

// SAFETY: D3D12 objects are free-threaded; the graphics state (whose input
// elements point into its own names) is only read after creation.
unsafe impl Send for Pending {}
// SAFETY: as above.
unsafe impl Sync for Pending {}

impl Pending {
    pub(crate) fn new(shaders: Vec<Arc<Shader>>, graphics: Option<Box<GraphicsState>>) -> Pending {
        let mut key = blake3::Hasher::new();
        for s in &shaders {
            key.update(s.stage.as_bytes());
            key.update(s.hash.as_bytes());
        }
        key.update(graphics.as_ref().map(|g| g.describe()).unwrap_or_default().as_bytes());
        let scene_input = scene_input(&shaders);
        let screen = (graphics.as_ref().is_some_and(|g| g.screen_pass())
            && shaders.iter().all(|s| s.stage != "mesh"))
            || scene_input;
        let left_out = left_out(&shaders);
        let colour_first = goes_colour_first(graphics.as_deref(), screen, colour_first_targets());
        let graphics_formats = graphics.as_ref().map_or([0; 9], |g| g.formats());
        Pending {
            screen,
            scene_input,
            left_out,
            shaders,
            graphics,
            queue_state: AtomicU8::new(NOT_QUEUED),
            was_slow: AtomicBool::new(false),
            made: OnceLock::new(),
            key: key.finalize().to_hex()[..32].to_owned(),
            used: AtomicBool::new(false),
            asked_ms: AtomicU64::new(0),
            queued_ms: AtomicU64::new(0),
            asked_frame: AtomicU64::new(u64::MAX),
            fronted: AtomicBool::new(false),
            colour_first,
            formats: graphics_formats,
            variant: OnceLock::new(),
        }
    }

    pub(super) fn key(&self) -> &str {
        &self.key
    }

    fn make(&self) {
        self.make_with(|| {
            let began = Instant::now();
            let made = HostPipeline::new(&self.shaders, self.graphics.as_deref());
            super::library::note_time(&self.key, began.elapsed().as_millis() as u64);
            made
        });
    }

    /// [`Pending::make`] with `build`: a build that panics (a translator
    /// bug) leaves the pipeline refused and still wakes its waiters, and the
    /// worker goes on (fxceless 46da5eec, #1353). Before, the entry stayed
    /// "being made" for good and a draw that waited for it hung.
    fn make_with(&self, build: impl FnOnce() -> Option<HostPipeline>) {
        self.made.get_or_init(|| match std::panic::catch_unwind(std::panic::AssertUnwindSafe(build)) {
            Ok(pipeline) => pipeline,
            Err(_) => {
                tracing::warn!(shaders = ?self.shaders, "host pipeline build panicked: refused");
                None
            }
        });
        let (lock, done) = &DONE;
        let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
        done.notify_all();
    }
}

/// Why a pipeline has no host pipeline (diagnostics, and `VICTORY_DROP_WHY`
/// in any build): left out on purpose
/// ([`left_out`]), its shaders that do not translate, else "refused" or
/// "being made"; `None` if it has one. (A pipeline left out is never made:
/// it was counted as "being made" in every frame, some 630 indirect
/// ray-tracing resolves a frame in gameplay, while no pipeline was queued.)
pub(crate) fn missing(p: &Pending) -> Option<String> {
    if let Some(why) = p.left_out {
        return Some(format!("left out on purpose: {why}"));
    }
    match p.made.get() {
        Some(Some(_)) => None,
        None => Some("being made".into()),
        Some(None) => {
            let failed: Vec<String> = p
                .shaders
                .iter()
                .filter(|s| matches!(s.translated.get(), Some(None)))
                .map(|s| format!("{} {}", s.stage, s.hash))
                .collect();
            Some(if failed.is_empty() {
                format!("refused {:?}", p.shaders)
            } else {
                failed.join(" + ")
            })
        }
    }
}

/// The hashes of the shaders `p` is made of.
pub(crate) fn hashes(p: &Pending) -> String {
    let hashes: Vec<&str> = p.shaders.iter().map(|s| s.hash.as_str()).collect();
    hashes.join("+")
}

/// Signalled whenever a worker has made a pipeline.
static DONE: (Mutex<()>, Condvar) = (Mutex::new(()), Condvar::new());

/// Waiting allowed per title frame, over all threads.
fn wait_budget() -> Duration {
    static BUDGET: OnceLock<Duration> = OnceLock::new();
    *BUDGET.get_or_init(|| {
        let millis = std::env::var("VICTORY_PIPELINE_WAIT_MS")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(500);
        tracing::info!(millis, "host pipeline wait budget per frame");
        Duration::from_millis(millis)
    })
}

/// As [`wait_budget`], for passes over the screen (`VICTORY_SCREEN_WAIT_MS`,
/// 10 s; 0: like the others). Below the title's 30 s watchdog.
fn screen_budget() -> Duration {
    static BUDGET: OnceLock<Duration> = OnceLock::new();
    *BUDGET.get_or_init(|| {
        let millis = std::env::var("VICTORY_SCREEN_WAIT_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(10_000);
        Duration::from_millis(millis)
    })
}

/// Whether passes over the screen go before the others.
fn screens_first() -> bool {
    !screen_budget().is_zero()
}

/// Pipelines queued and not made yet.
static WAITING: AtomicU64 = AtomicU64::new(0);

/// Draws and dispatches (direct and indirect) asked of a pipeline left out on
/// purpose ([`left_out`]), since the last [`take_left_out`].
static LEFT_OUT: AtomicU64 = AtomicU64::new(0);

/// See [`LEFT_OUT`] (for the frame line).
pub(crate) fn take_left_out() -> u64 {
    LEFT_OUT.swap(0, Ordering::Relaxed)
}

/// Pipelines queued and not made yet (for the frame line).
pub(crate) fn waiting() -> u64 {
    WAITING.load(Ordering::Relaxed)
}

/// The host pipeline if it is made (or is made within the frame's budget);
/// queues it on first use.
/// `VICTORY_TARGET_VARIANTS` (after fxceless a35c5573; unset or 0: off,
/// nothing is compared): 1, a draw into a render target of another format
/// than its pipeline declares for that slot gets a host pipeline of the same
/// shaders and state made for the bound formats (queued at its first draw,
/// made by a worker, dropped while not made, as any); 2, such draws are only
/// counted and logged, and go out with the title's pipeline as before.
pub(crate) fn target_variants() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = std::env::var("VICTORY_TARGET_VARIANTS").ok().and_then(|v| v.trim().parse::<u8>().ok()).unwrap_or(0).min(2);
        if mode != 0 {
            tracing::info!(
                mode,
                "draws into render targets of another format than their pipeline declares: {} (VICTORY_TARGET_VARIANTS)",
                if mode == 1 { "a pipeline for the bound formats" } else { "counted only" }
            );
        }
        mode
    })
}

/// Pipelines met with other bound formats (a link added to a chain), and
/// draws whose bound formats differed from their pipeline's, since the start.
static VARIANTS: AtomicU64 = AtomicU64::new(0);
static VARIANT_DRAWS: AtomicU64 = AtomicU64::new(0);

/// The host pipeline for a draw with `p` into views of the formats `bound`,
/// which `p` does not declare (`host::formats_differ`): with
/// `VICTORY_TARGET_VARIANTS=1` that of the same shaders and state for those
/// formats; with 2 (or without a graphics state) `p`'s own, counted.
#[cold]
pub(crate) fn for_formats<'a>(p: &'a Arc<Pending>, bound: &TargetFormats) -> Option<&'a HostPipeline> {
    let draws = VARIANT_DRAWS.fetch_add(1, Ordering::Relaxed) + 1;
    if draws.is_power_of_two() || draws.is_multiple_of(100_000) {
        tracing::info!(
            draws,
            pipelines = VARIANTS.load(Ordering::Relaxed),
            mode = target_variants(),
            "draws into render targets of another format than their pipeline declares, since the start (VICTORY_TARGET_VARIANTS)"
        );
    }
    let Some(g) = p.graphics.as_deref() else {
        return ready(p);
    };
    let link = variant(p, g, &super::host::formats_for(&p.formats, bound));
    if target_variants() == 1 { ready(link) } else { ready(p) }
}

/// The pipeline of `p`'s shaders and its state `g` for the formats `bound`:
/// found in the chain that starts at `p`, or added to it (logged then: once
/// per pipeline and set of formats; past 64 links, `p` itself).
fn variant<'a>(p: &'a Arc<Pending>, g: &GraphicsState, bound: &TargetFormats) -> &'a Arc<Pending> {
    let mut at = p;
    for _ in 0..64 {
        let next = at.variant.get_or_init(|| {
            let so_far = VARIANTS.fetch_add(1, Ordering::Relaxed) + 1;
            if so_far <= 200 || so_far.is_multiple_of(100) {
                tracing::info!(
                    pipeline = %hashes(p),
                    declared = ?p.formats,
                    bound = ?bound,
                    so_far,
                    "a pipeline drawn into render targets of other formats than it declares (eight targets, then depth; VICTORY_TARGET_VARIANTS)"
                );
            }
            Arc::new(Pending::new(p.shaders.clone(), Some(Box::new(g.with_formats(bound)))))
        });
        if next.formats == *bound {
            return next;
        }
        at = next;
    }
    p
}

pub(crate) fn ready(p: &Arc<Pending>) -> Option<&HostPipeline> {
    if p.left_out.is_some() {
        LEFT_OUT.fetch_add(1, Ordering::Relaxed);
        return None;
    }
    // A still-pending pipeline was requested by the title too. Prewarm it
    // on the next launch, even if this run never got to use it.
    if !p.used.load(Ordering::Relaxed) && !p.used.swap(true, Ordering::Relaxed) {
        super::library::note_used(&p.key);
    }
    if p.made.get().is_none() {
        // (Noted on every call until it is: beside `used` above, a second
        // thread could find `used` set and the time not yet.)
        let first = p.asked_ms.load(Ordering::Relaxed) == 0
            && p.asked_ms.compare_exchange(0, stamp(), Ordering::Relaxed, Ordering::Relaxed).is_ok();
        let frame = crate::frame::current();
        if first {
            p.asked_frame.store(frame, Ordering::Relaxed);
        }
        start(p, REQUESTED);
        if !first && request_front() {
            ask_again(p, frame);
        }
        wait(p, crate::frame::current(), first);
    }
    p.made.get()?.as_ref()
}

/// [`crate::host::now_ms`], never 0 (its first call returns 0): 0 stands for
/// "never" where these are kept.
fn stamp() -> u64 {
    crate::host::now_ms().max(1)
}

/// How long ago `then` ([`stamp`]) was; `None` for 0.
fn since(then: u64, now: u64) -> Option<Duration> {
    (then != 0).then(|| Duration::from_millis(now.saturating_sub(then)))
}

/// Why [`wait`] does not wait ([`skip_wait`]).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Skip {
    /// It was first asked for longer ago than a frame's budget.
    Old,
    /// No worker has it, and the oldest requested pipeline no worker has
    /// taken has stood for longer than a frame's budget.
    Behind,
}

/// Whether a wait for a pipeline can be given up before it begins, because it
/// cannot end within `budget`: `in_hand` is whether a worker is making it,
/// `front` how long the oldest entry of [`Queue::requested`] has stood there
/// (`None`: the list is empty), `asked` how long ago it was first asked for
/// (`None`: just now).
///
/// A pipeline that was asked for a whole budget ago was waited for then (or
/// was skipped for the reason below) and is still not made: a wait in every
/// later frame only holds the list. And while the front of the line has stood
/// a whole budget with no worker free for it, one behind it that no worker has
/// begun cannot be made in a budget either. A burst of new pipelines on a warm
/// cache has a young front (the workers take them within milliseconds), so its
/// first uses keep their waits; the length of the line says nothing of that
/// and is not asked.
fn skip_wait(in_hand: bool, front: Option<Duration>, asked: Option<Duration>, budget: Duration) -> Option<Skip> {
    if asked.is_some_and(|asked| asked > budget) {
        Some(Skip::Old)
    } else if !in_hand && front.is_some_and(|front| front > budget) {
        Some(Skip::Behind)
    } else {
        None
    }
}

/// When the oldest entry of [`Queue::requested`] was put there ([`stamp`]; 0:
/// the list is empty). Written under [`QUEUE`]'s lock, read by [`wait`]
/// without it.
static FRONT_MS: AtomicU64 = AtomicU64::new(0);

/// Whether [`wait`] counts what it does and says so every few seconds:
/// `VICTORY_PIPELINE_WAIT_ONCE=1` or `=count` (the latter changes nothing
/// else, for the run to compare with).
fn waits_counted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_WAIT_ONCE").is_some_and(|v| v == "1" || v == "count"))
}

/// Since the last line of [`waits_said`]: waits begun, microseconds waited,
/// waits that ended with the budget and no pipeline, waits not begun for
/// [`Skip::Old`], for [`Skip::Behind`], and those of the latter that were the
/// pipeline's first use.
static WAITS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// One line of [`WAITS`] at most every five seconds, from the thread that
/// ends a wait then (a list thread of ours, or a recording thread).
fn waits_said() {
    static SAID_MS: AtomicU64 = AtomicU64::new(0);
    let (now, last) = (stamp(), SAID_MS.load(Ordering::Relaxed));
    if now.saturating_sub(last) < 5_000 || SAID_MS.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err() {
        return;
    }
    let n: Vec<u64> = WAITS.iter().map(|n| n.swap(0, Ordering::Relaxed)).collect();
    tracing::info!(
        "waits for host pipelines by draws and dispatches in the last {:.1} s: {} begun, {} ms waited in all, {} ended with \
         the budget and no pipeline; not waited for: {} first asked for longer ago than the budget, {} behind a line that \
         stood longer than the budget ({} of them a first use); {} being made (VICTORY_PIPELINE_WAIT_ONCE=1 leaves those \
         waits out, =count only counts)",
        now.saturating_sub(last) as f64 / 1e3,
        n[0],
        n[1] / 1000,
        n[2],
        n[3],
        n[4],
        n[5],
        waiting(),
    );
}

/// Makes `p` on this thread if it is not made yet (waiting for a worker
/// that is making it); whether it has a host pipeline.
pub(crate) fn now(p: &Arc<Pending>) -> bool {
    if p.left_out.is_some() {
        return false;
    }
    p.make();
    p.made.get().is_some_and(|made| made.is_some())
}

/// At the title's creation of a pipeline: starts it at once if an earlier
/// run drew with it (during loading, so the world's first frames find it),
/// or if it is a confirmed opening-scene / bake producer.
pub(crate) fn early(p: &Arc<Pending>) {
    if p.left_out.is_some() {
        return;
    }
    if !p.shaders.is_empty() && (p.scene_input || super::library::wanted_early(&p.key)) {
        super::library::EARLY.fetch_add(1, Ordering::Relaxed);
        start(p, if p.scene_input { REQUESTED } else { EARLY });
    }
}

/// Queues `p` for the workers at once, ahead of any draw or dispatch: for
/// pipelines that are all needed in the same instant (the structure
/// builder's, which run all or none). Nothing waits here; [`now`] waits
/// for one a worker has begun and makes one no worker has taken yet.
///
/// The builder's were made by [`now`] alone at first: one after the other
/// on the title's recording thread at the first builder dispatch, some
/// fifty programs at two to four a second on a cache that had none of
/// them. The frame stood for 32 s and the title's own watchdog (30 s)
/// ended the run.
pub(super) fn ahead(p: &Arc<Pending>) {
    // (One left out on purpose is never made; one without shaders has
    // nothing to make.)
    if p.left_out.is_some() || p.shaders.is_empty() {
        return;
    }
    start(p, REQUESTED);
}

/// Whether the frame's budget is one for all threads together: a thread
/// that waits takes what is left of it and gives back what it did not
/// use. Counted only when a wait had ended, the budget was one per thread:
/// each of the title's five recording threads began its first wait of a
/// frame with nothing counted yet and waited the whole half second, 2.5 s
/// of waiting in every frame in which pipelines were being made (runs
/// 34-49: "2504 ms waiting for pipelines" in each such frame).
/// On by default; `VICTORY_PIPELINE_WAIT_SHARED=0` counts as before.
fn shared_budget() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_WAIT_SHARED").is_none_or(|v| v != "0"))
}

/// `VICTORY_PIPELINE_WAIT_BACKLOG=n` (read once, unset by default): past
/// `n` pipelines queued, a draw's pipeline is not waited for at all and the
/// draw is dropped at once, as it is when the budget runs out. Unset, every
/// draw waits as before.
fn backlog() -> Option<u64> {
    static MOST: OnceLock<Option<u64>> = OnceLock::new();
    *MOST.get_or_init(|| {
        let most = std::env::var("VICTORY_PIPELINE_WAIT_BACKLOG").ok().and_then(|v| v.trim().parse::<u64>().ok());
        if let Some(most) = most {
            tracing::info!(most, "host pipelines are not waited for while more than this many are queued");
        }
        most
    })
}

/// Waits for `p` while frame `frame` has budget left; `first` is whether this
/// is the first time a draw or dispatch asks for it.
fn wait(p: &Pending, frame: u64, first: bool) {
    let screen = p.screen && screens_first();
    let budget = if screen { screen_budget() } else { wait_budget() };
    if budget.is_zero() {
        return;
    }
    // with more queued than the workers can make within the budget, the
    // pipeline asked for here will not arrive in time, and waiting only
    // costs the frame: run 5 spent the whole 500 ms in every frame for two
    // minutes while 470 were queued (about 290 ms a frame, two frames in
    // the line), run 10 sat at 3 fps with 600 queued. passes over the
    // screen keep their own budget and workers.
    if !screen && backlog().is_some_and(|most| WAITING.load(Ordering::Relaxed) > most) {
        return;
    }
    // `VICTORY_PIPELINE_WAIT_ONCE=1` (off by default): a wait that cannot end
    // within the budget is not begun ([`skip_wait`]). Without it a thread
    // takes what is left of the frame's budget in every frame in which a
    // pipeline it draws with is unmade, whether or not a worker has it: the
    // list stands, the line behind it does, and the title waits at its
    // present. Up to about 215 ms a frame while pipelines asked for long ago
    // are unmade (run of 2026-11-26 with the title's ray tracing, the same
    // place before and after its queue ran empty: list threads 780 to 260 ms a
    // frame, the title at its presents 258 to 41 ms). A cold pipeline first
    // asked for while the workers keep up still costs one wait of up to the
    // budget, as before: of the two rules only the one about the line applies
    // to a first use, and a pass the title runs once is never asked for a
    // second time, so the rule about age cannot lose it. Passes over the
    // screen keep their own budget. Compiled and tested, not yet seen in a
    // run; the line of [`waits_said`] is what a run shows it by.
    let counted = !screen && waits_counted();
    if !screen && p.made.get().is_none() && crate::asked_for!("VICTORY_PIPELINE_WAIT_ONCE") {
        let now = stamp();
        let skip = skip_wait(
            p.queue_state.load(Ordering::Relaxed) == MAKING,
            since(FRONT_MS.load(Ordering::Relaxed), now),
            since(p.asked_ms.load(Ordering::Relaxed), now),
            budget,
        );
        if let Some(skip) = skip {
            if counted {
                WAITS[if skip == Skip::Old { 3 } else { 4 }].fetch_add(1, Ordering::Relaxed);
                if skip == Skip::Behind && first {
                    WAITS[5].fetch_add(1, Ordering::Relaxed);
                }
                waits_said();
            }
            return;
        }
    }
    // The frame the budget belongs to, and what was waited of it (or is
    // taken by a thread waiting now); of the passes over the screen too.
    static SPENT: [Mutex<(u64, Duration)>; 2] = [const { Mutex::new((u64::MAX, Duration::ZERO)) }; 2];
    let spent_of = &SPENT[usize::from(screen)];
    let shared = shared_budget();
    let left = {
        let mut spent = spent_of.lock().unwrap_or_else(|e| e.into_inner());
        if spent.0 != frame {
            *spent = (frame, Duration::ZERO);
        }
        let left = budget.saturating_sub(spent.1);
        if shared {
            spent.1 += left;
        }
        left
    };
    if left.is_zero() {
        return;
    }
    let started = Instant::now();
    let (lock, done) = &DONE;
    let mut held = lock.lock().unwrap_or_else(|e| e.into_inner());
    while p.made.get().is_none() {
        let rest = left.saturating_sub(started.elapsed());
        if rest.is_zero() {
            break;
        }
        held = done.wait_timeout(held, rest).unwrap_or_else(|e| e.into_inner()).0;
    }
    drop(held);
    let waited = started.elapsed().min(left);
    if counted {
        WAITS[0].fetch_add(1, Ordering::Relaxed);
        WAITS[1].fetch_add(waited.as_micros() as u64, Ordering::Relaxed);
        if p.made.get().is_none() {
            WAITS[2].fetch_add(1, Ordering::Relaxed);
        }
        waits_said();
    }
    if screen && waited > Duration::from_millis(500) {
        tracing::info!(
            ms = waited.as_millis() as u64,
            made = p.made.get().is_some(),
            shaders = ?p.shaders,
            "a pass over the screen was waited for (VICTORY_SCREEN_WAIT_MS=0: dropped past half a second a frame)"
        );
    }
    {
        let mut spent = spent_of.lock().unwrap_or_else(|e| e.into_inner());
        // A frame that began meanwhile has its own budget.
        if spent.0 == frame {
            if shared {
                spent.1 = spent.1.saturating_sub(left - waited);
            } else {
                spent.1 += waited;
            }
        }
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(
        crate::copystat::C::PipelineWaitUs,
        started.elapsed().as_micros() as u64,
    );
}

const NOT_QUEUED: u8 = 0;
const EARLY: u8 = 1;
const REQUESTED: u8 = 2;
const MAKING: u8 = 3;

/// How many workers may make pipelines at once that are known to take long
/// and that no draw has asked for: a quarter of them. On a fresh cache (a
/// change of the translator or the driver) the early list begins with
/// programs that take tens of seconds each: all 16 workers were in them
/// through the whole of the title's loading, 97 pipelines made in 20 s, and
/// the first minute and a half of the world ran at 0.5 to 1.6 s a frame,
/// dropping up to 2,900 draws a frame (run shaders-1).
/// `VICTORY_PIPELINE_SLOW=0`: in the order the title creates them, as before.
fn slow_limit() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        if std::env::var_os("VICTORY_PIPELINE_SLOW").is_some_and(|v| v == "0") {
            usize::MAX
        } else {
            (worker_count(None, std::thread::available_parallelism().map_or(2, |n| n.get())) / 4).max(1)
        }
    })
}

struct Queue {
    /// Requested passes over the screen: before all others, and the only ones
    /// [`SCREEN_WORKERS`] take.
    screen: VecDeque<Arc<Pending>>,
    early: VecDeque<Arc<Pending>>,
    /// Those of the early ones known to take long, and how many of them are
    /// being made ([`slow_limit`]).
    slow: VecDeque<Arc<Pending>>,
    slow_now: usize,
    requested: VecDeque<Arc<Pending>>,
    /// Requested ones that draw into colour targets and depth
    /// ([`colour_first_targets`]): after the passes over the screen, before
    /// [`Queue::requested`]. Empty with the switch off.
    colour: VecDeque<Arc<Pending>>,
    /// Requested ones the frame asks for now ([`request_front`]): taken
    /// after the passes over the screen and before [`Queue::colour`] and
    /// [`Queue::requested`], the colour-and-depth ones first; one take in
    /// [`FRONT_RUN`] + 1 goes to those behind while both have work
    /// (`front_run`: takes in a row from the front). Empty with the switch off.
    front_colour: VecDeque<Arc<Pending>>,
    front: VecDeque<Arc<Pending>>,
    front_run: u32,
}

impl Queue {
    const fn new() -> Self {
        Self {
            screen: VecDeque::new(),
            early: VecDeque::new(),
            slow: VecDeque::new(),
            slow_now: 0,
            requested: VecDeque::new(),
            colour: VecDeque::new(),
            front_colour: VecDeque::new(),
            front: VecDeque::new(),
            front_run: 0,
        }
    }

    /// Whether nothing requested waits in any lane.
    fn none_requested(&self) -> bool {
        self.requested.is_empty() && self.colour.is_empty() && self.front.is_empty() && self.front_colour.is_empty()
    }

    /// The front lanes' length, and that of the requested lanes behind them.
    fn lengths(&self) -> (usize, usize) {
        (self.front.len() + self.front_colour.len(), self.requested.len() + self.colour.len())
    }

    /// Queues an unrequested pipeline or promotes one queued at creation.
    /// Returns whether it is new to the queue, or `None` if nothing changed.
    fn push(&mut self, p: &Arc<Pending>, priority: u8) -> Option<bool> {
        self.push_as(p, priority, slow_limit() != usize::MAX && super::library::slow(&p.key))
    }

    fn push_as(&mut self, p: &Arc<Pending>, priority: u8, slow: bool) -> Option<bool> {
        self.place(p, priority, slow, request_front())
    }

    /// As [`Queue::push_as`]; `front` is [`request_front`]: one queued at
    /// creation that a draw now asks for goes in a front lane.
    fn place(&mut self, p: &Arc<Pending>, priority: u8, slow: bool, front: bool) -> Option<bool> {
        let prev = p.queue_state.load(Ordering::Relaxed);
        if prev >= priority {
            return None;
        }
        p.queue_state.store(priority, Ordering::Relaxed);
        if priority == REQUESTED && p.screen && screens_first() {
            self.screen.push_back(p.clone());
        } else if priority == REQUESTED && front && prev == EARLY {
            // (Its entry in the early or slow lane stays, and is skipped
            // there: no longer EARLY.)
            p.queued_ms.store(stamp(), Ordering::Relaxed);
            p.fronted.store(true, Ordering::Relaxed);
            FRONTED[0].fetch_add(1, Ordering::Relaxed);
            FRONTED_ALL.fetch_add(1, Ordering::Relaxed);
            if p.colour_first {
                COLOUR_FIRST.fetch_add(1, Ordering::Relaxed);
                self.front_colour.push_back(p.clone());
            } else {
                self.front.push_back(p.clone());
            }
        } else if priority == REQUESTED && p.colour_first {
            p.queued_ms.store(stamp(), Ordering::Relaxed);
            COLOUR_FIRST.fetch_add(1, Ordering::Relaxed);
            self.colour.push_back(p.clone());
        } else if priority == REQUESTED {
            p.queued_ms.store(stamp(), Ordering::Relaxed);
            self.requested.push_back(p.clone());
        } else if slow {
            self.slow.push_back(p.clone());
        } else {
            self.early.push_back(p.clone());
        }
        Some(prev == NOT_QUEUED)
    }

    /// Moves `p`, requested and not begun, from the requested or colour lane
    /// to the back of the matching front lane ([`request_front`]); whether
    /// it did. Its time in the line ([`Pending::queued_ms`]) is kept.
    fn refront(&mut self, p: &Arc<Pending>) -> bool {
        if p.queue_state.load(Ordering::Relaxed) != REQUESTED || p.fronted.load(Ordering::Relaxed) {
            return false;
        }
        let (from, to) = if p.colour_first {
            (&mut self.colour, &mut self.front_colour)
        } else {
            (&mut self.requested, &mut self.front)
        };
        // (Not there: in the lane of passes over the screen, ahead anyway.)
        let Some(at) = from.iter().position(|q| Arc::ptr_eq(q, p)) else {
            return false;
        };
        let Some(moved) = from.remove(at) else {
            return false;
        };
        moved.fronted.store(true, Ordering::Relaxed);
        to.push_back(moved);
        true
    }

    /// The next requested pipeline outside the lane of passes over the
    /// screen: the front lanes first ([`request_front`]), but one take in
    /// [`FRONT_RUN`] + 1 from those behind while both have work; then the
    /// colour lane, then the rest. Without the switch, the front lanes are
    /// empty and this is the colour lane, then the rest.
    fn take_requested(&mut self) -> Option<Arc<Pending>> {
        let fronts = !self.front_colour.is_empty() || !self.front.is_empty();
        let behind = !self.colour.is_empty() || !self.requested.is_empty();
        if fronts && !(behind && self.front_run >= FRONT_RUN) {
            self.front_run = self.front_run.saturating_add(1);
            return self.front_colour.pop_front().or_else(|| self.front.pop_front());
        }
        self.front_run = 0;
        self.colour.pop_front().or_else(|| self.requested.pop_front())
    }

    fn pop(&mut self, screens_only: bool, slow_limit: usize) -> Option<Arc<Pending>> {
        // An early entry can have been promoted and claimed already.
        let unclaimed = |list: &mut VecDeque<Arc<Pending>>| {
            std::iter::from_fn(|| list.pop_front()).find(|p| p.queue_state.load(Ordering::Relaxed) == EARLY)
        };
        let mut p = self.screen.pop_front();
        if p.is_none() && !screens_only {
            p = self.take_requested().or_else(|| unclaimed(&mut self.early));
            if p.is_none() && self.slow_now < slow_limit {
                p = unclaimed(&mut self.slow);
                if let Some(p) = &p {
                    p.was_slow.store(true, Ordering::Relaxed);
                    self.slow_now += 1;
                }
            }
        }
        let p = p?;
        p.queue_state.store(MAKING, Ordering::Relaxed);
        Some(p)
    }

    /// For a thread of [`slow_extras`]: the first slow pipeline still
    /// unclaimed, only while nothing is requested and no pass over the
    /// screen waits. It does not count in `slow_now` and is not marked
    /// `was_slow`: the workers' own limit and places stay as they are.
    fn take_slow(&mut self) -> Option<Arc<Pending>> {
        if !self.none_requested() || !self.screen.is_empty() {
            return None;
        }
        // (One promoted since it was queued is skipped, as in `pop`.)
        let p = std::iter::from_fn(|| self.slow.pop_front()).find(|p| p.queue_state.load(Ordering::Relaxed) == EARLY)?;
        p.queue_state.store(MAKING, Ordering::Relaxed);
        Some(p)
    }

    /// When the oldest requested pipeline no worker has taken was queued
    /// ([`FRONT_MS`]), of any of the requested lanes.
    fn front_ms(&self) -> u64 {
        let of = |list: &VecDeque<Arc<Pending>>| list.front().map_or(0, |p| p.queued_ms.load(Ordering::Relaxed));
        [&self.front_colour, &self.front, &self.colour, &self.requested]
            .into_iter()
            .map(of)
            .filter(|&ms| ms != 0)
            .min()
            .unwrap_or(0)
    }
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue::new());
static AVAILABLE: Condvar = Condvar::new();

/// Start or promote work for a draw without waiting behind the entire early
/// list. Queue changes and worker claims happen under the same lock.
fn start(p: &Arc<Pending>, priority: u8) {
    if p.queue_state.load(Ordering::Relaxed) >= priority {
        return;
    }
    if !workers() {
        if p.queue_state.swap(MAKING, Ordering::Relaxed) == NOT_QUEUED {
            p.make();
        }
        return;
    }
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(new) = queue.push(p, priority) {
        if new {
            PEAK.fetch_max(WAITING.fetch_add(1, Ordering::Relaxed) + 1, Ordering::Relaxed);
        }
        // (One woken could be a worker that takes passes over the screen
        // alone: it would leave the pipeline to nobody.)
        AVAILABLE.notify_all();
        FRONT_MS.store(queue.front_ms(), Ordering::Relaxed);
        // (Only a push makes it fronted here, under this lock.)
        if p.fronted.load(Ordering::Relaxed) && priority == REQUESTED {
            let lengths = queue.lengths();
            drop(queue);
            fronted_said(lengths.0, lengths.1);
        }
    }
}

/// Workers that make passes over the screen alone, besides the others.
const SCREEN_WORKERS: usize = 2;

fn next(screens_only: bool) -> Arc<Pending> {
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if let Some(p) = queue.pop(screens_only, slow_limit()) {
            FRONT_MS.store(queue.front_ms(), Ordering::Relaxed);
            // Nothing asked for is left: the extra threads may take slow
            // ones now ([`slow_extras`]).
            if EXTRAS.load(Ordering::Relaxed) > 0
                && queue.none_requested()
                && queue.screen.is_empty()
                && !queue.slow.is_empty()
            {
                AVAILABLE.notify_all();
            }
            return p;
        }
        queue = AVAILABLE.wait(queue).unwrap_or_else(|e| e.into_inner());
    }
}

/// For a thread of [`slow_extras`]: the next slow pipeline, waited for.
fn next_slow() -> Arc<Pending> {
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if let Some(p) = queue.take_slow() {
            return p;
        }
        queue = AVAILABLE.wait(queue).unwrap_or_else(|e| e.into_inner());
    }
}

/// The threads of [`slow_extras`] that were started.
static EXTRAS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// More threads that make early pipelines known to take long, only while
/// nothing is requested (`VICTORY_PIPELINE_SLOW_WORKERS=<n>`, 0 by
/// default): at most `processors - workers - 4`, none where the PC's memory
/// is short or [`slow_limit`] puts nothing on the slow list. They take
/// nothing a draw asks for and do not count in the workers' slow limit, so
/// the workers keep their places for requested work.
///
/// It helps when the slow list is known but its pipelines are not cheap in
/// this run yet: after the shaders were translated again, a driver change,
/// or a run that ended before they were made. Runs that showed the queue
/// at the world's first frame (2026-11-26): -221426, -222450, -223904 and
/// -224808, 485 and 526 queued in the last two, where four workers took
/// slow ones while twelve stood idle through menu and loading; runs with
/// settled caches showed none (-220729, -225818, -230328, -231606), and
/// there the extra threads stay idle. Expected from the measured 3.5-4 a
/// second with sixteen threads: the queue at the world's first frame falls
/// to between 0 and about 150; not verified in a run. The risk to measure
/// in a pair of runs on an unsettled cache: in the world up to `n` slow
/// compiles run beside the workers at the same priority; if requested
/// pipelines come later with the switch ("dropped N without a host
/// pipeline", the time to "host pipelines all made"), the extras need a
/// further gate before this is recommended.
fn slow_extras(workers: usize, processors: usize) -> usize {
    if crate::residency::limited_host_ram() || slow_limit() == usize::MAX {
        return 0;
    }
    let asked = std::env::var("VICTORY_PIPELINE_SLOW_WORKERS").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0);
    extras_for(asked, workers, processors)
}

/// `asked` extra threads, capped at the processors left after `workers`
/// and four more.
fn extras_for(asked: usize, workers: usize, processors: usize) -> usize {
    asked.min(processors.saturating_sub(workers + 4))
}

/// How many workers make pipelines: `asked` (`VICTORY_PIPELINE_WORKERS`, 1 to
/// 64), else two thirds of the logical processors, 2 to 16. They run below the
/// title's own threads, and a cold cache queues hundreds at once.
fn worker_count(asked: Option<usize>, processors: usize) -> usize {
    worker_count_for(asked, processors, false)
}

fn worker_count_for(asked: Option<usize>, processors: usize, limited_ram: bool) -> usize {
    match asked {
        Some(n) => n.clamp(1, 64),
        None if limited_ram => (processors * 3 / 4).clamp(2, 8),
        None => (processors * 2 / 3).clamp(2, 16),
    }
}

/// Starts the workers ([`worker_count`]) on first use.
fn workers() -> bool {
    static RUNNING: OnceLock<bool> = OnceLock::new();
    *RUNNING.get_or_init(|| {
        let mut running = false;
        let workers = worker_count_for(
            std::env::var("VICTORY_PIPELINE_WORKERS")
                .ok()
                .and_then(|v| v.trim().parse().ok()),
            std::thread::available_parallelism().map_or(2, |n| n.get()),
            crate::residency::limited_host_ram(),
        );
        tracing::info!(workers, "pipeline workers");
        let screens = if screens_first() { SCREEN_WORKERS } else { 0 };
        for i in 0..workers + screens {
            let screens_only = i >= workers;
            let spawned = std::thread::Builder::new()
                .name(format!("victory-pipelines-{i}"))
                .spawn(move || {
                    // Below the title's own threads (loading, recording),
                    // and the streaming one, which is below normal itself
                    // (`VICTORY_PIPELINE_LOWEST=0`: level with it, as before).
                    let lowest = !screens_only && std::env::var_os("VICTORY_PIPELINE_LOWEST").is_none_or(|v| v != "0");
                    // SAFETY: a plain call on our own thread.
                    unsafe {
                        use windows::Win32::System::Threading::*;
                        let priority = if lowest { THREAD_PRIORITY_LOWEST } else { THREAD_PRIORITY_BELOW_NORMAL };
                        let _ = SetThreadPriority(GetCurrentThread(), priority);
                    }
                    loop {
                        let p = next(screens_only);
                        p.make();
                        if p.was_slow.load(Ordering::Relaxed) {
                            let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
                            queue.slow_now -= 1;
                            AVAILABLE.notify_all();
                        }
                        if WAITING.fetch_sub(1, Ordering::Relaxed) == 1 {
                            drained();
                        } else {
                            super::library::save(false);
                        }
                    }
                });
            if let Err(e) = spawned {
                tracing::warn!(error = %e, "no pipeline worker");
            } else {
                running = true;
            }
        }
        // Read once, here ([`slow_extras`]); none with it unset. the screen
        // workers count among the threads already making pipelines.
        let extras = if running { slow_extras(workers + screens, std::thread::available_parallelism().map_or(2, |n| n.get())) } else { 0 };
        for i in 0..extras {
            let spawned = std::thread::Builder::new().name(format!("victory-pipelines-slow-{i}")).spawn(|| {
                let lowest = std::env::var_os("VICTORY_PIPELINE_LOWEST").is_none_or(|v| v != "0");
                // SAFETY: a plain call on our own thread.
                unsafe {
                    use windows::Win32::System::Threading::*;
                    let priority = if lowest { THREAD_PRIORITY_LOWEST } else { THREAD_PRIORITY_BELOW_NORMAL };
                    let _ = SetThreadPriority(GetCurrentThread(), priority);
                }
                loop {
                    let p = next_slow();
                    p.make();
                    // As the workers do: "(N being made)" comes back to zero
                    // and the cache is saved.
                    if WAITING.fetch_sub(1, Ordering::Relaxed) == 1 {
                        drained();
                    } else {
                        super::library::save(false);
                    }
                }
            });
            match spawned {
                Ok(_) => {
                    EXTRAS.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => tracing::warn!(error = %e, "no extra pipeline thread for slow ones"),
            }
        }
        if extras > 0 {
            tracing::info!(
                extras = EXTRAS.load(Ordering::Relaxed),
                "threads that make slow pipelines while nothing is requested (VICTORY_PIPELINE_SLOW_WORKERS)"
            );
        }
        running
    })
}

/// The most pipelines waiting at once since the workers last ran out.
static PEAK: AtomicU64 = AtomicU64::new(0);

/// The workers ran out of work: logged after a batch of 10 or more, and
/// the cache saved (at most every 20 s).
fn drained() {
    use super::library::{EARLY, LOADED, MADE};
    if PEAK.swap(0, Ordering::Relaxed) >= 10 {
        tracing::info!(
            made = MADE.load(Ordering::Relaxed),
            loaded = LOADED.load(Ordering::Relaxed),
            started_early = EARLY.load(Ordering::Relaxed),
            colour_first = COLOUR_FIRST.load(Ordering::Relaxed),
            fronted = FRONTED_ALL.load(Ordering::Relaxed),
            "host pipelines all made"
        );
    }
    super::library::save(false);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `VICTORY_HAZE=1` keeps the haze pass (by name or by hash) out of
    /// `VICTORY_LEAVE_OUT` and nothing else; unset, the list decides as before.
    #[test]
    fn haze_runs_despite_the_leave_out_list_only_when_asked() {
        let haze = super::super::shader("compute", b"DXBC....CS_IndirectApplyDiffusionInScattering_HeatHaze_c909c675_Wrapped haze test");
        let other = super::super::shader("compute", b"DXBC....CS_DefragHeap_ComputeRelocations_9e6def81_Wrapped haze test");
        assert!(is_haze(&haze));
        assert!(!is_haze(&other));
        let list = vec![haze.hash.clone(), other.hash.clone()];
        let both = [haze.clone(), other.clone()];
        // Unset: both named, both left out.
        assert!(named_left_out(&list, std::slice::from_ref(&haze), false));
        assert!(named_left_out(&list, std::slice::from_ref(&other), false));
        // Asked: the haze pass runs, the other named one is still left out.
        assert!(!named_left_out(&list, std::slice::from_ref(&haze), true));
        assert!(named_left_out(&list, std::slice::from_ref(&other), true));
        assert!(named_left_out(&list, &both, true));
        // Not named: never left out.
        assert!(!named_left_out(&[], &both, false));
        // The title's hashes of the pass are the ones the launchers name.
        assert!(HAZE.contains(&"731a39171b568298"));
        assert!(HAZE.iter().all(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit())));
    }

    /// The heads' blend-shape map is made when the title creates its
    /// pipeline (tn1 pull request #703).
    #[test]
    fn the_head_blend_shape_map_is_a_scene_input() {
        assert!(SCENE_INPUT.contains(&HEAD_BLEND_SHAPE_MAP));
        assert_eq!(HEAD_BLEND_SHAPE_MAP.len(), 16);
    }

    #[test]
    fn worker_count_follows_the_processors_and_the_switch() {
        assert_eq!(worker_count(None, 1), 2);
        assert_eq!(worker_count(None, 24), 16);
        assert_eq!(worker_count(None, 64), 16);
        assert_eq!(worker_count(Some(0), 24), 1);
        assert_eq!(worker_count(Some(20), 24), 20);
        assert_eq!(worker_count_for(None, 8, true), 6);
        assert_eq!(worker_count_for(None, 16, true), 8);
        assert_eq!(worker_count_for(None, 24, true), 8);
        assert_eq!(worker_count_for(Some(12), 8, true), 12);
    }

    /// A build that panics leaves its pipeline refused, and the next is made
    /// (fxceless 46da5eec).
    #[test]
    fn a_panicking_pipeline_is_refused_and_the_worker_continues() {
        let bad = Arc::new(Pending::new(Vec::new(), None));
        let good = Arc::new(Pending::new(Vec::new(), None));
        let (failed, next) = (bad.clone(), good.clone());
        let worker = std::thread::spawn(move || {
            failed.make_with(|| panic!("synthetic pipeline build panic"));
            next.make_with(|| None);
        });
        worker.join().expect("the pipeline worker survives");
        assert!(matches!(bad.made.get(), Some(None)));
        assert!(matches!(good.made.get(), Some(None)));
        bad.make_with(|| panic!("a refused pipeline stays complete"));
    }

    /// A first use queues the pipeline and, within the budget, gets the
    /// worker's answer (here: no host pipeline for no shaders).
    #[test]
    fn first_use_is_made_by_a_worker() {
        let p = Arc::new(Pending::new(Vec::new(), None));
        assert!(ready(&p).is_none());
        assert_ne!(p.queue_state.load(Ordering::Relaxed), NOT_QUEUED);
        let started = Instant::now();
        while p.made.get().is_none() && started.elapsed() < Duration::from_secs(10) {
            std::thread::yield_now();
        }
        assert!(matches!(p.made.get(), Some(None)));
    }

    /// A pipeline left out on purpose (a ray-tracing resolve without the structure builder)
    /// is never queued, so never made: it is counted as left out, and named so, not as
    /// "being made" (some 630 indirect dispatches a frame were, in every gameplay frame).
    #[test]
    fn pipelines_left_out_are_counted_and_never_queued() {
        let mut p = Pending::new(Vec::new(), None);
        p.left_out = Some("shades ray-tracing hits without BVH, left out");
        let p = Arc::new(p);
        let before = LEFT_OUT.load(Ordering::Relaxed);
        assert!(ready(&p).is_none());
        assert!(ready(&p).is_none());
        assert!(!now(&p));
        assert_eq!(p.queue_state.load(Ordering::Relaxed), NOT_QUEUED);
        assert!(p.made.get().is_none());
        assert!(LEFT_OUT.load(Ordering::Relaxed) >= before + 2);
        #[cfg(feature = "diagnostics")]
        assert_eq!(
            missing(&p).as_deref(),
            Some("left out on purpose: shades ray-tracing hits without BVH, left out")
        );
    }

    #[test]
    fn pending_pipeline_is_recorded_for_the_next_launch() {
        let mut p = Pending::new(Vec::new(), None);
        p.key = "pending-pipeline-test".to_owned();
        // Simulate a worker that has taken the job but cannot finish it yet.
        p.queue_state.store(MAKING, Ordering::Relaxed);
        let p = Arc::new(p);

        assert!(!super::super::library::wanted_early(&p.key));
        assert!(ready(&p).is_none());
        assert!(p.made.get().is_none());
        assert!(super::super::library::wanted_early(&p.key));
    }

    #[test]
    fn draws_promote_early_pipelines_without_claiming_them_twice() {
        let earlier = Arc::new(Pending::new(Vec::new(), None));
        let promoted = Arc::new(Pending::new(Vec::new(), None));
        let requested = Arc::new(Pending::new(Vec::new(), None));
        let mut queue = Queue::new();

        assert_eq!(queue.push(&earlier, EARLY), Some(true));
        assert_eq!(queue.push(&promoted, EARLY), Some(true));
        assert_eq!(queue.push(&requested, REQUESTED), Some(true));
        assert_eq!(queue.push(&promoted, REQUESTED), Some(false));
        assert_eq!(queue.push(&promoted, REQUESTED), None);

        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &requested));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &promoted));
        assert_eq!(queue.push(&promoted, REQUESTED), None);
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &earlier));
        assert!(queue.pop(false, 1).is_none());
    }

    #[test]
    fn pipelines_known_to_take_long_leave_workers_for_the_others() {
        let new = || Arc::new(Pending::new(Vec::new(), None));
        let (long, longer, asked, quick) = (new(), new(), new(), new());
        let mut queue = Queue::new();
        for p in [&long, &longer, &asked] {
            assert_eq!(queue.push_as(p, EARLY, true), Some(true));
        }
        assert_eq!(queue.push_as(&quick, EARLY, false), Some(true));
        // The quick one first, then one long one at a time; one a draw asks
        // for waits for nobody.
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &quick));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &long));
        assert!(queue.pop(false, 1).is_none());
        assert_eq!(queue.push_as(&asked, REQUESTED, true), Some(false));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &asked));
        assert!(!asked.was_slow.load(Ordering::Relaxed));
        assert!(queue.pop(false, 1).is_none());
        queue.slow_now -= 1;
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &longer));
        assert!(queue.pop(false, 1).is_none());
    }

    /// An extra thread takes a slow pipeline only while nothing is requested
    /// and no pass over the screen waits, skips one promoted since, and
    /// leaves the workers' slow count alone; the extras are capped at the
    /// processors left.
    #[test]
    fn extra_threads_take_slow_ones_only_when_nothing_is_asked_for() {
        let new = || Arc::new(Pending::new(Vec::new(), None));
        let (long, promoted, longer, asked) = (new(), new(), new(), new());
        let mut queue = Queue::new();
        for p in [&long, &promoted, &longer] {
            assert_eq!(queue.push_as(p, EARLY, true), Some(true));
        }
        assert_eq!(queue.push_as(&asked, REQUESTED, false), Some(true));
        assert!(queue.take_slow().is_none());
        assert!(Arc::ptr_eq(&queue.pop(false, 0).unwrap(), &asked));
        let screen = {
            let mut p = Pending::new(Vec::new(), None);
            p.screen = true;
            Arc::new(p)
        };
        if screens_first() {
            assert_eq!(queue.push(&screen, REQUESTED), Some(true));
            assert!(queue.take_slow().is_none());
            assert!(Arc::ptr_eq(&queue.pop(true, 0).unwrap(), &screen));
        }
        assert!(Arc::ptr_eq(&queue.take_slow().unwrap(), &long));
        assert_eq!(long.queue_state.load(Ordering::Relaxed), MAKING);
        assert!(!long.was_slow.load(Ordering::Relaxed));
        assert_eq!(queue.slow_now, 0);
        // A draw asked for this one meanwhile, and a worker has it.
        assert_eq!(queue.push_as(&promoted, REQUESTED, true), Some(false));
        assert!(Arc::ptr_eq(&queue.pop(false, 0).unwrap(), &promoted));
        assert!(Arc::ptr_eq(&queue.take_slow().unwrap(), &longer));
        assert!(queue.take_slow().is_none());
        assert_eq!(queue.slow_now, 0);
        assert_eq!(extras_for(12, 16, 32), 12);
        assert_eq!(extras_for(20, 16, 32), 12);
        assert_eq!(extras_for(4, 16, 8), 0);
        assert_eq!(extras_for(0, 2, 32), 0);
    }

    /// A wait is given up before it begins only when it cannot end within
    /// the budget: the pipeline was first asked for longer ago than that, or
    /// no worker has it and the front of the line has stood that long.
    #[test]
    fn a_wait_that_cannot_end_in_the_budget_is_not_begun() {
        let budget = Duration::from_millis(500);
        let (young, old) = (Some(Duration::from_millis(20)), Some(Duration::from_millis(501)));
        // A first use on a warm cache: the front is young, the wait is kept.
        assert_eq!(skip_wait(false, young, Some(Duration::ZERO), budget), None);
        assert_eq!(skip_wait(false, None, None, budget), None);
        // In a worker's hands and asked for within the budget: kept, whatever the line.
        assert_eq!(skip_wait(true, old, young, budget), None);
        assert_eq!(skip_wait(true, old, Some(budget), budget), None);
        // Asked for longer ago than the budget: not begun, in hand or not.
        assert_eq!(skip_wait(true, young, old, budget), Some(Skip::Old));
        assert_eq!(skip_wait(false, None, old, budget), Some(Skip::Old));
        // No worker has it and the front has stood a budget: not begun, a first use too.
        assert_eq!(skip_wait(false, old, Some(Duration::ZERO), budget), Some(Skip::Behind));
        assert_eq!(skip_wait(false, old, None, budget), Some(Skip::Behind));
        // A time never noted is "just now", not "long ago".
        assert_eq!(since(0, 10_000), None);
        assert_eq!(since(1, 601), Some(Duration::from_millis(600)));
        assert_eq!(since(700, 601), Some(Duration::ZERO));
        assert_eq!(skip_wait(true, None, since(0, 10_000), budget), None);
    }

    /// The front of the requested line is the oldest entry no worker took.
    #[test]
    fn the_front_of_the_line_is_the_oldest_requested_one() {
        let new = || Arc::new(Pending::new(Vec::new(), None));
        let (early, first, second) = (new(), new(), new());
        let mut queue = Queue::new();
        assert_eq!(queue.front_ms(), 0);
        assert_eq!(queue.push_as(&early, EARLY, false), Some(true));
        assert_eq!(queue.front_ms(), 0);
        assert_eq!(queue.push_as(&first, REQUESTED, false), Some(true));
        first.queued_ms.store(7, Ordering::Relaxed);
        assert_eq!(queue.push_as(&second, REQUESTED, false), Some(true));
        second.queued_ms.store(9, Ordering::Relaxed);
        assert_eq!(queue.front_ms(), 7);
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &first));
        assert_eq!(queue.front_ms(), 9);
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &second));
        assert_eq!(queue.front_ms(), 0);
        assert_eq!(early.queued_ms.load(Ordering::Relaxed), 0);
    }

    /// With `VICTORY_PIPELINE_COLOUR_FIRST`, a requested pipeline that draws
    /// into colour targets and depth is made before requested depth-only
    /// ones asked for earlier; passes over the screen still go first; the
    /// front of the line is the oldest of both lanes; extra threads wait for
    /// both lanes to be empty.
    #[test]
    fn colour_pipelines_go_before_depth_only_ones() {
        let of = |colour_first: bool, screen: bool| {
            let mut p = Pending::new(Vec::new(), None);
            p.colour_first = colour_first;
            p.screen = screen;
            Arc::new(p)
        };
        let (depth, gbuffer, screen, slow) = (of(false, false), of(true, false), of(false, true), of(false, false));
        let mut queue = Queue::new();
        assert_eq!(queue.push_as(&slow, EARLY, true), Some(true));
        assert_eq!(queue.push(&depth, REQUESTED), Some(true));
        depth.queued_ms.store(5, Ordering::Relaxed);
        assert_eq!(queue.push(&gbuffer, REQUESTED), Some(true));
        gbuffer.queued_ms.store(8, Ordering::Relaxed);
        assert_eq!(queue.front_ms(), 5);
        assert!(queue.take_slow().is_none());
        if screens_first() {
            assert_eq!(queue.push(&screen, REQUESTED), Some(true));
            assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &screen));
        }
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &gbuffer));
        assert_eq!(gbuffer.queue_state.load(Ordering::Relaxed), MAKING);
        assert_eq!(queue.front_ms(), 5);
        assert!(queue.take_slow().is_none());
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &depth));
        assert_eq!(queue.front_ms(), 0);
        assert!(Arc::ptr_eq(&queue.take_slow().unwrap(), &slow));
    }

    /// With `VICTORY_PIPELINE_REQUEST_FRONT`, a pipeline queued at creation
    /// (early or slow) that a draw asks for goes before requested ones asked
    /// for earlier, and its entry in the loading lanes is skipped; without
    /// it, it goes to the back of the line as before.
    #[test]
    fn pipelines_queued_at_creation_go_to_the_front_when_asked_for() {
        let new = || Arc::new(Pending::new(Vec::new(), None));
        for front in [false, true] {
            let (asked, early, slow) = (new(), new(), new());
            let mut queue = Queue::new();
            assert_eq!(queue.place(&early, EARLY, false, front), Some(true));
            assert_eq!(queue.place(&slow, EARLY, true, front), Some(true));
            assert_eq!(queue.place(&asked, REQUESTED, false, front), Some(true));
            // The world's first frame: the slow one (the exposure pass) is asked for.
            assert_eq!(queue.place(&slow, REQUESTED, true, front), Some(false));
            assert_eq!(slow.fronted.load(Ordering::Relaxed), front);
            assert_eq!(queue.place(&slow, REQUESTED, true, front), None);
            let order = if front { [&slow, &asked] } else { [&asked, &slow] };
            for p in order {
                assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), p));
            }
            assert!(!slow.was_slow.load(Ordering::Relaxed));
            assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &early));
            assert!(queue.pop(false, 1).is_none(), "the slow lane's entry of the promoted one is skipped");
            assert_eq!(queue.slow_now, 0);
            assert!(queue.none_requested());
        }
    }

    /// A requested pipeline asked for again in a later frame moves to the
    /// front lanes once; colour-and-depth ones still go first there and
    /// behind; one a worker has begun, or a pass over the screen, stays.
    #[test]
    fn pipelines_asked_for_again_go_before_the_rest() {
        let of = |colour_first: bool, screen: bool| {
            let mut p = Pending::new(Vec::new(), None);
            p.colour_first = colour_first;
            p.screen = screen;
            Arc::new(p)
        };
        let (once, depth, gbuffer, new_gbuffer, begun, screen) =
            (of(false, false), of(false, false), of(true, false), of(true, false), of(false, false), of(false, true));
        let mut queue = Queue::new();
        assert_eq!(queue.place(&begun, REQUESTED, false, true), Some(true));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &begun));
        for p in [&once, &depth, &gbuffer, &new_gbuffer] {
            assert_eq!(queue.place(p, REQUESTED, false, true), Some(true));
            assert!(!p.fronted.load(Ordering::Relaxed));
        }
        // The next frame asks for the depth and G-buffer ones again, not `once`.
        assert!(queue.refront(&depth));
        assert!(queue.refront(&gbuffer));
        assert!(!queue.refront(&depth), "once only");
        assert!(!queue.refront(&begun), "a worker has it");
        if screens_first() {
            assert_eq!(queue.place(&screen, REQUESTED, false, true), Some(true));
            assert!(!queue.refront(&screen), "ahead anyway");
            assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &screen));
        }
        assert_eq!(queue.lengths(), (2, 2));
        for p in [&gbuffer, &depth, &new_gbuffer, &once] {
            assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), p));
        }
        assert!(queue.pop(false, 1).is_none());
        // Who moves: requested, not fronted, first asked for in an earlier frame.
        assert!(fronts_again(false, REQUESTED, 4, 5));
        assert!(!fronts_again(false, REQUESTED, 5, 5));
        assert!(!fronts_again(false, REQUESTED, u64::MAX, 5));
        assert!(!fronts_again(true, REQUESTED, 4, 5));
        assert!(!fronts_again(false, MAKING, 4, 5));
        assert!(!fronts_again(false, EARLY, 4, 5));
    }

    /// The front lanes do not starve the line behind them: one take in
    /// `FRONT_RUN + 1` goes there while both have work; the front of the line
    /// and the extra threads see the front lanes too.
    #[test]
    fn the_front_lanes_leave_a_share_to_the_line_behind() {
        let new = || Arc::new(Pending::new(Vec::new(), None));
        let fronts: Vec<_> = (0..5).map(|_| new()).collect();
        let behind: Vec<_> = (0..2).map(|_| new()).collect();
        let slow = new();
        let mut queue = Queue::new();
        assert_eq!(queue.place(&slow, EARLY, true, true), Some(true));
        for p in &behind {
            assert_eq!(queue.place(p, REQUESTED, false, true), Some(true));
            p.queued_ms.store(50, Ordering::Relaxed);
        }
        for p in &fronts {
            assert_eq!(queue.place(p, EARLY, false, true), Some(true));
            assert_eq!(queue.place(p, REQUESTED, false, true), Some(false));
        }
        fronts[0].queued_ms.store(40, Ordering::Relaxed);
        assert_eq!(queue.front_ms(), 40);
        assert!(queue.take_slow().is_none());
        assert_eq!(FRONT_RUN, 3);
        let order = [&fronts[0], &fronts[1], &fronts[2], &behind[0], &fronts[3], &fronts[4], &behind[1]];
        for p in order {
            assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), p));
        }
        assert_eq!(queue.front_ms(), 0);
        assert!(queue.none_requested());
        assert!(Arc::ptr_eq(&queue.take_slow().unwrap(), &slow));
    }

    /// Which pipelines the switch puts in the colour lane: a depth target and
    /// at least `least` colour targets, never a pass over the screen, none
    /// with the switch off.
    #[test]
    fn the_colour_lane_takes_colour_and_depth_draws() {
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_UNKNOWN};
        let state = |targets: u32, depth| {
            let mut g = GraphicsState::default();
            g.targets.NumRenderTargets = targets;
            g.depth_format = depth;
            g
        };
        let gbuffer = state(6, DXGI_FORMAT_D32_FLOAT);
        let prepass = state(0, DXGI_FORMAT_D32_FLOAT);
        let forward = state(1, DXGI_FORMAT_D32_FLOAT);
        let post = state(1, DXGI_FORMAT_UNKNOWN);
        assert!(goes_colour_first(Some(&gbuffer), false, 1));
        assert!(goes_colour_first(Some(&gbuffer), false, 3));
        assert!(!goes_colour_first(Some(&gbuffer), true, 1));
        assert!(!goes_colour_first(Some(&gbuffer), false, 0));
        assert!(!goes_colour_first(Some(&prepass), false, 1));
        assert!(goes_colour_first(Some(&forward), false, 1));
        assert!(!goes_colour_first(Some(&forward), false, 3));
        assert!(!goes_colour_first(Some(&post), false, 1));
        assert!(!goes_colour_first(None, false, 1));
    }

    /// Passes over the screen go before all others, and workers of their own
    /// take nothing else.
    #[test]
    fn passes_over_the_screen_go_first() {
        let of = |screen| {
            let mut p = Pending::new(Vec::new(), None);
            p.screen = screen;
            Arc::new(p)
        };
        let (world, screen) = (of(false), of(true));
        let mut queue = Queue::new();
        assert_eq!(queue.push(&world, REQUESTED), Some(true));
        assert_eq!(queue.push(&screen, REQUESTED), Some(true));
        assert!(Arc::ptr_eq(&queue.pop(true, 1).unwrap(), &screen));
        assert!(queue.pop(true, 1).is_none());
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &world));
    }
}
