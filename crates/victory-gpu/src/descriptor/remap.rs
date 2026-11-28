//! The view map (`VICTORY_VIEW_REMAP=1`): a host view heap smaller than the
//! title's holds every title slot that has a view.
//!
//! NVIDIA takes shader-visible view heaps of 1,000,000 descriptors; the
//! retail game's heap has 1,245,184 slots, and the host needs 262,144 more
//! for its own tables ([`super::host::DYNAMIC`]). Without the map the
//! title's slots from 737,855 on had no host slot: a shader picking one read
//! a dynamic table's slot (up to 999,998) or the null slot, and a table there
//! was made afresh in the dynamic slots.
//!
//! With the map, every view index a translated shader computes (a table's
//! base and offset, or a slot picked from the heap) is a *view index*: the
//! title's slot number, or [`super::host::HostHeap`]'s own dynamic slot
//! numbers past the title's. The shader reads the host slot of that index
//! from the map buffer (`victory_shader::emit::SLOT_VIEW_MAP`) before it
//! indexes the heap. The host heap is laid out as
//!
//! - `0..window`: the title's slots below the window, at their own index;
//! - `window..window + pool`: a pool, each slot lent to one title slot from
//!   the window on while that title slot holds a view;
//! - `dynamic_first..dynamic_first + dynamic`: the dynamic slots;
//! - the sink (`null - 1`), which descriptor writes for a title slot that got
//!   no pool slot go to and nothing reads, and the null slot (`null`).
//!
//! Everything else of the host heap keeps working with view indices (its
//! per-slot records, the texture queue, the table of strides); only the
//! descriptor handles it writes and binds are translated
//! ([`ViewMap::host_slot`]).
//!
//! A title slot gets a pool slot when its descriptor is first written, and
//! gives it back when the title's record there no longer names a view
//! ([`ViewMap::release`]). A slot given back waits until every submission
//! begun before has finished: a shader of one may have read the old map
//! entry. The map entry of a title slot only goes from none to a slot and
//! back, never from one slot to another, so a submission that runs while it
//! changes reads either the view or the null slot, as with the title's own
//! descriptor writes.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

/// `VICTORY_VIEW_REMAP`: whether the view map is used on a host that caps
/// its view heaps (`1`), on any host (`force`), or not (default).
pub(crate) fn wanted(capped: bool) -> bool {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    let mode = *MODE.get_or_init(|| match std::env::var("VICTORY_VIEW_REMAP").ok().as_deref().map(str::trim) {
        Some("1" | "on" | "true") => 1,
        Some("force") => 2,
        _ => 0,
    });
    mode == 2 || (mode == 1 && capped)
}

/// `VICTORY_VIEW_REMAP_WINDOW`: the title slots that keep their own index
/// (default 131,072, as Xeltax/VIcky's heap map; the rest of the room is the
/// pool). The larger, the fewer title slots need a pool slot, and the fewer
/// pool slots there are.
fn window_wanted() -> u32 {
    static WINDOW: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *WINDOW.get_or_init(|| {
        std::env::var("VICTORY_VIEW_REMAP_WINDOW")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(1 << 17)
    })
}

/// Where everything lies in a host view heap with the map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Layout {
    /// The title's slots (view indices `0..title`).
    pub(crate) title: u32,
    /// Title slots below it keep their own index.
    pub(crate) window: u32,
    /// Host slots `window..window + pool` are lent to title slots from the window on.
    pub(crate) pool: u32,
    /// The first host slot of the dynamic ones (view indices `title..title + dynamic`).
    pub(crate) dynamic_first: u32,
    pub(crate) dynamic: u32,
    /// The null slot, last of the heap; the sink is the one before.
    pub(crate) null: u32,
}

impl Layout {
    /// The layout of a heap of `title` title slots and `dynamic` dynamic
    /// ones on a host heap whose last slot is `null`; `window`: the title
    /// slots wanted at their own index (fewer if the heap is smaller).
    /// `None` where the map cannot cover the view indices.
    pub(crate) fn new(title: u32, dynamic: u32, null: u32, window: u32) -> Option<Layout> {
        // (The sink and the null slot.)
        let room = null.checked_sub(1)?.checked_sub(dynamic)?;
        if title.checked_add(dynamic)? > victory_shader::emit::VIEW_MAP_COUNT {
            return None;
        }
        let (window, pool) = if title <= room { (title, 0) } else { (window.min(room), room - window.min(room)) };
        Some(Layout { title, window, pool, dynamic_first: room, dynamic, null })
    }

