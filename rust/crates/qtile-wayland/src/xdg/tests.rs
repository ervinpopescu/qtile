#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use super::{
    WlSurface as SrvSurface, XdgPopup, XdgSurface, XdgToplevel, apply, reap_dead, with_role,
};
use crate::{
    display::{
        State, step,
        tests::{Harness, setup_with},
    },
    windows::MAX_PENDING_CONFIGURES,
};
use qtile_core::{
    Core, Effect, Event, OutputSize, WindowId,
    layout::{Layout, Placement},
};
use smithay::{
    reexports::{
        wayland_protocols::xdg::shell::client::{
            xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
        },
        wayland_server::Display,
    },
    wayland::shell::xdg::XdgShellHandler,
};
use std::{
    error::Error,
    io::{self, Write},
    num::NonZeroU32,
    sync::{Arc, Mutex},
};
use wayland_client::{
    backend::WaylandError,
    protocol::{wl_buffer, wl_keyboard, wl_shm, wl_shm_pool, wl_surface},
};

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Log {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl Write for Log {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Win {
    wl: wl_surface::WlSurface,
    xdg: xdg_surface::XdgSurface,
    top: xdg_toplevel::XdgToplevel,
    pool: wl_shm_pool::WlShmPool,
    buf: wl_buffer::WlBuffer,
    _kb: wl_keyboard::WlKeyboard,
}

fn new_surface(h: &Harness) -> wl_surface::WlSurface {
    let comp = h.probe.compositor.as_ref().unwrap();
    comp.create_surface(&h.qh, ())
}

fn new_xdg(h: &Harness, wl: &wl_surface::WlSurface) -> xdg_surface::XdgSurface {
    let wm = h.probe.wm_base.as_ref().unwrap();
    wm.get_xdg_surface(wl, &h.qh, ())
}

fn has_kb_focus(state: &State) -> bool {
    let kb = state.seat.seat.get_keyboard().unwrap();
    kb.current_focus().is_some()
}

fn place(w: i32, h: i32) -> Placement {
    Placement {
        x: 0,
        y: 0,
        border: 0,
        size: OutputSize::new(w, h).unwrap(),
    }
}

impl Win {
    fn open(h: &Harness, title: &str) -> Self {
        let wl = new_surface(h);
        let xdg = new_xdg(h, &wl);
        let top = xdg.get_toplevel(&h.qh, ());
        top.set_title(title.into());
        let pool = h.pool(32);
        let buf = pool.create_buffer(0, 2, 2, 8, wl_shm::Format::Argb8888, &h.qh, 1);
        let kb = h.probe.seat.as_ref().unwrap().get_keyboard(&h.qh, ());
        Self {
            wl,
            xdg,
            top,
            pool,
            buf,
            _kb: kb,
        }
    }

    fn map(
        h: &mut Harness,
        display: &mut Display<State>,
        state: &mut State,
        title: &str,
    ) -> Result<Self, WaylandError> {
        let w = Self::open(h, title);
        w.wl.commit();
        h.sync(display, state)?;
        let serial = *h.probe.serials.last().unwrap();
        w.xdg.ack_configure(serial);
        w.wl.attach(Some(&w.buf), 0, 0);
        w.wl.commit();
        h.sync(display, state)?;
        Ok(w)
    }
}

fn setup_logged() -> (Display<State>, State, Log) {
    let log = Log::default();
    let core = Core::new(OutputSize::new(800, 600).unwrap());
    let (display, state) = setup_with(core, Some(Box::new(log.clone())));
    (display, state, log)
}

fn assert_proto_error(res: Result<(), WaylandError>, iface: &str, code: u32) {
    assert!(
        matches!(
            &res,
            Err(WaylandError::Protocol(err)) if err.object_interface == iface && err.code == code
        ),
        "expected {iface} error {code}, got {res:?}"
    );
}

fn assert_xdg_error(res: Result<(), WaylandError>, expected: xdg_surface::Error) {
    assert_proto_error(res, "xdg_surface", u32::from(expected));
}

#[test]
fn map_once_effects_title_and_event_order() -> Result<(), Box<dyn Error>> {
    let size = OutputSize::new(800, 600).unwrap();
    let layouts = vec![
        Layout::max(true, 0, [0; 4]),
        Layout::columns(NonZeroU32::new(2).unwrap(), 0, 0, [0; 4], [0; 4]),
        Layout::max(false, 0, [0; 4]),
    ];
    let log = Log::default();
    let core = Core::with_layouts(size, layouts, 0).unwrap();
    let (mut display, mut state) = setup_with(core, Some(Box::new(log.clone())));

    let mut a = Harness::connect(&mut display, &mut state)?;
    let wa = Win::open(&a, "one");
    wa.top.set_maximized();
    a.sync(&mut display, &mut state)?;
    assert!(
        a.probe.serials.is_empty(),
        "no configure before initial commit"
    );

    wa.wl.commit();
    a.sync(&mut display, &mut state)?;
    wa.wl.commit();
    a.sync(&mut display, &mut state)?;
    assert_eq!(
        a.probe.serials.len(),
        1,
        "repeat initial commit sends no extra configure"
    );

    let s1 = a.probe.serials[0];
    wa.xdg.ack_configure(s1);
    wa.wl.commit();
    a.sync(&mut display, &mut state)?;
    assert!(
        state.core.members().is_empty(),
        "bufferless commit must not map"
    );

    wa.wl.attach(Some(&wa.buf), 0, 0);
    wa.wl.commit();
    a.sync(&mut display, &mut state)?;
    let id1 = WindowId(1);
    assert_eq!(state.core.members(), [id1]);
    assert_eq!(state.core.title(id1), Some("one"));
    assert_eq!(state.windows.title(id1), Some("one"));
    assert_eq!(state.windows.is_visible(id1), Some(true));
    assert_eq!(
        a.probe.trace,
        ["top:0x0:false", "cfg", "top:800x600:true", "cfg", "enter"]
    );

    // Second buffer commit does not remap; title change updates stored title.
    let buf2 = wa
        .pool
        .create_buffer(16, 2, 2, 8, wl_shm::Format::Argb8888, &a.qh, 2);
    wa.xdg.ack_configure(a.probe.serials[1]);
    wa.wl.attach(Some(&buf2), 0, 0);
    wa.top.set_title("renamed".into());
    wa.wl.commit();
    a.sync(&mut display, &mut state)?;
    assert_eq!(state.core.members(), [id1]);
    assert_eq!(state.windows.title(id1), Some("renamed"));
    assert_eq!(log.text(), "qtile: map 1\n");

    // Mapping B hides and deactivates A without destroying it.
    a.probe.trace.clear();
    let mut b = Harness::connect(&mut display, &mut state)?;
    let _wb = Win::map(&mut b, &mut display, &mut state, "two")?;
    a.sync(&mut display, &mut state)?;
    let id2 = WindowId(2);
    assert_eq!(state.windows.is_visible(id1), Some(false));
    assert_eq!(state.windows.is_visible(id2), Some(true));
    assert_eq!(state.windows.order(), [id1, id2]);
    assert_eq!(a.probe.trace, ["top:800x600:false", "cfg", "leave"]);
    assert_eq!(
        b.probe.trace,
        ["top:0x0:false", "cfg", "top:800x600:true", "cfg", "enter"]
    );

    // Columns shows A and places B; layered Max + Focus raises A; unchanged Place is quiet.
    a.probe.trace.clear();
    b.probe.trace.clear();
    let effects = state.core.handle(Event::NextLayout);
    apply(&mut state, &effects);
    a.sync(&mut display, &mut state)?;
    b.sync(&mut display, &mut state)?;
    assert_eq!(state.windows.is_visible(id1), Some(true));
    assert_eq!(a.probe.trace, ["top:400x600:false", "cfg"]);
    assert_eq!(b.probe.trace, ["top:400x600:true", "cfg"]);

    let before = a.probe.serials.len();
    apply(&mut state, &[Effect::Place(id1, place(400, 600))]);
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.probe.serials.len(), before);

    a.probe.trace.clear();
    b.probe.trace.clear();
    let effects = state.core.handle(Event::NextLayout);
    apply(&mut state, &effects);
    let effects = state.core.handle(Event::Focus(id1));
    apply(&mut state, &effects);
    a.sync(&mut display, &mut state)?;
    b.sync(&mut display, &mut state)?;
    assert_eq!(state.windows.order(), [id2, id1]);
    assert_eq!(
        a.probe.trace,
        [
            "top:800x600:false",
            "cfg",
            "top:800x600:true",
            "cfg",
            "enter"
        ]
    );
    assert_eq!(
        b.probe.trace,
        [
            "top:800x600:true",
            "cfg",
            "top:800x600:false",
            "cfg",
            "leave"
        ]
    );
    assert_eq!(log.text(), "qtile: map 1\nqtile: map 2\n");
    Ok(())
}

#[test]
fn early_buffer_and_duplicate_toplevel_kill_only_offender() -> Result<(), Box<dyn Error>> {
    let (mut display, mut state, log) = setup_logged();
    let mut healthy = Harness::connect(&mut display, &mut state)?;
    let _hw = Win::map(&mut healthy, &mut display, &mut state, "ok")?;

    // Committed or pending buffer before get_toplevel.
    for commit_first in [true, false] {
        let mut bad = Harness::connect(&mut display, &mut state)?;
        let wl = new_surface(&bad);
        let pool = bad.pool(16);
        let buf = pool.create_buffer(0, 2, 2, 8, wl_shm::Format::Argb8888, &bad.qh, 1);
        wl.attach(Some(&buf), 0, 0);
        if commit_first {
            wl.commit();
            bad.sync(&mut display, &mut state)?;
        }
        let xdg = new_xdg(&bad, &wl);
        let _top = xdg.get_toplevel(&bad.qh, ());
        assert_xdg_error(
            bad.sync(&mut display, &mut state),
            xdg_surface::Error::UnconfiguredBuffer,
        );
    }

    // Buffer committed before initial configure, and after configure without ack.
    for send_initial in [false, true] {
        let mut bad = Harness::connect(&mut display, &mut state)?;
        let w = Win::open(&bad, "early");
        if send_initial {
            w.wl.commit();
            bad.sync(&mut display, &mut state)?;
            assert_eq!(bad.probe.serials.len(), 1);
        }
        w.wl.attach(Some(&w.buf), 0, 0);
        w.wl.commit();
        assert_xdg_error(
            bad.sync(&mut display, &mut state),
            xdg_surface::Error::UnconfiguredBuffer,
        );
    }

    // Duplicate get_toplevel, second xdg_surface, dead-wl get_toplevel, and xdg-first destroy.
    use xdg_surface::Error as E;
    for case in 0..4 {
        let mut bad = Harness::connect(&mut display, &mut state)?;
        let w = Win::map(&mut bad, &mut display, &mut state, "dup")?;
        let (iface, code) = match case {
            0 | 2 => {
                if case == 2 {
                    w.wl.destroy();
                    bad.sync(&mut display, &mut state)?;
                }
                let _dup = w.xdg.get_toplevel(&bad.qh, ());
                ("xdg_surface", u32::from(E::AlreadyConstructed))
            }
            1 => {
                let _dup = new_xdg(&bad, &w.wl);
                ("xdg_wm_base", u32::from(xdg_wm_base::Error::Role))
            }
            _ => {
                w.xdg.destroy();
                // libwayland-client drops the proxy interface once destroy is sent.
                ("", u32::from(E::DefunctRoleObject))
            }
        };
        assert_proto_error(bad.sync(&mut display, &mut state), iface, code);
    }

    // Dead wl_surface without prior toplevel and pre-created sibling xdg_surface ack.
    for sibling in [false, true] {
        let mut bad = Harness::connect(&mut display, &mut state)?;
        let wl = new_surface(&bad);
        let xdg = new_xdg(&bad, &wl);
        if sibling {
            let xdg2 = new_xdg(&bad, &wl);
            let _top = xdg.get_toplevel(&bad.qh, ());
            wl.commit();
            bad.sync(&mut display, &mut state)?;
            xdg2.ack_configure(bad.probe.serials[0]);
        } else {
            wl.destroy();
            bad.sync(&mut display, &mut state)?;
            let _top = xdg.get_toplevel(&bad.qh, ());
        }
        assert_xdg_error(bad.sync(&mut display, &mut state), E::NotConstructed);
    }

    // Non-positive window geometry is rejected with InvalidSize.
    for (gw, gh) in [(0, 1), (1, -1)] {
        let mut bad = Harness::connect(&mut display, &mut state)?;
        let w = Win::open(&bad, "geom");
        w.xdg.set_window_geometry(0, 0, gw, gh);
        assert_xdg_error(bad.sync(&mut display, &mut state), E::InvalidSize);
    }

    healthy.sync(&mut display, &mut state)?;
    assert_eq!(state.core.members(), [WindowId(1)]);
    assert_eq!(state.core.focus(), Some(WindowId(1)));
    assert_eq!(state.windows.len(), 1);
    assert_eq!(state.xdg.toplevel_surfaces().len(), 1);
    assert_eq!(
        log.text(),
        "qtile: map 1\nqtile: map 2\nqtile: remove 2\nqtile: map 3\nqtile: remove 3\n\
         qtile: map 4\nqtile: remove 4\nqtile: map 5\nqtile: remove 5\n"
    );
    Ok(())
}

#[test]
fn superseded_stale_and_bounded_configure_serials() -> Result<(), Box<dyn Error>> {
    let (mut display, mut state, _) = setup_logged();
    let mut healthy = Harness::connect(&mut display, &mut state)?;
    let _hw = Win::map(&mut healthy, &mut display, &mut state, "ok")?;

    let mut a = Harness::connect(&mut display, &mut state)?;
    let wa = Win::open(&a, "a");
    wa.wl.commit();
    wa.top.set_maximized();
    a.sync(&mut display, &mut state)?;
    let srv = a.server_surface(&display, &wa.wl);
    assert_eq!(a.probe.serials.len(), 2);
    let (s1, s2) = (a.probe.serials[0], a.probe.serials[1]);

    // Acking s2 supersedes s1 and allows mapping.
    wa.xdg.ack_configure(s2);
    wa.wl.attach(Some(&wa.buf), 0, 0);
    wa.wl.commit();
    a.sync(&mut display, &mut state)?;
    wa.xdg.ack_configure(a.probe.serials[2]);
    a.sync(&mut display, &mut state)?;
    assert_eq!(state.windows.pending_len(&srv), Some(0));

    // Flooding configure requests caps both our queue and Smithay's internal queue.
    for _ in 0..MAX_PENDING_CONFIGURES {
        wa.top.set_maximized();
    }
    for _ in 0..10 {
        wa.top.set_fullscreen(None);
    }
    a.sync(&mut display, &mut state)?;
    apply(&mut state, &[Effect::Place(WindowId(2), place(500, 400))]);
    a.sync(&mut display, &mut state)?;
    assert_eq!(
        state.windows.pending_len(&srv),
        Some(MAX_PENDING_CONFIGURES)
    );
    let smithay_len = with_role(&srv, |r| r.pending_configures().len()).unwrap();
    assert_eq!(smithay_len, MAX_PENDING_CONFIGURES);

    // Acking the latest serial drains the queue and flushes one coalesced configure.
    a.probe.trace.clear();
    let last = *a.probe.serials.last().unwrap();
    wa.xdg.ack_configure(last);
    a.sync(&mut display, &mut state)?;
    assert_eq!(state.windows.pending_len(&srv), Some(1));
    assert_eq!(a.probe.trace, ["top:500x400:true", "cfg"]);

    // Unforced Place changes also coalesce while full and flush on ack.
    for _ in 0..(MAX_PENDING_CONFIGURES - 1) {
        wa.top.set_fullscreen(None);
    }
    a.sync(&mut display, &mut state)?;
    apply(&mut state, &[Effect::Place(WindowId(2), place(600, 300))]);
    a.sync(&mut display, &mut state)?;
    assert_eq!(
        state.windows.pending_len(&srv),
        Some(MAX_PENDING_CONFIGURES)
    );
    a.probe.trace.clear();
    wa.xdg.ack_configure(*a.probe.serials.last().unwrap());
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.probe.trace, ["top:600x300:true", "cfg"]);

    // Superseded, unknown and duplicate acks each kill only the offending client.
    wa.xdg.ack_configure(s1);
    assert_xdg_error(
        a.sync(&mut display, &mut state),
        xdg_surface::Error::InvalidSerial,
    );

    for duplicate in [false, true] {
        let mut bad = Harness::connect(&mut display, &mut state)?;
        let w = Win::open(&bad, "bad");
        w.wl.commit();
        bad.sync(&mut display, &mut state)?;
        let serial = bad.probe.serials[0];
        if duplicate {
            w.xdg.ack_configure(serial);
            w.xdg.ack_configure(serial);
        } else {
            w.xdg.ack_configure(serial.wrapping_add(999));
        }
        assert_xdg_error(
            bad.sync(&mut display, &mut state),
            xdg_surface::Error::InvalidSerial,
        );
    }

    healthy.sync(&mut display, &mut state)?;
    assert_eq!(state.core.members(), [WindowId(1)]);
    assert_eq!(state.windows.len(), 1);
    Ok(())
}

