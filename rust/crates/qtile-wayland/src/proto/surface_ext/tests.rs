#![allow(clippy::unwrap_used, clippy::expect_used)]
use crate::display::{
    State,
    tests::{Harness, setup_with},
};
use crate::{
    headless::{
        Headless,
        tests::{Buf, solid_buf},
    },
    outputs::OutputSpec,
};
use qtile_core::{Core, Effect, Event, LockState, OutputSize, WindowId, layout::Placement};
use smithay::{
    backend::input::ButtonState,
    input::pointer::{ButtonEvent, CursorImageStatus, MotionEvent},
    output::Scale,
    reexports::{
        wayland_protocols::{
            wp::viewporter::client::wp_viewport::WpViewport,
            xdg::shell::client::{
                xdg_popup::XdgPopup, xdg_surface::XdgSurface, xdg_toplevel::XdgToplevel,
            },
        },
        wayland_protocols_wlr::layer_shell::v1::client::{
            zwlr_layer_shell_v1::Layer, zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        },
        wayland_server::Display,
    },
    utils::{ClockSource, Monotonic, SERIAL_COUNTER},
    wayland::selection::data_device::ClientDndGrabHandler,
};
use wayland_client::{
    backend::WaylandError,
    protocol::{wl_shm::Format, wl_subsurface::WlSubsurface, wl_surface::WlSurface},
};

#[test]
fn globals_scale_presentation_and_viewport() {
    let size = OutputSize::new(800, 600).unwrap();
    let (mut d, mut st) = setup_with(Core::new(size), None);
    let mut hl = Headless::new_for(&st.outputs).unwrap();
    let mut h = Harness::connect(&mut d, &mut st).unwrap();
    let (p, qh) = (&h.probe, h.qh.clone());
    let expected = [
        ("wp_presentation", 2),
        ("wp_viewporter", 1),
        ("wp_fractional_scale_manager_v1", 1),
        ("wp_single_pixel_buffer_manager_v1", 1),
        ("wp_alpha_modifier_v1", 1),
    ];
    assert!(
        expected
            .iter()
            .all(|&(n, v)| p.global_version(n) == Some(v))
    );
    assert_eq!(p.global_version("zwp_linux_dmabuf_v1"), None);
    assert_eq!(p.clock_id, Some(Monotonic::ID as u32));

    let surf = p.compositor.as_ref().unwrap().create_surface(&qh, ());
    let _fs = p
        .frac
        .as_ref()
        .unwrap()
        .get_fractional_scale(&surf, &qh, ());
    let xdg = p.wm_base.as_ref().unwrap().get_xdg_surface(&surf, &qh, ());
    let _top = xdg.get_toplevel(&qh, ());
    let pres = p.pres.as_ref().unwrap().clone();
    let pool = h.pool(32);
    let b1 = pool.create_buffer(0, 2, 2, 8, Format::Argb8888, &qh, 1);
    let b2 = pool.create_buffer(16, 2, 2, 8, Format::Argb8888, &qh, 2);
    surf.commit();
    h.sync(&mut d, &mut st).unwrap();
    assert_eq!(h.probe.frac_scales, [120]);
    xdg.ack_configure(*h.probe.serials.last().unwrap());

    let send = |buf: Option<&_>| {
        if let Some(b) = buf {
            surf.attach(Some(b), 0, 0);
            surf.damage_buffer(0, 0, 2, 2);
        }
        let _fb = pres.feedback(&surf, &qh, ());
        surf.commit();
    };
    let step = |h: &mut Harness, d: &mut _, st: &mut _, hl: Option<&mut Headless>| {
        h.sync(d, st).unwrap();
        if let Some(hl) = hl {
            let _ = hl.present(st).unwrap();
            h.sync(d, st).unwrap();
        }
        std::mem::take(&mut h.probe.fb_events)
    };
    send(Some(&b1));
    assert_eq!(
        step(&mut h, &mut d, &mut st, Some(&mut hl)),
        ["sync", "presented"]
    );
    assert!(step(&mut h, &mut d, &mut st, Some(&mut hl)).is_empty());
    send(None);
    send(Some(&b2));
    let got = step(&mut h, &mut d, &mut st, Some(&mut hl));
    assert_eq!(got, ["discarded", "sync", "presented"]);
    let out = st.outputs.primary_id().unwrap();
    st.outputs
        .configure(out, None, Some(Scale::Fractional(1.25)), None, None);
    st.sync_outputs();
    h.sync(&mut d, &mut st).unwrap();
    assert_eq!(h.probe.frac_scales.last(), Some(&150));
    st.outputs.set_power(out, false, true);
    send(Some(&b1));
    assert_eq!(step(&mut h, &mut d, &mut st, Some(&mut hl)), ["discarded"]);
    st.outputs.set_power(out, true, false);
    let _ = st.core.handle(Event::SessionLock(LockState::Locked));
    send(Some(&b2));
    assert_eq!(step(&mut h, &mut d, &mut st, None), ["discarded"]);
    let _ = st.core.handle(Event::SessionLock(LockState::Unlocked));
    send(None);
    h.sync(&mut d, &mut st).unwrap();
    assert!(st.remove_output(out));
    assert_eq!(step(&mut h, &mut d, &mut st, None), ["discarded"]);
    let mut spec = OutputSpec::new("out-2".into(), "Headless", size);
    spec.scale = Scale::Integer(2);
    st.add_output(spec);
    h.sync(&mut d, &mut st).unwrap();
    assert_eq!(h.probe.frac_scales.last(), Some(&240));
    let mut bad = Harness::connect(&mut d, &mut st).unwrap();
    let bp = &bad.probe;
    let bs = bp.compositor.as_ref().unwrap().create_surface(&bad.qh, ());
    bp.vp
        .as_ref()
        .unwrap()
        .get_viewport(&bs, &bad.qh, ())
        .set_source(-2.0, 0.0, 0.0, 10.0);
    assert!(matches!(
        bad.sync(&mut d, &mut st),
        Err(WaylandError::Protocol(_))
    ));
    h.probe
        .vp
        .as_ref()
        .unwrap()
        .get_viewport(&surf, &qh, ())
        .set_destination(100, 100);
    assert!(h.sync(&mut d, &mut st).is_ok());
}

