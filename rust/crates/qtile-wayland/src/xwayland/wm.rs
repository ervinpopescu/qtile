//! X11 window tracking, metadata mapping, override-redirect layering, and `XwmHandler`.
use crate::{
    display::State,
    input::FocusTarget,
    render::{Layer, X11SceneWindow},
    xwayland,
};
use qtile_core::{Effect, Event, OutputSize, WindowId, WindowMeta, layout::Placement};
use qtile_ipc::events::EventKind;
use smithay::{
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    utils::{Logical, Rectangle},
    wayland::compositor,
    xwayland::{
        X11Surface, X11Wm, XwmHandler,
        xwm::{Reorder, ResizeEdge, WmWindowProperty, WmWindowType, X11Window, XwmId},
    },
};
use std::{collections::BTreeMap, io::Write, mem};

struct ManagedEntry {
    surface: Option<X11Surface>,
    wl: Option<WlSurface>,
    id: Option<WindowId>,
    placement: Option<Placement>,
    configured: Option<Rectangle<i32, Logical>>,
}

struct OverrideEntry {
    surface: X11Surface,
    wl: Option<WlSurface>,
}

fn override_placement(entry: &OverrideEntry) -> Option<Placement> {
    let geo = entry.surface.geometry();
    OutputSize::new(geo.size.w, geo.size.h).map(|size| Placement {
        x: geo.loc.x,
        y: geo.loc.y,
        border: 0,
        size,
    })
}

#[derive(Default)]
pub(crate) struct X11Windows {
    managed: BTreeMap<X11Window, ManagedEntry>,
    by_id: BTreeMap<WindowId, X11Window>,
    order: Vec<WindowId>,
    override_redirect: BTreeMap<X11Window, OverrideEntry>,
    or_order: Vec<X11Window>,
    focused: Option<WindowId>,
}

impl X11Windows {
    pub(crate) fn clear(&mut self) {
        self.managed.clear();
        self.by_id.clear();
        self.order.clear();
        self.override_redirect.clear();
        self.or_order.clear();
        self.focused = None;
    }

    pub(crate) fn drain_all(&mut self) -> (Vec<WindowId>, Vec<WlSurface>) {
        let mut ids: Vec<WindowId> = self.by_id.keys().copied().collect();
        ids.sort();
        let mut surfaces: Vec<WlSurface> =
            self.managed.values().filter_map(|e| e.wl.clone()).collect();
        surfaces.extend(self.override_redirect.values().filter_map(|e| e.wl.clone()));
        self.clear();
        (ids, surfaces)
    }

    pub(crate) fn is_visible_tree(&self, surface: &WlSurface) -> bool {
        if !surface.is_alive() {
            return false;
        }
        let mut root = surface.clone();
        while let Some(parent) = compositor::get_parent(&root) {
            root = parent;
        }
        let id = root.id();
        self.managed.values().any(|e| {
            e.placement.is_some()
                && e.wl.as_ref().is_some_and(|wl| wl.id() == id)
                && e.surface.as_ref().is_none_or(X11Surface::alive)
        }) || self
            .override_redirect
            .values()
            .any(|e| e.wl.as_ref().is_some_and(|wl| wl.id() == id) && e.surface.alive())
    }

    pub(crate) fn mapped_surfaces(&self) -> Vec<(&WlSurface, Option<Placement>)> {
        let mut out: Vec<_> = self
            .managed
            .values()
            .filter_map(|e| Some((e.wl.as_ref()?, e.placement)))
            .collect();
        for e in self.override_redirect.values() {
            if let Some(wl) = e.wl.as_ref() {
                out.push((wl, override_placement(e)));
            }
        }
        out
    }

