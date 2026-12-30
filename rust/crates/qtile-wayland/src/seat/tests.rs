#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::{SeatEvent, SeatGlobals, focus_lost, handle_event, handle_key, parse_test_event};
use crate::{
    display::{
        State, step,
        tests::{Harness, setup_with},
    },
    nested::tests::UMASK_LOCK,
    spawn::ChildEnv,
};
use qtile_core::{
    Core, OutputSize, WindowId,
    command::{Target, Value},
    keys::{KeyAction, KeyCombo, KeyMatcher, Modifiers},
    layout::Layout,
};
use qtile_ipc::events::EventKind;
use smithay::{
    backend::input::KeyState,
    input::keyboard::{Keycode, Layout as XkbLayout, ModifiersState, XkbConfig},
    reexports::{
        wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel},
        wayland_server::Display,
    },
};
use std::{
    env,
    error::Error,
    fs::{self, DirBuilder},
    num::NonZeroU32,
    os::unix::fs::DirBuilderExt,
    thread,
    time::{Duration, Instant},
};
use wayland_client::protocol::{wl_buffer, wl_keyboard, wl_shm, wl_shm_pool, wl_surface};

type TestResult = Result<(), Box<dyn Error>>;

// Evdev keycodes matching <linux/input-event-codes.h> under evdev/pc105/us.
const KEY_ENTER: u32 = 28;
const KEY_CTRL: u32 = 29;
const KEY_A: u32 = 30;
const KEY_H: u32 = 35;
const KEY_SHIFT: u32 = 42;
const KEY_B: u32 = 48;
const KEY_ALT: u32 = 56;
const KEY_SPACE: u32 = 57;
const KEY_CAPS: u32 = 58;
const KEY_NUMLOCK: u32 = 69;

struct Client {
    h: Harness,
    _kb: wl_keyboard::WlKeyboard,
    _pool: wl_shm_pool::WlShmPool,
    _buf: wl_buffer::WlBuffer,
    _wl: wl_surface::WlSurface,
    _xdg: xdg_surface::XdgSurface,
    _top: xdg_toplevel::XdgToplevel,
}

impl Client {
    fn map(
        display: &mut Display<State>,
        state: &mut State,
        title: &str,
    ) -> Result<Self, Box<dyn Error>> {
        let mut h = Harness::connect(display, state)?;
        let kb = h.probe.seat.as_ref().unwrap().get_keyboard(&h.qh, ());
        let pool = h.pool(16);
        let buf = pool.create_buffer(0, 2, 2, 8, wl_shm::Format::Argb8888, &h.qh, 1);
        let wl = h
            .probe
            .compositor
            .as_ref()
            .unwrap()
            .create_surface(&h.qh, ());
        let xdg = h
            .probe
            .wm_base
            .as_ref()
            .unwrap()
            .get_xdg_surface(&wl, &h.qh, ());
        let top = xdg.get_toplevel(&h.qh, ());
        top.set_title(title.into());
        wl.commit();
        h.sync(display, state)?;
        xdg.ack_configure(*h.probe.serials.last().unwrap());
        wl.attach(Some(&buf), 0, 0);
        wl.commit();
        h.sync(display, state)?;
        Ok(Self {
            h,
            _kb: kb,
            _pool: pool,
            _buf: buf,
            _wl: wl,
            _xdg: xdg,
            _top: top,
        })
    }
}

fn cmd(target: Target, name: &str, args: Vec<Value>, when: &[&str]) -> KeyAction {
    KeyAction::Command {
        target,
        name: name.into(),
        args,
        when_layouts: when.iter().map(|s| (*s).to_owned()).collect(),
    }
}

