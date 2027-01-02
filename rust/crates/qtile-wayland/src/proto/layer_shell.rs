//! `zwlr_layer_shell_v1` (v4) handler, struts sync, keyboard interactivity, and Z-order helpers.

use crate::{display::State, input, outputs, render, xdg};
use qtile_core::{
    Event, OutputId, OutputSize, Rect, ReserveSource, ScreenId, Struts, layout::Placement,
};
use smithay::{
    backend::renderer::utils::with_renderer_surface_state,
    delegate_layer_shell,
    desktop::{LayerSurface as DesktopLayer, PopupManager, layer_map_for_output},
    output::Output,
    reexports::wayland_server::{
        DisplayHandle, Resource,
        protocol::{wl_output::WlOutput, wl_surface::WlSurface},
    },
    utils::{IsAlive, Logical, Rectangle, SERIAL_COUNTER, Size},
    wayland::{
        compositor::{self, TraversalAction},
        shell::{
            wlr_layer::{
                Anchor, ExclusiveZone, KeyboardInteractivity, Layer as WlrLayer, LayerSurface,
                LayerSurfaceCachedState, LayerSurfaceData, WlrLayerShellHandler,
                WlrLayerShellState,
            },
            xdg::PopupSurface,
        },
    },
};
use std::collections::BTreeMap;

struct LayerEntry {
    layer: DesktopLayer,
    output_id: OutputId,
    output: Output,
    mapped: bool,
    kind: WlrLayer,
    interactive: KeyboardInteractivity,
}

impl LayerEntry {
    fn is_alive(&self) -> bool {
        self.layer.alive()
            && self.layer.wl_surface().is_alive()
            && !self
                .layer
                .wl_surface()
                .client()
                .and_then(|c| {
                    c.get_data::<crate::display::Peer>()
                        .map(crate::display::Peer::is_dead)
                })
                .unwrap_or(false)
    }

    fn layer_kind(&self) -> WlrLayer {
        self.layer.layer()
    }
}

pub(crate) struct LayerShellState {
    shell: WlrLayerShellState,
    entries: Vec<LayerEntry>,
    reserves: BTreeMap<OutputId, (ScreenId, Struts)>,
}

impl LayerShellState {
    pub(crate) fn new(display: &DisplayHandle) -> Self {
        Self {
            shell: WlrLayerShellState::new::<State>(display),
            entries: Vec::new(),
            reserves: BTreeMap::new(),
        }
    }
}

fn to_render_layer(layer: WlrLayer) -> render::Layer {
    match layer {
        WlrLayer::Background => render::Layer::Background,
        WlrLayer::Bottom => render::Layer::Bottom,
        WlrLayer::Top => render::Layer::Top,
        WlrLayer::Overlay => render::Layer::Overlay,
    }
}

fn output_logical_rect(output: &Output) -> Option<Rectangle<i32, Logical>> {
    let mode = output.current_mode()?;
    let phys = OutputSize::new(mode.size.w, mode.size.h)?;
    let size = outputs::logical_size(
        phys,
        output.current_scale().fractional_scale(),
        output.current_transform(),
    )?;
    Some(Rectangle::from_size(size.dimensions().into()))
}

fn struts_from_zones(full: Rectangle<i32, Logical>, zone: Rectangle<i32, Logical>) -> Struts {
    let left = (i64::from(zone.loc.x) - i64::from(full.loc.x)).max(0);
    let top = (i64::from(zone.loc.y) - i64::from(full.loc.y)).max(0);
    let right = (i64::from(full.loc.x) + i64::from(full.size.w)
        - (i64::from(zone.loc.x) + i64::from(zone.size.w).max(0)))
    .max(0);
    let bottom = (i64::from(full.loc.y) + i64::from(full.size.h)
        - (i64::from(zone.loc.y) + i64::from(zone.size.h).max(0)))
    .max(0);
    let clamp = |v: i64| u32::try_from(v).unwrap_or(u32::MAX);
    Struts {
        left: clamp(left),
        right: clamp(right),
        top: clamp(top),
        bottom: clamp(bottom),
    }
}

fn initial_size(
    cached: &LayerSurfaceCachedState,
    full: Rectangle<i32, Logical>,
    zone: Rectangle<i32, Logical>,
) -> Size<i32, Logical> {
    let mut src = match cached.exclusive_zone {
        ExclusiveZone::DontCare => full,
        _ => zone,
    };
    if cached.anchor.contains(Anchor::LEFT) {
        src.size.w = src.size.w.saturating_sub(cached.margin.left);
    }
    if cached.anchor.contains(Anchor::RIGHT) {
        src.size.w = src.size.w.saturating_sub(cached.margin.right);
    }
    if cached.anchor.contains(Anchor::TOP) {
        src.size.h = src.size.h.saturating_sub(cached.margin.top);
    }
    if cached.anchor.contains(Anchor::BOTTOM) {
        src.size.h = src.size.h.saturating_sub(cached.margin.bottom);
    }
    let mut size = cached.size;
    size.w = size.w.min(src.size.w);
    size.h = size.h.min(src.size.h);
    if size.w == 0 {
        size.w = src.size.w / 2;
    }
    if size.h == 0 {
        size.h = src.size.h / 2;
    }
    if cached.anchor.anchored_horizontally() {
        size.w = src.size.w;
    }
    if cached.anchor.anchored_vertically() {
        size.h = src.size.h;
    }
    (size.w.max(1), size.h.max(1)).into()
}

fn initial_configure_sent(surface: &WlSurface) -> bool {
    compositor::with_states(surface, |states| {
        states
            .data_map
            .get::<LayerSurfaceData>()
            .and_then(|d| d.lock().ok())
            .is_some_and(|a| a.initial_configure_sent)
    })
}

fn has_buffer(surface: &WlSurface) -> bool {
    with_renderer_surface_state(surface, |s| s.buffer().is_some()).unwrap_or(false)
}

