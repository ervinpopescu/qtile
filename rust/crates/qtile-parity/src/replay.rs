use crate::{drive, report, surface::Result};
use qtile_config::{Config, Layout as Spec};
use qtile_core::layout::Layout;
use qtile_core::{Core, Event, WindowId};
use serde_json::Value::String as Text;
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs};

const MAX: &str = "test/layouts/test_max.py::";
const COLUMNS: &str = "test/layouts/test_columns.py::";

pub fn case(node: &str) -> Option<&str> {
    node.strip_prefix(MAX)
        .or_else(|| node.strip_prefix(COLUMNS))
}

pub fn run(layout: &str) -> Result<()> {
    let prefix = match layout {
        "max" => MAX,
        "columns" => COLUMNS,
        _ => return Err("unknown layout".into()),
    };
    let traces = report::traces()?;
    let pilot = fs::read_to_string("tools/pilot.txt")?;
    let mut cases = pilot.lines().filter(|n| n.starts_with(prefix)).peekable();
    cases.peek().ok_or("no pilot cases")?;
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
    let group = &core.active_group().ok_or("group")?.name;
    let (width, height) = cfg.screens.first().ok_or("screen")?.dimensions();
    let focus = core.focus().and_then(|id| core.title(id));
    let titles = |ids: &[WindowId]| ids.iter().map(|&id| core.title(id)).collect::<Vec<_>>();
    let mut windows = BTreeMap::new();
    let mut groups = BTreeMap::new();
    for g in core.groups() {
        for &id in &g.members {
            let name = core.title(id).ok_or("missing title")?;
            if windows.contains_key(name) {
                return Err("ambiguous window titles".into());
            }
            let (p, visible) = core.placement(id).ok_or("missing mapped client")?;
            let (w, h) = p.size.dimensions();
            windows.insert(name, json!({"name":name,"group":g.name,"visible":visible,"x":p.x,"y":p.y,"width":w,"height":h,
                "floating":false,"fullscreen":false,"maximized":false,"minimized":false,"opacity":1.0,
                "float_info":{"height":100,"width":100,"x":p.x,"y":p.y},"shell":"XDG","wm_class":["TestWindow"]}));
        }
        let active = g.name == *group;
        let selected = g.focus_history.last();
        let index = g.layout_index;
        let layouts: Vec<_> = g.layouts.iter().map(|l| {
            let ids = l.clients();
            let clients = titles(&ids);
            match l {
                Layout::Max(_) => {
                    let current = ids.iter().position(|id| Some(id) == selected).unwrap_or(0);
                    json!({"clients":clients,"current":current,"group":g.name,"name":"max"})
                }
                Layout::Columns(c) => {
                    let (current, cols) = c.snapshot();
                    let columns: Vec<_> = cols.iter().map(|col| json!({"clients":titles(&col.clients),
                        "current":col.current,"heights":col.heights,"split":col.split})).collect();
                    json!({"clients":clients,"current":current,"group":g.name,"name":"columns","columns":columns})
                }
            }
        }).collect();
        let name = layouts
            .get(index)
            .and_then(|l| l.get("name"))
            .ok_or("layout")?;
        let mut tiled = titles(&g.members);
        tiled.sort();
        groups.insert(&g.name, json!({"name":g.name,"label":g.name,"layout":name,"layout_index":index,
            "layouts":layouts,"windows":titles(&g.members),"tiled_windows":tiled,
            "focus":selected.and_then(|&id| core.title(id)),"focus_history":titles(&g.focus_history),"screen":active.then_some(0),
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
    if steps == 0
        || !cfg.layouts.iter().all(|l| match l {
            Spec::Max(_) => node.starts_with(MAX),
            Spec::Columns(_) => node.starts_with(COLUMNS),
        })
    {
        return Err(format!("{node}: invalid pilot configuration or step count").into());
    }
    let mut core = drive::configured(&cfg, *size)?;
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
                drive::command(&core, "layout", cmd)?
            }
            [_, Text(cmd), ..] if json!(action) == json!([[], cmd, [], {}, false]) => {
                drive::command(&core, "root", cmd)?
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

#[test]
fn replays_each_columns_instance_and_checks_the_intermediate_swap() -> Result<()> {
    let trace = include_str!(
        "../../../contracts/behavior/test_columns_swap_column_left-1-wayland-ColumnsConfig.jsonl"
    );
    let (header, body) = trace.split_once('\n').ok_or("header")?;
    let header = serde_json::from_str(header)?;
    verify(&header, body.lines(), 7)?;
    let changed = body.replacen("swap_column_left", "swap_column_right", 1);
    let error = verify(&header, changed.lines(), 7)
        .err()
        .ok_or("swap accepted")?
        .to_string();
    assert!(
        error.contains("step 5.state.groups.a.layouts[0]"),
        "{error}"
    );
    Ok(())
}

#[test]
fn snapshot_preserves_hidden_windows_and_group_focus() -> Result<()> {
    let slice = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/slice.toml");
    let cfg = qtile_config::parse_file(&slice)?;
    let mut core = drive::configured(&cfg, *cfg.screens.first().ok_or("screen")?)?;
    core.handle(Event::Map("one".into()));
    core.handle(Event::Map("two".into()));
    core.handle(core.toscreen("b", Default::default())?);
    core.handle(Event::Map("three".into()));
    let state = snapshot(&core, &cfg)?;
    for (path, expected) in [
        ("/windows/one/group", json!("a")),
        ("/windows/two/group", json!("a")),
        ("/windows/two/visible", json!(false)),
        ("/windows/three/group", json!("b")),
        ("/groups/a/focus", json!("two")),
        ("/groups/a/layouts/0/current", json!(1)),
        ("/groups/b/focus", json!("three")),
        ("/focus", json!("three")),
    ] {
        assert_eq!(state.pointer(path), Some(&expected), "{path}");
    }
    core.handle(Event::Map("one".into()));
    assert!(
        snapshot(&core, &cfg).is_err(),
        "ambiguous title across groups"
    );
    Ok(())
}
