use crate::Selector;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutSelector {
    Index(usize),
    Name(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetSelector {
    Core,
    Group(Option<String>),
    Layout(Option<LayoutSelector>),
    Window(Option<u64>),
    Screen(Option<usize>),
}

/// Parse IPC selector tuples into typed steps without depending on core state.
pub fn parse_selectors(raw: &[(String, Option<Selector>)]) -> Result<Vec<TargetSelector>, String> {
    raw.iter()
        .map(|(object, selector)| parse_step(object, selector.as_ref()))
        .collect()
}

fn non_neg_usize(object: &str, selector: &Selector) -> Result<usize, String> {
    let ok = match selector {
        Selector::Unsigned(n) => usize::try_from(*n).ok(),
        Selector::Integer(n) => usize::try_from(*n).ok(),
        Selector::Name(_) => None,
    };
    ok.ok_or_else(|| format!("invalid {object} selector: {}", display_selector(selector)))
}

fn display_selector(selector: &Selector) -> String {
    match selector {
        Selector::Integer(n) => n.to_string(),
        Selector::Unsigned(n) => n.to_string(),
        Selector::Name(name) => name.clone(),
    }
}

fn parse_step(object: &str, selector: Option<&Selector>) -> Result<TargetSelector, String> {
    match (object, selector) {
        ("core", None) => Ok(TargetSelector::Core),
        ("core", Some(s)) => Err(format!("invalid core selector: {}", display_selector(s))),
        ("group", None) => Ok(TargetSelector::Group(None)),
        ("group", Some(Selector::Name(name))) => Ok(TargetSelector::Group(Some(name.clone()))),
        ("group", Some(s)) => Err(format!("invalid group selector: {}", display_selector(s))),
        ("layout", None) => Ok(TargetSelector::Layout(None)),
        ("layout", Some(Selector::Name(name))) => Ok(TargetSelector::Layout(Some(
            name.parse::<usize>()
                .map(LayoutSelector::Index)
                .unwrap_or_else(|_| LayoutSelector::Name(name.clone())),
        ))),
        ("layout", Some(s)) => Ok(TargetSelector::Layout(Some(LayoutSelector::Index(
            non_neg_usize("layout", s)?,
        )))),
        ("window", None) => Ok(TargetSelector::Window(None)),
        ("window", Some(Selector::Unsigned(n))) if *n > 0 => Ok(TargetSelector::Window(Some(*n))),
        ("window", Some(Selector::Integer(n))) if *n > 0 => {
            Ok(TargetSelector::Window(Some(*n as u64)))
        }
        ("window", Some(s)) => Err(format!("invalid window selector: {}", display_selector(s))),
        ("screen", None) => Ok(TargetSelector::Screen(None)),
        ("screen", Some(s)) => Ok(TargetSelector::Screen(Some(non_neg_usize("screen", s)?))),
        _ => Err(format!("unknown selector object: {object}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_typed_selectors_and_numeric_group_names() -> Result<(), String> {
        let raw = [
            ("core".into(), None),
            ("group".into(), Some(Selector::Name("1".into()))),
            ("layout".into(), Some(Selector::Integer(1))),
            ("layout".into(), Some(Selector::Name("0".into()))),
            ("layout".into(), Some(Selector::Name("columns".into()))),
            ("layout".into(), None),
            ("window".into(), Some(Selector::Integer(42))),
            ("window".into(), None),
            ("screen".into(), Some(Selector::Integer(0))),
            ("screen".into(), None),
        ];
        assert_eq!(
            parse_selectors(&raw)?,
            [
                TargetSelector::Core,
                TargetSelector::Group(Some("1".into())),
                TargetSelector::Layout(Some(LayoutSelector::Index(1))),
                TargetSelector::Layout(Some(LayoutSelector::Index(0))),
                TargetSelector::Layout(Some(LayoutSelector::Name("columns".into()))),
                TargetSelector::Layout(None),
                TargetSelector::Window(Some(42)),
                TargetSelector::Window(None),
                TargetSelector::Screen(Some(0)),
                TargetSelector::Screen(None),
            ]
        );
        Ok(())
    }

    #[test]
    fn rejects_invalid_values_and_unknown_objects() {
        for (object, sel, needle) in [
            ("core", Some(Selector::Name("x".into())), "core"),
            ("core", Some(Selector::Integer(0)), "core"),
            ("group", Some(Selector::Integer(1)), "group"),
            ("group", Some(Selector::Unsigned(2)), "group"),
            ("group", Some(Selector::Integer(-1)), "group"),
            ("layout", Some(Selector::Integer(-1)), "layout"),
            ("window", Some(Selector::Name("foo".into())), "window"),
            ("window", Some(Selector::Name("1".into())), "window"),
            ("window", Some(Selector::Integer(0)), "window"),
            ("window", Some(Selector::Integer(-3)), "window"),
            ("screen", Some(Selector::Integer(-1)), "screen"),
            ("screen", Some(Selector::Name("0".into())), "screen"),
            ("bar", Some(Selector::Name("top".into())), "bar"),
            ("widget", None, "widget"),
        ] {
            let err = parse_selectors(&[(object.into(), sel)]).err();
            assert!(
                err.as_deref().is_some_and(|m| m.contains(needle)),
                "{object}: {err:?}"
            );
        }
    }
}
