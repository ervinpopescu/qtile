//! XDG toplevel lifecycle, bounded configure serials and surface-to-ID ownership.
use crate::display::Peer;
use qtile_core::{Effect, WindowId, layout::Placement};
use smithay::{
    reexports::{
        wayland_protocols::xdg::shell::server::{
            xdg_surface::{self, XdgSurface},
            xdg_toplevel,
        },
        wayland_server::{Resource, backend::ObjectId, protocol::wl_surface::WlSurface},
    },
    utils::Serial,
    wayland::{
        compositor,
        shell::xdg::{ToplevelState, ToplevelSurface},
    },
};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    mem,
};

// shortcut: caps in-flight and pre-unmap stale configures at 32 each with no surface-count cap, add per-client limits in phase 2.
pub(crate) const MAX_PENDING_CONFIGURES: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Initial,
    Configuring,
    Configured,
    Mapped(WindowId),
}

pub(crate) enum Commit {
    None,
    Map(String),
    Unmap(WindowId),
}

pub(crate) enum Ack {
    Forward,
    Stale,
    Invalid,
    Unknown,
}

pub(crate) struct SceneWindow<'a> {
    pub(crate) id: WindowId,
    pub(crate) surface: &'a WlSurface,
    pub(crate) placement: Placement,
    pub(crate) origin: Option<(i32, i32)>,
    pub(crate) focused: bool,
}

struct Entry {
    toplevel: ToplevelSurface,
    xdg_surface: XdgSurface,
    phase: Phase,
    stale: VecDeque<Serial>,
    pending: VecDeque<Serial>,
    deferred_force: bool,
    title: String,
    placement: Option<Placement>,
    pending_geometry: bool,
    origin: Option<(i32, i32)>,
}

impl Entry {
    fn is_alive(&self) -> bool {
        let surface = self.toplevel.wl_surface();
        self.toplevel.alive()
            && surface.is_alive()
            && self.xdg_surface.is_alive()
            && !surface
                .client()
                .and_then(|c| c.get_data::<Peer>().map(Peer::is_dead))
                .unwrap_or(false)
    }

    /// Send at most one configure while keeping both our queue and Smithay's bounded.
    fn flush_configure(&mut self, force: bool) {
        if !self.is_alive() || self.phase == Phase::Initial {
            return;
        }
        self.deferred_force |= force;
        if self.pending.len() >= MAX_PENDING_CONFIGURES {
            return;
        }
        let serial = if mem::take(&mut self.deferred_force) {
            Some(self.toplevel.send_configure())
        } else {
            self.toplevel.send_pending_configure()
        };
        if let Some(serial) = serial {
            self.pending.push_back(serial);
        }
    }
}

fn set_activated(state: &mut ToplevelState, active: bool) {
    if active {
        state.states.set(xdg_toplevel::State::Activated);
    } else {
        state.states.unset(xdg_toplevel::State::Activated);
    }
}

#[derive(Default)]
pub(crate) struct Windows {
    entries: HashMap<ObjectId, Entry>,
    by_xdg: HashMap<ObjectId, ObjectId>,
    by_id: BTreeMap<WindowId, ObjectId>,
    order: Vec<WindowId>,
    focused: Option<WindowId>,
    pub(crate) pending_xdg: Option<XdgSurface>,
}

impl Windows {
    pub(crate) fn has_xdg(&self, xdg: &XdgSurface) -> bool {
        self.by_xdg.contains_key(&xdg.id())
    }

    pub(crate) fn contains_surface(&self, surface: &WlSurface) -> bool {
        self.entries.contains_key(&surface.id())
    }

    pub(crate) fn is_mapped(&self, surface: &WlSurface) -> bool {
        self.entries
            .get(&surface.id())
            .is_some_and(|e| e.is_alive() && matches!(e.phase, Phase::Mapped(_)))
    }

    pub(crate) fn id_for(&self, surface: &WlSurface) -> Option<WindowId> {
        let entry = self.entries.get(&surface.id())?;
        match entry.phase {
            Phase::Mapped(id) if entry.is_alive() => Some(id),
            _ => None,
        }
    }

    pub(crate) fn contains_id(&self, id: WindowId) -> bool {
        self.by_id.contains_key(&id)
    }

