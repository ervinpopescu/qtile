use serde_json::{Value, json};
use std::fs;
use std::process::{Command, Output};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const BASE: &str = "621e266cf0440fee2d7ceb4e52ae6f59fe26924d";

fn fixture() -> Result<tempfile::TempDir> {
    let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let dir = tmp.path().join("contracts");
    fs::create_dir_all(dir.join("behavior"))?;
    let contract = |items| json!({"schema":1, "baseline":BASE, "items":items}).to_string();
    fs::write(
        dir.join("surface.json"),
        contract(json!({"hook:x":{"source":"x.py","line":1}})),
    )?;
    fs::write(
        dir.join("inventory.json"),
        contract(json!({
            "test/a": {"source":"test/a", "line":2, "recorded":true},
            "test/b": {"source":"test/b", "line":3, "recorded":false, "reason":"no manager"}
        })),
    )?;
    fs::write(
        dir.join("protocols.json"),
        contract(json!({
            "protocol:wl_shm": {"source":"server.c:896", "version": 1}
        })),
    )?;
    fs::write(
        dir.join("behavior/a.jsonl"),
        json!({"schema":1,"baseline":BASE,"node":"test/a"}).to_string(),
    )?;
    fs::write(tmp.path().join("actual.json"), contract(json!({})))?;
    fs::write(dir.join("deviations.toml"), "")?;
    Ok(tmp)
}

fn cli(tmp: &tempfile::TempDir, args: &[&str]) -> Result<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_qtile-parity"))
        .current_dir(tmp.path())
        .args(args)
        .output()?)
}

#[test]
fn recording_is_open_and_skips_have_evidence() -> Result<()> {
    let tmp = fixture()?;
    let output = cli(&tmp, &["report", "--write"])?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data: Value =
        serde_json::from_slice(&fs::read(tmp.path().join("contracts/results.json"))?)?;
    assert_eq!(data.pointer("/items/test~1a/status"), Some(&json!("open")));
    assert_eq!(
        data.pointer("/items/protocol:wl_shm/status"),
        Some(&json!("open"))
    );
    assert_eq!(
        data.pointer("/items/test~1b/status"),
        Some(&json!("not_covered"))
    );
    assert_eq!(
        data.pointer("/items/test~1b/reason"),
        Some(&json!("no manager"))
    );
    let path = tmp.path().join("PARITY.md");
    let text = fs::read_to_string(&path)?;
    assert!(text.contains(BASE) && text.contains("Widget") && text.contains("Protocol"));
    fs::remove_file(path)?;
    assert!(!cli(&tmp, &["report", "--check"])?.status.success());
    Ok(())
}

#[test]
fn reject_silent_skips_and_missing_traces() -> Result<()> {
    let tmp = fixture()?;
    let path = tmp.path().join("contracts/inventory.json");
    let original = fs::read_to_string(&path)?;
    fs::write(&path, original.replace("no manager", "  "))?;
    assert!(String::from_utf8_lossy(&cli(&tmp, &["report", "--write"])?.stderr).contains("test/b"));
    fs::write(&path, original)?;
    fs::remove_file(tmp.path().join("contracts/behavior/a.jsonl"))?;
    assert!(String::from_utf8_lossy(&cli(&tmp, &["report", "--write"])?.stderr).contains("test/a"));
    Ok(())
}

#[test]
fn reject_repeated_or_nonexistent_deviations() -> Result<()> {
    let tmp = fixture()?;
    let rule = r#""test/b" = {kind="replaced",reason="direct port"}
"protocol:wl_shm" = {kind="later_phase",reason="deferred"}"#;
    let path = tmp.path().join("contracts/deviations.toml");
    fs::write(&path, rule)?;
    assert!(cli(&tmp, &["report", "--write"])?.status.success());
    let surface = cli(&tmp, &["compare", "--actual", "actual.json"])?;
    assert!(surface.status.success());
    for bad in [
        format!("{rule}\n{rule}"),
        rule.replace("test/b", "test/missing"),
    ] {
        fs::write(&path, bad)?;
        assert!(!cli(&tmp, &["report", "--write"])?.status.success());
    }
    Ok(())
}
