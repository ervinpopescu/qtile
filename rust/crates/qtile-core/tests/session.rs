use qtile_core::command::{
    ErrorKind, LayoutKey, Map, ObjectKind, Target, is_allowed_when_locked, registry,
};
use qtile_core::layout::Layout;
use qtile_core::{
    Capabilities, Core, Effect, Event, IdleTimeout, InhibitorId, InhibitorKind, LockState,
    OutputSize, WindowId, WindowMeta, WindowState,
};
use serde_json::json;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn setup() -> Result<Core> {
    let size = OutputSize::new(800, 600).ok_or("size")?;
    let groups = ["a", "b"].map(|name| (name.into(), vec![Layout::max(true, 0, [0; 4])], 0));
    Core::with_groups(size, groups).ok_or_else(|| "groups".into())
}

fn target_for(object: ObjectKind, layout: Option<&'static str>) -> Target {
    match object {
        ObjectKind::Core => Target::Core,
        ObjectKind::Root => Target::Root,
        ObjectKind::Group => Target::Group(None),
        ObjectKind::Layout => Target::Layout {
            group: None,
            layout: layout.map(|l| LayoutKey::Name(l.to_ascii_lowercase())),
        },
        ObjectKind::Window => Target::Window(None),
        ObjectKind::Screen => Target::Screen(None),
    }
}

#[test]
fn lock_and_crashed_allow_only_four_commands_and_crashed_is_sticky() -> Result {
    let mut core = setup()?;
    core.handle(Event::Map("one".into()));
    assert!(!core.is_locked());
    assert_eq!(
        core.dispatch(
            &Target::Core,
            "session_lock_status",
            &[],
            &Map::new(),
            false
        )?
        .value,
        json!(false)
    );

    // Every registered command except commands and core.{flush,change_vt,session_lock_status}
    // must be blocked in both Locked and Crashed states.
    for state in [LockState::Locked, LockState::Crashed] {
        core.handle(Event::SessionLock(state));
        assert_eq!(core.lock_state(), state);
        assert!(core.is_locked());
        for spec in registry() {
            let allowed = spec.name == "commands"
                || (spec.object == ObjectKind::Core
                    && matches!(spec.name, "flush" | "change_vt" | "session_lock_status"));
            assert_eq!(
                spec.allow_when_locked, allowed,
                "{:?}.{}",
                spec.object, spec.name
            );
            assert_eq!(
                is_allowed_when_locked(spec.object, spec.name),
                allowed,
                "{:?}.{}",
                spec.object,
                spec.name
            );
            assert_eq!(
                core.check_locked(spec.object, spec.name).is_ok(),
                allowed,
                "{:?}.{}",
                spec.object,
                spec.name
            );
            if spec.layout == Some("Columns") {
                continue;
            }
            let target = target_for(spec.object, spec.layout);
            let args = match (spec.object, spec.name) {
                (ObjectKind::Core, "change_vt") => vec![json!(2)],
                (_, "items") => vec![json!("group")],
                _ => vec![],
            };
            let res = core.dispatch(&target, spec.name, &args, &Map::new(), false);
            if allowed {
                let out = res?;
                if (spec.object, spec.name) == (ObjectKind::Core, "change_vt") {
                    assert_eq!(out.value, json!(true));
                    assert_eq!(out.effects, [Effect::ChangeVt(2)]);
                } else if (spec.object, spec.name) == (ObjectKind::Core, "session_lock_status") {
                    assert_eq!(out.value, json!(true));
                }
            } else {
                let err = res.err().ok_or("expected lock rejection")?;
                assert_eq!(err.kind, ErrorKind::CommandError);
                assert!(err.message.contains("locked"), "{}: {err}", spec.name);
            }
        }
        assert!(
            core.dispatch(&Target::Core, "change_vt", &[json!(0)], &Map::new(), false)
                .is_err()
        );
        let huge = core
            .dispatch(
                &Target::Core,
                "change_vt",
                &[json!(u64::MAX)],
                &Map::new(),
                false,
            )
            .err()
            .ok_or("expected out-of-range vt rejection")?;
        assert!(huge.message.contains(&u64::MAX.to_string()), "{huge}");
    }

    // Crashed never flips back to Unlocked or Locked.
    assert!(
        core.handle(Event::SessionLock(LockState::Unlocked))
            .is_empty()
    );
    assert_eq!(core.lock_state(), LockState::Crashed);
    assert!(
        core.handle(Event::SessionLock(LockState::Locked))
            .is_empty()
    );
    assert_eq!(core.lock_state(), LockState::Crashed);
    Ok(())
}

