//! AMD FidelityFX frame generation (FSR 3 frame interpolation) on our own
//! present (`VICTORY_FSR_FG`; off by default): one generated picture between
//! every two rendered frames, so the screen gets two pictures per rendered
//! frame. It runs on any DX12 card (DLSS Frame Generation, `VICTORY_FRAMEGEN`
//! in `crate::streamline`, needs an RTX 40 or later). Input still answers at
//! the rendered rate, and the rendered frame is shown about half a frame
//! later than without it.
//!
//! Ported from the dream tree's `framegen.rs` (dream-fg, dream-fg2,
//! dream-fg3), onto this tree's present (`Host::present_planes_with`,
//! `host::fsr_fg_present`) and FidelityFX interposition
//! (`victory_hle::modules::fidelityfx`, which calls [`upscale`]).
//!
//! How (the SDK's "manual" way, without its swap chain; ours stays):
//! - At the title's FidelityFX upscale dispatch, at that place of the
//!   title's host list (`crate::list::external`), the depth and motion
//!   vectors it hands its upscaler are copied into textures of ours (a ring
//!   of [`SLOTS`]), with its camera values; the list is marked, and when it
//!   is submitted ([`submitted`]) that copy becomes the newest.
//! - At the present, the newest copy submitted since the last present is
//!   taken ([`plan`]); a present list of ours records, back to back, the
//!   generation's preparation from those copies and the picture between the
//!   last presented scene and this one, from the title's first plane (the
//!   scene: on Series S the interface is a plane of its own) into a texture
//!   of ours ([`generate`]). That picture goes through the same composition
//!   as a rendered frame (the interface plane, the newest, drawn over it; HDR
//!   conversion; the F3 panel and the F1 menu) and is shown at once; the
//!   rendered frame half a frame later ([`Pace`]).
//!
//! Why the preparation is recorded in the present's list (dream-fg2): every
//! title list reaches the host's one direct queue by the line of the title
//! queue that sent it, so an upscaling on the title's compute queue could
//! reach the card before the previous frame's present. With the preparation
//! next to the generation in the present's list the order holds whatever
//! queue the title upscales on; the copies are made where depth and motion
//! vectors are complete.
//!
//! Pairing (the dream tree's frame-tag issues): this tree pairs by
//! submission order, as DLSS Frame Generation does here: a present takes the
//! newest copy submitted before it. A second upscaling in a frame only
//! replaces the first; the frame numbers given to FidelityFX are ours, one
//! per generating present, so they always go up by one.
//!
//! The SDK's frame-generation DLL ([`DLL`], else its loader [`LOADER`]) is
//! loaded from `VICTORY_FSR_FG_DIR`, else `VICTORY_FIDELITYFX_DIR`, at the
//! title's first upscaling. Missing: said once, and every present runs as
//! without the switch. With DLSS Frame Generation asked for
//! (`VICTORY_FRAMEGEN=1`) this stays off (said once).

use std::ffi::{CStr, c_char, c_void};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use crate::object::Object;

/// The SDK's frame-generation effect (FidelityFX SDK 2.x, `signedbin`).
pub const DLL: &str = "amd_fidelityfx_framegeneration_dx12.dll";
/// The SDK's loader, used only if [`DLL`] does not export the API itself.
pub const LOADER: &str = "amd_fidelityfx_loader_dx12.dll";

/// `VICTORY_FSR_FG`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Unset (or anything else): no frame generation, as before.
    Off,
    /// `1`: generated pictures when the title presents its interface on a
    /// plane of its own (Series S, in the world); a present of one plane is
    /// shown as before.
    Planes,
    /// `all`: also presents of one plane (Series X), whose interface is then
    /// interpolated with the scene (it can smear where the scene moves).
    All,
}

/// The switch's value, and whether DLSS Frame Generation is asked for (then
/// off: the two would both take our present).
pub(crate) fn mode_from(value: Option<&str>, dlss_fg: bool) -> Mode {
    let mode = match value.map(str::trim) {
        Some("1") => Mode::Planes,
        Some("all") => Mode::All,
        _ => Mode::Off,
    };
    if dlss_fg { Mode::Off } else { mode }
}

/// `VICTORY_FSR_FG`, read once.
pub fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let value = std::env::var("VICTORY_FSR_FG").ok();
        let dlss_fg = std::env::var("VICTORY_FRAMEGEN").is_ok_and(|v| v.trim() == "1");
        let asked = mode_from(value.as_deref(), false);
        let mode = mode_from(value.as_deref(), dlss_fg);
        if asked != Mode::Off && mode == Mode::Off {
            tracing::error!(
                "VICTORY_FSR_FG: DLSS Frame Generation is asked for too (VICTORY_FRAMEGEN=1); only one frame generation can take the present, so FidelityFX frame generation stays off"
            );
        } else if mode != Mode::Off {
            tracing::info!(
                ?mode,
                pace = ?pace_mode(),
                "FidelityFX frame generation asked for (VICTORY_FSR_FG; 1 = with an interface plane, all = every present): a generated picture between rendered ones; input still answers at the rendered rate"
            );
        }
        mode
    })
}

/// Whether frame generation is asked for (and not refused for DLSS Frame
/// Generation): `victory_hle` then serves the title's FidelityFX calls.
pub fn wanted() -> bool {
    mode() != Mode::Off
}

// Return codes and description types (ffx_api.h, ffx_framegeneration.h).
const OK: u32 = 0;
const UNKNOWN_TYPE: u32 = 2;
const BACKEND_DX12: u64 = 2;
const GET_VERSIONS: u64 = 4;
const OVERRIDE_VERSION: u64 = 5;
const CREATE_FRAMEGEN: u64 = 0x2_0001;
const CONFIGURE_FRAMEGEN: u64 = 0x2_0002;
const DISPATCH_FRAMEGEN: u64 = 0x2_0003;
/// The first preparation (the same fields up to the camera vectors): tried
/// if [`PREPARE_V2`] is unknown to the DLL.
const PREPARE_V1: u64 = 0x2_0004;
const PREPARE_V2: u64 = 0x2_000c;

/// Upscaler context flags that mean the same for frame generation, at the
/// same bits: display-size motion vectors, jitter cancellation, inverted
/// depth, infinite depth.
const SHARED_FLAGS: u32 = (1 << 1) | (1 << 2) | (1 << 3) | (1 << 4);
/// Frame generation's flag for an HDR back buffer (PQ or scRGB).
const FG_HDR: u32 = 1 << 5;

// FfxApiResourceState values.
const STATE_UNORDERED_ACCESS: u32 = 0x2;
const STATE_COMPUTE_READ: u32 = 0x4;
const STATE_PIXEL_COMPUTE_READ: u32 = 0xc;
const TEXTURE2D: u32 = 2;
const USAGE_READ_ONLY: u32 = 0;
const USAGE_UAV: u32 = 2;
const USAGE_DEPTH: u32 = 4;
// FfxApiSurfaceFormat values used here.
const FFX_R16G16B16A16_FLOAT: u32 = 4;
const FFX_R8G8B8A8_UNORM: u32 = 10;
const FFX_B8G8R8A8_UNORM: u32 = 14;
const FFX_R10G10B10A2_UNORM: u32 = 17;
const FFX_R16G16_FLOAT: u32 = 18;
const FFX_R32_FLOAT: u32 = 28;
// FfxApiBackbufferTransferFunction.
pub(crate) const TRANSFER_SRGB: u32 = 0;
pub(crate) const TRANSFER_PQ: u32 = 1;
pub(crate) const TRANSFER_SCRGB: u32 = 2;