    /// Yield visible, live mapped windows in front-to-back stacking order.
    pub(crate) fn visible_top_down(&self) -> impl Iterator<Item = SceneWindow<'_>> {
        self.order.iter().rev().filter_map(|&id| {
            let entry = self.entries.get(self.by_id.get(&id)?)?;
            let placement = entry.placement?;
            entry.is_alive().then(|| SceneWindow {
                id,
                surface: entry.toplevel.wl_surface(),
                placement,
                origin: entry.origin,
                focused: self.focused == Some(id),
            })
        })
    }

    pub(crate) fn has_visible(&self) -> bool {
        self.visible_top_down().next().is_some()
    }

    pub(crate) fn is_visible_tree(&self, surface: &WlSurface) -> bool {
        if !surface.is_alive() {
            return false;
        }
        let mut root = surface.clone();
        while let Some(parent) = compositor::get_parent(&root) {
            root = parent;
        }
        self.entries
            .get(&root.id())
            .is_some_and(|entry| entry.is_alive() && entry.placement.is_some())
    }

    pub(crate) fn check_ack(&mut self, xdg: &XdgSurface, serial: Serial) -> Ack {
        let key = self.by_xdg.get(&xdg.id());
        let Some(entry) = key.and_then(|k| self.entries.get_mut(k)) else {
            return Ack::Unknown;
        };
        if let Some(pos) = entry.stale.iter().position(|&s| s == serial) {
            entry.stale.drain(..=pos);
            return Ack::Stale;
        }
        match entry.pending.contains(&serial) {
            true => Ack::Forward,
            false => Ack::Invalid,
        }
    }

    pub(crate) fn insert(
        &mut self,
        toplevel: ToplevelSurface,
        xdg_surface: XdgSurface,
        title: String,
    ) {
        let key = toplevel.wl_surface().id();
        self.by_xdg.insert(xdg_surface.id(), key.clone());
        self.entries.insert(
            key,
            Entry {
                toplevel,
                xdg_surface,
                phase: Phase::Initial,
                stale: VecDeque::new(),
                pending: VecDeque::new(),
                deferred_force: false,
                title,
                placement: None,
                pending_geometry: false,
                origin: None,
            },
        );
    }

    pub(crate) fn mark_geometry(&mut self, xdg: &XdgSurface) {
        let key = self.by_xdg.get(&xdg.id());
        if let Some(entry) = key.and_then(|k| self.entries.get_mut(k)) {
            entry.pending_geometry = true;
        }
    }

    pub(crate) fn set_title(&mut self, surface: &WlSurface, title: String) -> Option<WindowId> {
        let entry = self.entries.get_mut(&surface.id())?;
        entry.title = title;
        match entry.phase {
            Phase::Mapped(id) => Some(id),
            _ => None,
        }
    }

    pub(crate) fn request_configure(&mut self, surface: &WlSurface) {
        if let Some(entry) = self.entries.get_mut(&surface.id()) {
            entry.flush_configure(true);
        }
    }

    pub(crate) fn ack(&mut self, surface: &WlSurface, serial: Serial) {
        let Some(entry) = self.entries.get_mut(&surface.id()) else {
            return;
        };
        let Some(pos) = entry.pending.iter().position(|&s| s == serial) else {
            return;
        };
        entry.stale.clear();
        entry.pending.drain(..=pos);
        if entry.phase == Phase::Configuring {
            entry.phase = Phase::Configured;
        }
        entry.flush_configure(false);
    }

    pub(crate) fn commit(&mut self, surface: &WlSurface, has_buffer: bool) -> Commit {
        let Some(entry) = self.entries.get_mut(&surface.id()) else {
            return Commit::None;
        };
        if !entry.is_alive() {
            return Commit::None;
        }
        let active = matches!(entry.phase, Phase::Configured | Phase::Mapped(_));
        if has_buffer && active && mem::take(&mut entry.pending_geometry) {
            entry.origin = crate::render::clamp_geometry_origin(surface);
        }
        match (entry.phase, has_buffer) {
            (Phase::Initial | Phase::Configuring, true) => {
                entry.xdg_surface.post_error(
                    xdg_surface::Error::UnconfiguredBuffer,
                    "buffer committed before initial configure was acknowledged",
                );
                Commit::None
            }
            (Phase::Initial, false) => {
                entry.phase = Phase::Configuring;
                entry.flush_configure(true);
                Commit::None
            }
            (Phase::Configuring | Phase::Configured, false) | (Phase::Mapped(_), true) => {
                Commit::None
            }
            (Phase::Configured, true) => Commit::Map(entry.title.clone()),
            (Phase::Mapped(id), false) => {
                entry.phase = Phase::Initial;
                // Reaching Mapped required acking a fresh configure, so stale is empty.
                entry.stale = mem::take(&mut entry.pending);
                entry.deferred_force = false;
                entry.title.clear();
                entry.placement = None;
                entry.pending_geometry = false;
                entry.origin = None;
                self.detach(id);
                Commit::Unmap(id)
            }
        }
    }

    pub(crate) fn bind(&mut self, surface: &WlSurface, id: WindowId) {
        let key = surface.id();
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.phase = Phase::Mapped(id);
            self.by_id.insert(id, key);
            self.order.push(id);
        }
    }

    pub(crate) fn remove(&mut self, toplevel: &ToplevelSurface) -> Option<WindowId> {
        let key = toplevel.wl_surface().id();
        let same = self
            .entries
            .get(&key)
            .is_some_and(|e| e.toplevel.xdg_toplevel().id() == toplevel.xdg_toplevel().id());
        same.then(|| self.drop_entry(&key)).flatten()
    }

    pub(crate) fn drain_dead(&mut self) -> (Vec<WlSurface>, Vec<WindowId>) {
        let dead: Vec<WlSurface> = self
            .entries
            .values()
            .filter(|entry| !entry.is_alive())
            .map(|entry| entry.toplevel.wl_surface().clone())
            .collect();
        let mut retired: Vec<WindowId> = dead
            .iter()
            .filter_map(|surface| self.drop_entry(&surface.id()))
            .collect();
        retired.sort();
        (dead, retired)
    }

    /// Apply Core effects without holding Core, returning any new keyboard focus target.
    pub(crate) fn apply(&mut self, effects: &[Effect]) -> Option<Option<WlSurface>> {
        let mut focus_change = None;
        for effect in effects {
            match *effect {
                Effect::Hide(id) => {
                    if let Some(entry) = self.entry_mut(id) {
                        entry.placement = None;
                    }
                }
                Effect::Show(id, placement) | Effect::Place(id, placement) => {
                    let active = self.focused == Some(id);
                    if let Some(entry) = self.entry_mut(id) {
                        entry.placement = Some(placement);
                        if entry.is_alive() {
                            let size = placement.size.dimensions().into();
                            entry.toplevel.with_pending_state(|state| {
                                state.size = Some(size);
                                set_activated(state, active);
                            });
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
                    if prev != target {
                        for (id, active) in [(prev, false), (target, true)] {
                            if let Some(entry) = id.and_then(|id| self.entry_mut(id))
                                && entry.is_alive()
                            {
                                entry
                                    .toplevel
                                    .with_pending_state(|state| set_activated(state, active));
                            }
                        }
                    }
                    focus_change = Some(target.and_then(|id| {
                        let entry = self.entries.get(self.by_id.get(&id)?)?;
                        entry
                            .is_alive()
                            .then(|| entry.toplevel.wl_surface().clone())
                    }));
                }
                Effect::ReloadConfig
                | Effect::WarpPointer { .. }
                | Effect::SetIdleInhibited(_)
                | Effect::SetIdleTimers(_)
                | Effect::Close(_)
                | Effect::ChangeVt(_)
                | Effect::SyncWorkspaces
                | Effect::SyncToplevel(_)
                | Effect::Shutdown => {}
            }
        }
        // Coalesce Show/Place and Focus into one configure per changed toplevel.
        for id in &self.order {
            if let Some(entry) = self.by_id.get(id).and_then(|k| self.entries.get_mut(k)) {
                entry.flush_configure(false);
            }
        }
        focus_change
    }

    fn entry_mut(&mut self, id: WindowId) -> Option<&mut Entry> {
        let key = self.by_id.get(&id)?;
        self.entries.get_mut(key)
    }

    fn detach(&mut self, id: WindowId) {
        self.by_id.remove(&id);
        self.order.retain(|&w| w != id);
        if self.focused == Some(id) {
            self.focused = None;
        }
    }

    fn drop_entry(&mut self, key: &ObjectId) -> Option<WindowId> {
        let entry = self.entries.remove(key)?;
        self.by_xdg.remove(&entry.xdg_surface.id());
        if let Phase::Mapped(id) = entry.phase {
            self.detach(id);
            Some(id)
        } else {
            None
        }
    }
}

#[cfg(test)]
impl Windows {
    pub(crate) fn title(&self, id: WindowId) -> Option<&str> {
        Some(self.entries.get(self.by_id.get(&id)?)?.title.as_str())
    }

    pub(crate) fn is_visible(&self, id: WindowId) -> Option<bool> {
        Some(self.entries.get(self.by_id.get(&id)?)?.placement.is_some())
    }

    pub(crate) fn order(&self) -> &[WindowId] {
        &self.order
    }

    pub(crate) fn pending_len(&self, surface: &WlSurface) -> Option<usize> {
        Some(self.entries.get(&surface.id())?.pending.len())
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}