fn resolve_output(state: &State, requested: Option<&WlOutput>) -> Option<(OutputId, Output)> {
    match requested {
        Some(wl) => state
            .outputs
            .output_by_resource(wl)
            .filter(|(id, _)| state.outputs.is_enabled(*id)),
        None => state
            .outputs
            .output_for_screen(state.core.current_screen())
            .or_else(|| {
                state
                    .outputs
                    .entries()
                    .iter()
                    .find(|e| e.is_enabled())
                    .map(|e| (e.id, e.output.clone()))
            }),
    }
}

fn send_preferred_state(output: &Output, root: &WlSurface) {
    let cur = output.current_scale();
    let scale = cur.integer_scale().max(1);
    let frac = cur.fractional_scale();
    let transform = output.current_transform();
    compositor::with_surface_tree_downward(
        root,
        (),
        |_, _, &()| TraversalAction::DoChildren(()),
        |surface, states, &()| {
            compositor::send_surface_state(surface, states, scale, transform);
            crate::proto::surface_ext::set_preferred_scale(states, frac);
        },
        |_, _, &()| true,
    );
}

/// Send the scale and transform of each layer surface's output to its tree and popups.
pub(crate) fn sync_preferred_state(state: &State) {
    for entry in state
        .proto
        .layer_shell
        .entries
        .iter()
        .filter(|e| e.is_alive())
    {
        crate::proto::surface_ext::with_popups(entry.layer.wl_surface(), &mut |surface| {
            send_preferred_state(&entry.output, surface);
        });
    }
}

fn sync_reserve(state: &mut State, output_id: OutputId, output: &Output) {
    let Some(screen) = state.outputs.screen_id_for(output_id) else {
        return;
    };
    let Some(full) = output_logical_rect(output) else {
        return;
    };
    let zone = layer_map_for_output(output).non_exclusive_zone();
    let struts = struts_from_zones(full, zone);
    if state.proto.layer_shell.reserves.get(&output_id) == Some(&(screen, struts)) {
        return;
    }
    state
        .proto
        .layer_shell
        .reserves
        .insert(output_id, (screen, struts));
    let effects = state.core.handle(Event::SetReserve {
        screen,
        source: ReserveSource::LayerShell,
        struts,
    });
    if !effects.is_empty() {
        xdg::apply(state, &effects);
        state.sync_surface_outputs();
        input::apply_effects(state, &effects);
        state.dirty = true;
    }
}

/// Return the topmost mapped `Top`/`Overlay` layer surface with `Exclusive` keyboard focus.
pub(crate) fn exclusive_focus_surface(state: &State) -> Option<WlSurface> {
    if state.core.is_locked() {
        return None;
    }
    for wanted in [WlrLayer::Overlay, WlrLayer::Top] {
        if let Some(entry) = state.proto.layer_shell.entries.iter().rev().find(|e| {
            e.mapped
                && e.is_alive()
                && state.outputs.is_enabled(e.output_id)
                && e.layer_kind() == wanted
                && e.interactive == KeyboardInteractivity::Exclusive
        }) {
            return Some(entry.layer.wl_surface().clone());
        }
    }
    None
}

/// Return true if an `Exclusive` layer surface currently blocks compositor key bindings.
pub(crate) fn has_exclusive_keyboard(state: &State) -> bool {
    exclusive_focus_surface(state).is_some()
}

/// Return true if `surface` belongs to a mapped layer surface with `OnDemand` interactivity.
pub(crate) fn is_on_demand_surface(state: &State, surface: &WlSurface) -> bool {
    if state.core.is_locked() {
        return false;
    }
    let mut root = surface.clone();
    while let Some(parent) = compositor::get_parent(&root) {
        root = parent;
    }
    state.proto.layer_shell.entries.iter().any(|e| {
        e.mapped
            && e.is_alive()
            && state.outputs.is_enabled(e.output_id)
            && e.interactive == KeyboardInteractivity::OnDemand
            && (e.layer.wl_surface() == &root
                || PopupManager::popups_for_surface(e.layer.wl_surface())
                    .any(|(p, _)| p.wl_surface() == &root))
    })
}

fn set_kb_focus(state: &mut State, target: Option<input::FocusTarget>) {
    let Some(kb) = state.seat.seat.get_keyboard() else {
        return;
    };
    if kb.current_focus() == target {
        return;
    }
    crate::proto::popup::dismiss_for_focus_change(state, target.as_ref().map(|t| t.surface()));
    let clear = target.is_none();
    kb.set_focus(state, target, SERIAL_COUNTER.next_serial());
    if clear {
        crate::proto::selection::clear_focus(&state.display, &state.seat.seat);
        state.seat.keyboard.cancel_repeat_if_idle();
    }
}

fn restore_keyboard_focus(state: &mut State) {
    if state.core.is_locked() {
        return;
    }
    if let Some(layer) = exclusive_focus_surface(state) {
        set_kb_focus(state, Some(input::FocusTarget::Wayland(layer)));
        return;
    }
    let cur = state
        .seat
        .seat
        .get_keyboard()
        .and_then(|kb| kb.current_focus());
    let still_valid = cur.as_ref().is_some_and(|t| {
        let s = t.surface();
        if state.windows.visible_top_down().any(|w| w.surface == s) {
            return true;
        }
        #[cfg(feature = "xwayland")]
        if state.xwayland.windows.is_visible_tree(s) {
            return true;
        }
        is_on_demand_surface(state, s)
    });
    if !still_valid {
        let win = state
            .windows
            .visible_top_down()
            .find(|w| w.focused)
            .map(|w| input::FocusTarget::Wayland(w.surface.clone()));
        set_kb_focus(state, win);
    }
}

pub(crate) fn is_visible(state: &State, root: &WlSurface) -> bool {
    state.proto.layer_shell.entries.iter().any(|entry| {
        entry.mapped
            && entry.is_alive()
            && entry.layer.wl_surface() == root
            && state.outputs.is_powered(entry.output_id)
    })
}

