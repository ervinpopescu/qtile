#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::{FRAME_INTERVAL, Headless};
use crate::{
    display::{
        State, step,
        tests::{Harness, Log},
    },
    render::{BACKGROUND_ARGB, BORDER_FOCUS_ARGB, BORDER_NORMAL_ARGB, Scene, window_rects},
    xdg::apply,
};
use calloop::EventLoop;
use qtile_core::{Core, Effect, OutputSize, WindowId, layout::Placement};
use rustix::fs::{MemfdFlags, memfd_create};
use smithay::{
    backend::renderer::gles::GlesRenderer,
    reexports::{
        wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel},
        wayland_server::Display,
    },
};
use std::{
    error::Error,
    io::Write,
    os::fd::AsFd,
    time::{Duration, Instant},
};
use wayland_client::{
    backend::WaylandError,
    protocol::{wl_buffer, wl_output, wl_shm, wl_shm_pool, wl_subsurface, wl_surface},
};

const RED: u32 = 0xffff_0000;
const GREEN: u32 = 0xff00_ff00;
const YELLOW: u32 = 0xffff_ff00;
const CYAN: u32 = 0xff00_aaaa;

pub(crate) struct Buf {
    _pool: wl_shm_pool::WlShmPool,
    pub(crate) wl: wl_buffer::WlBuffer,
}

struct Win {
    wl: wl_surface::WlSurface,
    xdg: xdg_surface::XdgSurface,
    _top: xdg_toplevel::XdgToplevel,
}

fn setup(w: i32, h: i32, logged: bool) -> (Display<State>, State, Headless, Log) {
    let size = OutputSize::new(w, h).unwrap();
    let display = Display::<State>::new().unwrap();
    let log = Log::default();
    let sink = logged.then(|| Box::new(log.clone()) as Box<dyn Write>);
    let (dh, core) = (display.handle(), Core::new(size));
    let state = State::new(&dh, "qtile-1".into(), size, core, sink).unwrap();
    (display, state, Headless::new(size).unwrap(), log)
}

fn place(x: i32, y: i32, border: u32, w: i32, h: i32) -> Placement {
    let size = OutputSize::new(w, h).unwrap();
    Placement { x, y, border, size }
}

fn make_buf(h: &Harness, w: i32, h_px: i32, pixels: &[u32], id: u32) -> Buf {
    let bytes: Vec<u8> = pixels.iter().flat_map(|p| p.to_le_bytes()).collect();
    let pool = h.pool_with(&bytes);
    let wl = pool.create_buffer(0, w, h_px, w * 4, wl_shm::Format::Argb8888, &h.qh, id);
    Buf { _pool: pool, wl }
}

pub(crate) fn solid_buf(h: &Harness, w: i32, h_px: i32, argb: u32, id: u32) -> Buf {
    let count = usize::try_from(w * h_px).unwrap();
    make_buf(h, w, h_px, &vec![argb; count], id)
}

fn map_win(
    h: &mut Harness,
    display: &mut Display<State>,
    state: &mut State,
    buf: &Buf,
    frame_id: Option<u32>,
) -> Result<Win, WaylandError> {
    let comp = h.probe.compositor.as_ref().unwrap();
    let wm = h.probe.wm_base.as_ref().unwrap();
    let wl = comp.create_surface(&h.qh, ());
    let xdg = wm.get_xdg_surface(&wl, &h.qh, ());
    let top = xdg.get_toplevel(&h.qh, ());
    wl.commit();
    h.sync(display, state)?;
    xdg.ack_configure(*h.probe.serials.last().unwrap());
    wl.attach(Some(&buf.wl), 0, 0);
    wl.damage_buffer(0, 0, i32::MAX, i32::MAX);
    if let Some(id) = frame_id {
        let _ = wl.frame(&h.qh, id);
    }
    wl.commit();
    h.sync(display, state)?;
    Ok(Win { wl, xdg, _top: top })
}

fn add_sub(
    h: &Harness,
    parent: &wl_surface::WlSurface,
    buf: &Buf,
    (x, y): (i32, i32),
) -> (wl_surface::WlSurface, wl_subsurface::WlSubsurface) {
    let comp = h.probe.compositor.as_ref().unwrap();
    let subc = h.probe.subcompositor.as_ref().unwrap();
    let child = comp.create_surface(&h.qh, ());
    let sub = subc.get_subsurface(&child, parent, &h.qh, ());
    sub.set_position(x, y);
    child.attach(Some(&buf.wl), 0, 0);
    child.damage_buffer(0, 0, i32::MAX, i32::MAX);
    (child, sub)
}

