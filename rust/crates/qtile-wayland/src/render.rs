//! Renderer-agnostic scene composition, borders, clipping and frame callbacks.
use crate::{
    cursor::{CursorElement, CursorState},
    windows::{SceneWindow, Windows},
};
use qtile_core::{OutputSize, WindowId, layout::Placement};
use smithay::{
    backend::renderer::{
        Color32F, ImportAll, ImportMem, Renderer,
        damage::{self, OutputDamageTracker},
        element::{
            Kind, RenderElementStates,
            memory::MemoryRenderBufferRenderElement,
            solid::{SolidColorBuffer, SolidColorRenderElement},
            surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
            utils::CropRenderElement,
        },
    },
    desktop::{PopupManager, utils::bbox_from_surface_tree},
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    render_elements,
    utils::{Logical, Physical, Point, Rectangle, Scale, Size, Transform},
    wayland::{
        compositor::{self, SurfaceAttributes, TraversalAction},
        shell::xdg::SurfaceCachedState,
    },
};
use std::{array, collections::BTreeMap, time::Duration};

/// Shared 12-layer compositor Z-order matching `qw/server.c:1307-1318` (bottom to top).
#[allow(dead_code)] // Non-Layout slots are populated by Phase 2 layer, popup, drag, and lock tracks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Layer {
    Background = 0,
    Bottom,
    KeepBelow,
    Layout,
    KeepAbove,
    Max,
    Fullscreen,
    BringToFront,
    Top,
    Overlay,
    DragIcon,
    Lock,
}

impl Layer {
    pub(crate) const COUNT: usize = 12;
    #[cfg(test)]
    pub(crate) const ALL: [Self; Self::COUNT] = [
        Self::Background,
        Self::Bottom,
        Self::KeepBelow,
        Self::Layout,
        Self::KeepAbove,
        Self::Max,
        Self::Fullscreen,
        Self::BringToFront,
        Self::Top,
        Self::Overlay,
        Self::DragIcon,
        Self::Lock,
    ];
}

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

pub(crate) const BACKGROUND: Color32F = argb_to_color(BACKGROUND_ARGB);

#[cfg(feature = "xwayland")]
pub(crate) struct X11SceneWindow<'a> {
    pub(crate) id: Option<WindowId>,
    pub(crate) surface: &'a WlSurface,
    pub(crate) placement: Placement,
    pub(crate) focused: bool,
    pub(crate) layer: Layer,
}

#[cfg(not(feature = "xwayland"))]
pub(crate) struct X11SceneWindow<'a> {
    _marker: std::marker::PhantomData<&'a ()>,
}
const BORDER_FOCUS: Color32F = argb_to_color(BORDER_FOCUS_ARGB);
const BORDER_NORMAL: Color32F = argb_to_color(BORDER_NORMAL_ARGB);

