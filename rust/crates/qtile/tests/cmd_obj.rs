use qtile_ipc::{
    Reply, Status,
    server::{IpcServer, ServerConfig},
};
use serde_json::json;
use std::ffi::OsStr;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt, net::UnixListener};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn explicit_root_command_uses_json_and_preserves_status() -> std::io::Result<()> {
    // Socket paths must fit sun_path even under a long Cargo target directory.
    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let path = dir.path().join("s");
    let listener = UnixListener::bind(&path)?;
    listener.set_nonblocking(true)?;
    for name in ["eval", ""] {
        let out = Command::new(env!("CARGO_BIN_EXE_qtile-rs"))
            .args(["cmd-obj", "-s"])
            .arg(&path)
            .args(["-o", "root", "-f", name])
            .output()?;
        assert_eq!(out.status.code(), Some(2));
        assert_eq!(out.stderr, b"cmd-obj: invalid root command\n");
    }
    for (name, reply, code, text) in [
        ("status", r#"[0,"OK"]"#, 0, "OK"),
        ("status", r#"[1,"unknown"]"#, 1, "unknown"),
        ("status", r#"[2,"error"]"#, 2, "error"),
        ("status", "[0,42]", 2, "cmd-obj: expected a string status"),
        ("windows", "[0,[1,2]]", 0, "[1,2]"),
    ] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_qtile-rs"))
            .arg("cmd-obj")
            .arg("-s")
            .arg(&path)
            .args(["-o", "root", "-f", name])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let start = Instant::now();
        let mut peer = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(e)
                    if e.kind() == ErrorKind::WouldBlock
                        && start.elapsed() < Duration::from_secs(5) =>
                {
                    assert!(child.try_wait()?.is_none());
                    std::thread::park_timeout(Duration::from_millis(1));
                }
                Err(e) => return Err(e),
            }
        };
        // BSD/macOS accept() inherits O_NONBLOCK from the listener.
        peer.set_nonblocking(false)?;
        peer.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut request = String::new();
        peer.read_to_string(&mut request)?;
        assert_eq!(request, format!(r#"[[],"{name}",[],{{}},true]"#));
        peer.write_all(reply.as_bytes())?;
        drop(peer);
        let out = child.wait_with_output()?;
        assert_eq!(
            out.status.code(),
            Some(code),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            if code == 0 { out.stdout } else { out.stderr },
            format!("{text}\n").as_bytes()
        );
    }
    Ok(())
}

#[test]
fn discovers_socket_and_routes_selectors_and_args() -> std::io::Result<()> {
    let mode = std::fs::Permissions::from_mode(0o700);
    let dir = tempfile::Builder::new().permissions(mode).tempdir()?;
    let sock = dir.path().join("qtile").join("qtilesocket.wayland-s14");
    let mut srv = IpcServer::bind(sock.clone(), ServerConfig::default())?;
    let sock_str = sock.to_string_lossy().into_owned();
    let mut check = |args: &[&str], expected: &str| -> std::io::Result<()> {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_qtile-rs"));
        cmd.arg("cmd-obj").args(args);
        cmd.env_remove("HOME")
            .env("DISPLAY", OsStr::from_bytes(b"\xff"));
        cmd.env("XDG_CACHE_HOME", dir.path())
            .env("WAYLAND_DISPLAY", "wayland-s14");
        let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let (start, mut seen) = (Instant::now(), None);
        let out = loop {
            let now = Instant::now();
            srv.accept_pending(now)?;
            for id in srv.peer_ids() {
                srv.service_peer(id, now, &mut |req| {
                    seen = serde_json::to_string(&req).ok();
                    Reply(Status::Success, json!([1, 2]))
                });
            }
            if child.try_wait()?.is_some() {
                break child.wait_with_output()?;
            }
            if start.elapsed() >= Duration::from_secs(5) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(std::io::Error::new(ErrorKind::TimedOut, "cmd-obj timeout"));
            }
            std::thread::park_timeout(Duration::from_millis(1));
        };
        assert_eq!(seen.as_deref(), Some(expected));
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{err}");
        assert_eq!(out.stdout, b"[1,2]\n");
        Ok(())
    };
    check(
        &["-o", "root", "-f", "windows"],
        r#"[[],"windows",[],{},true]"#,
    )?;
    check(
        &["-o", "group", "b", "-f", "toscreen"],
        r#"[[["group","b"]],"toscreen",[],{},true]"#,
    )?;
    check(
        &["-o", "window", "-f", "togroup", "-a", "b"],
        r#"[[["window",null]],"togroup",["b"],{},true]"#,
    )?;
    check(
        &["-o", "window", "1", "-f", "info"],
        r#"[[["window",1]],"info",[],{},true]"#,
    )?;
    check(
        &["-o", "screen", "0", "-o", "layout", "max", "-f", "info"],
        r#"[[["screen",0],["layout","max"]],"info",[],{},true]"#,
    )?;
    check(
        &[
            "-a", "1", "--", "-o", "layout", "0", "-f", "cmd", "--socket", &sock_str,
        ],
        r#"[[["layout",0]],"cmd",["1"],{},true]"#,
    )?;
    // Non-UTF-8 display env vars must fail instead of falling through to another socket.
    let bad = OsStr::from_bytes(b"\xff");
    for (wl, x11) in [
        (Some(bad), Some(OsStr::new("wayland-s14"))),
        (Some(OsStr::new("")), Some(bad)),
        (None, Some(bad)),
    ] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_qtile-rs"));
        cmd.args(["cmd-obj", "-o", "root", "-f", "status"])
            .env_remove("HOME")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .env("XDG_CACHE_HOME", dir.path());
        if let Some(v) = wl {
            cmd.env("WAYLAND_DISPLAY", v);
        }
        if let Some(v) = x11 {
            cmd.env("DISPLAY", v);
        }
        let out = cmd.output()?;
        assert_eq!(out.status.code(), Some(2));
        assert_eq!(out.stderr, b"cmd-obj: invalid display name\n");
    }
    assert!(srv.accept_pending(Instant::now())?.is_empty());
    Ok(())
}

#[test]
fn rejects_invalid_cli_arguments() -> std::io::Result<()> {
    for args in [
        &["-o", "root", "-f", "eval"][..],
        &["-o", "window", "abc", "-f", "info"][..],
        &["-o", "window", "0", "-f", "info"][..],
        &["-o", "window", "-1", "-f", "info"][..],
        &["-o", "screen", "-1", "-f", "info"][..],
        &["-o", "root", "extra", "-f", "status"][..],
        &["-o", "root", "-o", "root", "-f", "status"][..],
        &["-o", "group", "a", "-o", "root", "-f", "status"][..],
        &["-o", "unknown", "-f", "info"][..],
        &["-o", "root"][..],
        &["-o", "root", "-f", "status", "-a"][..],
        &["-o", "root", "-f", "cmd", "-a", "1", "-a", "2"][..],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_qtile-rs"))
            .arg("cmd-obj")
            .args(args)
            .env_remove("XDG_CACHE_HOME")
            .env_remove("HOME")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .output()?;
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {err}");
        assert!(
            !err.is_empty() && !err.contains("missing XDG_CACHE_HOME"),
            "{args:?}: {err}"
        );
    }
    for args in [
        &["-o", "root", "-f", "subscribe", "-a", "client_focus"][..],
        &["-f", "subscribe", "-a", "client_focus"][..],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_qtile-rs"))
            .arg("cmd-obj")
            .args(args)
            .output()?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(stderr.contains("qtile-rs subscribe"), "{args:?}: {stderr}");
    }
    Ok(())
}
