use crate::{drive, report, surface::Result};
use qtile_config::{Config, Layout, Margin};
use qtile_core::{Core, Event, WindowId};
use serde_json::Value::String as Text;
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs};

pub const MAX: &str = "test/layouts/test_max.py::";

pub fn run() -> Result<()> {
    let traces = report::traces()?;
    let pilot = fs::read_to_string("tools/pilot.txt")?;
    let mut cases = pilot.lines().filter(|n| n.starts_with(MAX)).peekable();
    cases.peek().ok_or("no Max cases")?;
    for node in cases {
        if !traces.contains(node) {
            return Err(format!("missing {node}").into());
        }
        println!("matched {node}");
    }
    Ok(())
}

// The pilot maps 100x100 XDG test clients on one gapless output.
fn snapshot(core: &Core, cfg: &Config) -> Result<Value> {
    let group = &cfg.groups.first().ok_or("group")?.name;
    let (width, height) = cfg.screens.first().ok_or("screen")?.dimensions();
    let focus = core.focus().and_then(|id| core.title(id));
    let titles = |ids: &[WindowId]| ids.iter().map(|&id| core.title(id)).collect::<Vec<_>>();
    let mut windows = BTreeMap::new();
    for &id in core.members() {
        let name = core.title(id).ok_or("missing title")?;
        let (p, visible) = core.placement(id).ok_or("missing mapped client")?;
        let (w, h) = p.size.dimensions();
        windows.insert(name, json!({"name":name,"group":group,"visible":visible,"x":p.x,"y":p.y,"width":w,"height":h,
            "floating":false,"fullscreen":false,"maximized":false,"minimized":false,"opacity":1.0,
            "float_info":{"height":100,"width":100,"x":p.x,"y":p.y},"shell":"XDG","wm_class":["TestWindow"]}));
    }
    let mut groups = BTreeMap::new();
    for g in &cfg.groups {
        let active = g.name == *group;
        let ids = |list: &[WindowId]| if active { titles(list) } else { vec![] };
        let clients = ids(core.layout().clients());
        let current = clients.iter().position(|n| *n == focus).unwrap_or(0);
        let mut tiled = ids(core.members());
        tiled.sort();
        // All Max instances receive identical insertions and focus, independent of insets.
        let layout = json!({"clients":clients,"current":current,"group":g.name,"name":"max"});
        groups.insert(&g.name, json!({"name":g.name,"label":g.name,"layout":"max","layout_index":g.layout_index,
            "layouts":vec![layout;cfg.layouts.len()],"windows":ids(core.members()),"tiled_windows":tiled,
            "focus":focus.filter(|_|active),"focus_history":ids(core.focus_history()),"screen":active.then_some(0),
            "floating_info":{"name":"floating","clients":[]}}));
    }
    Ok(
        json!({"focus":focus,"groups":groups,"windows":windows,"screens":[{"width":width,"height":height,
        "x":0,"y":0,"group":group,"index":0,"gaps":{"bottom":null,"left":null,"right":null,"top":null}}]}),
    )
}

fn difference(a: &Value, b: &Value) -> String {
    match (a, b) {
        (Value::Object(l), Value::Object(r)) => {
            for (k, v) in l {
                if let Some(w) = r.get(k)
                    && v != w
                {
                    return format!(".{k}{}", difference(v, w));
                }
            }
        }
        (Value::Array(l), Value::Array(r)) => {
            for (i, (v, w)) in l.iter().zip(r).enumerate() {
                if v != w {
                    return format!("[{i}]{}", difference(v, w));
                }
            }
        }
        _ => {}
    }
    format!(": expected {a}, actual {b}")
}

pub fn verify(header: &Value, mut lines: std::str::Lines<'_>, steps: usize) -> Result<()> {
    let field = |k: &str| header.get(k).and_then(Value::as_str).ok_or("missing key");
    let node = field("node")?;
    let cfg = qtile_config::parse(field("config")?)?;
    let [size] = cfg.screens.as_slice() else {
        return Err("expected one screen".into());
    };
    let index = cfg.groups.first().ok_or("group")?.layout_index;
    if !cfg.layouts.iter().all(|l| matches!(l, Layout::Max(_))) {
        return Err("expected Max only".into());
    }
    let Some(Layout::Max(m)) = cfg.layouts.get(index) else {
        return Err("missing Max".into());
    };
    let margins = match m.margin {
        Margin::All(n) => [n; 4],
        Margin::Sides(v) => v,
    };
    let mut core = Core::with_layout(
        *size,
        qtile_core::layout::Layout::max(m.only_focused, m.border_width, margins),
    );
    for step in 1..=steps {
        let line = lines.next().ok_or("missing action")?;
        let drive::Step::Do(action) = serde_json::from_str::<drive::Step<Vec<Value>>>(line)?;
        let members = core.members().iter().copied();
        let find = |name: &str| members.clone().find(|&id| core.title(id) == Some(name));
        let event = match action.as_slice() {
            [op, Text(name)] if op == "open_window" && find(name).is_none() && !name.is_empty() => {
                Event::Map(name.clone())
            }
            [op, Text(name)] if op == "kill_window" => {
                Event::Remove(find(name).ok_or("unknown client")?)
            }
            [_, Text(cmd), ..]
                if json!(action) == json!([[["layout", null]], cmd, [], {}, false]) =>
            {
                drive::command(cmd)?
            }
            _ => return Err(format!("{node} step {step}: invalid action {action:?}").into()),
        };
        core.handle(event);
        let expected: Value = serde_json::from_str(lines.next().ok_or("missing state")?)?;
        let actual = json!({"state":snapshot(&core,&cfg)?});
        if actual != expected {
            return Err(format!("{node} step {step}{}", difference(&expected, &actual)).into());
        }
    }
    if lines.next().is_some() {
        return Err(format!("extra steps: {node}").into());
    }
    Ok(())
}

#[test]
#[allow(clippy::unwrap_used)]
fn catches_wrong_intermediate_focus() -> Result<()> {
    let trace =
        include_str!("../../../contracts/behavior/test_max_updown-1-wayland-MaxConfig.jsonl");
    let changed = trace.replacen(r#""focus":"one""#, r#""focus":"two""#, 1);
    let mut lines = changed.lines();
    let header: Value = serde_json::from_str(lines.next().ok_or("header")?)?;
    let error = verify(&header, lines, 6).unwrap_err().to_string();
    assert!(error.contains("test_max_updown"), "{error}");
    let diff = r#"step 1.state.focus: expected "two", actual "one""#;
    assert!(error.contains(diff), "{error}");
    Ok(())
}
