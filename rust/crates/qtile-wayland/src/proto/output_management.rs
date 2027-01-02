//! Custom `zwlr_output_manager_v1` (v4) protocol handler.

use crate::{
    display::{Peer, State},
    outputs::{self, ManagedOutput},
};
use qtile_core::{BackendError, OutputId, OutputSize};
use smithay::{
    output::{Mode, Scale},
    reexports::{
        wayland_protocols_wlr::output_management::v1::server::{
            zwlr_output_configuration_head_v1::{
                self as och, ZwlrOutputConfigurationHeadV1 as ConfigHead,
            },
            zwlr_output_configuration_v1::{self as oc, ZwlrOutputConfigurationV1 as Config},
            zwlr_output_head_v1::{self as oh, AdaptiveSyncState, ZwlrOutputHeadV1 as Head},
            zwlr_output_manager_v1::{self as om, ZwlrOutputManagerV1 as Manager},
            zwlr_output_mode_v1::{self as omd, ZwlrOutputModeV1 as ModeRes},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
            backend::{ClientId, ObjectId},
            protocol::{__interfaces::WL_DISPLAY_INTERFACE, wl_output},
        },
    },
    utils::Transform,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

/// Limit for managers, configurations and configuration heads. Heads and modes are not counted:
/// the server creates them, and clients below v3 cannot release them.
const MAX_OBJECTS_PER_CLIENT: usize = 256;
const MAX_HEAD_DIM: i32 = 8192;
const MAX_HEAD_PIXELS: u64 = 33_554_432;
const MAX_TOTAL_PIXELS: u64 = 67_108_864;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ModeSnap {
    width: i32,
    height: i32,
    refresh: i32,
    preferred: bool,
}

impl ModeSnap {
    fn key(self) -> (i32, i32, i32) {
        (self.width, self.height, self.refresh)
    }
}

#[derive(Debug, Clone, PartialEq)]
struct HeadSnapshot {
    id: OutputId,
    name: String,
    description: String,
    physical_mm: (u32, u32),
    make: String,
    model: String,
    serial: Option<String>,
    modes: Vec<ModeSnap>,
    /// The output has no fixed mode list; `modes` holds only the current size.
    virtual_mode: bool,
    enabled: bool,
    current_mode: Option<(i32, i32, i32)>,
    position: (i32, i32),
    transform: Transform,
    scale: f64,
    adaptive_sync: bool,
}

struct ClientHead {
    head: Head,
    modes: Vec<(ModeSnap, ModeRes)>,
    released_modes: BTreeSet<(i32, i32, i32)>,
    current_mode_obj: Option<ObjectId>,
    last: Option<HeadSnapshot>,
}

struct ClientManager {
    manager: Manager,
    heads: BTreeMap<OutputId, ClientHead>,
    released_heads: BTreeSet<OutputId>,
}

pub(crate) struct ManagerData {
    mgr_id: u64,
    counted: bool,
}

pub(crate) struct HeadData {
    mgr_id: u64,
    output_id: OutputId,
}

pub(crate) struct ModeData {
    mgr_id: u64,
    output_id: OutputId,
}

pub(crate) struct ConfigData {
    cfg_id: u64,
    counted: bool,
    used: AtomicBool,
    children: Mutex<Vec<ObjectId>>,
}

impl ConfigData {
    fn new(cfg_id: u64, counted: bool) -> Self {
        Self {
            cfg_id,
            counted,
            used: AtomicBool::new(false),
            children: Mutex::new(Vec::new()),
        }
    }

    fn push_child(&self, id: ObjectId) {
        if let Ok(mut list) = self.children.lock() {
            list.push(id);
        }
    }

    fn take_children(&self) -> Vec<ObjectId> {
        self.children
            .lock()
            .map(|mut list| std::mem::take(&mut *list))
            .unwrap_or_default()
    }
}

pub(crate) struct ConfigHeadData {
    cfg_id: u64,
    output_id: Option<OutputId>,
    counted: bool,
}

#[derive(Default)]
struct EnabledRequest {
    mode: Option<(OutputSize, i32)>,
    position: Option<(i32, i32)>,
    transform: Option<Transform>,
    scale: Option<f64>,
    adaptive_sync: Option<bool>,
}

enum HeadRequest {
    Enable(EnabledRequest),
    Disable,
}

struct PendingConfig {
    mgr_id: u64,
    serial: u32,
    heads: BTreeMap<OutputId, HeadRequest>,
}

#[derive(Clone)]
struct PrevHead {
    id: OutputId,
    enabled: bool,
    powered: bool,
    disabled_by_opm: bool,
    mode: Option<Mode>,
    location: (i32, i32),
    scale: Scale,
    transform: Transform,
    adaptive_sync: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DriverState {
    powered: bool,
    mode: Option<Mode>,
    adaptive_sync: bool,
}

enum HeadPlan {
    Enable {
        id: OutputId,
        size: OutputSize,
        refresh: i32,
        location: (i32, i32),
        scale: Scale,
        transform: Transform,
        adaptive_sync: bool,
    },
    Disable(OutputId),
}

pub(crate) struct OutputManagementState {
    serial: u32,
    next_mgr: u64,
    next_cfg: u64,
    last_snapshots: Vec<HeadSnapshot>,
    clients: BTreeMap<u64, ClientManager>,
    configs: BTreeMap<u64, PendingConfig>,
    client_objects: HashMap<ClientId, usize>,
}

impl OutputManagementState {
    pub(crate) fn new(display: &DisplayHandle) -> Self {
        display.create_global::<State, Manager, ()>(4, ());
        Self {
            serial: 1,
            next_mgr: 1,
            next_cfg: 1,
            last_snapshots: Vec::new(),
            clients: BTreeMap::new(),
            configs: BTreeMap::new(),
            client_objects: HashMap::new(),
        }
    }

    fn try_inc(&mut self, cid: &ClientId) -> bool {
        let count = self.client_objects.entry(cid.clone()).or_insert(0);
        if *count >= MAX_OBJECTS_PER_CLIENT {
            return false;
        }
        *count += 1;
        true
    }

    fn dec(&mut self, cid: &ClientId, counted: bool) {
        if !counted {
            return;
        }
        if let Some(count) = self.client_objects.get_mut(cid) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.client_objects.remove(cid);
            }
        }
    }

    fn is_obsolete(&self, cfg: &PendingConfig) -> bool {
        cfg.serial != self.serial || !self.clients.contains_key(&cfg.mgr_id)
    }

    pub(crate) fn on_output_removed(&mut self, id: OutputId) {
        if !self.last_snapshots.iter().any(|s| s.id == id) {
            return;
        }
        self.last_snapshots.retain(|s| s.id != id);
        self.serial = self.serial.wrapping_add(1);
        let serial = self.serial;
        let snapshots = self.last_snapshots.clone();
        self.clients.retain(|_, m| is_alive(&m.manager));
        for (&mgr_id, mgr) in &mut self.clients {
            if let Some(client) = mgr.manager.client() {
                sync_manager(None, &client, mgr_id, mgr, &snapshots, serial);
            }
        }
    }
}

/// Post `wl_display.error.no_memory`; this disconnects only the offending client.
fn post_limit_error(dh: &DisplayHandle, client: &Client) {
    const WL_DISPLAY_ID: u32 = 1;
    const NO_MEMORY: u32 = 2;
    let backend = dh.backend_handle();
    if let Ok(display) =
        backend.object_for_protocol_id(client.id(), &WL_DISPLAY_INTERFACE, WL_DISPLAY_ID)
    {
        let msg = c"too many output management objects";
        backend.post_error(display, NO_MEMORY, msg.into());
    }
}

fn is_alive(mgr: &Manager) -> bool {
    mgr.is_alive()
        && !mgr
            .client()
            .and_then(|c| c.get_data::<Peer>().map(Peer::is_dead))
            .unwrap_or(false)
}

fn from_wl_transform(tf: WEnum<wl_output::Transform>) -> Option<Transform> {
    match tf {
        WEnum::Value(wl_output::Transform::Normal) => Some(Transform::Normal),
        WEnum::Value(wl_output::Transform::_90) => Some(Transform::_90),
        WEnum::Value(wl_output::Transform::_180) => Some(Transform::_180),
        WEnum::Value(wl_output::Transform::_270) => Some(Transform::_270),
        WEnum::Value(wl_output::Transform::Flipped) => Some(Transform::Flipped),
        WEnum::Value(wl_output::Transform::Flipped90) => Some(Transform::Flipped90),
        WEnum::Value(wl_output::Transform::Flipped180) => Some(Transform::Flipped180),
        WEnum::Value(wl_output::Transform::Flipped270) => Some(Transform::Flipped270),
        WEnum::Value(_) | WEnum::Unknown(_) => None,
    }
}

fn snapshot_entry(state: &State, entry: &ManagedOutput) -> HeadSnapshot {
    let meta = state.driver.output_meta(entry);
    let current = entry.output.current_mode();
    let virtual_mode = meta.modes.is_none();
    let modes = match meta.modes {
        Some(list) => list
            .into_iter()
            .map(|(width, height, refresh, preferred)| ModeSnap {
                width,
                height,
                refresh,
                preferred,
            })
            .collect(),
        None => current
            .or_else(|| entry.output.preferred_mode())
            .map(|m| ModeSnap {
                width: m.size.w,
                height: m.size.h,
                refresh: m.refresh,
                preferred: false,
            })
            .into_iter()
            .collect(),
    };
    let loc = entry.output.current_location();
    HeadSnapshot {
        id: entry.id,
        name: entry.output.name(),
        description: entry.output.description(),
        physical_mm: meta.physical_mm,
        make: meta.make,
        model: meta.model,
        serial: meta.serial,
        modes,
        virtual_mode,
        enabled: entry.is_enabled(),
        current_mode: current.map(|m| (m.size.w, m.size.h, m.refresh)),
        position: (loc.x, loc.y),
        transform: entry.output.current_transform(),
        scale: entry.output.current_scale().fractional_scale(),
        adaptive_sync: meta.adaptive_sync,
    }
}

