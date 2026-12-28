#![forbid(unsafe_code)]

use qtile_core::OutputSize;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, num::NonZeroU32};
use toml::{
    Spanned,
    de::{DeTable, DeValue, Deserializer},
};

#[derive(Debug)]
pub struct Config {
    pub groups: Vec<Group>,
    pub layouts: Vec<Layout>,
    pub screens: Vec<OutputSize>,
}

#[derive(Debug)]
pub struct Group {
    pub name: String,
    pub layout_index: usize,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Layout {
    Max(Max),
    Columns(Columns),
}

impl Layout {
    pub fn build(&self) -> qtile_core::layout::Layout {
        use qtile_core::layout::Layout as Runtime;
        match self {
            Self::Max(m) => Runtime::max(m.only_focused, m.border_width, m.margin.sides()),
            Self::Columns(c) => {
                let single = if c.border_on_single {
                    c.single_border_width.unwrap_or(c.border_width)
                } else {
                    0
                };
                Runtime::columns(
                    c.num_columns,
                    c.border_width,
                    single,
                    c.margin.sides(),
                    c.margin_on_single.unwrap_or(c.margin).sides(),
                )
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(
    untagged,
    expecting = "a nonnegative margin or four nonnegative margins [N, E, S, W]"
)]
pub enum Margin {
    All(u32),
    Sides([u32; 4]),
}

impl Margin {
    fn sides(self) -> [u32; 4] {
        match self {
            Self::All(n) => [n; 4],
            Self::Sides(sides) => sides,
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Max {
    pub margin: Margin,
    pub border_width: u32,
    pub only_focused: bool,
}

impl Default for Max {
    fn default() -> Self {
        Self {
            margin: Margin::All(0),
            border_width: 0,
            only_focused: true,
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Columns {
    pub margin: Margin,
    pub margin_on_single: Option<Margin>,
    pub border_width: u32,
    pub num_columns: NonZeroU32,
    pub border_on_single: bool,
    pub single_border_width: Option<u32>,
}

impl Default for Columns {
    fn default() -> Self {
        Self {
            margin: Margin::All(0),
            margin_on_single: None,
            border_width: 2,
            border_on_single: false,
            single_border_width: None,
            num_columns: const { NonZeroU32::new(2).unwrap() },
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    group: Spanned<Vec<GroupInput>>,
    #[serde(default)]
    screen: Vec<Screen>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupInput {
    name: Spanned<String>,
    layout_index: Option<Spanned<usize>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Screen {
    width: Spanned<i32>,
    height: Spanned<i32>,
}

pub fn parse(text: &str) -> Result<Config, String> {
    let at = |offset, message: &str| {
        let line = 1 + text.bytes().take(offset).filter(|&b| b == b'\n').count();
        format!("line {line}: {message}")
    };
    let diagnostic = |mut e: toml::de::Error| {
        e.set_input(Some(text));
        e.to_string()
    };
    // Dispatch before deserializing each layout. Serde's internal tags lose field spans.
    let mut root = DeTable::parse(text).map_err(diagnostic)?;
    let list = root
        .get_mut()
        .remove("layout")
        .ok_or("line 1: missing layout")?;
    let start = list.span().start;
    let DeValue::Array(entries) = list.into_inner() else {
        return Err(at(start, "layout must be an array"));
    };
    if entries.is_empty() {
        return Err(at(start, "layout cannot be empty"));
    }
    let mut layouts = Vec::new();
    for entry in entries {
        let span = entry.span();
        let DeValue::Table(mut fields) = entry.into_inner() else {
            return Err(at(span.start, "expected a layout table"));
        };
        let kind = fields
            .remove("type")
            .ok_or_else(|| at(span.start, "missing layout.type"))?;
        let options = Deserializer::from(Spanned::new(span, fields));
        layouts.push(match kind.get_ref().as_str() {
            Some("max") => Layout::Max(Max::deserialize(options).map_err(diagnostic)?),
            Some("columns") => Layout::Columns(Columns::deserialize(options).map_err(diagnostic)?),
            _ => return Err(at(kind.span().start, "layout.type must be max or columns")),
        });
    }
    // Serde also accepts positional arrays for structs. Require named fields.
    for key in ["group", "screen"] {
        if let Some(entries) = root.get_ref().get(key).and_then(|v| v.get_ref().as_array())
            && let Some(bad) = entries.iter().find(|v| !v.get_ref().is_table())
        {
            return Err(at(bad.span().start, &format!("expected a {key} table")));
        }
    }
    let input = Input::deserialize(Deserializer::from(root)).map_err(diagnostic)?;
    if input.group.get_ref().is_empty() {
        return Err(at(input.group.span().start, "group cannot be empty"));
    }
    let mut names = BTreeSet::new();
    let mut groups = Vec::new();
    for group in input.group.get_ref() {
        let name = group.name.get_ref();
        if name.trim().is_empty() || !names.insert(name) {
            return Err(at(group.name.span().start, "empty or duplicate group.name"));
        }
        if let Some(i) = &group.layout_index
            && *i.get_ref() >= layouts.len()
        {
            return Err(at(i.span().start, "group.layout_index out of range"));
        }
        let layout_index = group.layout_index.as_ref().map_or(0, |i| *i.get_ref());
        groups.push(Group {
            name: name.clone(),
            layout_index,
        });
    }
    let mut screens = Vec::new();
    for screen in input.screen {
        let (w, h) = (screen.width, screen.height);
        let size = OutputSize::new(*w.get_ref(), *h.get_ref()).ok_or_else(|| {
            if *w.get_ref() <= 0 {
                at(w.span().start, "invalid screen.width")
            } else {
                at(h.span().start, "invalid screen.height or buffer size")
            }
        })?;
        screens.push(size);
    }
    Ok(Config {
        groups,
        layouts,
        screens,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    #[test]
    fn keeps_order_and_distinct_settings_for_repeated_layouts() -> Result<(), String> {
        let config = parse(
            "group = [{name='a', layout_index=1}]\n\
            [[layout]]\ntype='columns'\nnum_columns=3\n\
            [[layout]]\ntype='columns'\nmargin_on_single=[10,20,30,40]",
        )?;
        let [Layout::Columns(first), Layout::Columns(second)] = &config.layouts[..] else {
            return Err("expected both Columns instances".into());
        };
        assert_eq!(config.groups[0].layout_index, 1);
        assert_eq!(first.num_columns.get(), 3);
        assert_eq!(second.num_columns.get(), 2);
        assert_eq!(
            second.margin_on_single,
            Some(Margin::Sides([10, 20, 30, 40]))
        );
        Ok(())
    }

    #[test]
    fn rejects_wrong_options_at_the_offending_line() {
        for (key, value) in [
            ("num_colums", "2"),
            ("only_focused", "false"),
            ("num_columns", "0"),
            ("num_columns", "-1"),
            ("border_width", "4294967296"),
            ("margin", "-1"),
            ("margin_on_single", "[1,2,3]"),
            ("margin", "[1,2,-3,4]"),
        ] {
            let text = format!("group=[{{name='a'}}]\n[[layout]]\ntype='columns'\n{key}={value}");
            let error = parse(&text).unwrap_err();
            assert!(error.contains(key) && error.contains("line 4"), "{error}");
        }
    }

    #[test]
    fn rejects_incomplete_or_ambiguous_configuration() {
        for text in [
            "layout=[{type='max'}]",
            "group=[]\nlayout=[{type='max'}]",
            "group=[{name='a'}]\nlayout=[]",
            "group=[{name='a'}]\nlayout=[{type='unknown'}]",
            "group=[{name='a',layout_index=1}]\nlayout=[{type='max'}]",
            "group=[{name='a'},{name='a'}]\nlayout=[{type='max'}]",
            "group=[{name='a'}]\nlayout=[{type='max',num_columns=1}]",
            "group=[{name='a'}]\nlayout=[{type='max'}]\nscreen=[{width=0,height=1}]",
            "group=[{name='a'}]\nlayout=[{type='max'}]\nunknown=true",
            "group=[['a',0]]\nlayout=[{type='max'}]",
            "group=[{name='a'}]\nlayout=[{type='max'}]\nscreen=[[800,600]]",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
    }
}