#[test]
fn null_buffer_unmap_and_remap_require_fresh_cycle() -> Result<(), Box<dyn Error>> {
    let (mut display, mut state, log) = setup_logged();
    let mut a = Harness::connect(&mut display, &mut state)?;
    let ddm = a.probe.ddm.as_ref().unwrap();
    let dd = ddm.get_data_device(a.probe.seat.as_ref().unwrap(), &a.qh, ());
    let src = ddm.create_data_source(&a.qh, ());
    src.offer("text/plain".into());
    let wa = Win::map(&mut a, &mut display, &mut state, "same")?;
    let id1 = WindowId(1);
    assert_eq!(a.probe.selections, [false]);
    dd.set_selection(Some(&src), 1);
    (0..MAX_PENDING_CONFIGURES).for_each(|_| wa.top.set_maximized());
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.probe.selections, [false, true]);
    let old_a = *a.probe.serials.last().unwrap();

    // Null buffer unmaps, retires id1, clears keyboard and data device focus, sends no configure.
    a.probe.trace.clear();
    let serials_before = a.probe.serials.len();
    wa.wl.attach(None, 0, 0);
    wa.wl.commit();
    a.sync(&mut display, &mut state)?;
    assert!(state.core.members().is_empty());
    assert_eq!(state.core.focus(), None);
    assert!(!has_kb_focus(&state));
    assert_eq!(a.probe.serials.len(), serials_before);
    assert_eq!(a.probe.trace, ["leave"]);
    dd.set_selection(Some(&src), 2);
    src.destroy();
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.probe.selections, [false, true]);

    // Stale pre-unmap acks drain without configuring; early, duplicate and superseded acks fail.
    for case in 0..5 {
        let mut bad = Harness::connect(&mut display, &mut state)?;
        let w = Win::map(&mut bad, &mut display, &mut state, "bad")?;
        let old1 = *bad.probe.serials.last().unwrap();
        w.top.set_maximized();
        bad.sync(&mut display, &mut state)?;
        let old2 = *bad.probe.serials.last().unwrap();
        w.wl.attach(None, 0, 0);
        w.wl.commit();
        bad.sync(&mut display, &mut state)?;
        if matches!(case, 1 | 4) {
            w.wl.commit();
            bad.sync(&mut display, &mut state)?;
        }
        let err = if case < 2 {
            if case == 1 {
                w.xdg.ack_configure(old2);
                bad.sync(&mut display, &mut state)?;
            }
            w.wl.attach(Some(&w.buf), 0, 0);
            w.wl.commit();
            xdg_surface::Error::UnconfiguredBuffer
        } else {
            let first = if case == 4 {
                *bad.probe.serials.last().unwrap()
            } else {
                old2
            };
            w.xdg.ack_configure(first);
            w.xdg.ack_configure(if case == 3 { old1 } else { old2 });
            xdg_surface::Error::InvalidSerial
        };
        assert_xdg_error(bad.sync(&mut display, &mut state), err);
    }

    // Even with a full stale queue, remap sends a fresh configure, drains old_a, and gets a new ID.
    wa.top.set_title("same".into());
    wa.wl.commit();
    a.sync(&mut display, &mut state)?;
    assert_eq!(a.probe.serials.len(), serials_before + 1);
    let fresh = *a.probe.serials.last().unwrap();
    wa.xdg.ack_configure(old_a);
    wa.xdg.ack_configure(fresh);
    wa.wl.attach(Some(&wa.buf), 0, 0);
    wa.wl.commit();
    a.sync(&mut display, &mut state)?;
    let [new_id] = state.core.members() else {
        return Err("expected one remapped window".into());
    };
    assert_ne!(*new_id, id1);
    assert_eq!(state.core.title(*new_id), Some("same"));
    assert_eq!(state.windows.title(*new_id), Some("same"));
    assert_eq!(state.core.focus(), Some(*new_id));
    assert_eq!(a.probe.selections, [false, true, false]);
    assert_eq!(
        log.text(),
        "qtile: map 1\nqtile: remove 1\nqtile: map 2\nqtile: remove 2\n\
         qtile: map 3\nqtile: remove 3\nqtile: map 4\nqtile: remove 4\n\
         qtile: map 5\nqtile: remove 5\nqtile: map 6\nqtile: remove 6\nqtile: map 7\n"
    );
    Ok(())
}

