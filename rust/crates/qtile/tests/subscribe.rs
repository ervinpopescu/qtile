use qtile_ipc::events::{EventKind::*, SubscribeRequest, SubscriberHub, SubscriberState};
use qtile_ipc::read_request;
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};
use std::{fs, time::Duration, time::Instant};

#[test]
fn streams_live_events_from_discovered_socket() -> io::Result<()> {
    let dir = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let sock_dir = dir.path().join("qtile");
    fs::DirBuilder::new().mode(0o700).create(&sock_dir)?;
    let listener = UnixListener::bind(sock_dir.join("qtilesocket.wayland-s18"))?;
    listener.set_nonblocking(true)?;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_qtile-rs"));
    cmd.arg("subscribe")
        .args(["client_managed", "client_focus", "client_killed"]);
    cmd.env_remove("HOME").env_remove("DISPLAY");
    cmd.env("XDG_CACHE_HOME", dir.path())
        .env("WAYLAND_DISPLAY", "wayland-s18");
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let (start, wait) = (Instant::now(), Duration::from_secs(5));
    let peer = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == ErrorKind::WouldBlock && start.elapsed() < wait => {
                assert!(child.try_wait()?.is_none());
                std::thread::park_timeout(Duration::from_millis(1));
            }
            Err(e) => return Err(e),
        }
    };
    let req = read_request(&peer, wait)?;
    let sub = SubscribeRequest::from_request(&req).map_err(io::Error::other)?;
    let mut hub = SubscriberHub::new();
    let id = hub.add_subscriber(peer, sub.ok_or(ErrorKind::InvalidData)?.events)?;
    let flush = |hub: &mut SubscriberHub| {
        let end = Instant::now() + wait;
        while hub.flush_subscriber(id, 4096).0 == SubscriberState::Writable {
            assert!(Instant::now() < end);
            std::thread::park_timeout(Duration::from_millis(1));
        }
        assert_eq!(hub.subscriber_count(), 1);
    };
    flush(&mut hub);
    let stdout = child.stdout.take().ok_or(ErrorKind::BrokenPipe)?;
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        BufReader::new(stdout).lines().take(3).for_each(|l| {
            let _ = tx.send(l);
        });
    });
    hub.publish(ClientManaged, Some(10), Some("a\"b\\café\n".into()), None);
    hub.publish(ClientFocus, Some(10), None, None);
    hub.publish(LayoutChange, None, Some("a".into()), Some("max".into()));
    hub.publish(ClientKilled, Some(10), None, None);
    flush(&mut hub);
    let mut got = Vec::new();
    for _ in 0..3 {
        let line = rx.recv_timeout(wait).map_err(io::Error::other)??;
        got.push(serde_json::from_str::<Value>(&line)?);
    }
    let exp = vec![
        json!({"seq": 1, "event": "client_managed", "window_id": 10, "group": "a\"b\\café\n"}),
        json!({"seq": 2, "event": "client_focus", "window_id": 10}),
        json!({"seq": 4, "event": "client_killed", "window_id": 10}),
    ];
    assert_eq!(got, exp);
    drop(hub);
    assert!(reader.join().is_ok());
    let out = child.wait_with_output()?;
    assert_eq!((out.status.code(), out.stderr.is_empty()), (Some(0), true));
    Ok(())
}

#[test]
fn rejects_empty_and_unknown_events() -> io::Result<()> {
    let empty = "subscribe requires at least one event name";
    for (args, needle) in [
        (&[][..], empty),
        (&["-s", "/nonexistent"][..], empty),
        (&["bogus_event"][..], "unknown event: bogus_event"),
    ] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_qtile-rs"));
        let out = cmd.arg("subscribe").args(args).output()?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(stderr.contains(needle), "{args:?}: {stderr}");
    }
    Ok(())
}