    pub(crate) fn scene_windows(&self) -> Vec<X11SceneWindow<'_>> {
        let mut out = Vec::new();
        for &id in self.order.iter().rev() {
            let Some(entry) = self.entry(id) else {
                continue;
            };
            let (Some(wl), Some(placement)) = (entry.wl.as_ref(), entry.placement) else {
                continue;
            };
            if !wl.is_alive() || entry.surface.as_ref().is_some_and(|s| !s.alive()) {
                continue;
            }
            out.push(X11SceneWindow {
                id: Some(id),
                surface: wl,
                placement,
                focused: self.focused == Some(id),
                layer: Layer::Layout,
            });
        }
        for &win in self.or_order.iter().rev() {
            let Some(entry) = self.override_redirect.get(&win) else {
                continue;
            };
            let Some(wl) = entry.wl.as_ref().filter(|s| s.is_alive()) else {
                continue;
            };
            let Some(placement) = entry
                .surface
                .alive()
                .then(|| override_placement(entry))
                .flatten()
            else {
                continue;
            };
            out.push(X11SceneWindow {
                id: None,
                surface: wl,
                placement,
                focused: false,
                layer: Layer::BringToFront,
            });
        }
        out
    }

    pub(crate) fn hit_target(
        &self,
        is_override: bool,
        win_id: Option<WindowId>,
        wl: &WlSurface,
    ) -> Option<FocusTarget> {
        if is_override {
            let entry = self
                .override_redirect
                .values()
                .find(|e| e.wl.as_ref().is_some_and(|s| s.id() == wl.id()))?;
            return Some(FocusTarget::X11 {
                x11: Box::new(entry.surface.clone()),
                wl: entry.wl.clone()?,
            });
        }
        let xid = self.by_id.get(&win_id?)?;
        let entry = self.managed.get(xid)?;
        Some(FocusTarget::X11 {
            x11: Box::new(entry.surface.clone()?),
            wl: entry.wl.clone()?,
        })
    }

    fn untrack_id(&mut self, id: WindowId) {
        self.by_id.remove(&id);
        self.order.retain(|&w| w != id);
        if self.focused == Some(id) {
            self.focused = None;
        }
    }

    fn detach_managed(&mut self, win: X11Window) -> Option<WindowId> {
        let id = self.managed.remove(&win)?.id?;
        self.untrack_id(id);
        Some(id)
    }

    fn ensure_managed(&mut self, surface: X11Surface) -> &mut ManagedEntry {
        let win = surface.window_id();
        self.remove_override(win);
        let entry = self.managed.entry(win).or_insert(ManagedEntry {
            surface: Some(surface.clone()),
            wl: None,
            id: None,
            placement: None,
            configured: None,
        });
        entry.surface = Some(surface);
        entry
    }

    fn remove_override(&mut self, win: X11Window) {
        self.override_redirect.remove(&win);
        self.or_order.retain(|&w| w != win);
    }

    fn set_override(&mut self, surface: X11Surface, wl: Option<WlSurface>) {
        let win = surface.window_id();
        let kept_wl = wl.or_else(|| self.override_redirect.get(&win).and_then(|e| e.wl.clone()));
        self.override_redirect.insert(
            win,
            OverrideEntry {
                surface,
                wl: kept_wl,
            },
        );
        if !self.or_order.contains(&win) {
            self.or_order.push(win);
        }
    }

    fn meta_for(&self, surface: &X11Surface) -> WindowMeta {
        WindowMeta {
            title: non_empty(surface.title()),
            app_id: non_empty(surface.instance()),
            class: non_empty(surface.class()),
            role: Some(window_type_name(surface.window_type()).to_owned()),
            pid: surface.pid(),
            parent: surface
                .is_transient_for()
                .and_then(|p| self.managed.get(&p)?.id),
        }
    }

    pub(crate) fn apply(&mut self, effects: &[Effect]) -> Option<Option<FocusTarget>> {
        let mut focus_change = None;
        for effect in effects {
            match *effect {
                Effect::Hide(id) => {
                    if let Some(entry) = self.entry_mut(id) {
                        entry.placement = None;
                    }
                }
                Effect::Show(id, placement) | Effect::Place(id, placement) => {
                    if let Some(entry) = self.entry_mut(id) {
                        entry.placement = Some(placement);
                        let b = i32::try_from(placement.border).unwrap_or(0);
                        let (w, h) = placement.size.dimensions();
                        let rect = Rectangle::new(
                            (placement.x.saturating_add(b), placement.y.saturating_add(b)).into(),
                            (w, h).into(),
                        );
                        if entry.configured != Some(rect) {
                            entry.configured = Some(rect);
                            if let Some(surface) = entry.surface.as_ref() {
                                let _ = surface.configure(rect);
                            }
                        }
                    }
                }
                Effect::Raise(id) => {
                    if let Some(pos) = self.order.iter().position(|&w| w == id) {
                        self.order.remove(pos);
                        self.order.push(id);
                    }
                }
                Effect::Focus(target) => {
                    let prev = mem::replace(&mut self.focused, target);
                    let target_is_x11 = target.is_some_and(|id| self.by_id.contains_key(&id));
                    let prev_was_x11 = prev.is_some_and(|id| self.by_id.contains_key(&id));
                    if prev != target {
                        for (id, active) in [(prev, false), (target, true)] {
                            if let Some(surface) = id
                                .and_then(|id| self.entry(id))
                                .and_then(|e| e.surface.as_ref())
                            {
                                let _ = surface.set_activated(active);
                            }
                        }
                    }
                    if target_is_x11 {
                        focus_change = Some(target.and_then(|id| {
                            let entry = self.entry(id)?;
                            Some(FocusTarget::X11 {
                                x11: Box::new(entry.surface.clone()?),
                                wl: entry.wl.clone()?,
                            })
                        }));
                    } else if prev_was_x11 {
                        focus_change = Some(None);
                    }
                }
                Effect::Close(id) => {
                    if let Some(surface) = self.entry(id).and_then(|e| e.surface.as_ref()) {
                        let _ = surface.close();
                    }
                }
                Effect::ReloadConfig
                | Effect::WarpPointer { .. }
                | Effect::SetIdleInhibited(_)
                | Effect::SetIdleTimers(_)
                | Effect::ChangeVt(_)
                | Effect::SyncWorkspaces
                | Effect::SyncToplevel(_)
                | Effect::Shutdown => {}
            }
        }
        focus_change
    }

    fn entry(&self, id: WindowId) -> Option<&ManagedEntry> {
        self.managed.get(self.by_id.get(&id)?)
    }

    fn entry_mut(&mut self, id: WindowId) -> Option<&mut ManagedEntry> {
        self.managed.get_mut(self.by_id.get(&id)?)
    }

    #[cfg(test)]
    pub(crate) fn insert_fake_mapped(&mut self, win: X11Window, id: WindowId) {
        self.managed.insert(
            win,
            ManagedEntry {
                surface: None,
                wl: None,
                id: Some(id),
                placement: None,
                configured: None,
            },
        );
        self.by_id.insert(id, win);
        self.order.push(id);
    }
}