const RED: u32 = 0xffff_0000;
const GREEN: u32 = 0xff00_ff00;
const BLUE: u32 = 0xff00_00ff;

/// One 800x600 output and one mapped toplevel, driven through the real protocol.
struct Rig {
    h: Harness,
    d: Display<State>,
    st: State,
    hl: Headless,
    win: WlSurface,
    xdg: XdgSurface,
    _top: XdgToplevel,
    bufs: Vec<Buf>,
}

impl Rig {
    fn new(scale: f64) -> Self {
        let (mut d, mut st) = setup_with(Core::new(OutputSize::new(800, 600).unwrap()), None);
        let id = st.outputs.primary_id().unwrap();
        st.outputs
            .configure(id, None, Some(Scale::Fractional(scale)), None, None);
        st.sync_outputs();
        let hl = Headless::new_for(&st.outputs).unwrap();
        let h = Harness::connect(&mut d, &mut st).unwrap();
        let win = h.probe.compositor.as_ref().unwrap();
        let win = win.create_surface(&h.qh, ());
        let wm = h.probe.wm_base.as_ref().unwrap();
        let xdg = wm.get_xdg_surface(&win, &h.qh, ());
        let _top = xdg.get_toplevel(&h.qh, ());
        let bufs = Vec::new();
        let mut r = Self {
            h,
            d,
            st,
            hl,
            win,
            xdg,
            _top,
            bufs,
        };
        r.win.commit();
        r.sync();
        r.xdg.ack_configure(*r.h.probe.serials.last().unwrap());
        r.paint(&r.win.clone(), 40, RED);
        r.win.commit();
        r.sync();
        r.place(0);
        r
    }

    fn sync(&mut self) {
        self.h.sync(&mut self.d, &mut self.st).unwrap();
    }