fn collect_snapshots(state: &State) -> Vec<HeadSnapshot> {
    state
        .outputs
        .entries()
        .iter()
        .map(|e| snapshot_entry(state, e))
        .collect()
}

fn sync_head(
    dh: Option<&DisplayHandle>,
    client: &Client,
    manager: &Manager,
    mgr_id: u64,
    slot: Option<&mut ClientHead>,
    snap: &HeadSnapshot,
) -> Option<ClientHead> {
    let mut created = None;
    let ch = match slot {
        Some(existing) => existing,
        None => {
            let dh = dh?;
            let Ok(head) = client.create_resource::<Head, _, State>(
                dh,
                manager.version(),
                HeadData {
                    mgr_id,
                    output_id: snap.id,
                },
            ) else {
                return None;
            };
            manager.head(&head);
            head.name(snap.name.clone());
            head.description(snap.description.clone());
            if let (Ok(w), Ok(h)) = (
                i32::try_from(snap.physical_mm.0),
                i32::try_from(snap.physical_mm.1),
            ) && w > 0
                && h > 0
            {
                head.physical_size(w, h);
            }
            if head.version() >= 2 {
                if !snap.make.is_empty() {
                    head.make(snap.make.clone());
                }
                if !snap.model.is_empty() {
                    head.model(snap.model.clone());
                }
                if let Some(sn) = snap.serial.as_ref().filter(|s| !s.is_empty()) {
                    head.serial_number(sn.clone());
                }
            }
            created = Some(ClientHead {
                head,
                modes: Vec::new(),
                released_modes: BTreeSet::new(),
                current_mode_obj: None,
                last: None,
            });
            created.as_mut()?
        }
    };
    if !ch.head.is_alive() {
        return created;
    }
    ch.released_modes
        .retain(|k| snap.modes.iter().any(|m| m.key() == *k));
    // Update a virtual mode in place, like wlroots. Clients below v3 cannot release modes, so a new
    // object for each size would stay in memory until they disconnect.
    if snap.virtual_mode
        && let (Some((old, res)), Some(&new)) = (ch.modes.first_mut(), snap.modes.first())
        && *old != new
    {
        res.size(new.width, new.height);
        if new.refresh > 0 {
            res.refresh(new.refresh);
        }
        *old = new;
        ch.current_mode_obj = None; // Announce the current mode again with its new size.
    }
    let mut i = 0;
    while i < ch.modes.len() {
        if ch.modes.get(i).is_some_and(|(m, _)| snap.modes.contains(m)) {
            i += 1;
        } else {
            let (_, res) = ch.modes.remove(i);
            if ch.current_mode_obj.as_ref() == Some(&res.id()) {
                ch.current_mode_obj = None;
            }
            if res.is_alive() {
                res.finished();
            }
        }
    }
    if let Some(dh) = dh {
        for &m in &snap.modes {
            if ch.modes.iter().any(|(old, _)| *old == m) || ch.released_modes.contains(&m.key()) {
                continue;
            }
            let data = ModeData {
                mgr_id,
                output_id: snap.id,
            };
            // zwlr_output_mode_v1 caps at version 3 even when manager/head are v4.
            if let Ok(res) =
                client.create_resource::<ModeRes, _, State>(dh, ch.head.version().min(3), data)
            {
                ch.head.mode(&res);
                res.size(m.width, m.height);
                if m.refresh > 0 {
                    res.refresh(m.refresh);
                }
                if m.preferred {
                    res.preferred();
                }
                ch.modes.push((m, res));
            }
        }
    }
    let prev = ch.last.as_ref();
    let resend = prev.is_none_or(|p| !p.enabled);
    if prev.is_none_or(|p| p.enabled != snap.enabled) {
        ch.head.enabled(i32::from(snap.enabled));
    }
    if snap.enabled {
        if let Some(cur) = snap.current_mode
            && let Some((_, res)) = ch.modes.iter().find(|(m, _)| m.key() == cur)
            && (resend || ch.current_mode_obj.as_ref() != Some(&res.id()))
        {
            ch.head.current_mode(res);
            ch.current_mode_obj = Some(res.id());
        }
        if resend || prev.is_some_and(|p| p.position != snap.position) {
            ch.head.position(snap.position.0, snap.position.1);
        }
        if resend || prev.is_some_and(|p| p.transform != snap.transform) {
            ch.head
                .transform(wl_output::Transform::from(snap.transform));
        }
        if resend || prev.is_some_and(|p| (p.scale - snap.scale).abs() > f64::EPSILON) {
            ch.head.scale(snap.scale);
        }
        if ch.head.version() >= 4
            && (resend || prev.is_some_and(|p| p.adaptive_sync != snap.adaptive_sync))
        {
            let vrr = if snap.adaptive_sync {
                AdaptiveSyncState::Enabled
            } else {
                AdaptiveSyncState::Disabled
            };
            ch.head.adaptive_sync(vrr);
        }
    } else {
        ch.current_mode_obj = None;
    }
    ch.last = Some(snap.clone());
    created
}

fn sync_manager(
    dh: Option<&DisplayHandle>,
    client: &Client,
    mgr_id: u64,
    mgr: &mut ClientManager,
    snapshots: &[HeadSnapshot],
    serial: u32,
) {
    mgr.released_heads
        .retain(|id| snapshots.iter().any(|s| s.id == *id));
    let gone: Vec<OutputId> = mgr
        .heads
        .keys()
        .copied()
        .filter(|id| !snapshots.iter().any(|s| s.id == *id))
        .collect();
    for id in gone {
        if let Some(ch) = mgr.heads.remove(&id) {
            for (_, m) in &ch.modes {
                if m.is_alive() {
                    m.finished();
                }
            }
            if ch.head.is_alive() {
                ch.head.finished();
            }
        }
    }
    for snap in snapshots {
        if mgr.released_heads.contains(&snap.id) {
            continue;
        }
        if let Some(ch) = mgr.heads.get_mut(&snap.id) {
            sync_head(dh, client, &mgr.manager, mgr_id, Some(ch), snap);
        } else if let Some(ch) = sync_head(dh, client, &mgr.manager, mgr_id, None, snap) {
            mgr.heads.insert(snap.id, ch);
        }
    }
    if is_alive(&mgr.manager) {
        mgr.manager.done(serial);
    }
}

/// Synchronize bound `zwlr_output_manager_v1` clients with current compositor outputs.
pub(crate) fn sync(state: &mut State) {
    let snapshots = collect_snapshots(state);
    let om = &mut state.proto.output_management;
    om.clients.retain(|_, m| is_alive(&m.manager));
    if snapshots == om.last_snapshots {
        return;
    }
    om.serial = om.serial.wrapping_add(1);
    let serial = om.serial;
    om.last_snapshots = snapshots.clone();
    let dh = state.display.clone();
    for (&mgr_id, mgr) in &mut om.clients {
        if let Some(client) = mgr.manager.client() {
            sync_manager(Some(&dh), &client, mgr_id, mgr, &snapshots, serial);
        }
    }
}

fn build_plans(
    state: &State,
    heads: &BTreeMap<OutputId, HeadRequest>,
) -> Result<(Vec<PrevHead>, Vec<HeadPlan>), BackendError> {
    if !state.driver.supports_output_management() {
        return Err(BackendError::Unsupported);
    }
    let fail = |msg: &str| Err(BackendError::Failed(msg.into()));
    let (mut prevs, mut plans) = (Vec::new(), Vec::new());
    let (mut enabled_count, mut total_pixels) = (0usize, 0u64);
    for entry in state.outputs.entries() {
        let id = entry.id;
        let loc = entry.output.current_location();
        let prev = PrevHead {
            id,
            enabled: entry.is_enabled(),
            powered: entry.is_powered(),
            disabled_by_opm: entry.is_disabled_by_opm(),
            mode: entry.output.current_mode(),
            location: (loc.x, loc.y),
            scale: entry.output.current_scale(),
            transform: entry.output.current_transform(),
            adaptive_sync: state.driver.output_meta(entry).adaptive_sync,
        };
        let Some(req) = heads.get(&id) else {
            return fail("missing head configuration");
        };
        let plan = match req {
            HeadRequest::Disable => HeadPlan::Disable(id),
            HeadRequest::Enable(cfg) => {
                enabled_count += 1;
                let scale_f64 = cfg.scale.unwrap_or_else(|| prev.scale.fractional_scale());
                let Some(scale) = outputs::scale_from_f64(scale_f64) else {
                    return fail("scale must be positive");
                };
                let transform = cfg.transform.unwrap_or(prev.transform);
                let location = cfg.position.unwrap_or(prev.location);
                let adaptive_sync = cfg.adaptive_sync.unwrap_or(prev.adaptive_sync);
                let cur_or_pref = prev.mode.or_else(|| entry.output.preferred_mode());
                let (size, raw_refresh) = match cfg.mode {
                    Some(pair) => pair,
                    None => {
                        let Some(m) = cur_or_pref else {
                            return fail("output has no mode");
                        };
                        let Some(sz) = OutputSize::new(m.size.w, m.size.h) else {
                            return fail("invalid output mode");
                        };
                        (sz, m.refresh)
                    }
                };
                let (w, h) = size.dimensions();
                let pixels = (w as u64).saturating_mul(h as u64);
                total_pixels = total_pixels.saturating_add(pixels);
                if w > MAX_HEAD_DIM
                    || h > MAX_HEAD_DIM
                    || pixels > MAX_HEAD_PIXELS
                    || total_pixels > MAX_TOTAL_PIXELS
                {
                    return fail("mode exceeds framebuffer limits");
                }
                let fb = cur_or_pref.map_or(outputs::DEFAULT_REFRESH_MHZ, |m| m.refresh);
                let refresh = state.driver.resolve_mode(id, size, raw_refresh, fb)?;
                state.driver.test_mode(id, size, refresh)?;
                let Some(log_size) = outputs::logical_size(size, scale_f64, transform) else {
                    return fail("invalid logical output size");
                };
                let (lw, lh) = log_size.dimensions();
                if location.0.checked_add(lw).is_none() || location.1.checked_add(lh).is_none() {
                    return fail("output position overflows");
                }
                state.driver.test_vrr(id, adaptive_sync)?;
                HeadPlan::Enable {
                    id,
                    size,
                    refresh,
                    location,
                    scale,
                    transform,
                    adaptive_sync,
                }
            }
        };
        prevs.push(prev);
        plans.push(plan);
    }
    if enabled_count == 0 {
        return fail("cannot disable the last enabled output");
    }
    Ok((prevs, plans))
}