fn sync_meta(core: &mut qtile_core::Core, id: WindowId, clear_empty_title: bool, meta: WindowMeta) {
    // Clear title first because Core::set_title writes Some("") into meta.title.
    if clear_empty_title && meta.title.is_none() {
        core.set_title(id, String::new());
    }
    let _ = core.handle(Event::SetWindowMeta { window: id, meta });
}

fn non_empty(s: String) -> Option<String> {
    (!s.is_empty()).then_some(s)
}

/// Map Smithay's `WmWindowType` atoms to baseline `qw/xwayland-view.c` names.
pub(crate) fn window_type_name(kind: Option<WmWindowType>) -> &'static str {
    // shortcut: Smithay 0.7.1 omits dock, desktop, combo and dnd atoms; extend when exposed.
    match kind {
        Some(WmWindowType::Dialog) => "dialog",
        Some(WmWindowType::Utility) => "utility",
        Some(WmWindowType::Toolbar) => "toolbar",
        Some(WmWindowType::Menu | WmWindowType::PopupMenu) => "menu",
        Some(WmWindowType::Splash) => "splash",
        Some(WmWindowType::Tooltip) => "tooltip",
        Some(WmWindowType::Notification) => "notification",
        Some(WmWindowType::DropdownMenu) => "dropdown",
        Some(WmWindowType::Normal) | None => "normal",
    }
}