/// Return global logical placement and output rect for a popup owned by a mapped layer surface.
pub(crate) fn popup_bounds(state: &State, root: &WlSurface) -> Option<(Placement, Rect)> {
    let entry = state
        .proto
        .layer_shell
        .entries
        .iter()
        .find(|e| e.mapped && e.is_alive() && e.layer.wl_surface() == root)?;
    let geo = layer_map_for_output(&entry.output).layer_geometry(&entry.layer)?;
    let bbox_loc = entry.layer.bbox().loc;
    let origin = (geo.loc.x - bbox_loc.x, geo.loc.y - bbox_loc.y);
    let loc = entry.output.current_location();
    let out_size = output_logical_rect(&entry.output)?.size;
    let out_rect = Rect {
        x: loc.x,
        y: loc.y,
        size: OutputSize::new(out_size.w, out_size.h)?,
    };
    let size = OutputSize::new(geo.size.w.max(1), geo.size.h.max(1))?;
    Some((
        Placement {
            x: loc.x.saturating_add(origin.0),
            y: loc.y.saturating_add(origin.1),
            border: 0,
            size,
        },
        out_rect,
    ))
}

struct LayerPos {
    surface: WlSurface,
    local: (i32, i32),
    global: (i32, i32),
}

fn layer_items_for_slot(state: &State, output_id: OutputId, wanted: WlrLayer) -> Vec<LayerPos> {
    let Some(entry) = state
        .outputs
        .entries()
        .iter()
        .find(|e| e.id == output_id && e.is_enabled())
    else {
        return Vec::new();
    };
    let out_loc = entry.output.current_location();
    let map = layer_map_for_output(&entry.output);
    map.layers_on(wanted)
        .rev()
        .filter(|l| l.alive())
        .filter_map(|l| {
            let geo = map.layer_geometry(l)?;
            let bbox_loc = l.bbox().loc;
            let origin = (geo.loc.x - bbox_loc.x, geo.loc.y - bbox_loc.y);
            Some(LayerPos {
                surface: l.wl_surface().clone(),
                local: origin,
                global: (
                    out_loc.x.saturating_add(origin.0),
                    out_loc.y.saturating_add(origin.1),
                ),
            })
        })
        .collect()
}

/// Snapshot mapped layer surfaces on `output_id` in output-local logical coords for rendering.
pub(crate) fn render_items(state: &State, output_id: OutputId) -> Vec<render::LayerItem> {
    let mut items = Vec::new();
    for kind in [
        WlrLayer::Background,
        WlrLayer::Bottom,
        WlrLayer::Top,
        WlrLayer::Overlay,
    ] {
        let layer = to_render_layer(kind);
        for item in layer_items_for_slot(state, output_id, kind) {
            items.push(render::LayerItem {
                layer,
                surface: item.surface,
                origin: item.local,
            });
        }
    }
    items
}

