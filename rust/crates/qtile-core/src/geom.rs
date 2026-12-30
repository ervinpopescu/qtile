use crate::OutputSize;
use serde::Serialize;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Struts {
    pub left: u32,
    pub right: u32,
    pub top: u32,
    pub bottom: u32,
}

impl Struts {
    pub const fn saturating_add(self, other: Self) -> Self {
        Self {
            left: self.left.saturating_add(other.left),
            right: self.right.saturating_add(other.right),
            top: self.top.saturating_add(other.top),
            bottom: self.bottom.saturating_add(other.bottom),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReserveSource {
    LayerShell,
    Os,
    Bar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub size: OutputSize,
}

impl Rect {
    /// Return the usable rect after subtracting `struts`, clamping size to at least 1x1.
    pub fn inset(self, struts: Struts) -> Self {
        let (width, height) = self.size.dimensions();
        let (x, width) = inset_axis(self.x, width, struts.left, struts.right);
        let (y, height) = inset_axis(self.y, height, struts.top, struts.bottom);
        // `width` and `height` are clamped to `1..=orig`, so `OutputSize::new` succeeds.
        let size = OutputSize::new(width, height).unwrap_or(self.size);
        Self { x, y, size }
    }
}

fn inset_axis(origin: i32, length: i32, start: u32, end: u32) -> (i32, i32) {
    let room = u32::try_from(length).unwrap_or(1).max(1);
    let offset = start.min(room - 1);
    let extent = (room - offset).saturating_sub(end).max(1);
    let shifted = origin.saturating_add(i32::try_from(offset).unwrap_or(i32::MAX));
    (shifted, i32::try_from(extent).unwrap_or(1))
}