fn draw(
    h: &mut Harness,
    w: &Win,
    display: &mut Display<State>,
    state: &mut State,
    backend: &mut Headless,
) -> Result<bool, Box<dyn Error>> {
    w.wl.commit();
    h.sync(display, state)?;
    let damaged = backend.present(state)?;
    h.sync(display, state)?;
    Ok(damaged)
}

#[test]
fn renders_placement_borders_clipping_subsurface_and_z_order() -> Result<(), Box<dyn Error>> {
    // Ensure the shared scene stays usable by the GLES backend without an EGL context.
    let _ = Scene::render::<GlesRenderer>;

    let (mut display, mut state, mut backend, log) = setup(24, 20, true);
    assert!(backend.present(&mut state)?);
    assert_eq!(backend.pixel(0, 0)?, BACKGROUND_ARGB);
    assert_eq!(log.text(), "qtile: frame 1 0xff0f1217 0xff0f1217\n");

    let mut a = Harness::connect(&mut display, &mut state)?;
    let ba = solid_buf(&a, 8, 8, RED, 1);
    let wa = map_win(&mut a, &mut display, &mut state, &ba, None)?;
    let id1 = WindowId(1);
    let pa = place(4, 3, 2, 6, 5);
    apply(&mut state, &[Effect::Place(id1, pa)]);
    assert!(backend.present(&mut state)?);

    // Outer box is 4..14 x 3..12; content is 6..12 x 5..10; 8x8 buffer is clipped to content.
    for (x, y) in [(3, 3), (14, 7), (8, 12)] {
        assert_eq!(backend.pixel(x, y)?, BACKGROUND_ARGB, "outside ({x}, {y})");
    }
    for (x, y) in [(4, 3), (13, 3), (4, 7), (12, 7), (8, 10), (8, 11)] {
        assert_eq!(backend.pixel(x, y)?, BORDER_FOCUS_ARGB, "border ({x}, {y})");
    }
    for (x, y) in [(6, 5), (11, 9)] {
        assert_eq!(backend.pixel(x, y)?, RED, "content ({x}, {y})");
    }

    // Sync subsurface paints above its parent once the parent commits.
    let bc = solid_buf(&a, 2, 2, YELLOW, 2);
    let (child, sub) = add_sub(&a, &wa.wl, &bc, (1, 1));
    child.commit();
    assert!(draw(&mut a, &wa, &mut display, &mut state, &mut backend)?);
    assert_eq!((backend.pixel(7, 6)?, backend.pixel(6, 5)?), (YELLOW, RED));

    // Unset geometry follows the subsurface bbox; destroying wl_subsurface unmaps at once.
    sub.set_position(0, -2);
    assert!(draw(&mut a, &wa, &mut display, &mut state, &mut backend)?);
    assert_eq!((backend.pixel(6, 5)?, backend.pixel(6, 7)?), (YELLOW, RED));
    sub.destroy();
    a.sync(&mut display, &mut state)?;
    assert!(state.dirty);
    assert!(backend.present(&mut state)?);
    assert_eq!(backend.pixel(6, 5)?, RED);

    // Overlapping window B takes focus and sits above A; Raise + Focus brings A back on top.
    let mut b = Harness::connect(&mut display, &mut state)?;
    let bb = solid_buf(&b, 8, 8, CYAN, 1);
    let _wb = map_win(&mut b, &mut display, &mut state, &bb, None)?;
    let id2 = WindowId(2);
    let (show_a, place_b) = (
        Effect::Show(id1, pa),
        Effect::Place(id2, place(8, 6, 1, 6, 5)),
    );
    apply(&mut state, &[show_a, place_b, Effect::Focus(Some(id2))]);
    assert!(backend.present(&mut state)?);
    assert_eq!(backend.pixel(4, 3)?, BORDER_NORMAL_ARGB);
    assert_eq!(backend.pixel(8, 6)?, BORDER_FOCUS_ARGB);
    assert_eq!(backend.pixel(10, 8)?, CYAN);

    apply(&mut state, &[Effect::Raise(id1), Effect::Focus(Some(id1))]);
    assert!(backend.present(&mut state)?);
    assert_eq!(backend.pixel(4, 3)?, BORDER_FOCUS_ARGB);
    assert_eq!(backend.pixel(15, 6)?, BORDER_NORMAL_ARGB);
    assert_eq!(backend.pixel(10, 8)?, RED);
    Ok(())
}

