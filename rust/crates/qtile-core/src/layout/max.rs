use super::{Arrangement, Layout, OutputSize, Placement, WindowId};
use crate::Event;
use serde::Serialize;

pub const MAX_COMMANDS: [(&str, Event); 4] = [
    ("up", Event::Up),
    ("previous", Event::Up),
    ("down", Event::Down),
    ("next", Event::Down),
];

#[derive(Serialize)]
pub struct Max {
    pub(super) clients: Vec<WindowId>,
    only_focused: bool,
    border: u32,
    margin: [u32; 4],
}

impl Layout {
    pub fn max(only_focused: bool, border: u32, margin: [u32; 4]) -> Self {
        Self::Max(Max {
            clients: Vec::new(),
            only_focused,
            border,
            margin,
        })
    }
}

impl Max {
    pub(super) fn arrange(
        &self,
        size: OutputSize,
        focus: Option<WindowId>,
        plan: &mut Arrangement,
    ) {
        let p = Placement::inset(size, self.border, self.margin);
        if self.only_focused {
            if let Some(id) = focus {
                plan.visible.insert(id, p);
            }
        } else {
            plan.visible.extend(self.clients.iter().map(|&id| (id, p)));
            if self.clients.len() > 1 {
                plan.raise = focus;
            }
        }
    }

    pub(super) fn add(&mut self, id: WindowId, old: Option<WindowId>) {
        let pos = old.and_then(|w| self.index(w)).map_or(0, |i| i + 1);
        self.clients.insert(pos, id);
    }

    fn index(&self, id: WindowId) -> Option<usize> {
        self.clients.iter().position(|&w| w == id)
    }

    pub(super) fn remove(&mut self, id: WindowId) -> Option<WindowId> {
        let pos = self.index(id)?;
        self.clients.remove(pos);
        self.clients.get(pos.saturating_sub(1)).copied()
    }

    pub(super) fn neighbor(&self, old: Option<WindowId>, up: bool) -> Option<WindowId> {
        let i = self.index(old?)?;
        self.clients
            .get(super::cycle(i, self.clients.len(), up))
            .copied()
    }
}
