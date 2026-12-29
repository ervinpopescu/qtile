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
}

#[derive(Serialize)]
struct Window {
    title: String,
    group: GroupId,
    visible: bool,
    placement: Option<Placement>,
}

#[derive(Default, Serialize)]
struct Group {
    layouts: Vec<Layout>,
    layout_index: usize,
    members: Vec<WindowId>,
    focus_history: Vec<WindowId>,
}

#[derive(Serialize)]
struct Screen {
    group: GroupId,
    size: OutputSize,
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

    pub fn placement(&self, id: WindowId) -> Option<(Placement, bool)> {
        let w = self.windows.get(&id)?;
        Some((w.placement?, w.visible))
    }

    pub fn with_layout(size: OutputSize, layout: Layout) -> Self {
        Self::start(size, vec![layout], 0)
    }

    pub fn with_layouts(size: OutputSize, layouts: Vec<Layout>, index: usize) -> Option<Self> {
        layouts.get(index)?;
        Some(Self::start(size, layouts, index))
    }

    fn start(size: OutputSize, layouts: Vec<Layout>, layout_index: usize) -> Self {
        let group = GroupId(0);
        let state = Group {
            layouts,
            layout_index,
            ..Group::default()
        };
        Self {
            last_id: 0,
            screens: BTreeMap::from([(ScreenId(0), Screen { group, size })]),
            groups: BTreeMap::from([(group, state)]),
            windows: BTreeMap::new(),
        }
    }

    fn active_group(&self) -> Option<&Group> {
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
        let Some(screen) = self.screens.get(&ScreenId(0)) else {
            return vec![];
        };
        let Some(group) = self.groups.get_mut(&screen.group) else {
            return vec![];
        };
        let old = group.focus_history.last().copied();
        let previous_layout = group.layout_index;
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
                for layout in &mut group.layouts {
                    layout.add(id, old);
                }
                self.windows.insert(
                    id,
                    Window {
                        title,
                        group: screen.group,
                        visible: false,
                        placement: None,
                    },
                );
                group.members.push(id);
                group.focus_history.push(id);
            }
            Event::Focus(id) => {
                if Some(id) == old || !self.windows.contains_key(&id) {
                    return vec![];
                }
                group.focus_history.retain(|&w| w != id);
                group.focus_history.push(id);
            }
            Event::Remove(id) => {
                if self.windows.remove(&id).is_none() {
                    return vec![];
                }
                group.members.retain(|&w| w != id);
                group.focus_history.retain(|&w| w != id);
                for (i, layout) in group.layouts.iter_mut().enumerate() {
                    if let Some(next) = layout.remove(id)
                        && i == group.layout_index
                        && old == Some(id)
                    {
                        group.focus_history.retain(|&w| w != next);
                        group.focus_history.push(next);
                    }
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
        let new = group.focus_history.last().copied();
        if let Some(id) = new.filter(|_| old != new) {
            for layout in &mut group.layouts {
                layout.focus(id);
            }
        }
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
            && (old != new || group.layout_index != previous_layout)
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

    proptest! {
        #[test]
        fn membership_focus_and_visible_effects_agree(
            actions in prop::collection::vec((0..3u8, 0..32u64), 1..100),
            w in 1..4096i32, h in 1..4096i32,
        ) {
            let size = OutputSize::new(w, h).ok_or(TestCaseError::fail("size"))?;
            let mut core = Core::new(size);
            let mut visible = BTreeSet::new();
            let mut focused = None;
            for (op, id) in actions {
                let id = WindowId(id);
                let event = match op {
                    0 => Event::Map("same".into()),
                    1 => Event::Focus(id),
                    _ => {
                        visible.remove(&id);
                        Event::Remove(id)
                    }
                };
                for effect in core.handle(event) {
                    match effect {
                        Effect::Hide(id) => prop_assert!(visible.remove(&id)),
                        Effect::Show(id, placement) => {
                            let (width, height) = placement.size.dimensions();
                            prop_assert!(width > 0 && height > 0);
                            prop_assert!(visible.insert(id));
                        }
                        Effect::Raise(_) | Effect::Place(..) => return Err(TestCaseError::fail("unexpected Max effect")),
                        Effect::Focus(id) => focused = id,
                    }
                }
                let mut members = BTreeSet::new();
                for (group_id, group) in &core.groups {
                    for id in &group.members {
                        prop_assert!(members.insert(*id));
                        prop_assert_eq!(core.windows.get(id).map(|win| win.group), Some(*group_id));
                    }
                }
                prop_assert_eq!(members.len(), core.windows.len());
                prop_assert_eq!(core.focus(), focused);
                prop_assert_eq!(focused.is_none(), members.is_empty());
                prop_assert!(visible.iter().copied().eq(focused));
                for (id, win) in &core.windows {
                    prop_assert_eq!(win.visible, visible.contains(id));
                }
                prop_assert!(visible.is_subset(&members));
            }
        }
    }
}
