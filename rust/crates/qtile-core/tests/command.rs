use qtile_core::command::{
    ErrorKind, LayoutKey, ObjectKind, Target, TargetStep, registry, validate_command_call,
};
use qtile_core::layout::{COLUMNS_COMMANDS, Layout, MAX_COMMANDS};
use qtile_core::{Core, Effect, Event, OutputSize, WindowId};
use serde_json::{Map, Value, json};
use std::num::NonZeroU32;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn setup() -> Result<Core> {
    let cols = NonZeroU32::new(2).ok_or("cols")?;
    let groups = ["a", "b", "1"].map(|name| {
        (
            name.into(),
            vec![
                Layout::max(true, 0, [0; 4]),
                Layout::columns(cols, 2, 0, [0; 4], [0; 4]),
            ],
            0,
        )
    });
    Core::with_groups(OutputSize::new(800, 600).ok_or("size")?, groups)
        .ok_or_else(|| "groups".into())
}

fn call(core: &mut Core, target: &Target, name: &str, args: &[Value]) -> Result<Value> {
    Ok(core.dispatch(target, name, args, &Map::new(), false)?.value)
}

#[test]
fn root_queries_numeric_groups_and_command_metadata() -> Result {
    let mut core = setup()?;
    assert_eq!(call(&mut core, &Target::Root, "status", &[])?, json!("OK"));
    assert_eq!(call(&mut core, &Target::Root, "windows", &[])?, json!([]));
    assert_eq!(
        call(&mut core, &Target::Root, "items", &[json!("group")])?,
        json!([true, ["a", "b", "1"]])
    );
    assert_eq!(
        call(&mut core, &Target::Root, "items", &[json!("layout")])?,
        json!([true, [0, 1]])
    );
    assert_eq!(
        call(&mut core, &Target::Root, "items", &[json!("screen")])?,
        json!([true, [0]])
    );
    assert_eq!(
        call(&mut core, &Target::Root, "items", &[json!("missing")])?,
        json!([false, null])
    );

    core.handle(Event::Map("one".into()));
    assert_eq!(
        call(&mut core, &Target::Root, "windows", &[])?,
        json!([{"id": 1, "name": "one", "group": "a", "x": 0, "y": 0, "width": 800, "height": 600, "visible": true}])
    );
    let groups = call(&mut core, &Target::Root, "get_groups", &[])?;
    assert_eq!(groups.pointer("/a/layout"), Some(&json!("max")));
    assert_eq!(
        groups.pointer("/a/layouts"),
        Some(&json!(["max", "columns"]))
    );
    assert_eq!(groups.pointer("/a/windows"), Some(&json!(["one"])));
    assert_eq!(groups.pointer("/a/screen"), Some(&json!(0)));
    assert_eq!(groups.pointer("/1/name"), Some(&json!("1")));
    assert_eq!(groups.pointer("/1/screen"), Some(&Value::Null));
    assert_eq!(
        call(&mut core, &Target::Root, "get_screens", &[])?,
        json!([{"index": 0, "group": "a", "x": 0, "y": 0, "width": 800, "height": 600}])
    );
    let cmds = call(&mut core, &Target::Root, "commands", &[])?;
    assert!(cmds.as_array().is_some_and(|l| {
        l.contains(&json!("status"))
            && l.contains(&json!("reload_config"))
            && !l.contains(&json!("eval"))
    }));
    for s in registry() {
        assert!(s.name != "eval" && matches!(s.layout, None | Some("Max" | "Columns")));
    }
    let names = |c| -> Vec<_> {
        registry()
            .iter()
            .filter(|s| s.layout == Some(c))
            .map(|s| s.name)
            .collect()
    };
    assert_eq!(names("Max"), MAX_COMMANDS.map(|(n, _)| n));
    assert_eq!(names("Columns"), COLUMNS_COMMANDS.map(|(n, _)| n));
    Ok(())
}

