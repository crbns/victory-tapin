//! `VICTORY_DEPTH_TRACE=1` (off by default; unset, nothing is noted and
//! nothing costs more than one `OnceLock` read per depth texture made and
//! released): who keeps depth textures alive whose title address another
//! live depth texture shares.
//!
//! Run 20261128-033706 ended with 262 depth textures (223 of them sharing a
//! title address with another) and 235 depth twins; since the start 263
//! depth textures were made and 1 freed, 233 twins made and none freed.
//! Either the title keeps its resource objects, or something of ours keeps
//! released ones (or their host copies) alive. This says which, once per
//! object:
//! - `depth trace: made` when a depth texture is made at an address where a
//!   live one is (with the count there);
//! - `depth trace: released by the title` when the title's last reference
//!   to such a texture goes (`Drop for Resource`), with what holds its host
//!   copy at that moment: the `Arc` count of the host copy and of the twin
//!   (lists and replaced copies hold those), the COM count of each host
//!   object (ours alone hold them: the copy itself, slots, lists' keeps,
//!   the retire queue), and the slots of the largest view heap that keep it;
//! - `depth trace: host object freed` when such an object then goes, with
//!   the milliseconds after the title's release (expected: within seconds,
//!   the retire queue's lag);
//! - `depth trace: still alive` once, 30 s after the release, for an object
//!   that has not gone, with the slots that keep it then;
//! - `depth trace: kept by the title` once per live shared depth texture
//!   not asked for in 3,000 frames, with the title object's reference count
//!   (ours add none that last: `resource::Held` is dropped after one copy)
//!   and its host copy's counts.
//!
//! And every 30 s one `depth trace (VICTORY_DEPTH_TRACE)` summary line.
//! Each kind of line is printed at most [`LINES`] times; the counts go on.

use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// Lines of each kind at most.
const LINES: u64 = 256;
/// An object of a released texture still there after this is said once.
const STILL_MS: u64 = 30_000;

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_DEPTH_TRACE").is_some_and(|v| v == "1"))
}

