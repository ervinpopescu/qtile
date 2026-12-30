use qtile_core::{Core, Effect, Event, OutputSize, WindowId, layout::Layout};
use std::num::NonZeroU32;

type Result<T = ()> = std::result::Result<T, &'static str>;

fn columns(width: i32, height: i32, n: u32, single: u32) -> Result<Core> {
    let size = OutputSize::new(width, height).ok_or("size")?;
    let count = NonZeroU32::new(n).ok_or("columns")?;
    let layout = Layout::columns(count, 4, single, [0; 4], [0; 4]);
    Ok(Core::with_layout(size, layout))
}

#[test]
fn single_border_then_two_columns_and_back() -> Result {
    for single in [0, 2] {
        let mut core = columns(800, 600, 2, single)?;
        let a = WindowId(1);
        core.handle(Event::Map("one".into()));
        let (first, visible) = core.placement(a).ok_or("first")?;
        assert!(visible);
        assert_eq!(first.border, single);
        let inset = 2 * single as i32;
        assert_eq!(first.size.dimensions(), (800 - inset, 600 - inset));
        let effects = core.handle(Event::Map("two".into()));
        let (p, _) = core.placement(a).ok_or("left")?;
        assert!(effects.contains(&Effect::Place(a, p)));
        assert_eq!(p.size.dimensions(), (392, 592));
        core.handle(Event::Remove(a));
        assert_eq!(core.placement(WindowId(2)), Some((first, true)));
    }
    Ok(())
}

#[test]
fn round_offsets_and_extents_separately() -> Result {
    let mut core = columns(801, 601, 2, 0)?;
    for _ in 0..4 {
        core.handle(Event::Map("same".into()));
    }
    assert_eq!(
        core.layout().ok_or("layout")?.clients(),
        [1, 4, 3, 2].map(WindowId)
    );
    let (p, _) = core.placement(WindowId(2)).ok_or("last row")?;
    assert_eq!((p.x, p.y), (401, 401));
    assert_eq!(p.size.dimensions(), (393, 192));
    Ok(())
}

#[test]
fn focus_sets_the_insertion_row_and_tiny_cells_stay_positive() -> Result {
    let mut core = columns(1, 1, 3, 0)?;
    for _ in 0..4 {
        core.handle(Event::Map("same".into()));
    }
    assert_eq!(
        core.layout().ok_or("layout")?.clients(),
        [1, 2, 4, 3].map(WindowId)
    );
    core.handle(Event::Focus {
        window: WindowId(3),
        warp: false,
    });
    core.handle(Event::Map("same".into()));
    assert_eq!(
        core.layout().ok_or("layout")?.clients(),
        [1, 2, 4, 5, 3].map(WindowId)
    );
    for id in core.members() {
        let (p, visible) = core.placement(*id).ok_or("placement")?;
        assert!(visible);
        assert_eq!((p.x, p.y, p.border, p.size.dimensions()), (0, 0, 0, (1, 1)));
    }
    Ok(())
}

#[test]
fn stacked_rows_wrap_and_travel_with_the_column() -> Result {
    let mut core = columns(800, 600, 3, 0)?;
    for event in [Event::Up, Event::Right, Event::SwapColumnLeft] {
        assert!(core.handle(event).is_empty());
    }
    for _ in 0..4 {
        core.handle(Event::Map("same".into()));
    }
    let [a, b, c, d] = [1, 2, 3, 4].map(WindowId);
    core.handle(Event::SwapColumnRight);
    assert_eq!(core.layout().ok_or("layout")?.clients(), [d, c, b, a]);
    assert_eq!(core.focus(), Some(d));
    core.handle(Event::ToggleSplit);
    assert!(!core.placement(c).ok_or("stack")?.1);
    let effects = core.handle(Event::Up);
    let (p, visible) = core.placement(c).ok_or("top")?;
    assert!(visible && p.size.dimensions().1 == 592);
    assert_eq!(
        effects,
        [Effect::Hide(d), Effect::Show(c, p), Effect::Focus(Some(c))]
    );
    for (event, id) in [(Event::Left, a), (Event::Right, c), (Event::Down, d)] {
        core.handle(event);
        assert_eq!(core.focus(), Some(id));
    }
    core.handle(Event::Remove(a));
    core.handle(Event::Remove(b));
    assert_eq!(
        core.placement(d).ok_or("single")?.0.size.dimensions(),
        (800, 600)
    );
    core.handle(Event::ToggleSplit);
    assert!(core.placement(c).ok_or("split")?.1);
    Ok(())
}

#[test]
fn switching_to_layered_max_raises_even_without_a_geometry_change() -> Result {
    let size = OutputSize::new(1, 1).ok_or("size")?;
    let layouts = vec![Layout::max(false, 0, [0; 4]), Layout::max(false, 1, [0; 4])];
    let mut core = Core::with_layouts(size, layouts, 0).ok_or("layouts")?;
    for _ in 0..2 {
        core.handle(Event::Map("same".into()));
    }
    assert_eq!(core.handle(Event::PrevLayout), [Effect::Raise(WindowId(2))]);
    assert_eq!(core.layout_index(), 1);
    Ok(())
}
