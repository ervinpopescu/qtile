//! Offscreen Pixman backend driven by an on-demand 16 ms frame timer.
use crate::{
    display::State,
    outputs::Outputs,
    proto,
    render::{self, Scene},
};
use calloop::{
    LoopHandle, RegistrationToken,
    timer::{TimeoutAction, Timer},
};
use qtile_core::{OutputId, OutputSize};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, ExportMem, Offscreen, damage,
            element::Element,
            pixman::{PixmanError, PixmanRenderer, PixmanTarget},
        },
    },
    reexports::pixman::{self, Image},
    utils::{Rectangle, Scale, Transform},
};
use std::{
    error::Error,
    mem,
    time::{Duration, Instant},
};

const FORMAT: Fourcc = Fourcc::Argb8888;
pub(crate) const FRAME_INTERVAL: Duration = Duration::from_millis(16);

struct OutputTarget {
    id: OutputId,
    buffer: Image<'static, 'static>,
    size: OutputSize,
    scene: Scene,
    has_frame: bool,
    last_sample: Option<[u32; 2]>,
}

pub(crate) struct PreparedBuffers {
    keep: Vec<OutputId>,
    allocs: Vec<(OutputId, OutputSize, Image<'static, 'static>)>,
}

pub(crate) struct Headless {
    renderer: PixmanRenderer,
    targets: Vec<OutputTarget>,
    start: Instant,
    armed: bool,
    anim_timer: Option<RegistrationToken>,
    seq: u64,
    #[cfg(test)]
    fail_alloc_for: Option<OutputId>,
}

impl Headless {
    #[cfg(test)]
    pub(crate) fn new(size: OutputSize) -> Result<Self, Box<dyn Error>> {
        let mut renderer = PixmanRenderer::new()?;
        let buffer = renderer.create_buffer(FORMAT, size.dimensions().into())?;
        Ok(Self {
            renderer,
            targets: vec![OutputTarget {
                id: OutputId(1),
                buffer,
                size,
                scene: Scene::new(size),
                has_frame: false,
                last_sample: None,
            }],
            start: Instant::now(),
            armed: false,
            anim_timer: None,
            seq: 0,
            fail_alloc_for: None,
        })
    }

    pub(crate) fn new_for(outputs: &Outputs) -> Result<Self, Box<dyn Error>> {
        let mut headless = Self {
            renderer: PixmanRenderer::new()?,
            targets: Vec::new(),
            start: Instant::now(),
            armed: false,
            anim_timer: None,
            seq: 0,
            #[cfg(test)]
            fail_alloc_for: None,
        };
        headless.sync_targets(outputs)?;
        Ok(headless)
    }

    #[cfg(test)]
    pub(crate) fn set_fail_alloc_for(&mut self, id: Option<OutputId>) {
        self.fail_alloc_for = id;
    }

    /// Pre-allocate any new/resized headless framebuffers before committing an output config.
    pub(crate) fn prepare_buffers(
        &mut self,
        desired: &[(OutputId, Option<OutputSize>)],
    ) -> Result<PreparedBuffers, Box<dyn Error>> {
        let mut keep = Vec::with_capacity(desired.len());
        let mut allocs = Vec::new();
        for &(id, size) in desired {
            let Some(size) = size else { continue };
            keep.push(id);
            let needs_alloc = self
                .targets
                .iter()
                .find(|t| t.id == id)
                .is_none_or(|t| t.size != size);
            if needs_alloc {
                #[cfg(test)]
                if self.fail_alloc_for == Some(id) {
                    return Err("injected headless buffer allocation failure".into());
                }
                let buffer = self
                    .renderer
                    .create_buffer(FORMAT, size.dimensions().into())?;
                allocs.push((id, size, buffer));
            }
        }
        Ok(PreparedBuffers { keep, allocs })
    }

