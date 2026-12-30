use crate::OutputSize;
use crate::backend::{Capabilities, OutputInfo, WindowMeta};
use crate::geom::{Rect, ReserveSource, Struts};
use crate::idle::{IdleState, InhibitorId, InhibitorKind};
use crate::layout::{Layout, Placement};
use crate::screen::{self, Screen};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LockState {
    #[default]
    Unlocked,
    Locked,
    Crashed,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct WindowState {
    pub fullscreen: bool,
    pub maximized: bool,
    pub minimized: bool,
    pub urgent: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct WindowId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct GroupId(pub(crate) u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct ScreenId(pub u32);

pub enum Event {
    Map(String),
    Focus {
        window: WindowId,
        warp: bool,
    },
    FocusScreen(ScreenId),
    Remove(WindowId),
    Resize(OutputSize),
    SyncOutputs(Vec<OutputInfo>),
    SetReserve {
        screen: ScreenId,
        source: ReserveSource,
        struts: Struts,
    },
    ToScreen {
        group: GroupId,
        screen: Option<ScreenId>,
    },
    /// Move a window from the active group. Ignore stale or off-screen sources.
    ToGroup {
        window: WindowId,
        group: GroupId,
        switch_group: bool,
    },
    Up,
    Down,
    Left,
    Right,
    ToggleSplit,
    SwapColumnLeft,
    SwapColumnRight,
    NextLayout,
    PrevLayout,
    SessionLock(LockState),
    AddInhibitor {
        id: InhibitorId,
        kind: InhibitorKind,
    },
    RemoveInhibitor(InhibitorId),
    IdleTimeout {
        seconds: u32,
    },
    IdleResume,
    AddGroup {
        name: String,
        screen_affinity: Option<usize>,
    },
    RemoveGroup(GroupId),
    SetWindowMeta {
        window: WindowId,
        meta: WindowMeta,
    },
    RequestClose(WindowId),
    SetWindowState {
        window: WindowId,
        state: WindowState,
    },
    Shutdown,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    Hide(WindowId),
    Show(WindowId, Placement),
    Place(WindowId, Placement),
    Raise(WindowId),
    Focus(Option<WindowId>),
    WarpPointer { x: i32, y: i32 },
    ReloadConfig,
    SetIdleInhibited(bool),
    SetIdleTimers(Vec<u32>),
    Close(WindowId),
    ChangeVt(u32),
    SyncWorkspaces,
    SyncToplevel(WindowId),
    Shutdown,
}

#[derive(Serialize)]
struct Window {
    title: String,
    group: GroupId,
    visible: bool,
    placement: Option<Placement>,
    meta: WindowMeta,
    state: WindowState,
}

#[derive(Default, Serialize)]
pub struct Group {
    pub name: String,
    pub layouts: Vec<Layout>,
    pub layout_index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screen_affinity: Option<usize>,
    pub members: Vec<WindowId>,
    pub focus_history: Vec<WindowId>,
}

impl Group {
    pub(crate) fn new(name: String, layouts: Vec<Layout>, layout_index: usize) -> Self {
        Self {
            name,
            layouts,
            layout_index,
            ..Self::default()
        }
    }

    fn add(&mut self, id: WindowId) {
        let old = self.focus_history.last().copied();
        for layout in &mut self.layouts {
            layout.add(id, old);
        }
        self.members.push(id);
        self.focus_history.push(id);
    }

    fn focus(&mut self, id: WindowId) {
        self.focus_history.retain(|&w| w != id);
        self.focus_history.push(id);
        for layout in &mut self.layouts {
            layout.focus(id);
        }
    }

    fn remove(&mut self, id: WindowId) {
        let focused = self.focus_history.last() == Some(&id);
        self.members.retain(|&w| w != id);
        self.focus_history.retain(|&w| w != id);
        let mut fallback = None;
        for (i, layout) in self.layouts.iter_mut().enumerate() {
            if let Some(next) = layout.remove(id)
                && i == self.layout_index
                && focused
            {
                fallback = Some(next);
            }
        }
        if let Some(next) = fallback {
            self.focus(next);
        }
    }
}

#[derive(Serialize)]
pub struct Core {
    #[serde(skip)]
    last_id: u64,
    #[serde(skip)]
    capabilities: Capabilities,
    current_screen: ScreenId,
    lock_state: LockState,
    idle: IdleState,
    screens: BTreeMap<ScreenId, Screen>,
    groups: BTreeMap<GroupId, Group>,
    windows: BTreeMap<WindowId, Window>,
}

impl Core {
    pub fn new(size: OutputSize) -> Self {
        Self::with_layout(size, Layout::max(true, 0, [0; 4]))
    }

    pub fn layouts(&self) -> &[Layout] {
        self.active_group().map_or(&[], |g| &g.layouts)
    }

    pub fn layout_index(&self) -> usize {
        self.active_group().map_or(0, |g| g.layout_index)
    }

    pub fn layout(&self) -> Option<&Layout> {
        self.layouts().get(self.layout_index())
    }

    pub fn title(&self, id: WindowId) -> Option<&str> {
        self.windows.get(&id).map(|w| w.title.as_str())
    }

    /// Update a live window's title. Ignore retired or unknown IDs.
    pub fn set_title(&mut self, id: WindowId, title: String) {
        if let Some(win) = self.windows.get_mut(&id) {
            win.meta.title = Some(title.clone());
            win.title = title;
        }
    }

    pub fn set_capabilities(&mut self, capabilities: Capabilities) {
        self.capabilities = capabilities;
    }

    pub fn lock_state(&self) -> LockState {
        self.lock_state
    }

    pub fn is_locked(&self) -> bool {
        self.lock_state != LockState::Unlocked
    }

    pub fn idle_state(&self) -> &IdleState {
        &self.idle
    }

    pub fn window_meta(&self, id: WindowId) -> Option<&WindowMeta> {
        Some(&self.windows.get(&id)?.meta)
    }

    pub fn window_state(&self, id: WindowId) -> Option<WindowState> {
        Some(self.windows.get(&id)?.state)
    }

    /// Replace configured idle timers (sorted, deduplicated, positive seconds).
    pub fn set_idle_timers(&mut self, timers: Vec<u32>) -> Vec<Effect> {
        self.idle
            .set_timers(timers)
            .map(Effect::SetIdleTimers)
            .into_iter()
            .collect()
    }

    pub fn placement(&self, id: WindowId) -> Option<(Placement, bool)> {
        let w = self.windows.get(&id)?;
        Some((w.placement?, w.visible))
    }

    pub fn with_layout(size: OutputSize, layout: Layout) -> Self {
        let group = Group::new("a".into(), vec![layout], 0);
        Self::start(size, BTreeMap::from([(GroupId(0), group)]))
    }

    pub fn with_layouts(size: OutputSize, layouts: Vec<Layout>, index: usize) -> Option<Self> {
        Self::with_groups(size, [("a".into(), layouts, index)])
    }

    pub fn with_groups(
        size: OutputSize,
        specs: impl IntoIterator<Item = (String, Vec<Layout>, usize)>,
    ) -> Option<Self> {
        Some(Self::start(size, Self::parse_groups(specs).ok()?))
    }

    fn parse_groups(
        specs: impl IntoIterator<Item = (String, Vec<Layout>, usize)>,
    ) -> Result<BTreeMap<GroupId, Group>, &'static str> {
        let mut groups = BTreeMap::new();
        let mut names = std::collections::BTreeSet::new();
        for (i, (name, layouts, layout_index)) in specs.into_iter().enumerate() {
            layouts.get(layout_index).ok_or("invalid layout index")?;
            let name = name.trim().to_owned();
            if name.is_empty() {
                return Err("empty group name");
            }
            if !names.insert(name.clone()) {
                return Err("duplicate group name");
            }
            let id = GroupId(u32::try_from(i).map_err(|_| "too many groups")?);
            groups.insert(id, Group::new(name, layouts, layout_index));
        }
        if groups.is_empty() {
            return Err("empty groups");
        }
        Ok(groups)
    }

    /// Replace group definitions atomically, keeping all windows and rejecting
    /// invalid specs or removal of occupied groups without mutating `self`.
    pub fn reload_groups(
        &mut self,
        specs: impl IntoIterator<Item = (String, Vec<Layout>, usize)>,
    ) -> Result<Vec<Effect>, &'static str> {
        let mut new_groups = Self::parse_groups(specs)?;
        let old_ids: BTreeMap<&str, GroupId> = self
            .groups
            .iter()
            .map(|(&id, g)| (g.name.as_str(), id))
            .collect();
        let mut id_map = BTreeMap::new();
        for (&new_id, new_group) in &new_groups {
            if let Some(&old_id) = old_ids.get(new_group.name.as_str()) {
                id_map.insert(old_id, new_id);
            }
        }
        if self
            .groups
            .iter()
            .any(|(old_id, g)| !g.members.is_empty() && !id_map.contains_key(old_id))
        {
            return Err("cannot remove occupied group");
        }
        for (&old_id, &new_id) in &id_map {
            if let (Some(old_group), Some(new_group)) =
                (self.groups.get(&old_id), new_groups.get_mut(&new_id))
            {
                for &win in &old_group.members {
                    new_group.add(win);
                }
                for &win in &old_group.focus_history {
                    new_group.focus(win);
                }
            }
        }
        let new_windows = self
            .windows
            .iter()
            .map(|(&win_id, win)| {
                let group = id_map
                    .get(&win.group)
                    .copied()
                    .ok_or("cannot remove occupied group")?;
                Ok((
                    win_id,
                    Window {
                        title: win.title.clone(),
                        group,
                        visible: win.visible,
                        placement: win.placement,
                        meta: win.meta.clone(),
                        state: win.state,
                    },
                ))
            })
            .collect::<Result<BTreeMap<_, _>, &'static str>>()?;
        let mut used_groups = BTreeSet::new();
        let mut new_screens = BTreeMap::new();
        for (&screen_id, screen) in &self.screens {
            let group = id_map
                .get(&screen.group)
                .copied()
                .filter(|g| !used_groups.contains(g))
                .or_else(|| {
                    screen::find_available_group(&new_groups, &used_groups, screen_id.0 as usize)
                })
                .unwrap_or_else(|| {
                    screen::add_autogen_group(&mut new_groups, screen_id.0 as usize)
                });
            used_groups.insert(group);
            let previous = screen
                .previous
                .and_then(|prev| id_map.get(&prev).copied())
                .filter(|&prev| prev != group);
            new_screens.insert(
                screen_id,
                Screen {
                    output: screen.output.clone(),
                    rect: screen.rect,
                    reserves: screen.reserves.clone(),
                    group,
                    previous,
                },
            );
        }
        let prev: BTreeMap<_, _> = self
            .screens
            .iter()
            .filter_map(|(&sid, s)| {
                let g = self.groups.get(&s.group)?;
                let focus = g.focus_history.last().copied();
                let was_raising = g
                    .layouts
                    .get(g.layout_index)
                    .is_some_and(|l| l.arrange(s.usable_rect().size, focus).raise.is_some());
                // Force a raise when switching into a layered layout at the same index.
                let new_id = id_map.get(&s.group).copied().filter(|_| was_raising)?;
                Some((sid, (new_id, g.layout_index, focus)))
            })
            .collect();
        let old = self.focus();
        self.groups = new_groups;
        self.windows = new_windows;
        self.screens = new_screens;
        Ok(self.arrange(&prev, old))
    }

    fn start(size: OutputSize, groups: BTreeMap<GroupId, Group>) -> Self {
        let rect = Rect { x: 0, y: 0, size };
        Self {
            last_id: 0,
            capabilities: Capabilities::default(),
            current_screen: ScreenId(0),
            lock_state: LockState::Unlocked,
            idle: IdleState::default(),
            screens: BTreeMap::from([(ScreenId(0), Screen::new(GroupId(0), rect, None))]),
            groups,
            windows: BTreeMap::new(),
        }
    }

    fn sync_idle(&mut self, effects: &mut Vec<Effect>) {
        let windows = &self.windows;
        if let Some(inhibited) = self.idle.sync(self.lock_state, |id| {
            windows.get(&id).is_some_and(|w| w.visible)
        }) {
            effects.push(Effect::SetIdleInhibited(inhibited));
        }
    }

    fn push_sync_workspaces(&self, effects: &mut Vec<Effect>) {
        if self.capabilities.workspace_export {
            effects.push(Effect::SyncWorkspaces);
        }
    }

    fn add_group(&mut self, name: String, screen_affinity: Option<usize>) -> Vec<Effect> {
        let name = name.trim().to_owned();
        if name.is_empty() || self.groups.values().any(|g| g.name == name) {
            return vec![];
        }
        let Some(next) = self
            .groups
            .keys()
            .next_back()
            .map_or(Some(0), |id| id.0.checked_add(1))
        else {
            return vec![];
        };
        // shortcut: dynamic groups use default Max; clone empty configured layout list when Core stores it.
        let mut group = Group::new(name, vec![Layout::max(true, 0, [0; 4])], 0);
        group.screen_affinity = screen_affinity;
        self.groups.insert(GroupId(next), group);
        let mut effects = Vec::new();
        self.push_sync_workspaces(&mut effects);
        effects
    }

    fn remove_group(&mut self, id: GroupId) -> Vec<Effect> {
        if !self.groups.contains_key(&id) || self.groups.len() <= self.screens.len() {
            return vec![];
        }
        let prev = self.screen_snapshots();
        let Some(&(_, _, old)) = prev.get(&self.current_screen) else {
            return vec![];
        };
        let shown = self.is_group_visible(id);
        let target = self
            .groups
            .keys()
            .copied()
            .find(|&gid| gid != id && (!shown || !self.is_group_visible(gid)));
        let Some(target) = target else {
            return vec![];
        };
        let Some(removed) = self.groups.remove(&id) else {
            return vec![];
        };
        if let Some(dest) = self.groups.get_mut(&target) {
            for win_id in removed.members {
                dest.add(win_id);
                if let Some(win) = self.windows.get_mut(&win_id) {
                    win.group = target;
                }
            }
            for win_id in removed.focus_history {
                dest.focus(win_id);
            }
        }
        for screen in self.screens.values_mut() {
            if screen.group == id {
                screen.group = target;
            }
            if screen.previous == Some(id) || screen.previous == Some(screen.group) {
                screen.previous = None;
            }
        }
        let mut effects = self.arrange(&prev, old);
        self.push_sync_workspaces(&mut effects);
        effects
    }

    pub fn current_screen(&self) -> ScreenId {
        self.current_screen
    }

    pub fn set_group_affinity(&mut self, group: GroupId, screen_affinity: Option<usize>) {
        if let Some(g) = self.groups.get_mut(&group) {
            g.screen_affinity = screen_affinity;
        }
    }

    pub(crate) fn current_screen_index(&self) -> usize {
        self.screens
            .keys()
            .position(|&id| id == self.current_screen)
            .unwrap_or(0)
    }

    pub(crate) fn target(&self, name: Option<&str>, toggle: bool) -> Result<GroupId, &'static str> {
        self.target_on(self.current_screen, name, toggle)
    }

    pub(crate) fn target_on(
        &self,
        screen_id: ScreenId,
        name: Option<&str>,
        toggle: bool,
    ) -> Result<GroupId, &'static str> {
        let screen = self.screens.get(&screen_id).ok_or("no screen")?;
        let mut id = screen.group;
        if let Some(name) = name {
            let found = self.groups.iter().find(|(_, g)| g.name == name);
            id = *found.ok_or("unknown group")?.0;
        }
        if toggle && id == screen.group {
            return Ok(screen.previous.unwrap_or(id));
        }
        Ok(id)
    }

    pub fn is_group_visible(&self, id: GroupId) -> bool {
        self.screens.values().any(|s| s.group == id)
    }

    fn screen_id_for_group(&self, id: GroupId) -> Option<ScreenId> {
        self.screens
            .iter()
            .find(|(_, screen)| screen.group == id)
            .map(|(&screen_id, _)| screen_id)
    }

    fn select_group(&mut self, screen_id: ScreenId, target: GroupId) -> bool {
        let Some(old_group) = self.screens.get(&screen_id).map(|s| s.group) else {
            return false;
        };
        if old_group == target {
            return false;
        }
        if let Some(other_id) = self.screen_id_for_group(target)
            && other_id != screen_id
            && let Some(other) = self.screens.get_mut(&other_id)
        {
            other.select(old_group);
        }
        if let Some(screen) = self.screens.get_mut(&screen_id) {
            screen.select(target);
        }
        true
    }

    pub(crate) fn screen_id_at(&self, index: usize) -> Option<ScreenId> {
        self.screens.keys().nth(index).copied()
    }

    pub(crate) fn reconfigure_screens(&mut self) -> Vec<Effect> {
        let outputs: Vec<_> = self
            .screens
            .values()
            .filter_map(|s| s.output.clone())
            .collect();
        if outputs.is_empty() {
            return vec![];
        }
        self.handle(Event::SyncOutputs(outputs))
    }

    fn screen_snapshots(&self) -> BTreeMap<ScreenId, (GroupId, usize, Option<WindowId>)> {
        self.screens
            .iter()
            .filter_map(|(&sid, screen)| {
                let group = self.groups.get(&screen.group)?;
                Some((
                    sid,
                    (
                        screen.group,
                        group.layout_index,
                        group.focus_history.last().copied(),
                    ),
                ))
            })
            .collect()
    }

    /// Iterate over groups in ascending [`GroupId`] order.
    pub fn group_entries(&self) -> impl Iterator<Item = (GroupId, &Group)> + '_ {
        self.groups.iter().map(|(&id, g)| (id, g))
    }

    pub(crate) fn group_id_by_name(&self, name: &str) -> Option<GroupId> {
        self.groups
            .iter()
            .find(|(_, g)| g.name == name)
            .map(|(&id, _)| id)
    }

    pub(crate) fn group_by_id(&self, id: GroupId) -> Option<&Group> {
        self.groups.get(&id)
    }

    pub fn active_group_id(&self) -> Option<GroupId> {
        Some(self.screens.get(&self.current_screen)?.group)
    }

    pub(crate) fn screen_info_data(&self, index: usize) -> Option<(GroupId, Rect)> {
        let id = ScreenId(u32::try_from(index).ok()?);
        let screen = self.screens.get(&id)?;
        Some((screen.group, screen.rect))
    }

    pub(crate) fn screen_for_group(&self, id: GroupId) -> Option<usize> {
        self.screens
            .iter()
            .find(|(_, screen)| screen.group == id)
            .map(|(screen_id, _)| screen_id.0 as usize)
    }

    pub(crate) fn screen_count(&self) -> usize {
        self.screens.len()
    }

    pub(crate) fn window_ids(&self) -> impl Iterator<Item = WindowId> + '_ {
        self.windows.keys().copied()
    }

    pub(crate) fn window_group(&self, id: WindowId) -> Option<GroupId> {
        Some(self.windows.get(&id)?.group)
    }

    pub(crate) fn window_info_data(
        &self,
        id: WindowId,
    ) -> Option<(&str, &str, bool, Option<Placement>)> {
        let win = self.windows.get(&id)?;
        let group = self.groups.get(&win.group)?;
        Some((&win.title, &group.name, win.visible, win.placement))
    }

    pub(crate) fn cycle_layout(&mut self, id: GroupId, back: bool) -> Vec<Effect> {
        if self.active_group_id() == Some(id) {
            let event = if back {
                Event::PrevLayout
            } else {
                Event::NextLayout
            };
            return self.handle(event);
        }
        let prev = self.screen_snapshots();
        let old = self.focus();
        if let Some(group) = self.groups.get_mut(&id) {
            group.layout_index =
                crate::layout::cycle(group.layout_index, group.layouts.len(), back);
        }
        if self.is_group_visible(id) {
            self.arrange(&prev, old)
        } else {
            vec![]
        }
    }

    pub(crate) fn move_to_group(
        &mut self,
        window: WindowId,
        target: GroupId,
        switch_group: bool,
    ) -> Vec<Effect> {
        let Some(active) = self.active_group_id() else {
            return vec![];
        };
        let Some(origin) = self.window_group(window) else {
            return vec![];
        };
        if origin == active {
            return self.handle(Event::ToGroup {
                window,
                group: target,
                switch_group,
            });
        }
        if origin == target || !self.groups.contains_key(&target) {
            return vec![];
        }
        let prev = self.screen_snapshots();
        let old = self.focus();
        let touched_visible = self.is_group_visible(origin) || self.is_group_visible(target);
        if let Some(owner) = self.groups.get_mut(&origin) {
            owner.remove(window);
        }
        if let Some(dest) = self.groups.get_mut(&target) {
            dest.add(window);
        }
        if let Some(win) = self.windows.get_mut(&window) {
            win.group = target;
        }
        if switch_group {
            self.select_group(self.current_screen, target);
        }
        let urgent = self.windows.get(&window).is_some_and(|w| w.state.urgent);
        if target == active || switch_group || touched_visible {
            let mut effects = self.arrange(&prev, old);
            if switch_group || urgent {
                self.push_sync_workspaces(&mut effects);
            }
            effects
        } else {
            let mut effects = Vec::new();
            if urgent {
                self.push_sync_workspaces(&mut effects);
            }
            effects
        }
    }

    pub(crate) fn navigate_layout(
        &mut self,
        group_id: GroupId,
        layout_idx: usize,
        event: Event,
    ) -> Vec<Effect> {
        let active = self.active_group_id();
        let prev = self.screen_snapshots();
        let active_old = self.focus();
        let Some(group) = self.groups.get_mut(&group_id) else {
            return vec![];
        };
        if active == Some(group_id) && group.layout_index == layout_idx {
            return self.handle(event);
        }
        let old = group.focus_history.last().copied();
        if let Some(id) = group
            .layouts
            .get_mut(layout_idx)
            .and_then(|l| l.navigate(old, event))
            && Some(id) != old
            && group.members.contains(&id)
        {
            group.focus(id);
        }
        if active == Some(group_id) || self.is_group_visible(group_id) {
            self.arrange(&prev, active_old)
        } else {
            vec![]
        }
    }

    pub fn groups(&self) -> impl Iterator<Item = &Group> {
        self.groups.values()
    }

    pub fn active_group(&self) -> Option<&Group> {
        let screen = self.screens.get(&self.current_screen)?;
        self.groups.get(&screen.group)
    }

    /// Active group members in map order.
    pub fn members(&self) -> &[WindowId] {
        self.active_group().map_or(&[], |group| &group.members)
    }

    /// Active group focus history, most recent last.
    pub fn focus_history(&self) -> &[WindowId] {
        self.active_group()
            .map_or(&[], |group| &group.focus_history)
    }

    pub fn focus(&self) -> Option<WindowId> {
        self.focus_history().last().copied()
    }

    fn warp_effect(&self, window: Option<WindowId>) -> Option<Effect> {
        let (x, y) = window
            .and_then(|id| self.windows.get(&id)?.placement)
            .map(|p| screen::center(p.x, p.y, p.size))
            .or_else(|| {
                let r = self.screens.get(&self.current_screen)?.usable_rect();
                Some(screen::center(r.x, r.y, r.size))
            })?;
        Some(Effect::WarpPointer { x, y })
    }

    /// A successful map reports the new ID in `Effect::Show`.
    /// Late events for removed windows have no effect. Never reuse a retired ID.
    pub fn handle(&mut self, event: Event) -> Vec<Effect> {
        let prev = self.screen_snapshots();
        let Some(&(cur_group, _, old)) = prev.get(&self.current_screen) else {
            return vec![];
        };
        let mut warp = false;
        let mut sync_ws = false;
        match event {
            Event::SessionLock(next) => {
                if self.lock_state == LockState::Crashed || self.lock_state == next {
                    return vec![];
                }
                self.lock_state = next;
                let mut effects = Vec::new();
                self.sync_idle(&mut effects);
                return effects;
            }
            Event::AddInhibitor { id, kind } => {
                self.idle.insert(id, kind);
                let mut effects = Vec::new();
                self.sync_idle(&mut effects);
                return effects;
            }
            Event::RemoveInhibitor(id) => {
                let mut effects = Vec::new();
                if self.idle.remove(id) {
                    self.sync_idle(&mut effects);
                }
                return effects;
            }
            Event::IdleTimeout { seconds } => {
                self.idle.on_timeout(seconds);
                return vec![];
            }
            Event::IdleResume => {
                self.idle.on_resume();
                return vec![];
            }
            Event::AddGroup {
                name,
                screen_affinity,
            } => return self.add_group(name, screen_affinity),
            Event::RemoveGroup(id) => return self.remove_group(id),
            Event::SetWindowMeta { window, meta } => {
                let Some(win) = self.windows.get_mut(&window) else {
                    return vec![];
                };
                if win.meta == meta {
                    return vec![];
                }
                if let Some(title) = &meta.title {
                    win.title = title.clone();
                }
                win.meta = meta;
                return vec![Effect::SyncToplevel(window)];
            }
            Event::RequestClose(window) => {
                return self
                    .windows
                    .contains_key(&window)
                    .then_some(Effect::Close(window))
                    .into_iter()
                    .collect();
            }
            Event::SetWindowState { window, state } => {
                let Some(win) = self.windows.get_mut(&window) else {
                    return vec![];
                };
                if win.state == state {
                    return vec![];
                }
                let urgent_changed = win.state.urgent != state.urgent;
                win.state = state;
                let mut effects = vec![Effect::SyncToplevel(window)];
                if urgent_changed {
                    self.push_sync_workspaces(&mut effects);
                }
                return effects;
            }
            Event::Shutdown => {
                let mut effects = Vec::new();
                if self.capabilities.owns_clients {
                    effects.extend(self.windows.keys().copied().map(Effect::Close));
                }
                effects.push(Effect::Shutdown);
                return effects;
            }
            Event::NextLayout | Event::PrevLayout => {
                if let Some(group) = self.groups.get_mut(&cur_group) {
                    group.layout_index = crate::layout::cycle(
                        group.layout_index,
                        group.layouts.len(),
                        matches!(event, Event::PrevLayout),
                    );
                }
            }
            Event::Map(title) => {
                let Some(next) = self.last_id.checked_add(1) else {
                    return vec![];
                };
                self.last_id = next;
                let id = WindowId(next);
                if let Some(group) = self.groups.get_mut(&cur_group) {
                    group.add(id);
                }
                self.windows.insert(
                    id,
                    Window {
                        meta: WindowMeta {
                            title: (!title.is_empty()).then(|| title.clone()),
                            ..WindowMeta::default()
                        },
                        title,
                        group: cur_group,
                        visible: false,
                        placement: None,
                        state: WindowState::default(),
                    },
                );
            }
            Event::Focus {
                window: id,
                warp: should_warp,
            } => {
                let Some(win_group) = self.windows.get(&id).map(|w| w.group) else {
                    return vec![];
                };
                let Some(target_screen) = self.screen_id_for_group(win_group) else {
                    return vec![];
                };
                if target_screen == self.current_screen && Some(id) == old {
                    return should_warp
                        .then(|| self.warp_effect(Some(id)))
                        .flatten()
                        .into_iter()
                        .collect();
                }
                self.current_screen = target_screen;
                if let Some(group) = self.groups.get_mut(&win_group) {
                    group.focus(id);
                }
                warp = should_warp;
            }
            Event::FocusScreen(id) => {
                if !self.screens.contains_key(&id) || id == self.current_screen {
                    return vec![];
                }
                self.current_screen = id;
                warp = true;
                sync_ws = true;
            }
            Event::Remove(id) => {
                let Some(win) = self.windows.remove(&id) else {
                    return vec![];
                };
                let dropped_inhibitor = self.idle.remove_window(id);
                if let Some(owner) = self.groups.get_mut(&win.group) {
                    owner.remove(id);
                }
                sync_ws = win.state.urgent;
                if !win.visible {
                    let mut effects = Vec::new();
                    if dropped_inhibitor {
                        self.sync_idle(&mut effects);
                    }
                    if sync_ws {
                        self.push_sync_workspaces(&mut effects);
                    }
                    return effects;
                }
            }
            Event::Resize(size) => {
                let Some(screen) = self.screens.get_mut(&self.current_screen) else {
                    return vec![];
                };
                if screen.rect.size == size {
                    return vec![];
                }
                screen.rect.size = size;
            }
            Event::SyncOutputs(outputs) => {
                screen::sync_outputs(
                    &mut self.screens,
                    &mut self.current_screen,
                    &mut self.groups,
                    outputs,
                );
                sync_ws = true;
            }
            Event::SetReserve {
                screen,
                source,
                struts,
            } => {
                let Some(scr) = self.screens.get_mut(&screen) else {
                    return vec![];
                };
                if !scr.set_reserve(source, struts) {
                    return vec![];
                }
            }
            Event::ToScreen { group: id, screen } => {
                let target_screen = screen.unwrap_or(self.current_screen);
                if !self.groups.contains_key(&id) || !self.select_group(target_screen, id) {
                    return vec![];
                }
                sync_ws = true;
            }
            Event::ToGroup {
                window,
                group: target,
                switch_group,
            } => {
                if !self.groups.contains_key(&target) {
                    return vec![];
                }
                let Some(win) = self.windows.get_mut(&window) else {
                    return vec![];
                };
                if win.group == target || win.group != cur_group {
                    return vec![];
                }
                if let Some(owner) = self.groups.get_mut(&cur_group) {
                    owner.remove(window);
                }
                if let Some(dest) = self.groups.get_mut(&target) {
                    dest.add(window);
                }
                win.group = target;
                sync_ws = switch_group || win.state.urgent;
                if switch_group {
                    self.select_group(self.current_screen, target);
                }
            }
            command => {
                if let Some(group) = self.groups.get_mut(&cur_group)
                    && let Some(id) = group
                        .layouts
                        .get_mut(group.layout_index)
                        .and_then(|l| l.navigate(old, command))
                {
                    return self.handle(Event::Focus {
                        window: id,
                        warp: false,
                    });
                }
            }
        }
        let mut effects = self.arrange(&prev, old);
        if warp && let Some(effect) = self.warp_effect(self.focus()) {
            effects.push(effect);
        }
        if sync_ws {
            self.push_sync_workspaces(&mut effects);
        }
        effects
    }

    fn arrange(
        &mut self,
        prev: &BTreeMap<ScreenId, (GroupId, usize, Option<WindowId>)>,
        old: Option<WindowId>,
    ) -> Vec<Effect> {
        let new = self.focus();
        let mut visible = BTreeMap::new();
        let mut raises = Vec::new();
        for (&screen_id, screen) in &self.screens {
            let Some(group) = self.groups.get(&screen.group) else {
                continue;
            };
            let Some(layout) = group.layouts.get(group.layout_index) else {
                continue;
            };
            let usable = screen.usable_rect();
            let focus = group.focus_history.last().copied();
            let plan = layout.arrange(usable.size, focus);
            for (id, p) in plan.visible {
                visible.insert(id, p.offset_by(usable.x, usable.y));
            }
            if prev.get(&screen_id) != Some(&(screen.group, group.layout_index, focus))
                && let Some(id) = plan.raise
            {
                raises.push(id);
            }
        }
        let mut effects = Vec::new();
        // Hide old surfaces first. A hidden client keeps its last geometry.
        for (&id, win) in &mut self.windows {
            if win.visible && !visible.contains_key(&id) {
                win.visible = false;
                effects.push(Effect::Hide(id));
            }
        }
        for (id, p) in visible {
            if let Some(win) = self.windows.get_mut(&id) {
                if !win.visible {
                    effects.push(Effect::Show(id, p));
                } else if win.placement != Some(p) {
                    effects.push(Effect::Place(id, p));
                }
                win.placement = Some(p);
                win.visible = true;
            }
        }
        for id in raises {
            effects.push(Effect::Raise(id));
        }
        if old != new {
            effects.push(Effect::Focus(new));
        }
        self.sync_idle(&mut effects);
        effects
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::BTreeSet;

    #[test]
    fn same_title_is_not_identity_even_after_remap() -> Result<(), &'static str> {
        let size = OutputSize::new(800, 600).ok_or("size")?;
        let mut core = Core::new(size);
        let size = Placement::inset(size, 0, [0; 4]);
        let map = || Event::Map("same".into());
        let (a, b, c) = (WindowId(1), WindowId(2), WindowId(3));
        assert_eq!(
            core.handle(map()),
            [Effect::Show(a, size), Effect::Focus(Some(a))]
        );
        assert_eq!(
            core.handle(map()),
            [
                Effect::Hide(a),
                Effect::Show(b, size),
                Effect::Focus(Some(b))
            ]
        );
        assert_eq!(
            core.handle(Event::Focus {
                window: a,
                warp: false
            }),
            [
                Effect::Hide(b),
                Effect::Show(a, size),
                Effect::Focus(Some(a))
            ]
        );
        assert_eq!(
            core.handle(Event::Remove(a)),
            [Effect::Show(b, size), Effect::Focus(Some(b))]
        );
        assert!(core.handle(Event::Remove(a)).is_empty());
        core.handle(map());
        assert!(
            core.handle(Event::Focus {
                window: a,
                warp: false
            })
            .is_empty()
        );
        assert!(core.handle(Event::Remove(a)).is_empty());
        assert!(core.handle(Event::Remove(b)).is_empty());
        assert_eq!(core.focus(), Some(c));
        assert_eq!(core.handle(Event::Remove(c)), [Effect::Focus(None)]);
        assert!(core.windows.is_empty());
        Ok(())
    }

    #[test]
    fn removal_restores_recent_focus_without_reordering_members() -> Result<(), &'static str> {
        let mut core = Core::new(OutputSize::new(800, 600).ok_or("size")?);
        for title in ["one", "two", "three"] {
            core.handle(Event::Map(title.into()));
        }
        let [a, b, c] = [WindowId(1), WindowId(2), WindowId(3)];
        core.handle(Event::Focus {
            window: b,
            warp: false,
        });
        core.handle(Event::Focus {
            window: a,
            warp: false,
        });
        assert_eq!(core.members(), [a, b, c]);
        assert_eq!(core.focus_history(), [c, b, a]);
        core.handle(Event::Remove(a));
        assert_eq!(core.focus(), Some(b));
        assert_eq!(core.members(), [b, c]);
        assert_eq!(core.focus_history(), [c, b]);
        Ok(())
    }

    #[test]
    fn resize_places_visible_windows_and_preserves_state() -> Result<(), &'static str> {
        let initial = OutputSize::new(800, 600).ok_or("size")?;
        let grown = OutputSize::new(1024, 768).ok_or("size")?;
        let shrunk = OutputSize::new(640, 480).ok_or("size")?;
        let count = std::num::NonZeroU32::new(2).ok_or("columns")?;
        let layouts = vec![
            Layout::max(true, 0, [0; 4]),
            Layout::max(false, 0, [0; 4]),
            Layout::columns(count, 2, 0, [0; 4], [0; 4]),
        ];
        let mut core = Core::with_layouts(initial, layouts, 0).ok_or("core")?;
        core.handle(Event::Map("one".into()));
        core.handle(Event::Map("two".into()));
        let (a, b) = (WindowId(1), WindowId(2));
        core.handle(Event::Focus {
            window: a,
            warp: false,
        });

        let p_init = Placement::inset(initial, 0, [0; 4]);
        let p_grown = Placement::inset(grown, 0, [0; 4]);
        let p_shrunk = Placement::inset(shrunk, 0, [0; 4]);
        assert!(core.handle(Event::Resize(initial)).is_empty());
        assert_eq!(
            core.handle(Event::Resize(grown)),
            [Effect::Place(a, p_grown)]
        );
        assert!(core.handle(Event::Resize(grown)).is_empty());
        assert_eq!(core.members(), [a, b]);
        assert_eq!(core.focus_history(), [b, a]);
        assert_eq!(core.focus(), Some(a));
        assert_eq!(core.placement(a), Some((p_grown, true)));
        assert_eq!(core.placement(b), Some((p_init, false)));

        // Revealing the hidden window picks up the new size; resizing places both without raising.
        assert_eq!(
            core.handle(Event::NextLayout),
            [Effect::Show(b, p_grown), Effect::Raise(a)]
        );
        assert_eq!(
            core.handle(Event::Resize(shrunk)),
            [Effect::Place(a, p_shrunk), Effect::Place(b, p_shrunk)]
        );
        assert_eq!(core.members(), [a, b]);
        assert_eq!(core.focus(), Some(a));

        // Columns splits evenly and at 1x1 emits Place only for the window that moved.
        let place = |x, border, w, h| -> Result<Placement, &'static str> {
            Ok(Placement {
                x,
                y: 0,
                border,
                size: OutputSize::new(w, h).ok_or("size")?,
            })
        };
        assert_eq!(
            core.handle(Event::NextLayout),
            [
                Effect::Place(a, place(0, 2, 316, 476)?),
                Effect::Place(b, place(320, 2, 316, 476)?),
            ]
        );
        assert_eq!(
            core.handle(Event::Resize(OutputSize::new(2, 1).ok_or("size")?)),
            [
                Effect::Place(a, place(0, 0, 1, 1)?),
                Effect::Place(b, place(1, 0, 1, 1)?),
            ]
        );
        assert_eq!(
            core.handle(Event::Resize(OutputSize::new(1, 1).ok_or("size")?)),
            [Effect::Place(b, place(0, 0, 1, 1)?)]
        );
        assert_eq!(core.placement(a), Some((place(0, 0, 1, 1)?, true)));
        assert_eq!(core.focus(), Some(a));
        Ok(())
    }

    proptest! {
        #[test]
        fn membership_focus_and_visible_effects_agree(
            actions in prop::collection::vec((0..12u8, 0..32u64), 1..120),
            w in 1..4096i32, h in 1..4096i32,
        ) {
            let size = OutputSize::new(w, h).ok_or(TestCaseError::fail("size"))?;
            let count = std::num::NonZeroU32::new(2).ok_or(TestCaseError::fail("columns"))?;
            let groups = ["a", "b"].map(|name| (name.into(), vec![
                Layout::max(true, 0, [0; 4]),
                Layout::columns(count, 2, 0, [0; 4], [0; 4]),
                Layout::max(false, 0, [0; 4]),
            ], 0));
            let mut core = Core::with_groups(size, groups).ok_or(TestCaseError::fail("groups"))?;
            let mut visible = BTreeSet::new();
            let mut focused = None;
            let mk_out = |i: u64| -> Result<OutputInfo, TestCaseError> {
                let sz = OutputSize::new(400 + (i as i32) * 100, 300).ok_or(TestCaseError::fail("sz"))?;
                Ok(OutputInfo {
                    id: crate::OutputId(i + 1),
                    port: Some(format!("DP-{i}")),
                    make: Some("Acme".into()),
                    model: Some("M".into()),
                    serial: Some(format!("S{i}")),
                    rect: Rect { x: (i as i32 - 1) * 800, y: 0, size: sz },
                    reserved: Struts::default(),
                })
            };
            for (op, id) in actions {
                let wid = WindowId(id);
                let gcount = core.groups.len() as u64;
                let event = match op {
                    0 => Event::Map("same".into()),
                    1 => Event::Focus { window: wid, warp: id % 2 == 0 },
                    2 => Event::ToScreen {
                        group: GroupId((id % gcount) as u32),
                        screen: None,
                    },
                    3 | 4 => Event::ToGroup {
                        window: core.focus().unwrap_or(wid),
                        group: GroupId((id % gcount) as u32),
                        switch_group: op == 4,
                    },
                    5 => Event::NextLayout,
                    6 => Event::PrevLayout,
                    7 => {
                        let rw = (id as i32) + 1;
                        let rh = ((id % 16) as i32) + 1;
                        Event::Resize(OutputSize::new(rw, rh).ok_or(TestCaseError::fail("size"))?)
                    }
                    8 => {
                        visible.remove(&wid);
                        Event::Remove(wid)
                    }
                    9 => Event::FocusScreen(ScreenId((id % 4) as u32)),
                    10 => {
                        let source = match id % 3 {
                            0 => ReserveSource::LayerShell,
                            1 => ReserveSource::Os,
                            _ => ReserveSource::Bar,
                        };
                        let v = if id > 24 { u32::MAX } else { (id as u32) * 4 };
                        Event::SetReserve {
                            screen: ScreenId((id % 3) as u32),
                            source,
                            struts: Struts { left: v, right: 0, top: v % 40, bottom: 0 },
                        }
                    }
                    _ => {
                        let n = id % 4;
                        let outs = (0..n).map(mk_out).collect::<Result<Vec<_>, _>>()?;
                        Event::SyncOutputs(outs)
                    }
                };
                for effect in core.handle(event) {
                    match effect {
                        Effect::Hide(id) => prop_assert!(visible.remove(&id)),
                        Effect::Show(id, p) | Effect::Place(id, p) => {
                            let (width, height) = p.size.dimensions();
                            prop_assert!(width > 0 && height > 0);
                            prop_assert_eq!(visible.insert(id), matches!(effect, Effect::Show(..)));
                            prop_assert_eq!(core.placement(id), Some((p, true)));
                        }
                        Effect::Raise(id) => {
                            prop_assert!(visible.contains(&id));
                            let gid = core.windows.get(&id).map(|w| w.group);
                            let idx = gid.and_then(|g| core.groups.get(&g)).map(|g| g.layout_index);
                            prop_assert_eq!(idx, Some(2));
                        }
                        Effect::Focus(id) => focused = id,
                        Effect::WarpPointer { .. } => {}
                        Effect::ReloadConfig
                        | Effect::SetIdleInhibited(_)
                        | Effect::SetIdleTimers(_)
                        | Effect::Close(_)
                        | Effect::ChangeVt(_)
                        | Effect::SyncWorkspaces
                        | Effect::SyncToplevel(_)
                        | Effect::Shutdown => {
                            return Err(TestCaseError::fail("unexpected session effect"));
                        }
                    }
                }
                let mut members = BTreeSet::new();
                for (group_id, group) in &core.groups {
                    let owned: BTreeSet<_> = group.members.iter().copied().collect();
                    prop_assert_eq!(&owned, &group.focus_history.iter().copied().collect());
                    for layout in &group.layouts {
                        prop_assert_eq!(&owned, &layout.clients().into_iter().collect());
                    }
                    for id in &group.members {
                        prop_assert!(members.insert(*id));
                        prop_assert_eq!(core.windows.get(id).map(|win| win.group), Some(*group_id));
                    }
                }
                prop_assert_eq!(members.len(), core.windows.len());
                let mut shown = BTreeSet::new();
                let mut expected_visible = BTreeSet::new();
                for screen in core.screens.values() {
                    prop_assert!(shown.insert(screen.group));
                    prop_assert!(
                        screen.previous.is_none_or(|p| p != screen.group && core.groups.contains_key(&p))
                    );
                    let group = core.groups.get(&screen.group).ok_or(TestCaseError::fail("group"))?;
                    if group.layout_index == 0 {
                        expected_visible.extend(group.focus_history.last().copied());
                    } else {
                        expected_visible.extend(group.members.iter().copied());
                    }
                }
                prop_assert!(!core.screens.is_empty());
                prop_assert!(core.screens.contains_key(&core.current_screen));
                prop_assert_eq!(core.focus(), focused);
                prop_assert_eq!(focused.is_none(), core.members().is_empty());
                prop_assert_eq!(&visible, &expected_visible);
                for (id, win) in &core.windows {
                    prop_assert_eq!(win.visible, visible.contains(id));
                }
            }
        }
    }

    fn assert_invariants(core: &Core) {
        let mut seen = BTreeSet::new();
        for (&gid, group) in &core.groups {
            let members: BTreeSet<_> = group.members.iter().copied().collect();
            assert_eq!(members.len(), group.members.len());
            assert_eq!(members, group.focus_history.iter().copied().collect());
            for layout in &group.layouts {
                assert_eq!(members, layout.clients().into_iter().collect());
            }
            for id in members {
                assert!(seen.insert(id));
                assert_eq!(core.windows.get(&id).map(|w| w.group), Some(gid));
            }
        }
        assert_eq!(seen.len(), core.windows.len());
        for screen in core.screens.values() {
            assert!(core.groups.contains_key(&screen.group));
            assert!(
                screen
                    .previous
                    .is_none_or(|p| p != screen.group && core.groups.contains_key(&p))
            );
        }
    }

    #[test]
    fn reload_rejects_invalid_specs_without_mutating_state() -> Result<(), &'static str> {
        let size = OutputSize::new(800, 600).ok_or("size")?;
        let max = || vec![Layout::max(true, 0, [0; 4])];
        let mut core = Core::with_groups(size, [("a".into(), max(), 0), ("b".into(), max(), 0)])
            .ok_or("groups")?;
        core.handle(Event::Map("one".into()));
        let snap = |c: &Core| -> Result<_, &'static str> {
            Ok((serde_json::to_value(c).map_err(|_| "json")?, c.last_id))
        };
        let before = snap(&core)?;
        let cases = [
            vec![],
            vec![("".into(), max(), 0)],
            vec![(" \t ".into(), max(), 0)],
            vec![("a".into(), max(), 0), ("a".into(), max(), 0)],
            vec![("a".into(), max(), 0), (" a ".into(), max(), 0)],
            vec![("a".into(), max(), 1)],
            vec![("a".into(), vec![], 0)],
            vec![("b".into(), max(), 0)],
        ];
        for specs in cases {
            assert!(core.reload_groups(specs).is_err());
            assert_eq!(snap(&core)?, before);
            assert_invariants(&core);
        }
        Ok(())
    }

    #[test]
    fn reload_preserves_windows_order_focus_and_emits_effects() -> Result<(), &'static str> {
        let size = OutputSize::new(800, 600).ok_or("size")?;
        let cols = std::num::NonZeroU32::new(2).ok_or("cols")?;
        let max = |only, border| Layout::max(only, border, [0; 4]);
        let pair = |a: &str, l, b: &str| [(a.into(), l, 0), (b.into(), vec![max(true, 0)], 0)];
        let prev = |c: &Core| c.screens.get(&ScreenId(0)).and_then(|s| s.previous);
        let tiled = || Layout::columns(cols, 2, 0, [0; 4], [0; 4]);
        let mut core = Core::with_groups(
            size,
            [
                ("empty".into(), vec![max(true, 0)], 0),
                ("work".into(), vec![max(true, 0), tiled()], 0),
            ],
        )
        .ok_or("groups")?;
        core.handle(Event::ToScreen {
            group: GroupId(1),
            screen: None,
        });
        for title in ["one", "two", "three"] {
            core.handle(Event::Map(title.into()));
        }
        let [w1, w2, w3] = [WindowId(1), WindowId(2), WindowId(3)];
        core.handle(Event::Focus {
            window: w2,
            warp: false,
        });
        core.handle(Event::Focus {
            window: w1,
            warp: false,
        });

        // Drop empty group, add "docs", reorder, and switch layout 0 to layered Max with border.
        let (bordered, full) = (
            Placement::inset(size, 4, [0; 4]),
            Placement::inset(size, 0, [0; 4]),
        );
        let fx = core.reload_groups(pair("work", vec![max(false, 4), tiled()], "docs"))?;
        assert_invariants(&core);
        assert_eq!(
            (core.active_group_id(), prev(&core)),
            (Some(GroupId(0)), None)
        );
        assert_eq!(
            (core.members(), core.focus_history()),
            (&[w1, w2, w3][..], &[w3, w2, w1][..])
        );
        assert_eq!(
            [w1, w2, w3].map(|id| core.title(id)),
            [Some("one"), Some("two"), Some("three")]
        );
        assert_eq!(
            fx,
            [
                Effect::Place(w1, bordered),
                Effect::Show(w2, bordered),
                Effect::Show(w3, bordered),
                Effect::Raise(w1)
            ]
        );

        // Same group ID and layout index: toggling only_focused off raises focus; identical reload is empty.
        let fx = core.reload_groups(pair("work", vec![max(true, 0)], "docs"))?;
        assert_eq!(
            fx,
            [Effect::Hide(w2), Effect::Hide(w3), Effect::Place(w1, full)]
        );
        let fx = core.reload_groups(pair("work", vec![max(false, 0)], "docs"))?;
        assert_eq!(
            fx,
            [
                Effect::Show(w2, full),
                Effect::Show(w3, full),
                Effect::Raise(w1)
            ]
        );
        assert!(
            core.reload_groups(pair("work", vec![max(false, 0)], "docs"))?
                .is_empty()
        );
        // Reordering groups while keeping the same active layered layout emits no spurious raise.
        assert!(
            core.reload_groups([
                ("docs".into(), vec![max(true, 0)], 0),
                ("work".into(), vec![max(false, 0)], 0),
            ])?
            .is_empty()
        );
        assert!(
            core.reload_groups(pair("work", vec![max(false, 0)], "docs"))?
                .is_empty()
        );
        // Reloading from Columns back into layered Max at index 0 also raises focus.
        core.reload_groups(pair("work", vec![tiled()], "docs"))?;
        let fx = core.reload_groups(pair("work", vec![max(false, 0)], "docs"))?;
        assert_eq!(fx.last(), Some(&Effect::Raise(w1)));

        // Drop active empty "docs"; active falls back to "work" and previous clears instead of self-referencing.
        core.handle(Event::ToScreen {
            group: GroupId(1),
            screen: None,
        });
        let fx = core.reload_groups(pair("work", vec![max(true, 0)], "tmp"))?;
        assert_invariants(&core);
        assert_eq!(
            (core.active_group_id(), prev(&core)),
            (Some(GroupId(0)), None)
        );
        assert_eq!(fx, [Effect::Show(w1, full), Effect::Focus(Some(w1))]);
        Ok(())
    }
}