#[test]
fn explicit_geometry_stays_clamped_until_reapplied_or_unmapped() -> Result<(), Box<dyn Error>> {
    let (mut display, mut state, mut backend, _log) = setup(12, 8, false);
    let mut a = Harness::connect(&mut display, &mut state)?;
    let (root, cb) = (solid_buf(&a, 8, 8, RED, 1), solid_buf(&a, 2, 2, YELLOW, 2));
    let w = map_win(&mut a, &mut display, &mut state, &root, None)?;
    let (child, sub) = add_sub(&a, &w.wl, &cb, (-4, 0));
    child.commit();
    w.xdg.set_window_geometry(-6, 0, 14, 8);
    assert!(draw(&mut a, &w, &mut display, &mut state, &mut backend)?);
    assert_eq!((backend.pixel(0, 0)?, backend.pixel(4, 0)?), (YELLOW, RED));
    // Removing the negative-offset child must not re-clamp or shift the root.
    sub.destroy();
    assert!(draw(&mut a, &w, &mut display, &mut state, &mut backend)?);
    assert_eq!(backend.pixel(0, 0)?, BACKGROUND_ARGB);
    assert_eq!((backend.pixel(4, 0)?, backend.pixel(11, 0)?), (RED, RED));
    // Re-applying the same geometry re-clamps; unmap resets to dynamic bbox.
    for (gx, x, want) in [(-6, 0, RED), (2, 6, BACKGROUND_ARGB)] {
        w.xdg.set_window_geometry(gx, 0, 14, 8);
        assert!(draw(&mut a, &w, &mut display, &mut state, &mut backend)?);
        assert_eq!(backend.pixel(x, 0)?, want);
    }
    w.wl.attach(None, 0, 0);
    w.wl.commit();
    w.wl.commit();
    a.sync(&mut display, &mut state)?;
    w.xdg.ack_configure(*a.probe.serials.last().unwrap());
    w.wl.attach(Some(&root.wl), 0, 0);
    w.wl.damage_buffer(0, 0, 8, 8);
    assert!(draw(&mut a, &w, &mut display, &mut state, &mut backend)?);
    assert_eq!(backend.pixel(6, 0)?, RED);
    Ok(())
}

#[test]
fn clipped_subsurface_defers_frame_callback_until_revealed() -> Result<(), Box<dyn Error>> {
    let (mut display, mut state, mut backend, _log) = setup(12, 8, false);
    let mut a = Harness::connect(&mut display, &mut state)?;
    let (root, cb) = (solid_buf(&a, 8, 8, RED, 1), solid_buf(&a, 2, 2, YELLOW, 2));
    let w = map_win(&mut a, &mut display, &mut state, &root, None)?;
    let (id, one) = (WindowId(1), [2].as_slice());
    apply(&mut state, &[Effect::Place(id, place(0, 0, 0, 6, 6))]);
    assert!(backend.present(&mut state)?);
    let (child, _sub) = add_sub(&a, &w.wl, &cb, (8, 0));
    let _ = (child.frame(&a.qh, 1), w.wl.frame(&a.qh, 2));
    child.commit();
    w.wl.commit();
    a.sync(&mut display, &mut state)?;
    // No-damage and damaged frames defer the clipped child until it is revealed.
    for (cw, dmg, want) in [(6, false, one), (7, true, one), (12, true, &[2, 1])] {
        apply(&mut state, &[Effect::Place(id, place(0, 0, 0, cw, 6))]);
        assert_eq!(backend.present(&mut state)?, dmg);
        a.sync(&mut display, &mut state)?;
        assert_eq!(a.probe.frames, want);
    }
    assert_eq!(backend.pixel(8, 0)?, YELLOW);
    Ok(())
}

#[test]
fn sync_subsurface_defers_pending_damage_and_frame() -> Result<(), Box<dyn Error>> {
    let (mut display, mut state, mut backend, _log) = setup(8, 8, false);
    let mut a = Harness::connect(&mut display, &mut state)?;
    let root = solid_buf(&a, 8, 8, CYAN, 1);
    let (red, green) = (solid_buf(&a, 2, 2, RED, 2), solid_buf(&a, 2, 2, GREEN, 3));
    let w = map_win(&mut a, &mut display, &mut state, &root, None)?;
    let (child, _sub) = add_sub(&a, &w.wl, &red, (0, 0));
    child.commit();
    // Stage B (both damage kinds and frame callback) before committing child again.
    child.attach(Some(&green.wl), 0, 0);
    child.damage_buffer(0, 0, 1, 2);
    child.damage(1, 0, 1, 2);
    let _ = child.frame(&a.qh, 1);
    for want in [true, false] {
        let dmg = draw(&mut a, &w, &mut display, &mut state, &mut backend)?;
        assert_eq!(dmg, want);
        assert_eq!((backend.pixel(0, 0)?, backend.pixel(1, 0)?), (RED, RED));
    }
    let early = a.probe.frames.clone();
    child.commit();
    let dmg = draw(&mut a, &w, &mut display, &mut state, &mut backend)?;
    let px = (backend.pixel(0, 0)?, backend.pixel(1, 0)?);
    assert_eq!((early, dmg, px), (vec![], true, (GREEN, GREEN)));
    assert_eq!(a.probe.frames, [1]);
    Ok(())
}