#[repr(C)]
#[derive(Clone, Copy)]
struct Header {
    kind: u64,
    next: *mut Header,
}

/// A FidelityFX resource (`FfxApiResource`): the resource, its description
/// (type, format, width, height, depth, mips, flags, usage) and the
/// FidelityFX state it is in.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct FfxResource {
    resource: *mut c_void,
    description: [u32; 8],
    state: u32,
}

impl FfxResource {
    const NONE: FfxResource = FfxResource { resource: null_mut(), description: [0; 8], state: 0 };
}

#[repr(C)]
struct Backend {
    header: Header,
    device: *mut c_void,
}

/// `ffxOverrideVersion`: the provider to make the context with.
#[repr(C)]
struct OverrideVersion {
    header: Header,
    version: u64,
}

/// `ffxCreateContextDescFrameGeneration`.
#[repr(C)]
struct CreateFramegen {
    header: Header,
    flags: u32,
    display: [u32; 2],
    max_render: [u32; 2],
    back_buffer_format: u32,
}

/// `ffxConfigureDescFrameGeneration`. Without a swap chain or callbacks:
/// we present ourselves.
#[repr(C)]
struct ConfigureFramegen {
    header: Header,
    swap_chain: *mut c_void,
    present_callback: usize,
    present_context: *mut c_void,
    framegen_callback: usize,
    framegen_context: *mut c_void,
    enabled: bool,
    allow_async: bool,
    hudless: FfxResource,
    flags: u32,
    only_generated: bool,
    rect: [i32; 4],
    frame_id: u64,
}

/// `ffxDispatchDescFrameGenerationPrepareV2` (its first part is the first
/// version's, `ffxDispatchDescFrameGenerationPrepare`).
#[repr(C)]
struct Prepare {
    header: Header,
    frame_id: u64,
    flags: u32,
    list: *mut c_void,
    render: [u32; 2],
    jitter: [f32; 2],
    motion_scale: [f32; 2],
    frame_ms: f32,
    reset: bool,
    near: f32,
    far: f32,
    fov: f32,
    meters: f32,
    depth: FfxResource,
    motion: FfxResource,
    position: [f32; 3],
    up: [f32; 3],
    right: [f32; 3],
    forward: [f32; 3],
}

/// `ffxDispatchDescFrameGeneration`.
#[repr(C)]
struct DispatchFramegen {
    header: Header,
    list: *mut c_void,
    present_color: FfxResource,
    outputs: [FfxResource; 4],
    generated: u32,
    reset: bool,
    transfer: u32,
    luminance: [f32; 2],
    rect: [i32; 4],
    frame_id: u64,
}

/// `ffxQueryDescGetVersions`.
#[repr(C)]
struct GetVersions {
    header: Header,
    create_kind: u64,
    device: *mut c_void,
    count: *mut u64,
    ids: *mut u64,
    names: *mut *const c_char,
}

const _: () = {
    use std::mem::offset_of;
    assert!(size_of::<FfxResource>() == 0x30);
    assert!(size_of::<CreateFramegen>() == 40);
    assert!(size_of::<OverrideVersion>() == 24);
    assert!(offset_of!(ConfigureFramegen, enabled) == 56);
    assert!(offset_of!(ConfigureFramegen, hudless) == 64);
    assert!(offset_of!(ConfigureFramegen, flags) == 112);
    assert!(offset_of!(ConfigureFramegen, rect) == 120);
    assert!(offset_of!(ConfigureFramegen, frame_id) == 136);
    assert!(size_of::<ConfigureFramegen>() == 144);
    assert!(offset_of!(Prepare, list) == 32);
    assert!(offset_of!(Prepare, frame_ms) == 64);
    assert!(offset_of!(Prepare, near) == 72);
    assert!(offset_of!(Prepare, depth) == 88);
    assert!(offset_of!(Prepare, motion) == 136);
    assert!(offset_of!(Prepare, position) == 184);
    assert!(size_of::<Prepare>() == 232);
    assert!(offset_of!(DispatchFramegen, present_color) == 24);
    assert!(offset_of!(DispatchFramegen, outputs) == 72);
    assert!(offset_of!(DispatchFramegen, generated) == 264);
    assert!(offset_of!(DispatchFramegen, transfer) == 272);
    assert!(offset_of!(DispatchFramegen, rect) == 284);
    assert!(offset_of!(DispatchFramegen, frame_id) == 304);
    assert!(size_of::<DispatchFramegen>() == 312);
};

type Create = unsafe extern "C" fn(*mut *mut c_void, *mut Header, *const c_void) -> u32;
type Destroy = unsafe extern "C" fn(*mut *mut c_void, *const c_void) -> u32;
type Call = unsafe extern "C" fn(*mut *mut c_void, *mut Header) -> u32;

struct Api {
    create: Create,
    destroy: Destroy,
    configure: Call,
    query: Call,
    dispatch: Call,
    device: *mut c_void,
}

// SAFETY: D3D12 devices are free-threaded; the rest is code.
unsafe impl Send for Api {}
// SAFETY: as above.
unsafe impl Sync for Api {}

/// The DLL, loaded at the title's first upscaling; `None` if it is not there
/// or did not load (said once).
static API: OnceLock<Option<Api>> = OnceLock::new();

/// Whether the DLL is loaded: until then (and without it) the present runs
/// as without the switch.
pub(crate) fn loaded() -> bool {
    API.get().is_some_and(Option::is_some)
}

/// The context was refused or given up: off for the rest of the run, so
/// the upscalings are not copied any more either.
static OFF: AtomicBool = AtomicBool::new(false);

/// The folder the DLL is looked for in: `VICTORY_FSR_FG_DIR`, else the
/// host FidelityFX folder `VICTORY_FIDELITYFX_DIR`.
fn dir() -> Option<PathBuf> {
    ["VICTORY_FSR_FG_DIR", "VICTORY_FIDELITYFX_DIR"]
        .iter()
        .find_map(|name| std::env::var_os(name).filter(|v| !v.is_empty()))
        .map(PathBuf::from)
}

macro_rules! once {
    ($level:ident, $($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::$level!($($arg)*));
    }};
}

/// The DLL in `dir` with the API's five functions: [`DLL`] itself, else
/// [`LOADER`]. An error saying why not.
fn load(dir: &Path, device: *mut c_void) -> Result<(Api, &'static str), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    let mut why = Vec::new();
    for name in [DLL, LOADER] {
        let path = std::path::absolute(dir.join(name)).map_err(|e| e.to_string())?;
        if !path.is_file() {
            why.push(format!("no {name}"));
            continue;
        }
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: a NUL-terminated full path; its own folder and System32
        // only, never the current folder.
        let module = unsafe {
            LoadLibraryExW(wide.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32)
        };
        if module.is_null() {
            why.push(format!("{name} did not load ({})", std::io::Error::last_os_error()));
            continue;
        }
        let find = |f: &CStr| {
            // SAFETY: a loaded module and a NUL-terminated name.
            unsafe { GetProcAddress(module, f.as_ptr().cast()) }.map(|f| f as *const c_void)
        };
        let names = [c"ffxCreateContext", c"ffxDestroyContext", c"ffxConfigure", c"ffxQuery", c"ffxDispatch"];
        let found: Vec<_> = names.iter().map(|n| find(n)).collect();
        let [Some(create), Some(destroy), Some(configure), Some(query), Some(dispatch)] = found[..] else {
            why.push(format!("{name} does not export the FidelityFX API"));
            continue;
        };
        if device.is_null() {
            return Err("there is no host GPU".into());
        }
        // SAFETY: the API's exports, with its signatures.
        let api = unsafe {
            Api {
                create: std::mem::transmute::<*const c_void, Create>(create),
                destroy: std::mem::transmute::<*const c_void, Destroy>(destroy),
                configure: std::mem::transmute::<*const c_void, Call>(configure),
                query: std::mem::transmute::<*const c_void, Call>(query),
                dispatch: std::mem::transmute::<*const c_void, Call>(dispatch),
                device,
            }
        };
        return Ok((api, name));
    }
    Err(why.join("; "))
}