fn slice_setup(keys: KeyMatcher<KeyAction>) -> Result<(Display<State>, State), Box<dyn Error>> {
    let size = OutputSize::new(800, 600).unwrap();
    let cols = NonZeroU32::new(2).unwrap();
    let groups = ["a", "b"].map(|name| {
        (
            name.to_owned(),
            vec![
                Layout::max(true, 0, [0; 4]),
                Layout::columns(cols, 2, 0, [0; 4], [0; 4]),
            ],
            0,
        )
    });
    let core = Core::with_groups(size, groups).unwrap();
    let (display, mut state) = setup_with(core, None);
    let kb = state.seat.seat.get_keyboard().unwrap();
    kb.set_xkb_config(
        &mut state,
        XkbConfig {
            rules: "evdev",
            model: "pc105",
            layout: "us",
            variant: "",
            options: Some(String::new()),
        },
    )?;
    state.configure_input(
        keys,
        ChildEnv {
            wayland_display: "qtile-1".into(),
            xdg_cache_home: None,
            xdg_runtime_dir: None,
        },
    );
    Ok((display, state))
}

fn send(state: &mut State, evdev: u32, pressed: bool, time: u32) {
    let key_state = if pressed {
        KeyState::Pressed
    } else {
        KeyState::Released
    };
    handle_key(state, Keycode::new(evdev + 8), key_state, time);
}