/// Return mapped layer surfaces and their global logical origins across all outputs for `wanted`.
pub(crate) fn hit_targets(state: &State, wanted: render::Layer) -> Vec<(WlSurface, (i32, i32))> {
    let kind = match wanted {
        render::Layer::Background => WlrLayer::Background,
        render::Layer::Bottom => WlrLayer::Bottom,
        render::Layer::Top => WlrLayer::Top,
        render::Layer::Overlay => WlrLayer::Overlay,
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for entry in state.outputs.entries() {
        for item in layer_items_for_slot(state, entry.id, kind) {
            out.push((item.surface, item.global));
        }
    }
    out
}

/// Handle layer-surface commits, initial configure, map/unmap, reserve sync, and focus updates.
pub(crate) fn on_commit(state: &mut State, surface: &WlSurface) {
    let Some(idx) = state
        .proto
        .layer_shell
        .entries
        .iter()
        .position(|e| e.layer.wl_surface() == surface)
    else {
        return;
    };
    let (layer, output_id, output, was_mapped) = {
        let entry = match state.proto.layer_shell.entries.get(idx) {
            Some(e) if e.is_alive() => e,
            _ => return,
        };
        (
            entry.layer.clone(),
            entry.output_id,
            entry.output.clone(),
            entry.mapped,
        )
    };
    if !state.outputs.is_enabled(output_id) {
        return;
    }
    send_preferred_state(&output, surface);
    if !initial_configure_sent(surface) {
        let Some(full) = output_logical_rect(&output) else {
            return;
        };
        let zone = layer_map_for_output(&output).non_exclusive_zone();
        let cached = layer.cached_state();
        let size = initial_size(&cached, full, zone);
        layer
            .layer_surface()
            .with_pending_state(|s| s.size = Some(size));
        layer.layer_surface().send_configure();
        return;
    }
    let mapped = has_buffer(surface);
    let cached = layer.cached_state();
    let (kind, interactive) = (cached.layer, cached.keyboard_interactivity);
    let changed_focus = {
        let Some(entry) = state.proto.layer_shell.entries.get_mut(idx) else {
            return;
        };
        let prev = (entry.kind, entry.interactive);
        entry.mapped = mapped;
        entry.kind = kind;
        entry.interactive = interactive;
        was_mapped != mapped || prev != (kind, interactive)
    };
    if mapped {
        let mut map = layer_map_for_output(&output);
        if !was_mapped {
            let _ = map.map_layer(&layer);
        } else {
            map.arrange();
        }
        drop(map);
        sync_reserve(state, output_id, &output);
    } else if was_mapped {
        crate::proto::popup::dismiss_for_parent(state, surface);
        layer_map_for_output(&output).unmap_layer(&layer);
        sync_reserve(state, output_id, &output);
    }
    if changed_focus {
        restore_keyboard_focus(state);
    }
    state.dirty = true;
}

/// Rearrange all mapped layer surfaces and resync reserves after output geometry/count changes.
pub(crate) fn on_outputs_changed(state: &mut State) {
    let disabled_surfaces: Vec<WlSurface> = state
        .proto
        .layer_shell
        .entries
        .iter()
        .filter(|e| !state.outputs.is_enabled(e.output_id))
        .map(|e| e.layer.wl_surface().clone())
        .collect();
    for surface in disabled_surfaces {
        crate::proto::popup::dismiss_for_parent(state, &surface);
    }
    state
        .proto
        .layer_shell
        .reserves
        .retain(|id, _| state.outputs.is_enabled(*id));
    let entries: Vec<_> = state
        .outputs
        .entries()
        .iter()
        .filter(|e| e.is_enabled())
        .map(|e| (e.id, e.output.clone()))
        .collect();
    if entries.is_empty() {
        if !state.proto.layer_shell.reserves.is_empty() {
            state.proto.layer_shell.reserves.clear();
            let effects = state.core.handle(Event::SetReserve {
                screen: ScreenId(0),
                source: ReserveSource::LayerShell,
                struts: Struts::default(),
            });
            xdg::apply(state, &effects);
            state.sync_surface_outputs();
            input::apply_effects(state, &effects);
            state.dirty = true;
        }
        restore_keyboard_focus(state);
        return;
    }
    for (id, output) in entries {
        layer_map_for_output(&output).arrange();
        sync_reserve(state, id, &output);
    }
    restore_keyboard_focus(state);
}

/// Close and detach every layer surface belonging to a removed or disabled output.
pub(crate) fn on_output_removed(state: &mut State, output_id: OutputId, removed: &Output) {
    let mut detached = Vec::new();
    let mut i = 0;
    while i < state.proto.layer_shell.entries.len() {
        if state
            .proto
            .layer_shell
            .entries
            .get(i)
            .is_some_and(|e| e.output_id == output_id)
        {
            detached.push(state.proto.layer_shell.entries.remove(i));
        } else {
            i += 1;
        }
    }
    if !state.outputs.entries().is_empty() {
        state.proto.layer_shell.reserves.remove(&output_id);
    }
    if detached.is_empty() {
        return;
    }
    for entry in detached {
        let surface = entry.layer.wl_surface().clone();
        crate::proto::popup::dismiss_for_parent(state, &surface);
        entry.layer.layer_surface().send_close();
        layer_map_for_output(removed).unmap_layer(&entry.layer);
    }
    restore_keyboard_focus(state);
    state.dirty = true;
}

/// Drop dead layer surfaces, rearrange affected outputs, and restore focus.
pub(crate) fn cleanup(state: &mut State) {
    let mut dead = Vec::new();
    let mut i = 0;
    while i < state.proto.layer_shell.entries.len() {
        if state
            .proto
            .layer_shell
            .entries
            .get(i)
            .is_some_and(|e| !e.is_alive())
        {
            dead.push(state.proto.layer_shell.entries.remove(i));
        } else {
            i += 1;
        }
    }
    if dead.is_empty() {
        return;
    }
    let mut touched = Vec::new();
    for entry in dead {
        crate::proto::popup::dismiss_for_parent(state, entry.layer.wl_surface());
        layer_map_for_output(&entry.output).unmap_layer(&entry.layer);
        if !touched.iter().any(|(id, _)| *id == entry.output_id) {
            touched.push((entry.output_id, entry.output));
        }
    }
    for (id, output) in touched {
        sync_reserve(state, id, &output);
    }
    restore_keyboard_focus(state);
    state.dirty = true;
}

impl WlrLayerShellHandler for State {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.proto.layer_shell.shell
    }

    fn new_layer_surface(
        &mut self,
        surface: LayerSurface,
        output: Option<WlOutput>,
        kind: WlrLayer,
        namespace: String,
    ) {
        let Some((output_id, out)) = resolve_output(self, output.as_ref()) else {
            surface.send_close();
            return;
        };
        let layer = DesktopLayer::new(surface, namespace);
        self.proto.layer_shell.entries.push(LayerEntry {
            layer,
            output_id,
            output: out,
            mapped: false,
            kind,
            interactive: KeyboardInteractivity::None,
        });
    }

    fn new_popup(&mut self, parent: LayerSurface, popup: PopupSurface) {
        let mapped = self
            .proto
            .layer_shell
            .entries
            .iter()
            .any(|e| e.mapped && e.is_alive() && e.layer.wl_surface() == parent.wl_surface());
        if !mapped {
            popup.send_popup_done();
            return;
        }
        crate::proto::popup::attach_layer_popup(self, &popup);
    }

    fn layer_destroyed(&mut self, surface: LayerSurface) {
        let Some(pos) = self
            .proto
            .layer_shell
            .entries
            .iter()
            .position(|e| e.layer.wl_surface() == surface.wl_surface())
        else {
            return;
        };
        let entry = self.proto.layer_shell.entries.remove(pos);
        crate::proto::popup::dismiss_for_parent(self, surface.wl_surface());
        layer_map_for_output(&entry.output).unmap_layer(&entry.layer);
        sync_reserve(self, entry.output_id, &entry.output);
        restore_keyboard_focus(self);
        self.dirty = true;
    }
}