/// The frame-generation versions the DLL offers for the host GPU: ids and
/// names.
fn versions(api: &Api) -> Vec<(u64, String)> {
    let mut count = 0u64;
    let mut query = GetVersions {
        header: Header { kind: GET_VERSIONS, next: null_mut() },
        create_kind: CREATE_FRAMEGEN,
        device: api.device,
        count: &mut count,
        ids: null_mut(),
        names: null_mut(),
    };
    // SAFETY: a version query naming the host device.
    let code = unsafe { (api.query)(null_mut(), &mut query.header) };
    if code != OK || count == 0 || count > 64 {
        return Vec::new();
    }
    let mut ids = vec![0u64; count as usize];
    let mut names = vec![null::<c_char>(); count as usize];
    query.ids = ids.as_mut_ptr();
    query.names = names.as_mut_ptr();
    // SAFETY: as above, with room for `count` ids and names.
    if unsafe { (api.query)(null_mut(), &mut query.header) } != OK {
        return Vec::new();
    }
    ids.iter()
        .zip(&names)
        .map(|(&id, &n)| {
            // SAFETY: NUL-terminated names the DLL keeps.
            let name = if n.is_null() { String::new() } else { unsafe { CStr::from_ptr(n) }.to_string_lossy().into_owned() };
            (id, name)
        })
        .collect()
}

/// The DLL, loaded now if this is the first call; `None` without it.
fn api() -> Option<&'static Api> {
    API.get_or_init(|| {
        let device = crate::host::host().map_or(null_mut(), |h| h.device.as_raw());
        open(dir().as_deref(), device)
    })
    .as_ref()
}

/// The DLL in `dir`, or `None` (said once, with why): then every present
/// runs as without frame generation.
fn open(dir: Option<&Path>, device: *mut c_void) -> Option<Api> {
    let Some(dir) = dir else {
        tracing::warn!(
            "FidelityFX frame generation (VICTORY_FSR_FG) needs the folder of {DLL} (VICTORY_FSR_FG_DIR or VICTORY_FIDELITYFX_DIR); presents run as without it"
        );
        return None;
    };
    match load(dir, device) {
        Ok((api, name)) => {
            let offered: Vec<String> = versions(&api).into_iter().map(|(id, n)| format!("{n} ({id:#x})")).collect();
            tracing::info!(folder = %dir.display(), dll = name, versions = %offered.join(", "), "FidelityFX frame generation: the DLL is loaded");
            Some(api)
        }
        Err(why) => {
            tracing::warn!(folder = %dir.display(), "FidelityFX frame generation (VICTORY_FSR_FG): {why}; presents run as without it");
            None
        }
    }
}

/// The upscaler context the title made: its flags and largest render size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Upscaler {
    flags: u32,
    max_render: [u32; 2],
}

static UPSCALER: Mutex<Option<Upscaler>> = Mutex::new(None);

/// The title made an upscaler context (`victory_hle`'s `ffxCreateContext`):
/// frame generation's context takes its depth and motion-vector flags and
/// largest render size.
pub fn upscaler_made(flags: u32, max_render: [u32; 2]) {
    if !wanted() {
        return;
    }
    *lock(&UPSCALER) = Some(Upscaler { flags, max_render });
}

/// Frame generation's context flags from the upscaler's (the same depth and
/// motion-vector meanings) and the back buffer's transfer function. No
/// async-workload support: preparation and generation are recorded back to
/// back in one list, in present order.
pub(crate) fn context_flags(upscaler_flags: u32, transfer: u32) -> u32 {
    (upscaler_flags & SHARED_FLAGS) | if transfer == TRANSFER_SRGB { 0 } else { FG_HDR }
}

/// For a presented plane of host (DXGI) format `dxgi`: the typed format the
/// generated picture is written in (a compute shader writes it, so no sRGB
/// and no typeless format) and FidelityFX's name of it; `None` for others
/// (no generation then). Typeless planes are read through their UNORM (or
/// float) member, as the composition reads them (`crate::compose::view`).
pub(crate) fn surface_format(dxgi: i32) -> Option<(i32, u32)> {
    Some(match dxgi {
        27 | 28 => (28, FFX_R8G8B8A8_UNORM),
        87 | 90 => (87, FFX_B8G8R8A8_UNORM),
        23 | 24 => (24, FFX_R10G10B10A2_UNORM),
        9 | 10 => (10, FFX_R16G16B16A16_FLOAT),
        _ => return None,
    })
}

/// FidelityFX's format for a depth or motion-vector copy of host format
/// `dxgi`, when the title's description names none.
pub(crate) fn input_format(dxgi: i32) -> u32 {
    match dxgi {
        // Depth: read as its 32-bit float plane (the backend makes the view
        // from the texture's own typeless format).
        19 | 20 | 21 | 39 | 40 | 41 => FFX_R32_FLOAT,
        34 => FFX_R16G16_FLOAT,
        10 => FFX_R16G16B16A16_FLOAT,
        _ => 0,
    }
}

/// The transfer function of a plane in colour space `space`.
pub(crate) fn transfer(space: crate::hdr::Space) -> u32 {
    match space {
        crate::hdr::Space::Pq2020 => TRANSFER_PQ,
        crate::hdr::Space::Linear709 => TRANSFER_SCRGB,
        _ => TRANSFER_SRGB,
    }
}

/// A title texture handed to the upscaler: the resource and the FidelityFX
/// description the title gave it.
#[derive(Clone, Copy, Debug)]
pub struct Input {
    pub resource: *const Object,
    pub description: [u32; 8],
}

/// What frame generation takes of one of the title's upscale dispatches.
#[derive(Clone, Copy, Debug)]
pub struct Inputs {
    /// The title's command list.
    pub list: *const Object,
    pub depth: Input,
    pub motion: Input,
    pub jitter: [f32; 2],
    pub motion_scale: [f32; 2],
    pub render: [u32; 2],
    pub frame_ms: f32,
    pub reset: bool,
    pub near: f32,
    pub far: f32,
    pub fov: f32,
    /// View-space units per metre (0: none given; 1 is used).
    pub meters: f32,
}

// SAFETY: pointers to title objects that live until the list has run (the
// title's part, as on the console); nothing else is shared.
unsafe impl Send for Inputs {}

/// Copies of depth and motion vectors: a present takes the newest submitted
/// before it, and a later copy is recorded in a list submitted after that
/// present (the host has one direct queue), so a slot is read before it is
/// written again; a few slots cover lists recorded ahead of their submission.
pub(crate) const SLOTS: usize = 3;

/// A texture of ours holding a copy, in non-pixel shader read between uses,
/// with FidelityFX's description of it.
#[derive(Clone)]
struct Copied {
    texture: ID3D12Resource,
    description: [u32; 8],
}

impl Copied {
    fn resource(&self) -> FfxResource {
        FfxResource { resource: self.texture.as_raw(), description: self.description, state: STATE_COMPUTE_READ }
    }
}