    /// Install pre-allocated framebuffers and free buffers of disabled heads.
    pub(crate) fn commit_buffers(&mut self, prepared: PreparedBuffers) {
        self.targets.retain(|t| prepared.keep.contains(&t.id));
        for (id, size, buffer) in prepared.allocs {
            if let Some(target) = self.targets.iter_mut().find(|t| t.id == id) {
                target.buffer = buffer;
                target.size = size;
                target.has_frame = false;
            } else {
                self.targets.push(OutputTarget {
                    id,
                    buffer,
                    size,
                    scene: Scene::with_output(size, (0, 0), 1.0, Transform::Normal),
                    has_frame: false,
                    last_sample: None,
                });
            }
        }
    }

    fn sync_targets(&mut self, outputs: &Outputs) -> Result<(), Box<dyn Error>> {
        let desired: Vec<_> = outputs
            .entries()
            .iter()
            .filter(|entry| entry.is_enabled())
            .filter_map(|entry| {
                let mode = entry.output.current_mode()?;
                let size = OutputSize::new(mode.size.w, mode.size.h)?;
                let loc = entry.output.current_location();
                let scale = entry.output.current_scale().fractional_scale();
                let transform = entry.output.current_transform();
                Some((entry.id, size, (loc.x, loc.y), scale, transform))
            })
            .collect();
        self.targets
            .retain(|target| desired.iter().any(|(id, ..)| *id == target.id));
        for (id, size, origin, scale, transform) in desired {
            if let Some(target) = self.targets.iter_mut().find(|t| t.id == id) {
                if target.size != size {
                    target.buffer = self
                        .renderer
                        .create_buffer(FORMAT, size.dimensions().into())?;
                    target.size = size;
                    target.has_frame = false;
                }
                target
                    .scene
                    .set_output_state(size, origin, scale, transform);
            } else {
                let buffer = self
                    .renderer
                    .create_buffer(FORMAT, size.dimensions().into())?;
                self.targets.push(OutputTarget {
                    id,
                    buffer,
                    size,
                    scene: Scene::with_output(size, origin, scale, transform),
                    has_frame: false,
                    last_sample: None,
                });
            }
        }
        Ok(())
    }

