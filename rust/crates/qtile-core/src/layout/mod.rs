mod columns;
mod max;
use crate::{OutputSize, WindowId};
pub use columns::Columns;
pub use max::{MAX_COMMANDS, Max};
use serde::Serialize;

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Layout {
    Max(Max),
    Columns(Columns),
}

impl Layout {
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
}
