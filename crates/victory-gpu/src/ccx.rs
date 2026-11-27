//! Which processors our threads and the title's run on, by last-level cache
//! (`VICTORY_CCX_PLACE`). On a processor whose cores share their L3 in small
//! groups (a Zen 2 such as the Ryzen 9 3900X: four groups, a CCX each, of
//! three cores and six logical processors, 16 MB of L3 apiece; any hop from
//! one group to another goes through the IO die) nothing placed our threads:
//! the submitting thread, the helpers it waits for and the title's workers
//! went wherever the scheduler had room, and a handoff between two of them
//! could cross groups many times a frame.
//!
//! Our threads are placed with CPU sets (`SetThreadSelectedCpuSets`): a
//! preference the scheduler keeps while one of the set is there to run on.
//! The title's threads get the rest as the process's default set
//! (`SetProcessDefaultCpuSets`), and the masks the title gives its threads
//! (`SetThreadGroupAffinity`, wrapped in `victory-hle`'s kernel module) are
//! moved onto the title's processors: a hard affinity outside a thread's
//! CPU sets wins over them.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::System::SystemInformation::GROUP_AFFINITY;

/// One logical processor of group 0, as `GetSystemCpuSetInformation` tells:
/// its CPU set's id, its index, and which core and last-level cache it is
/// part of (values shared by the processors of one core, of one cache).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Lp {
    id: u32,
    index: u8,
    core: u8,
    llc: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Off,
    Log,
    Ccx,
    Ccd,
}

/// `VICTORY_CCX_PLACE`: not given (or `0`): nothing placed, nothing wrapped,
/// as before. `log`: the layout is logged once, every thread's placement
/// once (at 20, 60 and 180 s, each thread the first time it is seen: name,
/// start, priority, ideal processor, CPU sets, affinity), the title's
/// submitting threads and every affinity the title sets; nothing is changed.
/// `1`, by L3 group: the group of the frame's chain (`VICTORY_CCX_CHAIN=<n>`,
/// the n-th group, 0 if not given) runs the submitting thread on one core of
/// its own (the group's second: the first takes more of the system's
/// interrupts) and the helpers it waits for (relay, late wait, aside, heap
/// sync, send on all of the group; land, wide and the heaps' records, which
/// work hard or spin, off the submitting thread's core); the next group runs
/// the threads that work beside the chain (lists translated, views, under)
/// and the title's submitting thread; the title and the rest of ours run on
/// the other groups. `2`, by half: the layer's threads on the half of the
/// groups that holds the chain's group (a 3900X's CCD), the submitting
/// thread on its core as with `1` and the others anywhere in that half but
/// on it; the title on the other half. With fewer than three L3 groups or
/// twelve logical processors `1` and `2` place nothing (and say so).
fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| mode_of(std::env::var("VICTORY_CCX_PLACE").ok().as_deref()))
}

fn mode_of(value: Option<&str>) -> Mode {
    match value.map(str::trim) {
        None | Some("" | "0" | "off") => Mode::Off,
        Some("log") => Mode::Log,
        Some("1") => Mode::Ccx,
        Some("2") => Mode::Ccd,
        Some(_) => Mode::Off,
    }
}

/// Whether the title's affinity calls are to be wrapped (`log`, `1`, `2`).
pub fn wraps_title_affinity() -> bool {
    mode() != Mode::Off
}

/// What a thread of ours is to the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    /// The submitting thread.
    Submit,
    /// Helpers it waits for, which mostly wait themselves.
    Chain,
    /// Helpers it waits for that work hard or spin: never on its core.
    ChainHot,
    /// Threads that work beside the chain, and the title's submitting thread.
    Beside,
}

fn role_of(what: &str) -> Option<Role> {
    Some(match what {
        "victory-submit" => Role::Submit,
        "victory-relay" | "victory-late-wait" | "victory-aside" | "victory-heap-sync" | "victory-send" => Role::Chain,
        "victory-land" | "victory-wide" | "victory-records" => Role::ChainHot,
        "victory-list" | "victory-views" | "victory-under" => Role::Beside,
        _ => return None,
    })
}

/// The processors of each role, and the title's.
#[derive(Debug, PartialEq, Eq)]
struct Plan {
    submit: Vec<Lp>,
    chain: Vec<Lp>,
    chain_hot: Vec<Lp>,
    beside: Vec<Lp>,
    title: Vec<Lp>,
}

impl Plan {
    fn of(&self, role: Role) -> &[Lp] {
        match role {
            Role::Submit => &self.submit,
            Role::Chain => &self.chain,
            Role::ChainHot => &self.chain_hot,
            Role::Beside => &self.beside,
        }
    }
}