    /// Arm at most one frame timer when the scene is dirty; stay idle otherwise.
    pub(crate) fn schedule<D: 'static>(
        &mut self,
        handle: &LoopHandle<'_, D>,
        dirty: bool,
        mut on_fire: impl FnMut(&mut D) + 'static,
    ) -> Result<bool, calloop::Error> {
        if !dirty || self.armed {
            return Ok(false);
        }
        handle
            .insert_source(Timer::from_duration(FRAME_INTERVAL), move |_, _, data| {
                on_fire(data);
                TimeoutAction::Drop
            })
            .map_err(|err| err.error)?;
        self.armed = true;
        Ok(true)
    }

    /// Arm at most one cursor animation timer independently from `schedule`.
    pub(crate) fn schedule_after<D: 'static>(
        &mut self,
        handle: &LoopHandle<'_, D>,
        delay: Duration,
        mut on_fire: impl FnMut(&mut D) + 'static,
    ) -> Result<bool, calloop::Error> {
        if self.anim_timer.is_some() {
            return Ok(false);
        }
        let token = handle
            .insert_source(Timer::from_duration(delay), move |_, _, data| {
                on_fire(data);
                TimeoutAction::Drop
            })
            .map_err(|err| err.error)?;
        self.anim_timer = Some(token);
        Ok(true)
    }

    pub(crate) fn on_tick(&mut self, state: &mut State) -> Result<bool, Box<dyn Error>> {
        self.armed = false;
        self.present(state)
    }

    pub(crate) fn on_anim_tick(&mut self, state: &mut State) -> Result<bool, Box<dyn Error>> {
        self.anim_timer = None;
        self.present(state)
    }

    /// Render pending damage across all outputs, log primary debug samples, and send frame callbacks.
    pub(crate) fn present(&mut self, state: &mut State) -> Result<bool, Box<dyn Error>> {
        let pointer_pos = state.seat.seat.get_pointer().map(|p| p.current_location());
        let anim_dirty =
            pointer_pos.is_some_and(|pos| state.cursor.advance_animation(pos, &state.outputs));
        if !mem::take(&mut state.dirty) && !anim_dirty {
            return Ok(false);
        }
        self.sync_targets(&state.outputs)?;
        let elapsed = self.start.elapsed();
        let mut any_damaged = false;
        for (idx, out) in self.targets.iter_mut().enumerate() {
            if !state.outputs.is_powered(out.id) {
                out.has_frame = false;
                continue;
            }
            let age = usize::from(out.has_frame);
            let mut target = self.renderer.bind(&mut out.buffer)?;
            let layers = crate::proto::layer_shell::render_items(state, out.id);
            out.scene.set_layers(layers);
            #[cfg(feature = "xwayland")]
            let x11 = state.xwayland.windows.scene_windows();
            #[cfg(not(feature = "xwayland"))]
            let x11 = Vec::new();
            let cursor = pointer_pos.map(|pos| (&mut state.cursor, pos));
            let drag_icon = state
                .proto
                .selection
                .drag_icon(state.core.is_locked())
                .zip(pointer_pos);
            let lock = proto::session_lock::lock_view(
                state.core.lock_state(),
                &state.proto.session_lock,
                out.id,
            );
            let is_locked = lock.is_some();
            let lock_surface = match lock {
                Some(render::LockView::Locked(s)) => s.cloned(),
                _ => None,
            };
            let (damaged, shown) = match out.scene.render_with_x11(
                &mut self.renderer,
                &mut target,
                age,
                &state.windows,
                &x11,
                cursor,
                drag_icon,
                lock,
                fits_pixman,
            ) {
                Ok(res) => res,
                Err(damage::Error::Rendering(
                    PixmanError::BufferAccessError(_)
                    | PixmanError::BufferDestroyed
                    | PixmanError::IncompleteBuffer { .. },
                )) => {
                    // Smithay reset damage tracking and posted any SHM error; keep other outputs live.
                    out.has_frame = false;
                    continue;
                }
                Err(err) => return Err(err.into()),
            };
            out.has_frame = true;
            if damaged {
                any_damaged = true;
                self.seq = self.seq.saturating_add(1);
                if idx == 0
                    && let Some(log) = state.log.as_mut()
                {
                    let (w, h) = out.size.dimensions();
                    // Sample left and right client halves to avoid the two-column border at w / 2.
                    let sample = [
                        read_pixel(&mut self.renderer, &target, out.size, w / 4, h / 4)?,
                        read_pixel(&mut self.renderer, &target, out.size, w / 2 + w / 4, h / 2)?,
                    ];
                    if out.last_sample != Some(sample) {
                        out.last_sample = Some(sample);
                        let [p0, p1] = sample;
                        let line = format!("qtile: frame {} {p0:#010x} {p1:#010x}\n", self.seq);
                        let _ = log.write_all(line.as_bytes());
                    }
                }
            }
            drop(target);
            // shortcut: a commit without damage gets `discarded`, send `presented` when a client needs feedback for an unchanged frame.
            if damaged && let Some(e) = state.outputs.entries().iter().find(|e| e.id == out.id) {
                #[cfg_attr(not(feature = "xwayland"), allow(unused_mut))]
                let mut extra: Vec<_> = state.cursor.live_surface().into_iter().collect();
                #[cfg(feature = "xwayland")]
                if !is_locked {
                    extra.extend(x11.iter().map(|w| w.surface));
                }
                let fb = proto::surface_ext::collect_feedback(
                    &e.output,
                    &state.windows,
                    out.scene.layers(),
                    extra,
                    is_locked,
                    lock_surface.as_ref(),
                    &shown,
                );
                proto::surface_ext::finish_feedback(fb, self.seq);
            }
            if is_locked {
                proto::session_lock::mark_presented(state, out.id);
                if let Some(surface) = lock_surface {
                    render::send_lock_frames(&surface, &shown, elapsed);
                }
                if let Some(root) = state.cursor.live_surface() {
                    render::send_lock_frames(root, &shown, elapsed);
                }
            } else {
                render::send_frames(&state.windows, state.cursor.live_surface(), &shown, elapsed);
                render::send_layer_frames(out.scene.layers(), &shown, elapsed);
                #[cfg(feature = "xwayland")]
                render::send_x11_frames(&x11, &shown, elapsed);
            }
        }
        proto::surface_ext::discard_unpresented(state);
        Ok(any_damaged)
    }
}

