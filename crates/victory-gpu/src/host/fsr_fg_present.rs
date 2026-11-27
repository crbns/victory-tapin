//! The present's side of FidelityFX frame generation (`crate::fsr_fg`,
//! `VICTORY_FSR_FG`).
//!
//! A rendered frame N arrives at [`Host::present_planes_with`]. With a plan
//! ([`crate::fsr_fg::plan`]), before the frame's own present list:
//! 1. a present list of ours (one of `Presenter::ahead`) records the
//!    preparation and the generation of the picture between N-1 and N from
//!    the title's first plane (the scene) into our texture, then composes
//!    that picture as the frame's own present list would compose the plane:
//!    the title's interface plane (the newest) over it, the HDR conversion,
//!    the F3 panel and the F1 menu. It is sent and shown at once.
//! 2. The frame's own present list then draws frame N into the next back
//!    buffer as without frame generation; its `Present` waits for its time,
//!    half the average rendered interval later ([`present_paced`]): on a
//!    thread of ours (the caller never sleeps), or with a sync interval
//!    (`VICTORY_FSR_FG_PACE=vblank`).
//!
//! Anything else that uses the swap chain first shows a waiting frame at once
//! ([`flush_paced`]): the next rendered frame, a resize, letting the swap
//! chain go. Without a generated picture to show (the first frame, a reset,
//! a gap, a refused generation) the first list only keeps the generation's
//! history and nothing is shown from it.

use super::*;

/// A rendered frame's `Present`, waiting for its time.
struct Due {
    swap_chain: IDXGISwapChain3,
    at: std::time::Instant,
}

// SAFETY: DXGI swap chains may be called from any thread; every call on
// this one is made under `PACED`'s lock or the presenter's, and the
// presenter's holder shows what waits ([`flush_paced`]) before its own.
unsafe impl Send for Due {}

static PACED: Mutex<Option<Due>> = Mutex::new(None);
static WAKE: std::sync::Condvar = std::sync::Condvar::new();

fn show(swap_chain: &IDXGISwapChain3, interval: u32) {
    // SAFETY: our swap chain; its back buffer was drawn and sent.
    let shown = unsafe { swap_chain.Present(interval, DXGI_PRESENT(0)) };
    if shown.is_err() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::error!(interval, "Present of a paced rendered frame answered {:#010x} (FidelityFX frame generation; said once)", shown.0 as u32);
        });
    }
}

/// Shows a rendered frame that waits for its time, now: called before the
/// swap chain is used for anything else.
pub(super) fn flush_paced() {
    let mut paced = PACED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(due) = paced.take() {
        // The next frame (or a resize) came before its time.
        crate::fsr_fg::COUNTS[crate::fsr_fg::C_EARLY].fetch_add(1, Ordering::Relaxed);
        show(&due.swap_chain, 0);
    }
}

/// Shows the swap chain's drawn back buffer at `at`, on our pacing thread.
fn schedule(swap_chain: IDXGISwapChain3, at: std::time::Instant) {
    static THREAD: std::sync::Once = std::sync::Once::new();
    THREAD.call_once(|| {
        let _ = std::thread::Builder::new().name("victory-fsr-fg-pace".into()).spawn(|| {
            loop {
                let mut paced = PACED.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    let wait = match paced.as_ref() {
                        None => None,
                        Some(due) => match due.at.checked_duration_since(std::time::Instant::now()) {
                            Some(left) if !left.is_zero() => Some(left),
                            _ => break,
                        },
                    };
                    paced = match wait {
                        None => WAKE.wait(paced).unwrap_or_else(|e| e.into_inner()),
                        Some(left) => WAKE.wait_timeout(paced, left).map(|(g, _)| g).unwrap_or_else(|e| e.into_inner().0),
                    };
                }
                // (Shown under the lock: a present that comes meanwhile
                // waits in `flush_paced` until this one is done.)
                if let Some(due) = paced.take() {
                    show(&due.swap_chain, 0);
                }
            }
        });
    });
    let mut paced = PACED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(earlier) = paced.take() {
        show(&earlier.swap_chain, 0);
    }
    *paced = Some(Due { swap_chain, at });
    WAKE.notify_all();
}

/// The rendered frame's own `Present`, after a generated picture: at
/// `paced.at` (thread pacing) or held for about `paced.after` by the
/// display (vblank pacing).
pub(super) fn present_paced(swap_chain: &IDXGISwapChain3, paced: Paced) {
    match crate::fsr_fg::pace_mode() {
        crate::fsr_fg::PaceMode::Thread => schedule(swap_chain.clone(), paced.at),
        crate::fsr_fg::PaceMode::Vblank => {
            show(swap_chain, crate::fsr_fg::vblanks(paced.after, crate::fsr_fg::refresh_hz()));
        }
    }
}

/// When the rendered frame is to be shown, after the generated picture.
#[derive(Clone, Copy)]
pub(super) struct Paced {
    at: std::time::Instant,
    after: std::time::Duration,
}