    /// Sync without rendering a frame and return feedback events since the last call.
    fn take_fb(&mut self) -> Vec<&'static str> {
        self.sync();
        let mut events = std::mem::take(&mut self.h.probe.fb_events);
        events.retain(|e| *e != "sync");
        events
    }

    /// Render one frame and return the feedback events since the last call.
    fn frame(&mut self) -> Vec<&'static str> {
        self.sync();
        let _ = self.hl.present(&mut self.st).unwrap();
        self.take_fb()
    }

    fn place(&mut self, x: i32) {
        let size = OutputSize::new(40, 40).unwrap();
        let p = Placement {
            x,
            y: 0,
            border: 0,
            size,
        };
        crate::xdg::apply(&mut self.st, &[Effect::Place(WindowId(1), p)]);
        self.sync();
    }

    fn surface(&self) -> WlSurface {
        let comp = self.h.probe.compositor.as_ref().unwrap();
        comp.create_surface(&self.h.qh, ())
    }

    fn sub(&self, x: i32) -> (WlSurface, WlSubsurface) {
        let child = self.surface();
        let comp = self.h.probe.subcompositor.as_ref().unwrap();
        let sub = comp.get_subsurface(&child, &self.win, &self.h.qh, ());
        sub.set_position(x, 0);
        (child, sub)
    }

    fn paint(&mut self, s: &WlSurface, px: i32, argb: u32) {
        let buf = solid_buf(&self.h, px, px, argb, 90);
        s.attach(Some(&buf.wl), 0, 0);
        s.damage_buffer(0, 0, px, px);
        self.bufs.push(buf);
    }

    fn feedback(&self, s: &WlSurface) {
        let pres = self.h.probe.pres.as_ref().unwrap();
        let _ = pres.feedback(s, &self.h.qh, ());
    }

    fn viewport(&self, s: &WlSurface) -> WpViewport {
        let vp = self.h.probe.vp.as_ref().unwrap();
        vp.get_viewport(s, &self.h.qh, ())
    }

    fn track_scale(&self, s: &WlSurface) {
        let frac = self.h.probe.frac.as_ref().unwrap();
        let _ = frac.get_fractional_scale(s, &self.h.qh, ());
    }

    fn scale(&mut self) -> Option<u32> {
        self.sync();
        self.h.probe.frac_scales.last().copied()
    }

    fn px(&mut self, x: i32, y: i32) -> u32 {
        self.hl.pixel(x, y).unwrap()
    }

    fn add_output(&mut self, x: i32, scale: f64) {
        let size = OutputSize::new(800, 600).unwrap();
        let mut spec = OutputSpec::new("out-2".into(), "Headless", size);
        spec.location = (x, 0);
        spec.scale = Scale::Fractional(scale);
        self.st.add_output(spec);
        self.sync();
        self.sync();
    }

    fn layer(&mut self, output: usize) -> (WlSurface, ZwlrLayerSurfaceV1) {
        let s = self.surface();
        let shell = self.h.probe.layer_shell.as_ref().unwrap();
        let out = self.h.probe.wl_outputs.get(output).map(|o| &o.1);
        let ls = shell.get_layer_surface(&s, out, Layer::Top, "t".into(), &self.h.qh, ());
        ls.set_size(40, 40);
        s.commit();
        self.sync();
        ls.ack_configure(*self.h.probe.layer_serials.last().unwrap());
        self.paint(&s, 40, GREEN);
        s.commit();
        self.sync();
        (s, ls)
    }

    /// Map a 20x20 popup under an xdg surface or a layer surface, optionally grabbing the seat.
    fn popup_on(
        &mut self,
        parent: Option<&XdgSurface>,
        layer: Option<&ZwlrLayerSurfaceV1>,
        grab: bool,
    ) -> (WlSurface, XdgSurface, XdgPopup) {
        let wm = self.h.probe.wm_base.as_ref().unwrap();
        let pos = wm.create_positioner(&self.h.qh, ());
        pos.set_size(20, 20);
        pos.set_anchor_rect(0, 0, 10, 10);
        let s = self.surface();
        let xdg = wm.get_xdg_surface(&s, &self.h.qh, ());
        let popup = xdg.get_popup(parent, &pos, &self.h.qh, ());
        if let Some(layer) = layer {
            layer.get_popup(&popup);
        }
        if grab {
            popup.grab(self.h.probe.seat.as_ref().unwrap(), 0);
        }
        self.track_scale(&s);
        s.commit();
        self.sync();
        xdg.ack_configure(*self.h.probe.serials.last().unwrap());
        self.paint(&s, 20, GREEN);
        s.commit();
        self.sync();
        (s, xdg, popup)
    }

    /// Map a 20x20 popup of the toplevel, or of `layer` if given.
    fn popup(&mut self, layer: Option<&ZwlrLayerSurfaceV1>) -> WlSurface {
        let parent = layer.is_none().then(|| self.xdg.clone());
        self.popup_on(parent.as_ref(), layer, false).0
    }

    fn disable_output(&mut self, idx: usize) {
        let id = self.st.outputs.entries().get(idx).unwrap().id;
        let dh = self.st.display.clone();
        self.st.outputs.set_enabled(&dh, id, false);
        self.st.sync_outputs();
    }
}