/// The processors by last-level cache, each group in core order (a core's
/// processors side by side), the groups in cache order.
fn groups(lps: &[Lp]) -> Vec<Vec<Lp>> {
    let mut lps = lps.to_vec();
    lps.sort_by_key(|l| (l.llc, l.core, l.index));
    let mut groups: Vec<Vec<Lp>> = Vec::new();
    for lp in lps {
        match groups.last_mut() {
            Some(group) if group[0].llc == lp.llc => group.push(lp),
            _ => groups.push(vec![lp]),
        }
    }
    groups
}

fn plan_of(lps: &[Lp], mode: Mode, chain: usize) -> Option<Plan> {
    let groups = groups(lps);
    let n = groups.len();
    if n < 3 || lps.len() < 12 || !matches!(mode, Mode::Ccx | Mode::Ccd) {
        return None;
    }
    let c = if chain < n { chain } else { 0 };
    let a = &groups[c];
    let mut cores: Vec<u8> = a.iter().map(|l| l.core).collect();
    cores.dedup();
    let core = *cores.get(1).unwrap_or(&cores[0]);
    let submit: Vec<Lp> = a.iter().filter(|l| l.core == core).copied().collect();
    // Without the submitting thread's core (all of `set` if that is all).
    let off_core = |set: &[Lp]| {
        let rest: Vec<Lp> = set.iter().filter(|l| l.core != core).copied().collect();
        if rest.is_empty() { set.to_vec() } else { rest }
    };
    Some(match mode {
        Mode::Ccx => {
            let b = (c + 1) % n;
            Plan {
                submit,
                chain: a.clone(),
                chain_hot: off_core(a),
                beside: groups[b].clone(),
                title: groups.iter().enumerate().filter(|(i, _)| *i != c && *i != b).flat_map(|(_, g)| g.iter().copied()).collect(),
            }
        }
        _ => {
            let half = n / 2;
            let layer = if c < half { 0..half } else { half..n };
            let ours: Vec<Lp> = groups[layer.clone()].concat();
            Plan {
                submit,
                chain: ours.clone(),
                chain_hot: off_core(&ours),
                beside: off_core(&ours),
                title: groups.iter().enumerate().filter(|(i, _)| !layer.contains(i)).flat_map(|(_, g)| g.iter().copied()).collect(),
            }
        }
    })
}

/// The title's mask moved onto `onto`: its bit `b` becomes `onto[b % n]`.
/// `onto` is in core order, so a mask of a core's two processors stays one
/// core's two, and one thread pinned per processor stays one per processor
/// as far as there are processors.
fn remap(mask: usize, onto: &[Lp]) -> usize {
    if onto.is_empty() {
        return mask;
    }
    (0..usize::BITS as usize).filter(|b| mask >> b & 1 != 0).fold(0, |out, b| out | 1usize << onto[b % onto.len()].index)
}

fn mask_of(lps: &[Lp]) -> usize {
    lps.iter().fold(0, |m, l| m | 1usize << l.index)
}

fn ids(lps: &[Lp]) -> Vec<u32> {
    lps.iter().map(|l| l.id).collect()
}

/// Processor indices as ranges: `0-1,4-5`.
fn ranges(indices: impl IntoIterator<Item = u8>) -> String {
    let mut indices: Vec<u8> = indices.into_iter().collect();
    indices.sort_unstable();
    indices.dedup();
    let mut out = String::new();
    let mut i = 0;
    while i < indices.len() {
        let mut j = i;
        while j + 1 < indices.len() && indices[j + 1] == indices[j] + 1 {
            j += 1;
        }
        if !out.is_empty() {
            out.push(',');
        }
        out += &if i == j { indices[i].to_string() } else { format!("{}-{}", indices[i], indices[j]) };
        i = j + 1;
    }
    out
}

fn lp_ranges(lps: &[Lp]) -> String {
    ranges(lps.iter().map(|l| l.index))
}

