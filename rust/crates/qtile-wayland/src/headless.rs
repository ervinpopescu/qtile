//! Offscreen Pixman backend driven by an on-demand 16 ms frame timer.
use crate::{
    display::State,
    render::{self, Scene},
};
use calloop::{
    LoopHandle,
    timer::{TimeoutAction, Timer},
};
use qtile_core::OutputSize;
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

pub(crate) struct Headless {
    renderer: PixmanRenderer,
    buffer: Image<'static, 'static>,
    size: OutputSize,
    scene: Scene,
    start: Instant,
    has_frame: bool,
    armed: bool,
    seq: u64,
    last_sample: Option<[u32; 2]>,
}

impl Headless {
    pub(crate) fn new(size: OutputSize) -> Result<Self, Box<dyn Error>> {
        let mut renderer = PixmanRenderer::new()?;
        let buffer = renderer.create_buffer(FORMAT, size.dimensions().into())?;
        Ok(Self {
            renderer,
            buffer,
            size,
            scene: Scene::new(size),
            start: Instant::now(),
            has_frame: false,
            armed: false,
            seq: 0,
            last_sample: None,
        })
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

    pub(crate) fn on_tick(&mut self, state: &mut State) -> Result<bool, Box<dyn Error>> {
        self.armed = false;
        self.present(state)
    }

    /// Render pending damage, log changed debug samples, and send frame callbacks.
    pub(crate) fn present(&mut self, state: &mut State) -> Result<bool, Box<dyn Error>> {
        if !mem::take(&mut state.dirty) {
            return Ok(false);
        }
        let age = usize::from(self.has_frame);
        let mut target = self.renderer.bind(&mut self.buffer)?;
        let (damaged, shown) = match self.scene.render(
            &mut self.renderer,
            &mut target,
            age,
            &state.windows,
            fits_pixman,
        ) {
            Ok(out) => out,
            Err(damage::Error::Rendering(
                PixmanError::BufferAccessError(_)
                | PixmanError::BufferDestroyed
                | PixmanError::IncompleteBuffer { .. },
            )) => {
                // Smithay reset damage tracking and posted any SHM error; keep peers alive.
                self.has_frame = false;
                return Ok(false);
            }
            Err(err) => return Err(err.into()),
        };
        self.has_frame = true;
        if damaged {
            self.seq = self.seq.saturating_add(1);
            if let Some(log) = state.log.as_mut() {
                let (w, h) = self.size.dimensions();
                // Sample left and right client halves to avoid the two-column border at w / 2.
                let sample = [
                    read_pixel(&mut self.renderer, &target, self.size, w / 4, h / 4)?,
                    read_pixel(&mut self.renderer, &target, self.size, w / 2 + w / 4, h / 2)?,
                ];
                if self.last_sample != Some(sample) {
                    self.last_sample = Some(sample);
                    let [p0, p1] = sample;
                    let line = format!("qtile: frame {} {p0:#010x} {p1:#010x}\n", self.seq);
                    let _ = log.write_all(line.as_bytes());
                }
            }
        }
        drop(target);
        render::send_frames(&state.windows, &shown, self.start.elapsed());
        Ok(damaged)
    }
}

/// Replay Smithay's Pixman 16.16 transform (output `Transform::Normal`) to skip overflow.
fn fits_pixman(elem: &impl Element) -> bool {
    let src = elem.src().to_i32_up::<i32>();
    let dst = elem.geometry(Scale::from(render::SCALE));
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
    pub(crate) fn pixel(&mut self, x: i32, y: i32) -> Result<u32, Box<dyn Error>> {
        let target = self.renderer.bind(&mut self.buffer)?;
        read_pixel(&mut self.renderer, &target, self.size, x, y)
    }

    pub(crate) fn seq(&self) -> u64 {
        self.seq
    }
}

#[cfg(test)]
pub(crate) mod tests;