#[test]
fn damaged_frame_updates_pixels_releases_buffers_and_fires_callbacks() -> Result<(), Box<dyn Error>>
{
    let (mut display, mut state, mut backend, log) = setup(16, 16, true);
    assert!(backend.present(&mut state)?);

    let mut a = Harness::connect(&mut display, &mut state)?;
    let b1 = solid_buf(&a, 16, 16, RED, 1);
    let w = map_win(&mut a, &mut display, &mut state, &b1, Some(1))?;
    assert!(a.probe.frames.is_empty(), "no callback before presentation");
    assert!(a.probe.released.is_empty());

    assert!(backend.present(&mut state)?);
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.probe.frames, [1]);
    assert_eq!((backend.pixel(4, 4)?, backend.pixel(8, 8)?), (RED, RED));

    let b2 = solid_buf(&a, 16, 16, GREEN, 2);
    w.wl.attach(Some(&b2.wl), 0, 0);
    w.wl.damage_buffer(0, 0, 16, 16);
    let _ = w.wl.frame(&a.qh, 2);
    assert!(draw(&mut a, &w, &mut display, &mut state, &mut backend)?);
    assert_eq!(a.probe.released, [1]);
    assert_eq!(a.probe.frames, [1, 2]);
    assert_eq!((backend.pixel(4, 4)?, backend.pixel(8, 8)?), (GREEN, GREEN));

    // Damage outside the two sample points redraws without logging a duplicate frame line.
    let mut pixels = vec![GREEN; 16 * 16];
    *pixels.first_mut().unwrap() = YELLOW;
    let b3 = make_buf(&a, 16, 16, &pixels, 3);
    w.wl.attach(Some(&b3.wl), 0, 0);
    w.wl.damage_buffer(0, 0, 1, 1);
    let before = log.text();
    assert!(draw(&mut a, &w, &mut display, &mut state, &mut backend)?);
    assert_eq!(backend.pixel(0, 0)?, YELLOW);
    assert_eq!(a.probe.released, [1, 2]);
    assert_eq!(log.text(), before);

    // Detaching releases the final buffer and restores the background.
    w.wl.attach(None, 0, 0);
    assert!(draw(&mut a, &w, &mut display, &mut state, &mut backend)?);
    assert_eq!(a.probe.released, [1, 2, 3]);
    assert_eq!(backend.pixel(4, 4)?, BACKGROUND_ARGB);
    assert_eq!(
        log.text(),
        "qtile: frame 1 0xff0f1217 0xff0f1217\n\
         qtile: map 1\n\
         qtile: frame 2 0xffff0000 0xffff0000\n\
         qtile: frame 3 0xff00ff00 0xff00ff00\n\
         qtile: remove 1\n\
         qtile: frame 5 0xff0f1217 0xff0f1217\n"
    );
    Ok(())
}

#[test]
fn hidden_surface_and_disconnect_restore_background_silently() -> Result<(), Box<dyn Error>> {
    let (mut display, mut state, mut backend, log) = setup(16, 16, false);
    assert!(backend.present(&mut state)?);

    let mut a = Harness::connect(&mut display, &mut state)?;
    let peer = a.peer.clone();
    let b1 = solid_buf(&a, 16, 16, RED, 1);
    let w = map_win(&mut a, &mut display, &mut state, &b1, None)?;
    let id1 = WindowId(1);
    assert!(backend.present(&mut state)?);
    assert_eq!(backend.pixel(8, 8)?, RED);

    apply(&mut state, &[Effect::Hide(id1)]);
    assert!(backend.present(&mut state)?);
    assert_eq!(backend.pixel(8, 8)?, BACKGROUND_ARGB);

    // Commits on a hidden window still release replaced buffers but skip redraws and callbacks.
    let b2 = solid_buf(&a, 16, 16, GREEN, 2);
    w.wl.attach(Some(&b2.wl), 0, 0);
    w.wl.damage_buffer(0, 0, 16, 16);
    let _ = w.wl.frame(&a.qh, 1);
    w.wl.commit();
    a.sync(&mut display, &mut state)?;
    assert!(!state.dirty);
    assert!(!backend.present(&mut state)?);
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.probe.released, [1]);
    assert!(a.probe.frames.is_empty());
    assert_eq!(backend.pixel(8, 8)?, BACKGROUND_ARGB);

    apply(&mut state, &[Effect::Show(id1, place(0, 0, 0, 16, 16))]);
    assert!(backend.present(&mut state)?);
    a.sync(&mut display, &mut state)?;
    assert_eq!(backend.pixel(8, 8)?, GREEN);
    assert_eq!(a.probe.frames, [1]);

    drop((b1, b2, w, a));
    step(&mut display, &mut state)?;
    assert!(state.dirty);
    assert!(backend.present(&mut state)?);
    assert_eq!(backend.pixel(8, 8)?, BACKGROUND_ARGB);
    assert_eq!(state.windows.len(), 0);
    assert_eq!(peer.strong_count(), 0);
    assert!(log.text().is_empty());
    Ok(())
}