/// One upscaling's copies and values.
#[derive(Clone)]
struct Snap {
    id: u64,
    inputs: Inputs,
    depth: Copied,
    motion: Copied,
}

// SAFETY: D3D12 resources are free-threaded; the inputs' pointers are not
// followed after the copy.
unsafe impl Send for Snap {}

/// The copies and what goes with them.
struct Copies {
    /// The ring's textures (depth, motion), by `id % SLOTS`.
    slots: Vec<Option<(ID3D12Resource, ID3D12Resource)>>,
    /// Copies recorded, their lists not submitted yet (a few, newest last).
    pending: Vec<Snap>,
    /// The newest copy submitted, not yet taken by a present.
    submitted: Option<Snap>,
}

// SAFETY: as for `Snap`.
unsafe impl Send for Copies {}

static COPIES: Mutex<Copies> = Mutex::new(Copies { slots: Vec::new(), pending: Vec::new(), submitted: None });
static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The title's upscale dispatch `inputs`, on the title's thread: at this
/// place of its list, its depth and motion vectors are copied for the
/// present after the list's submission. Does nothing unless the switch is
/// on and the DLL is there; false if nothing is copied.
pub fn upscale(inputs: &Inputs) -> bool {
    if !wanted() || OFF.load(Relaxed) || api().is_none() {
        return false;
    }
    let resources = [inputs.depth.resource, inputs.motion.resource];
    if inputs.list.is_null() || resources.iter().any(|r| r.is_null() || !crate::resource::is_resource(*r)) {
        once!(warn, "FidelityFX frame generation: an upscaling without depth or motion vectors of ours; it is not used");
        return false;
    }
    if inputs.render.contains(&0) {
        return false;
    }
    let id = NEXT_ID.fetch_add(1, Relaxed) + 1;
    let inputs = *inputs;
    crate::list::external(
        inputs.list,
        Box::new(move |host| {
            copy_inputs(host, &inputs, id);
            // Only copies and barriers of tracked textures: nothing the
            // title set has to be set again.
            false
        }),
    )
}

const COPY_SOURCE: u32 = 0x800;

/// [`upscale`]'s work in the host list `host`.
fn copy_inputs(host: &crate::host::HostList, inputs: &Inputs, id: u64) {
    let Some(device) = crate::host::host().map(|h| &h.device) else { return };
    let mut sources = Vec::with_capacity(2);
    for input in [inputs.depth, inputs.motion] {
        if crate::external::prepare_input(host, input.resource).is_none() {
            return;
        }
        let Some((texture, state)) = crate::external::host_texture(host, input.resource, COPY_SOURCE) else { return };
        if state & COPY_SOURCE == 0 {
            once!(warn, "FidelityFX frame generation: depth or motion vectors cannot be copied; not used");
            return;
        }
        sources.push((texture, input.description));
    }
    let mut copies = lock(&COPIES);
    if copies.slots.is_empty() {
        copies.slots = (0..SLOTS).map(|_| None).collect();
    }
    let at = (id % SLOTS as u64) as usize;
    let (depth, motion) = (&sources[0].0, &sources[1].0);
    let made = match copies.slots[at].take() {
        Some((d, m)) if same(&d, depth) && same(&m, motion) => Some((d, m)),
        // (The old ones are held by the lists that used them, until those
        // are reset.)
        _ => match (copy_texture(device, depth), copy_texture(device, motion)) {
            (Some(d), Some(m)) => Some((d, m)),
            _ => None,
        },
    };
    let Some((depth_copy, motion_copy)) = made else {
        once!(warn, "FidelityFX frame generation: no texture for a copy of depth or motion vectors; no generation");
        return;
    };
    let held = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
    // SAFETY: an open list; the sources are in the copy source state in it,
    // ours in `held`; same descriptions.
    unsafe {
        let list = &host.list;
        list.ResourceBarrier(&[
            crate::host::transition(&depth_copy, held, D3D12_RESOURCE_STATE_COPY_DEST),
            crate::host::transition(&motion_copy, held, D3D12_RESOURCE_STATE_COPY_DEST),
        ]);
        list.CopyResource(&depth_copy, depth);
        list.CopyResource(&motion_copy, motion);
        list.ResourceBarrier(&[
            crate::host::transition(&depth_copy, D3D12_RESOURCE_STATE_COPY_DEST, held),
            crate::host::transition(&motion_copy, D3D12_RESOURCE_STATE_COPY_DEST, held),
        ]);
    }
    host.keep(&depth_copy);
    host.keep(&motion_copy);
    let description = |copy: &ID3D12Resource, given: [u32; 8], usage: u32| {
        // SAFETY: a live texture.
        let d = unsafe { copy.GetDesc() };
        let format = if given[1] != 0 { given[1] } else { input_format(d.Format.0) };
        [TEXTURE2D, format, d.Width as u32, d.Height, 1, 1, 0, usage]
    };
    let depth_usage = if
        // SAFETY: a live texture.
        unsafe { depth_copy.GetDesc() }.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL)
    {
        USAGE_DEPTH
    } else {
        USAGE_READ_ONLY
    };
    let snap = Snap {
        id,
        inputs: *inputs,
        depth: Copied { description: description(&depth_copy, sources[0].1, depth_usage), texture: depth_copy.clone() },
        motion: Copied { description: description(&motion_copy, sources[1].1, USAGE_READ_ONLY), texture: motion_copy.clone() },
    };
    once!(
        info,
        depth = ?snap.depth.description,
        motion = ?snap.motion.description,
        given_depth = ?sources[0].1,
        given_motion = ?sources[1].1,
        render = ?inputs.render,
        "FidelityFX frame generation: first copy of depth and motion vectors (type, format, width, height, depth, mips, flags, usage)"
    );
    copies.slots[at] = Some((depth_copy, motion_copy));
    copies.pending.retain(|s| id.saturating_sub(s.id) < 16);
    copies.pending.push(snap);
    drop(copies);
    host.mark_upscale(id);
}

/// Whether `a` was made for copies of `b` (same size, format, levels).
fn same(a: &ID3D12Resource, b: &ID3D12Resource) -> bool {
    // SAFETY: plain queries of live textures.
    let (a, b) = unsafe { (a.GetDesc(), b.GetDesc()) };
    (a.Width, a.Height, a.Format, a.MipLevels, a.DepthOrArraySize, a.SampleDesc.Count)
        == (b.Width, b.Height, b.Format, b.MipLevels, b.DepthOrArraySize, b.SampleDesc.Count)
}

/// A texture of ours to copy `source` into, in non-pixel shader read. A
/// depth texture stays one (whole depth-stencil copies), readable by
/// shaders.
fn copy_texture(device: &ID3D12Device, source: &ID3D12Resource) -> Option<ID3D12Resource> {
    // SAFETY: a plain query of a live texture.
    let from = unsafe { source.GetDesc() };
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Alignment: 0,
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: from.Flags & D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
        ..from
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain creation of a texture of ours.
    let result = unsafe {
        device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, None, &mut made)
    };
    if let Err(e) = &result {
        once!(warn, error = %e, format = from.Format.0, width = from.Width, height = from.Height, "FidelityFX frame generation: a copy texture was not made");
    }
    result.ok().and(made).inspect(|t| crate::vram::resource(t, crate::vram::Kind::Upscaler, 0))
}