#[test]
fn idle_respects_visibility_lock_state_and_reports_inhibited_timeouts() -> Result {
    let mut core = setup()?;
    let b = core.group_entries().nth(1).ok_or("b")?.0;
    core.handle(Event::Map("media".into()));
    core.handle(Event::Map("cover".into()));
    let (w1, w2) = (WindowId(1), WindowId(2));
    let (app, layer, lock, manual) = (
        InhibitorId(1),
        InhibitorId(2),
        InhibitorId(3),
        InhibitorId(4),
    );

    assert_eq!(
        core.set_idle_timers(vec![300, 60, 0, 300]),
        [Effect::SetIdleTimers(vec![60, 300])]
    );
    assert!(core.set_idle_timers(vec![60, 300]).is_empty());

    // Hidden application inhibitor stays inactive until its window becomes visible.
    assert!(
        core.handle(Event::AddInhibitor {
            id: app,
            kind: InhibitorKind::Application(w1),
        })
        .is_empty()
    );
    let fx = core.handle(Event::Focus {
        window: w1,
        warp: false,
    });
    assert_eq!(fx.last(), Some(&Effect::SetIdleInhibited(true)));

    // Timeout still carries inhibited = true, matching qw/server.c:1411-1416.
    assert!(core.handle(Event::IdleTimeout { seconds: 60 }).is_empty());
    assert!(core.idle_state().is_idle);
    assert_eq!(
        core.idle_state().last_timeout,
        Some(IdleTimeout {
            seconds: 60,
            inhibited: true,
        })
    );
    core.handle(Event::IdleResume);
    assert!(!core.idle_state().is_idle);
    assert_eq!(core.idle_state().last_timeout, None);

    // Switching groups hides w1 and drops inhibition; Layer/Manual activate only when unlocked.
    assert_eq!(
        core.handle(Event::ToScreen {
            group: b,
            screen: None,
        })
        .last(),
        Some(&Effect::SetIdleInhibited(false))
    );
    assert_eq!(
        core.handle(Event::AddInhibitor {
            id: layer,
            kind: InhibitorKind::Layer { visible: true },
        }),
        [Effect::SetIdleInhibited(true)]
    );
    core.handle(Event::AddInhibitor {
        id: manual,
        kind: InhibitorKind::Manual,
    });
    // Locking drops Application, Layer, and Manual; only visible SessionLock counts.
    assert_eq!(
        core.handle(Event::SessionLock(LockState::Locked)),
        [Effect::SetIdleInhibited(false)]
    );
    assert!(
        core.handle(Event::AddInhibitor {
            id: lock,
            kind: InhibitorKind::SessionLock { visible: false },
        })
        .is_empty()
    );
    assert_eq!(
        core.handle(Event::AddInhibitor {
            id: lock,
            kind: InhibitorKind::SessionLock { visible: true },
        }),
        [Effect::SetIdleInhibited(true)]
    );
    // Crashed keeps the same rule: visible SessionLock counts, others do not.
    assert!(
        core.handle(Event::SessionLock(LockState::Crashed))
            .is_empty()
    );
    assert_eq!(
        core.handle(Event::RemoveInhibitor(lock)),
        [Effect::SetIdleInhibited(false)]
    );
    assert!(core.handle(Event::IdleTimeout { seconds: 300 }).is_empty());
    assert_eq!(
        core.idle_state().last_timeout,
        Some(IdleTimeout {
            seconds: 300,
            inhibited: false,
        })
    );
    assert!(core.handle(Event::Remove(w2)).is_empty());
    Ok(())
}