#[test]
fn popup_feedback_is_presented_until_its_root_hides() {
    let mut r = Rig::new(1.0);
    let popup = r.popup(None);
    r.frame();
    r.paint(&popup, 20, BLUE);
    r.feedback(&popup);
    popup.commit();
    assert_eq!(r.frame(), ["presented"]);
    crate::xdg::apply(&mut r.st, &[Effect::Hide(WindowId(1))]);
    r.paint(&popup, 20, GREEN);
    r.feedback(&popup);
    popup.commit();
    assert_eq!(r.frame(), ["discarded"]);
}

#[test]
fn layer_feedback_is_presented() {
    let mut r = Rig::new(1.0);
    let (layer, _ls) = r.layer(0);
    r.frame();
    r.paint(&layer, 40, BLUE);
    r.feedback(&layer);
    layer.commit();
    assert_eq!(r.frame(), ["presented"]);
    assert_eq!(r.px(400, 300), BLUE);
}

#[test]
fn feedback_needs_a_shown_surface_and_the_latest_commit() {
    let mut r = Rig::new(1.0);
    // A child outside the output is not presented with its parent's frame.
    let (child, _sub) = r.sub(5000);
    r.paint(&child, 8, BLUE);
    r.feedback(&child);
    child.commit();
    r.paint(&r.win.clone(), 40, GREEN);
    r.win.commit();
    assert_eq!(r.frame(), ["discarded"]);
    assert_eq!(r.px(5, 5), GREEN);

    r.feedback(&r.win);
    r.win.commit();
    r.paint(&r.win.clone(), 40, BLUE);
    r.win.commit();
    assert_eq!(r.frame(), ["discarded"]);
    assert_eq!(r.px(5, 5), BLUE);
}

#[test]
fn parent_commit_leaves_uncommitted_sync_child_state_pending() {
    let mut r = Rig::new(1.0);
    let (child, _sub) = r.sub(0);
    let vp = r.viewport(&child);
    let alpha = r.h.probe.alpha.as_ref().unwrap();
    let alpha = alpha.get_surface(&child, &r.h.qh, ());
    r.paint(&child, 10, BLUE);
    vp.set_source(0.0, 0.0, 10.0, 10.0);
    vp.set_destination(20, 20);
    child.commit();
    r.win.commit();
    r.frame();
    assert_eq!((r.px(15, 15), r.px(25, 25)), (BLUE, RED));

    // The new source is outside the old buffer, so an early apply kills the client.
    vp.set_source(0.0, 0.0, 20.0, 20.0);
    vp.set_destination(30, 30);
    alpha.set_multiplier(0);
    r.feedback(&child);
    r.paint(&r.win.clone(), 40, GREEN);
    r.win.commit();
    assert!(r.frame().is_empty());
    assert_eq!((r.px(15, 15), r.px(25, 25)), (BLUE, GREEN));

    alpha.set_multiplier(u32::MAX);
    r.paint(&child, 20, RED);
    child.commit();
    r.win.commit();
    assert_eq!(r.frame(), ["presented"]);
    assert_eq!((r.px(25, 25), r.px(35, 35)), (RED, GREEN));
}

