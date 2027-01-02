use crate::{display::State, seat, xdg};
use calloop::timer::{TimeoutAction, Timer};
use calloop::{LoopHandle, RegistrationToken};
use qtile_config::IdleTimerConfig;
use qtile_core::{Effect, Event, InhibitorId, InhibitorKind, keys::KeyAction};
use smithay::backend::renderer::utils::with_renderer_surface_state;
use smithay::reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface};
use smithay::wayland::idle_inhibit::{IdleInhibitHandler, IdleInhibitManagerState};
use smithay::wayland::idle_notify::{IdleNotifierHandler, IdleNotifierState};
use smithay::wayland::{compositor, shell::wlr_layer::LAYER_SURFACE_ROLE};
use smithay::{delegate_idle_inhibit, delegate_idle_notify};
use std::{mem, time::Duration};

#[derive(Default)]
pub(crate) struct Idle {
    notifier: Option<(IdleNotifierState<State>, LoopHandle<'static, State>)>,
    surfaces: Vec<(WlSurface, InhibitorId)>,
    next_id: u64,
    config: Vec<IdleTimerConfig>,
    armed: Option<RegistrationToken>,
    resume: Vec<KeyAction>,
}

pub(crate) fn init(
    state: &mut State,
    handle: &LoopHandle<'static, State>,
    config: Vec<IdleTimerConfig>,
) {
    IdleInhibitManagerState::new::<State>(&state.display);
    state.idle.notifier = Some((
        IdleNotifierState::new(&state.display, handle.clone()),
        handle.clone(),
    ));
    configure(state, config);
}

pub(crate) fn configure(state: &mut State, config: Vec<IdleTimerConfig>) {
    let idle = &mut state.idle;
    let effects = state
        .core
        .set_idle_timers(config.iter().map(|timer| timer.timeout.get()).collect());
    idle.config = config;
    idle.resume.clear();
    state.core.handle(Event::IdleResume);
    if effects.is_empty() {
        arm(idle, &state.core.idle_state().timers);
    } else {
        xdg::apply(state, &effects);
    }
}

pub(crate) fn apply(state: &mut State, effect: &Effect) {
    match effect {
        Effect::SetIdleInhibited(value) => {
            if let Some((notifier, _)) = &mut state.idle.notifier {
                notifier.set_is_inhibited(*value);
            }
        }
        Effect::SetIdleTimers(seconds) => arm(&mut state.idle, seconds),
        _ => {}
    }
}

fn arm(idle: &mut Idle, seconds: &[u32]) {
    let Some((_, handle)) = &idle.notifier else {
        return;
    };
    if let Some(token) = idle.armed.take() {
        handle.remove(token);
    }
    let Some(mut seconds) = seconds.first().copied() else {
        return;
    };
    let start = std::time::Instant::now();
    let deadline = move |secs| start + Duration::from_secs(u64::from(secs));
    let timer = Timer::from_deadline(deadline(seconds));
    match handle.insert_source(timer, move |_, _, state| {
        sync(state);
        state.core.handle(Event::IdleTimeout { seconds });
        let policy = state.core.idle_state();
        let idle = &mut state.idle;
        let mut run = Vec::new();
        for timer in &idle.config {
            if timer.timeout.get() == seconds && !(policy.inhibited && timer.respect_inhibitors) {
                run.extend_from_slice(&timer.run);
                idle.resume.extend_from_slice(&timer.resume);
            }
        }
        let next = if let Some(next) = policy.timers.iter().copied().find(|&t| t > seconds) {
            seconds = next;
            TimeoutAction::ToInstant(deadline(next))
        } else {
            idle.armed = None;
            TimeoutAction::Drop
        };
        seat::run_actions(state, run);
        next
    }) {
        Ok(token) => idle.armed = Some(token),
        Err(err) => eprintln!("qtile: idle timer: {}", err.error),
    }
}

pub(crate) fn activity(state: &mut State) {
    let idle = &mut state.idle;
    if let Some((notifier, _)) = &mut idle.notifier {
        notifier.notify_activity(&state.seat.seat);
    }
    arm(idle, &state.core.idle_state().timers);
    if state.core.idle_state().is_idle {
        let resume = mem::take(&mut idle.resume);
        state.core.handle(Event::IdleResume);
        seat::run_actions(state, resume);
    }
}

fn kind(state: &State, surface: &WlSurface) -> Option<InhibitorKind> {
    let mut root = surface.clone();
    while let Some(parent) = compositor::get_parent(&root) {
        root = parent;
    }
    match compositor::get_role(&root) {
        None => Some(InhibitorKind::UnassignedSurface),
        Some(LAYER_SURFACE_ROLE) => Some(InhibitorKind::Layer {
            visible: super::layer_shell::is_visible(state, &root),
        }),
        _ if state.proto.session_lock.is_lock_surface(&root) => Some(InhibitorKind::SessionLock {
            visible: with_renderer_surface_state(&root, |s| s.buffer().is_some()).unwrap_or(false),
        }),
        _ => state.windows.id_for(&root).map(InhibitorKind::Application),
    }
}

pub(crate) fn sync(state: &mut State) {
    let mut surfaces = mem::take(&mut state.idle.surfaces);
    surfaces.retain(|(surface, id)| {
        let live = surface.is_alive();
        let next = live.then(|| kind(state, surface)).flatten();
        if next.as_ref() != state.core.idle_state().inhibitors().get(id) {
            let event = match next {
                Some(kind) => Event::AddInhibitor { id: *id, kind },
                None => Event::RemoveInhibitor(*id),
            };
            state.core.handle(event);
        }
        live
    });
    state.idle.surfaces = surfaces;
    let inhibited = state.core.idle_state().inhibited;
    apply(state, &Effect::SetIdleInhibited(inhibited));
}

impl IdleNotifierHandler for State {
    fn idle_notifier_state(&mut self) -> &mut IdleNotifierState<Self> {
        let Some((notifier, _)) = &mut self.idle.notifier else {
            unreachable!("idle global requires state")
        };
        notifier
    }
}

impl IdleInhibitHandler for State {
    fn inhibit(&mut self, surface: WlSurface) {
        self.idle.next_id += 1;
        self.idle
            .surfaces
            .push((surface, InhibitorId(self.idle.next_id)));
        sync(self);
    }

    fn uninhibit(&mut self, surface: WlSurface) {
        let idle = &mut self.idle;
        if let Some(index) = idle.surfaces.iter().position(|(s, _)| *s == surface) {
            let (_, id) = idle.surfaces.swap_remove(index);
            let effects = self.core.handle(Event::RemoveInhibitor(id));
            xdg::apply(self, &effects);
        }
    }
}

delegate_idle_notify!(State);
delegate_idle_inhibit!(State);