#[test]
fn zero_size_and_tiny_bounds_are_safe() -> Result<(), Box<dyn Error>> {
    for (w, h) in [(0, 0), (0, 4), (4, 0), (-3, 8)] {
        assert_eq!(OutputSize::new(w, h), None);
        let rects = window_rects(place(0, 0, 2, 4, 4), (w, h));
        assert_eq!(rects, (None, [None; 4]));
    }
    for p in [
        place(0, 0, u32::MAX, 1, 1),
        place(i32::MAX, i32::MAX, u32::MAX, 1, 1),
        place(i32::MIN, i32::MIN, u32::MAX, 1, 1),
    ] {
        let (content, strips) = window_rects(p, (8, 8));
        for rect in content.into_iter().chain(strips.into_iter().flatten()) {
            assert!(rect.loc.x >= 0 && rect.loc.y >= 0);
            assert!(rect.size.w > 0 && rect.size.h > 0);
            assert!(rect.loc.x + rect.size.w <= 8 && rect.loc.y + rect.size.h <= 8);
        }
    }

    let (mut display, mut state, mut backend, _log) = setup(1, 1, true);
    assert!(backend.present(&mut state)?);
    let mut a = Harness::connect(&mut display, &mut state)?;
    let mut pixels = vec![RED; 8 * 8];
    *pixels.get_mut(2).unwrap() = GREEN;
    let buf = make_buf(&a, 8, 8, &pixels, 1);
    let w = map_win(&mut a, &mut display, &mut state, &buf, None)?;
    let id1 = WindowId(1);
    for (p, want) in [
        (place(0, 0, 0, 1, 1), RED),
        (place(0, 0, 10, 1, 1), BORDER_FOCUS_ARGB),
        (place(-2, -2, 0, 4, 4), RED),
        (place(100, 100, 2, 1, 1), BACKGROUND_ARGB),
    ] {
        apply(&mut state, &[Effect::Place(id1, p)]);
        assert!(backend.present(&mut state)?);
        assert_eq!(backend.pixel(0, 0)?, want);
    }

    apply(&mut state, &[Effect::Place(id1, place(0, 0, 0, 1, 1))]);
    for (gx, gy, gw, gh, want) in [
        (i32::MIN, i32::MIN, 1, 1, RED),
        (2, 0, 4, 4, GREEN),
        (i32::MAX, i32::MAX, 1, 1, RED),
        (-4, -4, 6, 6, RED),
    ] {
        w.xdg.set_window_geometry(gx, gy, gw, gh);
        let _ = draw(&mut a, &w, &mut display, &mut state, &mut backend)?;
        assert_eq!(backend.pixel(0, 0)?, want);
    }
    assert!(backend.pixel(1, 0).is_err());

    let mut bad = Harness::connect(&mut display, &mut state)?;
    let bad_pool = bad.pool(16);
    let _ = bad_pool.create_buffer(0, 0, 0, 0, wl_shm::Format::Argb8888, &bad.qh, 1);
    let bad_err = bad.sync(&mut display, &mut state);
    assert!(matches!(bad_err, Err(WaylandError::Protocol(_))));
    a.sync(&mut display, &mut state)?;

    // A truncated SHM pool faults during render, kills only that client, and gets reaped at once.
    let mut trunc = Harness::connect(&mut display, &mut state)?;
    let empty_fd = memfd_create(c"qtile-empty-shm", MemfdFlags::CLOEXEC).unwrap();
    let shm = trunc.probe.shm.as_ref().unwrap();
    let pool = shm.create_pool(empty_fd.as_fd(), 4, &trunc.qh, ());
    let wl = pool.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, &trunc.qh, 1);
    let tbuf = Buf { _pool: pool, wl };
    let trunc_peer = trunc.peer.clone();
    let _tw = map_win(&mut trunc, &mut display, &mut state, &tbuf, None)?;
    assert!(!backend.present(&mut state)?);
    step(&mut display, &mut state)?;
    assert_eq!(state.core.members(), [id1]);
    assert_eq!(state.xdg.toplevel_surfaces().len(), 1);
    assert!(state.dirty);
    assert!(backend.present(&mut state)?);
    assert_eq!(backend.pixel(0, 0)?, RED);
    let read_err = trunc.queue.prepare_read().unwrap().read();
    let invalid_fd = u32::from(wl_shm::Error::InvalidFd);
    let ok = matches!(&read_err, Err(WaylandError::Protocol(e)) if e.code == invalid_fd);
    assert!(ok, "expected InvalidFd protocol error, got {read_err:?}");
    drop((_tw, tbuf, trunc));
    assert_eq!(trunc_peer.strong_count(), 0);
    a.sync(&mut display, &mut state)?;
    Ok(())
}

