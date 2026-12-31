//! XCursor theme loading, fallback arrow bitmap, animation, and cursor rendering.
use crate::{outputs::Outputs, seat};
use qtile_config::WaylandConfig;
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            ImportAll, ImportMem, Renderer,
            element::{
                Kind,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
                surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
            },
        },
    },
    input::pointer::{CursorIcon, CursorImageAttributes, CursorImageStatus},
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    utils::{Logical, Physical, Point, Scale, Transform},
    wayland::compositor,
};
use std::{
    cmp::Reverse,
    collections::HashMap,
    env,
    fs::File,
    io::Read,
    num::NonZeroU32,
    path::Path,
    sync::Mutex,
    time::{Duration, Instant},
};
use xcursor::{CursorTheme, parser::Image};

const DEFAULT_CURSOR_SIZE: u32 = 24;
const MAX_XCURSOR_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_IMAGE_DIM: u32 = 0x7fff;

// Crisp 16x16 arrow with black outline ('#') and white interior ('W'); tip at (0, 0).
const FALLBACK_ARROW: [&str; 16] = [
    "#...............",
    "##..............",
    "#W#.............",
    "#WW#............",
    "#WWW#...........",
    "#WWWW#..........",
    "#WWWWW#.........",
    "#WWWWWW#........",
    "#WWWWWWW#.......",
    "#WWWW####.......",
    "#WW#W#..........",
    "#W#.#W#.........",
    "##..#W#.........",
    "#....#W#........",
    ".....#W#........",
    "......##........",
];

pub(crate) enum CursorElement<R: Renderer> {
    Buffer(MemoryRenderBufferRenderElement<R>),
    Surface(WaylandSurfaceRenderElement<R>),
}

struct CursorFrame {
    buffer: MemoryRenderBuffer,
    hotspot: Point<f64, Logical>,
    size: (i32, i32),
    delay_ms: u32,
}

struct LoadedCursor {
    frames: Vec<CursorFrame>,
    delays_ms: Vec<u32>,
}

impl LoadedCursor {
    fn from_frames(frames: Vec<CursorFrame>) -> Self {
        let delays_ms = frames.iter().map(|f| f.delay_ms).collect();
        Self { frames, delays_ms }
    }
}

pub(crate) fn resolve_cursor_theme(cfg: Option<&str>, env_val: Option<&str>) -> String {
    cfg.map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| env_val.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("default")
        .to_owned()
}

// shortcut: WaylandConfig.xcursor_size is non-Option (default 24), so explicit 24 defers to
// XCURSOR_SIZE; switch to Option<NonZeroU32> in qtile-config if explicit 24 must override env.
pub(crate) fn resolve_cursor_size(cfg: NonZeroU32, env_val: Option<&str>) -> u32 {
    if cfg.get() != DEFAULT_CURSOR_SIZE {
        return cfg.get();
    }
    env_val
        .and_then(|v| v.trim().parse::<NonZeroU32>().ok())
        .map_or(DEFAULT_CURSOR_SIZE, NonZeroU32::get)
}

pub(crate) fn hotspot_origin(
    pointer_pos: Point<f64, Logical>,
    output_origin: (i32, i32),
    hotspot: Point<f64, Logical>,
    scale: f64,
) -> Point<f64, Physical> {
    let origin = Point::from((f64::from(output_origin.0), f64::from(output_origin.1)));
    (pointer_pos - origin - hotspot).to_physical(scale)
}

/// Return `(active_frame_index, duration_until_next_frame)` for XCursor delays.
pub(crate) fn frame_index(delays_ms: &[u32], elapsed_ms: u64) -> (usize, Option<Duration>) {
    let total: u64 = delays_ms.iter().map(|&d| u64::from(d)).sum();
    if delays_ms.len() <= 1 || total == 0 {
        return (0, None);
    }
    let mut rem = elapsed_ms % total;
    for (idx, &raw) in delays_ms.iter().enumerate() {
        let d = u64::from(raw);
        if d == 0 {
            continue;
        }
        if rem < d {
            return (idx, Some(Duration::from_millis(d - rem)));
        }
        rem -= d;
    }
    (0, None)
}

