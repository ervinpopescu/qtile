use super::{Arrangement, Layout, OutputSize, Placement, WindowId, cycle};
use crate::Event;
use serde::Serialize;
use std::num::NonZeroU32;

pub const COLUMNS_COMMANDS: [(&str, Event); 7] = [
    ("up", Event::Up),
    ("down", Event::Down),
    ("left", Event::Left),
    ("right", Event::Right),
    ("toggle_split", Event::ToggleSplit),
    ("swap_column_left", Event::SwapColumnLeft),
    ("swap_column_right", Event::SwapColumnRight),
];

#[derive(Serialize)]
pub struct Column {
    pub clients: Vec<WindowId>,
    pub heights: Vec<u32>,
    pub current: usize,
    pub split: bool,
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
    pub fn snapshot(&self) -> (usize, &[Column]) {
        (self.current, &self.columns)
    }

    pub(super) fn navigate(&mut self, event: Event) -> Option<WindowId> {
        let col = self.columns.get_mut(self.current)?;
        let back = matches!(event, Event::Up | Event::Left | Event::SwapColumnLeft);
        match event {
            Event::Up | Event::Down if !col.clients.is_empty() => {
                let row = cycle(col.current, col.clients.len(), back);
                return col.clients.get(row).copied();
            }
            Event::Left | Event::Right => {
                let next = self
                    .columns
                    .get(cycle(self.current, self.columns.len(), back))?;
                return next.clients.get(next.current).copied();
            }
            Event::SwapColumnLeft | Event::SwapColumnRight => {
                let to = cycle(self.current, self.columns.len(), back);
                self.columns.swap(self.current, to);
                self.current = to;
            }
            Event::ToggleSplit => col.split = !col.split,
            _ => (),
        }
        None
    }

    pub(super) fn clients(&self) -> Vec<WindowId> {
        self.columns
            .iter()
            .flat_map(|c| c.clients.iter().copied())
            .collect()
    }

    pub(super) fn add(&mut self, id: WindowId) {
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

    pub(super) fn focus(&mut self, id: WindowId) {
        for (i, col) in self.columns.iter_mut().enumerate() {
            if let Some(row) = col.clients.iter().position(|&w| w == id) {
                self.current = i;
                col.current = row;
                return;
            }
        }
    }

    pub(super) fn remove(&mut self, id: WindowId) -> Option<WindowId> {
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

    pub(super) fn arrange(&self, size: OutputSize, plan: &mut Arrangement) {
        let count = self.columns.len();
        for (i, col) in self.columns.iter().enumerate() {
            let single = count == 1 && (col.clients.len() == 1 || !col.split);
            let (border, margin) = if single {
                (self.single_border, self.single_margin)
            } else {
                (self.border, self.margin)
            };
            let (x, width) = cell(size.width, i as u128, 1, count as u128);
            if !col.split {
                if let Some(&id) = col.clients.get(col.current) {
                    let mut p = Placement::inset(OutputSize { width, ..size }, border, margin);
                    p.x += x;
                    plan.visible.insert(id, p);
                }
                continue;
            }
            let total = col.heights.iter().copied().map(u128::from).sum();
            let mut before = 0;
            for (&id, &weight) in col.clients.iter().zip(&col.heights) {
                let (y, height) = cell(size.height, before, weight.into(), total);
                before += u128::from(weight);
                let mut p = Placement::inset(OutputSize { width, height }, border, margin);
                p.x += x;
                p.y += y;
                plan.visible.insert(id, p);
            }
        }
    }
}
