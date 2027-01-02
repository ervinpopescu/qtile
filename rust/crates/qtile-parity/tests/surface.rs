use serde_json::{Value, json};
use std::fs;
use std::process::{Command, Output};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const BASE: &str = "621e266cf0440fee2d7ceb4e52ae6f59fe26924d";
const OPTION: &str = r#""option:x":{"source":"x.py","line":2,"default":{"value":1}}"#;

fn contract(items: &str) -> String {
    format!(r#"{{"schema":1,"baseline":"{BASE}","items":{{{items}}}}}"#)
}

fn compare(actual: &str, rules: &str) -> Result<Output> {
    let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let dir = tmp.path().join("contracts");
    fs::create_dir(&dir)?;
    let items = format!(
        r#"{OPTION},
        "command:c":{{"source":"c.py","line":3,"arguments":[{{"name":"x"}}],"async":false,"returns":null}},
        "hook:h":{{"source":"h.py","line":4}},
        "config:d":{{"source":"d.py","line":5,"unresolved":"dynamic"}}"#
    );
    fs::write(dir.join("surface.json"), contract(&items))?;
    fs::write(dir.join("deviations.toml"), rules)?;
    fs::write(tmp.path().join("actual.json"), actual)?;
    Ok(Command::new(env!("CARGO_BIN_EXE_qtile-parity"))
        .current_dir(tmp.path())
        .args(["compare", "--actual", "actual.json"])
        .output()?)
}

fn read(output: Output) -> Result<Value> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[test]
fn dump_reads_only_implemented_defaults_without_a_baseline_file() -> Result<()> {
    let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let dump = read(
        Command::new(env!("CARGO_BIN_EXE_qtile-parity"))
            .current_dir(tmp.path())
            .arg("dump")
            .output()?,
    )?;
    assert_eq!(dump.get("schema"), Some(&json!(1)));
    assert_eq!(dump.get("baseline"), Some(&json!(BASE)));
    let defaults = dump
        .get("items")
        .and_then(Value::as_object)
        .ok_or("missing defaults")?;
    assert_eq!(defaults.len(), 78);
    for cmd in [
        "core.change_vt",
        "core.commands",
        "core.flush",
        "core.session_lock_status",
        "root.status",
        "root.windows",
        "root.get_groups",
        "root.get_screens",
        "root.next_layout",
        "root.prev_layout",
        "root.to_screen",
        "root.next_screen",
        "root.prev_screen",
        "root.reconfigure_screens",
        "root.reload_config",
        "root.restart",
        "root.commands",
        "root.items",
        "group.toscreen",
        "group.info",
        "group.commands",
        "group.items",
        "layout.Max.info",
        "layout.Max.commands",
        "layout.Max.items",
        "layout.Columns.info",
        "layout.Columns.commands",
        "layout.Columns.items",
        "window.togroup",
        "window.info",
        "window.commands",
        "window.items",
        "screen.info",
        "screen.commands",
        "screen.items",
    ] {
        assert!(defaults.contains_key(&format!("command:{cmd}")), "{cmd}");
    }
    assert_eq!(
        dump.pointer("/items/command:root.items/arguments/0/default"),
        None
    );
    assert_eq!(
        dump.pointer("/items/command:root.next_layout/arguments/0/default"),
        Some(&json!({"value": null}))
    );
    assert!(defaults.contains_key("command:layout.Columns.swap_column_left"));
    assert!(defaults.contains_key("layout:Columns"));
    for cmd in ["up", "down", "previous", "next"] {
        assert!(defaults.contains_key(&format!("command:layout.Max.{cmd}")));
    }
    assert!(defaults.contains_key("layout:Max"));
    for (key, value) in [
        ("max.Max.only_focused", json!(true)),
        ("columns.Columns.margin_on_single", Value::Null),
        ("columns.Columns.single_border_width", Value::Null),
        ("columns.Columns.border_on_single", json!(false)),
        ("columns.Columns.num_columns", json!(2)),
    ] {
        assert_eq!(
            defaults.get(&format!("option:libqtile.layout.{key}")),
            Some(&json!({"default":{"value":value}}))
        );
    }
    for (key, value) in [
        ("tap", Value::Null),
        ("pointer_accel", Value::Null),
        ("kb_repeat_rate", json!(25)),
        ("kb_repeat_delay", json!(600)),
    ] {
        assert_eq!(
            defaults.get(&format!(
                "option:libqtile.backend.wayland.inputs.InputConfig.{key}"
            )),
            Some(&json!({"default":{"value":value}}))
        );
    }
    let rows = read(compare(&contract(""), "")?)?;
    let items = rows
        .get("items")
        .and_then(Value::as_object)
        .ok_or("missing items")?;
    assert_eq!(items.len(), 4);
    assert!(
        items
            .values()
            .all(|v| v.get("status") == Some(&json!("open")))
    );
    Ok(())
}

#[test]
fn only_exact_semantics_pass() -> Result<()> {
    let actual = contract(
        r#""option:x":{"default":{"value":2}},"hook:h":{},"config:d":{},
        "command:c":{"arguments":[],"async":false,"returns":null}"#,
    );
    let result = read(compare(&actual, "")?)?;
    for key in ["option:x", "command:c", "config:d"] {
        assert_eq!(
            result.pointer(&format!("/items/{key}/status")),
            Some(&json!("open"))
        );
    }
    assert_eq!(
        result.pointer("/items/hook:h/status"),
        Some(&json!("passed"))
    );
    let exact = read(compare(
        &contract(r#""option:x":{"default":{"value":1}}"#),
        "",
    )?)?;
    assert_eq!(
        exact.pointer("/items/option:x/status"),
        Some(&json!("passed"))
    );
    Ok(())
}

#[test]
fn rejects_duplicate_ids_and_foreign_headers() -> Result<()> {
    for (bad, why) in [
        (contract(&format!("{OPTION},{OPTION}")), "duplicate ID"),
        (contract("").replace(BASE, "other"), "baseline"),
        (contract("").replace("schema\":1", "schema\":0"), "schema"),
    ] {
        let out = compare(&bad, "")?;
        assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains(why));
    }
    Ok(())
}

#[test]
fn deviations_must_explain_one_current_difference() -> Result<()> {
    let rule = r#""option:x" = { kind = "later_phase", reason = "X11 only" }"#;
    let result = read(compare(&contract(""), rule)?)?;
    assert_eq!(
        result.pointer("/items/option:x/status"),
        Some(&json!("deviation"))
    );
    for bad in [
        rule.replace("option:x", "missing"),
        rule.replace("later_phase", "skip"),
        rule.replace("X11 only", "  "),
        format!("{rule}\n{rule}"),
    ] {
        assert!(!compare(&contract(""), &bad)?.status.success());
    }
    assert!(!compare(&contract(OPTION), rule)?.status.success());
    Ok(())
}