/// The system's processors of group 0.
fn topology() -> &'static [Lp] {
    static LPS: OnceLock<Vec<Lp>> = OnceLock::new();
    LPS.get_or_init(|| {
        use windows_sys::Win32::System::SystemInformation::{GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION};
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut bytes = 0u32;
        // SAFETY: a size query, then the call into a buffer of that size.
        unsafe { GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut bytes, GetCurrentProcess(), 0) };
        let mut buffer = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
        // SAFETY: as above; the buffer holds `bytes` bytes, aligned for the records.
        let ok = unsafe { GetSystemCpuSetInformation(buffer.as_mut_ptr().cast(), bytes, &mut bytes, GetCurrentProcess(), 0) };
        let mut lps = Vec::new();
        let mut at = 0usize;
        while ok != 0 && at + size_of::<SYSTEM_CPU_SET_INFORMATION>() <= bytes as usize {
            // SAFETY: a record inside the buffer; each says its own size.
            let info = unsafe { &*(buffer.as_ptr().cast::<u8>().add(at).cast::<SYSTEM_CPU_SET_INFORMATION>()) };
            if info.Size == 0 {
                break;
            }
            // SAFETY: the record's type is CpuSet (the only one there is).
            let set = unsafe { &info.Anonymous.CpuSet };
            if set.Group == 0 && set.LogicalProcessorIndex < 64 {
                lps.push(Lp { id: set.Id, index: set.LogicalProcessorIndex, core: set.CoreIndex, llc: set.LastLevelCacheIndex });
            }
            at += info.Size as usize;
        }
        lps
    })
}

/// `VICTORY_CCX_CHAIN=<n>`: which L3 group the frame's chain runs on.
fn chain_group() -> usize {
    std::env::var("VICTORY_CCX_CHAIN").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0)
}

fn plan() -> Option<&'static Plan> {
    static PLAN: OnceLock<Option<Plan>> = OnceLock::new();
    PLAN.get_or_init(|| plan_of(topology(), mode(), chain_group())).as_ref()
}

/// How many of the chain's hard-working helpers are worth keeping under a
/// plan: as many as they have processors.
pub(crate) fn chain_threads() -> Option<usize> {
    plan().map(|p| p.chain_hot.len())
}

/// Places the calling thread of ours, `what` by its name, if a plan has a
/// place for it: whether it did.
pub(crate) fn place(what: &str) -> bool {
    let (Some(plan), Some(role)) = (plan(), role_of(what)) else {
        return false;
    };
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadSelectedCpuSets};
    let lps = plan.of(role);
    let ids = ids(lps);
    // SAFETY: our own thread and a list of the system's own set ids.
    let ok = unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), ids.len() as u32) } != 0;
    if ok {
        tracing::info!(what, ?role, lps = lp_ranges(lps), "VICTORY_CCX_PLACE: the thread is placed");
    } else {
        tracing::warn!(what, error = %std::io::Error::last_os_error(), "VICTORY_CCX_PLACE: the thread could not be placed");
    }
    true
}

/// The title's threads that submit to a queue that draws.
static TITLE_SUBMITS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// What the title asked for each of its threads (thread id: group, mask
/// asked, mask given), under a plan: what it reads back.
fn asked() -> std::sync::MutexGuard<'static, HashMap<u32, (u16, usize, usize)>> {
    static ASKED: OnceLock<Mutex<HashMap<u32, (u16, usize, usize)>>> = OnceLock::new();
    ASKED.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// What the title asked for (group, mask) by `entry`, if the thread's real
/// affinity (`group`, `mask`) is still what it was given for it: else the
/// id is another thread's now (ids come back once a thread has ended), and
/// the real affinity is what it reads.
fn asked_for(entry: Option<(u16, usize, usize)>, group: u16, mask: usize) -> Option<(u16, usize)> {
    entry.filter(|&(g, _, given)| g == group && given == mask).map(|(g, asked, _)| (g, asked))
}

/// The title's thread that called `ExecuteCommandLists` on a queue that
/// draws: placed beside the chain under a plan (once per thread), logged with
/// `log`.
pub(crate) fn title_submits() {
    if mode() == Mode::Off {
        return;
    }
    thread_local!(static SEEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
    if SEEN.get() {
        return;
    }
    SEEN.set(true);
    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetCurrentThreadId, SetThreadGroupAffinity, SetThreadSelectedCpuSets};
    // SAFETY: a plain query.
    let thread = unsafe { GetCurrentThreadId() };
    let count = {
        let mut submits = TITLE_SUBMITS.lock().unwrap_or_else(|e| e.into_inner());
        submits.push(thread);
        submits.len()
    };
    let Some(plan) = plan() else {
        if count <= 8 {
            tracing::info!(thread, "VICTORY_CCX_PLACE: a title thread submits to a queue that draws");
        }
        return;
    };
    let ids = ids(&plan.beside);
    // SAFETY: this thread and a list of the system's own set ids.
    let placed = unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), ids.len() as u32) } != 0;
    // A mask the title gave it would keep it off those (one it gave this
    // thread: still what it was given, not that of an earlier thread of the
    // same id).
    let mut now = GROUP_AFFINITY { Mask: 0, Group: 0, Reserved: [0; 3] };
    // SAFETY: this thread and an out value.
    let read = unsafe { windows_sys::Win32::System::Threading::GetThreadGroupAffinity(GetCurrentThread(), &mut now) } != 0;
    let pinned = read && asked_for(asked().get(&thread).copied(), now.Group, now.Mask).is_some();
    if pinned {
        let given = GROUP_AFFINITY { Mask: mask_of(&plan.beside), Group: 0, Reserved: [0; 3] };
        // SAFETY: this thread; `given` outlives the call.
        if unsafe { SetThreadGroupAffinity(GetCurrentThread(), &given, std::ptr::null_mut()) } != 0
            && let Some(entry) = asked().get_mut(&thread)
        {
            // What it reads back stays what it asked for.
            entry.2 = given.Mask;
        }
    }
    if count <= 8 {
        tracing::info!(thread, placed, pinned, lps = lp_ranges(&plan.beside), "VICTORY_CCX_PLACE: the title's submitting thread is placed beside the chain");
    }
}