fn commit_driver(
    state: &mut State,
    plan: &HeadPlan,
    prev: &PrevHead,
    real: &mut DriverState,
) -> Result<(), BackendError> {
    match *plan {
        HeadPlan::Enable {
            id,
            size,
            refresh,
            adaptive_sync,
            ..
        } => {
            if !prev.disabled_by_opm && !real.powered {
                state.driver.set_output_power(id, true)?;
                real.powered = true;
            }
            let next = Mode {
                size: size.dimensions().into(),
                refresh,
            };
            if !prev.enabled || real.mode != Some(next) {
                state.driver.apply_mode(id, size, refresh)?;
                real.mode = Some(next);
            }
            if adaptive_sync != real.adaptive_sync {
                state.driver.use_vrr(id, adaptive_sync)?;
                real.adaptive_sync = adaptive_sync;
            }
        }
        HeadPlan::Disable(id) => {
            if real.powered {
                state.driver.set_output_power(id, false)?;
                real.powered = false;
            }
        }
    }
    Ok(())
}

fn rollback_driver(state: &mut State, prev: &PrevHead, real: &mut DriverState) {
    let id = prev.id;
    if prev.powered && !real.powered && state.driver.set_output_power(id, true).is_ok() {
        real.powered = true;
    }
    // Restore previous mode and VRR before power-off even for a head that was disabled before.
    if let Some(m) = prev.mode
        && real.mode != Some(m)
        && let Some(sz) = OutputSize::new(m.size.w, m.size.h)
        && state.driver.apply_mode(id, sz, m.refresh).is_ok()
    {
        real.mode = Some(m);
    }
    if real.adaptive_sync != prev.adaptive_sync
        && state.driver.use_vrr(id, prev.adaptive_sync).is_ok()
    {
        real.adaptive_sync = prev.adaptive_sync;
    }
    if !prev.powered && real.powered && state.driver.set_output_power(id, false).is_ok() {
        real.powered = false;
    }
}

fn apply_or_test(state: &mut State, cfg_res: &Config, data: &ConfigData, apply: bool) {
    if data.used.swap(true, Ordering::Relaxed) {
        cfg_res.post_error(oc::Error::AlreadyUsed, "configuration already used");
        return;
    }
    if data.cfg_id == 0 {
        return;
    }
    let Some(cfg) = state.proto.output_management.configs.remove(&data.cfg_id) else {
        return;
    };
    if state.proto.output_management.is_obsolete(&cfg) {
        cfg_res.cancelled();
        return;
    }
    if state
        .outputs
        .entries()
        .iter()
        .any(|e| !cfg.heads.contains_key(&e.id))
    {
        cfg_res.post_error(oc::Error::UnconfiguredHead, "not all heads were configured");
        return;
    }
    let Ok((prevs, plans)) = build_plans(state, &cfg.heads) else {
        cfg_res.failed();
        return;
    };
    if !apply {
        cfg_res.succeeded();
        return;
    }
    let desired_bufs: Vec<(OutputId, Option<OutputSize>)> = plans
        .iter()
        .map(|p| match *p {
            HeadPlan::Enable { id, size, .. } => (id, Some(size)),
            HeadPlan::Disable(id) => (id, None),
        })
        .collect();
    let prepared = match state
        .headless
        .as_mut()
        .map(|h| h.prepare_buffers(&desired_bufs))
        .transpose()
    {
        Ok(p) => p,
        Err(_) => {
            cfg_res.failed();
            return;
        }
    };
    let mut reals: Vec<DriverState> = prevs
        .iter()
        .map(|p| DriverState {
            powered: p.powered,
            mode: p.mode,
            adaptive_sync: p.adaptive_sync,
        })
        .collect();
    for (idx, (plan, prev)) in plans.iter().zip(&prevs).enumerate() {
        let Some(real) = reals.get_mut(idx) else {
            continue;
        };
        if commit_driver(state, plan, prev, real).is_err() {
            drop(prepared);
            for j in (0..=idx).rev() {
                if let (Some(p), Some(r)) = (prevs.get(j), reals.get_mut(j)) {
                    rollback_driver(state, p, r);
                }
            }
            let (mut diverged, dh) = (false, state.display.clone());
            for (p, r) in prevs.iter().zip(&reals) {
                let want = DriverState {
                    powered: p.powered,
                    mode: p.mode,
                    adaptive_sync: p.adaptive_sync,
                };
                if *r != want {
                    diverged = true;
                    let enabled = r.powered || (p.enabled && p.disabled_by_opm);
                    state.outputs.restore_power_flags(
                        &dh,
                        p.id,
                        enabled,
                        r.powered,
                        p.disabled_by_opm && !r.powered,
                    );
                    if let Some(m) = r.mode {
                        state.outputs.apply_state(p.id, Some(m), None, None, None);
                    }
                    if r.powered != p.powered {
                        state.proto.output_power.notify_mode(p.id, r.powered);
                    }
                    if !enabled && p.enabled {
                        state.driver.restore_gamma(p.id);
                        state.proto.gamma_control.on_output_removed(p.id);
                    }
                }
            }
            cfg_res.failed();
            if diverged {
                state.sync_outputs();
            }
            return;
        }
    }
    if let (Some(h), Some(p)) = (state.headless.as_mut(), prepared) {
        h.commit_buffers(p);
    }
    let dh = state.display.clone();
    for (plan, prev) in plans.iter().zip(&prevs) {
        match *plan {
            HeadPlan::Enable {
                id,
                size,
                refresh,
                location,
                scale,
                transform,
                ..
            } => {
                let next = Mode {
                    size: size.dimensions().into(),
                    refresh,
                };
                state.outputs.set_enabled(&dh, id, true);
                state.outputs.apply_state(
                    id,
                    Some(next),
                    Some(scale),
                    Some(transform),
                    Some(location),
                );
            }
            HeadPlan::Disable(id) => {
                let out = state.outputs.entry(id).map(|e| e.output.clone());
                state.outputs.set_enabled(&dh, id, false);
                state.driver.restore_gamma(id);
                state.proto.gamma_control.on_output_removed(id);
                if let Some(out) = out {
                    crate::proto::layer_shell::on_output_removed(state, id, &out);
                }
            }
        }
        let now_powered = state.outputs.is_powered(prev.id);
        if now_powered != prev.powered {
            state.proto.output_power.notify_mode(prev.id, now_powered);
            if now_powered {
                crate::proto::session_lock::on_output_woke(state, prev.id);
            }
        }
    }
    cfg_res.succeeded();
    state.sync_outputs();
}

fn validate_config_head(
    state: &State,
    res: &Config,
    data: &ConfigData,
    head: &Head,
) -> Option<OutputId> {
    if data.used.load(Ordering::Relaxed) {
        res.post_error(oc::Error::AlreadyUsed, "configuration already used");
        return None;
    }
    if data.cfg_id == 0 {
        return None;
    }
    let om = &state.proto.output_management;
    let cfg = om.configs.get(&data.cfg_id)?;
    if om.is_obsolete(cfg) {
        return None;
    }
    let hdata = head.data::<HeadData>().filter(|h| h.mgr_id == cfg.mgr_id)?;
    if cfg.heads.contains_key(&hdata.output_id) {
        res.post_error(oc::Error::AlreadyConfiguredHead, "head already configured");
        return None;
    }
    Some(hdata.output_id)
}

fn destroy_config_children(state: &mut State, data: &ConfigData) {
    if data.cfg_id != 0 {
        state.proto.output_management.configs.remove(&data.cfg_id);
    }
    let backend = state.display.backend_handle();
    for cid in data.take_children() {
        let _ = backend.destroy_object::<State>(&cid);
    }
}

