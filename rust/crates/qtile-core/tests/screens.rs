use qtile_core::command::{LayoutKey, Map, Target, TargetStep, ToScreen};
use qtile_core::layout::{Layout, Placement};
use qtile_core::{
    Core, Effect, Event, OutputId, OutputInfo, OutputSize, Rect, ReserveSource, ScreenId, Struts,
    WindowId,
};
use serde_json::json;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn rect(x: i32, y: i32, w: i32, h: i32) -> Result<Rect> {
    Ok(Rect {
        x,
        y,
        size: OutputSize::new(w, h).ok_or("size")?,
    })
}

fn out(id: u64, port: Option<&str>, serial: Option<&str>, rect: Rect) -> OutputInfo {
    let tag = port.map(str::to_owned);
    OutputInfo {
        id: OutputId(id),
        port: tag,
        make: serial.map(|_| "Acme".into()),
        model: serial.map(|_| "M".into()),
        serial: serial.map(str::to_owned),
        rect,
        reserved: Struts::default(),
    }
}

fn dual_core() -> Result<Core> {
    let size = OutputSize::new(800, 600).ok_or("size")?;
    let groups = ["a", "b"].map(|n| (n.into(), vec![Layout::max(true, 0, [0; 4])], 0));
    let mut core = Core::with_groups(size, groups).ok_or("groups")?;
    core.handle(Event::SyncOutputs(vec![
        out(1, Some("DP-1"), Some("S1"), rect(0, 0, 800, 600)?),
        out(2, Some("DP-2"), Some("S2"), rect(800, 0, 1000, 600)?),
    ]));
    Ok(core)
}

fn place(x: i32, y: i32, w: i32, h: i32) -> Result<Placement> {
    Ok(Placement {
        x,
        y,
        border: 0,
        size: OutputSize::new(w, h).ok_or("size")?,
    })
}

#[test]
fn group_swap_and_togroup_between_visible_screens() -> Result {
    let mut core = dual_core()?;
    core.handle(Event::Map("left".into()));
    let fx = core.handle(Event::FocusScreen(ScreenId(1)));
    assert_eq!(
        fx,
        [Effect::Focus(None), Effect::WarpPointer { x: 1300, y: 300 }]
    );
    core.handle(Event::Map("right".into()));
    let [w1, w2] = [WindowId(1), WindowId(2)];
    let (a, b) = (
        core.group_entries().next().ok_or("a")?.0,
        core.group_entries().nth(1).ok_or("b")?.0,
    );

    // Swapping keeps both windows visible and exchanges screen rects.
    let fx = core.handle(Event::ToScreen {
        group: a,
        screen: None,
    });
    assert_eq!(
        fx,
        [
            Effect::Place(w1, place(800, 0, 1000, 600)?),
            Effect::Place(w2, place(0, 0, 800, 600)?),
            Effect::Focus(Some(w1)),
        ]
    );
    assert_eq!(core.placement(w1), Some((place(800, 0, 1000, 600)?, true)));
    assert_eq!(core.placement(w2), Some((place(0, 0, 800, 600)?, true)));

    // Move w1 to visible group b on screen 0 without switching.
    let fx = core.handle(Event::ToGroup {
        window: w1,
        group: b,
        switch_group: false,
    });
    assert_eq!(
        fx,
        [
            Effect::Hide(w2),
            Effect::Place(w1, place(0, 0, 800, 600)?),
            Effect::Focus(None),
        ]
    );
    // Focus w1 on screen 0 with warp, then move it back with switch_group=true (swaps).
    assert_eq!(
        core.handle(Event::Focus {
            window: w1,
            warp: true
        }),
        [
            Effect::Focus(Some(w1)),
            Effect::WarpPointer { x: 400, y: 300 }
        ]
    );
    core.handle(Event::ToGroup {
        window: w1,
        group: a,
        switch_group: true,
    });
    assert_eq!(core.current_screen(), ScreenId(0));
    assert_eq!(core.active_group().map(|g| g.name.as_str()), Some("a"));
    assert_eq!(core.placement(w1), Some((place(0, 0, 800, 600)?, true)));
    Ok(())
}

