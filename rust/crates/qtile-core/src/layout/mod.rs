mod columns;
mod max;
use crate::{Event, OutputSize, WindowId};
pub use columns::{COLUMNS_COMMANDS, Columns};
pub use max::{MAX_COMMANDS, Max};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Layout {
    Max(Max),
    Columns(Columns),
}

#[derive(Default)]
pub(crate) struct Arrangement {
    pub visible: BTreeMap<WindowId, Placement>,
    pub raise: Option<WindowId>,
}

pub(crate) fn cycle(index: usize, len: usize, back: bool) -> usize {
    if back {
        (index + len - 1) % len
    } else {
        (index + 1) % len
    }
}

impl Layout {
    pub fn command(&self, name: &str) -> Option<Event> {
        match self {
            Self::Max(_) => MAX_COMMANDS.into_iter().find(|(key, _)| *key == name),
            Self::Columns(_) => COLUMNS_COMMANDS.into_iter().find(|(key, _)| *key == name),
        }
        .map(|(_, event)| event)
    }

    pub(crate) fn add(&mut self, id: WindowId, old: Option<WindowId>) {
        match self {
            Self::Max(m) => m.add(id, old),
            Self::Columns(c) => c.add(id),
        }
    }

    pub(crate) fn remove(&mut self, id: WindowId) -> Option<WindowId> {
        match self {
            Self::Max(m) => m.remove(id),
            Self::Columns(c) => c.remove(id),
        }
    }

    pub(crate) fn focus(&mut self, id: WindowId) {
        if let Self::Columns(c) = self {
            c.focus(id);
        }
    }

    pub(crate) fn navigate(&mut self, old: Option<WindowId>, event: Event) -> Option<WindowId> {
        match self {
            Self::Max(m) if matches!(event, Event::Up | Event::Down) => {
                m.neighbor(old, matches!(event, Event::Up))
            }
            Self::Max(_) => None,
            Self::Columns(c) => c.navigate(event),
        }
    }

    pub(crate) fn arrange(&self, size: OutputSize, focus: Option<WindowId>) -> Arrangement {
        let mut plan = Arrangement::default();
        match self {
            Self::Max(m) => m.arrange(size, focus, &mut plan),
            Self::Columns(c) => c.arrange(size, &mut plan),
        }
        plan
    }

    pub fn clients(&self) -> Vec<WindowId> {
        match self {
            Self::Max(max) => max.clients.clone(),
            Self::Columns(columns) => columns.clients(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Placement {
    pub x: i32,
    pub y: i32,
    pub border: u32,
    #[serde(flatten)]
    pub size: OutputSize,
}

impl Placement {
    pub(crate) fn inset(size: OutputSize, border: u32, [n, e, s, w]: [u32; 4]) -> Self {
        // Reserve one content pixel even when the requested decorations do not fit.
        let (width, height) = size.dimensions();
        let border = border.min(((width.min(height) - 1) / 2) as u32);
        let axis = |length: i32, start: u32, end: u32| {
            let room = length as u32 - 2 * border;
            let offset = start.min(room - 1);
            let extent = (room - offset).saturating_sub(end).max(1);
            (offset as i32, extent as i32)
        };
        let (x, width) = axis(width, w, e);
        let (y, height) = axis(height, n, s);
        Self {
            x,
            y,
            border,
            size: OutputSize { width, height },
        }
    }

    pub(crate) fn offset_by(self, dx: i32, dy: i32) -> Self {
        Self {
            x: self.x.saturating_add(dx),
            y: self.y.saturating_add(dy),
            ..self
        }
    }
}