impl GlobalDispatch<Manager, ()> for State {
    fn bind(
        state: &mut Self,
        dh: &DisplayHandle,
        client: &Client,
        resource: New<Manager>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        let cid = client.id();
        if !state.proto.output_management.try_inc(&cid) {
            init.init(
                resource,
                ManagerData {
                    mgr_id: 0,
                    counted: false,
                },
            );
            post_limit_error(dh, client);
            return;
        }
        let snapshots = collect_snapshots(state);
        let om = &mut state.proto.output_management;
        om.clients.retain(|_, m| is_alive(&m.manager));
        let mgr_id = om.next_mgr;
        om.next_mgr = mgr_id.saturating_add(1);
        let manager = init.init(
            resource,
            ManagerData {
                mgr_id,
                counted: true,
            },
        );
        if om.last_snapshots != snapshots {
            if !om.last_snapshots.is_empty() {
                om.serial = om.serial.wrapping_add(1);
            }
            om.last_snapshots = snapshots.clone();
        }
        let serial = om.serial;
        let mut cm = ClientManager {
            manager,
            heads: BTreeMap::new(),
            released_heads: BTreeSet::new(),
        };
        sync_manager(Some(dh), client, mgr_id, &mut cm, &snapshots, serial);
        om.clients.insert(mgr_id, cm);
    }
}

impl Dispatch<Manager, ManagerData> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        res: &Manager,
        request: om::Request,
        data: &ManagerData,
        dh: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        let om = &mut state.proto.output_management;
        match request {
            om::Request::CreateConfiguration { id, serial } => {
                if !om.try_inc(&client.id()) {
                    init.init(id, ConfigData::new(0, false));
                    post_limit_error(dh, client);
                    return;
                }
                let valid = serial == om.serial && om.clients.contains_key(&data.mgr_id);
                if !valid {
                    let cfg_res = init.init(id, ConfigData::new(0, true));
                    cfg_res.cancelled();
                    return;
                }
                let cfg_id = om.next_cfg;
                om.next_cfg = cfg_id.saturating_add(1);
                init.init(id, ConfigData::new(cfg_id, true));
                om.configs.insert(
                    cfg_id,
                    PendingConfig {
                        mgr_id: data.mgr_id,
                        serial,
                        heads: BTreeMap::new(),
                    },
                );
            }
            om::Request::Stop => {
                if om.clients.remove(&data.mgr_id).is_some() && res.is_alive() {
                    res.finished();
                }
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, cid: ClientId, _: &Manager, data: &ManagerData) {
        state.proto.output_management.clients.remove(&data.mgr_id);
        state.proto.output_management.dec(&cid, data.counted);
    }
}

impl Dispatch<Head, HeadData> for State {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &Head,
        _: oh::Request,
        _: &HeadData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }

    fn destroyed(state: &mut Self, _: ClientId, res: &Head, data: &HeadData) {
        let om = &mut state.proto.output_management;
        let still_exists = om.last_snapshots.iter().any(|s| s.id == data.output_id);
        if let Some(mgr) = om.clients.get_mut(&data.mgr_id)
            && mgr
                .heads
                .get(&data.output_id)
                .is_some_and(|ch| ch.head.id() == res.id())
        {
            mgr.heads.remove(&data.output_id);
            if still_exists {
                mgr.released_heads.insert(data.output_id);
            }
        }
    }
}

impl Dispatch<ModeRes, ModeData> for State {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &ModeRes,
        _: omd::Request,
        _: &ModeData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }

    fn destroyed(state: &mut Self, _: ClientId, res: &ModeRes, data: &ModeData) {
        let om = &mut state.proto.output_management;
        if let Some(mgr) = om.clients.get_mut(&data.mgr_id)
            && let Some(ch) = mgr.heads.get_mut(&data.output_id)
            && let Some(i) = ch.modes.iter().position(|(_, m)| m.id() == res.id())
        {
            let key = ch.modes.remove(i).0.key();
            if ch
                .last
                .as_ref()
                .is_some_and(|s| s.modes.iter().any(|m| m.key() == key))
            {
                ch.released_modes.insert(key);
            }
        }
    }
}

impl Dispatch<Config, ConfigData> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        res: &Config,
        request: oc::Request,
        data: &ConfigData,
        dh: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        match request {
            oc::Request::EnableHead { id, head } => {
                if !state.proto.output_management.try_inc(&client.id()) {
                    init.init(
                        id,
                        ConfigHeadData {
                            cfg_id: 0,
                            output_id: None,
                            counted: false,
                        },
                    );
                    post_limit_error(dh, client);
                    return;
                }
                let child = if let Some(oid) = validate_config_head(state, res, data, &head)
                    && let Some(cfg) = state.proto.output_management.configs.get_mut(&data.cfg_id)
                {
                    cfg.heads
                        .insert(oid, HeadRequest::Enable(EnabledRequest::default()));
                    init.init(
                        id,
                        ConfigHeadData {
                            cfg_id: data.cfg_id,
                            output_id: Some(oid),
                            counted: true,
                        },
                    )
                } else {
                    init.init(
                        id,
                        ConfigHeadData {
                            cfg_id: 0,
                            output_id: None,
                            counted: true,
                        },
                    )
                };
                data.push_child(child.id());
            }
            oc::Request::DisableHead { head } => {
                if let Some(oid) = validate_config_head(state, res, data, &head)
                    && let Some(cfg) = state.proto.output_management.configs.get_mut(&data.cfg_id)
                {
                    cfg.heads.insert(oid, HeadRequest::Disable);
                }
            }
            oc::Request::Apply => apply_or_test(state, res, data, true),
            oc::Request::Test => apply_or_test(state, res, data, false),
            oc::Request::Destroy => destroy_config_children(state, data),
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, cid: ClientId, _: &Config, data: &ConfigData) {
        destroy_config_children(state, data);
        state.proto.output_management.dec(&cid, data.counted);
    }
}