pub(crate) fn apply(state: &mut State, effects: &[Effect]) -> Option<Option<FocusTarget>> {
    state.xwayland.windows.apply(effects)
}

pub(crate) fn surface_associated(state: &mut State, wl_surface: WlSurface, surface: X11Surface) {
    let win = surface.window_id();
    if surface.is_override_redirect() {
        if let Some(id) = state.xwayland.windows.detach_managed(win) {
            xwayland::retire(state, id);
        }
        state
            .xwayland
            .windows
            .set_override(surface, Some(wl_surface));
        state.dirty = true;
        return;
    }
    let entry = state.xwayland.windows.ensure_managed(surface.clone());
    let already_mapped = entry.id.is_some();
    entry.wl = Some(wl_surface);
    if already_mapped {
        state.dirty = true;
        return;
    }
    let title = surface.title();
    let effects = state.core.handle(Event::Map(title));
    let new_id = effects.iter().find_map(|effect| match *effect {
        Effect::Show(id, _)
            if !state.windows.contains_id(id)
                && !state.xwayland.windows.by_id.contains_key(&id) =>
        {
            Some(id)
        }
        _ => None,
    });
    if let Some(id) = new_id {
        if let Some(entry) = state.xwayland.windows.managed.get_mut(&win) {
            entry.id = Some(id);
            state.xwayland.windows.by_id.insert(id, win);
            state.xwayland.windows.order.push(id);
        }
        let meta = state.xwayland.windows.meta_for(&surface);
        let _ = state.core.handle(Event::SetWindowMeta { window: id, meta });
        if let Some(log) = state.log.as_mut() {
            let line = format!("qtile: map {}\n", id.0);
            let _ = log.write_all(line.as_bytes());
        }
        let group = state.core.active_group().map(|g| g.name.clone());
        state.emit(EventKind::ClientManaged, Some(id.0), group, None);
    }
    crate::xdg::apply(state, &effects);
}

impl XwmHandler for State {
    #[allow(clippy::expect_used)] // X11Source only dispatches while wm is Some; shutdown drops wm first.
    fn xwm_state(&mut self, _xwm: XwmId) -> &mut X11Wm {
        self.xwayland
            .wm
            .as_mut()
            .expect("active X11Wm for live X11Source")
    }