#[test]
fn routes_unbound_to_one_client_and_consumes_bound_pairs_across_focus() -> TestResult {
    let base = Modifiers::CONTROL | Modifiers::MOD1;
    let layout_target = Target::Layout {
        group: None,
        layout: None,
    };
    let keys = KeyMatcher::new([
        (
            KeyCombo::new(base, "space"),
            vec![cmd(Target::Root, "next_layout", vec![], &[])],
        ),
        (
            KeyCombo::new(base, "h"),
            vec![cmd(layout_target.clone(), "left", vec![], &["columns"])],
        ),
        (
            KeyCombo::new(base | Modifiers::SHIFT, "b"),
            vec![cmd(
                Target::Window(None),
                "togroup",
                vec![Value::String("b".into())],
                &[],
            )],
        ),
        (
            KeyCombo::new(base, "b"),
            vec![cmd(
                Target::Group(Some("b".into())),
                "toscreen",
                vec![],
                &[],
            )],
        ),
        // Ordered run steps re-check when.layout after the first step switches layouts.
        (
            KeyCombo::new(base, "Return"),
            vec![
                cmd(Target::Root, "next_layout", vec![], &[]),
                cmd(layout_target, "left", vec![], &["columns"]),
            ],
        ),
    ]);
    let (mut display, mut state) = slice_setup(keys)?;
    let mut c1 = Client::map(&mut display, &mut state, "one")?;
    let mut c2 = Client::map(&mut display, &mut state, "two")?;
    c1.h.sync(&mut display, &mut state)?;
    c1.h.probe.keys.clear();
    c2.h.probe.keys.clear();
    state.events.clear();

    // Unmatched key reaches only the focused second client.
    send(&mut state, KEY_A, true, 1);
    send(&mut state, KEY_A, false, 2);
    c1.h.sync(&mut display, &mut state)?;
    c2.h.sync(&mut display, &mut state)?;
    assert!(c1.h.probe.keys.is_empty());
    assert_eq!(c2.h.probe.keys, [(KEY_A, true), (KEY_A, false)]);
    c2.h.probe.keys.clear();

    // In Max, Ctrl+Alt+h fails when.layout=["columns"] so both press and release forward.
    send(&mut state, KEY_CTRL, true, 3);
    send(&mut state, KEY_ALT, true, 4);
    send(&mut state, KEY_H, true, 5);
    send(&mut state, KEY_H, false, 6);
    c2.h.sync(&mut display, &mut state)?;
    assert_eq!(state.core.focus(), Some(WindowId(2)));
    assert!(c2.h.probe.keys.contains(&(KEY_H, true)));
    assert!(c2.h.probe.keys.contains(&(KEY_H, false)));
    c2.h.probe.keys.clear();

    // Switch to Columns; repeat of bound space is suppressed; release stays consumed.
    send(&mut state, KEY_SPACE, true, 7);
    send(&mut state, KEY_SPACE, true, 8);
    send(&mut state, KEY_SPACE, false, 9);
    assert_eq!(state.core.layout_index(), 1);

    // Focus left moves focus to c1 while h is held; release modifiers before h.
    // Neither c1's enter list nor either client's key stream may see h.
    c1.h.probe.enter_keys.clear();
    send(&mut state, KEY_H, true, 10);
    assert_eq!(state.core.focus(), Some(WindowId(1)));
    send(&mut state, KEY_ALT, false, 11);
    send(&mut state, KEY_CTRL, false, 12);
    send(&mut state, KEY_H, false, 13);
    c1.h.sync(&mut display, &mut state)?;
    c2.h.sync(&mut display, &mut state)?;
    assert_eq!(c1.h.probe.enter_keys, [vec![KEY_CTRL, KEY_ALT]]);
    for probe in [&c1.h.probe, &c2.h.probe] {
        assert!(
            probe
                .keys
                .iter()
                .all(|&(k, _)| k != KEY_SPACE && k != KEY_H)
        );
    }

    // Ctrl+Alt+Shift+b matches level-0 "b" and moves window 1 to group b; Ctrl+Alt+b shows b.
    send(&mut state, KEY_CTRL, true, 14);
    send(&mut state, KEY_ALT, true, 15);
    send(&mut state, KEY_SHIFT, true, 16);
    send(&mut state, KEY_B, true, 17);
    send(&mut state, KEY_B, false, 18);
    send(&mut state, KEY_SHIFT, false, 19);
    assert_eq!(
        state.core.active_group().map(|g| g.name.as_str()),
        Some("a")
    );
    assert_eq!(state.core.members(), [WindowId(2)]);
    assert_eq!(state.core.focus(), Some(WindowId(2)));

    send(&mut state, KEY_B, true, 20);
    send(&mut state, KEY_B, false, 21);
    send(&mut state, KEY_ALT, false, 22);
    send(&mut state, KEY_CTRL, false, 23);
    c1.h.sync(&mut display, &mut state)?;
    c2.h.sync(&mut display, &mut state)?;
    assert_eq!(
        state.core.active_group().map(|g| g.name.as_str()),
        Some("b")
    );
    assert_eq!(state.core.members(), [WindowId(1)]);
    assert_eq!(state.core.focus(), Some(WindowId(1)));
    for probe in [&c1.h.probe, &c2.h.probe] {
        assert!(probe.keys.iter().all(|&(k, _)| k != KEY_B));
    }
    let members: Vec<_> = state
        .core
        .groups()
        .map(|g| (g.name.as_str(), g.members.as_slice()))
        .collect();
    assert_eq!(
        members,
        [("a", &[WindowId(2)][..]), ("b", &[WindowId(1)][..])]
    );

    // Multi-step run: switch group b from max to columns, then run layout.left (when=columns).
    let mut c3 = Client::map(&mut display, &mut state, "three")?;
    assert_eq!(state.core.focus(), Some(WindowId(3)));
    send(&mut state, KEY_CTRL, true, 24);
    send(&mut state, KEY_ALT, true, 25);
    send(&mut state, KEY_ENTER, true, 26);
    send(&mut state, KEY_ENTER, false, 27);
    send(&mut state, KEY_ALT, false, 28);
    send(&mut state, KEY_CTRL, false, 29);
    c3.h.sync(&mut display, &mut state)?;
    assert_eq!(state.core.layout_index(), 1);
    assert_eq!(state.core.focus(), Some(WindowId(1)));
    let emitted: Vec<_> = state
        .events
        .iter()
        .map(|e| (e.kind, e.window_id, e.group.as_deref(), e.layout.as_deref()))
        .collect();
    assert_eq!(
        emitted,
        [
            (EventKind::LayoutChange, None, Some("a"), Some("columns")),
            (EventKind::ClientFocus, Some(1), None, None),
            (EventKind::ClientFocus, Some(2), None, None),
            (EventKind::ClientFocus, Some(1), None, None),
            (EventKind::LayoutChange, None, Some("b"), Some("max")),
            (EventKind::ClientManaged, Some(3), Some("b"), None),
            (EventKind::ClientFocus, Some(3), None, None),
            (EventKind::LayoutChange, None, Some("b"), Some("columns")),
            (EventKind::ClientFocus, Some(1), None, None),
        ]
    );
    Ok(())
}