#[test]
fn pixman_overflow_skips_surface_and_keeps_peer_alive() -> Result<(), Box<dyn Error>> {
    use wl_output::Transform as T;
    let (mut display, mut state, mut backend, _log) = setup(800, 100, false);
    assert!(backend.present(&mut state)?);
    let mut good = Harness::connect(&mut display, &mut state)?;
    let gb = solid_buf(&good, 4, 4, RED, 1);
    let gw = map_win(&mut good, &mut display, &mut state, &gb, None)?;
    let mut bad = Harness::connect(&mut display, &mut state)?;
    let scaled = solid_buf(&bad, 82, 82, GREEN, 1);
    let wide = solid_buf(&bad, 32_800, 1, GREEN, 2);
    let bw = map_win(&mut bad, &mut display, &mut state, &scaled, None)?;
    let cases = [
        (&scaled, 82, T::Normal, place(400, 0, 0, 1, 1)),
        (&wide, 1, T::Flipped, place(0, 0, 0, 800, 1)),
        (&wide, 1, T::Flipped, place(0, 0, 0, 1, 1)),
        (&wide, 1, T::Flipped270, place(0, -32_700, 0, 1, 32_800)),
    ];
    for (tag, (buf, scale, tf, p)) in (1u32..).zip(cases) {
        bw.wl.set_buffer_scale(scale);
        bw.wl.set_buffer_transform(tf);
        bw.wl.attach(Some(&buf.wl), 0, 0);
        bw.wl.damage_buffer(0, 0, i32::MAX, i32::MAX);
        bw.wl.commit();
        let _ = gw.wl.frame(&good.qh, tag);
        gw.wl.commit();
        bad.sync(&mut display, &mut state)?;
        good.sync(&mut display, &mut state)?;
        let show_good = Effect::Show(WindowId(1), place(10, 10, 0, 4, 4));
        apply(&mut state, &[show_good, Effect::Show(WindowId(2), p)]);
        let _ = backend.present(&mut state)?;
        good.sync(&mut display, &mut state)?;
        let px = backend.pixel(p.x.max(0), p.y.max(0))?;
        assert_eq!(px, BACKGROUND_ARGB, "case {tag}");
        assert_eq!(backend.pixel(10, 10)?, RED, "case {tag}");
        assert_eq!(good.probe.frames.last(), Some(&tag), "case {tag}");
    }
    Ok(())
}

#[test]
fn idle_and_timer_prevent_redraws_and_callback_storms() -> Result<(), Box<dyn Error>> {
    let (mut display, mut state, mut backend, _log) = setup(8, 8, false);
    let mut events = EventLoop::<bool>::try_new()?;
    let handle = events.handle();
    assert!(backend.present(&mut state)?);
    assert_eq!(backend.seq(), 1);

    let mut tick = false;
    assert!(!backend.schedule(&handle, state.dirty, |t| *t = true)?);
    assert!(!backend.present(&mut state)?);
    events.dispatch(Some(Duration::from_millis(25)), &mut tick)?;
    assert!(!tick);
    assert_eq!(backend.seq(), 1);

    let mut a = Harness::connect(&mut display, &mut state)?;
    let buf = solid_buf(&a, 8, 8, RED, 1);
    let w = map_win(&mut a, &mut display, &mut state, &buf, None)?;
    assert!(backend.present(&mut state)?);
    assert_eq!(backend.seq(), 2);

    // Two damage-less frame requests coalesce into one timer tick and skip repainting.
    let _ = w.wl.frame(&a.qh, 1);
    w.wl.commit();
    a.sync(&mut display, &mut state)?;
    let armed_at = Instant::now();
    assert!(backend.schedule(&handle, state.dirty, |t| *t = true)?);
    let _ = w.wl.frame(&a.qh, 2);
    w.wl.commit();
    a.sync(&mut display, &mut state)?;
    assert!(!backend.schedule(&handle, state.dirty, |t| *t = true)?);

    events.dispatch(Some(Duration::ZERO), &mut tick)?;
    assert!(
        !tick || armed_at.elapsed() >= FRAME_INTERVAL,
        "frame timer must not fire before FRAME_INTERVAL"
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    while !tick && Instant::now() < deadline {
        events.dispatch(Some(Duration::from_millis(50)), &mut tick)?;
    }
    assert!(tick && armed_at.elapsed() >= FRAME_INTERVAL);
    assert!(!backend.on_tick(&mut state)?);
    assert_eq!(backend.seq(), 2);
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.probe.frames, [1, 2]);
    assert!(!backend.schedule(&handle, state.dirty, |t| *t = true)?);

    // Re-requesting a frame immediately after done waits for the next timer interval.
    tick = false;
    let _ = w.wl.frame(&a.qh, 3);
    w.wl.commit();
    a.sync(&mut display, &mut state)?;
    let rearmed_at = Instant::now();
    assert!(backend.schedule(&handle, state.dirty, |t| *t = true)?);
    events.dispatch(Some(Duration::ZERO), &mut tick)?;
    assert!(!tick || rearmed_at.elapsed() >= FRAME_INTERVAL);
    assert_eq!(a.probe.frames, [1, 2]);
    Ok(())
}