/// What the frame's own present composes, as `present_planes_with` worked
/// it out.
pub(super) struct Frame<'a> {
    /// The title's first plane (the scene) and its host state.
    pub texture: &'a ID3D12Resource,
    pub state: D3D12_RESOURCE_STATES,
    /// What the composer is given (overlay with its state, base view,
    /// overlay view); `None`: the plane is copied into the back buffer.
    pub compose_in: Option<(Option<(&'a ID3D12Resource, D3D12_RESOURCE_STATES)>, DXGI_FORMAT, DXGI_FORMAT)>,
    /// The composer's HDR10 conversion, if any.
    pub hdr: Option<crate::hdr::Compose>,
    pub base_space: crate::hdr::Space,
    /// The back buffer's size and format.
    pub width: u32,
    pub height: u32,
    pub format: DXGI_FORMAT,
    /// Whether the title's interface is a plane of its own here.
    pub two_planes: bool,
    /// The frame is saved or listed (read back at once).
    pub read_now: bool,
}

/// The first plane's state in the first list: frame generation reads it in
/// compute, a copy of a typeless plane as a copy's source.
const READ: D3D12_RESOURCE_STATES =
    D3D12_RESOURCE_STATES(D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE.0 | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE.0);

impl Host {
    /// Step 1 of the module's text. `Some` when a generated picture was
    /// shown: the frame's own `Present` is then to be paced so.
    pub(super) fn fsr_fg_first(&self, p: &mut Presenter, f: &Frame) -> Option<Paced> {
        let mode = crate::fsr_fg::mode();
        // Off, or the DLL not loaded (yet, or missing: said once): the
        // present runs as without the switch, with nothing counted or said.
        if mode == crate::fsr_fg::Mode::Off || !crate::fsr_fg::loaded() {
            return None;
        }
        let without = || {
            crate::fsr_fg::abandon();
            crate::fsr_fg::count(false);
            None
        };
        if !late_free_present() || f.read_now || (!f.two_planes && mode != crate::fsr_fg::Mode::All) {
            static SAID: std::sync::Once = std::sync::Once::new();
            if !late_free_present() {
                SAID.call_once(|| {
                    tracing::warn!("FidelityFX frame generation needs presents sent ahead (VICTORY_LATE_WAIT=3 or the relay); presents run as without it")
                });
            }
            return without();
        }
        // SAFETY: a live resource.
        let desc = unsafe { f.texture.GetDesc() };
        if desc.Flags.contains(D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE) || (desc.Width as u32, desc.Height) != (f.width, f.height) {
            return without();
        }
        let shape = crate::fsr_fg::Shape {
            display: [f.width, f.height],
            dxgi: desc.Format.0,
            transfer: crate::fsr_fg::transfer(f.base_space),
        };
        let arrived = std::time::Instant::now();
        let plan = match crate::fsr_fg::plan(&self.device, shape, arrived) {
            crate::fsr_fg::Planned::Go(plan) => plan,
            crate::fsr_fg::Planned::No => return without(),
            crate::fsr_fg::Planned::Remake => {
                // The context's resources may be in the air.
                settle_now(WHY_SYNC);
                crate::fsr_fg::remake();
                match crate::fsr_fg::plan(&self.device, shape, arrived) {
                    crate::fsr_fg::Planned::Go(plan) => plan,
                    _ => return without(),
                }
            }
        };
        // SAFETY: our swap chain and lists; live textures.
        let shown = unsafe { self.fsr_fg_record(p, f, &plan) };
        match shown {
            Some(true) => {
                crate::fsr_fg::count(true);
                plan.after.map(|after| Paced { at: arrived + after, after })
            }
            Some(false) => {
                crate::fsr_fg::count(false);
                None
            }
            None => without(),
        }
    }

    /// A present list of `p.ahead` whose last flight has finished, or a new
    /// one.
    fn fsr_fg_slot(&self, p: &mut Presenter) -> Option<usize> {
        let finished = FINISHED.load(Ordering::Acquire);
        let free = p.ahead.iter().position(|(_, flown)| *flown <= finished);
        free.or_else(|| {
            let list = self.new_list().ok()?;
            list.close();
            p.ahead.push((list, 0));
            Some(p.ahead.len() - 1)
        })
    }

    /// Records and sends the first list. `Some(true)`: a generated picture
    /// was shown; `Some(false)`: only the history was kept; `None`: nothing
    /// was sent.
    unsafe fn fsr_fg_record(&self, p: &mut Presenter, f: &Frame, plan: &crate::fsr_fg::Plan) -> Option<bool> {
        let at = self.fsr_fg_slot(p)?;
        let a = &p.ahead[at].0;
        a.reset();
        a.meter_as(cardmeter::Kind::Present);
        a.keep(f.texture);
        a.keep(&plan.output);
        for copied in plan.inputs() {
            a.keep(copied);
        }
        let list = &a.list;
        let texture = f.texture;
        // SAFETY: an open list of ours; live textures in the states named.
        let generated = unsafe {
            if f.state != READ {
                list.ResourceBarrier(&[transition(texture, f.state, READ)]);
            }
            // A typeless plane is read through a typed copy.
            let color = match &plan.color {
                Some(color) => {
                    a.keep(color);
                    let held = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
                    list.ResourceBarrier(&[
                        transition(texture, READ, D3D12_RESOURCE_STATE_COPY_SOURCE),
                        transition(color, held, D3D12_RESOURCE_STATE_COPY_DEST),
                    ]);
                    list.CopyResource(color, texture);
                    list.ResourceBarrier(&[
                        transition(texture, D3D12_RESOURCE_STATE_COPY_SOURCE, READ),
                        transition(color, D3D12_RESOURCE_STATE_COPY_DEST, READ),
                    ]);
                    color
                }
                None => texture,
            };
            // The preparation and the generation, back to back in this list.
            let generated = crate::fsr_fg::generate(list.as_raw(), color.as_raw(), f.width, f.height, plan);
            if let Some(color) = &plan.color {
                list.ResourceBarrier(&[transition(color, READ, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)]);
            }
            generated
        };
        let show = generated && plan.after.is_some();
        // SAFETY: our swap chain; the back buffer it names is ours to draw.
        let back = if show { unsafe { p.swap_chain.GetBuffer::<ID3D12Resource>(p.swap_chain.GetCurrentBackBufferIndex()) }.ok() } else { None };
        // A generation records its own heaps and pipeline: the composition
        // sets ours again.
        // SAFETY: as above.
        let composed = match &back {
            Some(back) => unsafe { self.fsr_fg_compose(p, at, f, &plan.output, back) },
            None => false,
        };
        let a = &p.ahead[at].0;
        // SAFETY: as above.
        unsafe {
            if f.state != READ {
                a.list.ResourceBarrier(&[transition(texture, READ, f.state)]);
            }
        }
        a.close();
        let flown = self.execute_own(a);
        p.ahead[at].1 = flown;
        if !composed {
            if !generated {
                crate::fsr_fg::abandon();
            }
            return Some(false);
        }
        // Its list may still be on the send thread: Present must come after it.
        super::send_thread::wait_idle();
        // SAFETY: our swap chain, its back buffer drawn and sent.
        let now = unsafe { p.swap_chain.Present(0, DXGI_PRESENT(0)) };
        if now.is_err() {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::error!("Present of a generated picture answered {:#010x} (FidelityFX frame generation; said once)", now.0 as u32));
        }
        Some(true)
    }

    /// The generated `picture` (in unordered access; left so) composed into
    /// `back` (in `PRESENT`; left so) as the frame's own present composes its
    /// first plane, with the panel and the menu over it. False if the
    /// composition could not be recorded (the list stays usable).
    unsafe fn fsr_fg_compose(&self, p: &mut Presenter, at: usize, f: &Frame, picture: &ID3D12Resource, back: &ID3D12Resource) -> bool {
        let uav = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        let psr = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
        let a = &p.ahead[at].0;
        let list = &a.list;
        let (width, height) = (f.width, f.height);
        // SAFETY: an open list of ours; live textures in the states named.
        unsafe {
            match f.compose_in {
                Some((over_in, base_fmt, over_fmt)) => {
                    let Some(composer) = p.composer.as_mut() else { return false };
                    let mut pre = vec![transition(picture, uav, psr)];
                    if let Some((over, over_state)) = over_in {
                        a.keep(over);
                        if over_state != psr {
                            pre.push(transition(over, over_state, psr));
                        }
                    }
                    pre.push(transition(back, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET));
                    list.ResourceBarrier(&pre);
                    let recorded = composer.record(
                        self,
                        at + 1,
                        list,
                        [(picture, base_fmt), (over_in.map_or(picture, |o| o.0), over_fmt)],
                        back,
                        (width, height),
                        f.hdr,
                    );
                    let mut post = vec![transition(picture, psr, uav)];
                    if let Some((over, over_state)) = over_in
                        && over_state != psr
                    {
                        post.push(transition(over, psr, over_state));
                    }
                    let failed = recorded.is_err();
                    if let Err(err) = recorded {
                        static ONCE: std::sync::Once = std::sync::Once::new();
                        ONCE.call_once(|| tracing::warn!(%err, "FidelityFX frame generation: the generated picture's composite was not recorded; not shown"));
                    }
                    post.push(transition(
                        back,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        if failed { D3D12_RESOURCE_STATE_PRESENT } else { D3D12_RESOURCE_STATE_COPY_DEST },
                    ));
                    list.ResourceBarrier(&post);
                    if failed {
                        return false;
                    }
                }
                None => {
                    list.ResourceBarrier(&[
                        transition(picture, uav, D3D12_RESOURCE_STATE_COPY_SOURCE),
                        transition(back, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_COPY_DEST),
                    ]);
                    list.CopyResource(back, picture);
                    list.ResourceBarrier(&[transition(picture, D3D12_RESOURCE_STATE_COPY_SOURCE, uav)]);
                }
            }
        }
        p.panel.draw(self, &p.ahead[at].0, back, (width, height), f.format);
        p.menu.draw(self, &p.ahead[at].0, back, (width, height), f.format);
        // SAFETY: as above.
        unsafe {
            p.ahead[at].0.list.ResourceBarrier(&[transition(back, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PRESENT)]);
        }
        true
    }
}
