use crate::OutputSize;
use crate::layout::{Layout, Placement};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct WindowId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct GroupId(u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct ScreenId(u32);

pub enum Event {
    Map(String),
    Focus(WindowId),
    Remove(WindowId),
    Resize(OutputSize),
    ToScreen(GroupId),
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
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    Hide(WindowId),
    Show(WindowId, Placement),
    Place(WindowId, Placement),
    Raise(WindowId),
    Focus(Option<WindowId>),
    ReloadConfig,
}

#[derive(Serialize)]
struct Window {
    title: String,
    group: GroupId,
    visible: bool,
    placement: Option<Placement>,
}

#[derive(Default, Serialize)]
pub struct Group {
    pub name: String,
    pub layouts: Vec<Layout>,
    pub layout_index: usize,
    pub members: Vec<WindowId>,
    pub focus_history: Vec<WindowId>,
}

impl Group {
    fn new(name: String, layouts: Vec<Layout>, layout_index: usize) -> Self {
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
struct Screen {
    group: GroupId,
    previous: Option<GroupId>,
    size: OutputSize,
}

impl Screen {
    fn select(&mut self, group: GroupId) {
        if group != self.group {
            self.previous = Some(self.group);
            self.group = group;
        }
    }
}

#[derive(Serialize)]
pub struct Core {
    #[serde(skip)]
    last_id: u64,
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
            win.title = title;
        }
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
                    },
                ))
            })
            .collect::<Result<BTreeMap<_, _>, &'static str>>()?;
        let new_screens = self
            .screens
            .iter()
            .map(|(&screen_id, screen)| {
                let group = id_map.get(&screen.group).copied().unwrap_or(GroupId(0));
                let previous = screen
                    .previous
                    .and_then(|prev| id_map.get(&prev).copied())
                    .filter(|&prev| prev != group);
                (
                    screen_id,
                    Screen {
                        group,
                        previous,
                        size: screen.size,
                    },
                )
            })
            .collect();
        let (old, previous_layout) = self
            .screens
            .get(&ScreenId(0))
            .and_then(|s| {
                let g = self.groups.get(&s.group)?;
                let old = g.focus_history.last().copied();
                let was_raising = g
                    .layouts
                    .get(g.layout_index)
                    .is_some_and(|l| l.arrange(s.size, old).raise.is_some());
                // Force a raise when switching into a layered layout at the same index.
                let (gid, idx) = match id_map.get(&s.group) {
                    Some(&new_id) if was_raising => (new_id, g.layout_index),
                    _ => (GroupId(0), usize::MAX),
                };
                Some((old, (gid, idx)))
            })
            .unwrap_or((None, (GroupId(0), 0)));
        self.groups = new_groups;
        self.windows = new_windows;
        self.screens = new_screens;
        Ok(self.arrange(old, previous_layout))
    }

    fn start(size: OutputSize, groups: BTreeMap<GroupId, Group>) -> Self {
        let screen = Screen {
            group: GroupId(0),
            previous: None,
            size,
        };
        Self {
            last_id: 0,
            screens: BTreeMap::from([(ScreenId(0), screen)]),
            groups,
            windows: BTreeMap::new(),
        }
    }

    pub(crate) fn target(&self, name: Option<&str>, toggle: bool) -> Result<GroupId, &'static str> {
        let screen = self.screens.get(&ScreenId(0)).ok_or("no screen")?;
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
        Some(self.screens.get(&ScreenId(0))?.group)
    }

    pub(crate) fn screen_group(&self, index: usize) -> Option<(GroupId, OutputSize)> {
        let id = ScreenId(u32::try_from(index).ok()?);
        let screen = self.screens.get(&id)?;
        Some((screen.group, screen.size))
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
        if let Some(group) = self.groups.get_mut(&id) {
            group.layout_index =
                crate::layout::cycle(group.layout_index, group.layouts.len(), back);
        }
        vec![]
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
        let (old, previous_layout) = self.groups.get(&active).map_or((None, (active, 0)), |g| {
            (g.focus_history.last().copied(), (active, g.layout_index))
        });
        if let Some(owner) = self.groups.get_mut(&origin) {
            owner.remove(window);
        }
        if let Some(dest) = self.groups.get_mut(&target) {
            dest.add(window);
        }
        if let Some(win) = self.windows.get_mut(&window) {
            win.group = target;
        }
        if switch_group && let Some(screen) = self.screens.get_mut(&ScreenId(0)) {
            screen.select(target);
        }
        if target == active || switch_group {
            self.arrange(old, previous_layout)
        } else {
            vec![]
        }
    }

    pub(crate) fn navigate_layout(
        &mut self,
        group_id: GroupId,
        layout_idx: usize,
        event: Event,
    ) -> Vec<Effect> {
        let active = self.active_group_id();
        let Some(group) = self.groups.get_mut(&group_id) else {
            return vec![];
        };
        if active == Some(group_id) && group.layout_index == layout_idx {
            return self.handle(event);
        }
        let old = group.focus_history.last().copied();
        let previous_layout = (group_id, group.layout_index);
        if let Some(id) = group
            .layouts
            .get_mut(layout_idx)
            .and_then(|l| l.navigate(old, event))
            && Some(id) != old
            && group.members.contains(&id)
        {
            group.focus(id);
        }
        if active == Some(group_id) {
            self.arrange(old, previous_layout)
        } else {
            vec![]
        }
    }

    pub fn groups(&self) -> impl Iterator<Item = &Group> {
        self.groups.values()
    }

    pub fn active_group(&self) -> Option<&Group> {
        let screen = self.screens.get(&ScreenId(0))?;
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

    /// A successful map reports the new ID in `Effect::Show`.
    /// Late events for removed windows have no effect. Never reuse a retired ID.
    pub fn handle(&mut self, event: Event) -> Vec<Effect> {
        let Some(screen) = self.screens.get_mut(&ScreenId(0)) else {
            return vec![];
        };
        if let Event::ToScreen(id) | Event::ToGroup { group: id, .. } = event
            && !self.groups.contains_key(&id)
        {
            return vec![];
        }
        let Some(group) = self.groups.get_mut(&screen.group) else {
            return vec![];
        };
        let old = group.focus_history.last().copied();
        let previous_layout = (screen.group, group.layout_index);
        match event {
            Event::NextLayout | Event::PrevLayout => {
                group.layout_index = crate::layout::cycle(
                    group.layout_index,
                    group.layouts.len(),
                    matches!(event, Event::PrevLayout),
                );
            }
            Event::Map(title) => {
                let Some(next) = self.last_id.checked_add(1) else {
                    return vec![];
                };
                self.last_id = next;
                let id = WindowId(next);
                group.add(id);
                self.windows.insert(
                    id,
                    Window {
                        title,
                        group: screen.group,
                        visible: false,
                        placement: None,
                    },
                );
            }
            Event::Focus(id) => {
                if Some(id) == old || !group.members.contains(&id) {
                    return vec![];
                }
                group.focus(id);
            }
            Event::Remove(id) => {
                let Some(win) = self.windows.remove(&id) else {
                    return vec![];
                };
                if let Some(owner) = self.groups.get_mut(&win.group) {
                    owner.remove(id);
                }
                if win.group != screen.group {
                    return vec![];
                }
            }
            Event::Resize(size) => {
                if screen.size == size {
                    return vec![];
                }
                screen.size = size;
            }
            Event::ToScreen(id) => screen.select(id),
            Event::ToGroup {
                window,
                group: target,
                switch_group,
            } => {
                let Some(win) = self.windows.get_mut(&window) else {
                    return vec![];
                };
                if win.group == target || win.group != screen.group {
                    return vec![];
                }
                group.remove(window);
                if let Some(dest) = self.groups.get_mut(&target) {
                    dest.add(window);
                }
                win.group = target;
                if switch_group {
                    screen.select(target);
                }
            }
            command => {
                if let Some(id) = group
                    .layouts
                    .get_mut(group.layout_index)
                    .and_then(|l| l.navigate(old, command))
                {
                    return self.handle(Event::Focus(id));
                }
            }
        }
        self.arrange(old, previous_layout)
    }

    fn arrange(&mut self, old: Option<WindowId>, previous_layout: (GroupId, usize)) -> Vec<Effect> {
        let Some(screen) = self.screens.get(&ScreenId(0)) else {
            return vec![];
        };
        let Some(group) = self.groups.get(&screen.group) else {
            return vec![];
        };
        let new = group.focus_history.last().copied();
        let Some(layout) = group.layouts.get(group.layout_index) else {
            return vec![];
        };
        let plan = layout.arrange(screen.size, new);
        let mut effects = Vec::new();
        // Hide old surfaces first. A hidden client keeps its last geometry.
        for (&id, win) in &mut self.windows {
            if win.visible && !plan.visible.contains_key(&id) {
                win.visible = false;
                effects.push(Effect::Hide(id));
            }
        }
        for (id, p) in plan.visible {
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
        if let Some(id) = plan.raise
            && (old != new || (screen.group, group.layout_index) != previous_layout)
        {
            effects.push(Effect::Raise(id));
        }
        if old != new {
            effects.push(Effect::Focus(new));
        }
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
            core.handle(Event::Focus(a)),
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
        assert!(core.handle(Event::Focus(a)).is_empty());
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
        core.handle(Event::Focus(b));
        core.handle(Event::Focus(a));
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
        core.handle(Event::Focus(a));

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
            actions in prop::collection::vec((0..9u8, 0..32u64), 1..100),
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
            for (op, id) in actions {
                let id = WindowId(id);
                let event = match op {
                    0 => Event::Map("same".into()),
                    1 => Event::Focus(id),
                    2 => Event::ToScreen(GroupId((id.0 % 2) as u32)),
                    3 | 4 => Event::ToGroup {
                        window: core.focus().unwrap_or(id),
                        group: GroupId((id.0 % 2) as u32),
                        switch_group: op == 4,
                    },
                    5 => Event::NextLayout,
                    6 => Event::PrevLayout,
                    7 => {
                        let rw = (id.0 as i32) + 1;
                        let rh = ((id.0 % 16) as i32) + 1;
                        Event::Resize(OutputSize::new(rw, rh).ok_or(TestCaseError::fail("size"))?)
                    }
                    _ => {
                        visible.remove(&id);
                        Event::Remove(id)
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
                            prop_assert_eq!(core.focus(), Some(id));
                            prop_assert_eq!(core.layout_index(), 2);
                        }
                        Effect::Focus(id) => focused = id,
                        Effect::ReloadConfig => {
                            return Err(TestCaseError::fail("unexpected reload effect"));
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
                prop_assert_eq!(core.focus(), focused);
                prop_assert_eq!(focused.is_none(), core.members().is_empty());
                if core.layout_index() == 0 {
                    prop_assert!(visible.iter().copied().eq(focused));
                } else {
                    // Split Columns and layered Max both show every active member.
                    prop_assert_eq!(visible.len(), core.members().len());
                }
                prop_assert!(focused.is_none_or(|id| visible.contains(&id)));
                for (id, win) in &core.windows {
                    prop_assert_eq!(win.visible, visible.contains(id));
                }
                prop_assert!(visible.iter().all(|id| core.members().contains(id)));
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
        core.handle(Event::ToScreen(GroupId(1)));
        for title in ["one", "two", "three"] {
            core.handle(Event::Map(title.into()));
        }
        let [w1, w2, w3] = [WindowId(1), WindowId(2), WindowId(3)];
        core.handle(Event::Focus(w2));
        core.handle(Event::Focus(w1));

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
        core.handle(Event::ToScreen(GroupId(1)));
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