/// A host list that recorded copy `id` was submitted (in submission order,
/// before the present that follows it): it is the newest.
pub(crate) fn submitted(id: u64) {
    if !wanted() {
        return;
    }
    let mut copies = lock(&COPIES);
    let Some(at) = copies.pending.iter().position(|s| s.id == id) else { return };
    let snap = copies.pending.swap_remove(at);
    if copies.submitted.as_ref().is_some_and(|s| s.id < snap.id) {
        COUNTS[C_REPLACED].fetch_add(1, Relaxed);
    }
    if copies.submitted.as_ref().is_none_or(|s| s.id < snap.id) {
        copies.submitted = Some(snap);
    }
}

/// A rendered frame's interval longer than this (a hitch, loading) is not
/// bridged: the frame is shown at once, with nothing generated before it.
pub(crate) const LONGEST_MS: f64 = 250.0;
const SHORTEST_MS: f64 = 4.0;
/// Weight of the newest interval in the average.
const WEIGHT: f64 = 0.25;

/// Even pacing: a rendered frame arriving `T` after the one before is shown
/// `T/2` after the generated picture before it, which is shown at once; `T`
/// is a running average of the intervals.
#[derive(Debug, Default)]
pub(crate) struct Pace {
    last: Option<Instant>,
    average_ms: Option<f64>,
}

impl Pace {
    /// A rendered frame arrives at `now`: how long after the generated
    /// picture it is to be shown; `None` to show it at once with nothing
    /// generated (the first frame, or after a gap of more than
    /// [`LONGEST_MS`]).
    pub(crate) fn arrive(&mut self, now: Instant) -> Option<Duration> {
        let last = self.last.replace(now)?;
        let interval = (now - last).as_secs_f64() * 1000.0;
        if interval > LONGEST_MS {
            return None;
        }
        let interval = interval.max(SHORTEST_MS);
        let average = match self.average_ms {
            Some(a) => a + WEIGHT * (interval - a),
            None => interval,
        };
        self.average_ms = Some(average);
        Some(half(average))
    }

    pub(crate) fn average_ms(&self) -> Option<f64> {
        self.average_ms
    }
}

/// Half an interval of `average_ms`.
pub(crate) fn half(average_ms: f64) -> Duration {
    Duration::from_secs_f64(average_ms.clamp(SHORTEST_MS, LONGEST_MS) / 2000.0)
}

/// `VICTORY_FSR_FG_PACE`: how the rendered frame is held back after the
/// generated picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PaceMode {
    /// Unset: a thread of ours calls its `Present` at its time (the flip
    /// also waits for what the card was given before that call).
    Thread,
    /// `vblank`: its `Present` is called at once with a sync interval of
    /// [`vblanks`] (at most 4) refreshes; nothing waits on later work, but
    /// on a fast display 4 refreshes may be shorter than half a frame.
    Vblank,
}

pub(crate) fn pace_mode_from(value: Option<&str>) -> PaceMode {
    match value.map(str::trim) {
        Some("vblank") => PaceMode::Vblank,
        _ => PaceMode::Thread,
    }
}

pub(crate) fn pace_mode() -> PaceMode {
    static MODE: OnceLock<PaceMode> = OnceLock::new();
    *MODE.get_or_init(|| pace_mode_from(std::env::var("VICTORY_FSR_FG_PACE").ok().as_deref()))
}

/// The display's refresh rate (Hz), read once; 60 if unknown.
pub(crate) fn refresh_hz() -> u32 {
    static HZ: OnceLock<u32> = OnceLock::new();
    *HZ.get_or_init(|| {
        use windows::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW};
        let mut mode = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
        // SAFETY: the primary display's current mode into our structure.
        let found = unsafe { EnumDisplaySettingsW(windows::core::PCWSTR::null(), ENUM_CURRENT_SETTINGS, &mut mode) };
        let hz = match mode.dmDisplayFrequency {
            hz if found.as_bool() && (24..=1000).contains(&hz) => hz,
            _ => 60,
        };
        tracing::info!(hz, "FidelityFX frame generation paced by the display's refreshes (VICTORY_FSR_FG_PACE=vblank)");
        hz
    })
}

/// The sync interval that holds a picture for about `half` on a display of
/// `hz`: 1 to 4 refreshes (DXGI's range).
pub(crate) fn vblanks(half: Duration, hz: u32) -> u32 {
    ((half.as_secs_f64() * f64::from(hz)).round() as u32).clamp(1, 4)
}

/// Our frame numbers for FidelityFX: one per generating present, so they
/// go up by one; a present that does not generate makes the next one a
/// reset (its history is another frame's).
#[derive(Debug, Default)]
pub(crate) struct Frames {
    last: u64,
    /// The present before generated (its scene is the history).
    continued: bool,
}

impl Frames {
    /// The number of the next generation, and whether it resets.
    pub(crate) fn next(&mut self, title_reset: bool) -> (u64, bool) {
        self.last += 1;
        let reset = !self.continued || title_reset;
        self.continued = true;
        (self.last, reset)
    }

    /// A present did not generate.
    pub(crate) fn broken(&mut self) {
        self.continued = false;
    }
}

/// The context and what goes with it.
struct State {
    context: *mut c_void,
    /// The display size, back buffer format (FidelityFX's) and transfer
    /// function it was made for.
    shape: Shape,
    frames: Frames,
    pace: Pace,
    /// Calls that failed in a row; at [`GIVE_UP`] frame generation stops.
    failures: u32,
    /// The texture generated pictures go to, and its size and format.
    output: Option<(ID3D12Resource, u32, u32, i32)>,
    /// A typed copy of a typeless presented plane (FidelityFX reads it).
    color: Option<(ID3D12Resource, u32, u32, i32)>,
}

// SAFETY: the context is used under the lock only; D3D12 resources are
// free-threaded.
unsafe impl Send for State {}

/// What a context is made for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Shape {
    pub display: [u32; 2],
    /// The presented plane's host format.
    pub dxgi: i32,
    pub transfer: u32,
}

const GIVE_UP: u32 = 8;

/// `None`: not made yet; `Some(None)`: refused or given up (off for the run).
static STATE: Mutex<Option<Option<State>>> = Mutex::new(None);

// Counts since the start: generated pictures shown, rendered frames, frames
// shown without a generated one before them, failed calls, paced frames
// shown early, presents without a copy, copies replaced by a newer one
// before a present took them.
pub(crate) static COUNTS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
const C_GENERATED: usize = 0;
const C_FRAMES: usize = 1;
const C_WITHOUT: usize = 2;
const C_FAILED: usize = 3;
pub(crate) const C_EARLY: usize = 4;
const C_NO_COPY: usize = 5;
const C_REPLACED: usize = 6;

/// Whether the last present showed a generated picture (the frame-rate
/// texts show both rates then).
static SHOWING: AtomicBool = AtomicBool::new(false);

/// Frames shown for each one rendered (2 while generated pictures are shown).
pub(crate) fn shown_per_frame() -> u32 {
    if SHOWING.load(Relaxed) { 2 } else { 1 }
}

fn failed(state: &mut State, what: &str, code: u32) -> bool {
    state.failures += 1;
    state.frames.broken();
    tracing::warn!(code, failures = state.failures, "FidelityFX frame generation: {what} failed");
    COUNTS[C_FAILED].fetch_add(1, Relaxed);
    if state.failures >= GIVE_UP {
        tracing::error!("FidelityFX frame generation: {GIVE_UP} calls in a row failed; it is off for the rest of the run");
        return true;
    }
    false
}

