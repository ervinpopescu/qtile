#![deny(unsafe_code)]

#[cfg(not(target_os = "linux"))]
compile_error!("qtile-wayland requires Linux");

mod cursor;
pub mod display;
mod driver;
#[cfg(feature = "drm")]
pub mod drm;
mod headless;
mod input;
mod ipc;
pub mod nested;
mod outputs;
mod proto;
pub mod reload;
mod render;
mod seat;
mod shm;
mod spawn;
mod windows;
mod xdg;
#[cfg(feature = "xwayland")]
mod xwayland;

use qtile_core::OutputSize;
use smithay::backend::{
    allocator::Fourcc,
    renderer::{Bind, ExportMem, Frame, Offscreen, Renderer, pixman::PixmanRenderer},
};
use smithay::utils::{Rectangle, Transform};
use std::error::Error;

/// Draw the same left and right halves on both probe backends.
pub fn paint<R: Renderer>(
    renderer: &mut R,
    target: &mut R::Framebuffer<'_>,
    size: OutputSize,
) -> Result<(), R::Error> {
    let (width, height) = size.dimensions();
    let mut frame = renderer.render(target, (width, height).into(), Transform::Normal)?;
    let full = Rectangle::from_size((width, height).into());
    frame.clear([0.0, 0.0, 1.0, 1.0].into(), &[full])?;
    if width > 1 {
        let left = Rectangle::from_size((width / 2, height).into());
        frame.clear([1.0, 0.0, 0.0, 1.0].into(), &[left])?;
    }
    let _sync = frame.finish()?;
    Ok(())
}

/// Verify two pixels in the renderer without needing a display server.
pub fn check_headless() -> Result<(), Box<dyn Error>> {
    let size = OutputSize::new(8, 4).ok_or("invalid probe size")?;
    let mut renderer = PixmanRenderer::new()?;
    let format = Fourcc::Argb8888;
    let mut image = renderer.create_buffer(format, size.dimensions().into())?;
    let mut target = renderer.bind(&mut image)?;
    paint(&mut renderer, &mut target, size)?;
    for (x, expected) in [(2, 0xffff0000_u32), (6, 0xff0000ff_u32)] {
        let point = Rectangle::new((x, 2).into(), (1, 1).into());
        let pixel = renderer.copy_framebuffer(&target, point, format)?;
        let bytes = renderer.map_texture(&pixel)?;
        if bytes != expected.to_ne_bytes() {
            return Err(
                format!("pixel ({x}, 2): expected {expected:#010x}, got {bytes:02x?}").into(),
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn pixman_renders_both_halves() -> Result<(), Box<dyn std::error::Error>> {
        super::check_headless()
    }
}
