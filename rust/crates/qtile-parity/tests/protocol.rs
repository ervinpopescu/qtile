use serde_json::{Value, json};
use std::fs;
use std::process::{Command, Output};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const BASE: &str = "621e266cf0440fee2d7ceb4e52ae6f59fe26924d";

fn contract(items: Value) -> String {
    json!({"schema": 1, "baseline": BASE, "items": items}).to_string()
}

fn run(actual: &str, rules: &str) -> Result<Output> {
    let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let dir = tmp.path().join("contracts");
    fs::create_dir(&dir)?;
    let baseline = json!({
        "protocol:wl_shm": {"version": 1, "source": "server.c:896"},
        "protocol:xdg_wm_base": {"version": 7, "source": "server.c:1057"},
        "protocol:zwp_linux_dmabuf_v1": {
            "version": null,
            "source": "server.c:896",
            "note": "renderer-gated"
        }
    });
    fs::write(dir.join("protocols.json"), contract(baseline))?;
    fs::write(dir.join("deviations.toml"), rules)?;
    fs::write(tmp.path().join("actual.json"), actual)?;
    Ok(Command::new(env!("CARGO_BIN_EXE_qtile-parity"))
        .current_dir(tmp.path())
        .args(["protocol", "--actual", "actual.json"])
        .output()?)
}

#[test]
fn higher_version_passes_and_logs_while_deviation_covers_lower() -> Result<()> {
    let rules = r#""protocol:xdg_wm_base" = { kind = "later_phase", reason = "Smithay v6" }"#;
    let actual = contract(json!({
        "protocol:wl_shm": {"version": 2},
        "protocol:xdg_wm_base": {"version": 6},
        "protocol:zwp_pointer_gestures_v1": {"version": 3}
    }));
    let out = run(&actual, rules)?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("protocol:wl_shm v2 >= baseline v1"));
    let data: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(
        data.pointer("/items/protocol:wl_shm/status"),
        Some(&json!("passed"))
    );
    assert_eq!(
        data.pointer("/items/protocol:xdg_wm_base/status"),
        Some(&json!("deviation"))
    );
    assert_eq!(
        data.pointer("/items/protocol:zwp_linux_dmabuf_v1/status"),
        Some(&json!("not_covered"))
    );

    let with_cond = contract(json!({
        "protocol:wl_shm": {"version": 1},
        "protocol:xdg_wm_base": {"version": 6},
        "protocol:zwp_linux_dmabuf_v1": {"version": 5}
    }));
    let out = run(&with_cond, rules)?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let data: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(
        data.pointer("/items/protocol:zwp_linux_dmabuf_v1/status"),
        Some(&json!("passed"))
    );
    Ok(())
}

#[test]
fn rejects_missing_lower_duplicate_stale_and_empty() -> Result<()> {
    let missing = contract(json!({"protocol:xdg_wm_base": {"version": 7}}));
    let out = run(&missing, "")?;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("protocol:wl_shm"));

    let lower = contract(json!({
        "protocol:wl_shm": {"version": 1},
        "protocol:xdg_wm_base": {"version": 6}
    }));
    let out = run(&lower, "")?;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("v6 < v7"));

    let dup = format!(
        r#"{{"schema":1,"baseline":"{BASE}","items":{{"protocol:wl_shm":{{"version":1}},"protocol:wl_shm":{{"version":1}}}}}}"#
    );
    let out = run(&dup, "")?;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("duplicate ID"));

    let stale = r#""protocol:wl_shm" = { kind = "later_phase", reason = "done" }"#;
    let exact = contract(json!({
        "protocol:wl_shm": {"version": 1},
        "protocol:xdg_wm_base": {"version": 7}
    }));
    let out = run(&exact, stale)?;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("stale deviation"));

    for empty in ["", &contract(json!({}))] {
        let out = run(empty, "")?;
        assert!(!out.status.success());
    }

    let zero = contract(json!({
        "protocol:wl_shm": {"version": 0},
        "protocol:xdg_wm_base": {"version": 7}
    }));
    let out = run(&zero, "")?;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid actual global"));

    let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let dir = tmp.path().join("contracts");
    fs::create_dir(&dir)?;
    fs::write(dir.join("deviations.toml"), "")?;
    fs::write(tmp.path().join("actual.json"), &exact)?;
    for bad in [
        json!({"wl_shm": {"version": 1, "source": "server.c:896"}}),
        json!({"protocol:wl_shm": {"version": 0, "source": "server.c:896"}}),
    ] {
        fs::write(dir.join("protocols.json"), contract(bad))?;
        let out = Command::new(env!("CARGO_BIN_EXE_qtile-parity"))
            .current_dir(tmp.path())
            .args(["protocol", "--actual", "actual.json"])
            .output()?;
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("invalid baseline global"));
    }
    Ok(())
}