#[test]
fn popup_dismissal_duplicate_destroy_and_abrupt_disconnect() -> Result<(), Box<dyn Error>> {
    let (mut display, mut state, log) = setup_logged();
    let mut a = Harness::connect(&mut display, &mut state)?;
    let wa = Win::map(&mut a, &mut display, &mut state, "a")?;

    // Extreme positioners clamp without i32 overflow; popups dismiss once after grab/reposition.
    use xdg_positioner::{Anchor as A, Gravity as G};
    let new_pos = |h: &Harness| {
        h.probe
            .wm_base
            .as_ref()
            .unwrap()
            .create_positioner(&h.qh, ())
    };
    let pos = new_pos(&a);
    for (xy, aw, anchor, grav) in [
        (i32::MAX, i32::MAX, A::BottomRight, G::BottomRight),
        (i32::MIN, 1, A::TopLeft, G::TopLeft),
    ] {
        pos.set_size(i32::MAX, i32::MAX);
        pos.set_anchor_rect(xy, xy, aw, aw);
        pos.set_offset(xy, xy);
        pos.set_anchor(anchor);
        pos.set_gravity(grav);
        let p_wl = new_surface(&a);
        let p_xdg = new_xdg(&a, &p_wl);
        let popup = p_xdg.get_popup(Some(&wa.xdg), &pos, &a.qh, ());
        popup.grab(a.probe.seat.as_ref().unwrap(), 1);
        popup.reposition(&pos, 7);
        p_wl.commit();
        a.sync(&mut display, &mut state)?;
        popup.destroy();
        p_xdg.destroy();
        p_wl.destroy();
    }
    pos.destroy();
    assert_eq!(a.probe.popup_done, 2);
    assert_eq!(state.core.members(), [WindowId(1)]);

    // Non-positive positioner sizes still raise InvalidInput.
    for bad_size in [true, false] {
        let mut bad = Harness::connect(&mut display, &mut state)?;
        let pos = new_pos(&bad);
        if bad_size {
            pos.set_size(0, 1);
        } else {
            pos.set_anchor_rect(0, 0, -1, 1);
        }
        let code = u32::from(xdg_positioner::Error::InvalidInput);
        assert_proto_error(bad.sync(&mut display, &mut state), "xdg_positioner", code);
    }

    // Duplicate destroy and reap retire WindowId(1) only once.
    let handle = state.xdg.toplevel_surfaces()[0].clone();
    wa.top.destroy();
    a.sync(&mut display, &mut state)?;
    XdgShellHandler::toplevel_destroyed(&mut state, handle);
    reap_dead(&mut state);
    assert!(state.core.members().is_empty());
    assert_eq!(state.windows.len(), 0);
    assert!(state.xdg.toplevel_surfaces().is_empty() && state.xdg.popup_surfaces().is_empty());

    // Destroying wl_surface before xdg_toplevel still retires once on step.
    let mut b = Harness::connect(&mut display, &mut state)?;
    let wb = Win::map(&mut b, &mut display, &mut state, "b")?;
    wb.wl.destroy();
    b.sync(&mut display, &mut state)?;
    assert!(state.core.members().is_empty());
    assert_eq!(state.windows.len(), 0);
    wb.top.destroy();
    b.sync(&mut display, &mut state)?;
    assert!(state.xdg.toplevel_surfaces().is_empty() && state.xdg.popup_surfaces().is_empty());

    // Abrupt disconnect while pending leaves no entry or lifecycle event.
    let mut pending = Harness::connect(&mut display, &mut state)?;
    let pending_peer = pending.peer.clone();
    let wp = Win::open(&pending, "pending");
    wp.wl.commit();
    pending.sync(&mut display, &mut state)?;
    drop((wp, pending));
    step(&mut display, &mut state)?;
    assert_eq!(state.windows.len(), 0);
    assert!(state.xdg.toplevel_surfaces().is_empty() && state.xdg.popup_surfaces().is_empty());
    assert_eq!(pending_peer.strong_count(), 0);

    // Abrupt disconnect while mapped restores focus to peer, then clears on last exit.
    let mut base = Harness::connect(&mut display, &mut state)?;
    let base_peer = base.peer.clone();
    let wbase = Win::map(&mut base, &mut display, &mut state, "base")?;
    let mut doomed = Harness::connect(&mut display, &mut state)?;
    let doomed_peer = doomed.peer.clone();
    let d_dd = doomed.probe.ddm.as_ref().unwrap().get_data_device(
        doomed.probe.seat.as_ref().unwrap(),
        &doomed.qh,
        (),
    );
    let wdoomed = Win::map(&mut doomed, &mut display, &mut state, "doomed")?;
    let d_pos = new_pos(&doomed);
    d_pos.set_size(4, 4);
    d_pos.set_anchor_rect(0, 0, 1, 1);
    let dp_wl = new_surface(&doomed);
    let dp_xdg = new_xdg(&doomed, &dp_wl);
    let dp = dp_xdg.get_popup(Some(&wdoomed.xdg), &d_pos, &doomed.qh, ());
    doomed.sync(&mut display, &mut state)?;
    let doomed_weaks = [
        doomed.object_weak::<SrvSurface>(&display, &wdoomed.wl),
        doomed.object_weak::<XdgSurface>(&display, &wdoomed.xdg),
        doomed.object_weak::<XdgToplevel>(&display, &wdoomed.top),
        doomed.object_weak::<SrvSurface>(&display, &dp_wl),
        doomed.object_weak::<XdgSurface>(&display, &dp_xdg),
        doomed.object_weak::<XdgPopup>(&display, &dp),
    ];
    base.sync(&mut display, &mut state)?;
    base.probe.trace.clear();
    drop((dp, dp_xdg, dp_wl, d_pos, wdoomed, d_dd, doomed));
    base.sync(&mut display, &mut state)?;
    assert_eq!(state.core.members(), [WindowId(3)]);
    assert_eq!(state.core.focus(), Some(WindowId(3)));
    assert_eq!(base.probe.trace, ["top:800x600:true", "cfg", "enter"]);
    assert_eq!(doomed_peer.strong_count(), 0);
    assert!(doomed_weaks.iter().all(|w| w.strong_count() == 0));
    assert!(state.xdg.popup_surfaces().is_empty() && state.xdg.toplevel_surfaces().len() == 1);

    drop((wbase, base));
    step(&mut display, &mut state)?;
    assert!(state.core.members().is_empty());
    assert_eq!(state.windows.len(), 0);
    assert!(state.xdg.toplevel_surfaces().is_empty() && state.xdg.popup_surfaces().is_empty());
    assert!(!has_kb_focus(&state));
    assert_eq!(base_peer.strong_count(), 0);
    assert_eq!(
        log.text(),
        "qtile: map 1\nqtile: remove 1\nqtile: map 2\nqtile: remove 2\n\
         qtile: map 3\nqtile: map 4\nqtile: remove 4\nqtile: remove 3\n"
    );
    Ok(())
}

