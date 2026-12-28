use super::{Layout, OutputSize, Placement, WindowId};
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
    clients: Vec<WindowId>,
    pub(crate) only_focused: bool,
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

    pub fn clients(&self) -> &[WindowId] {
        let Self::Max(max) = self;
        &max.clients
    }
}

impl Max {
    pub(crate) fn place(&self, size: OutputSize) -> Placement {
        Placement::inset(size, self.border, self.margin)
    }

    pub(crate) fn add(&mut self, id: WindowId, old: Option<WindowId>) {
        let pos = old.and_then(|w| self.index(w)).map_or(0, |i| i + 1);
        self.clients.insert(pos, id);
    }

    fn index(&self, id: WindowId) -> Option<usize> {
        self.clients.iter().position(|&w| w == id)
    }

    pub(crate) fn remove(&mut self, id: WindowId) -> Option<WindowId> {
        let pos = self.index(id)?;
        self.clients.remove(pos);
        self.clients.get(pos.saturating_sub(1)).copied()
    }

    pub(crate) fn neighbor(&self, old: Option<WindowId>, up: bool) -> Option<WindowId> {
        let i = self.index(old?)?;
        let n = self.clients.len();
        self.clients
            .get(if up { (i + n - 1) % n } else { (i + 1) % n })
            .copied()
    }
}