impl Dispatch<ConfigHead, ConfigHeadData> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        res: &ConfigHead,
        request: och::Request,
        data: &ConfigHeadData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let Some(output_id) = data.output_id else {
            return;
        };
        let om = &mut state.proto.output_management;
        let Some(cfg) = om.configs.get(&data.cfg_id) else {
            return;
        };
        // Ignore queued setters on obsolete/stopped-manager configs so apply/test sends `cancelled`.
        if om.is_obsolete(cfg) {
            return;
        }
        let mgr_id = cfg.mgr_id;
        let mode_parsed = match &request {
            och::Request::SetMode { mode } => mode.data::<ModeData>().and_then(|md| {
                if md.mgr_id != mgr_id || md.output_id != output_id {
                    return None;
                }
                let head = om.clients.get(&mgr_id)?.heads.get(&output_id)?;
                let (m, _) = head.modes.iter().find(|(_, r)| r.id() == mode.id())?;
                OutputSize::new(m.width, m.height).map(|s| (s, m.refresh))
            }),
            _ => None,
        };
        let Some(HeadRequest::Enable(req)) = om
            .configs
            .get_mut(&data.cfg_id)
            .and_then(|c| c.heads.get_mut(&output_id))
        else {
            return;
        };
        match request {
            och::Request::SetMode { .. } => {
                if req.mode.is_some() {
                    res.post_error(och::Error::AlreadySet, "mode already set");
                } else if let Some(parsed) = mode_parsed {
                    req.mode = Some(parsed);
                } else {
                    res.post_error(och::Error::InvalidMode, "mode does not belong to head");
                }
            }
            och::Request::SetCustomMode {
                width,
                height,
                refresh,
            } => match OutputSize::new(width, height).filter(|_| refresh >= 0) {
                _ if req.mode.is_some() => {
                    res.post_error(och::Error::AlreadySet, "mode already set")
                }
                Some(sz) => req.mode = Some((sz, refresh)),
                None => res.post_error(och::Error::InvalidCustomMode, "invalid custom mode"),
            },
            och::Request::SetPosition { x, y } => {
                if req.position.is_some() {
                    res.post_error(och::Error::AlreadySet, "position already set");
                } else {
                    req.position = Some((x, y));
                }
            }
            och::Request::SetTransform { transform } => match from_wl_transform(transform) {
                _ if req.transform.is_some() => {
                    res.post_error(och::Error::AlreadySet, "transform already set")
                }
                Some(tf) => req.transform = Some(tf),
                None => res.post_error(och::Error::InvalidTransform, "invalid transform"),
            },
            och::Request::SetScale { scale } => {
                if req.scale.is_some() {
                    res.post_error(och::Error::AlreadySet, "scale already set");
                } else if !scale.is_finite() || scale <= 0.0 {
                    res.post_error(och::Error::InvalidScale, "scale must be positive");
                } else {
                    req.scale = Some(scale);
                }
            }
            och::Request::SetAdaptiveSync { state: vrr } => match vrr {
                _ if req.adaptive_sync.is_some() => {
                    res.post_error(och::Error::AlreadySet, "adaptive sync already set")
                }
                WEnum::Value(AdaptiveSyncState::Disabled) => req.adaptive_sync = Some(false),
                WEnum::Value(AdaptiveSyncState::Enabled) => req.adaptive_sync = Some(true),
                WEnum::Value(_) | WEnum::Unknown(_) => res.post_error(
                    och::Error::InvalidAdaptiveSyncState,
                    "invalid adaptive sync state",
                ),
            },
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, cid: ClientId, _: &ConfigHead, data: &ConfigHeadData) {
        state.proto.output_management.dec(&cid, data.counted);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        display::{
            step,
            tests::{TestClient, setup_with},
        },
        driver::Driver,
        headless::Headless,
        outputs::OutputSpec,
    };
    use qtile_core::{Core, OutputSize, command::Target};
    use rustix::fs::{MemfdFlags, memfd_create};
    use serde_json::Map;
    use smithay::reexports::{
        wayland_protocols::ext::session_lock::v1::client::{
            ext_session_lock_manager_v1::ExtSessionLockManagerV1,
            ext_session_lock_v1::{self as c_sl, ExtSessionLockV1},
        },
        wayland_protocols_wlr::{
            layer_shell::v1::client::{
                zwlr_layer_shell_v1::{Layer as CLayer, ZwlrLayerShellV1},
                zwlr_layer_surface_v1::{
                    self as c_ls, KeyboardInteractivity as CKb, ZwlrLayerSurfaceV1,
                },
            },
            output_management::v1::client::{
                zwlr_output_configuration_head_v1::ZwlrOutputConfigurationHeadV1 as ClientCfgHead,
                zwlr_output_configuration_v1::{
                    self as c_oc, ZwlrOutputConfigurationV1 as ClientCfg,
                },
                zwlr_output_head_v1::{
                    self as c_oh, AdaptiveSyncState as ClientVrr, ZwlrOutputHeadV1 as ClientHeadObj,
                },
                zwlr_output_manager_v1::{self as c_om, ZwlrOutputManagerV1 as ClientMgr},
                zwlr_output_mode_v1::{self as c_omd, ZwlrOutputModeV1 as ClientMode},
            },
        },
        wayland_server::Display,
    };
    use std::error::Error;
    use std::{fs::File, os::fd::AsFd, os::unix::fs::FileExt};
    use wayland_client::{
        Connection, Dispatch as CDispatch, Proxy, QueueHandle, WEnum,
        backend::WaylandError,
        delegate_noop,
        protocol::{
            wl_buffer, wl_callback, wl_compositor, wl_output as c_out, wl_registry, wl_shm,
            wl_shm_pool, wl_surface,
        },
    };

    type TestResult = Result<(), Box<dyn Error>>;
    type ScreenRect = (i64, i64, i64, i64);
    type DualSetup = (Display<State>, State, OutputId, OutputId);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Outcome {
        Succeeded,
        Failed,
        Cancelled,
    }

    #[derive(Default)]
    struct HeadView {
        obj: Option<ClientHeadObj>,
        modes: Vec<ClientMode>,
        finished: bool,
        make: Option<String>,
        phys: Option<(i32, i32)>,
        vrr: Option<ClientVrr>,
    }

    struct ClientData {
        max_ver: u32,
        bind_outputs: bool,
        reg: Option<wl_registry::WlRegistry>,
        mgr: Option<ClientMgr>,
        lock_mgr: Option<ExtSessionLockManagerV1>,
        layer_shell: Option<ZwlrLayerShellV1>,
        compositor: Option<wl_compositor::WlCompositor>,
        shm: Option<wl_shm::WlShm>,
        wl_output_names: Vec<(u32, u32)>,
        wl_outputs: Vec<c_out::WlOutput>,
        wl_output_globals: usize,
        wl_output_events: usize,
        layer_serial: Option<u32>,
        layer_closed: bool,
        mgr_finished: bool,
        locked: bool,
        serial: Option<u32>,
        dones: usize,
        heads: Vec<HeadView>,
        last_mode_size: Option<(i32, i32)>,
        outcomes: Vec<(u32, Outcome)>,
    }

    impl ClientData {
        fn new(max_ver: u32, bind_outputs: bool) -> Self {
            Self {
                max_ver,
                bind_outputs,
                reg: None,
                mgr: None,
                lock_mgr: None,
                layer_shell: None,
                compositor: None,
                shm: None,
                wl_output_names: Vec::new(),
                wl_outputs: Vec::new(),
                wl_output_globals: 0,
                wl_output_events: 0,
                layer_serial: None,
                layer_closed: false,
                mgr_finished: false,
                locked: false,
                serial: None,
                dones: 0,
                heads: Vec::new(),
                last_mode_size: None,
                outcomes: Vec::new(),
            }
        }
    }

    delegate_noop!(ClientData: ignore ClientCfgHead);
    delegate_noop!(ClientData: ignore ExtSessionLockManagerV1);
    delegate_noop!(ClientData: ignore ZwlrLayerShellV1);
    delegate_noop!(ClientData: ignore wl_compositor::WlCompositor);
    delegate_noop!(ClientData: ignore wl_surface::WlSurface);
    delegate_noop!(ClientData: ignore wl_shm::WlShm);
    delegate_noop!(ClientData: ignore wl_shm_pool::WlShmPool);
    delegate_noop!(ClientData: ignore wl_buffer::WlBuffer);
    delegate_noop!(ClientData: ignore wl_callback::WlCallback);

    impl CDispatch<wl_registry::WlRegistry, ()> for ClientData {
        fn event(
            s: &mut Self,
            reg: &wl_registry::WlRegistry,
            ev: wl_registry::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if s.reg.is_none() {
                s.reg = Some(reg.clone());
            }
            match ev {
                wl_registry::Event::Global {
                    name,
                    interface,
                    version,
                } => match interface.as_str() {
                    "zwlr_output_manager_v1" => {
                        s.mgr = Some(reg.bind(name, version.min(s.max_ver), qh, ()))
                    }
                    "ext_session_lock_manager_v1" => {
                        s.lock_mgr = Some(reg.bind(name, version.min(1), qh, ()))
                    }
                    "zwlr_layer_shell_v1" => {
                        s.layer_shell = Some(reg.bind(name, version.min(4), qh, ()))
                    }
                    "wl_compositor" => s.compositor = Some(reg.bind(name, version.min(6), qh, ())),
                    "wl_shm" => s.shm = Some(reg.bind(name, version.min(1), qh, ())),
                    "wl_output" => {
                        s.wl_output_globals += 1;
                        s.wl_output_names.push((name, version.min(4)));
                        if s.bind_outputs {
                            s.wl_outputs.push(reg.bind(name, version.min(4), qh, ()));
                        }
                    }
                    _ => {}
                },
                wl_registry::Event::GlobalRemove { .. } => {
                    s.wl_output_globals = s.wl_output_globals.saturating_sub(1);
                }
                _ => {}
            }
        }
    }

    impl CDispatch<c_out::WlOutput, ()> for ClientData {
        fn event(
            s: &mut Self,
            _: &c_out::WlOutput,
            _: c_out::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            s.wl_output_events += 1;
        }
    }

    impl CDispatch<ZwlrLayerSurfaceV1, ()> for ClientData {
        fn event(
            s: &mut Self,
            _: &ZwlrLayerSurfaceV1,
            ev: c_ls::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match ev {
                c_ls::Event::Configure { serial, .. } => s.layer_serial = Some(serial),
                c_ls::Event::Closed => s.layer_closed = true,
                _ => {}
            }
        }
    }

    impl CDispatch<ExtSessionLockV1, ()> for ClientData {
        fn event(
            s: &mut Self,
            _: &ExtSessionLockV1,
            ev: c_sl::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if matches!(ev, c_sl::Event::Locked) {
                s.locked = true;
            }
        }
    }

    impl CDispatch<ClientMgr, ()> for ClientData {
        fn event(
            s: &mut Self,
            _: &ClientMgr,
            ev: c_om::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match ev {
                c_om::Event::Head { head } => s.heads.push(HeadView {
                    obj: Some(head),
                    ..HeadView::default()
                }),
                c_om::Event::Done { serial } => {
                    s.serial = Some(serial);
                    s.dones += 1;
                }
                c_om::Event::Finished => s.mgr_finished = true,
                _ => {}
            }
        }
        wayland_client::event_created_child!(ClientData, ClientMgr, [c_om::EVT_HEAD_OPCODE => (ClientHeadObj, ())]);
    }

    impl CDispatch<ClientHeadObj, ()> for ClientData {
        fn event(
            s: &mut Self,
            head: &ClientHeadObj,
            ev: c_oh::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            let Some(v) = s
                .heads
                .iter_mut()
                .find(|h| h.obj.as_ref().is_some_and(|o| o.id() == head.id()))
            else {
                return;
            };
            match ev {
                c_oh::Event::Mode { mode } => v.modes.push(mode),
                c_oh::Event::Make { make } => v.make = Some(make),
                c_oh::Event::PhysicalSize { width, height } => v.phys = Some((width, height)),
                c_oh::Event::AdaptiveSync {
                    state: WEnum::Value(a),
                } => v.vrr = Some(a),
                c_oh::Event::Finished => v.finished = true,
                _ => {}
            }
        }
        wayland_client::event_created_child!(ClientData, ClientHeadObj, [c_oh::EVT_MODE_OPCODE => (ClientMode, ())]);
    }

    impl CDispatch<ClientMode, ()> for ClientData {
        fn event(
            s: &mut Self,
            _: &ClientMode,
            ev: c_omd::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let c_omd::Event::Size { width, height } = ev {
                s.last_mode_size = Some((width, height));
            }
        }
    }

    impl CDispatch<ClientCfg, u32> for ClientData {
        fn event(
            s: &mut Self,
            _: &ClientCfg,
            ev: c_oc::Event,
            key: &u32,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            let out = match ev {
                c_oc::Event::Succeeded => Outcome::Succeeded,
                c_oc::Event::Failed => Outcome::Failed,
                c_oc::Event::Cancelled => Outcome::Cancelled,
                _ => return,
            };
            s.outcomes.push((*key, out));
        }
    }

    fn connect(
        d: &mut Display<State>,
        s: &mut State,
        ver: u32,
    ) -> Result<TestClient<ClientData>, Box<dyn Error>> {
        TestClient::connect_with(d, s, ClientData::new(ver, true))
    }

    fn head(c: &TestClient<ClientData>, i: usize) -> Result<&ClientHeadObj, &'static str> {
        c.data
            .heads
            .get(i)
            .and_then(|h| h.obj.as_ref())
            .ok_or("missing head")
    }

    fn run_cfg(
        c: &mut TestClient<ClientData>,
        d: &mut Display<State>,
        s: &mut State,
        serial: u32,
        apply: bool,
        build: impl FnOnce(&ClientCfg, &TestClient<ClientData>) -> TestResult,
    ) -> Result<Outcome, Box<dyn Error>> {
        let key = c.data.outcomes.len() as u32 + 1;
        let cfg = c
            .data
            .mgr
            .as_ref()
            .ok_or("missing mgr")?
            .create_configuration(serial, &c.qh, key);
        build(&cfg, c)?;
        if apply {
            cfg.apply();
        } else {
            cfg.test();
        }
        c.try_sync(d, s)?;
        cfg.destroy();
        c.try_sync(d, s)?;
        c.data
            .outcomes
            .last()
            .filter(|(k, _)| *k == key)
            .map(|(_, o)| *o)
            .ok_or_else(|| "missing outcome".into())
    }

    fn core_rects(state: &mut State) -> Result<Vec<ScreenRect>, Box<dyn Error>> {
        let out = state
            .core
            .dispatch(&Target::Root, "get_screens", &[], &Map::new(), false)?;
        out.value
            .as_array()
            .ok_or("array")?
            .iter()
            .map(|v| {
                Ok((
                    v.get("x").and_then(|x| x.as_i64()).ok_or("x")?,
                    v.get("y").and_then(|x| x.as_i64()).ok_or("y")?,
                    v.get("width").and_then(|x| x.as_i64()).ok_or("w")?,
                    v.get("height").and_then(|x| x.as_i64()).ok_or("h")?,
                ))
            })
            .collect()
    }

    fn setup_dual() -> Result<DualSetup, Box<dyn Error>> {
        let (s1, s2) = (
            OutputSize::new(800, 600).ok_or("s1")?,
            OutputSize::new(1024, 768).ok_or("s2")?,
        );
        let (display, mut state) = setup_with(Core::new(s1), None);
        let id1 = state.outputs.primary_id().ok_or("primary")?;
        let mut spec2 = OutputSpec::new("qtile-1-2".into(), "Headless", s2);
        spec2.location = (800, 0);
        let id2 = state.add_output(spec2);
        Ok((display, state, id1, id2))
    }

    #[test]
    fn stale_serial_obsolete_mode_and_destroyed_output_cancel() -> TestResult {
        let (mut d, mut s, id1, id2) = setup_dual()?;
        let mut c = connect(&mut d, &mut s, 4)?;
        let ser = c.data.serial.ok_or("serial")?;
        assert_eq!(
            run_cfg(
                &mut c,
                &mut d,
                &mut s,
                ser.wrapping_sub(1),
                true,
                |cfg, c| {
                    cfg.enable_head(head(c, 0)?, &c.qh, ()).set_position(10, 20);
                    cfg.enable_head(head(c, 1)?, &c.qh, ());
                    Ok(())
                }
            )?,
            Outcome::Cancelled
        );

        // Evicted mode queued on an obsolete config is ignored; apply gives one `cancelled`.
        let mut c2 = connect(&mut d, &mut s, 4)?;
        let ser = c.data.serial.ok_or("s")?;
        assert_eq!(
            run_cfg(&mut c, &mut d, &mut s, ser, true, |cfg, c| {
                cfg.enable_head(head(c, 0)?, &c.qh, ())
                    .set_custom_mode(640, 480, 60_000);
                cfg.enable_head(head(c, 1)?, &c.qh, ());
                Ok(())
            })?,
            Outcome::Succeeded
        );
        let evicted = c
            .data
            .heads
            .first()
            .and_then(|h| h.modes.last())
            .cloned()
            .ok_or("custom mode")?;
        let stale_cfg = c.data.mgr.as_ref().ok_or("mgr")?.create_configuration(
            c.data.serial.ok_or("s")?,
            &c.qh,
            77,
        );
        let stale_ch = stale_cfg.enable_head(head(&c, 0)?, &c.qh, ());
        stale_cfg.enable_head(head(&c, 1)?, &c.qh, ());
        c.try_sync(&mut d, &mut s)?;
        c2.try_sync(&mut d, &mut s)?;
        for n in 1..=9 {
            let ser2 = c2.data.serial.ok_or("s2")?;
            assert_eq!(
                run_cfg(&mut c2, &mut d, &mut s, ser2, true, |cfg, c| {
                    cfg.enable_head(head(c, 0)?, &c.qh, ()).set_custom_mode(
                        640 + n * 8,
                        480,
                        60_000,
                    );
                    cfg.enable_head(head(c, 1)?, &c.qh, ());
                    Ok(())
                })?,
                Outcome::Succeeded
            );
        }
        assert!(s.outputs.entry(id1).map_or(0, |e| e.output.modes().len()) <= 9);
        stale_ch.set_mode(&evicted);
        stale_cfg.apply();
        c.try_sync(&mut d, &mut s)?;
        assert!(c.conn.protocol_error().is_none());
        assert_eq!(
            c.data
                .outcomes
                .iter()
                .filter(|(k, _)| *k == 77)
                .collect::<Vec<_>>(),
            vec![&(77, Outcome::Cancelled)]
        );
        stale_cfg.destroy();

        // Destroyed output during pending configuration cancels cleanly.
        let cfg2 = c.data.mgr.as_ref().ok_or("mgr")?.create_configuration(
            c.data.serial.ok_or("s")?,
            &c.qh,
            9,
        );
        cfg2.enable_head(head(&c, 0)?, &c.qh, ())
            .set_position(99, 99);
        cfg2.enable_head(head(&c, 1)?, &c.qh, ());
        c.try_sync(&mut d, &mut s)?;
        assert!(s.remove_output(id2));
        cfg2.apply();
        c.try_sync(&mut d, &mut s)?;
        assert_eq!(c.data.outcomes.last(), Some(&(9, Outcome::Cancelled)));
        assert!(c.data.heads.get(1).is_some_and(|h| h.finished));
        assert_eq!(
            s.outputs.entry(id1).map(|e| e.output.current_location()),
            Some((0, 0).into())
        );
        cfg2.destroy();
        Ok(())
    }

    #[test]
    fn protocol_errors_and_per_client_object_limit() -> TestResult {
        for (code, setup) in [
            (
                och::Error::InvalidScale as u32,
                Box::new(
                    |cfg: &ClientCfg, c: &TestClient<ClientData>| -> TestResult {
                        cfg.enable_head(head(c, 0)?, &c.qh, ()).set_scale(0.0);
                        Ok(())
                    },
                )
                    as Box<dyn FnOnce(&ClientCfg, &TestClient<ClientData>) -> TestResult>,
            ),
            (
                oc::Error::AlreadyConfiguredHead as u32,
                Box::new(
                    |cfg: &ClientCfg, c: &TestClient<ClientData>| -> TestResult {
                        cfg.enable_head(head(c, 0)?, &c.qh, ());
                        cfg.disable_head(head(c, 0)?);
                        Ok(())
                    },
                ),
            ),
            (
                oc::Error::UnconfiguredHead as u32,
                Box::new(
                    |cfg: &ClientCfg, c: &TestClient<ClientData>| -> TestResult {
                        cfg.enable_head(head(c, 0)?, &c.qh, ());
                        cfg.apply();
                        Ok(())
                    },
                ),
            ),
        ] {
            let (mut d, mut s, _, _) = setup_dual()?;
            let mut c = connect(&mut d, &mut s, 4)?;
            let cfg = c.data.mgr.as_ref().ok_or("mgr")?.create_configuration(
                c.data.serial.ok_or("ser")?,
                &c.qh,
                1,
            );
            setup(&cfg, &c)?;
            let _ = c.try_sync(&mut d, &mut s);
            assert_eq!(c.conn.protocol_error().map(|e| e.code), Some(code));
        }

        // Exceeding MAX_OBJECTS_PER_CLIENT disconnects only the offending client.
        let (mut d, mut s, _, _) = setup_dual()?;
        let mut offender = connect(&mut d, &mut s, 4)?;
        let mut healthy = connect(&mut d, &mut s, 4)?;
        let ser = offender.data.serial.ok_or("ser")?;
        let mut cfgs = Vec::new();
        for i in 0..=(MAX_OBJECTS_PER_CLIENT as u32) {
            cfgs.push(
                offender
                    .data
                    .mgr
                    .as_ref()
                    .ok_or("mgr")?
                    .create_configuration(ser, &offender.qh, i),
            );
            if offender.try_sync(&mut d, &mut s).is_err() {
                break;
            }
        }
        // libwayland reports `wl_display.error.no_memory` as ENOMEM.
        let Some(WaylandError::Io(err)) = offender.conn.backend().last_error() else {
            return Err("expected no_memory".into());
        };
        assert_eq!(err.raw_os_error(), Some(libc::ENOMEM));
        drop((cfgs, offender));
        step(&mut d, &mut s)?;
        let hser = healthy.data.serial.ok_or("hser")?;
        assert_eq!(
            run_cfg(&mut healthy, &mut d, &mut s, hser, false, |cfg, c| {
                cfg.enable_head(head(c, 0)?, &c.qh, ());
                cfg.enable_head(head(c, 1)?, &c.qh, ());
                Ok(())
            })?,
            Outcome::Succeeded
        );
        Ok(())
    }

    #[test]
    fn virtual_mode_object_is_reused_for_each_size() -> TestResult {
        let changes = MAX_OBJECTS_PER_CLIENT as i32 + 8;
        for ver in [2, 3] {
            let (mut d, mut s, id1, _) = setup_dual()?;
            let mut c = connect(&mut d, &mut s, ver)?;
            let mut set_size = |c: &mut TestClient<ClientData>, s: &mut State, width| {
                let ser = c.data.serial.ok_or("ser")?;
                run_cfg(c, &mut d, s, ser, true, |cfg, c| {
                    cfg.enable_head(head(c, 0)?, &c.qh, ())
                        .set_custom_mode(width, 480, 60_000);
                    cfg.enable_head(head(c, 1)?, &c.qh, ());
                    Ok(())
                })
            };
            for n in 0..changes {
                assert_eq!(set_size(&mut c, &mut s, 640 + n)?, Outcome::Succeeded);
            }
            let last = (640 + changes - 1, 480);
            assert_eq!(c.data.heads.first().map(|h| h.modes.len()), Some(1));
            assert_eq!(c.data.last_mode_size, Some(last));
            // Destroyed configurations and their heads are uncounted; only the manager is left.
            let counts = &s.proto.output_management.client_objects;
            assert_eq!(counts.values().copied().collect::<Vec<_>>(), vec![1]);

            // The object stands for its latest advertised size, not for its first one.
            let mode = c.data.heads.first().and_then(|h| h.modes.first().cloned());
            let mode = mode.ok_or("mode")?;
            let ser = c.data.serial.ok_or("ser")?;
            assert_eq!(
                run_cfg(&mut c, &mut d, &mut s, ser, true, |cfg, c| {
                    cfg.enable_head(head(c, 0)?, &c.qh, ()).set_mode(&mode);
                    cfg.enable_head(head(c, 1)?, &c.qh, ());
                    Ok(())
                })?,
                Outcome::Succeeded
            );
            let size = s.outputs.entry(id1).and_then(|e| e.output.current_mode());
            assert_eq!(size.map(|m| (m.size.w, m.size.h)), Some(last));
        }
        Ok(())
    }

    #[test]
    fn test_limits_alloc_failure_and_disabled_head_mode_rollback() -> TestResult {
        let (mut d, mut s, id1, id2) = setup_dual()?;
        s.headless = Some(Headless::new_for(&s.outputs)?);
        let mut c = connect(&mut d, &mut s, 4)?;
        let mut obs = connect(&mut d, &mut s, 4)?;
        let before = core_rects(&mut s)?;
        let ser = c.data.serial.ok_or("ser")?;

        assert_eq!(
            run_cfg(&mut c, &mut d, &mut s, ser, false, |cfg, c| {
                cfg.enable_head(head(c, 0)?, &c.qh, ()).set_scale(2.0);
                cfg.disable_head(head(c, 1)?);
                Ok(())
            })?,
            Outcome::Succeeded
        );
        assert_eq!(core_rects(&mut s)?, before);

        for (w, h, r, sc, pos) in [
            (16384, 16384, 60_000, 1.0, (0, 0)),
            (800, 600, 500, 1.0, (0, 0)),
            (800, 600, 60_000, 10000.0, (0, 0)),
            (800, 600, 60_000, 1.0, (i32::MAX, 0)),
        ] {
            assert_eq!(
                run_cfg(&mut c, &mut d, &mut s, ser, true, |cfg, c| {
                    let ch = cfg.enable_head(head(c, 0)?, &c.qh, ());
                    ch.set_custom_mode(w, h, r);
                    ch.set_scale(sc);
                    ch.set_position(pos.0, pos.1);
                    cfg.enable_head(head(c, 1)?, &c.qh, ());
                    Ok(())
                })?,
                Outcome::Failed
            );
        }

        // Failed headless framebuffer allocation returns `failed` and compositor continues.
        s.headless
            .as_mut()
            .ok_or("hl")?
            .set_fail_alloc_for(Some(id2));
        assert_eq!(
            run_cfg(&mut c, &mut d, &mut s, ser, true, |cfg, c| {
                cfg.enable_head(head(c, 0)?, &c.qh, ()).set_position(20, 20);
                cfg.enable_head(head(c, 1)?, &c.qh, ())
                    .set_custom_mode(640, 480, 60_000);
                Ok(())
            })?,
            Outcome::Failed
        );
        s.headless.as_mut().ok_or("hl")?.set_fail_alloc_for(None);
        assert_eq!(core_rects(&mut s)?, before);
        s.dirty = true;
        s.present_headless()?;

        // Disable head 1, then fail head 2 commit after enabling head 1 with a new mode:
        // head 1 must roll back BOTH its previous 800x600 mode and powered-off state, publishing nothing.
        assert_eq!(
            run_cfg(&mut c, &mut d, &mut s, ser, true, |cfg, c| {
                cfg.disable_head(head(c, 0)?);
                cfg.enable_head(head(c, 1)?, &c.qh, ());
                Ok(())
            })?,
            Outcome::Succeeded
        );
        // The disabled head's framebuffer is freed on commit and not reallocated by the next frame.
        let has_buffer = |s: &State, id| s.headless.as_ref().map(|h| h.has_buffer(id));
        assert_eq!(has_buffer(&s, id1), Some(false));
        s.present_headless()?;
        assert_eq!(
            (has_buffer(&s, id1), has_buffer(&s, id2)),
            (Some(false), Some(true))
        );
        obs.try_sync(&mut d, &mut s)?;
        let (obs_wl, obs_dones, ser) = (
            obs.data.wl_output_events,
            obs.data.dones,
            c.data.serial.ok_or("ser")?,
        );
        s.driver.set_headless_fail_mode(Some(id2));
        assert_eq!(
            run_cfg(&mut c, &mut d, &mut s, ser, true, |cfg, c| {
                cfg.enable_head(head(c, 0)?, &c.qh, ())
                    .set_custom_mode(640, 480, 60_000);
                cfg.enable_head(head(c, 1)?, &c.qh, ())
                    .set_custom_mode(640, 480, 60_000);
                Ok(())
            })?,
            Outcome::Failed
        );
        obs.try_sync(&mut d, &mut s)?;
        s.driver.set_headless_fail_mode(None);
        assert!(!s.outputs.is_enabled(id1) && !s.outputs.is_powered(id1));
        assert_eq!(
            s.driver.last_headless_mode(id1),
            Some((OutputSize::new(800, 600).ok_or("s")?, 60_000))
        );
        assert_eq!(
            (obs.data.wl_output_events, obs.data.dones),
            (obs_wl, obs_dones)
        );

        // Failed rollback reconciles software state with driver state.
        s.driver.set_headless_fail_mode(Some(id2));
        s.driver.set_headless_fail_power(Some((id1, false)));
        assert_eq!(
            run_cfg(&mut c, &mut d, &mut s, ser, true, |cfg, c| {
                cfg.enable_head(head(c, 0)?, &c.qh, ());
                cfg.enable_head(head(c, 1)?, &c.qh, ())
                    .set_custom_mode(640, 480, 60_000);
                Ok(())
            })?,
            Outcome::Failed
        );
        s.driver.set_headless_fail_mode(None);
        s.driver.set_headless_fail_power(None);
        assert!(s.outputs.is_powered(id1) && s.outputs.is_enabled(id1));
        Ok(())
    }

    #[test]
    fn inflight_wl_output_bind_exclusive_layer_opm_and_v2_client() -> TestResult {
        let (mut d, mut s, id1, id2) = setup_dual()?;
        let mut c = connect(&mut d, &mut s, 4)?;
        let mut lazy = TestClient::connect_with(&mut d, &mut s, ClientData::new(4, false))?;
        let &(g2_name, g2_ver) = lazy.data.wl_output_names.get(1).ok_or("g2")?;

        // Map an exclusive layer surface on head 2.
        let surf = c
            .data
            .compositor
            .as_ref()
            .ok_or("comp")?
            .create_surface(&c.qh, ());
        let out2 = c.data.wl_outputs.get(1).ok_or("out2")?;
        let ls = c.data.layer_shell.as_ref().ok_or("ls")?.get_layer_surface(
            &surf,
            Some(out2),
            CLayer::Top,
            "bar".into(),
            &c.qh,
            (),
        );
        ls.set_size(100, 30);
        ls.set_keyboard_interactivity(CKb::Exclusive);
        surf.commit();
        c.try_sync(&mut d, &mut s)?;
        ls.ack_configure(c.data.layer_serial.ok_or("lser")?);
        let fd = memfd_create("r22-layer", MemfdFlags::CLOEXEC)?;
        let file = File::from(fd);
        file.set_len(100 * 30 * 4)?;
        file.write_all_at(&[0xFF; 4], 0)?;
        let pool =
            c.data
                .shm
                .as_ref()
                .ok_or("shm")?
                .create_pool(file.as_fd(), 100 * 30 * 4, &c.qh, ());
        let buf = pool.create_buffer(0, 100, 30, 400, wl_shm::Format::Argb8888, &c.qh, ());
        surf.attach(Some(&buf), 0, 0);
        surf.commit();
        c.try_sync(&mut d, &mut s)?;
        assert!(crate::proto::layer_shell::has_exclusive_keyboard(&s));

        // Disable head 2 while `lazy` binds g2 in flight: bind must not disconnect `lazy`,
        // and the exclusive layer surface must close and stay closed after re-enable.
        let ser = c.data.serial.ok_or("ser")?;
        assert_eq!(
            run_cfg(&mut c, &mut d, &mut s, ser, true, |cfg, c| {
                cfg.enable_head(head(c, 0)?, &c.qh, ());
                cfg.disable_head(head(c, 1)?);
                Ok(())
            })?,
            Outcome::Succeeded
        );
        let _bound: c_out::WlOutput =
            lazy.data
                .reg
                .as_ref()
                .ok_or("reg")?
                .bind(g2_name, g2_ver, &lazy.qh, ());
        lazy.try_sync(&mut d, &mut s)?;
        assert!(lazy.conn.protocol_error().is_none());
        assert!(c.data.layer_closed && !crate::proto::layer_shell::has_exclusive_keyboard(&s));

        // Re-enable head 2 while head 1 is disabled_by_opm; layer does not reclaim focus.
        s.outputs.set_power(id1, false, true);
        let ser = c.data.serial.ok_or("ser")?;
        assert_eq!(
            run_cfg(&mut c, &mut d, &mut s, ser, true, |cfg, c| {
                cfg.enable_head(head(c, 0)?, &c.qh, ());
                cfg.enable_head(head(c, 1)?, &c.qh, ());
                Ok(())
            })?,
            Outcome::Succeeded
        );
        assert!(!crate::proto::layer_shell::has_exclusive_keyboard(&s));
        assert!(!s.outputs.is_powered(id1) && s.outputs.is_disabled_by_opm(id1));
        assert!(s.outputs.is_enabled(id2) && s.outputs.is_powered(id2));

        // v2 client receives make/model (no v4 adaptive_sync) and applies cleanly.
        let mut v2 = connect(&mut d, &mut s, 2)?;
        let hv = v2.data.heads.first().ok_or("v2 head")?;
        assert!(hv.make.is_some() && hv.vrr.is_none());
        let v2ser = v2.data.serial.ok_or("v2ser")?;
        assert_eq!(
            run_cfg(&mut v2, &mut d, &mut s, v2ser, true, |cfg, c| {
                cfg.enable_head(head(c, 0)?, &c.qh, ()).set_position(10, 20);
                cfg.enable_head(head(c, 1)?, &c.qh, ()).set_scale(2.0);
                Ok(())
            })?,
            Outcome::Succeeded
        );
        assert_eq!(
            core_rects(&mut s)?,
            vec![(10, 20, 800, 600), (800, 0, 512, 384)]
        );
        Ok(())
    }

    #[test]
    fn lock_after_disabled_head_wakes_without_desktop_pixels() -> TestResult {
        let (mut d, mut s, _, id2) = setup_dual()?;
        s.headless = Some(Headless::new_for(&s.outputs)?);
        let mut c = connect(&mut d, &mut s, 4)?;
        let ser = c.data.serial.ok_or("ser")?;
        assert_eq!(
            run_cfg(&mut c, &mut d, &mut s, ser, true, |cfg, c| {
                cfg.enable_head(head(c, 0)?, &c.qh, ());
                cfg.disable_head(head(c, 1)?);
                Ok(())
            })?,
            Outcome::Succeeded
        );
        let _lock = c.data.lock_mgr.as_ref().ok_or("lock")?.lock(&c.qh, ());
        c.try_sync(&mut d, &mut s)?;
        s.present_headless()?;
        c.try_sync(&mut d, &mut s)?;
        assert!(c.data.locked);

        let ser = c.data.serial.ok_or("ser")?;
        assert_eq!(
            run_cfg(&mut c, &mut d, &mut s, ser, true, |cfg, c| {
                cfg.disable_head(head(c, 0)?);
                cfg.disable_head(head(c, 1)?);
                Ok(())
            })?,
            Outcome::Failed
        );

        assert_eq!(
            run_cfg(&mut c, &mut d, &mut s, ser, true, |cfg, c| {
                cfg.enable_head(head(c, 0)?, &c.qh, ());
                cfg.enable_head(head(c, 1)?, &c.qh, ());
                Ok(())
            })?,
            Outcome::Succeeded
        );
        assert!(s.outputs.is_enabled(id2) && s.present_headless()?);
        let px = s.headless.as_mut().ok_or("hl")?.output_pixel(1, 4, 4)?;
        assert_eq!(
            px, 0xFF00_0019,
            "waking output showed non-lock pixels: {px:#x}"
        );
        Ok(())
    }

    #[test]
    fn v3_serial_release_stop_pending_and_drm_nested_fail() -> TestResult {
        let (mut d, mut s, id1, _) = setup_dual()?;
        let mut v3 = connect(&mut d, &mut s, 3)?;
        let prev_ser = v3.data.serial.ok_or("ser")?;
        if let Some(first) = s.proto.output_management.last_snapshots.first_mut() {
            first.adaptive_sync = !first.adaptive_sync;
        }
        sync(&mut s);
        v3.try_sync(&mut d, &mut s)?;
        assert_ne!(v3.data.serial.ok_or("ser")?, prev_ser);

        // Released head and mode on v3 must not be re-advertised on subsequent sync.
        let before_heads = v3.data.heads.len();
        let first_modes = v3.data.heads.first().ok_or("head")?.modes.clone();
        first_modes.first().ok_or("mode")?.release();
        head(&v3, 1)?.release();
        v3.try_sync(&mut d, &mut s)?;
        if let Some(first) = s.proto.output_management.last_snapshots.first_mut() {
            first.adaptive_sync = !first.adaptive_sync;
        }
        sync(&mut s);
        v3.try_sync(&mut d, &mut s)?;
        assert_eq!(v3.data.heads.len(), before_heads);
        assert_eq!(
            v3.data.heads.first().map(|h| h.modes.len()),
            Some(first_modes.len())
        );

        // `stop` while a configuration is pending: config still receives `cancelled`.
        let pending = v3.data.mgr.as_ref().ok_or("mgr")?.create_configuration(
            v3.data.serial.ok_or("ser")?,
            &v3.qh,
            7,
        );
        pending.enable_head(head(&v3, 0)?, &v3.qh, ());
        v3.data.mgr.as_ref().ok_or("mgr")?.stop();
        v3.try_sync(&mut d, &mut s)?;
        assert!(v3.data.mgr_finished);
        pending.apply();
        v3.try_sync(&mut d, &mut s)?;
        assert_eq!(v3.data.outcomes.last(), Some(&(7, Outcome::Cancelled)));
        pending.destroy();
        v3.try_sync(&mut d, &mut s)?;

        // Disconnect cleans up managers, configs, and object counters.
        {
            let mut tmp = connect(&mut d, &mut s, 4)?;
            let _cfg = tmp.data.mgr.as_ref().ok_or("mgr")?.create_configuration(
                tmp.data.serial.ok_or("ser")?,
                &tmp.qh,
                1,
            );
            tmp.try_sync(&mut d, &mut s)?;
            assert_eq!(s.proto.output_management.clients.len(), 1);
            assert_eq!(s.proto.output_management.configs.len(), 1);
        }
        step(&mut d, &mut s)?;
        assert!(s.proto.output_management.clients.is_empty());
        assert!(s.proto.output_management.configs.is_empty());

        s.driver = Driver::Nested;
        let mut nc = connect(&mut d, &mut s, 4)?;
        let ser = nc.data.serial.ok_or("ser")?;
        assert_eq!(
            run_cfg(&mut nc, &mut d, &mut s, ser, true, |cfg, c| {
                cfg.enable_head(head(c, 0)?, &c.qh, ());
                cfg.enable_head(head(c, 1)?, &c.qh, ());
                Ok(())
            })?,
            Outcome::Failed
        );

        #[cfg(feature = "drm")]
        {
            use crate::drm::{
                connector::{ConnectorMeta, ModeInfo},
                device::{DrmDriver, OutputControlState},
                session::DrmSession,
            };
            use smithay::backend::drm::VrrSupport;
            let mut drm = DrmDriver::new(DrmSession::stub_for_test(true));
            let mode = ModeInfo {
                width: 800,
                height: 600,
                refresh_mhz: 60_000,
                preferred: true,
            };
            drm.insert_control_for_test(
                id1,
                OutputControlState {
                    meta: ConnectorMeta {
                        port: "DP-1".into(),
                        make: "ACME".into(),
                        model: "Monitor".into(),
                        serial: Some("SN1".into()),
                        physical_mm: (520, 320),
                    },
                    modes: vec![mode],
                    current_mode: mode,
                    vrr_support: VrrSupport::Supported,
                    vrr: true,
                    powered: true,
                },
            );
            s.driver = Driver::Drm(Box::new(drm));
            s.sync_outputs();
            let mut dc = connect(&mut d, &mut s, 4)?;
            let hv = dc.data.heads.first().ok_or("drm head")?;
            assert_eq!(
                (hv.make.as_deref(), hv.phys, hv.vrr),
                (Some("ACME"), Some((520, 320)), Some(ClientVrr::Enabled))
            );
            let ser = dc.data.serial.ok_or("ser")?;
            assert_eq!(
                run_cfg(&mut dc, &mut d, &mut s, ser, true, |cfg, c| {
                    cfg.enable_head(head(c, 0)?, &c.qh, ());
                    cfg.enable_head(head(c, 1)?, &c.qh, ());
                    Ok(())
                })?,
                Outcome::Failed
            );
        }
        let _ = id1;
        Ok(())
    }
}