delegate_layer_shell!(State);

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::{display::tests::setup_with, headless::Headless, input, outputs::OutputSpec, seat};
    use qtile_core::{
        Core, LockState,
        keys::{KeyAction, KeyMatcher},
        layout::Layout,
    };
    use smithay::{
        backend::input::KeyState,
        input::keyboard::Keycode,
        reexports::{
            wayland_protocols::xdg::shell::client::{
                xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
            },
            wayland_protocols_wlr::layer_shell::v1::client::{
                zwlr_layer_shell_v1::{self, Layer as CLa},
                zwlr_layer_surface_v1::{self, Anchor as CAn, KeyboardInteractivity as CKi},
            },
            wayland_server::Display,
        },
    };
    use std::{error::Error, io::Write, os::unix::net::UnixStream};
    use wayland_client::{
        Connection, Dispatch, EventQueue, Proxy, QueueHandle,
        protocol::{
            wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_output, wl_registry, wl_seat,
            wl_shm, wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface,
        },
    };

    type TestResult = Result<(), Box<dyn Error>>;

    #[derive(Default)]
    struct Probe {
        comp: Option<wl_compositor::WlCompositor>,
        subcomp: Option<wl_subcompositor::WlSubcompositor>,
        shm: Option<wl_shm::WlShm>,
        seat: Option<wl_seat::WlSeat>,
        wm: Option<xdg_wm_base::XdgWmBase>,
        ls: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
        outputs: Vec<wl_output::WlOutput>,
        ls_serials: Vec<(u32, u32, u32)>,
        ls_closed: usize,
        xdg_serials: Vec<u32>,
        popup_done: usize,
        kb_focus: Option<wayland_client::backend::ObjectId>,
        kb_keys: Vec<u32>,
        syncs: usize,
    }

    macro_rules! noop {
        ($($t:ty),+) => { $(wayland_client::delegate_noop!(Probe: ignore $t);)+ };
    }
    noop!(
        wl_compositor::WlCompositor,
        wl_subcompositor::WlSubcompositor,
        wl_subsurface::WlSubsurface,
        wl_shm::WlShm,
        wl_shm_pool::WlShmPool,
        wl_buffer::WlBuffer,
        wl_surface::WlSurface,
        wl_seat::WlSeat,
        wl_output::WlOutput,
        xdg_wm_base::XdgWmBase,
        xdg_positioner::XdgPositioner,
        xdg_toplevel::XdgToplevel,
        zwlr_layer_shell_v1::ZwlrLayerShellV1
    );

    impl Dispatch<wl_registry::WlRegistry, ()> for Probe {
        fn event(
            s: &mut Self,
            r: &wl_registry::WlRegistry,
            e: wl_registry::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name,
                interface,
                version,
            } = e
            {
                match interface.as_str() {
                    "wl_compositor" => s.comp = Some(r.bind(name, version.min(6), qh, ())),
                    "wl_subcompositor" => s.subcomp = Some(r.bind(name, 1, qh, ())),
                    "wl_shm" => s.shm = Some(r.bind(name, 1, qh, ())),
                    "wl_seat" => s.seat = Some(r.bind(name, version.min(5), qh, ())),
                    "xdg_wm_base" => s.wm = Some(r.bind(name, version.min(6), qh, ())),
                    "zwlr_layer_shell_v1" => s.ls = Some(r.bind(name, version.min(4), qh, ())),
                    "wl_output" => s.outputs.push(r.bind(name, version.min(4), qh, ())),
                    _ => {}
                }
            }
        }
    }
    impl Dispatch<wl_callback::WlCallback, ()> for Probe {
        fn event(
            s: &mut Self,
            _: &wl_callback::WlCallback,
            e: wl_callback::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if matches!(e, wl_callback::Event::Done { .. }) {
                s.syncs += 1;
            }
        }
    }
    impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for Probe {
        fn event(
            s: &mut Self,
            _: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
            e: zwlr_layer_surface_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match e {
                zwlr_layer_surface_v1::Event::Configure {
                    serial,
                    width,
                    height,
                } => s.ls_serials.push((serial, width, height)),
                zwlr_layer_surface_v1::Event::Closed => s.ls_closed += 1,
                _ => {}
            }
        }
    }
    impl Dispatch<xdg_surface::XdgSurface, ()> for Probe {
        fn event(
            s: &mut Self,
            _: &xdg_surface::XdgSurface,
            e: xdg_surface::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_surface::Event::Configure { serial } = e {
                s.xdg_serials.push(serial);
            }
        }
    }
    impl Dispatch<xdg_popup::XdgPopup, ()> for Probe {
        fn event(
            s: &mut Self,
            _: &xdg_popup::XdgPopup,
            e: xdg_popup::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if matches!(e, xdg_popup::Event::PopupDone) {
                s.popup_done += 1;
            }
        }
    }
    impl Dispatch<wl_keyboard::WlKeyboard, ()> for Probe {
        fn event(
            s: &mut Self,
            _: &wl_keyboard::WlKeyboard,
            e: wl_keyboard::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match e {
                wl_keyboard::Event::Enter { surface, .. } => s.kb_focus = Some(surface.id()),
                wl_keyboard::Event::Leave { .. } => s.kb_focus = None,
                wl_keyboard::Event::Key {
                    key,
                    state: wayland_client::WEnum::Value(wl_keyboard::KeyState::Pressed),
                    ..
                } => s.kb_keys.push(key),
                _ => {}
            }
        }
    }

    struct Client {
        conn: Connection,
        q: EventQueue<Probe>,
        qh: QueueHandle<Probe>,
        p: Probe,
        _kb: wl_keyboard::WlKeyboard,
    }

    type TestLayer = (
        wl_surface::WlSurface,
        zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        wl_shm_pool::WlShmPool,
        wl_buffer::WlBuffer,
    );
    type TestWin = (
        wl_surface::WlSurface,
        xdg_surface::XdgSurface,
        xdg_toplevel::XdgToplevel,
        wl_shm_pool::WlShmPool,
        wl_buffer::WlBuffer,
    );
    struct LayerReq<'a> {
        layer: CLa,
        anchor: CAn,
        size: (u32, u32),
        zone: i32,
        ki: CKi,
        output: Option<&'a wl_output::WlOutput>,
        argb: u32,
    }

    impl Client {
        fn connect(d: &mut Display<State>, st: &mut State) -> Result<Self, Box<dyn Error>> {
            let (s, c) = UnixStream::pair()?;
            let mut dh = d.handle();
            st.insert_peer(&mut dh, s)?;
            let conn = Connection::from_socket(c)?;
            let mut q = conn.new_event_queue();
            let qh = q.handle();
            let mut p = Probe::default();
            let _ = conn.display().get_registry(&qh, ());
            pump(&conn, &mut q, &mut p, &qh, d, st)?;
            pump(&conn, &mut q, &mut p, &qh, d, st)?;
            let kb = p.seat.as_ref().unwrap().get_keyboard(&qh, ());
            let mut cli = Self {
                conn,
                q,
                qh,
                p,
                _kb: kb,
            };
            cli.sync(d, st)?;
            Ok(cli)
        }

        fn sync(&mut self, d: &mut Display<State>, st: &mut State) -> TestResult {
            pump(&self.conn, &mut self.q, &mut self.p, &self.qh, d, st)
        }

        fn solid(
            &self,
            w: i32,
            h: i32,
            argb: u32,
        ) -> (wl_shm_pool::WlShmPool, wl_buffer::WlBuffer) {
            use std::os::fd::AsFd;
            let len = (w * h * 4) as usize;
            let mut file = std::fs::File::from(
                rustix::fs::memfd_create("ls", rustix::fs::MemfdFlags::CLOEXEC).unwrap(),
            );
            let mut data = Vec::with_capacity(len);
            for _ in 0..(w * h) {
                data.extend_from_slice(&argb.to_le_bytes());
            }
            file.write_all(&data).unwrap();
            let pool =
                self.p
                    .shm
                    .as_ref()
                    .unwrap()
                    .create_pool(file.as_fd(), len as i32, &self.qh, ());
            let buf = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, &self.qh, ());
            (pool, buf)
        }

        fn map_layer(
            &mut self,
            d: &mut Display<State>,
            st: &mut State,
            req: LayerReq<'_>,
        ) -> Result<TestLayer, Box<dyn Error>> {
            let surf = self.p.comp.as_ref().unwrap().create_surface(&self.qh, ());
            let ls = self.p.ls.as_ref().unwrap().get_layer_surface(
                &surf,
                req.output,
                req.layer,
                "t".into(),
                &self.qh,
                (),
            );
            ls.set_anchor(req.anchor);
            ls.set_size(req.size.0, req.size.1);
            ls.set_exclusive_zone(req.zone);
            ls.set_keyboard_interactivity(req.ki);
            surf.commit();
            self.sync(d, st)?;
            let &(serial, cw, ch) = self.p.ls_serials.last().ok_or("no layer configure")?;
            ls.ack_configure(serial);
            let (pool, buf) = self.solid(cw.max(1) as i32, ch.max(1) as i32, req.argb);
            surf.attach(Some(&buf), 0, 0);
            surf.commit();
            self.sync(d, st)?;
            Ok((surf, ls, pool, buf))
        }

        fn map_win(
            &mut self,
            d: &mut Display<State>,
            st: &mut State,
            argb: u32,
        ) -> Result<TestWin, Box<dyn Error>> {
            let surf = self.p.comp.as_ref().unwrap().create_surface(&self.qh, ());
            let xdg = self
                .p
                .wm
                .as_ref()
                .unwrap()
                .get_xdg_surface(&surf, &self.qh, ());
            let top = xdg.get_toplevel(&self.qh, ());
            surf.commit();
            self.sync(d, st)?;
            let serial = *self.p.xdg_serials.last().ok_or("no xdg configure")?;
            xdg.ack_configure(serial);
            let (pool, buf) = self.solid(800, 600, argb);
            surf.attach(Some(&buf), 0, 0);
            surf.commit();
            self.sync(d, st)?;
            Ok((surf, xdg, top, pool, buf))
        }
    }

    fn pump(
        conn: &Connection,
        q: &mut EventQueue<Probe>,
        p: &mut Probe,
        qh: &QueueHandle<Probe>,
        d: &mut Display<State>,
        st: &mut State,
    ) -> TestResult {
        let target = p.syncs + 1;
        let _ = conn.display().sync(qh, ());
        for _ in 0..32 {
            let _ = conn.flush();
            crate::display::step(d, st)?;
            q.dispatch_pending(p)?;
            if let Some(g) = q.prepare_read() {
                let _ = g.read();
            }
            q.dispatch_pending(p)?;
            if p.syncs >= target {
                return Ok(());
            }
        }
        Err("layer_shell test sync timed out".into())
    }

    fn make_layouts() -> Vec<Layout> {
        vec![
            Layout::max(true, 0, [0; 4]),
            Layout::columns(std::num::NonZeroU32::new(2).unwrap(), 0, 0, [0; 4], [0; 4]),
        ]
    }

    fn state(sizes: &[OutputSize]) -> (Display<State>, State) {
        let core = Core::with_groups(
            sizes[0],
            [
                ("a".into(), make_layouts(), 0),
                ("b".into(), make_layouts(), 0),
            ],
        )
        .unwrap();
        let (d, mut st) = setup_with(core, None);
        for (i, &s) in sizes.iter().enumerate().skip(1) {
            let mut spec = OutputSpec::new(format!("out-{}", i + 1), "Headless", s);
            spec.location = (800 * i as i32, 0);
            st.add_output(spec);
        }
        (d, st)
    }

    #[test]
    fn exclusive_edges_shrink_restore_and_dedup_reserve() -> TestResult {
        let s = OutputSize::new(800, 600).unwrap();
        let (mut d, mut st) = state(&[s]);
        let mut c = Client::connect(&mut d, &mut st)?;
        let _w = c.map_win(&mut d, &mut st, 0xff112233)?;
        let orig = st.windows.visible_top_down().next().unwrap().placement;
        let cases = [
            (CAn::Top | CAn::Left | CAn::Right, (0, 40), (0, 40, 0, -40)),
            (
                CAn::Bottom | CAn::Left | CAn::Right,
                (0, 40),
                (0, 0, 0, -40),
            ),
            (CAn::Top | CAn::Bottom | CAn::Left, (40, 0), (40, 0, -40, 0)),
            (CAn::Top | CAn::Bottom | CAn::Right, (40, 0), (0, 0, -40, 0)),
        ];
        for (anchor, sz, (dx, dy, dw, dh)) in cases {
            let (surf, ls, _p, _b) = c.map_layer(
                &mut d,
                &mut st,
                LayerReq {
                    layer: CLa::Top,
                    anchor,
                    size: sz,
                    zone: 40,
                    ki: CKi::None,
                    output: None,
                    argb: 0xff00ff00,
                },
            )?;
            let moved = st.windows.visible_top_down().next().unwrap().placement;
            assert_eq!(
                (
                    moved.x,
                    moved.y,
                    moved.size.dimensions().0,
                    moved.size.dimensions().1
                ),
                (
                    orig.x + dx,
                    orig.y + dy,
                    orig.size.dimensions().0 + dw,
                    orig.size.dimensions().1 + dh
                ),
            );
            // Re-committing unchanged struts must not re-dirty Core.
            st.dirty = false;
            surf.commit();
            c.sync(&mut d, &mut st)?;
            assert!(
                !st.core
                    .handle(Event::SetReserve {
                        screen: ScreenId(0),
                        source: ReserveSource::LayerShell,
                        struts: *st
                            .proto
                            .layer_shell
                            .reserves
                            .values()
                            .next()
                            .map(|(_, s)| s)
                            .unwrap(),
                    })
                    .iter()
                    .any(|e| matches!(e, qtile_core::Effect::Place(..)))
            );
            ls.destroy();
            surf.destroy();
            c.sync(&mut d, &mut st)?;
            assert_eq!(
                st.windows.visible_top_down().next().unwrap().placement,
                orig
            );
        }
        Ok(())
    }

    #[test]
    fn four_layers_z_order_render_and_hit_test() -> TestResult {
        let s = OutputSize::new(800, 600).unwrap();
        let (mut d, mut st) = state(&[s]);
        let mut h = Headless::new_for(&st.outputs)?;
        let mut c = Client::connect(&mut d, &mut st)?;
        let _w = c.map_win(&mut d, &mut st, 0xff333333)?;
        let _bg = c.map_layer(
            &mut d,
            &mut st,
            LayerReq {
                layer: CLa::Background,
                anchor: CAn::Top | CAn::Left,
                size: (100, 100),
                zone: -1,
                ki: CKi::None,
                output: None,
                argb: 0xff110000,
            },
        )?;
        let _bt = c.map_layer(
            &mut d,
            &mut st,
            LayerReq {
                layer: CLa::Bottom,
                anchor: CAn::Top | CAn::Left,
                size: (80, 80),
                zone: -1,
                ki: CKi::None,
                output: None,
                argb: 0xff220000,
            },
        )?;
        let _tp = c.map_layer(
            &mut d,
            &mut st,
            LayerReq {
                layer: CLa::Top,
                anchor: CAn::Top | CAn::Left,
                size: (40, 40),
                zone: -1,
                ki: CKi::None,
                output: None,
                argb: 0xff440000,
            },
        )?;
        let _ov = c.map_layer(
            &mut d,
            &mut st,
            LayerReq {
                layer: CLa::Overlay,
                anchor: CAn::Top | CAn::Left,
                size: (20, 20),
                zone: -1,
                ki: CKi::None,
                output: None,
                argb: 0xff550000,
            },
        )?;
        h.present(&mut st)?;
        assert_eq!(h.pixel(10, 10)?, 0xff550000);
        assert_eq!(h.pixel(30, 30)?, 0xff440000);
        assert_eq!(h.pixel(60, 60)?, 0xff333333);
        assert_eq!(
            input::hit_test(&st, (10.0, 10.0).into())
                .0
                .unwrap()
                .target
                .surface()
                .id()
                .protocol_id(),
            _ov.0.id().protocol_id()
        );
        assert_eq!(
            input::hit_test(&st, (30.0, 30.0).into())
                .0
                .unwrap()
                .target
                .surface()
                .id()
                .protocol_id(),
            _tp.0.id().protocol_id()
        );
        assert_eq!(
            input::hit_test(&st, (60.0, 60.0).into()).1,
            Some(qtile_core::WindowId(1))
        );
        // Hiding the window (switching to empty group "b") reveals Bottom above Background.
        let _ = st
            .dispatch_command(
                &qtile_core::command::Target::Group(Some("b".into())),
                "toscreen",
                &[],
                &Default::default(),
                false,
            )
            .unwrap();
        h.present(&mut st)?;
        assert_eq!(h.pixel(60, 60)?, 0xff220000);
        assert_eq!(h.pixel(90, 90)?, 0xff110000);
        assert_eq!(
            input::hit_test(&st, (60.0, 60.0).into())
                .0
                .unwrap()
                .target
                .surface()
                .id()
                .protocol_id(),
            _bt.0.id().protocol_id()
        );
        assert_eq!(
            input::hit_test(&st, (90.0, 90.0).into())
                .0
                .unwrap()
                .target
                .surface()
                .id()
                .protocol_id(),
            _bg.0.id().protocol_id()
        );
        let _ = st.core.handle(Event::SessionLock(LockState::Locked));
        assert!(input::hit_test(&st, (10.0, 10.0).into()).0.is_none());
        assert!(exclusive_focus_surface(&st).is_none());
        Ok(())
    }

    #[test]
    fn keyboard_interactivity_and_layer_popup_and_output_destroy() -> TestResult {
        let s = OutputSize::new(800, 600).unwrap();
        let (mut d, mut st) = state(&[s, s]);
        let keys = KeyMatcher::new([(
            qtile_core::keys::KeyCombo::new(qtile_core::keys::Modifiers::EMPTY, "a"),
            vec![KeyAction::Command {
                target: qtile_core::command::Target::Root,
                name: "next_layout".into(),
                args: vec![],
                when_layouts: vec![],
            }],
        )]);
        st.seat.keys = keys;

        let mut c = Client::connect(&mut d, &mut st)?;
        let (w1, ..) = c.map_win(&mut d, &mut st, 0xff333333)?;
        assert_eq!(c.p.kb_focus.as_ref(), Some(&w1.id()));

        // Exclusive layer takes focus, blocks compositor binding, holds focus over new window.
        let (ex_s, ex_ls, _p1, _b1) = c.map_layer(
            &mut d,
            &mut st,
            LayerReq {
                layer: CLa::Top,
                anchor: CAn::Top | CAn::Left,
                size: (100, 40),
                zone: 0,
                ki: CKi::Exclusive,
                output: None,
                argb: 0xff00ff00,
            },
        )?;
        assert_eq!(c.p.kb_focus.as_ref(), Some(&ex_s.id()));
        let _w2 = c.map_win(&mut d, &mut st, 0xff444444)?;
        assert_eq!(c.p.kb_focus.as_ref(), Some(&ex_s.id()));
        seat::handle_key(&mut st, Keycode::new(38), KeyState::Pressed, 1);
        seat::handle_key(&mut st, Keycode::new(38), KeyState::Released, 2);
        c.sync(&mut d, &mut st)?;
        assert!(c.p.kb_keys.contains(&30));
        assert_eq!(st.core.active_group().unwrap().layout_index, 0);
        ex_ls.destroy();
        ex_s.destroy();
        c.sync(&mut d, &mut st)?;
        assert_eq!(c.p.kb_focus.as_ref(), Some(&_w2.0.id()));

        // OnDemand does not steal focus on map, allows bindings, gains focus on click, yields on click elsewhere.
        let (od_s, od_ls, _p2, _b2) = c.map_layer(
            &mut d,
            &mut st,
            LayerReq {
                layer: CLa::Top,
                anchor: CAn::Top | CAn::Left,
                size: (100, 40),
                zone: 0,
                ki: CKi::OnDemand,
                output: None,
                argb: 0xff0000ff,
            },
        )?;
        assert_eq!(c.p.kb_focus.as_ref(), Some(&_w2.0.id()));
        input::on_pointer_press(&mut st, (10.0, 10.0).into());
        c.sync(&mut d, &mut st)?;
        assert_eq!(c.p.kb_focus.as_ref(), Some(&od_s.id()));
        seat::handle_key(&mut st, Keycode::new(38), KeyState::Pressed, 3);
        seat::handle_key(&mut st, Keycode::new(38), KeyState::Released, 4);
        assert_eq!(st.core.active_group().unwrap().layout_index, 1);
        // Columns places w1 on left (0..400) and w2 on right (400..800).
        input::on_pointer_press(&mut st, (200.0, 200.0).into());
        c.sync(&mut d, &mut st)?;
        assert_eq!(c.p.kb_focus.as_ref(), Some(&w1.id()));
        // Clicking OnDemand then clicking the already-focused window yields focus back.
        input::on_pointer_press(&mut st, (10.0, 10.0).into());
        c.sync(&mut d, &mut st)?;
        assert_eq!(c.p.kb_focus.as_ref(), Some(&od_s.id()));
        input::on_pointer_press(&mut st, (200.0, 200.0).into());
        c.sync(&mut d, &mut st)?;
        assert_eq!(c.p.kb_focus.as_ref(), Some(&w1.id()));

        // Clicking a child wl_subsurface on an OnDemand layer grants, retains, and yields focus.
        let sub_s = c.p.comp.as_ref().unwrap().create_surface(&c.qh, ());
        let sub =
            c.p.subcomp
                .as_ref()
                .unwrap()
                .get_subsurface(&sub_s, &od_s, &c.qh, ());
        sub.set_desync();
        sub.set_position(50, 0);
        let (_sub_p, sub_b) = c.solid(40, 40, 0xff00ffff);
        sub_s.attach(Some(&sub_b), 0, 0);
        sub_s.commit();
        od_s.commit();
        c.sync(&mut d, &mut st)?;
        input::on_pointer_press(&mut st, (65.0, 20.0).into());
        c.sync(&mut d, &mut st)?;
        assert_eq!(c.p.kb_focus.as_ref(), Some(&sub_s.id()));
        input::on_pointer_press(&mut st, (65.0, 20.0).into());
        c.sync(&mut d, &mut st)?;
        assert_eq!(c.p.kb_focus.as_ref(), Some(&sub_s.id()));
        input::on_pointer_press(&mut st, (200.0, 200.0).into());
        c.sync(&mut d, &mut st)?;
        assert_eq!(c.p.kb_focus.as_ref(), Some(&w1.id()));

        // Layer popup attaches via layer.get_popup and dismisses when parent unmaps.
        let pos = c.p.wm.as_ref().unwrap().create_positioner(&c.qh, ());
        pos.set_size(50, 50);
        pos.set_anchor_rect(0, 0, 10, 10);
        let psurf = c.p.comp.as_ref().unwrap().create_surface(&c.qh, ());
        let pxdg = c.p.wm.as_ref().unwrap().get_xdg_surface(&psurf, &c.qh, ());
        let _pop = pxdg.get_popup(None, &pos, &c.qh, ());
        od_ls.get_popup(&_pop);
        psurf.commit();
        c.sync(&mut d, &mut st)?;
        od_ls.destroy();
        od_s.destroy();
        c.sync(&mut d, &mut st)?;
        assert_eq!(c.p.popup_done, 1);

        // Post-destroy commit on removed output 1 (test_layer_shell.py:147).
        let out2_id = st.outputs.entries()[1].id;
        let out2_wl = c.p.outputs[1].clone();
        let (o2_s, o2_ls, _p3, _b3) = c.map_layer(
            &mut d,
            &mut st,
            LayerReq {
                layer: CLa::Top,
                anchor: CAn::Top | CAn::Left | CAn::Right,
                size: (0, 40),
                zone: 40,
                ki: CKi::None,
                output: Some(&out2_wl),
                argb: 0xff00ff00,
            },
        )?;
        assert!(st.remove_output(out2_id));
        c.sync(&mut d, &mut st)?;
        assert_eq!(c.p.ls_closed, 1);
        o2_ls.set_margin(15, 0, 0, 0);
        o2_ls.set_exclusive_zone(55);
        o2_s.commit();
        c.sync(&mut d, &mut st)?;
        o2_ls.destroy();
        o2_s.destroy();
        c.sync(&mut d, &mut st)?;
        Ok(())
    }
}
