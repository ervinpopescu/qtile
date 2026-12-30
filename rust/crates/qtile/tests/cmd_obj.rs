use std::io::{ErrorKind, Read, Write};
use std::os::unix::{fs::PermissionsExt, net::UnixListener};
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
