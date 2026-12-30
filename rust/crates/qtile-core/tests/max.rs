use qtile_core::{Core, Effect, Event, OutputSize, WindowId, layout::Layout};

#[test]
fn wraps_in_layout_order_and_removes_current() -> Result<(), &'static str> {
    let mut core = Core::new(OutputSize::new(800, 600).ok_or("size")?);
    let [a, b, c] = [1, 2, 3].map(WindowId);
    core.handle(Event::Map("one".into()));
    core.handle(Event::Map("two".into()));
    core.handle(Event::Down);
    assert_eq!(core.focus(), Some(a));
    core.handle(Event::Up);
    assert_eq!(core.focus(), Some(b));
    core.handle(Event::Focus {
        window: a,
        warp: false,
    });
    core.handle(Event::Map("three".into()));
    assert_eq!(core.layout().ok_or("layout")?.clients(), &[a, c, b]);
    core.handle(Event::Focus {
        window: b,
        warp: false,
    });
    core.handle(Event::Focus {
        window: c,
        warp: false,
    });
    core.handle(Event::Remove(c));
    assert_eq!(core.focus(), Some(a));
    Ok(())
}

#[test]
fn layered_max_raises_focus_and_clips_insets() -> Result<(), &'static str> {
    let size = OutputSize::new(800, 600).ok_or("size")?;
    let mut core = Core::with_layout(size, Layout::max(false, 5, [10, 20, 30, 40]));
    core.handle(Event::Map("one".into()));
    core.handle(Event::Map("two".into()));
    let a = WindowId(1);
    let effects = core.handle(Event::Focus {
        window: a,
        warp: false,
    });
    assert!(effects.contains(&Effect::Raise(a)));
    for id in core.members() {
        let (p, visible) = core.placement(*id).ok_or("missing client")?;
        assert!(visible);
        assert_eq!((p.x, p.y, p.border), (40, 10, 5));
        assert_eq!(p.size.dimensions(), (730, 550));
    }
    let mut tiny = Core::with_layout(size, Layout::max(true, u32::MAX, [u32::MAX; 4]));
    tiny.handle(Event::Map("tiny".into()));
    let (p, _) = tiny.placement(a).ok_or("missing tiny client")?;
    assert_eq!(p.size.dimensions(), (1, 1));
    assert!(p.x < 800 && p.y < 600);
    Ok(())
}
