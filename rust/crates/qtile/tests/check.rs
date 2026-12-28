use std::io::{BufRead, BufReader};
use std::{fs, process::Command};

#[test]
fn check_offline() -> Result<(), Box<dyn std::error::Error>> {
    let run = |args: &[&str], code| -> std::io::Result<String> {
        let output = Command::new(env!("CARGO_BIN_EXE_qtile-rs"))
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .args(args)
            .output()?;
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(code), "{args:?}: {error}");
        Ok(error.into_owned())
    };
    let check = |file: &str, code| run(&["check", "--config", file], code);
    check("../../fixtures/slice.toml", 0)?;
    let bad = check("../../fixtures/bad.toml", 2)?;
    assert!(
        bad.contains("bad.toml:") && bad.contains("line 6,"),
        "{bad}"
    );
    assert!(bad.contains("unknown field `num_colums`"), "{bad}");
    assert!(run(&["check", "--config"], 2)?.contains("usage:"));

    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let file = dir.path().join("pilot.toml");
    let path = file.to_str().ok_or("invalid test path")?;
    check(path, 2)?;
    let mut count = 0;
    for entry in fs::read_dir("../../contracts/behavior")? {
        let trace = entry?.path();
        if !trace.extension().is_some_and(|ext| ext == "jsonl") {
            continue;
        }
        let mut line = String::new();
        BufReader::new(fs::File::open(trace)?).read_line(&mut line)?;
        let header: serde_json::Value = serde_json::from_str(&line)?;
        let config = header.get("config").and_then(|v| v.as_str());
        fs::write(path, config.ok_or("missing config")?)?;
        check(path, 0)?;
        count += 1;
    }
    assert_eq!(count, 6);
    Ok(())
}