fn load_xcursor_bytes(path: &Path) -> Option<Vec<u8>> {
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_XCURSOR_FILE_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_XCURSOR_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_XCURSOR_FILE_BYTES).then_some(bytes)
}

/// Pick the nominal XCursor size closest to `base_size * scale`, preferring larger on ties.
fn select_frames(images: Vec<Image>, base_size: u32, scale: u32) -> (Vec<Image>, i32) {
    let valid: Vec<Image> = images
        .into_iter()
        .filter(|img| {
            img.size > 0
                && img.width > 0
                && img.height > 0
                && img.width <= MAX_IMAGE_DIM
                && img.height <= MAX_IMAGE_DIM
                && usize::try_from(img.width)
                    .ok()
                    .and_then(|w| {
                        usize::try_from(img.height)
                            .ok()
                            .and_then(|h| w.checked_mul(h))
                    })
                    .and_then(|px| px.checked_mul(4))
                    .is_some_and(|len| img.pixels_rgba.len() == len)
        })
        .collect();
    let target = base_size.saturating_mul(scale.max(1));
    let Some(best_size) = valid
        .iter()
        .map(|img| img.size)
        .min_by_key(|&s| (s.abs_diff(target), Reverse(s)))
    else {
        return (Vec::new(), 1);
    };
    let frames = valid
        .into_iter()
        .filter(|img| img.size == best_size)
        .collect();
    let buf_scale = (f64::from(best_size) / f64::from(base_size.max(1)))
        .round()
        .clamp(1.0, f64::from(i32::MAX)) as i32;
    (frames, buf_scale)
}

fn load_frames_from_file(path: &Path, base_size: u32, scale: u32) -> Option<LoadedCursor> {
    let bytes = load_xcursor_bytes(path)?;
    let images = xcursor::parser::parse_xcursor(&bytes)?;
    let (selected, buf_scale) = select_frames(images, base_size, scale);
    if selected.is_empty() {
        return None;
    }
    let scale_f = f64::from(buf_scale);
    let mut frames = Vec::with_capacity(selected.len());
    for img in selected {
        let (w, h) = (img.width as i32, img.height as i32);
        // XCursor stores little-endian 0xAARRGGBB ([B, G, R, A]); xcursor names that slice pixels_rgba.
        let buffer = MemoryRenderBuffer::from_slice(
            &img.pixels_rgba,
            Fourcc::Argb8888,
            (w, h),
            buf_scale,
            Transform::Normal,
            None,
        );
        frames.push(CursorFrame {
            buffer,
            hotspot: Point::from((f64::from(img.xhot) / scale_f, f64::from(img.yhot) / scale_f)),
            size: (
                (w + buf_scale - 1) / buf_scale,
                (h + buf_scale - 1) / buf_scale,
            ),
            delay_ms: img.delay,
        });
    }
    Some(LoadedCursor::from_frames(frames))
}

fn fallback_arrow() -> LoadedCursor {
    let h = FALLBACK_ARROW.len() as i32;
    let w = FALLBACK_ARROW.first().map_or(0, |r| r.len()) as i32;
    let mut pixels = Vec::with_capacity((w * h * 4) as usize);
    for row in FALLBACK_ARROW {
        for b in row.bytes() {
            let argb: u32 = match b {
                b'#' => 0xff00_0000,
                b'W' => 0xffff_ffff,
                _ => 0x0000_0000,
            };
            pixels.extend_from_slice(&argb.to_ne_bytes());
        }
    }
    let buffer = MemoryRenderBuffer::from_slice(
        &pixels,
        Fourcc::Argb8888,
        (w, h),
        1,
        Transform::Normal,
        None,
    );
    LoadedCursor::from_frames(vec![CursorFrame {
        buffer,
        hotspot: Point::from((0.0, 0.0)),
        size: (w, h),
        delay_ms: 0,
    }])
}