#[test]
fn hotplug_affinity_autogen_unplug_replug_and_zero_outputs() -> Result {
    let size = OutputSize::new(800, 600).ok_or("size")?;
    let groups = ["a", "b"].map(|n| (n.into(), vec![Layout::max(true, 0, [0; 4])], 0));
    let mut core = Core::with_groups(size, groups).ok_or("groups")?;
    let b_id = core.group_entries().nth(1).ok_or("b")?.0;
    core.set_group_affinity(b_id, Some(1));

    let dp1 = out(1, Some("DP-1"), Some("S1"), rect(0, 0, 800, 600)?);
    let dp2 = out(2, Some("DP-2"), Some("S2"), rect(800, 0, 800, 600)?);
    let dp3 = out(3, Some("DP-3"), Some("S3"), rect(1600, 0, 800, 600)?);
    core.handle(Event::SyncOutputs(vec![
        dp1.clone(),
        dp2.clone(),
        dp3.clone(),
    ]));
    let names: Vec<_> = core.groups().map(|g| g.name.as_str()).collect();
    assert_eq!(names, ["a", "b", "autogen_3"]);
    assert_eq!(
        core.dispatch(&Target::Screen(Some(1)), "info", &[], &Map::new(), false)?
            .value
            .pointer("/group"),
        Some(&json!("b"))
    );

    // Reorder outputs with moved geometry; focus stays on the same physical output (DP-3).
    core.handle(Event::FocusScreen(ScreenId(2)));
    core.handle(Event::Map("on-autogen".into()));
    let moved_dp3 = out(99, Some("DP-3"), Some("S3"), rect(-800, 0, 800, 600)?);
    core.handle(Event::SyncOutputs(vec![
        moved_dp3.clone(),
        dp1.clone(),
        dp2.clone(),
    ]));
    assert_eq!(core.current_screen(), ScreenId(0));
    assert_eq!(
        core.active_group().map(|g| g.name.as_str()),
        Some("autogen_3")
    );
    assert_eq!(
        core.placement(WindowId(1)),
        Some((place(-800, 0, 800, 600)?, true))
    );

    // Unplug DP-3 hides its window while keeping it alive; replug restores it.
    core.handle(Event::SyncOutputs(vec![dp1.clone(), dp2.clone()]));
    assert_eq!(
        core.placement(WindowId(1)),
        Some((place(-800, 0, 800, 600)?, false))
    );
    core.handle(Event::SyncOutputs(vec![dp1, dp2, moved_dp3]));
    assert_eq!(core.placement(WindowId(1)).map(|(_, v)| v), Some(true));

    // Zero outputs keep one fallback screen and preserve all windows.
    core.handle(Event::SyncOutputs(vec![]));
    assert_eq!(
        core.dispatch(&Target::Root, "get_screens", &[], &Map::new(), false)?
            .value
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    assert_eq!(core.title(WindowId(1)), Some("on-autogen"));

    // All-None metadata outputs never merge; they stay distinct by OutputId.
    core.handle(Event::SyncOutputs(vec![
        out(10, None, None, rect(0, 0, 640, 480)?),
        out(11, None, None, rect(640, 0, 640, 480)?),
    ]));
    assert_eq!(
        core.dispatch(
            &Target::Root,
            "items",
            &[json!("screen")],
            &Map::new(),
            false
        )?
        .value,
        json!([true, [0, 1]])
    );
    Ok(())
}

#[test]
fn struts_are_idempotent_clamped_and_negative_origins_offset_placements() -> Result {
    let mut core = dual_core()?;
    core.handle(Event::SyncOutputs(vec![out(
        1,
        Some("DP-1"),
        Some("S1"),
        rect(-1920, -1080, 1920, 1080)?,
    )]));
    core.handle(Event::Map("neg".into()));
    let w1 = WindowId(1);
    assert_eq!(
        core.placement(w1),
        Some((place(-1920, -1080, 1920, 1080)?, true))
    );

    let bar = Event::SetReserve {
        screen: ScreenId(0),
        source: ReserveSource::LayerShell,
        struts: Struts {
            top: 30,
            ..Struts::default()
        },
    };
    assert_eq!(
        core.handle(bar),
        [Effect::Place(w1, place(-1920, -1050, 1920, 1050)?)]
    );
    // Repeated identical SetReserve is a no-op (no drift).
    assert!(
        core.handle(Event::SetReserve {
            screen: ScreenId(0),
            source: ReserveSource::LayerShell,
            struts: Struts {
                top: 30,
                ..Struts::default()
            },
        })
        .is_empty()
    );
    // Second source stacks via saturating_add; oversized struts clamp usable rect to 1x1.
    core.handle(Event::SetReserve {
        screen: ScreenId(0),
        source: ReserveSource::Bar,
        struts: Struts {
            left: u32::MAX,
            right: 50,
            top: 20,
            bottom: u32::MAX,
        },
    });
    assert_eq!(core.placement(w1), Some((place(-1, -1030, 1, 1)?, true)));
    // Clearing Bar restores LayerShell's 30px top strut cleanly.
    core.handle(Event::SetReserve {
        screen: ScreenId(0),
        source: ReserveSource::Bar,
        struts: Struts::default(),
    });
    assert_eq!(
        core.placement(w1),
        Some((place(-1920, -1050, 1920, 1050)?, true))
    );
    Ok(())
}

#[test]
fn screen_commands_and_selectors_work_across_outputs() -> Result {
    let mut core = dual_core()?;
    let call = |c: &mut Core, target, name, args: &[serde_json::Value]| {
        c.dispatch(&target, name, args, &Map::new(), false)
            .map(|o| o.value)
    };
    assert_eq!(
        call(&mut core, Target::Root, "to_screen", &[json!(1)])?,
        json!(null)
    );
    assert_eq!(core.current_screen(), ScreenId(1));
    assert_eq!(
        call(&mut core, Target::Screen(None), "info", &[])?.pointer("/x"),
        Some(&json!(800))
    );
    call(&mut core, Target::Root, "next_screen", &[])?;
    assert_eq!(core.current_screen(), ScreenId(0));
    call(&mut core, Target::Root, "prev_screen", &[])?;
    assert_eq!(core.current_screen(), ScreenId(1));
    assert_eq!(
        core.resolve_target(&[TargetStep::Screen(Some(1)), TargetStep::Group(None)])?,
        Target::Group(Some("b".into()))
    );
    assert!(call(&mut core, Target::Root, "to_screen", &[json!(-1)]).is_err());
    let huge_err = call(&mut core, Target::Root, "to_screen", &[json!(u64::MAX)])
        .err()
        .ok_or("expected overflow error")?;
    assert!(huge_err.message.contains(&u64::MAX.to_string()));
    assert!(
        core.dispatch(
            &Target::Root,
            "reconfigure_screens",
            &[json!(1), json!("ignored")],
            &Map::from_iter([("event".into(), json!(true))]),
            false
        )?
        .effects
        .is_empty()
    );
    assert_eq!(
        call(&mut core, Target::Root, "items", &[json!("screen")])?,
        json!([true, [0, 1]])
    );
    // Out-of-range to_screen is a no-op matching baseline focus_screen.
    assert!(
        core.dispatch(&Target::Root, "to_screen", &[json!(5)], &Map::new(), false)?
            .effects
            .is_empty()
    );
    // Reloading groups with two screens keeps both assigned without collisions.
    core.reload_groups([
        ("x".into(), vec![Layout::max(true, 0, [0; 4])], 0),
        ("y".into(), vec![Layout::max(true, 0, [0; 4])], 0),
    ])?;
    assert_ne!(
        call(&mut core, Target::Screen(Some(0)), "info", &[])?.pointer("/group"),
        call(&mut core, Target::Screen(Some(1)), "info", &[])?.pointer("/group")
    );
    Ok(())
}

#[test]
fn review_regressions_toscreen_os_reserve_dup_identity_and_offscreen_raise() -> Result {
    // 1. Core::toscreen with screen: Some(1) swaps onto non-current screen 1.
    let mut core = dual_core()?;
    core.handle(Event::Map("left".into()));
    core.handle(Event::FocusScreen(ScreenId(1)));
    core.handle(Event::Map("right".into()));
    core.handle(Event::FocusScreen(ScreenId(0)));
    let ev = core.toscreen(
        "a",
        ToScreen {
            screen: Some(1),
            toggle: false,
        },
    )?;
    core.handle(ev);
    assert_eq!(core.current_screen(), ScreenId(0));
    assert_eq!(core.active_group().map(|g| g.name.as_str()), Some("b"));
    assert_eq!(
        core.placement(WindowId(1)),
        Some((place(800, 0, 1000, 600)?, true))
    );

    // 2. OutputInfo.reserved clears across zero-output fallback when a zero-reserve output returns.
    let mut with_os = out(1, Some("DP-1"), Some("S1"), rect(0, 0, 800, 600)?);
    with_os.reserved = Struts {
        top: 30,
        ..Struts::default()
    };
    let mut core = Core::new(OutputSize::new(800, 600).ok_or("size")?);
    core.handle(Event::SyncOutputs(vec![with_os]));
    core.handle(Event::Map("win".into()));
    assert_eq!(
        core.placement(WindowId(1)),
        Some((place(0, 30, 800, 570)?, true))
    );
    core.handle(Event::SyncOutputs(vec![]));
    core.handle(Event::SyncOutputs(vec![out(
        2,
        Some("DP-2"),
        Some("S2"),
        rect(0, 0, 800, 600)?,
    )]));
    assert_eq!(
        core.placement(WindowId(1)),
        Some((place(0, 0, 800, 600)?, true))
    );

    // 3. Duplicate identical hardware metadata stays as two distinct screens.
    let dup = out(5, Some("DP-1"), Some("SAME"), rect(0, 0, 800, 600)?);
    let mut dup2 = dup.clone();
    dup2.rect = rect(800, 0, 800, 600)?;
    core.handle(Event::SyncOutputs(vec![dup, dup2]));
    assert_eq!(
        core.dispatch(
            &Target::Root,
            "items",
            &[json!("screen")],
            &Map::new(),
            false
        )?
        .value,
        json!([true, [0, 1]])
    );

    // 4. Non-current screen layered Max emits Raise on navigate_layout and ToGroup(switch=false).
    let size = OutputSize::new(800, 600).ok_or("size")?;
    let groups = ["a", "b"].map(|n| (n.into(), vec![Layout::max(false, 0, [0; 4])], 0));
    let mut layered = Core::with_groups(size, groups).ok_or("groups")?;
    layered.handle(Event::SyncOutputs(vec![
        out(1, Some("DP-1"), Some("S1"), rect(0, 0, 800, 600)?),
        out(2, Some("DP-2"), Some("S2"), rect(800, 0, 800, 600)?),
    ]));
    layered.handle(Event::FocusScreen(ScreenId(1)));
    layered.handle(Event::Map("b1".into()));
    layered.handle(Event::Map("b2".into()));
    layered.handle(Event::FocusScreen(ScreenId(0)));
    layered.handle(Event::Map("a1".into()));
    let b_l0 = layered.resolve_target(&[
        TargetStep::Group(Some("b".into())),
        TargetStep::Layout(Some(LayoutKey::Index(0))),
    ])?;
    let nav = layered.dispatch(&b_l0, "down", &[], &Map::new(), false)?;
    assert!(nav.effects.contains(&Effect::Raise(WindowId(1))));
    let b_id = layered.group_entries().nth(1).ok_or("b")?.0;
    let send = layered.handle(Event::ToGroup {
        window: WindowId(3),
        group: b_id,
        switch_group: false,
    });
    assert!(send.contains(&Effect::Raise(WindowId(3))));
    Ok(())
}