#[test]
fn viewport_alpha_and_single_pixel_buffer_pixels() {
    let mut r = Rig::new(1.0);
    // Each row is GREEN, then BLUE. Sample inside the edges, which the scaler blends.
    let row = [GREEN.to_le_bytes().repeat(8), BLUE.to_le_bytes().repeat(8)].concat();
    let pool = r.h.pool_with(&row.repeat(16));
    let halves = pool.create_buffer(0, 16, 16, 64, Format::Argb8888, &r.h.qh, 1);
    let vp = r.viewport(&r.win);
    vp.set_source(8.0, 0.0, 8.0, 16.0);
    vp.set_destination(40, 40);
    r.win.attach(Some(&halves), 0, 0);
    r.win.damage_buffer(0, 0, 16, 16);
    r.win.commit();
    r.frame();
    assert_eq!((r.px(8, 8), r.px(30, 30)), (BLUE, BLUE));

    let (child, _sub) = r.sub(0);
    let spb = r.h.probe.spb.as_ref().unwrap();
    let red = spb.create_u32_rgba_buffer(u32::MAX, 0, 0, u32::MAX, &r.h.qh, 2);
    r.viewport(&child).set_destination(20, 20);
    child.attach(Some(&red), 0, 0);
    child.damage_buffer(0, 0, 1, 1);
    child.commit();
    r.win.commit();
    r.frame();
    assert_eq!((r.px(15, 15), r.px(25, 25)), (RED, BLUE));

    let alpha = r.h.probe.alpha.as_ref().unwrap();
    let alpha = alpha.get_surface(&child, &r.h.qh, ());
    alpha.set_multiplier(u32::MAX / 2);
    child.commit();
    r.win.commit();
    r.frame();
    let [b, g, red, _] = r.px(5, 5).to_le_bytes();
    assert!(b.abs_diff(0x80) < 3 && g == 0 && red.abs_diff(0x80) < 3);
}

#[test]
fn preferred_scale_is_the_maximum_of_the_entered_outputs() {
    let mut r = Rig::new(2.0);
    r.add_output(400, 1.0);
    r.track_scale(&r.win);
    r.place(600);
    assert_eq!(r.scale(), Some(120));
    r.place(380);
    assert_eq!(r.scale(), Some(240));
}

#[test]
fn layer_and_popup_scale_follow_their_output() {
    let mut r = Rig::new(1.0);
    r.add_output(800, 1.5);
    let (layer, ls) = r.layer(1);
    let _popup = r.popup(Some(&ls));
    assert_eq!(r.scale(), Some(180));
    r.track_scale(&layer);
    let id = r.st.outputs.entries().last().unwrap().id;
    r.st.outputs
        .configure(id, None, Some(Scale::Fractional(1.25)), None, None);
    r.st.sync_outputs();
    r.h.probe.frac_scales.clear();
    r.sync();
    assert_eq!(r.h.probe.frac_scales, [150, 150]);
}

#[test]
fn cursor_and_drag_icon_scale_follow_the_pointer() {
    let mut r = Rig::new(1.0);
    r.add_output(800, 1.5);
    let (cursor, icon) = (r.surface(), r.surface());
    r.track_scale(&cursor);
    r.track_scale(&icon);
    r.sync();
    let srv = r.h.server_surface(&r.d, &cursor);
    r.st.cursor.set_status(CursorImageStatus::Surface(srv));
    let srv = r.h.server_surface(&r.d, &icon);
    let seat = r.st.seat.seat.clone();
    r.st.started(None, Some(srv), seat.clone());
    for (x, want) in [(900.0, 180), (100.0, 120)] {
        r.h.probe.frac_scales.clear();
        let event = MotionEvent {
            location: (x, 100.0).into(),
            serial: SERIAL_COUNTER.next_serial(),
            time: 0,
        };
        let pointer = seat.get_pointer().unwrap();
        pointer.motion(&mut r.st, None, &event);
        r.sync();
        assert_eq!(r.h.probe.frac_scales, [want, want]);
    }
}

#[test]
fn new_fractional_scale_and_popup_fallback_use_first_enabled_output() {
    let mut r = Rig::new(1.0);
    r.add_output(800, 1.5);
    r.disable_output(0);
    r.sync();
    r.h.probe.frac_scales.clear();
    let fresh = r.surface();
    r.track_scale(&fresh);
    r.sync();
    assert_eq!(r.h.probe.frac_scales, [180]);

    // Toplevel outside out-2 hits output_for_placement's fallback, which must skip disabled out-1.
    r.place(5000);
    r.h.probe.popup_done = 0;
    let _p = r.popup(None);
    assert_eq!(r.h.probe.popup_done, 0);
}