fn output_scale_at(outputs: &Outputs, pos: Point<f64, Logical>) -> u32 {
    for entry in outputs.entries() {
        if let Some(rect) = entry.logical_rect() {
            let (w, h) = rect.size.dimensions();
            if pos.x >= f64::from(rect.x)
                && pos.x < f64::from(rect.x) + f64::from(w)
                && pos.y >= f64::from(rect.y)
                && pos.y < f64::from(rect.y) + f64::from(h)
            {
                return entry
                    .output
                    .current_scale()
                    .fractional_scale()
                    .ceil()
                    .clamp(1.0, 16.0) as u32;
            }
        }
    }
    1
}

fn surface_hotspot(surface: &WlSurface) -> Point<f64, Logical> {
    compositor::with_states(surface, |states| {
        states
            .data_map
            .get::<Mutex<CursorImageAttributes>>()
            .and_then(|m| m.lock().ok().map(|a| a.hotspot))
    })
    .unwrap_or_default()
    .to_f64()
}

pub(crate) struct CursorState {
    theme: CursorTheme,
    base_size: u32,
    cache: HashMap<(CursorIcon, u32), LoadedCursor>,
    status: CursorImageStatus,
    hidden: bool,
    pointer_active: bool,
    anim_start: Instant,
    last_frame: Option<(CursorIcon, usize)>,
    last_pos: Option<Point<f64, Logical>>,
}

fn load_theme_and_size(cfg: &WaylandConfig) -> (CursorTheme, u32) {
    let env_theme = env::var("XCURSOR_THEME").ok();
    let env_size = env::var("XCURSOR_SIZE").ok();
    let theme_name = resolve_cursor_theme(cfg.xcursor_theme.as_deref(), env_theme.as_deref());
    let base_size = resolve_cursor_size(cfg.xcursor_size, env_size.as_deref());
    (CursorTheme::load(&theme_name), base_size)
}

impl CursorState {
    pub(crate) fn from_config(cfg: &WaylandConfig) -> Self {
        let (theme, base_size) = load_theme_and_size(cfg);
        Self {
            theme,
            base_size,
            cache: HashMap::new(),
            status: CursorImageStatus::default_named(),
            hidden: false,
            pointer_active: false,
            anim_start: Instant::now(),
            last_frame: None,
            last_pos: None,
        }
    }

    pub(crate) fn configure(&mut self, cfg: &WaylandConfig) {
        let (theme, base_size) = load_theme_and_size(cfg);
        self.theme = theme;
        self.base_size = base_size;
        self.cache.clear();
        self.last_frame = None;
    }