render_elements! {
    pub(crate) SceneElement<R> where R: ImportAll + ImportMem;
    Surface = CropRenderElement<WaylandSurfaceRenderElement<R>>,
    Border = SolidColorRenderElement,
    Cursor = MemoryRenderBufferRenderElement<R>,
    CursorSurface = WaylandSurfaceRenderElement<R>,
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
#[cfg(test)]
pub(crate) fn window_rects(
    placement: Placement,
    bounds: (i32, i32),
) -> (Option<Rect>, [Option<Rect>; 4]) {
    window_rects_at(placement, (0, 0), bounds)
}

pub(crate) fn window_rects_at(
    placement: Placement,
    origin: (i32, i32),
    bounds: (i32, i32),
) -> (Option<Rect>, [Option<Rect>; 4]) {
    let (pw, ph) = placement.size.dimensions();
    let x = i64::from(placement.x) - i64::from(origin.0);
    let y = i64::from(placement.y) - i64::from(origin.1);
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

pub(crate) struct LayerItem {
    pub(crate) layer: Layer,
    pub(crate) surface: WlSurface,
    pub(crate) origin: (i32, i32),
}

pub(crate) enum LockView<'a> {
    Locked(Option<&'a WlSurface>),
    Crashed,
}

pub(crate) struct Scene {
    size: OutputSize,
    origin: (i32, i32),
    scale: f64,
    transform: Transform,
    tracker: OutputDamageTracker,
    borders: BTreeMap<WindowId, [SolidColorBuffer; 4]>,
    layers: Vec<LayerItem>,
    blanking: SolidColorBuffer,
    damage: Vec<Rect>,
}

fn to_physical_point(p: (i32, i32), scale: f64) -> Point<i32, Physical> {
    Point::<i32, Logical>::from(p)
        .to_f64()
        .to_physical(scale)
        .to_i32_round()
}

fn to_physical_rect(r: Rect, scale: f64) -> Rect {
    let loc = to_physical_point((r.loc.x, r.loc.y), scale);
    let size = Size::<i32, Logical>::from((r.size.w, r.size.h))
        .to_f64()
        .to_physical(scale)
        .to_i32_round();
    Rectangle::new(loc, size)
}

impl Scene {
    #[cfg(test)]
    pub(crate) fn new(size: OutputSize) -> Self {
        Self::with_output(size, (0, 0), SCALE, Transform::Normal)
    }

    pub(crate) fn with_transform(size: OutputSize, transform: Transform) -> Self {
        Self::with_output(size, (0, 0), SCALE, transform)
    }

    pub(crate) fn with_output(
        size: OutputSize,
        origin: (i32, i32),
        scale: f64,
        transform: Transform,
    ) -> Self {
        Self {
            size,
            origin,
            scale,
            transform,
            tracker: OutputDamageTracker::new(size.dimensions(), scale, transform),
            borders: BTreeMap::new(),
            layers: Vec::new(),
            blanking: SolidColorBuffer::default(),
            damage: Vec::new(),
        }
    }

    /// Reset damage tracking for a new output size while keeping persistent border buffers.
    pub(crate) fn resize(&mut self, size: OutputSize) {
        self.set_output_state(size, self.origin, self.scale, self.transform);
    }

    pub(crate) fn set_output_state(
        &mut self,
        size: OutputSize,
        origin: (i32, i32),
        scale: f64,
        transform: Transform,
    ) {
        if self.size != size
            || self.origin != origin
            || (self.scale - scale).abs() > f64::EPSILON
            || self.transform != transform
        {
            self.size = size;
            self.origin = origin;
            self.scale = scale;
            self.transform = transform;
            self.tracker = OutputDamageTracker::new(size.dimensions(), scale, transform);
            self.damage.clear();
        }
    }

    /// Replace the layer-shell snapshot rendered by the next `render` call.
    pub(crate) fn set_layers(&mut self, layers: Vec<LayerItem>) {
        self.layers = layers;
    }

    pub(crate) fn layers(&self) -> &[LayerItem] {
        &self.layers
    }

    /// Damage rectangles drawn by the most recent `render` call, in top-left physical coords.
    pub(crate) fn damage(&self) -> &[Rect] {
        &self.damage
    }

    /// Build front-to-back render elements and clear color for the output scene.
    #[cfg_attr(not(feature = "drm"), allow(dead_code))]
    pub(crate) fn build_elements<R>(
        &mut self,
        renderer: &mut R,
        windows: &Windows,
        lock: Option<LockView<'_>>,
        allow: fn(&CropRenderElement<WaylandSurfaceRenderElement<R>>, Scale<f64>) -> bool,
    ) -> (Vec<SceneElement<R>>, Color32F)
    where
        R: Renderer + ImportAll + ImportMem,
        R::TextureId: Send + Clone + 'static,
    {
        self.build_elements_with_x11(renderer, windows, &[], None, None, lock, allow)
    }

    /// Render visible windows front-to-back; return damage flag and element states.
    #[cfg(test)]
    pub(crate) fn render<R>(
        &mut self,
        renderer: &mut R,
        target: &mut R::Framebuffer<'_>,
        age: usize,
        windows: &Windows,
        cursor: Option<(&mut CursorState, Point<f64, Logical>)>,
        allow: fn(&CropRenderElement<WaylandSurfaceRenderElement<R>>, Scale<f64>) -> bool,
    ) -> Result<(bool, RenderElementStates), damage::Error<R::Error>>
    where
        R: Renderer + ImportAll + ImportMem,
        R::TextureId: Send + Clone + 'static,
    {
        self.render_with_x11(
            renderer,
            target,
            age,
            windows,
            &[],
            cursor,
            None,
            None,
            allow,
        )
    }

    /// Render visible windows plus an optional drag icon on `Layer::DragIcon`.
    #[cfg(test)]
    pub(crate) fn render_with_drag_icon<R>(
        &mut self,
        renderer: &mut R,
        target: &mut R::Framebuffer<'_>,
        age: usize,
        windows: &Windows,
        drag_icon: Option<(&WlSurface, Point<f64, Logical>)>,
        allow: fn(&CropRenderElement<WaylandSurfaceRenderElement<R>>, Scale<f64>) -> bool,
    ) -> Result<(bool, RenderElementStates), damage::Error<R::Error>>
    where
        R: Renderer + ImportAll + ImportMem,
        R::TextureId: Send + Clone + 'static,
    {
        self.render_with_x11(
            renderer,
            target,
            age,
            windows,
            &[],
            None,
            drag_icon,
            None,
            allow,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_with_x11<R>(
        &mut self,
        renderer: &mut R,
        target: &mut R::Framebuffer<'_>,
        age: usize,
        windows: &Windows,
        x11: &[X11SceneWindow<'_>],
        cursor: Option<(&mut CursorState, Point<f64, Logical>)>,
        drag_icon: Option<(&WlSurface, Point<f64, Logical>)>,
        lock: Option<LockView<'_>>,
        allow: fn(&CropRenderElement<WaylandSurfaceRenderElement<R>>, Scale<f64>) -> bool,
    ) -> Result<(bool, RenderElementStates), damage::Error<R::Error>>
    where
        R: Renderer + ImportAll + ImportMem,
        R::TextureId: Send + Clone + 'static,
    {
        let (elements, clear_color) =
            self.build_elements_with_x11(renderer, windows, x11, cursor, drag_icon, lock, allow);
        self.damage.clear();
        let result = self
            .tracker
            .render_output(renderer, target, age, &elements, clear_color)?;
        if let Some(damage) = result.damage {
            self.damage.extend_from_slice(damage);
            return Ok((true, result.states));
        }
        Ok((false, result.states))
    }

    #[allow(clippy::too_many_arguments)]
    fn build_elements_with_x11<R>(
        &mut self,
        renderer: &mut R,
        windows: &Windows,
        x11: &[X11SceneWindow<'_>],
        cursor: Option<(&mut CursorState, Point<f64, Logical>)>,
        drag_icon: Option<(&WlSurface, Point<f64, Logical>)>,
        lock: Option<LockView<'_>>,
        allow: fn(&CropRenderElement<WaylandSurfaceRenderElement<R>>, Scale<f64>) -> bool,
    ) -> (Vec<SceneElement<R>>, Color32F)
    where
        R: Renderer + ImportAll + ImportMem,
        R::TextureId: Send + Clone + 'static,
    {
        let bounds = crate::outputs::logical_size(self.size, self.scale, self.transform)
            .unwrap_or(self.size)
            .dimensions();
        let mut layers: [Vec<SceneElement<R>>; Layer::COUNT] = array::from_fn(|_| Vec::new());
        let scale = self.scale;
        let out_scale = Scale::from(scale);
        let origin = self.origin;
        if let Some(lock_view) = lock {
            self.borders.clear();
            let (color, lock_surface, draw_cursor) = match lock_view {
                LockView::Locked(surface) => {
                    (crate::proto::session_lock::LOCKED_COLOR, surface, cursor)
                }
                LockView::Crashed => (crate::proto::session_lock::CRASHED_COLOR, None, None),
            };
            if let Some(slot) = layers.get_mut(Layer::Lock as usize) {
                if let Some(surface) = lock_surface {
                    let clip =
                        to_physical_rect(Rectangle::new((0, 0).into(), bounds.into()), scale);
                    let tree: Vec<WaylandSurfaceRenderElement<R>> =
                        render_elements_from_surface_tree(
                            renderer,
                            surface,
                            (0, 0),
                            scale,
                            1.0,
                            Kind::Unspecified,
                        );
                    for elem in tree {
                        if let Some(cropped) = CropRenderElement::from_element(elem, scale, clip)
                            && allow(&cropped, out_scale)
                        {
                            slot.push(cropped.into());
                        }
                    }
                }
                self.blanking.update(bounds, color);
                slot.push(
                    SolidColorRenderElement::from_buffer(
                        &self.blanking,
                        (0, 0),
                        scale,
                        1.0,
                        Kind::Unspecified,
                    )
                    .into(),
                );
            }
            return (
                Self::assemble_elements(renderer, layers, draw_cursor, origin, scale, bounds),
                color,
            );
        }
        let visible: Vec<SceneWindow<'_>> = windows.visible_top_down().collect();
        self.borders.retain(|id, _| {
            visible
                .iter()
                .any(|w| w.id == *id && w.placement.border > 0)
                || {
                    #[cfg(feature = "xwayland")]
                    {
                        x11.iter()
                            .any(|w| w.id == Some(*id) && w.placement.border > 0)
                    }
                    #[cfg(not(feature = "xwayland"))]
                    {
                        let _ = x11;
                        false
                    }
                }
        });
        let out_phys = to_physical_rect(Rectangle::from_size(bounds.into()), scale);
        // Push layer popups before layer surfaces within each slot so popups stay on top.
        // Popups on Background/Bottom render on Top, matching baseline qw/layer-view.c.
        for item in &self.layers {
            let popup_slot = match item.layer {
                Layer::Background | Layer::Bottom => Layer::Top,
                other => other,
            };
            for (popup, rel) in PopupManager::popups_for_surface(&item.surface) {
                let loc = popup.geometry().loc;
                let px = i64::from(item.origin.0) + i64::from(rel.x) - i64::from(loc.x);
                let py = i64::from(item.origin.1) + i64::from(rel.y) - i64::from(loc.y);
                let (Ok(px), Ok(py)) = (i32::try_from(px), i32::try_from(py)) else {
                    continue;
                };
                let ptree: Vec<WaylandSurfaceRenderElement<R>> = render_elements_from_surface_tree(
                    renderer,
                    popup.wl_surface(),
                    to_physical_point((px, py), scale),
                    scale,
                    1.0,
                    Kind::Unspecified,
                );
                if let Some(pslot) = layers.get_mut(popup_slot as usize) {
                    for elem in ptree {
                        if let Some(cropped) =
                            CropRenderElement::from_element(elem, scale, out_phys)
                            && allow(&cropped, out_scale)
                        {
                            pslot.push(cropped.into());
                        }
                    }
                }
            }
        }
        for item in &self.layers {
            let Some(slot) = layers.get_mut(item.layer as usize) else {
                continue;
            };
            let tree: Vec<WaylandSurfaceRenderElement<R>> = render_elements_from_surface_tree(
                renderer,
                &item.surface,
                to_physical_point(item.origin, scale),
                scale,
                1.0,
                Kind::Unspecified,
            );
            for elem in tree {
                if let Some(cropped) = CropRenderElement::from_element(elem, scale, out_phys)
                    && allow(&cropped, out_scale)
                {
                    slot.push(cropped.into());
                }
            }
        }
        // shortcut: draws X11 before Wayland in Layer::Layout, unify with Core Z-order when Phase 3 floating windows land.
        for win in x11 {
            #[cfg(feature = "xwayland")]
            self.push_elem(
                &mut layers,
                win.layer,
                renderer,
                origin,
                bounds,
                win.id,
                win.surface,
                win.placement,
                None,
                win.focused,
                allow,
            );
            #[cfg(not(feature = "xwayland"))]
            let _ = (win, &mut layers);
        }
        for win in &visible {
            self.push_elem(
                &mut layers,
                Layer::Layout,
                renderer,
                origin,
                bounds,
                Some(win.id),
                win.surface,
                win.placement,
                win.origin,
                win.focused,
                allow,
            );
            for (popup, rel) in PopupManager::popups_for_surface(win.surface) {
                let Some((px, py)) =
                    crate::proto::popup::popup_origin(win.placement, rel, popup.geometry().loc)
                else {
                    continue;
                };
                let ptree: Vec<WaylandSurfaceRenderElement<R>> = render_elements_from_surface_tree(
                    renderer,
                    popup.wl_surface(),
                    to_physical_point(
                        (px.saturating_sub(origin.0), py.saturating_sub(origin.1)),
                        scale,
                    ),
                    scale,
                    1.0,
                    Kind::Unspecified,
                );
                if let Some(pslot) = layers.get_mut(Layer::BringToFront as usize) {
                    for elem in ptree {
                        if let Some(cropped) =
                            CropRenderElement::from_element(elem, scale, out_phys)
                            && allow(&cropped, out_scale)
                        {
                            pslot.push(cropped.into());
                        }
                    }
                }
            }
        }
        if let Some((icon, loc)) = drag_icon
            && let Some(slot) = layers.get_mut(Layer::DragIcon as usize)
        {
            let pos = (
                (loc.x - f64::from(origin.0)).round() as i32,
                (loc.y - f64::from(origin.1)).round() as i32,
            );
            let clip = to_physical_rect(Rectangle::new((0, 0).into(), bounds.into()), scale);
            for elem in render_elements_from_surface_tree(
                renderer,
                icon,
                to_physical_point(pos, scale),
                scale,
                1.0,
                Kind::Unspecified,
            ) {
                if let Some(cropped) = CropRenderElement::from_element(elem, scale, clip)
                    && allow(&cropped, out_scale)
                {
                    slot.push(cropped.into());
                }
            }
        }
        (
            Self::assemble_elements(renderer, layers, cursor, origin, scale, bounds),
            BACKGROUND,
        )
    }

    fn assemble_elements<R>(
        renderer: &mut R,
        layers: [Vec<SceneElement<R>>; Layer::COUNT],
        cursor: Option<(&mut CursorState, Point<f64, Logical>)>,
        origin: (i32, i32),
        scale: f64,
        bounds: (i32, i32),
    ) -> Vec<SceneElement<R>>
    where
        R: Renderer + ImportAll + ImportMem,
        R::TextureId: Send + Clone + 'static,
    {
        let mut elements: Vec<SceneElement<R>> = Vec::new();
        if let Some((cursor, pointer_pos)) = cursor {
            for elem in cursor.render_elements(renderer, pointer_pos, origin, scale, bounds) {
                match elem {
                    CursorElement::Buffer(e) => elements.push(e.into()),
                    CursorElement::Surface(e) => elements.push(e.into()),
                }
            }
        }
        elements.extend(layers.into_iter().rev().flat_map(IntoIterator::into_iter));
        elements
    }

    #[allow(clippy::too_many_arguments)]
    fn push_elem<R>(
        &mut self,
        layers: &mut [Vec<SceneElement<R>>; Layer::COUNT],
        layer: Layer,
        renderer: &mut R,
        origin: (i32, i32),
        bounds: (i32, i32),
        id: Option<WindowId>,
        surface: &WlSurface,
        placement: Placement,
        cached_origin: Option<(i32, i32)>,
        focused: bool,
        allow: fn(&CropRenderElement<WaylandSurfaceRenderElement<R>>, Scale<f64>) -> bool,
    ) where
        R: Renderer + ImportAll,
        R::TextureId: Clone + 'static,
    {
        let Some(slot) = layers.get_mut(layer as usize) else {
            return;
        };
        let scale = self.scale;
        let out_scale = Scale::from(scale);
        let (content, strips) = window_rects_at(placement, origin, bounds);
        if let Some(id) = id
            && placement.border > 0
        {
            let color = if focused { BORDER_FOCUS } else { BORDER_NORMAL };
            let bufs = self.borders.entry(id).or_default();
            for (buf, rect) in bufs.iter_mut().zip(strips) {
                if let Some(rect) = rect {
                    buf.update((rect.size.w, rect.size.h), color);
                    slot.push(
                        SolidColorRenderElement::from_buffer(
                            buf,
                            to_physical_point((rect.loc.x, rect.loc.y), scale),
                            scale,
                            1.0,
                            Kind::Unspecified,
                        )
                        .into(),
                    );
                }
            }
        }
        let Some(content) = content else {
            return;
        };
        let (gx, gy) =
            cached_origin.unwrap_or_else(|| bbox_from_surface_tree(surface, (0, 0)).loc.into());
        let b = i64::from(placement.border);
        let sx = i64::from(placement.x) - i64::from(origin.0) + b - i64::from(gx);
        let sy = i64::from(placement.y) - i64::from(origin.1) + b - i64::from(gy);
        let (Ok(sx), Ok(sy)) = (i32::try_from(sx), i32::try_from(sy)) else {
            return;
        };
        let tree: Vec<WaylandSurfaceRenderElement<R>> = render_elements_from_surface_tree(
            renderer,
            surface,
            to_physical_point((sx, sy), scale),
            scale,
            1.0,
            Kind::Unspecified,
        );
        let content_phys = to_physical_rect(content, scale);
        for elem in tree {
            if let Some(cropped) = CropRenderElement::from_element(elem, scale, content_phys)
                && allow(&cropped, out_scale)
            {
                slot.push(cropped.into());
            }
        }
    }
}

/// Deliver pending frame callbacks to surfaces presented in the last frame.
pub(crate) fn send_frames(
    windows: &Windows,
    cursor_surface: Option<&WlSurface>,
    shown: &RenderElementStates,
    elapsed: Duration,
) {
    let millis = elapsed.as_millis() as u32;
    for win in windows.visible_top_down() {
        send_surface_frames(win.surface, shown, millis);
        for (popup, _) in PopupManager::popups_for_surface(win.surface) {
            send_surface_frames(popup.wl_surface(), shown, millis);
        }
    }
    if let Some(root) = cursor_surface {
        send_surface_frames(root, shown, millis);
    }
}

/// Deliver pending frame callbacks to layer surfaces (and their popups) presented last frame.
pub(crate) fn send_layer_frames(
    layers: &[LayerItem],
    shown: &RenderElementStates,
    elapsed: Duration,
) {
    let millis = elapsed.as_millis() as u32;
    for item in layers {
        send_surface_frames(&item.surface, shown, millis);
        for (popup, _) in PopupManager::popups_for_surface(&item.surface) {
            send_surface_frames(popup.wl_surface(), shown, millis);
        }
    }
}

#[cfg(feature = "xwayland")]
pub(crate) fn send_x11_frames(
    x11: &[X11SceneWindow<'_>],
    shown: &RenderElementStates,
    elapsed: Duration,
) {
    let millis = elapsed.as_millis() as u32;
    for win in x11 {
        send_surface_frames(win.surface, shown, millis);
    }
}

fn send_surface_frames(surface: &WlSurface, shown: &RenderElementStates, millis: u32) {
    compositor::with_surface_tree_downward(
        surface,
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

/// Deliver pending frame callbacks to a presented lock surface tree.
pub(crate) fn send_lock_frames(
    surface: &WlSurface,
    shown: &RenderElementStates,
    elapsed: Duration,
) {
    send_surface_frames(surface, shown, elapsed.as_millis() as u32);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layers_match_baseline_z_order_and_window_rects_offset_by_origin() {
        assert_eq!(
            Layer::ALL,
            [
                Layer::Background,
                Layer::Bottom,
                Layer::KeepBelow,
                Layer::Layout,
                Layer::KeepAbove,
                Layer::Max,
                Layer::Fullscreen,
                Layer::BringToFront,
                Layer::Top,
                Layer::Overlay,
                Layer::DragIcon,
                Layer::Lock,
            ]
        );
        for pair in Layer::ALL.windows(2) {
            assert!(pair.first() < pair.get(1));
        }
        let Some(size) = OutputSize::new(10, 10) else {
            return;
        };
        let p = Placement {
            x: 800,
            y: 0,
            border: 0,
            size,
        };
        assert_eq!(window_rects_at(p, (0, 0), (800, 600)).0, None);
        let local = window_rects_at(p, (800, 0), (1024, 768)).0;
        assert_eq!(local, Some(Rectangle::new((0, 0).into(), (10, 10).into())));
    }
}