#[test]
fn cursor_animation_timer_does_not_block_frame_schedule() -> Result<(), Box<dyn Error>> {
    let (_display, mut state, mut backend, _log) = setup(8, 8, false);
    assert!(backend.present(&mut state)?);
    let mut events = EventLoop::<(bool, bool)>::try_new()?;
    let handle = events.handle();
    let mut fired = (false, false);

    assert!(backend.schedule_after(&handle, Duration::from_millis(500), |f| f.1 = true)?);
    assert!(!backend.schedule_after(&handle, Duration::from_millis(500), |f| f.1 = true)?);
    assert!(backend.schedule(&handle, true, |f| f.0 = true)?);
    assert!(!backend.schedule(&handle, true, |f| f.0 = true)?);

    let deadline = Instant::now() + Duration::from_millis(250);
    while !fired.0 && Instant::now() < deadline {
        events.dispatch(Some(Duration::from_millis(20)), &mut fired)?;
    }
    assert!(fired.0 && !fired.1);
    assert!(!backend.on_tick(&mut state)?);
    // Normal tick must not clear the still-pending cursor animation timer.
    assert!(!backend.schedule_after(&handle, Duration::from_millis(500), |f| f.1 = true)?);
    assert!(!backend.on_anim_tick(&mut state)?);
    assert!(backend.schedule_after(&handle, Duration::from_millis(500), |f| f.1 = true)?);
    Ok(())
}

#[test]
fn multi_output_headless_renders_each_output_locally() -> Result<(), Box<dyn Error>> {
    let size = OutputSize::new(8, 8).unwrap();
    let mut display = Display::<State>::new()?;
    let mut state = State::new_with_outputs(
        &display.handle(),
        "qtile-1".into(),
        &[size, size],
        Core::new(size),
        None,
    )?;
    let mut backend = Headless::new_for(&state.outputs)?;
    assert!(backend.present(&mut state)?);
    let mut a = Harness::connect(&mut display, &mut state)?;
    let red = solid_buf(&a, 8, 8, RED, 1);
    let _w1 = map_win(&mut a, &mut display, &mut state, &red, None)?;
    let mut b = Harness::connect(&mut display, &mut state)?;
    let green = solid_buf(&b, 8, 8, GREEN, 1);
    let _w2 = map_win(&mut b, &mut display, &mut state, &green, None)?;
    apply(
        &mut state,
        &[
            Effect::Show(WindowId(1), place(0, 0, 0, 8, 8)),
            Effect::Show(WindowId(2), place(8, 0, 0, 8, 8)),
        ],
    );
    assert!(backend.present(&mut state)?);
    assert_eq!(backend.output_pixel(0, 4, 4)?, RED);
    assert_eq!(backend.output_pixel(1, 4, 4)?, GREEN);

    // Truncated SHM fault on output 0 must not abort rendering output 1.
    let mut trunc = Harness::connect(&mut display, &mut state)?;
    let empty_fd = memfd_create(c"qtile-empty-shm-multi", MemfdFlags::CLOEXEC).unwrap();
    let pool = trunc
        .probe
        .shm
        .as_ref()
        .unwrap()
        .create_pool(empty_fd.as_fd(), 4, &trunc.qh, ());
    let wl = pool.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, &trunc.qh, 1);
    let tbuf = Buf { _pool: pool, wl };
    let _tw = map_win(&mut trunc, &mut display, &mut state, &tbuf, None)?;
    apply(
        &mut state,
        &[
            Effect::Show(WindowId(3), place(0, 0, 0, 4, 4)),
            Effect::Place(WindowId(2), place(8, 0, 0, 8, 8)),
        ],
    );
    let _ = backend.present(&mut state)?;
    assert_eq!(backend.output_pixel(1, 4, 4)?, GREEN);
    Ok(())
}

