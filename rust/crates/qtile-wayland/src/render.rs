//! Renderer-agnostic scene composition, borders, clipping and frame callbacks.
use crate::windows::{SceneWindow, Windows};
use qtile_core::{OutputSize, WindowId, layout::Placement};
use smithay::{
    backend::renderer::{
        Color32F, ImportAll, Renderer,
        damage::{self, OutputDamageTracker},
        element::{
            Kind, RenderElementStates,
            solid::{SolidColorBuffer, SolidColorRenderElement},
            surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
            utils::CropRenderElement,
        },
    },
    desktop::utils::bbox_from_surface_tree,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    render_elements,
    utils::{Physical, Rectangle, Transform},
    wayland::{
        compositor::{self, SurfaceAttributes, TraversalAction},
        shell::xdg::SurfaceCachedState,
    },
};
use std::{collections::BTreeMap, time::Duration};

// shortcut: fixed background and border colors, read layout colors from config in phase 2.
pub(crate) const BACKGROUND_ARGB: u32 = 0xff0f_1217;
pub(crate) const BORDER_FOCUS_ARGB: u32 = 0xff00_00ff;
pub(crate) const BORDER_NORMAL_ARGB: u32 = 0xff44_4444;

// shortcut: fixed scale 1 and backend-only transform, wire output scale and transform in phase 2.
pub(crate) const SCALE: f64 = 1.0;

type Rect = Rectangle<i32, Physical>;

const fn argb_to_color(argb: u32) -> Color32F {
    let [a, r, g, b] = argb.to_be_bytes();
    Color32F::new(
        r as f32 / 255.0,
        g as f32 / 255.0,
        b as f32 / 255.0,
        a as f32 / 255.0,
    )
}

const BACKGROUND: Color32F = argb_to_color(BACKGROUND_ARGB);
const BORDER_FOCUS: Color32F = argb_to_color(BORDER_FOCUS_ARGB);
const BORDER_NORMAL: Color32F = argb_to_color(BORDER_NORMAL_ARGB);

render_elements! {
    SceneElement<R> where R: ImportAll;
    Surface = CropRenderElement<WaylandSurfaceRenderElement<R>>,
    Border = SolidColorRenderElement,
}

fn clip_rect(x: i64, y: i64, w: i64, h: i64, bounds: (i32, i32)) -> Option<Rect> {
    if w <= 0 || h <= 0 || bounds.0 <= 0 || bounds.1 <= 0 {
        return None;
    }
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = x.saturating_add(w).min(i64::from(bounds.0));
    let y1 = y.saturating_add(h).min(i64::from(bounds.1));
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(Rectangle::new(
        (x0 as i32, y0 as i32).into(),
        ((x1 - x0) as i32, (y1 - y0) as i32).into(),
    ))
}

/// Compute clipped content and four disjoint border strips (top, bottom, left, right).
pub(crate) fn window_rects(
    placement: Placement,
    bounds: (i32, i32),
) -> (Option<Rect>, [Option<Rect>; 4]) {
    let (pw, ph) = placement.size.dimensions();
    let (x, y) = (i64::from(placement.x), i64::from(placement.y));
    let (w, h, b) = (i64::from(pw), i64::from(ph), i64::from(placement.border));
    let outer_w = w + 2 * b;
    let content = clip_rect(x + b, y + b, w, h, bounds);
    let borders = [
        clip_rect(x, y, outer_w, b, bounds),
        clip_rect(x, y + b + h, outer_w, b, bounds),
        clip_rect(x, y + b, b, h, bounds),
        clip_rect(x + b + w, y + b, b, h, bounds),
    ];
    (content, borders)
}

/// Clamp newly applied explicit XDG window geometry to the surface-tree bbox.
pub(crate) fn clamp_geometry_origin(surface: &WlSurface) -> Option<(i32, i32)> {
    let geo = compositor::with_states(surface, |states| {
        let mut cached = states.cached_state.get::<SurfaceCachedState>();
        cached.current().geometry
    })?;
    let bbox = bbox_from_surface_tree(surface, (0, 0));
    let hit = geo.intersection(bbox).filter(|r| !r.is_empty());
    Some(hit.unwrap_or(bbox).loc.into())
}

pub(crate) struct Scene {
    size: OutputSize,
    transform: Transform,
    tracker: OutputDamageTracker,
    borders: BTreeMap<WindowId, [SolidColorBuffer; 4]>,
    damage: Vec<Rect>,
}