/// The mask a title thread gets for the one it asked for (group 0 only).
fn given_for(thread: u32, group: u16, mask: usize) -> usize {
    match plan() {
        Some(plan) if group == 0 && mask != 0 => {
            if TITLE_SUBMITS.lock().unwrap_or_else(|e| e.into_inner()).contains(&thread) {
                mask_of(&plan.beside)
            } else {
                remap(mask, &plan.title)
            }
        }
        _ => mask,
    }
}

/// Logs one affinity call of the title's, once per thread and mask.
fn log_affinity(api: &'static str, thread: u32, group: u16, asked: usize, given: usize, ok: bool) {
    static SEEN: OnceLock<Mutex<HashSet<(u32, u16, usize)>>> = OnceLock::new();
    let mut seen = SEEN.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if seen.len() >= 512 || !seen.insert((thread, group, asked)) {
        return;
    }
    // SAFETY: a plain query.
    let from = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
    tracing::info!(
        api,
        thread,
        from,
        group,
        asked = format!("{asked:#x}"),
        given = format!("{given:#x}"),
        ok,
        "VICTORY_CCX_PLACE: the title sets a thread's affinity"
    );
}

/// The title's `SetThreadGroupAffinity` (with `VICTORY_CCX_PLACE`): logged,
/// and under a plan moved onto the title's processors; `previous` says what
/// the title asked for before, where it asked.
///
/// # Safety
/// The title's arguments, as the API takes them.
pub unsafe fn title_set_group_affinity(thread: *mut std::ffi::c_void, wanted: *const GROUP_AFFINITY, previous: *mut GROUP_AFFINITY) -> i32 {
    use windows_sys::Win32::System::Threading::{GetThreadId, SetThreadGroupAffinity};
    if wanted.is_null() {
        // SAFETY: the title's arguments, passed on.
        return unsafe { SetThreadGroupAffinity(thread, wanted, previous) };
    }
    // SAFETY: the title passes a valid affinity.
    let wanted = unsafe { *wanted };
    // SAFETY: the title's handle.
    let id = unsafe { GetThreadId(thread) };
    let given = GROUP_AFFINITY { Mask: given_for(id, wanted.Group, wanted.Mask), ..wanted };
    // SAFETY: the title's handle and out pointer; `given` outlives the call.
    let ok = unsafe { SetThreadGroupAffinity(thread, &given, previous) };
    if ok != 0 && plan().is_some() {
        let before = asked().insert(id, (wanted.Group, wanted.Mask, given.Mask));
        if !previous.is_null() {
            // SAFETY: the title's out pointer, written by the call above.
            let real = unsafe { *previous };
            if let Some((group, mask)) = asked_for(before, real.Group, real.Mask) {
                // SAFETY: as above.
                unsafe { *previous = GROUP_AFFINITY { Mask: mask, Group: group, Reserved: [0; 3] } };
            }
        }
    }
    log_affinity("SetThreadGroupAffinity", id, wanted.Group, wanted.Mask, given.Mask, ok != 0);
    ok
}