#[test]
fn dispatches_group_layout_window_screen_and_chains() -> Result {
    let mut core = setup()?;
    core.handle(Event::Map("one".into()));
    core.handle(Event::Map("two".into()));

    assert_eq!(
        call(&mut core, &Target::Root, "next_layout", &[])?,
        Value::Null
    );
    assert_eq!(core.layout_index(), 1);
    let grp_b = core.resolve_target(&[TargetStep::Group(Some("b".into()))])?;
    call(&mut core, &Target::Root, "prev_layout", &[json!("b")])?;
    assert_eq!(
        call(&mut core, &grp_b, "info", &[])?.pointer("/layout"),
        Some(&json!("columns"))
    );
    call(&mut core, &Target::Root, "prev_layout", &[json!("a")])?;
    assert_eq!(core.layout_index(), 0);
    // Navigating an inactive layout on the active group updates focus and arranges.
    let inactive = core.resolve_target(&[TargetStep::Layout(Some(LayoutKey::Index(1)))])?;
    let nav = core.dispatch(&inactive, "left", &[], &Map::new(), false)?;
    assert!(nav.effects.contains(&Effect::Focus(Some(WindowId(1)))));
    call(&mut core, &inactive, "right", &[])?;
    assert_eq!(core.focus(), Some(WindowId(2)));

    let cols = core.resolve_target(&[
        TargetStep::Group(Some("b".into())),
        TargetStep::Layout(Some(LayoutKey::Index(1))),
    ])?;
    assert!(
        call(&mut core, &cols, "commands", &[])?
            .as_array()
            .is_some_and(|l| l.contains(&json!("toggle_split")))
    );
    assert_eq!(
        call(&mut core, &cols, "info", &[])?.pointer("/name"),
        Some(&json!("columns"))
    );

    let out = core.dispatch(
        &Target::Window(Some(WindowId(1))),
        "togroup",
        &[json!("1")],
        &Map::from_iter([("switch_group".into(), json!(false))]),
        false,
    )?;
    assert_eq!(out.effects, []);
    let numeric = Target::Group(Some("1".into()));
    assert_eq!(
        call(&mut core, &numeric, "items", &[json!("window")])?,
        json!([true, [1]])
    );
    assert_eq!(
        call(&mut core, &numeric, "info", &[])?.pointer("/windows"),
        Some(&json!(["one"]))
    );

    let to_1 = core.dispatch(&numeric, "toscreen", &[], &Map::new(), false)?;
    let p = core.placement(WindowId(1)).ok_or("p")?.0;
    assert_eq!(
        to_1.effects,
        [
            Effect::Hide(WindowId(2)),
            Effect::Show(WindowId(1), p),
            Effect::Focus(Some(WindowId(1)))
        ]
    );
    assert_eq!(
        core.resolve_target(&[TargetStep::Screen(Some(0)), TargetStep::Group(None)])?,
        Target::Group(Some("1".into()))
    );
    assert_eq!(
        core.resolve_target(&[
            TargetStep::Screen(Some(0)),
            TargetStep::Group(Some("1".into())),
        ])?,
        Target::Group(Some("1".into()))
    );
    assert!(
        core.resolve_target(&[
            TargetStep::Screen(Some(0)),
            TargetStep::Group(Some("a".into())),
        ])
        .is_err()
    );
    core.set_title(WindowId(1), "renamed".into());
    core.set_title(WindowId(99), "ghost".into());
    assert_eq!(
        call(&mut core, &numeric, "info", &[])?.pointer("/windows"),
        Some(&json!(["renamed"]))
    );
    assert_eq!(core.title(WindowId(99)), None);
    assert_eq!(
        call(
            &mut core,
            &Target::Screen(Some(0)),
            "items",
            &[json!("group")]
        )?,
        json!([true, ["1"]])
    );
    assert_eq!(
        call(&mut core, &Target::Window(None), "info", &[])?.pointer("/id"),
        Some(&json!(1))
    );

    // Reverse chains and items on window and layout match baseline, including off-screen targets.
    use TargetStep as TS;
    let (grp_a, scr0) = (Target::Group(Some("a".into())), Target::Screen(Some(0)));
    let (w2, cur_l) = (
        Target::Window(Some(WindowId(2))),
        core.resolve_target(&[TS::Layout(None)])?,
    );
    for (t, item, want) in [
        (&Target::Window(None), "group", json!([true, []])),
        (&Target::Window(None), "layout", json!([true, [0, 1]])),
        (&Target::Window(None), "screen", json!([true, []])),
        (&w2, "screen", json!([false, null])),
        (&cur_l, "group", json!([true, []])),
        (&cur_l, "screen", json!([true, []])),
        (&cur_l, "window", json!([false, null])),
        (&cols, "screen", json!([false, null])),
    ] {
        let got = call(&mut core, t, "items", &[json!(item)])?;
        assert_eq!(got, want, "{t:?}.{item}");
    }
    let (w2s, l1) = (TS::Window(Some(WindowId(2))), Some(LayoutKey::Index(1)));
    let a_l1 = Target::Layout {
        group: Some("a".into()),
        layout: l1.clone(),
    };
    for (steps, want) in [
        ([w2s.clone(), TS::Group(None)], grp_a.clone()),
        ([w2s.clone(), TS::Layout(l1.clone())], a_l1),
        ([TS::Window(None), TS::Screen(None)], scr0.clone()),
        ([TS::Layout(None), TS::Group(None)], numeric.clone()),
        ([TS::Layout(None), TS::Screen(None)], scr0.clone()),
    ] {
        assert_eq!(core.resolve_target(&steps)?, want);
    }
    assert!(core.resolve_target(&[w2s, TS::Screen(None)]).is_err());

    // Off-screen togroup into the active group ignores toggle instead of bouncing to previous.
    let kw = Map::from_iter([
        ("group_name".into(), json!("1")),
        ("toggle".into(), json!(true)),
    ]);
    let bring = core.dispatch(&w2, "togroup", &[], &kw, false)?;
    assert!(bring.effects.contains(&Effect::Focus(Some(WindowId(2)))));
    let win_item = [json!("window")];
    assert_eq!(
        call(&mut core, &grp_a, "items", &win_item)?,
        json!([false, []])
    );
    // Empty screen still reports [true, []]; off-screen layout navigation emits no effects.
    call(&mut core, &grp_a, "toscreen", &[])?;
    assert_eq!(
        call(&mut core, &scr0, "items", &win_item)?,
        json!([true, []])
    );
    let off = core.resolve_target(&[TS::Group(Some("1".into())), TS::Layout(l1)])?;
    let off_nav = core.dispatch(&off, "left", &[], &Map::new(), false)?;
    assert_eq!(off_nav.effects, []);
    let off_w = core.resolve_target(&[TS::Group(Some("1".into())), TS::Window(None)])?;
    assert_eq!(off_w, Target::Window(Some(WindowId(1))));
    // Active-group togroup with toggle=true still moves to the previous group.
    call(&mut core, &numeric, "toscreen", &[])?;
    call(
        &mut core,
        &off_w,
        "togroup",
        &[json!("1"), json!(false), json!(true)],
    )?;
    assert_eq!(core.members(), [WindowId(2)]);
    Ok(())
}