#[test]
fn window_workspace_hooks_and_capability_gated_shutdown() -> Result {
    let mut core = setup()?;
    core.handle(Event::Map("one".into()));
    let w1 = WindowId(1);
    let state = WindowState {
        fullscreen: true,
        maximized: false,
        minimized: false,
        urgent: true,
    };

    // Without workspace_export or owns_clients, workspace hooks and Shutdown omit those effects.
    assert!(
        core.handle(Event::AddGroup {
            name: "extra".into(),
            screen_affinity: None,
        })
        .is_empty()
    );
    assert_eq!(
        core.handle(Event::SetWindowState { window: w1, state }),
        [Effect::SyncToplevel(w1)]
    );
    assert_eq!(core.handle(Event::Shutdown), [Effect::Shutdown]);

    // With both capabilities enabled, hooks emit SyncWorkspaces and Shutdown closes live clients.
    core.set_capabilities(Capabilities {
        owns_clients: true,
        workspace_export: true,
        ..Capabilities::default()
    });
    assert_eq!(
        core.handle(Event::AddGroup {
            name: "docs".into(),
            screen_affinity: Some(1),
        }),
        [Effect::SyncWorkspaces]
    );
    let docs = core
        .group_entries()
        .find(|(_, g)| g.name == "docs")
        .ok_or("docs")?
        .0;
    let meta = WindowMeta {
        title: Some("notes".into()),
        app_id: Some("org.example.notes".into()),
        ..WindowMeta::default()
    };
    assert_eq!(
        core.handle(Event::SetWindowMeta {
            window: w1,
            meta: meta.clone(),
        }),
        [Effect::SyncToplevel(w1)]
    );
    assert_eq!(core.title(w1), Some("notes"));
    assert_eq!(core.window_meta(w1), Some(&meta));
    assert_eq!(
        core.handle(Event::SetWindowState {
            window: w1,
            state: WindowState {
                urgent: false,
                ..state
            },
        }),
        [Effect::SyncToplevel(w1), Effect::SyncWorkspaces]
    );
    assert_eq!(core.window_state(w1).map(|s| s.fullscreen), Some(true));
    assert_eq!(core.handle(Event::RequestClose(w1)), [Effect::Close(w1)]);

    // Removing the active group moves w1 to another group and emits SyncWorkspaces.
    let first = core.active_group_id().ok_or("active")?;
    assert!(
        core.handle(Event::RemoveGroup(first))
            .contains(&Effect::SyncWorkspaces)
    );
    assert_eq!(core.title(w1), Some("notes"));
    assert!(
        core.handle(Event::RemoveGroup(docs))
            .contains(&Effect::SyncWorkspaces)
    );
    // Cannot drop below one group per screen.
    let last_two: Vec<_> = core.group_entries().map(|(id, _)| id).collect();
    let [g0, g1] = last_two.as_slice() else {
        return Err("expected 2 groups".into());
    };
    core.handle(Event::RemoveGroup(*g0));
    assert!(core.handle(Event::RemoveGroup(*g1)).is_empty());
    assert_eq!(
        core.handle(Event::Shutdown),
        [Effect::Close(w1), Effect::Shutdown]
    );

    // Removing an urgent window (visible or hidden) emits SyncWorkspaces; non-urgent does not.
    core.handle(Event::Map("hidden-urgent".into()));
    core.handle(Event::Map("visible-urgent".into()));
    core.handle(Event::Map("plain".into()));
    let (w2, w3, w4) = (WindowId(2), WindowId(3), WindowId(4));
    let urgent = WindowState {
        urgent: true,
        ..WindowState::default()
    };
    core.handle(Event::SetWindowState {
        window: w2,
        state: urgent,
    });
    assert!(
        core.handle(Event::Remove(w2))
            .contains(&Effect::SyncWorkspaces)
    );
    assert!(
        !core
            .handle(Event::Remove(w4))
            .contains(&Effect::SyncWorkspaces)
    );
    core.handle(Event::SetWindowState {
        window: w3,
        state: urgent,
    });
    assert!(
        core.handle(Event::Remove(w3))
            .contains(&Effect::SyncWorkspaces)
    );
    Ok(())
}