    /// The sink: descriptor writes nothing reads.
    pub(crate) fn sink(&self) -> u32 {
        self.null - 1
    }

    /// The map entry of view index `index` before any pool slot is lent.
    pub(crate) fn first_entry(&self, index: u32) -> u32 {
        if index < self.window {
            index
        } else if index < self.title {
            self.null
        } else if index < self.title + self.dynamic {
            self.dynamic_first + (index - self.title)
        } else {
            self.null
        }
    }

    /// The default layout for `title` slots.
    pub(crate) fn wanted(title: u32, dynamic: u32, null: u32) -> Option<Layout> {
        Self::new(title, dynamic, null, window_wanted())
    }
}

/// `VICTORY_VIEW_REMAP_DYNAMIC`: the dynamic slots of a heap with the map
/// (default 196,608, at most `default`). With the map, tables past the old
/// cap are read in place, not made afresh: run r22 (logs 20261128-015108)
/// used at most 137,667 of 262,144; what is not needed goes to the pool.
pub(crate) fn dynamic_wanted(default: u32) -> u32 {
    static MOST: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    let wanted = *MOST.get_or_init(|| std::env::var("VICTORY_VIEW_REMAP_DYNAMIC").ok().and_then(|v| v.trim().parse().ok()));
    wanted.unwrap_or(default.min(3 << 16)).clamp(1 << 12, default.max(1 << 12))
}

/// Adds the nanoseconds since its start to its counter when dropped.
struct Timed<'a>(&'a AtomicU64, std::time::Instant);

impl Drop for Timed<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(self.1.elapsed().as_nanos() as u64, Relaxed);
    }
}

/// A pool slot lent to one title slot whose descriptor is written in place
/// (not shared: [`Pool::refs`]).
const EXCLUSIVE: u32 = u32::MAX;

/// The bytes of a descriptor (32 on NVIDIA, the only host the map is for).
pub(crate) type Bytes = [u8; 32];

/// The pool's bookkeeping ([`ViewMap::state`]).
#[derive(Debug, Default)]
struct Pool {
    /// Pool slots never lent start at `window + fresh`.
    fresh: u32,
    /// Pool slots given back that no submission can still read.
    free: Vec<u32>,
    /// Pool slots given back, with the submissions begun at the time, oldest first.
    quarantine: VecDeque<(u64, u32)>,
    /// Title slots refused a pool slot (the pool was used up) since the last
    /// [`ViewMap::take_refused`], up to [`REFUSED_KEPT`].
    refused: Vec<u32>,
    /// The pool slot holding each descriptor (by its bytes) that title slots
    /// share: every title slot whose descriptor has these bytes reads it.
    content: Contents,
    /// Per pool slot (from the window): the title slots reading it, or
    /// [`EXCLUSIVE`]; 0 free.
    refs: Vec<u32>,
    /// Per pool slot: its bytes, for a shared one.
    bytes: Vec<Bytes>,
}

/// Refused title slots kept to be made again when the pool has room.
const REFUSED_KEPT: usize = 1 << 16;

/// The map of view indices onto host slots, with its buffer.
pub(crate) struct ViewMap {
    pub(crate) layout: Layout,
    /// Per title slot from the window on: its pool slot + 1 (0: none).
    lent: Vec<AtomicU32>,
    /// Per pool slot: a hash of the bytes it holds (shared), 0 for an
    /// exclusive or free one; read without the lock to see that a title slot
    /// written again with the same descriptor needs nothing.
    hashes: Vec<AtomicU64>,
    state: Mutex<Pool>,
    /// The map buffer's mapping: [`victory_shader::emit::VIEW_MAP_COUNT`]
    /// dwords the card reads (0: none, in tests that look at [`Self::entry`]).
    data: usize,
    /// For [`Self::entry`] without a buffer (tests).
    #[cfg(test)]
    shadow: Vec<AtomicU32>,
    /// Counts for the probe line: title slots given a pool slot, pool slots
    /// given back, writes refused, most pool slots in use, title slots that
    /// share a pool slot another holds the same descriptor in.
    pub(crate) counts: [AtomicU64; 5],
    /// Pool slots in use.
    in_use: AtomicU32,
    /// Since the last [`Self::timing`]: placings, those that found the same
    /// descriptor there (no lock), nanoseconds of the others (with the lock).
    pub(crate) placed: [AtomicU64; 3],
}