#[test]
fn rejects_restart_eval_bad_args_missing_focus_and_invalid_chains() -> Result {
    let mut core = setup()?;
    let before = call(&mut core, &Target::Root, "get_groups", &[])?;
    let reload = core.dispatch(&Target::Root, "reload_config", &[], &Map::new(), false)?;
    assert_eq!(reload.value, Value::Null);
    assert_eq!(reload.effects, [Effect::ReloadConfig]);
    assert_eq!(call(&mut core, &Target::Root, "get_groups", &[])?, before);
    let restart = core
        .dispatch(&Target::Root, "restart", &[], &Map::new(), false)
        .err()
        .ok_or("restart")?;
    assert_eq!(restart.kind, ErrorKind::CommandError);
    assert!(restart.message.contains("wayland"));
    assert_eq!(call(&mut core, &Target::Root, "get_groups", &[])?, before);

    for (target, cmd) in [
        (Target::Root, "eval"),
        (Target::Group(None), "eval"),
        (Target::Group(None), "next_layout"),
        (Target::Group(None), "prev_layout"),
        (Target::Root, "unknown_cmd"),
        (
            Target::Layout {
                group: None,
                layout: None,
            },
            "left",
        ),
        (Target::Window(None), "info"),
        (Target::Window(Some(WindowId(99))), "info"),
        (Target::Screen(Some(2)), "info"),
        (Target::Group(Some("missing".into())), "info"),
        (
            Target::Layout {
                group: None,
                layout: Some(LayoutKey::Index(9)),
            },
            "info",
        ),
    ] {
        let err = core
            .dispatch(&target, cmd, &[], &Map::new(), false)
            .err()
            .ok_or("expected error")?;
        assert_eq!(err.kind, ErrorKind::CommandError, "{cmd}: {err}");
    }
    core.handle(Event::Map("one".into()));
    use TargetStep as TS;
    let bad_l = TS::Layout(Some(LayoutKey::Index(9)));
    for bad in [
        &[TS::Layout(None), TS::Window(None)] as &[TS],
        &[TS::Group(Some("b".into())), TS::Window(None)],
        &[TS::Window(Some(WindowId(99)))],
        &[TS::Screen(Some(99))],
        std::slice::from_ref(&bad_l),
        &[bad_l.clone(), TS::Group(None)],
    ] {
        assert!(core.resolve_target(bad).is_err(), "{bad:?}");
    }
    for (target, cmd, args, kwargs, lifted) in [
        (
            Target::Window(None),
            "togroup",
            vec![json!("b"), json!("True")],
            Map::new(),
            false,
        ),
        (
            Target::Window(None),
            "togroup",
            vec![json!("b"), json!("yes")],
            Map::new(),
            true,
        ),
        (
            Target::Group(Some("b".into())),
            "toscreen",
            vec![],
            Map::from_iter([("bogus".into(), json!(true))]),
            true,
        ),
        (
            Target::Root,
            "reload_config",
            vec![json!("x")],
            Map::new(),
            false,
        ),
        (
            Target::Root,
            "reload_config",
            vec![],
            Map::from_iter([("force".into(), json!(true))]),
            false,
        ),
    ] {
        let err = core
            .dispatch(&target, cmd, &args, &kwargs, lifted)
            .err()
            .ok_or("expected exception")?;
        assert_eq!(err.kind, ErrorKind::Exception);
    }

    let lifted_ok = core.dispatch(
        &Target::Window(None),
        "togroup",
        &[json!(1), json!("True"), json!("False")],
        &Map::new(),
        true,
    )?;
    assert_eq!(lifted_ok.value, Value::Null);
    assert_eq!(core.active_group().map(|g| g.name.as_str()), Some("1"));
    assert_eq!(core.members(), [WindowId(1)]);
    // group.toscreen parameters are unannotated, so lifted strings stay unlifted and fail.
    let grp_a = Target::Group(Some("a".into()));
    for (args, kwargs) in [
        (vec![json!("0")], Map::new()),
        (vec![json!("0"), json!("False")], Map::new()),
        (vec![json!("")], Map::new()),
        (vec![json!(0), json!("True")], Map::new()),
        (vec![json!(0), json!("true")], Map::new()),
        (vec![], Map::from_iter([("screen".into(), json!("0"))])),
        (vec![], Map::from_iter([("toggle".into(), json!("False"))])),
    ] {
        let err = core
            .dispatch(&grp_a, "toscreen", &args, &kwargs, true)
            .err()
            .ok_or("expected unannotated toscreen rejection")?;
        assert_eq!(err.kind, ErrorKind::Exception, "{args:?} {kwargs:?}: {err}");
    }
    assert_eq!(core.active_group().map(|g| g.name.as_str()), Some("1"));
    for (toggle, lifted, want) in [(false, false, "a"), (true, false, "1"), (false, true, "a")] {
        let out = core.dispatch(
            &grp_a,
            "toscreen",
            &[json!(0), json!(toggle)],
            &Map::new(),
            lifted,
        )?;
        assert!(!out.effects.is_empty(), "toggle={toggle} lifted={lifted}");
        assert_eq!(core.active_group().map(|g| g.name.as_str()), Some(want));
    }

    assert!(validate_command_call(ObjectKind::Layout, "up", &[], Some(&["max"])).is_ok());
    assert!(validate_command_call(ObjectKind::Layout, "left", &[], Some(&["max"])).is_err());
    assert!(validate_command_call(ObjectKind::Layout, "left", &[], Some(&["columns"])).is_ok());
    assert!(validate_command_call(ObjectKind::Root, "reload_config", &[], None).is_ok());
    assert!(validate_command_call(ObjectKind::Root, "reload_config", &[json!(1)], None).is_err());
    assert!(validate_command_call(ObjectKind::Root, "eval", &[json!("1+1")], None).is_err());
    assert!(validate_command_call(ObjectKind::Window, "togroup", &[json!(1)], None).is_err());
    Ok(())
}