#[test]
fn layer_and_layer_popup_feedback_discarded_on_remove_disable_and_destroy() {
    let mut r = Rig::new(1.0);
    let (layer0, ls0) = r.layer(0);
    let pop0 = r.popup(Some(&ls0));
    r.frame();
    r.paint(&pop0, 20, BLUE);
    r.feedback(&pop0);
    pop0.commit();
    assert_eq!(r.frame(), ["presented"]);

    // Destroying the layer discards feedback on the layer and its popup before the next frame.
    r.paint(&layer0, 40, RED);
    r.feedback(&layer0);
    layer0.commit();
    r.paint(&pop0, 20, RED);
    r.feedback(&pop0);
    pop0.commit();
    r.sync();
    ls0.destroy();
    assert_eq!(r.take_fb(), ["discarded", "discarded"]);

    // Disabling the output discards feedback via layer_shell::on_outputs_changed.
    r.add_output(800, 1.0);
    let (layer1, ls1) = r.layer(1);
    let pop1 = r.popup(Some(&ls1));
    r.paint(&layer1, 40, BLUE);
    r.feedback(&layer1);
    layer1.commit();
    r.paint(&pop1, 20, BLUE);
    r.feedback(&pop1);
    pop1.commit();
    r.sync();
    r.disable_output(1);
    assert_eq!(r.take_fb(), ["discarded", "discarded"]);

    // Removing the output discards feedback via layer_shell::on_output_removed.
    r.add_output(1600, 1.0);
    let (layer2, ls2) = r.layer(2);
    let pop2 = r.popup(Some(&ls2));
    r.paint(&layer2, 40, BLUE);
    r.feedback(&layer2);
    layer2.commit();
    r.paint(&pop2, 20, BLUE);
    r.feedback(&pop2);
    pop2.commit();
    r.sync();
    let out2 = r.st.outputs.entries().get(2).unwrap().id;
    assert!(r.st.remove_output(out2));
    assert_eq!(r.take_fb(), ["discarded", "discarded"]);
}

#[test]
fn lock_surface_feedback_discarded_when_output_disabled_or_removed() {
    let mut r = Rig::new(1.0);
    r.add_output(800, 1.0);
    let lock = r.h.probe.lock_mgr.as_ref().unwrap().lock(&r.h.qh, ());
    r.sync();
    let make_lock = |r: &mut Rig, idx: usize| {
        let s = r.surface();
        let out = r.h.probe.wl_outputs.get(idx).unwrap().1.clone();
        let ls = lock.get_lock_surface(&s, &out, &r.h.qh, ());
        r.sync();
        ls.ack_configure(*r.h.probe.lock_serials.last().unwrap());
        let vp = r.viewport(&s);
        vp.set_destination(800, 600);
        r.paint(&s, 40, BLUE);
        s.commit();
        r.sync();
        (s, ls, vp)
    };
    let (ls0, _l0, _vp0) = make_lock(&mut r, 0);
    let (ls1, _l1, _vp1) = make_lock(&mut r, 1);
    r.frame();

    r.paint(&ls0, 40, GREEN);
    r.feedback(&ls0);
    ls0.commit();
    r.paint(&ls1, 40, GREEN);
    r.feedback(&ls1);
    ls1.commit();
    r.sync();
    r.disable_output(1);
    assert_eq!(r.take_fb(), ["discarded"]);
    assert_eq!(r.frame(), ["presented"]);

    r.add_output(1600, 1.0);
    let (ls2, _l2, _vp2) = make_lock(&mut r, 2);
    r.paint(&ls2, 40, RED);
    r.feedback(&ls2);
    ls2.commit();
    r.sync();
    let out2 = r.st.outputs.entries().get(2).unwrap().id;
    assert!(r.st.remove_output(out2));
    assert_eq!(r.take_fb(), ["discarded"]);
}

