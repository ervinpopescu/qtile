use crate::state::{LockState, WindowId};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct InhibitorId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InhibitorKind {
    Application(WindowId),
    Layer { visible: bool },
    SessionLock { visible: bool },
    Manual,
    UnassignedSurface,
}

impl InhibitorKind {
    pub(crate) fn is_active(
        self,
        lock_state: LockState,
        is_window_visible: impl Fn(WindowId) -> bool,
    ) -> bool {
        if lock_state != LockState::Unlocked {
            return matches!(self, Self::SessionLock { visible: true });
        }
        match self {
            Self::Application(id) => is_window_visible(id),
            Self::Layer { visible } | Self::SessionLock { visible } => visible,
            Self::Manual | Self::UnassignedSurface => true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct IdleTimeout {
    pub seconds: u32,
    pub inhibited: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct IdleState {
    inhibitors: BTreeMap<InhibitorId, InhibitorKind>,
    pub inhibited: bool,
    pub is_idle: bool,
    pub timers: Vec<u32>,
    pub last_timeout: Option<IdleTimeout>,
}

impl IdleState {
    pub fn inhibitors(&self) -> &BTreeMap<InhibitorId, InhibitorKind> {
        &self.inhibitors
    }

    pub(crate) fn insert(&mut self, id: InhibitorId, kind: InhibitorKind) {
        self.inhibitors.insert(id, kind);
    }

    pub(crate) fn remove(&mut self, id: InhibitorId) -> bool {
        self.inhibitors.remove(&id).is_some()
    }

    pub(crate) fn remove_window(&mut self, window: WindowId) -> bool {
        let before = self.inhibitors.len();
        self.inhibitors
            .retain(|_, kind| *kind != InhibitorKind::Application(window));
        self.inhibitors.len() != before
    }

    /// Recompute effective inhibition and return `Some(next)` only on transitions.
    pub(crate) fn sync(
        &mut self,
        lock_state: LockState,
        is_window_visible: impl Fn(WindowId) -> bool,
    ) -> Option<bool> {
        let next = self
            .inhibitors
            .values()
            .any(|kind| kind.is_active(lock_state, &is_window_visible));
        (next != self.inhibited).then(|| {
            self.inhibited = next;
            next
        })
    }

    pub(crate) fn set_timers(&mut self, mut timers: Vec<u32>) -> Option<Vec<u32>> {
        timers.retain(|&seconds| seconds > 0);
        timers.sort_unstable();
        timers.dedup();
        (timers != self.timers).then(|| {
            self.timers = timers.clone();
            timers
        })
    }

    pub(crate) fn on_timeout(&mut self, seconds: u32) {
        if seconds > 0 {
            self.is_idle = true;
            self.last_timeout = Some(IdleTimeout {
                seconds,
                inhibited: self.inhibited,
            });
        }
    }

    pub(crate) fn on_resume(&mut self) {
        self.is_idle = false;
        self.last_timeout = None;
    }
}
