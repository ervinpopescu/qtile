#![forbid(unsafe_code)]

use qtile_core::OutputSize;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::winit::{self, WinitEvent};
use smithay::reexports::calloop::EventLoop;
use std::error::Error;

#[derive(Default)]
struct Pending {
    redraw: bool,
    close: bool,
}

fn nested() -> Result<(), Box<dyn Error>> {
    let (mut backend, events) = winit::init::<GlesRenderer>()?;
    backend.window().set_title("Qtile renderer probe");
    let mut event_loop = EventLoop::<Pending>::try_new()?;
    event_loop
        .handle()
        .insert_source(events, |event, _, pending| match event {
            WinitEvent::CloseRequested => pending.close = true,
            WinitEvent::Redraw | WinitEvent::Resized { .. } => pending.redraw = true,
            _ => {}
        })?;
    backend.window().request_redraw();
    loop {
        let mut pending = Pending::default();
        event_loop.dispatch(None, &mut pending)?;
        if pending.close {
            return Ok(());
        }
        let size = backend.window_size();
        if !pending.redraw || size.w == 0 || size.h == 0 {
            continue;
        }
        let size = OutputSize::new(size.w, size.h).ok_or("invalid window dimensions")?;
        {
            let (renderer, mut target) = backend.bind()?;
            qtile_wayland::paint(renderer, &mut target, size)?;
        }
        backend.submit(None)?;
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    match (
        args.next().as_deref().and_then(|arg| arg.to_str()),
        args.next(),
    ) {
        (Some("headless"), None) => qtile_wayland::check_headless(),
        (Some("nested"), None) => nested(),
        _ => Err("usage: probe headless|nested".into()),
    }
}