/// Replay Smithay's Pixman 16.16 transform (output `Transform::Normal`) to skip overflow.
fn fits_pixman(elem: &impl Element, scale: Scale<f64>) -> bool {
    let src = elem.src().to_i32_up::<i32>();
    let dst = elem.geometry(scale);
    let (nx, ny) = (dst.loc.x.saturating_neg(), dst.loc.y.saturating_neg());
    let fits = |vals: [i32; 4]| vals.into_iter().all(|v| i16::try_from(v).is_ok());
    if src.is_empty()
        || dst.is_empty()
        || !fits([src.loc.x, src.loc.y, src.size.w, src.size.h])
        || !fits([dst.loc.x, dst.loc.y, nx, ny])
    {
        return false;
    }
    let tf = match elem.transform().invert() {
        Transform::_90 => Transform::_270,
        Transform::_270 => Transform::_90,
        other => other,
    };
    let scale = tf.transform_size(src.size).to_f64() / dst.size.to_f64();
    if tf == Transform::Normal && scale == Scale::from(1.0) {
        return true;
    }
    let (cos, sin, x, y) = match tf {
        Transform::Normal => (1, 0, 0, 0),
        Transform::_90 => (0, -1, 0, src.size.h),
        Transform::_180 => (-1, 0, src.size.w, src.size.h),
        Transform::_270 => (0, 1, src.size.w, 0),
        Transform::Flipped => (1, 0, src.size.w, 0),
        Transform::Flipped90 => (0, -1, src.size.w, src.size.h),
        Transform::Flipped180 => (-1, 0, 0, src.size.h),
        Transform::Flipped270 => (0, 1, 0, 0),
    };
    let mut m = pixman::Transform::identity()
        .translate(nx, ny, false)
        .and_then(|m| m.scale(scale.x, scale.y, false))
        .and_then(|m| m.rotate(cos, sin, false));
    if tf.flipped() {
        m = m.and_then(|m| m.scale(-1, 1, false));
    }
    m.and_then(|m| m.translate(x, y, false))
        .and_then(|m| m.translate(src.loc.x, src.loc.y, false))
        .is_some()
}

fn read_pixel(
    renderer: &mut PixmanRenderer,
    target: &PixmanTarget<'_>,
    size: OutputSize,
    x: i32,
    y: i32,
) -> Result<u32, Box<dyn Error>> {
    let (w, h) = size.dimensions();
    if x < 0 || y < 0 || x >= w || y >= h {
        return Err("pixel sample out of bounds".into());
    }
    let point = Rectangle::new((x, y).into(), (1, 1).into());
    let mapping = renderer.copy_framebuffer(target, point, FORMAT)?;
    let bytes = renderer.map_texture(&mapping)?;
    let raw: [u8; 4] = bytes
        .get(..4)
        .and_then(|slice| slice.try_into().ok())
        .ok_or("short pixel sample")?;
    Ok(u32::from_le_bytes(raw))
}

#[cfg(test)]
impl Headless {
    pub(crate) fn has_buffer(&self, id: OutputId) -> bool {
        self.targets.iter().any(|t| t.id == id)
    }

    pub(crate) fn pixel(&mut self, x: i32, y: i32) -> Result<u32, Box<dyn Error>> {
        self.output_pixel(0, x, y)
    }

    pub(crate) fn output_pixel(
        &mut self,
        index: usize,
        x: i32,
        y: i32,
    ) -> Result<u32, Box<dyn Error>> {
        let out = self.targets.get_mut(index).ok_or("missing output target")?;
        let target = self.renderer.bind(&mut out.buffer)?;
        read_pixel(&mut self.renderer, &target, out.size, x, y)
    }

    pub(crate) fn seq(&self) -> u64 {
        self.seq
    }
}

#[cfg(test)]
pub(crate) mod tests;