#[test]
fn reparents_children_on_unmap_destroy_and_reap() -> Result<(), Box<dyn Error>> {
    let (mut display, mut state, _) = setup_logged();
    let mut a = Harness::connect(&mut display, &mut state)?;
    let parent_of = |s: &SrvSurface| with_role(s, |r| r.parent.clone()).flatten();
    let g = Win::map(&mut a, &mut display, &mut state, "g")?;
    let p = Win::map(&mut a, &mut display, &mut state, "p")?;
    let c = Win::map(&mut a, &mut display, &mut state, "c")?;
    p.top.set_parent(Some(&g.top));
    c.top.set_parent(Some(&p.top));
    a.sync(&mut display, &mut state)?;

    // Unmap reparents c to g, so remapped p can legally become a child of c.
    p.wl.attach(None, 0, 0);
    p.wl.commit();
    a.sync(&mut display, &mut state)?;
    let g_srv = a.server_surface(&display, &g.wl);
    let c_parent = parent_of(&a.server_surface(&display, &c.wl));
    assert_eq!(c_parent.as_ref(), Some(&g_srv));
    p.wl.commit();
    a.sync(&mut display, &mut state)?;
    p.xdg.ack_configure(*a.probe.serials.last().unwrap());
    p.wl.attach(Some(&p.buf), 0, 0);
    p.wl.commit();
    p.top.set_parent(Some(&c.top));
    a.sync(&mut display, &mut state)?;

    // toplevel_destroyed reparents p to g and drops c's surface; reap_dead clears g.
    let p_srv = a.server_surface(&display, &p.wl);
    let c_weak = a.object_weak::<SrvSurface>(&display, &c.wl);
    c.top.destroy();
    c.xdg.destroy();
    c.wl.destroy();
    a.sync(&mut display, &mut state)?;
    assert_eq!(parent_of(&p_srv).as_ref(), Some(&g_srv));
    assert_eq!(c_weak.strong_count(), 0);

    let g_weak = a.object_weak::<SrvSurface>(&display, &g.wl);
    drop((c_parent, g_srv));
    g.wl.destroy();
    a.sync(&mut display, &mut state)?;
    assert_eq!(parent_of(&p_srv), None);
    g.top.destroy();
    g.xdg.destroy();
    a.sync(&mut display, &mut state)?;
    assert_eq!(g_weak.strong_count(), 0);
    Ok(())
}

