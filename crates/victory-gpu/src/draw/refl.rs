//! draw.rs's part of `crate::reflect` (glass and water from the title's
//! probes, `VICTORY_REFLECT_FALLBACK`): finding the class image of the
//! title's fallback programs, the pass before them, and the lines naming
//! what the glass and water programs bind.

use super::*;
use crate::reflect::{self, Layer, Note};

impl State {
    /// The view program `p` has at `at` of its tables, as `ambient` finds
    /// its images: the texture's description, a handle of the view in the
    /// heap the list has set, and the host texture (for the lines).
    fn refl_entry(
        &self,
        p: &HostPipeline,
        kind: ResourceType,
        (slot, offset): (u8, u32),
    ) -> Option<(D3D12_RESOURCE_DESC, D3D12_GPU_DESCRIPTOR_HANDLE, usize)> {
        let t = p.stages.first()?.translated();
        t.used.iter().find(|u| {
            u.kind == kind && u.root == RootType::Table && (u.slot, u.table_offset_dwords) == (slot, offset)
        })?;
        let heap = (self.heaps[0] != 0).then(|| crate::descriptor::heap(self.heaps[0] as This).host()).flatten()?;
        let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(slot)) else {
            return None;
        };
        let view = crate::descriptor::view(table + u64::from(offset) * 4)?;
        let view = crate::descriptor::host::placed_texture(&view).unwrap_or(view);
        let resource = match view {
            View::Shader(r, _) | View::Unordered(r, ..) => r,
            _ => return None,
        };
        let start = match self.ambient_tables.iter().find(|m| m.0 == slot) {
            Some(m) => m.1,
            None => self.user_value(true, slot, RootType::Table, 0),
        };
        let host = crate::resource::host_resource(resource as This)?;
        // SAFETY: a live resource.
        let desc = unsafe { host.GetDesc() };
        Some((desc, heap.gpu_handle((start + offset * 4) / 32), host.as_raw() as usize))
    }

    /// Once per program and layer: what `p` binds in its tables (size,
    /// format, dimension and host texture of each view), so that a run
    /// tells which images the glass and water programs share.
    pub(super) fn refl_note_tables(&self, p: &HostPipeline, what: &str, layer: u32) {
        let Some(t) = p.stages.first().map(|s| s.translated()) else {
            return;
        };
        let held: Vec<String> = t
            .used
            .iter()
            .filter(|u| u.root == RootType::Table && matches!(u.kind, ResourceType::Uav | ResourceType::Srv))
            .map(|u| {
                let at = (u.slot, u.table_offset_dwords);
                match self.refl_entry(p, u.kind, at) {
                    Some((d, _, r)) => format!(
                        "{:?}{:?} {}x{}x{} f{} dim{} #{:x}",
                        u.kind, at, d.Width, d.Height, d.DepthOrArraySize, d.Format.0, d.Dimension.0, r
                    ),
                    None => format!("{:?}{:?} -", u.kind, at),
                }
            })
            .collect();
        reflect::note_tables(&format!("{what} [{}]", p.name), layer, &held.join("; "));
    }

    /// Before a dispatch of `p` (bound): if it is the title's fallback
    /// program of the glass or the water layer, the pass that makes the
    /// layer's traced texels its fallback texels, then `p` bound again.
    /// False only if that binding failed (the dispatch is to be dropped).
    pub(super) fn refl_before(&mut self, list: &HostList, p: &HostPipeline) -> bool {
        let Some(stage) = p.stages.first() else {
            return true;
        };
        let Some(layer) = reflect::layer_of(&stage.shader) else {
            return true;
        };
        let (what, number) = match layer {
            Layer::Alpha => ("CS_DeferredFallbacksAlpha_SkyProbe", 1),
            Layer::Water => ("CS_DeferredFallbacksWater_SkyProbe", 2),
        };
        self.refl_note_tables(p, what, number);
        if !reflect::wanted(layer) {
            return true;
        }
        // The class image: a 2D 32-bit integer image (R32_TYPELESS or
        // R32_UINT).
        let found = self.refl_entry(p, ResourceType::Uav, reflect::CLASS).filter(|(d, _, _)| {
            d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D && matches!(d.Format.0, 39 | 42)
        });
        let Some((d, handle, _)) = found else {
            once!(?layer, "reflections from the title's probes: a fallback program whose class image was not found");
            reflect::note(Note::NoImage(layer));
            return true;
        };
        if !reflect::before_fallback(list, layer, handle, [d.Width as u32, d.Height]) {
            reflect::note(Note::NoImage(layer));
            return true;
        }
        reflect::note(Note::Made(layer));
        // The pass set its own root signature and pipeline.
        self.host_pipeline = 0;
        self.host_roots[1] = 0;
        self.bind(list, p, true)
    }

    /// A dispatch of `p` joined to the indirect run before it: nothing can
    /// be put before it (counted for the line).
    pub(super) fn refl_joined(&self, p: &HostPipeline) {
        if let Some(layer) = p.stages.first().and_then(|s| reflect::layer_of(&s.shader))
            && reflect::wanted(layer)
        {
            reflect::note(Note::Joined(layer));
        }
    }
}