#[test]
fn repeat_stray_release_and_focus_loss_keep_modifiers_clean() -> TestResult {
    let base = Modifiers::CONTROL | Modifiers::MOD1;
    let keys = KeyMatcher::new([(
        KeyCombo::new(base, "Return"),
        vec![cmd(Target::Root, "next_layout", vec![], &[])],
    )]);
    let (mut display, mut state) = slice_setup(keys)?;
    let mut c = Client::map(&mut display, &mut state, "one")?;
    c.h.probe.keys.clear();

    // Keycodes <= 8 and stray releases are ignored without underflow or forwarding.
    handle_key(&mut state, Keycode::new(0), KeyState::Pressed, 1);
    handle_key(&mut state, Keycode::new(8), KeyState::Pressed, 2);
    send(&mut state, KEY_A, false, 3);

    // Duplicate presses on unbound and modifier keys do not double-send or stick xkb refcount.
    send(&mut state, KEY_A, true, 4);
    send(&mut state, KEY_A, true, 5);
    send(&mut state, KEY_A, false, 6);
    send(&mut state, KEY_CTRL, true, 7);
    send(&mut state, KEY_CTRL, true, 8);
    send(&mut state, KEY_CTRL, false, 9);
    c.h.sync(&mut display, &mut state)?;
    assert_eq!(
        c.h.probe.keys,
        [
            (KEY_A, true),
            (KEY_A, false),
            (KEY_CTRL, true),
            (KEY_CTRL, false)
        ]
    );
    let kb = state.seat.seat.get_keyboard().unwrap();
    assert!(!kb.modifier_state().ctrl);

    // Hold Ctrl+Alt+Return (consumed) and toggle CapsLock, then lose host focus.
    send(&mut state, KEY_CAPS, true, 10);
    send(&mut state, KEY_CAPS, false, 11);
    assert!(kb.modifier_state().caps_lock);
    send(&mut state, KEY_CTRL, true, 12);
    send(&mut state, KEY_ALT, true, 13);
    send(&mut state, KEY_ENTER, true, 14);
    assert_eq!(state.core.layout_index(), 1);
    c.h.sync(&mut display, &mut state)?;
    c.h.probe.keys.clear();
    c.h.probe.modifiers.clear();

    handle_event(&mut state, SeatEvent::FocusLost);
    c.h.sync(&mut display, &mut state)?;
    assert!(kb.pressed_keys().is_empty());
    assert_eq!(kb.modifier_state(), ModifiersState::default());
    // Forwarded modifiers get released; consumed Return does not leak a release.
    assert_eq!(c.h.probe.keys, [(KEY_CTRL, false), (KEY_ALT, false)]);
    assert_eq!(c.h.probe.modifiers.last().copied(), Some((0, 0, 0, 0)));

    // Late releases after focus loss are dropped; bare Return now forwards without toggling layout.
    c.h.probe.keys.clear();
    send(&mut state, KEY_ENTER, false, 15);
    send(&mut state, KEY_CTRL, false, 16);
    send(&mut state, KEY_ENTER, true, 17);
    send(&mut state, KEY_ENTER, false, 18);
    c.h.sync(&mut display, &mut state)?;
    assert_eq!(state.core.layout_index(), 1);
    assert_eq!(c.h.probe.keys, [(KEY_ENTER, true), (KEY_ENTER, false)]);
    Ok(())
}

