use crate::backend::OutputInfo;
use crate::geom::{Rect, ReserveSource, Struts};
use crate::layout::Layout;
use crate::state::{Group, GroupId, ScreenId};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Serialize)]
pub(crate) struct Screen {
    pub(crate) output: Option<OutputInfo>,
    pub(crate) rect: Rect,
    pub(crate) reserves: BTreeMap<ReserveSource, Struts>,
    pub(crate) group: GroupId,
    pub(crate) previous: Option<GroupId>,
}

impl Screen {
    pub(crate) fn new(group: GroupId, rect: Rect, output: Option<OutputInfo>) -> Self {
        let mut reserves = BTreeMap::new();
        if let Some(info) = &output
            && info.reserved != Struts::default()
        {
            reserves.insert(ReserveSource::Os, info.reserved);
        }
        Self {
            output,
            rect,
            reserves,
            group,
            previous: None,
        }
    }

    pub(crate) fn select(&mut self, group: GroupId) {
        if group != self.group {
            self.previous = Some(self.group);
            self.group = group;
        }
    }

    pub(crate) fn set_reserve(&mut self, source: ReserveSource, struts: Struts) -> bool {
        if struts == Struts::default() {
            self.reserves.remove(&source).is_some()
        } else {
            self.reserves.insert(source, struts) != Some(struts)
        }
    }

    pub(crate) fn usable_rect(&self) -> Rect {
        let total = self
            .reserves
            .values()
            .copied()
            .fold(Struts::default(), Struts::saturating_add);
        self.rect.inset(total)
    }

    fn adopt_output(&mut self, info: OutputInfo) {
        self.set_reserve(ReserveSource::Os, info.reserved);
        self.rect = info.rect;
        self.output = Some(info);
    }
}

pub(crate) fn center(x: i32, y: i32, size: crate::OutputSize) -> (i32, i32) {
    let (w, h) = size.dimensions();
    (x.saturating_add(w / 2), y.saturating_add(h / 2))
}

pub(crate) fn find_available_group(
    groups: &BTreeMap<GroupId, Group>,
    used: &BTreeSet<GroupId>,
    screen_idx: usize,
) -> Option<GroupId> {
    groups
        .iter()
        .find(|(id, g)| !used.contains(id) && g.screen_affinity == Some(screen_idx))
        .or_else(|| {
            groups
                .iter()
                .find(|(id, g)| !used.contains(id) && g.screen_affinity.is_none())
        })
        .map(|(&id, _)| id)
}

pub(crate) fn add_autogen_group(
    groups: &mut BTreeMap<GroupId, Group>,
    screen_idx: usize,
) -> GroupId {
    let mut n = screen_idx + 1;
    let name = loop {
        let candidate = format!("autogen_{n}");
        if groups.values().all(|g| g.name != candidate) {
            break candidate;
        }
        n += 1;
    };
    let id = GroupId(
        groups
            .keys()
            .next_back()
            .map_or(0, |id| id.0.saturating_add(1)),
    );
    // shortcut: autogen groups use default Max; clone configured layout list when Core stores it.
    groups.insert(id, Group::new(name, vec![Layout::max(true, 0, [0; 4])], 0));
    id
}

pub(crate) fn sync_outputs(
    screens: &mut BTreeMap<ScreenId, Screen>,
    current: &mut ScreenId,
    groups: &mut BTreeMap<GroupId, Group>,
    outputs: Vec<OutputInfo>,
) {
    if outputs.is_empty() {
        let keep = screens
            .remove(current)
            .or_else(|| screens.pop_first().map(|(_, s)| s));
        screens.clear();
        if let Some(mut fallback) = keep {
            fallback.output = None;
            screens.insert(ScreenId(0), fallback);
        }
        *current = ScreenId(0);
        return;
    }

    let old_screens = std::mem::take(screens);
    let old_current = *current;
    let mut matched_old = BTreeSet::new();
    let mut used_groups = BTreeSet::new();
    let mut slots: Vec<(Option<ScreenId>, Option<Screen>, OutputInfo)> =
        outputs.into_iter().map(|info| (None, None, info)).collect();

    // Pass 1 matches hardware identity (OutputId fallback for all-None metadata);
    // Pass 2 reuses unassigned initial or zero-output fallback screens.
    for match_output in [true, false] {
        for slot in &mut slots {
            if slot.1.is_some() {
                continue;
            }
            let found = old_screens.iter().find(|&(&old_id, old_scr)| {
                !matched_old.contains(&old_id)
                    && if match_output {
                        old_scr
                            .output
                            .as_ref()
                            .is_some_and(|existing| existing.same_hardware(&slot.2))
                    } else {
                        old_scr.output.is_none()
                    }
            });
            if let Some((&old_id, old_scr)) = found {
                matched_old.insert(old_id);
                used_groups.insert(old_scr.group);
                let mut scr = old_scr.clone();
                scr.adopt_output(slot.2.clone());
                slot.0 = Some(old_id);
                slot.1 = Some(scr);
            }
        }
    }

    // Pass 3: allocate free groups respecting screen_affinity, else create autogen_{n}.
    let mut next_current = ScreenId(0);
    for (idx, (old_id, existing, info)) in slots.into_iter().enumerate() {
        let Ok(raw_id) = u32::try_from(idx) else {
            break;
        };
        let sid = ScreenId(raw_id);
        let scr = match existing {
            Some(s) => s,
            None => {
                let gid = find_available_group(groups, &used_groups, idx)
                    .unwrap_or_else(|| add_autogen_group(groups, idx));
                used_groups.insert(gid);
                Screen::new(gid, info.rect, Some(info))
            }
        };
        if old_id == Some(old_current) {
            next_current = sid;
        }
        screens.insert(sid, scr);
    }
    *current = next_current;
}
