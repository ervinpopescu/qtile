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

pub fn command(name: &str) -> Result<Event> {
    qtile_core::layout::MAX_COMMANDS
        .into_iter()
        .find(|(key, _)| *key == name)
        .map(|(_, event)| event)
        .ok_or_else(|| format!("unknown Max command: {name}").into())
}

fn event(line: &str) -> Result<Event> {
    let Step::Do((name, arg)): Step<(String, Value)> = serde_json::from_str(line)?;
    match (name.as_str(), arg) {
        ("open_window", Value::String(title)) => Ok(Event::Map(title)),
        ("layout", Value::String(name)) => command(&name),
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
}

#[derive(Serialize)]
struct State<'a> {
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
    let mut core = Core::new(OutputSize::new(800, 600).ok_or("invalid pilot size")?);
    let mut lines = input.lines().peekable();
    if lines.peek().is_none() {
        return Err("empty scenario".into());
    }
    for (index, line) in lines.enumerate() {
        let action = event(&line?).map_err(|e| format!("{path}:{}: {e}", index + 1))?;
        let effects = core.handle(action);
        let state = State {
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
    fn accepts_only_actions_not_expected_state() {
        for line in [
            r#"{"state":{"focus":1}}"#,
            r#"{"do":["open_window","one"],"state":{}}"#,
            r#"{"do":["focus_window","one"]}"#,
            r#"{"do":["kill_window",1,2]}"#,
            r#"{"do":["other",1]}"#,
        ] {
            assert!(event(line).is_err(), "{line}");
        }
    }
}