#[test]
fn popup_and_nested_popup_feedback_discarded_on_hide_ungrab_and_outside_click() {
    let mut r = Rig::new(1.0);
    let root = r.xdg.clone();
    let (_p1, p1_xdg, _p1_pop) = r.popup_on(Some(&root), None, false);
    let (p2, _p2_xdg, _p2_pop) = r.popup_on(Some(&p1_xdg), None, false);
    r.frame();
    r.paint(&p2, 20, BLUE);
    r.feedback(&p2);
    p2.commit();
    assert_eq!(r.frame(), ["presented"]);

    // Grab end (dismiss_active_grab) discards the popup and its nested child, keeping root.
    let (g1, g1_xdg, _g1_pop) = r.popup_on(Some(&root), None, true);
    let (g2, _g2_xdg, _g2_pop) = r.popup_on(Some(&g1_xdg), None, true);
    r.paint(&r.win.clone(), 40, BLUE);
    r.feedback(&r.win);
    r.win.commit();
    r.paint(&g1, 20, RED);
    r.feedback(&g1);
    g1.commit();
    r.paint(&g2, 20, RED);
    r.feedback(&g2);
    g2.commit();
    r.sync();
    crate::proto::popup::dismiss_all(&mut r.st);
    assert_eq!(r.take_fb(), ["discarded", "discarded"]);
    assert_eq!(r.frame(), ["presented"]);

    // Outside click (ShellPopupPointerGrab::button) discards grabbing popups, keeping root.
    let (c1, c1_xdg, _c1_pop) = r.popup_on(Some(&root), None, true);
    let (c2, _c2_xdg, _c2_pop) = r.popup_on(Some(&c1_xdg), None, true);
    r.paint(&r.win.clone(), 40, GREEN);
    r.feedback(&r.win);
    r.win.commit();
    r.paint(&c1, 20, RED);
    r.feedback(&c1);
    c1.commit();
    r.paint(&c2, 20, RED);
    r.feedback(&c2);
    c2.commit();
    r.sync();
    let ptr = r.st.seat.seat.get_pointer().unwrap();
    ptr.motion(
        &mut r.st,
        None,
        &MotionEvent {
            location: (500.0, 500.0).into(),
            serial: SERIAL_COUNTER.next_serial(),
            time: 10,
        },
    );
    ptr.button(
        &mut r.st,
        &ButtonEvent {
            serial: SERIAL_COUNTER.next_serial(),
            time: 11,
            button: 272,
            state: ButtonState::Pressed,
        },
    );
    assert_eq!(r.take_fb(), ["discarded", "discarded"]);
    assert_eq!(r.frame(), ["presented"]);

    // Hiding the parent (dismiss_for_parent) discards popups before the next frame.
    let (h1, h1_xdg, _h1_pop) = r.popup_on(Some(&root), None, false);
    let (h2, _h2_xdg, _h2_pop) = r.popup_on(Some(&h1_xdg), None, false);
    r.paint(&h1, 20, RED);
    r.feedback(&h1);
    h1.commit();
    r.paint(&h2, 20, RED);
    r.feedback(&h2);
    h2.commit();
    r.sync();
    crate::xdg::apply(&mut r.st, &[Effect::Hide(WindowId(1))]);
    assert_eq!(r.take_fb(), ["discarded", "discarded"]);
}

#[test]
fn disabling_or_removing_last_enabled_output_discards_feedback() {
    // Disabling the sole enabled output via sync_outputs discards pending feedback.
    let mut r = Rig::new(1.0);
    r.frame();
    r.paint(&r.win.clone(), 40, BLUE);
    r.feedback(&r.win);
    r.win.commit();
    r.sync();
    r.disable_output(0);
    assert_eq!(r.take_fb(), ["discarded"]);

    // Disable out-1 through zwlr_output_manager_v1, then remove out-2 so no enabled output remains.
    let mut r = Rig::new(1.0);
    r.add_output(800, 1.0);
    let serial = r.h.probe.out_serial.unwrap();
    let cfg =
        r.h.probe
            .out_mgr
            .as_ref()
            .unwrap()
            .create_configuration(serial, &r.h.qh, ());
    cfg.disable_head(r.h.probe.out_heads.first().unwrap());
    let _en = cfg.enable_head(r.h.probe.out_heads.get(1).unwrap(), &r.h.qh, ());
    cfg.apply();
    r.sync();
    assert!(!r.st.outputs.entries().first().unwrap().is_enabled());

    r.paint(&r.win.clone(), 40, GREEN);
    r.feedback(&r.win);
    r.win.commit();
    r.sync();
    let out1 = r.st.outputs.entries().get(1).unwrap().id;
    assert!(r.st.remove_output(out1));
    assert_eq!(r.take_fb(), ["discarded"]);
}
