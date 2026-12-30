use qtile_ipc::envelope::{RawEnvelope, parse_event_filter};
use qtile_ipc::events::{EventKind::*, SubscriberHub, SubscriberState};
use qtile_ipc::frame;
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};
use std::{fs, time::Duration, time::Instant};

fn run_events_case(
    sock_name: &str,
    explicit_socket: bool,
    filter: &[&str],
    expected: Vec<Value>,
) -> io::Result<()> {
    let dir = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let sock_dir = dir.path().join("qtile");
    fs::DirBuilder::new().mode(0o700).create(&sock_dir)?;
    let sock_path = sock_dir.join(format!("qtilesocket.{sock_name}"));
    let listener = UnixListener::bind(&sock_path)?;
    listener.set_nonblocking(true)?;

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_qtile-rs"));
    cmd.arg("events");
    if explicit_socket {
        cmd.arg("-s").arg(&sock_path);
    } else {
        cmd.env_remove("HOME").env_remove("DISPLAY");
        cmd.env("XDG_CACHE_HOME", dir.path())
            .env("WAYLAND_DISPLAY", sock_name);
    }
    cmd.args(filter);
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
    let raw = frame::read_frame(&peer, Some(Instant::now() + wait))?
        .ok_or_else(|| io::Error::other("missing events_subscribe frame"))?;
    let env = RawEnvelope::decode_frame(&raw).map_err(io::Error::other)?;
    assert_eq!(env.message_type, "events_subscribe");
    let events = parse_event_filter(&env.content).map_err(io::Error::other)?;
    let mut hub = SubscriberHub::new();
    let id = hub.add_framed_subscriber(peer, events)?;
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
    let count = expected.len();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        BufReader::new(stdout).lines().take(count).for_each(|l| {
            let _ = tx.send(l);
        });
    });
    hub.publish(ClientManaged, Some(10), Some("a".into()), None);
    hub.publish(ClientFocus, Some(10), None, None);
    hub.publish(LayoutChange, None, Some("a".into()), Some("max".into()));
    hub.publish(ClientKilled, Some(10), None, None);
    flush(&mut hub);
    let mut got = Vec::new();
    for _ in 0..count {
        let line = rx.recv_timeout(wait).map_err(io::Error::other)??;
        got.push(serde_json::from_str::<Value>(&line)?);
    }
    assert_eq!(got, expected);
    drop(hub);
    assert!(reader.join().is_ok());
    let out = child.wait_with_output()?;
    assert_eq!((out.status.code(), out.stderr.is_empty()), (Some(0), true));
    Ok(())
}

#[test]
fn streams_all_and_filtered_events() -> io::Result<()> {
    run_events_case(
        "wayland-r31-all",
        false,
        &[],
        vec![
            json!({"event_name": "client_managed", "args": [], "kwargs": {"seq": 1, "window_id": 10, "group": "a"}}),
            json!({"event_name": "client_focus", "args": [], "kwargs": {"seq": 2, "window_id": 10}}),
            json!({"event_name": "layout_change", "args": [], "kwargs": {"seq": 3, "group": "a", "layout": "max"}}),
            json!({"event_name": "client_killed", "args": [], "kwargs": {"seq": 4, "window_id": 10}}),
        ],
    )?;
    run_events_case(
        "wayland-r31-flt",
        true,
        &["client_focus", "layout_change"],
        vec![
            json!({"event_name": "client_focus", "args": [], "kwargs": {"seq": 2, "window_id": 10}}),
            json!({"event_name": "layout_change", "args": [], "kwargs": {"seq": 3, "group": "a", "layout": "max"}}),
        ],
    )
}

#[test]
fn rejects_invalid_events_cli_arguments() -> io::Result<()> {
    for (args, needle) in [
        (&["bogus_event"][..], "unknown event: bogus_event"),
        (&["-s"][..], "missing socket path"),
        (&["-s", ""][..], "missing socket path"),
        (&["-s", "/a", "-s", "/b"][..], "unexpected argument"),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_qtile-rs"))
            .arg("events")
            .args(args)
            .output()?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(stderr.contains(needle), "{args:?}: {stderr}");
    }
    Ok(())
}