/// A context for `shape`, made with the DLL's default provider, else with
/// each provider it offers in turn.
fn make_context(api: &Api, shape: Shape, upscaler: Upscaler) -> Option<*mut c_void> {
    let (_, ffx_format) = surface_format(shape.dxgi)?;
    let flags = context_flags(upscaler.flags, shape.transfer);
    let try_make = |version: Option<u64>| {
        let mut backend = Backend { header: Header { kind: BACKEND_DX12, next: null_mut() }, device: api.device };
        let mut chosen = OverrideVersion { header: Header { kind: OVERRIDE_VERSION, next: null_mut() }, version: version.unwrap_or(0) };
        if version.is_some() {
            chosen.header.next = &raw mut backend.header;
        }
        let next = if version.is_some() { &raw mut chosen.header } else { &raw mut backend.header };
        let mut create = CreateFramegen {
            header: Header { kind: CREATE_FRAMEGEN, next },
            flags,
            display: shape.display,
            max_render: upscaler.max_render,
            back_buffer_format: ffx_format,
        };
        let mut context = null_mut();
        // SAFETY: a PC chain naming the host device.
        let code = unsafe { (api.create)(&mut context, &mut create.header, null()) };
        (code, context)
    };
    let (code, context) = try_make(None);
    if code == OK && !context.is_null() {
        tracing::info!(display = ?shape.display, max_render = ?upscaler.max_render, flags = format_args!("{flags:#x}"), format = shape.dxgi, transfer = shape.transfer, "FidelityFX frame generation: context made on the host");
        return Some(context);
    }
    for (id, name) in versions(api) {
        let (again, context) = try_make(Some(id));
        if again == OK && !context.is_null() {
            tracing::info!(version = %name, refused_default = code, display = ?shape.display, flags = format_args!("{flags:#x}"), "FidelityFX frame generation: context made with this provider (the default was refused)");
            return Some(context);
        }
        tracing::warn!(version = %name, code = again, "FidelityFX frame generation: this provider refused the context");
    }
    tracing::error!(code, display = ?shape.display, max_render = ?upscaler.max_render, flags = format_args!("{flags:#x}"), "FidelityFX frame generation: the DLL refused the context; presents run as without it");
    None
}

/// What the present is to do.
pub(crate) enum Planned {
    /// Show the rendered frame as without frame generation.
    No,
    /// The context was made for another plane (size, format, transfer):
    /// settle what is in the air, then [`remake`], then ask again.
    Remake,
    Go(Box<Plan>),
}

/// A present's plan.
pub(crate) struct Plan {
    /// Our frame number for FidelityFX, and whether it resets.
    pub id: u64,
    pub reset: bool,
    /// Show a generated picture first, the rendered frame this long after
    /// it; `None`: generate (to keep the history) but show only the frame.
    pub after: Option<Duration>,
    /// The texture to generate into (unordered access), and its FidelityFX
    /// format.
    pub output: ID3D12Resource,
    pub output_format: u32,
    /// For a typeless plane: the typed texture to copy it into first (in
    /// non-pixel shader read between uses).
    pub color: Option<ID3D12Resource>,
    snap: Snap,
}

impl Plan {
    /// The depth and motion-vector copies the preparation reads: the
    /// present list keeps them until it has run (a copy slot made again
    /// for another size lets its old textures go once the title list that
    /// wrote them has run, which can be before the present list runs).
    pub(crate) fn inputs(&self) -> [&ID3D12Resource; 2] {
        [&self.snap.depth.texture, &self.snap.motion.texture]
    }
}

/// For a present of a plane of `shape` at `now`: whether and how to
/// generate.
pub(crate) fn plan(device: &ID3D12Device, shape: Shape, now: Instant) -> Planned {
    if !wanted() {
        return Planned::No;
    }
    let Some(api) = API.get().and_then(Option::as_ref) else { return Planned::No };
    let Some((typed, output_format)) = surface_format(shape.dxgi) else {
        once!(warn, format = shape.dxgi, "FidelityFX frame generation: the presented plane's format cannot be generated into; shown without");
        return Planned::No;
    };
    let mut slot = lock(&STATE);
    if slot.is_none() {
        let Some(upscaler) = *lock(&UPSCALER) else { return Planned::No };
        *slot = Some(make_context(api, shape, upscaler).map(|context| State {
            context,
            shape,
            frames: Frames::default(),
            pace: Pace::default(),
            failures: 0,
            output: None,
            color: None,
        }));
    }
    let Some(Some(state)) = slot.as_mut() else {
        // Refused or given up: no more copies either.
        OFF.store(true, Relaxed);
        return Planned::No;
    };
    if state.shape != shape {
        return Planned::Remake;
    }
    let snap = lock(&COPIES).submitted.take();
    let arrived = state.pace.arrive(now);
    let Some(snap) = snap else {
        // A frame without an upscaling (menus, loading, video).
        COUNTS[C_NO_COPY].fetch_add(1, Relaxed);
        state.frames.broken();
        return Planned::No;
    };
    let [width, height] = shape.display;
    let output = match texture_for(&mut state.output, device, width, height, typed, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS) {
        Some(t) => t,
        None => {
            state.frames.broken();
            return Planned::No;
        }
    };
    let color = if typed != shape.dxgi {
        match texture_for(&mut state.color, device, width, height, typed, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE) {
            Some(t) => Some(t),
            None => {
                state.frames.broken();
                return Planned::No;
            }
        }
    } else {
        None
    };
    let (id, reset) = state.frames.next(snap.inputs.reset);
    Planned::Go(Box::new(Plan { id, reset, after: arrived.filter(|_| !reset), output, output_format, color, snap }))
}

/// The texture in `kept` if it is `width` by `height` of `format`, else a
/// new one (kept there).
fn texture_for(
    kept: &mut Option<(ID3D12Resource, u32, u32, i32)>,
    device: &ID3D12Device,
    width: u32,
    height: u32,
    format: i32,
    flags: D3D12_RESOURCE_FLAGS,
    state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    if let Some((t, w, h, f)) = kept
        && (*w, *h, *f) == (width, height, format)
    {
        return Some(t.clone());
    }
    use windows::Win32::Graphics::Dxgi::Common::*;
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(width),
        Height: height,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT(format),
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: flags,
        ..Default::default()
    };
    let mut texture: Option<ID3D12Resource> = None;
    // SAFETY: plain creation of a texture of ours.
    let made = unsafe { device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut texture) };
    match made.ok().and(texture) {
        Some(t) => {
            crate::vram::resource(&t, crate::vram::Kind::Upscaler, 0);
            *kept = Some((t.clone(), width, height, format));
            Some(t)
        }
        None => {
            once!(warn, width, height, format, "FidelityFX frame generation: no texture for the generated pictures");
            None
        }
    }
}

/// The context was made for another plane: it is let go (call with nothing
/// in the air) and the next [`plan`] makes one for the new plane.
pub(crate) fn remake() {
    let mut slot = lock(&STATE);
    if let (Some(Some(state)), Some(api)) = (slot.as_mut(), API.get().and_then(Option::as_ref)) {
        // SAFETY: our context; nothing that used it is in the air.
        unsafe { (api.destroy)(&mut state.context, null()) };
        tracing::info!(was = ?state.shape, "FidelityFX frame generation: the presented plane changed; the context is made again");
    }
    *slot = None;
}

fn description(format: u32, width: u32, height: u32, usage: u32) -> [u32; 8] {
    [TEXTURE2D, format, width, height, 1, 1, 0, usage]
}