#[test]
fn focus_lost_preserves_active_xkb_layout_with_locked_modifiers() -> TestResult {
    let (mut display, mut state) = slice_setup(KeyMatcher::default())?;
    let kb = state.seat.seat.get_keyboard().unwrap();
    kb.set_xkb_config(
        &mut state,
        XkbConfig {
            rules: "evdev",
            model: "pc105",
            layout: "us,ro",
            variant: "",
            options: Some(String::new()),
        },
    )?;
    let mut c = Client::map(&mut display, &mut state, "one")?;
    kb.with_xkb_state(&mut state, |mut ctx| ctx.set_layout(XkbLayout(1)));
    send(&mut state, KEY_CAPS, true, 1);
    send(&mut state, KEY_CAPS, false, 2);
    send(&mut state, KEY_NUMLOCK, true, 3);
    send(&mut state, KEY_NUMLOCK, false, 4);
    let before = kb.modifier_state();
    assert!(before.caps_lock && before.num_lock);
    assert_eq!(before.serialized.layout_effective, 1);
    c.h.sync(&mut display, &mut state)?;
    c.h.probe.modifiers.clear();

    handle_event(&mut state, SeatEvent::FocusLost);
    c.h.sync(&mut display, &mut state)?;
    let active = kb.with_xkb_state(&mut state, |ctx| ctx.xkb().lock().unwrap().active_layout());
    assert_eq!(active, XkbLayout(1));
    let after = kb.modifier_state();
    assert!(!after.caps_lock && !after.num_lock);
    assert_eq!(
        (
            after.serialized.depressed,
            after.serialized.latched,
            after.serialized.locked,
            after.serialized.layout_effective,
        ),
        (0, 0, 0, 1)
    );
    assert_eq!(c.h.probe.modifiers.last().copied(), Some((0, 0, 0, 1)));

    // A later modifier update must stay on layout 1 instead of reverting to 0.
    send(&mut state, KEY_SHIFT, true, 5);
    send(&mut state, KEY_SHIFT, false, 6);
    c.h.sync(&mut display, &mut state)?;
    assert_eq!(c.h.probe.modifiers.last().copied(), Some((0, 0, 0, 1)));
    Ok(())
}

#[test]
fn keymap_failure_is_reported_and_preserves_existing_keymap() -> TestResult {
    let display = Display::<State>::new()?;
    let bad = XkbConfig {
        rules: "nonexistent-qtile-rules",
        layout: "nonexistent-qtile-layout",
        ..Default::default()
    };
    let err = match SeatGlobals::with_xkb_config(&display.handle(), bad.clone()) {
        Ok(_) => return Err("expected keymap failure".into()),
        Err(err) => err,
    };
    assert!(
        err.to_string().contains("failed to load XKB keymap"),
        "{err}"
    );

    let (mut display, mut state) = slice_setup(KeyMatcher::default())?;
    let kb = state.seat.seat.get_keyboard().unwrap();
    assert!(kb.set_xkb_config(&mut state, bad).is_err());
    let mut c = Client::map(&mut display, &mut state, "one")?;
    send(&mut state, KEY_A, true, 1);
    send(&mut state, KEY_A, false, 2);
    c.h.sync(&mut display, &mut state)?;
    assert_eq!(c.h.probe.keys, [(KEY_A, true), (KEY_A, false)]);
    Ok(())
}

