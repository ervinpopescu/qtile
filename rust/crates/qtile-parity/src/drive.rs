use crate::surface::Result;
use qtile_core::{Core, Effect, Event, OutputSize, WindowId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Step<T> {
    Do(T),
}

pub fn command(core: &Core, target: &str, name: &str) -> Result<Event> {
    match (target, name) {
        ("root", "next_layout") => Some(Event::NextLayout),
        ("root", "prev_layout") => Some(Event::PrevLayout),
        ("layout", _) => core.layout().and_then(|l| l.command(name)),
        _ => None,
    }
    .ok_or_else(|| format!("unknown command: {target}.{name}").into())
}

fn apply(line: &str, core: &mut Core, initial: Option<OutputSize>) -> Result<Vec<Effect>> {
    let Step::Do((name, arg)): Step<(String, Value)> = serde_json::from_str(line)?;
    if name == "configure" {
        let size = initial.ok_or("configure must be first")?;
        let list: Vec<qtile_config::Layout> = match arg {
            Value::Array(_) => serde_json::from_value(arg)?,
            _ => vec![serde_json::from_value(arg)?],
        };
        *core = Core::with_layouts(
            size,
            list.iter().map(qtile_config::Layout::build).collect(),
            0,
        )
        .ok_or("empty layout list")?;
        return Ok(Vec::new());
    }
    match (name.as_str(), arg) {
        ("open_window", Value::String(title)) => Ok(Event::Map(title)),
        (target @ ("layout" | "root"), Value::String(name)) => command(core, target, &name),
        ("focus_window" | "kill_window", value) => {
            let id = WindowId(
                value
                    .as_u64()
                    .filter(|&id| id > 0)
                    .ok_or("expected a positive window ID")?,
            );
            Ok(if name == "focus_window" {
                Event::Focus(id)
            } else {
                Event::Remove(id)
            })
        }
        _ => Err(format!("invalid action: {name}").into()),
    }
    .map(|event| core.handle(event))
}

#[derive(Serialize)]
struct State<'a> {
    layout: Option<&'a qtile_core::layout::Layout>,
    focus: Option<WindowId>,
    #[serde(flatten)]
    core: &'a Core,
}

#[derive(Serialize)]
struct Frame<'a> {
    state: State<'a>,
    effects: Vec<Effect>,
}

pub fn run(path: &str) -> Result<()> {
    drive(path, BufReader::new(File::open(path)?), io::stdout().lock())
}

fn drive(path: &str, input: impl BufRead, mut out: impl Write) -> Result<()> {
    let size = OutputSize::new(800, 600).ok_or("invalid pilot size")?;
    let mut core = Core::new(size);
    let mut lines = input.lines().peekable();
    if lines.peek().is_none() {
        return Err("empty scenario".into());
    }
    for (index, line) in lines.enumerate() {
        let effects = apply(&line?, &mut core, (index == 0).then_some(size))
            .map_err(|e| format!("{path}:{}: {e}", index + 1))?;
        let state = State {
            layout: core.layout(),
            focus: core.focus(),
            core: &core,
        };
        serde_json::to_writer(&mut out, &Frame { state, effects })?;
        writeln!(out)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_actions_emit_identical_complete_frames() -> Result<()> {
        let input = br#"{"do":["open_window","one"]}
{"do":["open_window","one"]}
{"do":["kill_window",2]}"#;
        let mut first = Vec::new();
        let mut second = Vec::new();
        drive("test", input.as_slice(), &mut first)?;
        drive("test", input.as_slice(), &mut second)?;
        assert_eq!(first, second);
        let frames = first.as_slice().lines().collect::<io::Result<Vec<_>>>()?;
        assert_eq!(frames.len(), 3);
        let last: Value = serde_json::from_str(frames.last().ok_or("missing state")?)?;
        assert_eq!(last.pointer("/state/focus"), Some(&Value::from(1)));
        assert_eq!(last.pointer("/effects/1/focus"), Some(&Value::from(1)));
        Ok(())
    }

    #[test]
    fn columns_default_to_two_and_keep_one_empty_column() -> Result<()> {
        let input = br#"{"do":["configure",{"type":"columns","border_on_single":true}]}
{"do":["open_window","a"]}
{"do":["open_window","b"]}
{"do":["open_window","c"]}
{"do":["kill_window",1]}
{"do":["kill_window",2]}
{"do":["kill_window",3]}"#;
        let mut output = Vec::new();
        drive("test", input.as_slice(), &mut output)?;
        let frames = serde_json::Deserializer::from_slice(&output)
            .into_iter::<Value>()
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let [_, one, _, three, _, _, empty] = frames.as_slice() else {
            return Err("missing frame".into());
        };
        assert_eq!(
            one.pointer("/state/windows/1/placement/border"),
            Some(&Value::from(2))
        );
        let columns = "/state/layout/columns/columns";
        let split = three
            .pointer(columns)
            .and_then(Value::as_array)
            .ok_or("columns")?;
        assert_eq!(split.len(), 2);
        let expected = serde_json::json!([{"clients":[],"current":0,"heights":[],"split":true}]);
        assert_eq!(empty.pointer(columns), Some(&expected));
        Ok(())
    }

    #[test]
    fn accepts_only_actions_not_expected_state() {
        for line in [
            r#"{"state":{"focus":1}}"#,
            r#"{"do":["open_window","one"],"state":{}}"#,
            r#"{"do":["focus_window","one"]}"#,
            r#"{"do":["kill_window",1,2]}"#,
            r#"{"do":["other",1]}"#,
            r#"{"do":["configure",{"type":"columns","num_columns":0}]}"#,
            r#"{"do":["open_window","one"]}
{"do":["configure",{"type":"columns"}]}"#,
        ] {
            let result = drive("test", line.as_bytes(), io::sink());
            assert!(result.is_err(), "{line}");
        }
    }
}