    /// Return the active `wp_cursor_shape_manager_v1` shape name (default `"default"`).
    pub(crate) fn shape_name(&self) -> &'static str {
        match &self.status {
            CursorImageStatus::Named(icon) => icon.name(),
            CursorImageStatus::Hidden | CursorImageStatus::Surface(_) => "default",
        }
    }

    pub(crate) fn set_status(&mut self, next: CursorImageStatus) -> bool {
        if self.status == next {
            return false;
        }
        self.status = next;
        self.pointer_active = true;
        self.anim_start = Instant::now();
        self.last_frame = None;
        !self.hidden
    }

    pub(crate) fn set_hidden(&mut self, hidden: bool) -> bool {
        let was_active = self.pointer_active;
        if !hidden {
            self.pointer_active = true;
        }
        if self.hidden == hidden && was_active == self.pointer_active {
            return false;
        }
        self.hidden = hidden;
        true
    }

    #[cfg(test)]
    pub(crate) fn is_hidden(&self) -> bool {
        self.hidden
    }

    /// Revert to the default arrow if the active client cursor surface is destroyed.
    pub(crate) fn on_surface_destroyed(&mut self, surface: &WlSurface) -> bool {
        if matches!(&self.status, CursorImageStatus::Surface(s) if s.id() == surface.id()) {
            self.status = CursorImageStatus::default_named();
            self.anim_start = Instant::now();
            self.last_frame = None;
            return !self.hidden;
        }
        false
    }

    /// Drop dead cursor surfaces and detect pointer movement for redraw scheduling.
    pub(crate) fn sync_pointer(
        &mut self,
        seat: &smithay::input::Seat<crate::display::State>,
    ) -> bool {
        let mut dirty = false;
        if let CursorImageStatus::Surface(surface) = &self.status
            && !seat::is_surface_alive(surface)
        {
            self.status = CursorImageStatus::default_named();
            self.anim_start = Instant::now();
            self.last_frame = None;
            dirty |= !self.hidden;
        }
        if let Some(pos) = seat.get_pointer().map(|p| p.current_location()) {
            match self.last_pos {
                None => {
                    self.last_pos = Some(pos);
                    if pos != Point::from((0.0, 0.0)) {
                        self.pointer_active = true;
                        dirty |= !self.hidden;
                    }
                }
                Some(prev) if prev != pos => {
                    self.last_pos = Some(pos);
                    self.pointer_active = true;
                    dirty |= !self.hidden;
                }
                Some(_) => {}
            }
        }
        dirty
    }

    pub(crate) fn live_surface(&self) -> Option<&WlSurface> {
        if self.hidden {
            return None;
        }
        match &self.status {
            CursorImageStatus::Surface(surface) if seat::is_surface_alive(surface) => Some(surface),
            _ => None,
        }
    }

    pub(crate) fn is_live_surface_tree(&self, surface: &WlSurface) -> bool {
        let Some(cursor) = self.live_surface() else {
            return false;
        };
        if !surface.is_alive() {
            return false;
        }
        let mut root = surface.clone();
        while let Some(parent) = compositor::get_parent(&root) {
            root = parent;
        }
        root.id() == cursor.id()
    }

    fn load_icon(&mut self, icon: CursorIcon, scale: u32) -> &LoadedCursor {
        let scale = scale.max(1);
        self.cache.entry((icon, scale)).or_insert_with(|| {
            let names = std::iter::once(icon.name()).chain(icon.alt_names().iter().copied());
            for name in names {
                if let Some(path) = self.theme.load_icon(name)
                    && let Some(loaded) = load_frames_from_file(&path, self.base_size, scale)
                {
                    return loaded;
                }
            }
            fallback_arrow()
        })
    }

    /// Return true once when an animated named cursor advances to a new frame.
    pub(crate) fn advance_animation(
        &mut self,
        pointer_pos: Point<f64, Logical>,
        outputs: &Outputs,
    ) -> bool {
        if self.hidden || !self.pointer_active {
            return false;
        }
        let CursorImageStatus::Named(icon) = self.status else {
            return false;
        };
        let scale = output_scale_at(outputs, pointer_pos);
        let elapsed_ms = self.anim_start.elapsed().as_millis() as u64;
        let loaded = self.load_icon(icon, scale);
        if loaded.frames.len() <= 1 {
            return false;
        }
        let (idx, _) = frame_index(&loaded.delays_ms, elapsed_ms);
        if self.last_frame == Some((icon, idx)) {
            return false;
        }
        self.last_frame = Some((icon, idx));
        true
    }

    /// Time until the next animated frame transition, or `None` when static or hidden.
    pub(crate) fn next_frame_delay(
        &mut self,
        pointer_pos: Point<f64, Logical>,
        outputs: &Outputs,
    ) -> Option<Duration> {
        if self.hidden || !self.pointer_active {
            return None;
        }
        let CursorImageStatus::Named(icon) = self.status else {
            return None;
        };
        let scale = output_scale_at(outputs, pointer_pos);
        let elapsed_ms = self.anim_start.elapsed().as_millis() as u64;
        let loaded = self.load_icon(icon, scale);
        frame_index(&loaded.delays_ms, elapsed_ms).1
    }

    /// Build render elements for the active cursor in physical output coordinates.
    pub(crate) fn render_elements<R>(
        &mut self,
        renderer: &mut R,
        pointer_pos: Point<f64, Logical>,
        output_origin: (i32, i32),
        scale: f64,
        bounds: (i32, i32),
    ) -> Vec<CursorElement<R>>
    where
        R: Renderer + ImportAll + ImportMem,
        R::TextureId: Send + Clone + 'static,
    {
        if self.hidden || !self.pointer_active {
            return Vec::new();
        }
        if let CursorImageStatus::Surface(surface) = &self.status
            && !seat::is_surface_alive(surface)
        {
            self.status = CursorImageStatus::default_named();
            self.anim_start = Instant::now();
            self.last_frame = None;
        }
        let scale_int = scale.ceil().clamp(1.0, 16.0) as u32;
        match self.status.clone() {
            CursorImageStatus::Hidden => Vec::new(),
            CursorImageStatus::Named(icon) => {
                let elapsed_ms = self.anim_start.elapsed().as_millis() as u64;
                let (hotspot, size, loc, buffer, idx) = {
                    let loaded = self.load_icon(icon, scale_int);
                    let (idx, _) = frame_index(&loaded.delays_ms, elapsed_ms);
                    let Some(frame) = loaded.frames.get(idx).or_else(|| loaded.frames.first())
                    else {
                        return Vec::new();
                    };
                    let loc = hotspot_origin(pointer_pos, output_origin, frame.hotspot, scale);
                    (frame.hotspot, frame.size, loc, frame.buffer.clone(), idx)
                };
                self.last_frame = Some((icon, idx));
                let local = pointer_pos
                    - Point::from((f64::from(output_origin.0), f64::from(output_origin.1)))
                    - hotspot;
                if local.x >= f64::from(bounds.0)
                    || local.y >= f64::from(bounds.1)
                    || local.x + f64::from(size.0) <= 0.0
                    || local.y + f64::from(size.1) <= 0.0
                {
                    return Vec::new();
                }
                let Ok(elem) = MemoryRenderBufferRenderElement::from_buffer(
                    renderer,
                    loc,
                    &buffer,
                    None,
                    None,
                    None,
                    Kind::Cursor,
                ) else {
                    return Vec::new();
                };
                vec![CursorElement::Buffer(elem)]
            }
            CursorImageStatus::Surface(surface) => {
                let hotspot = surface_hotspot(&surface);
                let loc = hotspot_origin(pointer_pos, output_origin, hotspot, scale);
                let tree: Vec<WaylandSurfaceRenderElement<R>> = render_elements_from_surface_tree(
                    renderer,
                    &surface,
                    loc.to_i32_round(),
                    Scale::from(scale),
                    1.0,
                    Kind::Cursor,
                );
                tree.into_iter().map(CursorElement::Surface).collect()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        display::tests::{Harness, setup_with},
        reload::tests::TempDir,
    };
    use qtile_core::{Core, OutputSize};
    use smithay::reexports::wayland_server::Display;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn xcursor_bytes(frames: &[(u32, u32, u32, u32, u32, u32, u32)]) -> Vec<u8> {
        let header_len = 16u32;
        let toc_len = 12u32 * frames.len() as u32;
        let mut pos = header_len + toc_len;
        let mut out = Vec::new();
        out.extend_from_slice(b"Xcur");
        out.extend_from_slice(&header_len.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&(frames.len() as u32).to_le_bytes());
        for &(size, w, h, ..) in frames {
            out.extend_from_slice(&0xfffd_0002u32.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&pos.to_le_bytes());
            pos += 36 + w * h * 4;
        }
        for &(size, w, h, xhot, yhot, delay, color) in frames {
            for v in [36u32, 0xfffd_0002, size, 1, w, h, xhot, yhot, delay] {
                out.extend_from_slice(&v.to_le_bytes());
            }
            for _ in 0..(w * h) {
                out.extend_from_slice(&color.to_le_bytes());
            }
        }
        out
    }

    #[test]
    fn missing_and_corrupt_themes_fall_back_to_arrow() -> TestResult {
        let dir = TempDir::new()?;
        let corrupt = dir.write("corrupt", b"not-an-xcursor-file")?;
        assert!(load_frames_from_file(&corrupt, 24, 1).is_none());
        assert!(load_frames_from_file(Path::new("/nonexistent/xcursor/file"), 24, 1).is_none());
        let arrow = fallback_arrow();
        assert_eq!(arrow.frames.len(), 1);
        let frame = arrow.frames.first().ok_or("missing fallback frame")?;
        assert_eq!(frame.hotspot, Point::from((0.0, 0.0)));
        assert_eq!(frame.size, (16, 16));
        assert_eq!(
            resolve_cursor_theme(None, Some("CustomTheme")),
            "CustomTheme"
        );
        assert_eq!(
            resolve_cursor_theme(Some("CfgTheme"), Some("EnvTheme")),
            "CfgTheme"
        );
        assert_eq!(
            resolve_cursor_size(NonZeroU32::new(24).ok_or("24")?, Some("48")),
            48
        );
        assert_eq!(
            resolve_cursor_size(NonZeroU32::new(32).ok_or("32")?, Some("48")),
            32
        );
        Ok(())
    }

    #[test]
    fn scale_two_selection_hotspot_and_animation_math() -> TestResult {
        let dir = TempDir::new()?;
        let bytes = xcursor_bytes(&[
            (24, 4, 4, 1, 2, 100, 0xffff_0000),
            (48, 8, 8, 6, 8, 50, 0xff00_ff00),
            (48, 8, 8, 6, 8, 150, 0xff00_00ff),
        ]);
        let path = dir.write("multi", &bytes)?;
        let s1 = load_frames_from_file(&path, 24, 1).ok_or("scale 1 load failed")?;
        assert_eq!(s1.frames.len(), 1);
        assert_eq!(
            s1.frames.first().map(|f| f.hotspot),
            Some(Point::from((1.0, 2.0)))
        );
        let s2 = load_frames_from_file(&path, 24, 2).ok_or("scale 2 load failed")?;
        assert_eq!(s2.frames.len(), 2);
        assert_eq!(
            s2.frames.first().map(|f| f.hotspot),
            Some(Point::from((3.0, 4.0)))
        );
        assert_eq!(
            hotspot_origin((850.0, 40.0).into(), (800, 0), (3.0, 4.0).into(), 2.0),
            Point::from((94.0, 72.0))
        );
        assert_eq!(
            frame_index(&s2.delays_ms, 0),
            (0, Some(Duration::from_millis(50)))
        );
        assert_eq!(
            frame_index(&s2.delays_ms, 50),
            (1, Some(Duration::from_millis(150)))
        );
        assert_eq!(
            frame_index(&s2.delays_ms, 210),
            (0, Some(Duration::from_millis(40)))
        );
        assert_eq!(frame_index(&[0, 0], 10), (0, None));
        assert_eq!(frame_index(&[100], 10), (0, None));
        Ok(())
    }

    #[test]
    fn hide_unhide_and_surface_destroy_preserve_state() -> TestResult {
        let mut cursor = CursorState::from_config(&WaylandConfig::default());
        assert_eq!(cursor.shape_name(), "default");
        assert!(cursor.set_status(CursorImageStatus::Named(CursorIcon::Crosshair)));
        assert_eq!(cursor.shape_name(), "crosshair");
        assert!(cursor.set_hidden(true));
        assert!(cursor.is_hidden());
        assert_eq!(cursor.shape_name(), "crosshair");
        assert!(!cursor.set_hidden(true));
        assert!(cursor.set_hidden(false));
        assert!(!cursor.is_hidden());
        assert_eq!(cursor.shape_name(), "crosshair");

        let size = OutputSize::new(800, 600).ok_or("bad size")?;
        let (mut display, mut state): (Display<crate::display::State>, _) =
            setup_with(Core::new(size), None);
        let mut h = Harness::connect(&mut display, &mut state)?;
        let comp = h.probe.compositor.as_ref().ok_or("missing compositor")?;
        let wm = h.probe.wm_base.as_ref().ok_or("missing xdg_wm_base")?;
        let surf = comp.create_surface(&h.qh, ());
        let xdg = wm.get_xdg_surface(&surf, &h.qh, ());
        let top = xdg.get_toplevel(&h.qh, ());
        surf.commit();
        h.sync(&mut display, &mut state)?;
        let server_surf = state
            .xdg
            .toplevel_surfaces()
            .first()
            .ok_or("missing server toplevel")?
            .wl_surface()
            .clone();
        assert!(
            state
                .cursor
                .set_status(CursorImageStatus::Surface(server_surf.clone()))
        );
        assert_eq!(state.cursor.shape_name(), "default");
        // Committing a new buffer on an active visible cursor surface marks state dirty.
        let cursor_surf = h
            .probe
            .compositor
            .as_ref()
            .ok_or("missing compositor")?
            .create_surface(&h.qh, ());
        cursor_surf.commit();
        h.sync(&mut display, &mut state)?;
        let pool = h.pool(16);
        let buf = pool.create_buffer(
            0,
            2,
            2,
            8,
            wayland_client::protocol::wl_shm::Format::Argb8888,
            &h.qh,
            1,
        );
        let client = state.display.get_client(server_surf.id())?;
        let cursor_server_surf = client.object_from_protocol_id::<WlSurface>(
            &state.display,
            wayland_client::Proxy::id(&cursor_surf).protocol_id(),
        )?;
        assert!(
            state
                .cursor
                .set_status(CursorImageStatus::Surface(cursor_server_surf.clone()))
        );
        state.dirty = false;
        cursor_surf.attach(Some(&buf), 0, 0);
        cursor_surf.commit();
        h.sync(&mut display, &mut state)?;
        assert!(state.dirty);
        assert!(state.cursor.set_hidden(true));
        assert!(state.cursor.live_surface().is_none());
        // Committing while hidden does not mark state dirty.
        state.dirty = false;
        cursor_surf.commit();
        h.sync(&mut display, &mut state)?;
        assert!(!state.dirty);
        cursor_surf.destroy();
        h.sync(&mut display, &mut state)?;
        assert!(state.cursor.set_hidden(false));
        assert!(state.cursor.live_surface().is_none());
        assert!(
            state
                .cursor
                .set_status(CursorImageStatus::Surface(server_surf.clone()))
        );
        assert_eq!(state.cursor.shape_name(), "default");
        assert!(state.cursor.live_surface().is_some());
        assert!(state.cursor.set_hidden(true));
        assert!(state.cursor.live_surface().is_none());
        // Destroying a cursor surface while hidden still clears it so unhide uses default arrow.
        assert!(!state.cursor.on_surface_destroyed(&server_surf));
        assert!(state.cursor.set_hidden(false));
        assert_eq!(state.cursor.shape_name(), "default");
        assert!(state.cursor.live_surface().is_none());
        // Destroying while visible reverts and marks dirty.
        state.dirty = false;
        assert!(
            state
                .cursor
                .set_status(CursorImageStatus::Surface(server_surf))
        );
        top.destroy();
        xdg.destroy();
        surf.destroy();
        h.sync(&mut display, &mut state)?;
        assert!(state.cursor.live_surface().is_none());
        assert!(state.dirty);
        Ok(())
    }
}
