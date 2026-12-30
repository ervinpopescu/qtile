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
    check("../../fixtures/session.toml", 0)?;
    let session_bad = check("../../fixtures/session-bad.toml", 2)?;
    assert!(
        session_bad.contains("session-bad.toml:")
            && session_bad.contains("line 3,")
            && session_bad.contains("unknown_option"),
        "{session_bad}"
    );
    assert!(run(&["check", "--config"], 2)?.contains("usage:"));

    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let xdg_dir = dir.path().join("xdg").join("qtile");
    fs::create_dir_all(&xdg_dir)?;
    fs::write(
        xdg_dir.join("config.toml"),
        "[[screen]]\nwidth = 800\nheight = 600\n[[group]]\nname = 'a'\n[[layout]]\ntype = 'max'\n",
    )?;
    let default_out = Command::new(env!("CARGO_BIN_EXE_qtile-rs"))
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env("XDG_CONFIG_HOME", dir.path().join("xdg"))
        .arg("check")
        .output()?;
    assert_eq!(default_out.status.code(), Some(0));
    let rel_out = Command::new(env!("CARGO_BIN_EXE_qtile-rs"))
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env("XDG_CONFIG_HOME", "relative")
        .env("HOME", dir.path())
        .arg("check")
        .output()?;
    assert_eq!(rel_out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&rel_out.stderr).contains(".config/qtile/config.toml"));

    let inc_keys = dir.path().join("keys.toml");
    fs::write(
        &inc_keys,
        "[[key]]\nbind = 'mod4+h'\nrun = [{ cmd = 'group[missing].toscreen' }]\n",
    )?;
    let inc_main = dir.path().join("main.toml");
    fs::write(
        &inc_main,
        "include = ['keys.toml']\n[[group]]\nname = 'a'\n[[layout]]\ntype = 'max'\n",
    )?;
    let inc_path = inc_main.to_str().ok_or("invalid test path")?;
    let inc_err = check(inc_path, 2)?;
    assert!(
        inc_err.contains("keys.toml") && inc_err.contains("line 3") && inc_err.contains("missing"),
        "{inc_err}"
    );
    let typo_keys = dir.path().join("typo_keys.toml");
    fs::write(
        &typo_keys,
        "[[key]]\nbind = 'mod4+Returrn'\nrun = [{ cmd = 'root.next_layout' }]\n",
    )?;
    let typo_main = dir.path().join("typo_main.toml");
    fs::write(
        &typo_main,
        "include = ['typo_keys.toml']\n[[group]]\nname = 'a'\n[[layout]]\ntype = 'max'\n",
    )?;
    let typo_path = typo_main.to_str().ok_or("invalid test path")?;
    let typo_err = check(typo_path, 2)?;
    assert!(
        typo_err.contains("typo_keys.toml")
            && typo_err.contains("line 2")
            && typo_err.contains("Returrn"),
        "{typo_err}"
    );
    let session_cfg = dir.path().join("session.toml");
    let session_path = session_cfg.to_str().ok_or("invalid test path")?;
    fs::write(&session_cfg, "group=[{name='a'}]\nlayout=[{type='max'}]\n")?;
    let err = check(session_path, 2)?;
    assert!(
        err.contains("expected at least one configured screen"),
        "{err}"
    );
    fs::write(
        &session_cfg,
        "screen=[{width=800,height=600},{width=1024,height=768}]\ngroup=[{name='a'}]\nlayout=[{type='max'}]\n",
    )?;
    check(session_path, 0)?;
    let groups: String = (0..257).map(|i| format!("{{name='g{i}'}},")).collect();
    let layouts = "{type='max'},".repeat(256);
    fs::write(
        &session_cfg,
        format!("screen=[{{width=800,height=600}}]\ngroup=[{groups}]\nlayout=[{layouts}]\n"),
    )?;
    assert!(check(session_path, 2)?.contains("layout instances exceed"));
    fs::write(
        &inc_main,
        "include=['keys.toml']\nscreen=[{width=800,height=600}]\ngroup=[{name='a'}]\nlayout=[{type='max'}]\n",
    )?;
    for (body, needle) in [
        (
            "[[key]]\nbind='mod4+NotARealKey'\nrun=[{cmd='root.next_layout'}]\n",
            "keys.toml: line 2: unknown key name `NotARealKey`",
        ),
        (
            "[[key]]\nbind='mod4+Page_Up'\nrun=[{cmd='root.next_layout'}]\n\
            [[key]]\nbind='mod4+Prior'\nrun=[{cmd='root.prev_layout'}]\n",
            "keys.toml: line 5: duplicate key binding `mod4+Prior`",
        ),
    ] {
        fs::write(&inc_keys, body)?;
        let err = check(inc_path, 2)?;
        assert!(err.contains(needle) && !err.contains("main.toml"), "{err}");
    }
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
