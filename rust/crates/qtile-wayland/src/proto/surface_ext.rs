//! Non-GPU surface extension globals: `wp_presentation` v2, `wp_viewporter`,
//! `wp_fractional_scale_manager_v1`, `wp_single_pixel_buffer_manager_v1`,
//! and `wp_alpha_modifier_v1`.

use crate::{display::State, render::LayerItem, windows::Windows};
#[cfg(feature = "drm")]
use smithay::backend::drm::{DrmEventMetadata, DrmEventTime};
use smithay::desktop::utils::{OutputPresentationFeedback, take_presentation_feedback_surface_tree};
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind;
use smithay::reexports::wayland_server::{DisplayHandle, protocol::wl_surface::WlSurface};
use smithay::wayland::{
    alpha_modifier::AlphaModifierState,
    compositor::{self, SurfaceData, TraversalAction},
    fractional_scale::{self, FractionalScaleHandler, FractionalScaleManagerState},
    presentation::{PresentationFeedbackCachedState, PresentationState, Refresh},
    single_pixel_buffer::SinglePixelBufferState,
    viewporter::ViewporterState,
};
use smithay::{
    backend::renderer::element::RenderElementStates, desktop::PopupManager, output::Output,
    utils::{Clock, ClockSource, Monotonic, Time},
};
use std::time::Duration;

#[allow(dead_code)] // Tuple keeps registered Wayland global handles alive.
pub(crate) struct SurfaceExtState(
    PresentationState,
    ViewporterState,
    FractionalScaleManagerState,
    SinglePixelBufferState,
    AlphaModifierState,
);

impl SurfaceExtState {
    pub(crate) fn new(d: &DisplayHandle) -> Self {
        Self(
            PresentationState::new::<State>(d, Monotonic::ID as u32),
            ViewporterState::new::<State>(d),
            FractionalScaleManagerState::new::<State>(d),
            SinglePixelBufferState::new::<State>(d),
            AlphaModifierState::new::<State>(d),
        )
    }
}

impl FractionalScaleHandler for State {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        let scale = self
            .outputs
            .entries()
            .iter()
            .find(|e| e.is_enabled())
            .map_or(1.0, |e| e.output.current_scale().fractional_scale());
        compositor::with_states(&surface, |s| {
            fractional_scale::with_fractional_scale(s, |fs| {
                if fs.preferred_scale().is_none() && scale.is_finite() && scale > 0.0 {
                    fs.set_preferred_scale(scale);
                }
            });
        });
    }
}

smithay::delegate_presentation!(State);
smithay::delegate_viewporter!(State);
smithay::delegate_fractional_scale!(State);
smithay::delegate_single_pixel_buffer!(State);
smithay::delegate_alpha_modifier!(State);

pub(crate) fn set_preferred_scale(states: &SurfaceData, scale: f64) {
    if scale.is_finite() && scale > 0.0 {
        fractional_scale::with_fractional_scale(states, |fs| fs.set_preferred_scale(scale));
    }
}

pub(crate) fn with_popups(surface: &WlSurface, f: &mut impl FnMut(&WlSurface)) {
    f(surface);
    for (p, _) in PopupManager::popups_for_surface(surface) {
        f(p.wl_surface());
    }
}

pub(crate) fn collect_feedback<'a>(
    out: &Output,
    windows: &Windows,
    layers: &[LayerItem],
    extra: impl IntoIterator<Item = &'a WlSurface>,
    locked: bool,
    lock_surface: Option<&WlSurface>,
    shown: &RenderElementStates,
) -> OutputPresentationFeedback {
    let mut fb = OutputPresentationFeedback::new(out);
    let mut take = |s: &WlSurface| {
        take_presentation_feedback_surface_tree(
            s,
            &mut fb,
            |surf, _| shown.element_was_presented(surf).then(|| out.clone()),
            |_, _| Kind::empty(),
        );
    };
    if locked {
        if let Some(s) = lock_surface {
            take(s);
        }
    } else {
        for w in windows.visible_top_down() {
            with_popups(w.surface, &mut take);
        }
        for l in layers {
            with_popups(&l.surface, &mut take);
        }
    }
    extra.into_iter().for_each(take);
    fb
}

fn present_fb(
    mut fb: OutputPresentationFeedback,
    time: Time<Monotonic>,
    vrr: bool,
    seq: u64,
    flags: Kind,
) {
    let mhz = fb
        .output()
        .and_then(|o| o.current_mode())
        .map_or(0, |m| m.refresh);
    let r = if mhz > 0 {
        let p = Duration::from_nanos(1_000_000_000_000 / (mhz as u64));
        if vrr {
            Refresh::variable(p)
        } else {
            Refresh::fixed(p)
        }
    } else {
        Refresh::Unknown
    };
    fb.presented(time, r, seq, flags);
}

pub(crate) fn finish_feedback(fb: OutputPresentationFeedback, seq: u64) {
    present_fb(
        fb,
        Clock::<Monotonic>::new().now(),
        false,
        seq,
        Kind::empty(),
    );
}

#[cfg(feature = "drm")]
pub(crate) fn finish_drm(
    fb: Option<OutputPresentationFeedback>,
    meta: Option<DrmEventMetadata>,
    vrr: bool,
) {
    let Some(fb) = fb else { return };
    let (time, hw) = match meta.map(|m| m.time) {
        Some(DrmEventTime::Monotonic(d)) => (Time::<Monotonic>::from(d), true),
        _ => (Clock::<Monotonic>::new().now(), false),
    };
    let flags = Kind::Vsync | Kind::HwCompletion | if hw { Kind::HwClock } else { Kind::empty() };
    let seq = meta.map_or(0, |m| u64::from(m.sequence));
    present_fb(fb, time, vrr, seq, flags);
}

/// Discard feedback that a commit without new feedback replaces; Smithay keeps it.
// shortcut: a commit cached by a sync subsurface does not discard older feedback, track feedback per cached commit when clients need it.
pub(crate) fn discard_superseded(surface: &WlSurface) {
    compositor::with_states(surface, |s| {
        let mut c = s.cached_state.get::<PresentationFeedbackCachedState>();
        if c.pending().callbacks.is_empty() {
            for cb in c.current().callbacks.drain(..) {
                cb.discarded();
            }
        }
    });
}

pub(crate) fn discard_tree(surface: &WlSurface) {
    compositor::with_surface_tree_downward(
        surface,
        (),
        |_, _, &()| TraversalAction::DoChildren(()),
        |_, s, &()| {
            let mut c = s.cached_state.get::<PresentationFeedbackCachedState>();
            for cb in c.current().callbacks.drain(..) {
                cb.discarded();
            }
        },
        |_, _, &()| true,
    );
}

/// Discard committed presentation feedback on `surface`, its subsurfaces, and its popups.
pub(crate) fn on_surface_hidden(surface: &WlSurface) {
    with_popups(surface, &mut discard_tree);
}

pub(crate) fn discard_unpresented(state: &State) {
    for t in state.xdg.toplevel_surfaces() {
        on_surface_hidden(t.wl_surface());
    }
    for e in state.outputs.entries() {
        if let Some(s) = state.proto.session_lock.surface_for_output(e.id) {
            discard_tree(s);
        }
        for i in crate::proto::layer_shell::render_items(state, e.id) {
            on_surface_hidden(&i.surface);
        }
    }
    #[cfg(feature = "xwayland")]
    for (s, _) in state.xwayland.windows.mapped_surfaces() {
        discard_tree(s);
    }
    if let Some(c) = state.cursor.live_surface() {
        discard_tree(c);
    }
}

#[cfg(test)]
mod tests;