#[derive(Default)]
struct State {
    /// Live depth title textures by title address.
    at: BTreeMap<u64, Vec<usize>>,
    /// Of those, the ones that shared their address with another at some
    /// point, and whether "kept by the title" was said of each.
    shared: HashMap<usize, bool>,
    /// Host objects of released shared depth textures still alive: by the
    /// object's address, the title address, what it is, when the title
    /// released it (ms), whether "still alive" was said.
    watched: HashMap<usize, (u64, &'static str, u64, bool)>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with<T>(f: impl FnOnce(&mut State) -> T) -> T {
    f(STATE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(State::default))
}

/// Counts since the start: shared depth textures made; released by the
/// title; host objects of those freed afterwards, and their summed ms;
/// still alive after [`STILL_MS`]; released while a slot kept the host copy;
/// released while the host copy's `Arc` had other owners.
static COUNTS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
const MADE: usize = 0;
const RELEASED: usize = 1;
const FREED: usize = 2;
const FREED_MS: usize = 3;
const STILL: usize = 4;
const IN_SLOTS: usize = 5;
const SHARED_ARC: usize = 6;

/// Lines said, per kind.
static SAID: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn say(kind: usize) -> bool {
    SAID[kind].fetch_add(1, Relaxed) < LINES
}

/// A depth title texture `this` was made at title address `address`.
pub(crate) fn made(this: usize, address: u64, shape: (u64, u32, u32, u32)) {
    let others = with(|s| {
        let here = s.at.entry(address).or_default();
        here.push(this);
        let n = here.len();
        if n > 1 {
            let all = here.clone();
            for t in all {
                s.shared.entry(t).or_insert(false);
            }
        }
        n - 1
    });
    if others > 0 {
        COUNTS[MADE].fetch_add(1, Relaxed);
        if say(0) {
            tracing::info!(
                texture = format_args!("{this:#x}"),
                address = format_args!("{address:#x}"),
                width = shape.0,
                height = shape.1,
                layers = shape.2,
                format = shape.3,
                "depth trace: made where {others} live depth texture(s) already are (VICTORY_DEPTH_TRACE)"
            );
        }
    }
}

/// The slots of the largest view heap that keep host object `raw`.
fn slots(raw: usize) -> (Vec<u32>, usize) {
    crate::descriptor::with_view_heap(|h| h.slots_keeping(raw, 8)).unwrap_or_default()
}

/// The title released depth texture `this` (at `address`); `host` is its
/// host copy and twin, if made, still held by the texture.
pub(crate) fn released(
    this: usize,
    address: u64,
    host: Option<(&std::sync::Arc<crate::resource::HostTexture>, Option<&std::sync::Arc<crate::resource::Twin>>)>,
) {
    let was_shared = with(|s| {
        if let Some(here) = s.at.get_mut(&address) {
            here.retain(|&t| t != this);
            if here.is_empty() {
                s.at.remove(&address);
            }
        }
        s.shared.remove(&this).is_some()
    });
    if !was_shared {
        return;
    }
    COUNTS[RELEASED].fetch_add(1, Relaxed);
    let now = crate::host::now_ms();
    let mut objects: Vec<(&'static str, ID3D12Resource, usize)> = Vec::new();
    let (mut arc, mut twin_arc) = (0usize, 0usize);
    if let Some((h, twin)) = host {
        arc = std::sync::Arc::strong_count(h);
        objects.push(("host copy", h.texture.clone(), std::sync::Arc::strong_count(h)));
        if let Some(t) = twin {
            twin_arc = std::sync::Arc::strong_count(t);
            objects.push(("twin", t.colour.texture.clone(), std::sync::Arc::strong_count(&t.colour)));
            if let Some(p) = &t.plane {
                objects.push(("twin of the depth plane", p.texture.clone(), std::sync::Arc::strong_count(p)));
            }
            if let Some(b) = &t.through {
                objects.push(("twin's buffer", b.clone(), 1));
            }
        }
    }
    if arc > 1 || twin_arc > 1 {
        COUNTS[SHARED_ARC].fetch_add(1, Relaxed);
    }
    let mut parts = Vec::new();
    let mut any_slot = false;
    for (what, object, owners) in &objects {
        let raw = object.as_raw() as usize;
        // (Less the clone just taken.)
        let com = crate::host::references(object).saturating_sub(1);
        let (kept, n) = slots(raw);
        any_slot |= n > 0;
        parts.push(format!("{what} {raw:#x}: {owners} Arc owner(s), {com} COM reference(s), kept by {n} slot(s) {kept:?}"));
        watch(object, raw, address, what, now);
    }
    if any_slot {
        COUNTS[IN_SLOTS].fetch_add(1, Relaxed);
    }
    if say(1) {
        tracing::info!(
            texture = format_args!("{this:#x}"),
            address = format_args!("{address:#x}"),
            "depth trace: released by the title (its last reference went); {} (the copy holds one COM reference of its own and \
             goes to the retire queue now; more Arc owners are lists or replaced copies, more COM references slots, lists' keeps \
             or the retire queue)",
            if parts.is_empty() { "no host copy".to_string() } else { parts.join("; ") }
        );
    }
}

/// Notes host object `object` and says when it goes ([`Watch`]).
fn watch(object: &ID3D12Resource, raw: usize, address: u64, what: &'static str, now: u64) {
    const KEY: GUID = GUID::from_u128(0x3c1d_7a52_9e04_4f6b_8d21_5b0e_6a4f_d917);
    with(|s| s.watched.insert(raw, (address, what, now, false)));
    let made = Box::into_raw(Box::new(Watch { methods: &METHODS.0, references: AtomicU32::new(1), raw }));
    // SAFETY: a COM object of ours with one reference, which this takes and
    // drops at the end; the resource takes its own.
    unsafe {
        let object_ref = IUnknown::from_raw(made.cast());
        if object.SetPrivateDataInterface(&KEY, &object_ref).is_err() {
            with(|s| s.watched.remove(&raw));
        }
    }
}

/// Once a second (`crate::pool::room`): host objects still alive
/// [`STILL_MS`] after the title released their texture, live shared depth
/// textures the title keeps, and the summary line every 30 s.
pub(crate) fn tick() {
    if !on() {
        return;
    }
    let now = crate::host::now_ms();
    // Still alive: said once each, with the slots that keep them. (Compared
    // by address: no reference is taken on an object that may be going.)
    let late: Vec<(usize, u64, &'static str, u64)> = with(|s| {
        s.watched
            .iter_mut()
            .filter(|(_, w)| !w.3 && now >= w.2 + STILL_MS)
            .map(|(&raw, w)| {
                w.3 = true;
                (raw, w.0, w.1, w.2)
            })
            .collect()
    });
    for (raw, address, what, at) in late {
        COUNTS[STILL].fetch_add(1, Relaxed);
        let (kept, n) = slots(raw);
        if say(2) {
            tracing::warn!(
                object = format_args!("{raw:#x}"),
                address = format_args!("{address:#x}"),
                "depth trace: still alive {:.1} s after the title released its texture: the {what}, kept by {n} slot(s) {kept:?} \
                 (no slot: a list not reset, a replaced copy or the retire queue holds it)",
                (now - at) as f64 / 1000.0
            );
        }
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);
    if now < NEXT.load(Relaxed) {
        return;
    }
    NEXT.store(now + 30_000, Relaxed);
    // Kept by the title: shared, alive, idle 3,000 frames. Under the lock:
    // a texture leaves `shared` at the start of its `Drop` ([`released`]).
    let mut lines = Vec::new();
    let (live, sharing_addresses) = with(|s| {
        for (&t, said) in s.shared.iter_mut() {
            if *said || lines.len() >= 16 {
                continue;
            }
            if let Some(h) = crate::resource::depth_holders(t)
                && h.idle
            {
                *said = true;
                lines.push((t, h));
            }
        }
        (s.shared.len(), s.at.values().filter(|v| v.len() > 1).count())
    });
    for (t, h) in lines {
        if say(3) {
            tracing::info!(
                texture = format_args!("{t:#x}"),
                address = format_args!("{:#x}", h.address),
                "depth trace: kept by the title: not asked for in 3,000 frames, title references {} (1: the title's alone), host \
                 copy {} Arc owner(s) and {} COM reference(s), twin {} Arc owner(s), kept by {} slot(s)",
                h.title_refs,
                h.arc,
                h.com,
                h.twin_arc,
                slots(h.raw).1
            );
        }
    }
    let c = |i: usize| COUNTS[i].load(Relaxed);
    let watched = with(|s| s.watched.len());
    tracing::info!(
        "depth trace (VICTORY_DEPTH_TRACE), since the start: depth textures made where another lives {}; shared ones alive \
         now {live} at {sharing_addresses} addresses shared now; released by the title {} (with the host copy's Arc shared {}, \
         kept by a slot {}); their host objects freed after {} ({:.1} s after the release on average), still alive past 30 s \
         {}, watched now {watched}",
        c(MADE),
        c(RELEASED),
        c(SHARED_ARC),
        c(IN_SLOTS),
        c(FREED),
        if c(FREED) > 0 { c(FREED_MS) as f64 / c(FREED) as f64 / 1000.0 } else { 0.0 },
        c(STILL),
    );
}

/// What holds a live depth texture (`crate::resource::depth_holders`).
pub(crate) struct Holders {
    pub(crate) address: u64,
    pub(crate) idle: bool,
    pub(crate) title_refs: u32,
    pub(crate) raw: usize,
    pub(crate) arc: usize,
    pub(crate) com: u32,
    pub(crate) twin_arc: usize,
}

/// The object attached to a watched host object: released when the host
/// object goes.
#[repr(C)]
struct Watch {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    raw: usize,
}

struct Methods([*const (); 3]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}

static METHODS: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    // SAFETY: COM's arguments.
    unsafe {
        if out.is_null() {
            return HRESULT(0x8000_4003_u32 as i32);
        }
        if iid.as_ref().is_some_and(|iid| *iid == IUnknown::IID) {
            add_ref(this);
            *out = this;
            return HRESULT(0);
        }
        *out = std::ptr::null_mut();
    }
    HRESULT(0x8000_4002_u32 as i32)
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: one of ours, alive while a reference to it is.
    unsafe { (*this.cast::<Watch>()).references.fetch_add(1, Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Watch>()).references.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Watch>());
            if let Some((address, what, at, _)) = with(|s| s.watched.remove(&gone.raw)) {
                let ms = crate::host::now_ms().saturating_sub(at);
                COUNTS[FREED].fetch_add(1, Relaxed);
                COUNTS[FREED_MS].fetch_add(ms, Relaxed);
                if ms >= STILL_MS && say(2) {
                    tracing::info!(
                        object = format_args!("{:#x}", gone.raw),
                        address = format_args!("{address:#x}"),
                        "depth trace: host object freed {:.1} s after the title released its texture: the {what}",
                        ms as f64 / 1000.0
                    );
                }
            }
        }
        left
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A texture shares once a second one is made at its address; released,
    /// it leaves the books; a host object watched is forgotten when it goes.
    #[test]
    fn shared_depth_textures_are_noted_and_their_objects_watched() {
        made(0x10, 0x9000, (4, 4, 1, 55));
        assert!(with(|s| !s.shared.contains_key(&0x10)));
        made(0x20, 0x9000, (8, 8, 1, 55));
        assert!(with(|s| s.shared.contains_key(&0x10) && s.shared.contains_key(&0x20)));
        released(0x10, 0x9000, None);
        assert!(with(|s| !s.shared.contains_key(&0x10) && s.at[&0x9000] == vec![0x20]));
        released(0x20, 0x9000, None);
        assert!(with(|s| !s.at.contains_key(&0x9000)));
        let Some(host) = crate::host::host() else { return };
        let (buffer, _) = host.upload_buffer(256).unwrap();
        let raw = buffer.as_raw() as usize;
        watch(&buffer, raw, 0x9000, "host copy", 0);
        assert!(with(|s| s.watched.contains_key(&raw)));
        drop(buffer);
        assert!(with(|s| !s.watched.contains_key(&raw)));
    }
}