/// A quick hash of a descriptor's bytes (never 0): four words folded with
/// multiplies. (SipHash cost more than the rest of a placing.)
fn hash_of(bytes: &Bytes) -> u64 {
    let mut h = 0x9e37_79b9_7f4a_7c15u64;
    for word in bytes.chunks_exact(8) {
        let w = u64::from_le_bytes(word.try_into().unwrap_or_default());
        h = (h ^ w).wrapping_mul(0xff51_afd7_ed55_8ccd).rotate_left(29);
    }
    (h ^ h >> 32) | 1
}

/// The descriptor's own hash ([`hash_of`]) for the map of contents: no second
/// hashing of the bytes.
#[derive(Default)]
struct Folded(u64);

impl std::hash::Hasher for Folded {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        // (A `[u8; 32]` key hashes its length first, then its bytes.)
        if let Ok(b) = <&Bytes>::try_from(bytes) {
            self.0 = hash_of(b);
        } else {
            for &b in bytes {
                self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
            }
        }
    }
}

type Contents = std::collections::HashMap<Bytes, u32, std::hash::BuildHasherDefault<Folded>>;

impl ViewMap {
    /// A map with `layout` over the mapping `data` of the map buffer (or
    /// none), which it fills.
    pub(crate) fn new(layout: Layout, data: usize) -> ViewMap {
        let map = ViewMap {
            layout,
            lent: (0..layout.title.saturating_sub(layout.window)).map(|_| AtomicU32::new(0)).collect(),
            hashes: (0..layout.pool).map(|_| AtomicU64::new(0)).collect(),
            state: Mutex::new(Pool {
                refs: vec![0; layout.pool as usize],
                bytes: vec![[0; 32]; layout.pool as usize],
                ..Pool::default()
            }),
            data,
            #[cfg(test)]
            shadow: (0..victory_shader::emit::VIEW_MAP_COUNT).map(|_| AtomicU32::new(0)).collect(),
            counts: Default::default(),
            in_use: AtomicU32::new(0),
            placed: Default::default(),
        };
        if data != 0 {
            // SAFETY: the buffer's whole mapping, VIEW_MAP_COUNT dwords.
            let words =
                unsafe { std::slice::from_raw_parts_mut(data as *mut u32, victory_shader::emit::VIEW_MAP_COUNT as usize) };
            for (i, w) in words.iter_mut().enumerate() {
                *w = layout.first_entry(i as u32);
            }
        }
        #[cfg(test)]
        for (i, w) in map.shadow.iter().enumerate() {
            w.store(layout.first_entry(i as u32), Relaxed);
        }
        map
    }

    fn write(&self, index: u32, slot: u32) {
        if index >= victory_shader::emit::VIEW_MAP_COUNT {
            return;
        }
        if self.data != 0 {
            // SAFETY: inside the map buffer's mapping; one aligned dword
            // (the card reads it whole, before or after).
            unsafe { (self.data as *mut u32).add(index as usize).write_volatile(slot) };
        }
        #[cfg(test)]
        self.shadow[index as usize].store(slot, Relaxed);
    }

    /// The map entry of view index `index` (tests).
    #[cfg(test)]
    pub(crate) fn entry(&self, index: u32) -> u32 {
        self.shadow.get(index as usize).map_or(self.layout.null, |w| w.load(Relaxed))
    }

    /// The map buffer's entry for view index `index`, as the card reads it (tests).
    #[cfg(test)]
    pub(crate) fn buffer_entry(&self, index: u32) -> Option<u32> {
        // SAFETY: inside the map buffer's mapping.
        (self.data != 0 && index < victory_shader::emit::VIEW_MAP_COUNT)
            .then(|| unsafe { (self.data as *const u32).add(index as usize).read_volatile() })
    }

    /// Whether `index` is a title slot past the window (one the pool serves).
    pub(crate) fn pooled(&self, index: u32) -> bool {
        index >= self.layout.window && index < self.layout.title
    }