#[test]
fn spawn_handles_missing_executable_and_reaps_exited_children() -> TestResult {
    let dir = env::temp_dir().join(format!("qtile-seat-spawn-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    {
        let _guard = UMASK_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        DirBuilder::new().mode(0o700).create(&dir)?;
    }
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());
    let marker = dir.join("ok");
    let cache = dir.join("cache");
    let base = Modifiers::CONTROL | Modifiers::MOD1;
    let keys = KeyMatcher::new([
        (
            KeyCombo::new(base, "a"),
            vec![KeyAction::Spawn {
                argv: vec!["/nonexistent/qtile-missing-bin".into()],
                when_layouts: vec![],
            }],
        ),
        (
            KeyCombo::new(base, "b"),
            vec![
                KeyAction::Spawn {
                    argv: vec!["/bin/false".into()],
                    when_layouts: vec![],
                },
                KeyAction::Spawn {
                    argv: vec![
                        "/bin/sh".into(),
                        "-c".into(),
                        r#"printf '%s|%s' "$WAYLAND_DISPLAY" "$XDG_CACHE_HOME" > "$1""#.into(),
                        "sh".into(),
                        marker.to_string_lossy().into_owned(),
                    ],
                    when_layouts: vec![],
                },
            ],
        ),
    ]);
    let (mut display, mut state) = slice_setup(keys)?;
    state.spawner = crate::spawn::Spawner::new(ChildEnv {
        wayland_display: "qtile-1".into(),
        xdg_cache_home: Some(cache.clone()),
        xdg_runtime_dir: None,
    });
    let mut c = Client::map(&mut display, &mut state, "one")?;

    send(&mut state, KEY_CTRL, true, 1);
    send(&mut state, KEY_ALT, true, 2);
    // Missing executable must not crash, block, track a child, or stop subsequent bindings.
    send(&mut state, KEY_A, true, 3);
    send(&mut state, KEY_A, false, 4);
    assert_eq!(state.spawner.active_count(), 0);

    send(&mut state, KEY_B, true, 5);
    send(&mut state, KEY_B, false, 6);
    send(&mut state, KEY_ALT, false, 7);
    send(&mut state, KEY_CTRL, false, 8);
    let deadline = Instant::now() + Duration::from_secs(5);
    while state.spawner.active_count() > 0 && Instant::now() < deadline {
        step(&mut display, &mut state)?;
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(state.spawner.active_count(), 0);
    assert_eq!(
        fs::read_to_string(&marker)?,
        format!("qtile-1|{}", cache.to_string_lossy())
    );

    c.h.sync(&mut display, &mut state)?;
    assert!(
        c.h.probe
            .keys
            .iter()
            .all(|&(k, _)| k != KEY_A && k != KEY_B)
    );
    c.h.probe.keys.clear();
    send(&mut state, KEY_A, true, 9);
    send(&mut state, KEY_A, false, 10);
    c.h.sync(&mut display, &mut state)?;
    assert_eq!(c.h.probe.keys, [(KEY_A, true), (KEY_A, false)]);
    Ok(())
}

#[test]
fn dead_focused_client_clears_focus_and_keeps_peer_working() -> TestResult {
    let (mut display, mut state) = slice_setup(KeyMatcher::default())?;
    let mut survivor = Client::map(&mut display, &mut state, "one")?;
    let doomed = Client::map(&mut display, &mut state, "two")?;
    let doomed_peer = doomed.h.peer.clone();
    survivor.h.sync(&mut display, &mut state)?;
    drop(doomed);

    // Input arriving before dispatch must not crash; step retires doomed and focuses survivor.
    send(&mut state, KEY_A, true, 1);
    send(&mut state, KEY_A, false, 2);
    survivor.h.sync(&mut display, &mut state)?;
    assert_eq!(doomed_peer.strong_count(), 0);
    assert_eq!(state.core.focus(), Some(WindowId(1)));
    assert!(survivor.h.probe.keys.is_empty());

    send(&mut state, KEY_B, true, 3);
    send(&mut state, KEY_B, false, 4);
    survivor.h.sync(&mut display, &mut state)?;
    assert_eq!(survivor.h.probe.keys, [(KEY_B, true), (KEY_B, false)]);

    // Dropping the last client leaves no focus and still handles focus_lost safely.
    drop(survivor);
    step(&mut display, &mut state)?;
    assert!(
        state
            .seat
            .seat
            .get_keyboard()
            .unwrap()
            .current_focus()
            .is_none()
    );
    focus_lost(&mut state);
    Ok(())
}

#[test]
fn parses_test_input_events_strictly() {
    assert_eq!(
        parse_test_event("press 28", 7),
        Ok(SeatEvent::Key {
            keycode: Keycode::new(36),
            state: KeyState::Pressed,
            time: 7,
        })
    );
    assert_eq!(
        parse_test_event("release 1", 9),
        Ok(SeatEvent::Key {
            keycode: Keycode::new(9),
            state: KeyState::Released,
            time: 9,
        })
    );
    assert_eq!(parse_test_event("focus_lost", 11), Ok(SeatEvent::FocusLost));
    for bad in [
        "",
        "press",
        "press 0",
        "press -1",
        "press 4294967295",
        "press 28 extra",
        "hold 28",
        "focus_lost 1",
    ] {
        assert!(parse_test_event(bad, 0).is_err(), "{bad}");
    }
}

#[test]
fn reload_keeps_last_good_state_and_swaps_atomically_on_retry() -> TestResult {
    const KEY_R: u32 = 19;
    let base = Modifiers::CONTROL | Modifiers::MOD1;
    let keys = KeyMatcher::new([
        (
            KeyCombo::new(base, "r"),
            vec![cmd(Target::Root, "reload_config", vec![], &[])],
        ),
        (
            KeyCombo::new(base, "space"),
            vec![cmd(Target::Root, "next_layout", vec![], &[])],
        ),
        (
            KeyCombo::new(base, "h"),
            vec![cmd(
                Target::Layout {
                    group: None,
                    layout: None,
                },
                "left",
                vec![],
                &["columns"],
            )],
        ),
    ]);
    let (mut display, mut state) = slice_setup(keys)?;
    assert_eq!(
        state.request_reload(),
        Err("reload unavailable: no config path".into())
    );

    let dir = crate::reload::tests::TempDir::new()?;
    let cfg_path = dir.write("config.toml", b"")?;
    let mut events = calloop::EventLoop::<bool>::try_new()?;
    state.attach_reload(&events.handle(), cfg_path, |ready| *ready = true)?;

    let mut c1 = Client::map(&mut display, &mut state, "one")?;
    let mut c2 = Client::map(&mut display, &mut state, "two")?;
    let mut t = 1;
    let combo = |state: &mut State, key: u32, t: &mut u32| {
        for (code, pressed) in [
            (KEY_CTRL, true),
            (KEY_ALT, true),
            (key, true),
            (key, false),
            (KEY_ALT, false),
            (KEY_CTRL, false),
        ] {
            send(state, code, pressed, *t);
            *t += 1;
        }
    };
    let wait_reload = |events: &mut calloop::EventLoop<'static, bool>,
                       state: &mut State|
     -> Result<Result<(), String>, Box<dyn Error>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut ready = false;
            let left = deadline
                .checked_duration_since(Instant::now())
                .ok_or("timed out waiting for reload")?;
            events.dispatch(Some(left), &mut ready)?;
            if ready && let Some(res) = state.poll_reload() {
                return Ok(res);
            }
        }
    };

    combo(&mut state, KEY_SPACE, &mut t);
    combo(&mut state, KEY_H, &mut t);
    c1.h.sync(&mut display, &mut state)?;
    c2.h.sync(&mut display, &mut state)?;
    let ids = [WindowId(1), WindowId(2)];
    assert_eq!(state.core.members(), ids);
    assert_eq!(state.core.focus(), Some(WindowId(1)));
    assert_eq!(state.core.layout_index(), 1);

    let main_ab = b"include=['keys.toml']\nscreen=[{width=800,height=600}]\n\
        group=[{name='a'},{name='b'}]\nlayout=[{type='max'},{type='columns'}]\n";
    let main_b_only = b"include=['keys.toml']\nscreen=[{width=800,height=600}]\n\
        group=[{name='b'}]\nlayout=[{type='max'},{type='columns'}]\n";
    let new_a = "[[key]]\nbind='control+mod1+a'\nrun=[{cmd='root.next_layout'}]\n";
    let cases: [(&[u8], String, &[&str]); 4] = [
        (
            main_ab,
            format!("{new_a}[[key]]\nbind='$missing+x'\nrun=[{{cmd='root.prev_layout'}}]\n"),
            &["keys.toml", "line 5", "$missing"],
        ),
        (
            main_ab,
            format!("{new_a}[[key]]\nbind='bogus+x'\nrun=[{{cmd='root.prev_layout'}}]\n"),
            &["keys.toml", "line 5", "bogus"],
        ),
        (
            main_ab,
            format!(
                "{new_a}[[key]]\nbind='control+mod1+NotARealKey'\nrun=[{{cmd='root.prev_layout'}}]\n"
            ),
            &["keys.toml", "line 5", "unknown key name", "NotARealKey"],
        ),
        (
            main_b_only,
            new_a.to_owned(),
            &["config.toml", "cannot remove occupied group"],
        ),
    ];
    for (main_body, keys_body, needles) in cases {
        dir.write("keys.toml", keys_body.as_bytes())?;
        dir.write("config.toml", main_body)?;
        state.dirty = false;
        state.events.clear();
        let layout_before = state.core.layout_index();
        combo(&mut state, KEY_R, &mut t);
        assert!(!state.dirty && state.events.is_empty());
        assert_eq!(
            state.request_reload(),
            Err("reload already in progress".into())
        );
        let err = wait_reload(&mut events, &mut state)?
            .err()
            .ok_or("expected reload error")?;
        for needle in needles {
            assert!(err.contains(needle), "missing {needle:?} in {err}");
        }
        assert!(!state.dirty && state.events.is_empty());
        assert_eq!(state.core.members(), ids);
        assert_eq!(state.core.focus(), Some(WindowId(1)));
        assert_eq!(state.core.layout_index(), layout_before);

        c1.h.sync(&mut display, &mut state)?;
        c1.h.probe.keys.clear();
        combo(&mut state, KEY_A, &mut t);
        c1.h.sync(&mut display, &mut state)?;
        assert_eq!(state.core.layout_index(), layout_before);
        assert!(c1.h.probe.keys.contains(&(KEY_A, true)));
        assert!(c1.h.probe.keys.contains(&(KEY_A, false)));

        c1.h.probe.keys.clear();
        combo(&mut state, KEY_SPACE, &mut t);
        c1.h.sync(&mut display, &mut state)?;
        assert_eq!(state.core.layout_index(), 1 - layout_before);
        assert!(c1.h.probe.keys.iter().all(|&(k, _)| k != KEY_SPACE));
    }

    // Valid retry while holding Ctrl+Alt+r must not leak r's release even after unbinding r.
    let valid_keys =
        format!("{new_a}[[key]]\nbind='control+mod1+Page_Up'\nrun=[{{cmd='root.prev_layout'}}]\n");
    dir.write("keys.toml", valid_keys.as_bytes())?;
    dir.write(
        "config.toml",
        b"include=['keys.toml']\nscreen=[{width=800,height=600}]\n\
        group=[{name='a',layout_index=0},{name='b'},{name='c'}]\n\
        layout=[{type='max'},{type='columns'}]\n",
    )?;
    state.dirty = false;
    state.events.clear();
    c1.h.probe.keys.clear();
    for code in [KEY_CTRL, KEY_ALT, KEY_R] {
        send(&mut state, code, true, t);
        t += 1;
    }
    wait_reload(&mut events, &mut state)??;
    assert!(state.dirty);
    let emitted: Vec<_> = state
        .events
        .iter()
        .map(|e| (e.kind, e.window_id, e.group.as_deref(), e.layout.as_deref()))
        .collect();
    assert_eq!(
        emitted,
        [(EventKind::LayoutChange, None, Some("a"), Some("max"))]
    );
    for code in [KEY_R, KEY_ALT, KEY_CTRL] {
        send(&mut state, code, false, t);
        t += 1;
    }
    c1.h.sync(&mut display, &mut state)?;
    assert!(c1.h.probe.keys.iter().all(|&(k, _)| k != KEY_R));
    assert_eq!(state.core.members(), ids);
    assert_eq!(state.core.focus(), Some(WindowId(1)));
    assert_eq!(state.core.layout_index(), 0);
    assert_eq!(state.windows.is_visible(WindowId(1)), Some(true));
    assert_eq!(state.windows.is_visible(WindowId(2)), Some(false));
    let names: Vec<_> = state.core.groups().map(|g| g.name.as_str()).collect();
    assert_eq!(names, ["a", "b", "c"]);

    c1.h.probe.keys.clear();
    combo(&mut state, KEY_SPACE, &mut t);
    c1.h.sync(&mut display, &mut state)?;
    assert_eq!(state.core.layout_index(), 0);
    assert!(c1.h.probe.keys.contains(&(KEY_SPACE, true)));

    c1.h.probe.keys.clear();
    combo(&mut state, KEY_A, &mut t);
    c1.h.sync(&mut display, &mut state)?;
    assert_eq!(state.core.layout_index(), 1);
    assert!(c1.h.probe.keys.iter().all(|&(k, _)| k != KEY_A));
    assert_eq!(state.windows.is_visible(WindowId(2)), Some(true));

    // Evdev 104 (Page_Up) emits XKB keysym Prior and matches the canonicalized binding.
    c1.h.probe.keys.clear();
    combo(&mut state, 104, &mut t);
    c1.h.sync(&mut display, &mut state)?;
    assert_eq!(state.core.layout_index(), 0);
    assert!(c1.h.probe.keys.iter().all(|&(k, _)| k != 104));
    Ok(())
}
