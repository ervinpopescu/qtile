use qtile_core::{
    Core, Effect, Event, OutputSize, WindowId,
    command::{ToGroup, ToScreen},
    layout::Layout,
};

type Result<T = ()> = std::result::Result<T, &'static str>;

fn setup(only_focused: bool) -> Result<Core> {
    let groups =
        ["a", "b"].map(|name| (name.into(), vec![Layout::max(only_focused, 0, [0; 4])], 0));
    Core::with_groups(OutputSize::new(800, 600).ok_or("size")?, groups).ok_or("groups")
}

#[test]
fn move_last_client_and_restore_destination_focus_on_hidden_close() -> Result {
    let mut core = setup(true)?;
    let [one, two] = [1, 2].map(WindowId);
    core.handle(Event::Map("one".into()));
    let p = core.placement(one).ok_or("one")?.0;
    let toggle = || ToScreen {
        toggle: true,
        screen: Some(0),
    };
    // There is no previous group yet.
    assert!(core.handle(core.toscreen("a", toggle())?).is_empty());
    let b = core.toscreen("b", ToScreen::default())?;
    assert_eq!(core.handle(b), [Effect::Hide(one), Effect::Focus(None)]);
    assert!(
        core.handle(Event::Focus {
            window: one,
            warp: false
        })
        .is_empty()
    );
    assert_eq!(core.focus(), None);
    core.handle(Event::Map("two".into()));
    // Without a name the target is b, or the previous group a if toggled.
    assert!(core.handle(core.togroup(ToGroup::default())?).is_empty());
    let send = core.togroup(ToGroup {
        toggle: true,
        ..ToGroup::default()
    })?;
    assert_eq!(core.handle(send), [Effect::Hide(two), Effect::Focus(None)]);
    assert!(core.members().is_empty());
    let a = core.toscreen("a", ToScreen::default())?;
    assert_eq!(
        core.handle(a),
        [Effect::Show(two, p), Effect::Focus(Some(two))]
    );
    assert_eq!(core.focus_history(), [one, two]);
    core.handle(core.toscreen("a", toggle())?);
    for _ in 0..2 {
        assert!(core.handle(Event::Remove(two)).is_empty());
    }
    core.handle(core.toscreen("a", ToScreen::default())?);
    assert_eq!(core.focus(), Some(one));
    assert_eq!(core.members(), [one]);
    Ok(())
}

#[test]
fn following_a_move_raises_the_client_over_existing_peers() -> Result {
    let mut core = setup(false)?;
    core.handle(Event::Map("one".into()));
    core.handle(core.toscreen("b", ToScreen::default())?);
    core.handle(Event::Map("two".into()));
    let follow = |name: &str| ToGroup {
        group_name: Some(name.into()),
        switch_group: true,
        toggle: true,
    };
    assert!(core.togroup(follow("bad")).is_err());
    let effects = core.handle(core.togroup(follow("a"))?);
    assert_eq!(effects.last(), Some(&Effect::Raise(WindowId(2))));
    assert_eq!(core.members(), [WindowId(1), WindowId(2)]);
    core.handle(core.togroup(follow("a"))?);
    assert_eq!(core.members(), [WindowId(2)]);
    Ok(())
}

#[test]
fn reject_invalid_group_specs() -> Result {
    let size = OutputSize::new(800, 600).ok_or("size")?;
    let spec = |name: &str, index| (name.to_owned(), vec![Layout::max(true, 0, [0; 4])], index);
    assert!(Core::with_groups(size, []).is_none());
    for invalid in [spec("", 0), spec(" \t", 0), spec("a", 0), spec("b", 1)] {
        assert!(Core::with_groups(size, [spec("a", 0), invalid]).is_none());
    }
    Ok(())
}