    fn new_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.xwayland.windows.ensure_managed(window);
    }

    fn new_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.xwayland.windows.set_override(window, None);
    }

    fn map_window_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.xwayland.windows.ensure_managed(window.clone());
        let _ = window.set_mapped(true);
    }

    fn mapped_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
        let win = window.window_id();
        if let Some(id) = self.xwayland.windows.detach_managed(win) {
            xwayland::retire(self, id);
        }
        self.xwayland.windows.set_override(window, None);
        self.dirty = true;
    }

    fn unmapped_window(&mut self, _xwm: XwmId, window: X11Surface) {
        let win = window.window_id();
        self.xwayland.windows.remove_override(win);
        let removed_id = self.xwayland.windows.managed.get_mut(&win).and_then(|e| {
            e.wl = None;
            e.placement = None;
            e.configured = None;
            e.id.take()
        });
        if let Some(id) = removed_id {
            self.xwayland.windows.untrack_id(id);
            xwayland::retire(self, id);
        }
        self.dirty = true;
    }

    fn destroyed_window(&mut self, _xwm: XwmId, window: X11Surface) {
        let win = window.window_id();
        self.xwayland.windows.remove_override(win);
        if let Some(id) = self.xwayland.windows.detach_managed(win) {
            xwayland::retire(self, id);
        }
        self.dirty = true;
    }

    fn configure_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        _x: Option<i32>,
        _y: Option<i32>,
        _w: Option<u32>,
        _h: Option<u32>,
        _reorder: Option<Reorder>,
    ) {
        if window.is_override_redirect() {
            return;
        }
        let rect = self
            .xwayland
            .windows
            .managed
            .get(&window.window_id())
            .and_then(|e| e.configured);
        let _ = window.configure(rect);
    }

    fn configure_notify(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        _geometry: Rectangle<i32, Logical>,
        above: Option<X11Window>,
    ) {
        let win = window.window_id();
        if !self.xwayland.windows.override_redirect.contains_key(&win) {
            return;
        }
        self.xwayland.windows.or_order.retain(|&w| w != win);
        if let Some(pos) =
            above.and_then(|a| self.xwayland.windows.or_order.iter().position(|&w| w == a))
        {
            self.xwayland.windows.or_order.insert(pos + 1, win);
        } else {
            self.xwayland.windows.or_order.push(win);
        }
        self.dirty = true;
    }

    fn property_notify(&mut self, _xwm: XwmId, window: X11Surface, property: WmWindowProperty) {
        if !matches!(
            property,
            WmWindowProperty::Title
                | WmWindowProperty::Class
                | WmWindowProperty::WindowType
                | WmWindowProperty::TransientFor
                | WmWindowProperty::Pid
        ) {
            return;
        }
        let Some(id) = self
            .xwayland
            .windows
            .managed
            .get(&window.window_id())
            .and_then(|e| e.id)
        else {
            return;
        };
        let meta = self.xwayland.windows.meta_for(&window);
        sync_meta(
            &mut self.core,
            id,
            property == WmWindowProperty::Title,
            meta,
        );
    }

    fn resize_request(
        &mut self,
        _xwm: XwmId,
        _window: X11Surface,
        _button: u32,
        _resize_edge: ResizeEdge,
    ) {
    }

    fn move_request(&mut self, _xwm: XwmId, _window: X11Surface, _button: u32) {}

    fn disconnected(&mut self, _xwm: XwmId) {
        if !self.xwayland.shutting_down {
            eprintln!("qtile: Xwayland exited, cleaning up X11 windows");
        }
        xwayland::teardown(self);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn maps_window_type_atoms_to_baseline_names() {
        assert_eq!(window_type_name(Some(WmWindowType::Dialog)), "dialog");
        assert_eq!(window_type_name(Some(WmWindowType::Utility)), "utility");
        assert_eq!(window_type_name(Some(WmWindowType::Toolbar)), "toolbar");
        assert_eq!(window_type_name(Some(WmWindowType::Menu)), "menu");
        assert_eq!(window_type_name(Some(WmWindowType::PopupMenu)), "menu");
        assert_eq!(window_type_name(Some(WmWindowType::Splash)), "splash");
        assert_eq!(window_type_name(Some(WmWindowType::Tooltip)), "tooltip");
        assert_eq!(
            window_type_name(Some(WmWindowType::Notification)),
            "notification"
        );
        assert_eq!(
            window_type_name(Some(WmWindowType::DropdownMenu)),
            "dropdown"
        );
        assert_eq!(window_type_name(Some(WmWindowType::Normal)), "normal");
        assert_eq!(window_type_name(None), "normal");
    }

    #[test]
    fn empty_title_update_clears_core_title_and_meta() {
        let mut core = qtile_core::Core::new(OutputSize::new(800, 600).unwrap());
        let effects = core.handle(Event::Map("xterm".into()));
        let id = effects
            .iter()
            .find_map(|e| match *e {
                Effect::Show(id, _) => Some(id),
                _ => None,
            })
            .unwrap();
        assert_eq!(core.title(id), Some("xterm"));
        sync_meta(&mut core, id, true, WindowMeta::default());
        assert_eq!(core.title(id), Some(""));
        assert_eq!(core.window_meta(id).and_then(|m| m.title.as_deref()), None);
    }

    #[test]
    fn override_redirect_stays_out_of_core_and_managed_unmap_detaches() {
        let mut windows = X11Windows::default();
        windows.insert_fake_mapped(7, WindowId(42));
        assert_eq!(windows.by_id.get(&WindowId(42)), Some(&7));
        assert_eq!(windows.detach_managed(7), Some(WindowId(42)));
        assert!(windows.by_id.is_empty());
        assert!(windows.order.is_empty());
        assert!(windows.override_redirect.is_empty());
    }
}