    /// A pool slot from the free ones (those quarantined since submissions
    /// up to `finished` first), or one never lent; `None`: used up.
    fn take(&self, pool: &mut Pool, finished: u64) -> Option<u32> {
        while pool.quarantine.front().is_some_and(|&(begun, _)| begun <= finished) {
            let (_, slot) = pool.quarantine.pop_front().expect("front");
            pool.free.push(slot);
        }
        let slot = match pool.free.pop() {
            Some(slot) => slot,
            None if pool.fresh < self.layout.pool => {
                pool.fresh += 1;
                self.layout.window + pool.fresh - 1
            }
            None => return None,
        };
        let used = self.in_use.fetch_add(1, Relaxed) + 1;
        self.counts[3].fetch_max(u64::from(used), Relaxed);
        Some(slot)
    }

    /// A title slot reads pool slot `slot` no more: the slot goes back once
    /// no title slot reads it, after the submissions begun now.
    fn unref(&self, pool: &mut Pool, slot: u32, begun: u64) {
        let at = (slot - self.layout.window) as usize;
        let refs = pool.refs[at];
        if refs != EXCLUSIVE && refs > 1 {
            pool.refs[at] = refs - 1;
            return;
        }
        if refs != EXCLUSIVE && pool.content.get(&pool.bytes[at]) == Some(&slot) {
            let bytes = pool.bytes[at];
            pool.content.remove(&bytes);
        }
        pool.refs[at] = 0;
        self.hashes[at].store(0, Relaxed);
        pool.quarantine.push_back((begun, slot));
        self.counts[1].fetch_add(1, Relaxed);
        self.in_use.fetch_sub(1, Relaxed);
    }