impl Scene {
    pub(crate) fn new(size: OutputSize) -> Self {
        Self::with_transform(size, Transform::Normal)
    }

    pub(crate) fn with_transform(size: OutputSize, transform: Transform) -> Self {
        Self {
            size,
            transform,
            tracker: OutputDamageTracker::new(size.dimensions(), SCALE, transform),
            borders: BTreeMap::new(),
            damage: Vec::new(),
        }
    }

    /// Reset damage tracking for a new output size while keeping persistent border buffers.
    pub(crate) fn resize(&mut self, size: OutputSize) {
        if self.size != size {
            self.size = size;
            self.tracker = OutputDamageTracker::new(size.dimensions(), SCALE, self.transform);
            self.damage.clear();
        }
    }

    /// Damage rectangles drawn by the most recent `render` call, in top-left physical coords.
    pub(crate) fn damage(&self) -> &[Rect] {
        &self.damage
    }

    /// Render visible windows front-to-back; return damage flag and element states.
    pub(crate) fn render<R>(
        &mut self,
        renderer: &mut R,
        target: &mut R::Framebuffer<'_>,
        age: usize,
        windows: &Windows,
        allow: fn(&CropRenderElement<WaylandSurfaceRenderElement<R>>) -> bool,
    ) -> Result<(bool, RenderElementStates), damage::Error<R::Error>>
    where
        R: Renderer + ImportAll,
        R::TextureId: Clone + 'static,
    {
        let bounds = self.size.dimensions();
        let visible: Vec<SceneWindow<'_>> = windows.visible_top_down().collect();
        self.borders.retain(|id, _| {
            visible
                .iter()
                .any(|w| w.id == *id && w.placement.border > 0)
        });
        let mut elements: Vec<SceneElement<R>> = Vec::new();
        for win in &visible {
            let (content, strips) = window_rects(win.placement, bounds);
            if win.placement.border > 0 {
                let color = if win.focused {
                    BORDER_FOCUS
                } else {
                    BORDER_NORMAL
                };
                let bufs = self.borders.entry(win.id).or_default();
                for (buf, rect) in bufs.iter_mut().zip(strips) {
                    if let Some(rect) = rect {
                        buf.update((rect.size.w, rect.size.h), color);
                        elements.push(
                            SolidColorRenderElement::from_buffer(
                                buf,
                                rect.loc,
                                SCALE,
                                1.0,
                                Kind::Unspecified,
                            )
                            .into(),
                        );
                    }
                }
            }
            let Some(content) = content else {
                continue;
            };
            let bbox = || bbox_from_surface_tree(win.surface, (0, 0)).loc.into();
            let (gx, gy) = win.origin.unwrap_or_else(bbox);
            let b = i64::from(win.placement.border);
            let sx = i64::from(win.placement.x) + b - i64::from(gx);
            let sy = i64::from(win.placement.y) + b - i64::from(gy);
            let (Ok(sx), Ok(sy)) = (i32::try_from(sx), i32::try_from(sy)) else {
                continue;
            };
            let tree: Vec<WaylandSurfaceRenderElement<R>> = render_elements_from_surface_tree(
                renderer,
                win.surface,
                (sx, sy),
                SCALE,
                1.0,
                Kind::Unspecified,
            );
            for elem in tree {
                if let Some(cropped) = CropRenderElement::from_element(elem, SCALE, content)
                    && allow(&cropped)
                {
                    elements.push(cropped.into());
                }
            }
        }
        self.damage.clear();
        let result = self
            .tracker
            .render_output(renderer, target, age, &elements, BACKGROUND)?;
        if let Some(damage) = result.damage {
            self.damage.extend_from_slice(damage);
            return Ok((true, result.states));
        }
        Ok((false, result.states))
    }
}

/// Deliver pending frame callbacks to surfaces presented in the last frame.
pub(crate) fn send_frames(windows: &Windows, shown: &RenderElementStates, elapsed: Duration) {
    let millis = elapsed.as_millis() as u32;
    for win in windows.visible_top_down() {
        compositor::with_surface_tree_downward(
            win.surface,
            (),
            |_, _, &()| TraversalAction::DoChildren(()),
            |surface, states, &()| {
                if !shown.element_was_presented(surface) {
                    return;
                }
                let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                for callback in attrs.current().frame_callbacks.drain(..) {
                    callback.done(millis);
                }
            },
            |_, _, &()| true,
        );
    }
}