/// The preparation's description from an upscaling's values.
fn prepare_desc(id: u64, list: *mut c_void, depth: FfxResource, motion: FfxResource, inputs: &Inputs) -> Prepare {
    Prepare {
        header: Header { kind: PREPARE_V2, next: null_mut() },
        frame_id: id,
        flags: 0,
        list,
        render: inputs.render,
        jitter: inputs.jitter,
        motion_scale: inputs.motion_scale,
        frame_ms: inputs.frame_ms,
        reset: inputs.reset,
        near: inputs.near,
        far: inputs.far,
        fov: inputs.fov,
        meters: if inputs.meters > 0.0 { inputs.meters } else { 1.0 },
        depth,
        motion,
        // The title gives no camera vectors to its upscaler: a still basis.
        position: [0.0; 3],
        up: [0.0, 1.0, 0.0],
        right: [1.0, 0.0, 0.0],
        forward: [0.0, 0.0, 1.0],
    }
}

/// Records the generation of `plan` into the present's open list `list`:
/// the preparation from the plan's copies, then the picture between the
/// last generated-from plane and `color` (`width` by `height`, in pixel and
/// non-pixel shader read) into `plan.output` (left in unordered access).
/// False if the DLL refused it (then nothing generated is to be shown).
pub(crate) fn generate(list: *mut c_void, color: *mut c_void, width: u32, height: u32, plan: &Plan) -> bool {
    let Some(api) = API.get().and_then(Option::as_ref) else { return false };
    let mut slot = lock(&STATE);
    let Some(Some(state)) = slot.as_mut() else { return false };
    let mut desc = prepare_desc(plan.id, list, plan.snap.depth.resource(), plan.snap.motion.resource(), &plan.snap.inputs);
    desc.reset |= plan.reset;
    // SAFETY: a PC preparation on textures of ours, on our context.
    let mut code = unsafe { (api.dispatch)(&mut state.context, &mut desc.header) };
    if code == UNKNOWN_TYPE {
        desc.header.kind = PREPARE_V1;
        // SAFETY: as above; the first version reads the leading fields.
        code = unsafe { (api.dispatch)(&mut state.context, &mut desc.header) };
        once!(info, code, "FidelityFX frame generation: the DLL knows only the first preparation");
    }
    if code != OK {
        if failed(state, "a preparation", code) {
            // Off for the run (its resources may be in the air: the context
            // is not destroyed).
            *slot = Some(None);
        }
        return false;
    }
    once!(info, render = ?desc.render, near = desc.near, far = desc.far, fov = desc.fov, frame_ms = desc.frame_ms, "FidelityFX frame generation: first preparation");
    let rect = [0, 0, width as i32, height as i32];
    let mut configure = ConfigureFramegen {
        header: Header { kind: CONFIGURE_FRAMEGEN, next: null_mut() },
        swap_chain: null_mut(),
        present_callback: 0,
        present_context: null_mut(),
        framegen_callback: 0,
        framegen_context: null_mut(),
        enabled: true,
        allow_async: false,
        hudless: FfxResource::NONE,
        flags: 0,
        only_generated: false,
        rect,
        frame_id: plan.id,
    };
    // SAFETY: a configuration without a swap chain, on our context.
    let code = unsafe { (api.configure)(&mut state.context, &mut configure.header) };
    if code != OK {
        // Without a swap chain the DLL may answer so; the generation is
        // tried all the same (said once).
        once!(info, code, "FidelityFX frame generation: the configuration without a swap chain answered this; generating all the same");
    }
    let transfer = state.shape.transfer;
    let luminance = match (transfer, crate::hdr::display()) {
        (TRANSFER_SRGB, _) => [0.0, 1.0],
        (_, Some(d)) => [d.min_nits, d.max_nits],
        (_, None) => [0.0, 1000.0],
    };
    let mut dispatch = DispatchFramegen {
        header: Header { kind: DISPATCH_FRAMEGEN, next: null_mut() },
        list,
        present_color: FfxResource {
            resource: color,
            description: description(plan.output_format, width, height, USAGE_READ_ONLY),
            state: STATE_PIXEL_COMPUTE_READ,
        },
        outputs: [
            FfxResource {
                resource: plan.output.as_raw(),
                description: description(plan.output_format, width, height, USAGE_UAV),
                state: STATE_UNORDERED_ACCESS,
            },
            FfxResource::NONE,
            FfxResource::NONE,
            FfxResource::NONE,
        ],
        generated: 1,
        reset: plan.reset,
        transfer,
        luminance,
        rect,
        frame_id: plan.id,
    };
    // SAFETY: a PC generation into our list, on host textures.
    let code = unsafe { (api.dispatch)(&mut state.context, &mut dispatch.header) };
    if code != OK {
        if failed(state, "a generation", code) {
            *slot = Some(None);
        }
        return false;
    }
    state.failures = 0;
    once!(info, width, height, id = plan.id, "FidelityFX frame generation: first generated picture recorded");
    true
}

/// The present did not use its plan (a list or swap chain call failed, a
/// generation was refused): the next one resets.
pub(crate) fn abandon() {
    if let Some(Some(state)) = lock(&STATE).as_mut() {
        state.frames.broken();
    }
}