#[test]
fn unmapped_parent_clears_and_allows_reverse_parent() -> Result<(), Box<dyn Error>> {
    let (mut display, mut state, _) = setup_logged();
    let mut a = Harness::connect(&mut display, &mut state)?;
    let parent_of = |s: &SrvSurface| with_role(s, |r| r.parent.clone()).flatten();
    let c = Win::map(&mut a, &mut display, &mut state, "c")?;
    let p = Win::open(&a, "p");
    c.top.set_parent(Some(&p.top));
    p.wl.commit();
    a.sync(&mut display, &mut state)?;
    let c_srv = a.server_surface(&display, &c.wl);
    let p_srv = a.server_surface(&display, &p.wl);
    let initial_parent = parent_of(&c_srv);

    // Configured without a buffer is still unmapped; mapping p hides c in Max layout.
    p.xdg.ack_configure(*a.probe.serials.last().unwrap());
    c.top.set_parent(Some(&p.top));
    p.wl.attach(Some(&p.buf), 0, 0);
    p.wl.commit();
    a.sync(&mut display, &mut state)?;
    let configured_parent = parent_of(&c_srv);
    assert_eq!(state.windows.is_visible(WindowId(1)), Some(false));

    // Hidden mapped c stays a valid parent for p; a later unmapped parent clears it.
    p.top.set_parent(Some(&c.top));
    a.sync(&mut display, &mut state)?;
    assert_eq!((initial_parent, configured_parent), (None, None));
    assert_eq!(parent_of(&p_srv).as_ref(), Some(&c_srv));
    let u = Win::open(&a, "u");
    p.top.set_parent(Some(&u.top));
    a.sync(&mut display, &mut state)?;
    assert_eq!(parent_of(&p_srv), None);
    Ok(())
}