/// The title's `GetThreadGroupAffinity`: under a plan, what it asked for.
///
/// # Safety
/// The title's arguments, as the API takes them.
pub unsafe fn title_get_group_affinity(thread: *mut std::ffi::c_void, out: *mut GROUP_AFFINITY) -> i32 {
    use windows_sys::Win32::System::Threading::{GetThreadGroupAffinity, GetThreadId};
    // SAFETY: the title's arguments, passed on.
    let ok = unsafe { GetThreadGroupAffinity(thread, out) };
    if ok != 0 && !out.is_null() && plan().is_some() {
        // SAFETY: the title's handle.
        let id = unsafe { GetThreadId(thread) };
        // SAFETY: the title's out pointer, written by the call above.
        let real = unsafe { *out };
        if let Some((group, mask)) = asked_for(asked().get(&id).copied(), real.Group, real.Mask) {
            // SAFETY: as above.
            unsafe { *out = GROUP_AFFINITY { Mask: mask, Group: group, Reserved: [0; 3] } };
        }
    }
    ok
}

/// The title's `SetThreadAffinityMask`, as [`title_set_group_affinity`].
///
/// # Safety
/// The title's arguments, as the API takes them.
pub unsafe fn title_set_affinity_mask(thread: *mut std::ffi::c_void, mask: usize) -> usize {
    use windows_sys::Win32::System::Threading::{GetThreadId, SetThreadAffinityMask};
    // SAFETY: the title's handle.
    let id = unsafe { GetThreadId(thread) };
    let given = given_for(id, 0, mask);
    // SAFETY: the title's handle.
    let mut before = unsafe { SetThreadAffinityMask(thread, given) };
    if before != 0
        && plan().is_some()
        && let Some((0, mask)) = asked_for(asked().insert(id, (0, mask, given)), 0, before)
    {
        before = mask;
    }
    log_affinity("SetThreadAffinityMask", id, 0, mask, given, before != 0);
    before
}

/// With `VICTORY_CCX_PLACE`, once, before the title's first thread: logs
/// the layout; under a plan gives the process its default set (the title's
/// processors); starts the thread that logs every thread's placement.
/// `title` tells where the title's image is, for thread starts.
pub fn start(title: fn() -> Option<usize>) {
    let mode = mode();
    if mode == Mode::Off {
        return;
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let lps = topology();
        let groups = groups(lps);
        let layout: Vec<String> = groups
            .iter()
            .map(|g| {
                let mut cores: Vec<u8> = g.iter().map(|l| l.core).collect();
                cores.dedup();
                format!("[{} ({} cores)]", lp_ranges(g), cores.len())
            })
            .collect();
        tracing::info!(
            ?mode,
            processors = lps.len(),
            l3_groups = groups.len(),
            layout = layout.join(" "),
            "VICTORY_CCX_PLACE: the processors by last-level cache"
        );
        match plan() {
            Some(plan) => {
                use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessDefaultCpuSets};
                let ids = ids(&plan.title);
                // SAFETY: our own process and a list of the system's own set ids.
                let ok = unsafe { SetProcessDefaultCpuSets(GetCurrentProcess(), ids.as_ptr(), ids.len() as u32) } != 0;
                tracing::info!(
                    submit = lp_ranges(&plan.submit),
                    chain = lp_ranges(&plan.chain),
                    chain_hot = lp_ranges(&plan.chain_hot),
                    beside = lp_ranges(&plan.beside),
                    title = lp_ranges(&plan.title),
                    process_default = ok,
                    "VICTORY_CCX_PLACE: the plan"
                );
                if !ok {
                    tracing::warn!(error = %std::io::Error::last_os_error(), "VICTORY_CCX_PLACE: the process's default set was refused");
                }
            }
            None if mode != Mode::Log => {
                tracing::warn!(
                    processors = lps.len(),
                    l3_groups = groups.len(),
                    "VICTORY_CCX_PLACE: fewer than 3 L3 groups or 12 processors: nothing is placed"
                );
            }
            None => {}
        }
        let _ = std::thread::Builder::new().name("victory-ccx-look".into()).spawn(move || {
            let mut seen = HashSet::new();
            let mut slept = 0;
            for at in [20u64, 60, 180] {
                std::thread::sleep(std::time::Duration::from_secs(at - slept));
                slept = at;
                look(&mut seen, title(), at);
            }
        });
    });
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQueryInformationThread(
        thread: *mut std::ffi::c_void,
        class: i32,
        out: *mut std::ffi::c_void,
        len: u32,
        returned: *mut u32,
    ) -> i32;
}