/// Counts a present's outcome (`generated`: a generated picture was shown
/// before it) and says, every five seconds, how many of each were shown.
pub(crate) fn count(generated: bool) {
    SHOWING.store(generated, Relaxed);
    COUNTS[if generated { C_GENERATED } else { C_WITHOUT }].fetch_add(1, Relaxed);
    COUNTS[C_FRAMES].fetch_add(1, Relaxed);
    static SINCE: Mutex<Option<(Instant, [u64; 3])>> = Mutex::new(None);
    let mut since = lock(&SINCE);
    let now = Instant::now();
    let counts = [C_GENERATED, C_FRAMES, C_WITHOUT].map(|i| COUNTS[i].load(Relaxed));
    let (start, before) = *since.get_or_insert((now, counts));
    let seconds = (now - start).as_secs_f64();
    if seconds < 5.0 {
        return;
    }
    *since = Some((now, counts));
    let [generated, frames, without] = [0, 1, 2].map(|i| counts[i] - before[i]);
    let average = match lock(&STATE).as_ref() {
        Some(Some(s)) => s.pace.average_ms(),
        _ => None,
    };
    tracing::info!(
        frames,
        generated,
        without,
        rendered_fps = format_args!("{:.1}", frames as f64 / seconds),
        shown_fps = format_args!("{:.1}", (frames + generated) as f64 / seconds),
        average_frame_ms = format_args!("{:.1}", average.unwrap_or(0.0)),
        failed = COUNTS[C_FAILED].load(Relaxed),
        shown_early = COUNTS[C_EARLY].load(Relaxed),
        no_copy = COUNTS[C_NO_COPY].load(Relaxed),
        replaced = COUNTS[C_REPLACED].load(Relaxed),
        "FidelityFX frame generation (VICTORY_FSR_FG): rendered frames and generated pictures shown in the last seconds; input answers at the rendered rate"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_reads_as_its_modes_and_gives_way_to_dlss_frame_generation() {
        assert_eq!(mode_from(None, false), Mode::Off);
        assert_eq!(mode_from(Some(""), false), Mode::Off);
        assert_eq!(mode_from(Some("0"), false), Mode::Off);
        assert_eq!(mode_from(Some("yes"), false), Mode::Off);
        assert_eq!(mode_from(Some("1"), false), Mode::Planes);
        assert_eq!(mode_from(Some(" 1 "), false), Mode::Planes);
        assert_eq!(mode_from(Some("all"), false), Mode::All);
        assert_eq!(mode_from(Some("1"), true), Mode::Off, "DLSS Frame Generation takes the present");
        assert_eq!(mode_from(Some("all"), true), Mode::Off);
    }

    /// The title's upscaler flags (0x29: HDR input, inverted depth, auto
    /// exposure) give inverted depth; an HDR back buffer adds frame
    /// generation's own HDR bit.
    #[test]
    fn context_flags_keep_the_depth_and_motion_meanings() {
        assert_eq!(context_flags(0x29, TRANSFER_SRGB), 0x8);
        assert_eq!(context_flags(0x1e, TRANSFER_SRGB), 0x1e);
        assert_eq!(context_flags(0x1, TRANSFER_SRGB), 0);
        assert_eq!(context_flags(0x29, TRANSFER_PQ), 0x28);
        assert_eq!(context_flags(0x29, TRANSFER_SCRGB), 0x28);
    }

    #[test]
    fn plane_formats_map_to_typed_and_fidelityfx_formats() {
        assert_eq!(surface_format(28), Some((28, 10)));
        assert_eq!(surface_format(27), Some((28, 10)), "typeless through its UNORM member");
        assert_eq!(surface_format(87), Some((87, 14)));
        assert_eq!(surface_format(90), Some((87, 14)));
        assert_eq!(surface_format(24), Some((24, 17)));
        assert_eq!(surface_format(10), Some((10, 4)));
        assert_eq!(surface_format(29), None, "sRGB views cannot be written by a compute shader");
        assert_eq!(surface_format(91), None);
        assert_eq!(input_format(19), FFX_R32_FLOAT, "depth with stencil");
        assert_eq!(input_format(40), FFX_R32_FLOAT);
        assert_eq!(input_format(34), FFX_R16G16_FLOAT, "motion vectors");
        assert_eq!(input_format(2), 0);
    }

    #[test]
    fn colour_spaces_give_transfer_functions() {
        assert_eq!(transfer(crate::hdr::Space::Gamma22), TRANSFER_SRGB);
        assert_eq!(transfer(crate::hdr::Space::LinearPaper), TRANSFER_SRGB);
        assert_eq!(transfer(crate::hdr::Space::Pq2020), TRANSFER_PQ);
        assert_eq!(transfer(crate::hdr::Space::Linear709), TRANSFER_SCRGB);
    }

    /// Our numbers go up by one per generation whatever the title does (two
    /// upscalings in a frame, frames without one); the first generation, one
    /// after a present that did not generate, and the title's own reset are
    /// resets.
    #[test]
    fn frame_numbers_go_up_by_one_and_a_gap_resets() {
        let mut frames = Frames::default();
        assert_eq!(frames.next(false), (1, true), "the first");
        assert_eq!(frames.next(false), (2, false));
        assert_eq!(frames.next(true), (3, true), "the title's reset");
        assert_eq!(frames.next(false), (4, false));
        frames.broken();
        assert_eq!(frames.next(false), (5, true), "after a present without");
        assert_eq!(frames.next(false), (6, false));
    }

    #[test]
    fn pacing_splits_the_rendered_interval_in_two() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut pace = Pace::default();
        assert_eq!(pace.arrive(ms(0)), None, "the first frame has nothing before it");
        assert_eq!(pace.arrive(ms(100)), Some(Duration::from_millis(50)));
        assert_eq!(pace.arrive(ms(200)), Some(Duration::from_millis(50)));
        // One 140 ms frame moves the average a quarter of the way: 110 ms.
        let after = pace.arrive(ms(340)).unwrap();
        assert!((after.as_secs_f64() * 1000.0 - 55.0).abs() < 1e-6, "{after:?}");
        // A gap longer than LONGEST_MS (loading): shown at once, average kept.
        assert_eq!(pace.arrive(ms(340 + 600)), None);
        assert!((pace.average_ms().unwrap() - 110.0).abs() < 1e-6);
    }

    #[test]
    fn vblank_pacing_holds_about_half_a_frame() {
        assert_eq!(pace_mode_from(None), PaceMode::Thread);
        assert_eq!(pace_mode_from(Some("thread")), PaceMode::Thread);
        assert_eq!(pace_mode_from(Some("vblank")), PaceMode::Vblank);
        assert_eq!(vblanks(Duration::from_millis(50), 60), 3);
        assert_eq!(vblanks(Duration::from_millis(33), 60), 2);
        assert_eq!(vblanks(Duration::from_millis(50), 144), 4);
        assert_eq!(vblanks(Duration::from_millis(5), 60), 1);
        assert_eq!(half(100.0), Duration::from_millis(50));
        assert_eq!(half(1.0), Duration::from_millis(2));
        assert_eq!(half(10_000.0), Duration::from_millis(125));
    }

    /// The title's first upscaling (run logs): jitter -0, motion scale 1,
    /// 1280x720, near 10000, far 0.15 (inverted), no metres-per-unit (1).
    #[test]
    fn the_preparation_takes_the_upscalers_values() {
        let input = |at: usize| Input { resource: at as *const Object, description: [0; 8] };
        let inputs = Inputs {
            list: 0x30 as *const Object,
            depth: input(0x10),
            motion: input(0x20),
            jitter: [-0.0, -0.0],
            motion_scale: [1.0, 1.0],
            render: [1280, 720],
            frame_ms: 153.71,
            reset: false,
            near: 10000.0,
            far: 0.15,
            fov: 0.58,
            meters: 0.0,
        };
        let depth = FfxResource { resource: 0x10 as *mut c_void, description: [2, 28, 1280, 720, 1, 1, 0, 4], state: STATE_COMPUTE_READ };
        let motion = FfxResource { resource: 0x20 as *mut c_void, description: [2, 18, 1280, 720, 1, 1, 0, 0], state: STATE_COMPUTE_READ };
        let p = prepare_desc(7, 0x40 as *mut c_void, depth, motion, &inputs);
        assert_eq!(p.header.kind, PREPARE_V2);
        assert_eq!(p.frame_id, 7);
        assert_eq!(p.render, [1280, 720]);
        assert_eq!(p.motion_scale, [1.0, 1.0]);
        assert_eq!(p.jitter[0].to_bits(), 0x8000_0000);
        assert!(!p.reset);
        assert_eq!((p.near, p.far), (10000.0, 0.15));
        assert_eq!(p.meters, 1.0);
        assert_eq!(p.depth.resource, depth.resource);
        assert_eq!(p.motion.description[1], FFX_R16G16_FLOAT);
    }

    /// Without the DLL in the folder (or without a folder): no API, so no
    /// copy and no plan: every present runs as before.
    #[test]
    fn without_the_dll_presents_run_as_before() {
        let device = 0x1 as *mut c_void;
        assert!(open(None, device).is_none());
        let dir = tempfile::tempdir().unwrap();
        let why = load(dir.path(), device).err().unwrap();
        assert!(why.contains(DLL) && why.contains(LOADER), "{why}");
        assert!(open(Some(dir.path()), device).is_none());
        // A file of that name that is no DLL does not load either.
        std::fs::write(dir.path().join(DLL), b"not a dll").unwrap();
        let why = load(dir.path(), device).err().unwrap();
        assert!(why.contains("did not load"), "{why}");
        // The switch unset (as in tests): nothing is loaded or asked.
        if !wanted() {
            let input = Input { resource: 0x1 as *const Object, description: [0; 8] };
            let inputs = Inputs {
                list: 0x1 as *const Object,
                depth: input,
                motion: input,
                jitter: [0.0; 2],
                motion_scale: [1.0; 2],
                render: [1, 1],
                frame_ms: 0.0,
                reset: false,
                near: 0.0,
                far: 0.0,
                fov: 0.0,
                meters: 0.0,
            };
            assert!(!upscale(&inputs));
            submitted(1);
            assert!(API.get().is_none(), "off: the DLL is not even looked for");
        }
    }
}
