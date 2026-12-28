use super::{Layout, OutputSize, Placement, WindowId};
use serde::Serialize;
use std::num::NonZeroU32;

#[derive(Serialize)]
struct Column {
    clients: Vec<WindowId>,
    heights: Vec<u32>,
    current: usize,
    split: bool,
}

impl Column {
    fn empty() -> Self {
        Self {
            clients: Vec::new(),
            heights: Vec::new(),
            current: 0,
            split: true,
        }
    }
}

#[derive(Serialize)]
pub struct Columns {
    columns: Vec<Column>,
    current: usize,
    num_columns: NonZeroU32,
    border: u32,
    single_border: u32,
    margin: [u32; 4],
    single_margin: [u32; 4],
}

impl Layout {
    pub fn columns(
        num_columns: NonZeroU32,
        border: u32,
        single_border: u32,
        margin: [u32; 4],
        single_margin: [u32; 4],
    ) -> Self {
        Self::Columns(Columns {
            columns: vec![Column::empty()],
            current: 0,
            num_columns,
            border,
            single_border,
            margin,
            single_margin,
        })
    }
}

// Round the origin and extent independently, as Qtile does. On tiny outputs
// adjacent cells can share the last pixel rather than configuring zero size.
fn cell(length: i32, before: u128, weight: u128, total: u128) -> (i32, i32) {
    let round = |units| ((length as u128 * units + total / 2) / total) as i32;
    (round(before).min(length - 1), round(weight).max(1))
}

impl Columns {
    pub(super) fn clients(&self) -> Vec<WindowId> {
        self.columns
            .iter()
            .flat_map(|c| c.clients.iter().copied())
            .collect()
    }

    pub(crate) fn add(&mut self, id: WindowId) {
        let active = self.columns.get(self.current);
        if self.columns.len() < self.num_columns.get() as usize
            && active.is_some_and(|col| !col.clients.is_empty())
        {
            self.current = self.columns.len();
            self.columns.push(Column::empty());
        }
        if let Some(col) = self.columns.get_mut(self.current) {
            col.clients.insert(col.current, id);
            col.heights.insert(col.current, 100);
        }
    }

    pub(crate) fn focus(&mut self, id: WindowId) {
        for (i, col) in self.columns.iter_mut().enumerate() {
            if let Some(row) = col.clients.iter().position(|&w| w == id) {
                self.current = i;
                col.current = row;
                return;
            }
        }
    }

    pub(crate) fn remove(&mut self, id: WindowId) -> Option<WindowId> {
        let i = self.columns.iter().position(|c| c.clients.contains(&id))?;
        let col = self.columns.get_mut(i)?;
        let row = col.clients.iter().position(|&w| w == id)?;
        col.clients.remove(row);
        col.heights.remove(row);
        if row <= col.current {
            col.current = col.current.saturating_sub(1);
        }
        if col.clients.is_empty() && self.columns.len() > 1 {
            self.columns.remove(i);
            if i <= self.current {
                self.current = self.current.saturating_sub(1);
            }
        }
        let active = self.columns.get(self.current)?;
        active.clients.get(active.current).copied()
    }

    pub(crate) fn arrange(&self, size: OutputSize, mut place: impl FnMut(WindowId, Placement)) {
        let count = self.columns.len();
        for (i, col) in self.columns.iter().enumerate() {
            let single = count == 1 && col.clients.len() == 1;
            let (border, margin) = if single {
                (self.single_border, self.single_margin)
            } else {
                (self.border, self.margin)
            };
            let (x, width) = cell(size.width, i as u128, 1, count as u128);
            let total = col.heights.iter().copied().map(u128::from).sum();
            let mut before = 0;
            for (&id, &weight) in col.clients.iter().zip(&col.heights) {
                let (y, height) = cell(size.height, before, weight.into(), total);
                before += u128::from(weight);
                let mut p = Placement::inset(OutputSize { width, height }, border, margin);
                p.x += x;
                p.y += y;
                place(id, p);
            }
        }
    }
}