/// Where a thread starts: a module of the host's and the offset in it, the
/// title's image (`title+`, by its base) or the address.
fn where_is(address: usize, title: Option<usize>) -> String {
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW, GetModuleHandleExW,
    };
    let mut module = std::ptr::null_mut();
    // SAFETY: an address looked up, not read; no reference taken.
    let found = unsafe {
        GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, address as *const u16, &mut module)
    } != 0;
    if found {
        let mut name = [0u16; 260];
        // SAFETY: a loaded module and a buffer of that size.
        let n = unsafe { GetModuleFileNameW(module, name.as_mut_ptr(), name.len() as u32) } as usize;
        let path = String::from_utf16_lossy(&name[..n.min(name.len())]);
        let file = path.rsplit(['\\', '/']).next().unwrap_or(&path).to_owned();
        return format!("{file}+{:#x}", address - module as usize);
    }
    match title {
        Some(base) if address >= base && address - base < 1 << 30 => format!("title+{:#x}", address - base),
        _ => format!("{address:#x}"),
    }
}

/// Logs each thread of the process not logged before: its name, start,
/// priority, ideal processor, CPU sets and affinity.
fn look(seen: &mut HashSet<u32>, title: Option<usize>, at: u64) {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE, LocalFree};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next};
    use windows_sys::Win32::System::Kernel::PROCESSOR_NUMBER;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, GetProcessDefaultCpuSets, GetThreadDescription, GetThreadGroupAffinity,
        GetThreadIdealProcessorEx, GetThreadPriority, GetThreadSelectedCpuSets, OpenThread, THREAD_QUERY_INFORMATION,
        THREAD_QUERY_LIMITED_INFORMATION,
    };
    let by_id: HashMap<u32, u8> = topology().iter().map(|l| (l.id, l.index)).collect();
    let sets_of = |ids: &[u32]| ranges(ids.iter().filter_map(|id| by_id.get(id).copied()));
    if seen.is_empty() {
        let mut ids = [0u32; 64];
        let mut n = 0u32;
        // SAFETY: our own process and a buffer of that many ids.
        let ok = unsafe { GetProcessDefaultCpuSets(GetCurrentProcess(), ids.as_mut_ptr(), ids.len() as u32, &mut n) } != 0;
        let sets = if ok && n == 0 { "all".to_owned() } else { sets_of(&ids[..(n as usize).min(ids.len())]) };
        tracing::info!(at, sets, "VICTORY_CCX_PLACE: the process's default set");
    }
    // SAFETY: a snapshot of the system's threads, closed below.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
        return;
    }
    // SAFETY: a plain query.
    let process = unsafe { GetCurrentProcessId() };
    let submits = TITLE_SUBMITS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut entry = THREADENTRY32 { dwSize: size_of::<THREADENTRY32>() as u32, ..Default::default() };
    let mut new = 0usize;
    // SAFETY: the snapshot above and an entry that says its size.
    let mut more = unsafe { Thread32First(snapshot, &mut entry) } != 0;
    while more {
        let thread = entry.th32ThreadID;
        if entry.th32OwnerProcessID == process && seen.insert(thread) {
            // SAFETY: a thread of this process, closed below.
            let handle = unsafe { OpenThread(THREAD_QUERY_INFORMATION | THREAD_QUERY_LIMITED_INFORMATION, 0, thread) };
            if !handle.is_null() {
                let mut text = std::ptr::null_mut();
                // SAFETY: the handle above; the text is freed below.
                let name = if unsafe { GetThreadDescription(handle, &mut text) } >= 0 && !text.is_null() {
                    // SAFETY: a NUL-terminated string from the system.
                    let len = (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count();
                    // SAFETY: as above, `len` units.
                    let name = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
                    // SAFETY: the system's allocation, freed once.
                    unsafe { LocalFree(text.cast()) };
                    name
                } else {
                    String::new()
                };
                let mut start = 0usize;
                // SAFETY: the handle above; ThreadQuerySetWin32StartAddress (9) writes a pointer.
                unsafe { NtQueryInformationThread(handle, 9, (&raw mut start).cast(), size_of::<usize>() as u32, std::ptr::null_mut()) };
                // SAFETY: the handle above.
                let priority = unsafe { GetThreadPriority(handle) };
                let mut ideal = PROCESSOR_NUMBER { Group: 0, Number: 0, Reserved: 0 };
                // SAFETY: the handle above and an out value.
                let ideal_ok = unsafe { GetThreadIdealProcessorEx(handle, &mut ideal) } != 0;
                let mut ids = [0u32; 64];
                let mut n = 0u32;
                // SAFETY: the handle above and a buffer of that many ids.
                let sets_ok = unsafe { GetThreadSelectedCpuSets(handle, ids.as_mut_ptr(), ids.len() as u32, &mut n) } != 0;
                let sets = if !sets_ok { "?".to_owned() } else if n == 0 { "process default".to_owned() } else { sets_of(&ids[..(n as usize).min(ids.len())]) };
                let mut affinity = GROUP_AFFINITY { Mask: 0, Group: 0, Reserved: [0; 3] };
                // SAFETY: the handle above and an out value.
                let affinity_ok = unsafe { GetThreadGroupAffinity(handle, &mut affinity) } != 0;
                tracing::info!(
                    at,
                    thread,
                    name,
                    start = where_is(start, title),
                    title_submits = submits.contains(&thread),
                    priority,
                    ideal = if ideal_ok { format!("{}:{}", ideal.Group, ideal.Number) } else { "?".to_owned() },
                    sets,
                    affinity = if affinity_ok { format!("{}:{:#x}", affinity.Group, affinity.Mask) } else { "?".to_owned() },
                    "VICTORY_CCX_PLACE: a thread"
                );
                new += 1;
                // SAFETY: the handle above, closed once.
                unsafe { CloseHandle(handle) };
            }
        }
        // SAFETY: as for the first entry.
        more = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
    }
    // SAFETY: the snapshot above, closed once.
    unsafe { CloseHandle(snapshot) };
    tracing::info!(at, new, seen = seen.len(), "VICTORY_CCX_PLACE: threads logged");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Ryzen 9 3900X as Windows numbers it: 24 processors, a core's two
    /// side by side, four L3 groups of six.
    fn ryzen_3900x() -> Vec<Lp> {
        (0..24u8).map(|i| Lp { id: 256 + u32::from(i), index: i, core: i / 2 * 2, llc: i / 6 * 6 }).collect()
    }

    /// Six cores, twelve processors, one L3.
    fn six_cores() -> Vec<Lp> {
        (0..12u8).map(|i| Lp { id: 256 + u32::from(i), index: i, core: i / 2 * 2, llc: 0 }).collect()
    }

    fn indices(lps: &[Lp]) -> Vec<u8> {
        lps.iter().map(|l| l.index).collect()
    }

    #[test]
    fn the_switch_is_off_unless_given() {
        assert_eq!(mode_of(None), Mode::Off);
        assert_eq!(mode_of(Some("0")), Mode::Off);
        assert_eq!(mode_of(Some("yes")), Mode::Off);
        assert_eq!(mode_of(Some("log")), Mode::Log);
        assert_eq!(mode_of(Some(" 1 ")), Mode::Ccx);
        assert_eq!(mode_of(Some("2")), Mode::Ccd);
    }

    #[test]
    fn a_3900x_is_four_groups_of_three_cores() {
        let groups = groups(&ryzen_3900x());
        assert_eq!(groups.len(), 4);
        assert_eq!(indices(&groups[1]), [6, 7, 8, 9, 10, 11]);
        assert_eq!(lp_ranges(&groups[3]), "18-23");
    }

    #[test]
    fn by_l3_group_the_chain_has_a_group_and_submit_its_second_core() {
        let plan = plan_of(&ryzen_3900x(), Mode::Ccx, 0).unwrap();
        assert_eq!(indices(&plan.submit), [2, 3]);
        assert_eq!(lp_ranges(&plan.chain), "0-5");
        assert_eq!(lp_ranges(&plan.chain_hot), "0-1,4-5");
        assert_eq!(lp_ranges(&plan.beside), "6-11");
        assert_eq!(lp_ranges(&plan.title), "12-23");
        // Another group for the chain: the next one beside it, wrapping.
        let plan = plan_of(&ryzen_3900x(), Mode::Ccx, 3).unwrap();
        assert_eq!(indices(&plan.submit), [20, 21]);
        assert_eq!(lp_ranges(&plan.beside), "0-5");
        assert_eq!(lp_ranges(&plan.title), "6-17");
        // A group that is not there: the first.
        assert_eq!(plan_of(&ryzen_3900x(), Mode::Ccx, 9), plan_of(&ryzen_3900x(), Mode::Ccx, 0));
    }

    #[test]
    fn by_half_the_layer_has_one_ccd_and_the_title_the_other() {
        let plan = plan_of(&ryzen_3900x(), Mode::Ccd, 0).unwrap();
        assert_eq!(indices(&plan.submit), [2, 3]);
        assert_eq!(lp_ranges(&plan.chain), "0-11");
        assert_eq!(lp_ranges(&plan.chain_hot), "0-1,4-11");
        assert_eq!(plan.beside, plan.chain_hot);
        assert_eq!(lp_ranges(&plan.title), "12-23");
        let plan = plan_of(&ryzen_3900x(), Mode::Ccd, 2).unwrap();
        assert_eq!(indices(&plan.submit), [14, 15]);
        assert_eq!(lp_ranges(&plan.title), "0-11");
    }

    #[test]
    fn one_l3_or_few_processors_place_nothing() {
        assert!(plan_of(&six_cores(), Mode::Ccx, 0).is_none());
        assert!(plan_of(&six_cores(), Mode::Ccd, 0).is_none());
        assert_eq!(groups(&six_cores()).len(), 1);
        // Two groups (a 5900X's two CCDs): nothing either.
        let two: Vec<Lp> = (0..24u8).map(|i| Lp { id: u32::from(i), index: i, core: i / 2, llc: i / 12 }).collect();
        assert!(plan_of(&two, Mode::Ccx, 0).is_none());
        // Three groups of two processors: too few.
        let small: Vec<Lp> = (0..6u8).map(|i| Lp { id: u32::from(i), index: i, core: i, llc: i / 2 }).collect();
        assert!(plan_of(&small, Mode::Ccx, 0).is_none());
        assert!(plan_of(&ryzen_3900x(), Mode::Log, 0).is_none());
    }

    #[test]
    fn the_titles_masks_land_on_its_processors() {
        let plan = plan_of(&ryzen_3900x(), Mode::Ccx, 0).unwrap();
        // One processor each: one each of the title's twelve, in order.
        assert_eq!(remap(1 << 0, &plan.title), 1 << 12);
        assert_eq!(remap(1 << 5, &plan.title), 1 << 17);
        assert_eq!(remap(1 << 13, &plan.title), 1 << 13);
        // A core's two stay one core's two.
        assert_eq!(remap(0b1100, &plan.title), 0b1100 << 12);
        // Everything: all of the title's.
        assert_eq!(remap(0xFF_FFFF, &plan.title), 0xFFF000);
        assert_eq!(remap(0, &plan.title), 0);
        assert_eq!(remap(0b11, &[]), 0b11);
        assert_eq!(mask_of(&plan.beside), 0xFC0);
    }

    /// What the title asked for is read back only while the thread still
    /// has what it was given: a later thread of the same id reads its own.
    #[test]
    fn what_was_asked_is_read_back_only_for_that_thread() {
        let entry = Some((0u16, 0b1usize, 1usize << 12));
        assert_eq!(asked_for(entry, 0, 1 << 12), Some((0, 0b1)));
        // A new thread of that id, with the process's affinity.
        assert_eq!(asked_for(entry, 0, 0xFF_FFFF), None);
        assert_eq!(asked_for(entry, 1, 1 << 12), None);
        assert_eq!(asked_for(None, 0, 1 << 12), None);
    }

    #[test]
    fn ranges_are_short() {
        assert_eq!(ranges([5, 0, 1, 2, 7, 8]), "0-2,5,7-8");
        assert_eq!(ranges([]), "");
    }

    #[test]
    fn our_threads_have_their_roles() {
        assert_eq!(role_of("victory-submit"), Some(Role::Submit));
        assert_eq!(role_of("victory-send"), Some(Role::Chain));
        assert_eq!(role_of("victory-wide"), Some(Role::ChainHot));
        assert_eq!(role_of("victory-list"), Some(Role::Beside));
        assert_eq!(role_of("victory-pipelines"), None);
    }

    /// Without a plan the title's affinity is the host's, as asked.
    #[test]
    fn without_a_plan_the_titles_affinity_is_as_asked() {
        use windows_sys::Win32::System::Threading::GetCurrentThread;
        std::thread::spawn(|| {
            // SAFETY: this thread's own pseudo handle.
            let thread = unsafe { GetCurrentThread() };
            let mut now = GROUP_AFFINITY::default();
            // SAFETY: this thread and an out value.
            assert_eq!(unsafe { title_get_group_affinity(thread, &mut now) }, 1);
            let asked = GROUP_AFFINITY { Mask: now.Mask & now.Mask.wrapping_neg(), ..now };
            let mut before = GROUP_AFFINITY::default();
            // SAFETY: as above.
            assert_eq!(unsafe { title_set_group_affinity(thread, &asked, &mut before) }, 1);
            assert_eq!(before.Mask, now.Mask);
            let mut after = GROUP_AFFINITY::default();
            // SAFETY: as above.
            assert_eq!(unsafe { title_get_group_affinity(thread, &mut after) }, 1);
            assert_eq!(after.Mask, asked.Mask);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn this_machine_is_read() {
        assert!(!topology().is_empty());
        assert!(where_is(where_is as fn(usize, Option<usize>) -> String as usize, None).contains('+'));
    }
}
