use crate::surface::Result;
use qtile_config::{Config, Layout};
use qtile_core::command::{Map, Target};
use qtile_core::{
    Core, Effect, Event, OutputId, OutputInfo, OutputSize, Rect, ReserveSource, ScreenId, Struts,
    WindowId,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Step<T> {
    Do(T),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OutputInput {
    id: u64,
    port: Option<String>,
    make: Option<String>,
    model: Option<String>,
    serial: Option<String>,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    #[serde(default)]
    reserved: StrutsInput,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct StrutsInput {
    left: u32,
    right: u32,
    top: u32,
    bottom: u32,
}

impl From<StrutsInput> for Struts {
    fn from(s: StrutsInput) -> Self {
        Self {
            left: s.left,
            right: s.right,
            top: s.top,
            bottom: s.bottom,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReserveInput {
    screen: u32,
    source: ReserveSourceInput,
    struts: StrutsInput,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReserveSourceInput {
    LayerShell,
    Os,
    Bar,
}

fn parse_output(raw: OutputInput) -> Result<OutputInfo> {
    let size = OutputSize::new(raw.width, raw.height).ok_or("invalid output size")?;
    Ok(OutputInfo {
        id: OutputId(raw.id),
        port: raw.port,
        make: raw.make,
        model: raw.model,
        serial: raw.serial,
        rect: Rect {
            x: raw.x,
            y: raw.y,
            size,
        },
        reserved: raw.reserved.into(),
    })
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

pub fn configured(cfg: &Config, size: OutputSize) -> Result<Core> {
    let groups = cfg.groups.iter().map(|g| {
        let layouts = cfg.layouts.iter().map(Layout::build).collect();
        (g.name.clone(), layouts, g.layout_index)
    });
    Core::with_groups(size, groups).ok_or_else(|| "invalid groups".into())
}

fn apply(line: &str, core: &mut Core, initial: Option<OutputSize>) -> Result<Vec<Effect>> {
    let Step::Do((name, arg)): Step<(String, Value)> = serde_json::from_str(line)?;
    if name == "configure" {
        let size = initial.ok_or("configure must be first")?;
        if let Value::String(text) = arg {
            let cfg = qtile_config::parse(&text)?;
            let size = match cfg.screens.as_slice() {
                [] => size,
                [screen] => *screen,
                _ => return Err("expected one screen".into()),
            };
            *core = configured(&cfg, size)?;
            return Ok(vec![]);
        }
        let list: Vec<Layout> = match arg {
            Value::Array(_) => serde_json::from_value(arg)?,
            _ => vec![serde_json::from_value(arg)?],
        };
        *core = Core::with_layouts(size, list.iter().map(Layout::build).collect(), 0)
            .ok_or("empty layout list")?;
        return Ok(Vec::new());
    }
    match (name.as_str(), arg) {
        ("open_window", Value::String(title)) => Ok(Event::Map(title)),
        (target @ ("layout" | "root"), Value::String(name)) => command(core, target, &name),
        ("window.togroup", args @ Value::Object(_)) => {
            Ok(core.togroup(serde_json::from_value(args)?)?)
        }
        ("sync_outputs", value @ Value::Array(_)) => {
            let items: Vec<OutputInput> = serde_json::from_value(value)?;
            let outputs = items.into_iter().map(parse_output).collect::<Result<_>>()?;
            Ok(Event::SyncOutputs(outputs))
        }
        ("set_reserve", value @ Value::Object(_)) => {
            let r: ReserveInput = serde_json::from_value(value)?;
            let source = match r.source {
                ReserveSourceInput::LayerShell => ReserveSource::LayerShell,
                ReserveSourceInput::Os => ReserveSource::Os,
                ReserveSourceInput::Bar => ReserveSource::Bar,
            };
            Ok(Event::SetReserve {
                screen: ScreenId(r.screen),
                source,
                struts: r.struts.into(),
            })
        }
        ("focus_screen", value) => {
            let idx = value
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .ok_or("expected a non-negative screen ID")?;
            Ok(Event::FocusScreen(ScreenId(idx)))
        }
        (path, Value::Object(map)) => {
            let group = path
                .strip_prefix("group[")
                .and_then(|s| s.strip_suffix("].toscreen"))
                .ok_or("invalid selector")?;
            let kwargs: Map<String, Value> = map;
            let out = core.dispatch(
                &Target::Group(Some(group.to_owned())),
                "toscreen",
                &[],
                &kwargs,
                false,
            )?;
            return Ok(out.effects);
        }
        ("focus_window" | "kill_window", value) => {
            let id = WindowId(
                value
                    .as_u64()
                    .filter(|&id| id > 0)
                    .ok_or("expected a positive window ID")?,
            );
            Ok(if name == "focus_window" {
                Event::Focus {
                    window: id,
                    warp: false,
                }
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
    fn moving_and_closing_off_screen_keeps_the_active_client() -> Result<()> {
        let input = include_bytes!("../../../fixtures/groups.jsonl");
        let mut output = Vec::new();
        drive("groups", input.as_slice(), &mut output)?;
        let line = output.as_slice().lines().last().ok_or("no frame")??;
        let last: Value = serde_json::from_str(&line)?;
        for (key, expected) in [
            ("/state/focus", serde_json::json!(1)),
            ("/state/groups/1/members", serde_json::json!([])),
            ("/state/groups/1/layout_index", serde_json::json!(1)),
            ("/state/groups/0/layout_index", serde_json::json!(0)),
            ("/effects", serde_json::json!([])),
        ] {
            assert_eq!(last.pointer(key), Some(&expected), "{key}");
        }
        assert!(last.pointer("/state/windows/2").is_none());
        Ok(())
    }

    #[test]
    fn drives_dual_screen_swap_struts_and_hotplug() -> Result<()> {
        let input = include_bytes!("../../../fixtures/screens.jsonl");
        let mut output = Vec::new();
        drive("screens", input.as_slice(), &mut output)?;
        let frames = serde_json::Deserializer::from_slice(&output)
            .into_iter::<Value>()
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let [
            _,
            _,
            _,
            _,
            _,
            swapped,
            shrunk,
            restored,
            unplugged,
            replugged,
            zero,
        ] = frames.as_slice()
        else {
            return Err("expected 11 frames".into());
        };
        // After swap: window 1 is on screen 1 (x=800), window 2 is on screen 0 (x=0).
        assert_eq!(
            swapped.pointer("/state/windows/1/placement/x"),
            Some(&Value::from(800))
        );
        assert_eq!(
            swapped.pointer("/state/windows/2/placement/x"),
            Some(&Value::from(0))
        );
        // After top=30 strut on screen 0, window 2 shifts down; restoring clears the reserve.
        assert_eq!(
            shrunk.pointer("/state/windows/2/placement/y"),
            Some(&Value::from(30))
        );
        assert_eq!(
            shrunk.pointer("/state/windows/2/placement/height"),
            Some(&Value::from(570))
        );
        assert_eq!(
            restored.pointer("/state/windows/2/placement/y"),
            Some(&Value::from(0))
        );
        assert_eq!(
            restored.pointer("/state/windows/2/placement/height"),
            Some(&Value::from(600))
        );
        // Unplug screen 1 hides window 1 while keeping it alive; replug restores it.
        assert_eq!(
            unplugged.pointer("/state/windows/1/visible"),
            Some(&Value::from(false))
        );
        assert_eq!(
            replugged.pointer("/state/windows/1/visible"),
            Some(&Value::from(true))
        );
        assert_eq!(
            zero.pointer("/state/screens/0/group"),
            Some(&Value::from(1))
        );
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
            r#"{"do":["group[bad].toscreen",{}]}"#,
            r#"{"do":["group[a].toscreen",{"screen":1}]}"#,
            r#"{"do":["group[a].toscreen",{"toggel":true}]}"#,
            r#"{"do":["window.togroup",{}]}"#,
            r#"{"do":["configure",{"type":"columns","num_columns":0}]}"#,
            r#"{"do":["open_window","one"]}
{"do":["configure",{"type":"columns"}]}"#,
        ] {
            let result = drive("test", line.as_bytes(), io::sink());
            assert!(result.is_err(), "{line}");
        }
    }
}