#[test]
fn lifted_empty_string_stays_empty_for_optional_str() -> Result {
    let mut core = setup()?;
    core.handle(Event::Map("one".into()));
    call(&mut core, &Target::Group(Some("b".into())), "toscreen", &[])?;
    call(&mut core, &Target::Group(Some("a".into())), "toscreen", &[])?;

    for (target, cmd, args) in [
        (Target::Window(None), "togroup", vec![json!("")]),
        (
            Target::Window(None),
            "togroup",
            vec![json!(""), json!("False"), json!("True")],
        ),
        (Target::Root, "next_layout", vec![json!("")]),
        (Target::Root, "prev_layout", vec![json!("")]),
    ] {
        let err = core
            .dispatch(&target, cmd, &args, &Map::new(), true)
            .err()
            .ok_or("expected empty group name rejection")?;
        assert_eq!(err.kind, ErrorKind::CommandError, "{cmd} {args:?}: {err}");
        assert!(err.message.contains("unknown group"), "{cmd}: {err}");
    }
    assert_eq!(core.active_group().map(|g| g.name.as_str()), Some("a"));
    assert_eq!(core.members(), [WindowId(1)]);
    assert_eq!(core.layout_index(), 0);

    // Explicit JSON null and omitted arguments still resolve as None.
    for args in [&[Value::Null] as &[Value], &[]] {
        let out = core.dispatch(&Target::Window(None), "togroup", args, &Map::new(), true)?;
        assert_eq!(out.effects, []);
    }
    Ok(())
}