    fn refuse(&self, pool: &mut Pool, index: u32) {
        self.counts[2].fetch_add(1, Relaxed);
        if pool.refused.len() < REFUSED_KEPT {
            pool.refused.push(index);
        }
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::warn!(
                pool = self.layout.pool,
                window = self.layout.window,
                "VICTORY_VIEW_REMAP: the view map's pool is used up; title slots past the window without a pool slot read the null slot"
            );
        });
    }

    /// The host slot a descriptor made *in place* for view index `index` is
    /// written to: a title slot past the window gets a pool slot of its own
    /// (not shared), the sink when the pool is used up. `begun_finished`: the
    /// submissions begun (with those queued) and finished.
    pub(crate) fn host_slot(&self, index: u32, begun_finished: impl FnOnce() -> (u64, u64)) -> u32 {
        let l = &self.layout;
        if index < l.window {
            return index;
        }
        if index >= l.title {
            return if index < l.title + l.dynamic { l.dynamic_first + (index - l.title) } else { index };
        }
        let lent = &self.lent[(index - l.window) as usize];
        if let Some(slot) = lent.load(Relaxed).checked_sub(1)
            && self.hashes[(slot - l.window) as usize].load(Relaxed) == 0
        {
            return slot;
        }
        let (begun, finished) = begun_finished();
        let mut pool = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let old = lent.load(Relaxed).checked_sub(1);
        if let Some(slot) = old
            && pool.refs[(slot - l.window) as usize] == EXCLUSIVE
        {
            return slot;
        }
        let Some(slot) = self.take(&mut pool, finished) else {
            self.refuse(&mut pool, index);
            if let Some(old) = old {
                lent.store(0, Relaxed);
                self.write(index, l.null);
                self.unref(&mut pool, old, begun);
            }
            return l.sink();
        };
        pool.refs[(slot - l.window) as usize] = EXCLUSIVE;
        lent.store(slot + 1, Relaxed);
        self.write(index, slot);
        self.counts[0].fetch_add(1, Relaxed);
        if let Some(old) = old {
            self.unref(&mut pool, old, begun);
        }
        slot
    }

    /// Title slot `index` (past the window) gets the descriptor `bytes`,
    /// which `copy` puts into the pool slot it is given when no pool slot
    /// holds them yet: title slots with the same descriptor share one pool
    /// slot. The map entry is written after the slot holds the descriptor.
    pub(crate) fn place(&self, index: u32, bytes: &Bytes, begun_finished: impl FnOnce() -> (u64, u64), copy: impl FnOnce(u32)) {
        let l = &self.layout;
        let lent = &self.lent[(index - l.window) as usize];
        let hash = hash_of(bytes);
        self.placed[0].fetch_add(1, Relaxed);
        if let Some(slot) = lent.load(Relaxed).checked_sub(1)
            && self.hashes[(slot - l.window) as usize].load(Relaxed) == hash
        {
            self.placed[1].fetch_add(1, Relaxed);
            return; // the same again
        }
        let began = std::time::Instant::now();
        let _timed = Timed(&self.placed[2], began);
        let (begun, finished) = begun_finished();
        let mut pool = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let old = lent.load(Relaxed).checked_sub(1);
        if let Some(old) = old
            && pool.refs[(old - l.window) as usize] != EXCLUSIVE
            && pool.bytes[(old - l.window) as usize] == *bytes
        {
            return;
        }
        let slot = match pool.content.get(bytes).copied() {
            Some(slot) => {
                pool.refs[(slot - l.window) as usize] += 1;
                self.counts[4].fetch_add(1, Relaxed);
                slot
            }
            None => {
                let Some(slot) = self.take(&mut pool, finished) else {
                    self.refuse(&mut pool, index);
                    if let Some(old) = old {
                        lent.store(0, Relaxed);
                        self.write(index, l.null);
                        self.unref(&mut pool, old, begun);
                    }
                    return;
                };
                copy(slot);
                let at = (slot - l.window) as usize;
                pool.refs[at] = 1;
                pool.bytes[at] = *bytes;
                pool.content.insert(*bytes, slot);
                self.hashes[at].store(hash, Relaxed);
                slot
            }
        };
        lent.store(slot + 1, Relaxed);
        self.write(index, slot);
        self.counts[0].fetch_add(1, Relaxed);
        if let Some(old) = old {
            self.unref(&mut pool, old, begun);
        }
    }

    /// The host slot view index `index` reads now (none lent: the null slot),
    /// lending nothing.
    pub(crate) fn reads_at(&self, index: u32) -> u32 {
        let l = &self.layout;
        if !self.pooled(index) {
            return self.host_slot(index, || (0, 0));
        }
        self.lent[(index - l.window) as usize].load(Relaxed).checked_sub(1).unwrap_or(l.null)
    }

    /// Title slot `index` holds no view any more: it reads the null slot from
    /// now on, and its pool slot goes back once no title slot reads it, after
    /// the submissions begun now (`begun`). Whether it had one.
    pub(crate) fn release(&self, index: u32, begun: u64) -> bool {
        if !self.pooled(index) {
            return false;
        }
        let lent = &self.lent[(index - self.layout.window) as usize];
        // (Most title slots that hold no view have none: no lock.)
        if lent.load(Relaxed) == 0 {
            return false;
        }
        let mut pool = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = lent.swap(0, Relaxed).checked_sub(1) else {
            return false;
        };
        self.write(index, self.layout.null);
        self.unref(&mut pool, slot, begun);
        true
    }

    /// The title slots refused a pool slot since the last call, if the pool
    /// has room again for some (free, waiting or never lent).
    pub(crate) fn take_refused(&self) -> Vec<u32> {
        let mut pool = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if pool.refused.is_empty() || (pool.free.is_empty() && pool.quarantine.is_empty() && pool.fresh >= self.layout.pool) {
            return Vec::new();
        }
        let room = pool.free.len() + pool.quarantine.len() + (self.layout.pool - pool.fresh) as usize;
        let n = pool.refused.len().min(room);
        pool.refused.drain(..n).collect()
    }

    /// `VICTORY_VIEW_REMAP_CHECK=1`: up to `most` title slots from `from` on
    /// (wrapping) are looked at: the map buffer's entry must be the pool slot
    /// lent (the null slot when none), and a shared pool slot must hold, as
    /// the card's heap has it (`read`), the bytes it was placed with. Returns
    /// (slots looked at, wrong map entries, shared slots looked at, wrong
    /// bytes) and a description of the first wrong one.
    pub(crate) fn check(&self, from: u32, most: u32, read: impl Fn(u32) -> Option<Bytes>) -> ([u64; 4], Option<String>) {
        let l = &self.layout;
        let span = l.title - l.window;
        if span == 0 || self.data == 0 {
            return ([0; 4], None);
        }
        let pool = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = [0u64; 4];
        let mut first = None;
        for k in 0..most.min(span) {
            let index = l.window + (from.wrapping_add(k) % span);
            let lent = self.lent[(index - l.window) as usize].load(Relaxed).checked_sub(1);
            // SAFETY: inside the map buffer's mapping.
            let entry = unsafe { (self.data as *const u32).add(index as usize).read_volatile() };
            out[0] += 1;
            if entry != lent.unwrap_or(l.null) {
                out[1] += 1;
                first.get_or_insert_with(|| format!("title slot {index}: map entry {entry}, lent {lent:?}"));
            }
            let Some(slot) = lent else { continue };
            let at = (slot - l.window) as usize;
            if pool.refs[at] == EXCLUSIVE || pool.refs[at] == 0 {
                if pool.refs[at] == 0 {
                    out[1] += 1;
                    first.get_or_insert_with(|| format!("title slot {index}: lent pool slot {slot}, which is free"));
                }
                continue;
            }
            out[2] += 1;
            if let Some(bytes) = read(slot)
                && bytes != pool.bytes[at]
            {
                out[3] += 1;
                first.get_or_insert_with(|| {
                    format!("pool slot {slot} (title slot {index}): the heap holds {bytes:02x?}, placed {:02x?}", pool.bytes[at])
                });
            }
        }
        (out, first)
    }

    /// Pool slots in use, free (with those waiting), never lent, and the
    /// distinct descriptors shared.
    pub(crate) fn census(&self) -> (u32, u32, u32, u32) {
        let pool = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (
            self.in_use.load(Relaxed),
            (pool.free.len() + pool.quarantine.len()) as u32,
            self.layout.pool - pool.fresh,
            pool.content.len() as u32,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NULL: u32 = 999_999;

    fn bytes(n: u8) -> Bytes {
        let mut b = [0u8; 32];
        b[0] = n;
        b
    }

    #[test]
    fn the_retail_heap_fits_with_a_pool() {
        let l = Layout::new(1_245_184, 1 << 18, NULL, 1 << 17).unwrap();
        assert_eq!(l.window, 1 << 17);
        assert_eq!(l.dynamic_first, NULL - 1 - (1 << 18));
        assert_eq!(l.pool, l.dynamic_first - l.window);
        assert_eq!(l.sink(), NULL - 1);
        assert_eq!(l.first_entry(5), 5);
        assert_eq!(l.first_entry(900_000), NULL);
        assert_eq!(l.first_entry(1_245_184), l.dynamic_first);
        assert_eq!(l.first_entry(1_245_184 + (1 << 18)), NULL);
        let small = Layout::new(500_000, 1 << 18, NULL, 1 << 17).unwrap();
        assert_eq!((small.window, small.pool), (500_000, 0));
        assert_eq!(small.first_entry(499_999), 499_999);
        assert_eq!(small.first_entry(500_000), small.dynamic_first);
        assert!(Layout::new(1 << 21, 1, NULL, 0).is_none());
        assert_eq!(dynamic_wanted(1 << 18), 3 << 16);
    }

    #[test]
    fn title_slots_with_the_same_descriptor_share_a_pool_slot() {
        let l = Layout::new(100, 10, 60, 20).unwrap();
        assert_eq!((l.window, l.pool, l.dynamic_first), (20, 29, 49));
        let map = ViewMap::new(l, 0);
        let now = || (5u64, 3u64);
        let mut copied = Vec::new();
        map.place(30, &bytes(1), now, |s| copied.push(s));
        map.place(31, &bytes(1), now, |s| copied.push(s));
        map.place(32, &bytes(2), now, |s| copied.push(s));
        assert_eq!(copied, vec![20, 21], "one copy per distinct descriptor");
        assert_eq!((map.entry(30), map.entry(31), map.entry(32)), (20, 20, 21));
        assert_eq!(map.census().0, 2);
        // Written again with the same bytes: nothing.
        map.place(30, &bytes(1), now, |_| panic!("no copy"));
        // Another descriptor: the old slot stays with the other title slot.
        map.place(30, &bytes(3), now, |s| copied.push(s));
        assert_eq!(map.entry(31), 20);
        assert_eq!(map.entry(30), 22);
        // The last reader gone: the slot goes back after the submissions.
        assert!(map.release(31, 5));
        assert_eq!(map.entry(31), 60);
        assert_eq!(map.census().0, 2);
        map.place(33, &bytes(4), || (6, 4), |s| copied.push(s));
        assert_ne!(*copied.last().unwrap(), 20, "still quarantined");
        map.place(34, &bytes(5), || (6, 5), |s| copied.push(s));
        assert_eq!(*copied.last().unwrap(), 20, "lent again once they finished");
        assert_eq!(map.reads_at(55), 60, "never written: the null slot");
        assert_eq!(map.reads_at(7), 7);
        assert_eq!(map.reads_at(100), 49, "the first dynamic slot");
    }

    #[test]
    fn a_slot_written_in_place_gets_one_of_its_own() {
        let l = Layout::new(100, 10, 60, 20).unwrap();
        let map = ViewMap::new(l, 0);
        let now = || (1u64, 1u64);
        map.place(40, &bytes(1), now, |_| {});
        map.place(41, &bytes(1), now, |_| {});
        let shared = map.entry(40);
        // In place: never into the shared slot.
        let own = map.host_slot(41, now);
        assert_ne!(own, shared);
        assert_eq!(map.entry(41), own);
        assert_eq!(map.host_slot(41, now), own, "the same while it holds it");
        assert_eq!(map.entry(40), shared);
        // Placed again: shared again, its own slot given back.
        map.place(41, &bytes(1), now, |_| panic!("no copy"));
        assert_eq!(map.entry(41), shared);
        assert_eq!(map.census().0, 1);
    }

    #[test]
    fn a_used_up_pool_sends_writes_to_the_sink_and_keeps_the_refused_slots() {
        let l = Layout::new(10, 2, 8, 3).unwrap();
        assert_eq!((l.window, l.pool), (3, 2));
        let map = ViewMap::new(l, 0);
        let now = || (1u64, 1u64);
        assert_eq!(map.host_slot(5, now), 3);
        assert_eq!(map.host_slot(6, now), 4);
        assert_eq!(map.host_slot(7, now), l.sink());
        map.place(8, &bytes(9), now, |_| panic!("no room"));
        assert_eq!((map.entry(7), map.entry(8)), (l.null, l.null));
        assert!(map.take_refused().is_empty(), "no room yet");
        assert!(map.release(5, 1));
        assert_eq!(map.take_refused(), vec![7], "room for one");
        assert_eq!(map.host_slot(7, now), 3);
    }

    #[test]
    fn the_check_finds_a_wrong_map_entry_and_wrong_bytes() {
        let l = Layout::new(100, 10, 60, 20).unwrap();
        let mut buffer = vec![0u32; victory_shader::emit::VIEW_MAP_COUNT as usize];
        let map = ViewMap::new(l, buffer.as_mut_ptr() as usize);
        let now = || (1u64, 1u64);
        map.place(30, &bytes(1), now, |_| {});
        map.place(31, &bytes(1), now, |_| {});
        let slot = map.entry(30);
        let ([looked, bad_map, shared, bad_bytes], first) = map.check(0, 1000, |_| Some(bytes(1)));
        assert_eq!((looked, bad_map, shared, bad_bytes), (80, 0, 2, 0), "{first:?}");
        let (counts, _) = map.check(0, 1000, |s| Some(if s == slot { bytes(2) } else { bytes(1) }));
        assert_eq!(counts[3], 2);
        // SAFETY: the buffer the map writes.
        unsafe { (buffer.as_mut_ptr()).add(40).write_volatile(slot) };
        let (counts, first) = map.check(0, 1000, |_| Some(bytes(1)));
        assert_eq!(counts[1], 1, "{first:?}");
        drop(map);
    }

    #[test]
    fn threads_placing_the_same_title_slot_agree() {
        let l = Layout::new(1000, 10, 500, 100).unwrap();
        let map = ViewMap::new(l, 0);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| map.place(700, &bytes(7), || (0, 0), |_| {}));
                s.spawn(|| map.place(701, &bytes(7), || (0, 0), |_| {}));
            }
        });
        assert_eq!(map.entry(700), map.entry(701));
        assert_eq!(map.census().0, 1);
    }
}
