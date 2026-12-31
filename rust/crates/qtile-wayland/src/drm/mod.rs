//! DRM/TTY session entrypoint wiring `libseat`, `udev`, and `libinput`.

mod libinput;
pub(crate) mod session;

use crate::{
    display::{self, State},
    input, ipc,
};
use calloop::EventLoop;
use qtile_config::{GeneralConfig, InputConfig, WaylandConfig};
use qtile_core::{
    Core,
    keys::{KeyAction, KeyMatcher},
};
use smithay::{backend::udev::UdevBackend, reexports::wayland_server::Display};
use std::{collections::BTreeMap, error::Error, io::Write, mem, path::PathBuf};

/// Open a `libseat` session, attach `udev` and `libinput`, and run the DRM session loop.
pub fn run(
    core: Core,
    keys: KeyMatcher<KeyAction>,
    general: GeneralConfig,
    inputs: BTreeMap<String, InputConfig>,
    wayland: WaylandConfig,
    config_path: PathBuf,
    mut ready: impl Write,
) -> Result<(), Box<dyn Error>> {
    let (drm_session, notifier, seat_name) = session::DrmSession::open()?;
    let li_session = drm_session
        .seat_session()
        .ok_or("failed to clone libseat session handle")?;
    let runtime = display::runtime_dir()?;
    let mut events = EventLoop::<State>::try_new()?;
    let handle = events.handle();
    display::attach_signals(&handle, |state| state.loop_state.stop = true)?;

    let udev = UdevBackend::new(&seat_name)
        .map_err(|err| format!("failed to start udev backend on {seat_name}: {err}"))?;
    // Hold the DRM udev monitor open; connector and CRTC handling lands in the next DRM step.
    handle
        .insert_source(udev, |_event, _, _state| {})
        .map_err(|err| err.error)?;

    let mut li_ctl = libinput::attach(&handle, li_session, &seat_name, inputs.clone())?;
    if !drm_session.is_active() {
        li_ctl.suspend();
    }
    handle
        .insert_source(notifier, move |event, _, state| {
            session::handle_event(state, event, &mut li_ctl);
        })
        .map_err(|err| err.error)?;

    let mut display = Display::<State>::new()?;
    let listener = display::listen_in(&runtime, None)?;
    let name = listener.name().to_owned();
    let mut ipc = ipc::IpcRuntime::bind_env(&name, &handle)?;
    let mut state = State::new_drm(
        &display.handle(),
        name.clone(),
        drm_session,
        core,
        display::debug_log(),
    )?;
    state.configure_input(keys, display::child_env(&name, &runtime));
    state.seat.general = general;
    input::keyboard::set_loop_handle(&mut state, handle.clone());
    if let Err(err) = input::keyboard::apply_rules(&mut state, inputs) {
        eprintln!("qtile: {err}");
    }
    state.cursor.configure(&wayland);
    state.attach_reload(&handle, config_path, |state| {
        state.loop_state.reload = true;
    })?;
    display::attach_display(&handle, listener, &display, &state)?;
    writeln!(ready, "{name}")?;
    ready.flush()?;

    while !state.loop_state.stop {
        events.dispatch(None, &mut state)?;
        display::step(&mut display, &mut state)?;
        if !state.loop_state.stop
            && mem::take(&mut state.loop_state.reload)
            && let Some(outcome) = state.poll_reload()
        {
            display.flush_clients()?;
            ipc.finish_reload(outcome)?;
        }
        if !state.loop_state.stop && ipc.service(&mut state)? {
            display.flush_clients()?;
        }
        if !state.loop_state.stop && !state.events.is_empty() {
            ipc.publish(state.events.drain(..))?;
        }
    }
    Ok(())
}