#[test]
fn scaled_and_rotated_outputs_clip_in_logical_coordinates() -> Result<(), Box<dyn Error>> {
    use smithay::output::Scale;
    use smithay::utils::Transform;

    // Two adjacent 16x16 physical outputs at scale=2.0 -> 8x8 logical each at (0,0) and (8,0).
    let phys = OutputSize::new(16, 16).unwrap();
    let mut display = Display::<State>::new()?;
    let mut state = State::new_with_outputs(
        &display.handle(),
        "qtile-1".into(),
        &[phys, phys],
        Core::new(OutputSize::new(8, 8).unwrap()),
        None,
    )?;
    let [out1_e, out2_e] = state.outputs.entries() else {
        return Err("expected two outputs".into());
    };
    let (out1, out2) = (out1_e.id, out2_e.id);
    state
        .outputs
        .configure(out1, None, Some(Scale::Integer(2)), None, Some((0, 0)));
    state
        .outputs
        .configure(out2, None, Some(Scale::Integer(2)), None, Some((8, 0)));
    state.sync_outputs();
    let mut backend = Headless::new_for(&state.outputs)?;

    let mut a = Harness::connect(&mut display, &mut state)?;
    let red = solid_buf(&a, 16, 16, RED, 1);
    let w1 = map_win(&mut a, &mut display, &mut state, &red, None)?;
    w1.wl.set_buffer_scale(2);
    w1.wl.attach(Some(&red.wl), 0, 0);
    w1.wl.damage_buffer(0, 0, 16, 16);
    w1.wl.commit();
    a.sync(&mut display, &mut state)?;
    let mut b = Harness::connect(&mut display, &mut state)?;
    let green = solid_buf(&b, 16, 16, GREEN, 1);
    let w2 = map_win(&mut b, &mut display, &mut state, &green, None)?;
    w2.wl.set_buffer_scale(2);
    w2.wl.attach(Some(&green.wl), 0, 0);
    w2.wl.damage_buffer(0, 0, 16, 16);
    w2.wl.commit();
    b.sync(&mut display, &mut state)?;
    apply(
        &mut state,
        &[
            Effect::Show(WindowId(1), place(0, 0, 0, 8, 8)),
            Effect::Show(WindowId(2), place(8, 0, 0, 8, 8)),
        ],
    );
    assert!(backend.present(&mut state)?);
    // Output 0 must contain only RED (no bleed from window 2 at logical x=8).
    assert_eq!(backend.output_pixel(0, 15, 8)?, RED);
    assert_eq!(backend.output_pixel(1, 0, 8)?, GREEN);
    assert_eq!(backend.output_pixel(1, 15, 8)?, GREEN);

    // Transform::_90 on 24x16 physical gives 16x24 logical; bottom rows (16..24) must render.
    let rot_phys = OutputSize::new(24, 16).unwrap();
    let mut rdisp = Display::<State>::new()?;
    let mut rstate = State::new_with_outputs(
        &rdisp.handle(),
        "qtile-1".into(),
        &[rot_phys],
        Core::new(OutputSize::new(16, 24).unwrap()),
        None,
    )?;
    let rid = rstate
        .outputs
        .entries()
        .first()
        .ok_or("missing rot out")?
        .id;
    rstate.outputs.configure(
        rid,
        None,
        Some(Scale::Integer(1)),
        Some(Transform::_90),
        None,
    );
    rstate.sync_outputs();
    let mut rbackend = Headless::new_for(&rstate.outputs)?;
    let mut c = Harness::connect(&mut rdisp, &mut rstate)?;
    let mut px = vec![RED; 16 * 16];
    px.extend(vec![YELLOW; 16 * 8]);
    let split = make_buf(&c, 16, 24, &px, 1);
    let _w3 = map_win(&mut c, &mut rdisp, &mut rstate, &split, None)?;
    apply(
        &mut rstate,
        &[Effect::Show(WindowId(1), place(0, 0, 0, 16, 24))],
    );
    assert!(rbackend.present(&mut rstate)?);
    let ends = [
        rbackend.output_pixel(0, 1, 8)?,
        rbackend.output_pixel(0, 22, 8)?,
    ];
    assert!(
        ends == [RED, YELLOW] || ends == [YELLOW, RED],
        "rotated logical rows clipped: {ends:08x?}"
    );
    Ok(())
}
