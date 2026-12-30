use qtile_ipc::{
    Reply, Request, Status, call,
    events::{EventKind, SubscribeRequest, SubscriberHub, SubscriberState},
    server::{
        IpcServer, PeerId, PeerInterest, PeerOutcome, RequestAction, ServerConfig, cache_dir,
        discover_socket, socket_path, validate_display,
    },
};
use rustix::net::sockopt;
use serde_json::json;
use std::ffi::OsStr;
use std::fs::{self, DirBuilder};
use std::io::{self, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::{
    fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
    net::{UnixListener, UnixStream},
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static COUNTER: AtomicU64 = AtomicU64::new(0);
const WAIT: Duration = Duration::from_secs(2);
const REQ: &str = r#"[[],"status",[],{},true]"#;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> io::Result<Self> {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        // Keep the prefix short so socket paths fit macOS's 103-byte sun_path.
        let dir = std::env::temp_dir().join(format!("qi-{}-{id}", std::process::id()));
        DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(Self(dir))
    }

    fn qtile_dir(&self) -> PathBuf {
        self.0.join("qtile")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn echo(req: Request) -> Reply {
    Reply(Status::Success, json!({"cmd": req.1}))
}

fn connect(path: &Path) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(path)?;
    // Darwin rejects setsockopt after both writers close, even with unread data.
    stream.set_read_timeout(Some(WAIT))?;
    Ok(stream)
}

fn read_reply(mut stream: UnixStream) -> io::Result<Reply> {
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf)?;
    Ok(serde_json::from_slice(&buf)?)
}

fn drain_peer(
    server: &mut IpcServer,
    id: PeerId,
    now: Instant,
    handle: &mut impl FnMut(Request) -> Reply,
) {
    let deadline = Instant::now() + WAIT;
    while server.service_peer(id, now, handle) != PeerInterest::Closed {
        assert!(Instant::now() < deadline, "timed out draining IPC peer");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn lock_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

#[test]
fn path_validation_and_discovery_order() -> io::Result<()> {
    let tmp = TempDir::new()?;
    let xdg = tmp.0.as_os_str();
    let home = OsStr::new("/home/tester");

    assert_eq!(cache_dir(Some(xdg), Some(home))?, tmp.qtile_dir());
    assert_eq!(
        cache_dir(None, Some(home))?,
        PathBuf::from("/home/tester/.cache/qtile")
    );
    assert_eq!(
        cache_dir(Some(OsStr::new("")), Some(home))?,
        PathBuf::from("/home/tester/.cache/qtile")
    );
    assert!(cache_dir(Some(OsStr::new("relative")), Some(home)).is_err());
    assert!(cache_dir(None, None).is_err());

    for valid in ["wayland-0", ":0", "test-1.2"] {
        validate_display(valid)?;
    }
    let long = "a".repeat(65);
    for invalid in [
        "",
        ".",
        "..",
        "a/b",
        "a..b",
        "a\0b",
        "a b",
        "a\nb",
        long.as_str(),
    ] {
        assert!(validate_display(invalid).is_err(), "accepted {invalid:?}");
    }

    assert_eq!(
        socket_path("wayland-1", Some(xdg), None)?,
        tmp.qtile_dir().join("qtilesocket.wayland-1")
    );
    assert_eq!(
        discover_socket(Some("exp"), Some(xdg), None, Some("wl"), Some(":1"))?,
        tmp.qtile_dir().join("qtilesocket.exp")
    );
    assert_eq!(
        discover_socket(None, Some(xdg), None, Some("wl"), Some(":1"))?,
        tmp.qtile_dir().join("qtilesocket.wl")
    );
    assert_eq!(
        discover_socket(None, Some(xdg), None, Some(""), Some(":1"))?,
        tmp.qtile_dir().join("qtilesocket.:1")
    );
    assert!(discover_socket(None, Some(xdg), None, None, None).is_err());
    assert!(!tmp.qtile_dir().exists());

    let dir = tmp.qtile_dir();
    DirBuilder::new().mode(0o700).create(&dir)?;
    let x11_fallback = dir.join("qtilesocket.:0");
    let _x11 = UnixListener::bind(&x11_fallback)?;
    assert_eq!(
        discover_socket(None, Some(xdg), None, None, None)?,
        x11_fallback
    );

    // Non-sockets and dangling symlinks at wayland-0 must fall through to :0.
    let wl_fallback = dir.join("qtilesocket.wayland-0");
    fs::write(&wl_fallback, b"")?;
    assert_eq!(
        discover_socket(None, Some(xdg), None, None, None)?,
        x11_fallback
    );
    fs::remove_file(&wl_fallback)?;
    symlink(dir.join("missing"), &wl_fallback)?;
    assert_eq!(
        discover_socket(None, Some(xdg), None, None, None)?,
        x11_fallback
    );
    fs::remove_file(&wl_fallback)?;
    let _wl = UnixListener::bind(&wl_fallback)?;
    assert_eq!(
        discover_socket(None, Some(xdg), None, None, None)?,
        wl_fallback
    );
    Ok(())
}

#[test]
fn private_binding_occupied_rejection_and_drop() -> io::Result<()> {
    let tmp = TempDir::new()?;
    let sock_a = tmp.qtile_dir().join("qtilesocket.wayland-0");
    let sock_b = tmp.qtile_dir().join("qtilesocket.:0");
    let server_a = IpcServer::bind(sock_a.clone(), ServerConfig::default())?;
    assert_eq!(fs::symlink_metadata(tmp.qtile_dir())?.mode() & 0o777, 0o700);
    assert_eq!(fs::symlink_metadata(&sock_a)?.mode() & 0o777, 0o600);
    assert_eq!(
        fs::symlink_metadata(lock_path(&sock_a))?.mode() & 0o777,
        0o600
    );

    let occupied = IpcServer::bind(sock_a.clone(), ServerConfig::default());
    assert!(matches!(occupied, Err(e) if e.kind() == io::ErrorKind::AddrInUse));
    assert!(fs::symlink_metadata(&sock_a).is_ok());

    let server_b = IpcServer::bind(sock_b.clone(), ServerConfig::default())?;
    drop(server_a);
    assert!(fs::symlink_metadata(&sock_a).is_err());
    assert!(fs::symlink_metadata(lock_path(&sock_a)).is_err());
    assert!(fs::symlink_metadata(&sock_b).is_ok());
    assert!(fs::symlink_metadata(lock_path(&sock_b)).is_ok());
    // Replacing the socket or lock inode behind our back must keep Drop from unlinking it.
    fs::remove_file(&sock_b)?;
    let _replacement = UnixListener::bind(&sock_b)?;
    let rep_meta = fs::symlink_metadata(&sock_b)?;
    let lock_b = lock_path(&sock_b);
    fs::remove_file(&lock_b)?;
    fs::write(&lock_b, b"other")?;
    let rep_lock_meta = fs::symlink_metadata(&lock_b)?;
    drop(server_b);
    let after_meta = fs::symlink_metadata(&sock_b)?;
    assert_eq!(
        (after_meta.dev(), after_meta.ino()),
        (rep_meta.dev(), rep_meta.ino())
    );
    let after_lock_meta = fs::symlink_metadata(&lock_b)?;
    assert_eq!(
        (after_lock_meta.dev(), after_lock_meta.ino()),
        (rep_lock_meta.dev(), rep_lock_meta.ino())
    );
    assert_eq!(fs::read(&lock_b)?, b"other");

    for bad_cfg in [
        ServerConfig {
            max_accepts_per_tick: 0,
            ..ServerConfig::default()
        },
        ServerConfig {
            max_io_bytes_per_tick: 0,
            ..ServerConfig::default()
        },
    ] {
        let zero = IpcServer::bind(tmp.qtile_dir().join("qtilesocket.zero"), bad_cfg);
        assert!(matches!(zero, Err(e) if e.kind() == ErrorKind::InvalidInput));
    }

    let open_dir = tmp.0.join("open");
    DirBuilder::new().mode(0o755).create(&open_dir)?;
    fs::set_permissions(&open_dir, fs::Permissions::from_mode(0o755))?;
    assert!(IpcServer::bind(open_dir.join("qtilesocket.x"), ServerConfig::default()).is_err());

    let link_dir = tmp.0.join("link");
    symlink(tmp.qtile_dir(), &link_dir)?;
    assert!(IpcServer::bind(link_dir.join("qtilesocket.x"), ServerConfig::default()).is_err());

    let orphan_lock = tmp.qtile_dir().join("qtilesocket.locked");
    fs::write(lock_path(&orphan_lock), b"")?;
    let locked = IpcServer::bind(orphan_lock.clone(), ServerConfig::default());
    assert!(matches!(locked, Err(e) if e.kind() == io::ErrorKind::AddrInUse));
    assert!(fs::symlink_metadata(lock_path(&orphan_lock)).is_ok());
    Ok(())
}

#[test]
fn ipc_dir_permission_error_messages() -> io::Result<()> {
    let tmp = TempDir::new()?;
    let denied_msg = |dir: &Path| -> io::Result<String> {
        match IpcServer::bind(dir.join("s"), ServerConfig::default()) {
            Err(e) if e.kind() == ErrorKind::PermissionDenied => Ok(e.to_string()),
            Err(e) => Err(e),
            Ok(_) => Err(io::Error::other(format!("accepted {}", dir.display()))),
        }
    };

    let open = tmp.0.join("open-755");
    DirBuilder::new().mode(0o755).create(&open)?;
    fs::set_permissions(&open, fs::Permissions::from_mode(0o755))?;
    let msg = denied_msg(&open)?;
    let open_str = open.display().to_string();
    assert!(msg.contains(&open_str) && msg.contains("0755"), "{msg}");
    assert!(msg.contains(&format!("chmod 700 {open_str}")), "{msg}");

    let spaced = tmp.0.join("with space");
    DirBuilder::new().mode(0o755).create(&spaced)?;
    fs::set_permissions(&spaced, fs::Permissions::from_mode(0o755))?;
    let msg = denied_msg(&spaced)?;
    assert!(msg.contains("0755"), "{msg}");
    assert!(
        msg.contains(&format!("chmod 700 '{}'", spaced.display())),
        "{msg}"
    );

    let target = tmp.qtile_dir();
    DirBuilder::new().mode(0o700).create(&target)?;
    let link = tmp.0.join("link-dir");
    symlink(&target, &link)?;
    let file = tmp.0.join("reg-file");
    fs::write(&file, b"")?;
    for bad in [&link, &file] {
        let msg = denied_msg(bad)?;
        assert!(msg.contains(&bad.display().to_string()), "{msg}");
        assert!(!msg.contains("chmod 700"), "{msg}");
    }
    Ok(())
}

#[test]
fn stalled_writer_does_not_block_round_trip() -> io::Result<()> {
    let tmp = TempDir::new()?;
    let path = tmp.qtile_dir().join("qtilesocket.test");
    let mut server = IpcServer::bind(path.clone(), ServerConfig::default())?;
    let now = Instant::now();

    let mut stalled = UnixStream::connect(&path)?;
    stalled.write_all(b"[[],\"status\"")?;
    let stalled_ids = server.accept_pending(now)?;
    assert_eq!(stalled_ids.len(), 1);
    let stalled_id = *stalled_ids
        .first()
        .ok_or_else(|| io::Error::other("missing stalled peer"))?;
    assert_eq!(
        server.service_peer(stalled_id, now, &mut echo),
        PeerInterest::Read
    );
    assert_eq!(server.peer_count(), 1);
    assert!(server.next_deadline().is_some());

    let req: Request = serde_json::from_str(REQ)?;
    std::thread::scope(|s| -> io::Result<()> {
        let client_job = s.spawn(|| -> io::Result<Reply> {
            let client = UnixStream::connect(&path)?;
            call(&client, &req, WAIT)
        });
        let deadline = Instant::now() + WAIT;
        let fast_id = loop {
            let ids = server.accept_pending(now)?;
            if let Some(id) = ids.first().copied() {
                break id;
            }
            assert!(Instant::now() < deadline, "timed out accepting IPC peer");
            std::thread::sleep(Duration::from_millis(2));
        };
        drain_peer(&mut server, fast_id, now, &mut echo);
        let Reply(status, value) = client_job
            .join()
            .map_err(|_| io::Error::other("client panicked"))??;
        assert_eq!((status, value), (Status::Success, json!({"cmd": "status"})));
        Ok(())
    })?;
    assert_eq!(server.path(), path.as_path());
    let _ = server.listener_fd();
    assert!(server.peer_fd(stalled_id).is_some());
    assert_eq!(server.peer_ids(), vec![stalled_id]);
    assert_eq!(server.peer_count(), 1);
    assert_eq!(server.peer_interest(stalled_id), PeerInterest::Read);
    drop(stalled);
    Ok(())
}

#[test]
fn invalid_frames_oversized_and_broken_pipe() -> io::Result<()> {
    let tmp = TempDir::new()?;
    let path = tmp.qtile_dir().join("qtilesocket.test");
    let mut server = IpcServer::bind(path.clone(), ServerConfig::default())?;
    let now = Instant::now();

    let oversized = vec![b' '; (1 << 20) + 1];
    let deep = format!(
        r#"[[],"x",{}{},{{}},true]"#,
        "[".repeat(140),
        "]".repeat(140)
    );
    let cases: [&[u8]; 4] = [b"[", b"\xff", deep.as_bytes(), oversized.as_slice()];
    for payload in cases {
        let mut client = connect(&path)?;
        let ids = server.accept_pending(now)?;
        let id = *ids
            .first()
            .ok_or_else(|| io::Error::other("missing peer"))?;
        let mut sent = 0;
        let mut interest = PeerInterest::Read;
        let deadline = Instant::now() + WAIT;
        client.set_nonblocking(true)?;
        while sent < payload.len() && interest == PeerInterest::Read {
            assert!(Instant::now() < deadline, "timed out sending IPC payload");
            let end = (sent + 16 * 1024).min(payload.len());
            if let Some(slice) = payload.get(sent..end) {
                match client.write(slice) {
                    Ok(n) => sent += n,
                    Err(e)
                        if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                    Err(e) => return Err(e),
                }
            }
            interest = server.service_peer(id, now, &mut echo);
        }
        client.set_nonblocking(false)?;
        if interest == PeerInterest::Read {
            client.shutdown(Shutdown::Write)?;
        }
        drain_peer(&mut server, id, now, &mut echo);
        let Reply(status, value) = read_reply(client)?;
        assert_eq!(status, Status::Exception);
        assert!(value.is_string());
    }

    // 0x00 prefix selects #6080 framing, so invalid JSON inside a 1-byte frame gets a framed error.
    let mut framed_bad = connect(&path)?;
    framed_bad.write_all(b"\0\0\0\x01N")?;
    framed_bad.shutdown(Shutdown::Write)?;
    let id = *server
        .accept_pending(now)?
        .first()
        .ok_or_else(|| io::Error::other("missing framed peer"))?;
    drain_peer(&mut server, id, now, &mut echo);
    let raw = qtile_ipc::frame::read_frame(&framed_bad, Some(Instant::now() + WAIT))?
        .ok_or_else(|| io::Error::other("missing framed error reply"))?;
    let env = qtile_ipc::envelope::RawEnvelope::decode_frame(&raw).map_err(io::Error::other)?;
    assert_eq!(env.message_type, "reply");
    assert_eq!(env.content.get("status"), Some(&json!(2)));

    let mut big_reply_client = connect(&path)?;
    big_reply_client.write_all(REQ.as_bytes())?;
    big_reply_client.shutdown(Shutdown::Write)?;
    let ids = server.accept_pending(now)?;
    let id = *ids
        .first()
        .ok_or_else(|| io::Error::other("missing peer"))?;
    let mut big = |_: Request| Reply(Status::Success, json!("x".repeat((1 << 20) + 16)));
    drain_peer(&mut server, id, now, &mut big);
    let Reply(status, value) = read_reply(big_reply_client)?;
    assert_eq!(status, Status::Exception);
    assert!(value.is_string());

    let mut gone = UnixStream::connect(&path)?;
    gone.write_all(REQ.as_bytes())?;
    gone.shutdown(Shutdown::Write)?;
    let ids = server.accept_pending(now)?;
    let id = *ids
        .first()
        .ok_or_else(|| io::Error::other("missing peer"))?;
    drop(gone);
    assert_eq!(
        server.service_peer(id, now, &mut echo),
        PeerInterest::Closed
    );
    assert_eq!(server.peer_count(), 0);
    Ok(())
}

#[test]
fn caps_per_tick_budget_and_idle_sweep() -> io::Result<()> {
    let tmp = TempDir::new()?;
    let path = tmp.qtile_dir().join("qtilesocket.test");
    let config = ServerConfig {
        max_peers: 2,
        max_accepts_per_tick: 1,
        max_io_bytes_per_tick: 16,
        idle_timeout: Duration::from_secs(5),
    };
    let mut server = IpcServer::bind(path.clone(), config)?;
    let t0 = Instant::now();

    let mut c1 = connect(&path)?;
    let c2 = connect(&path)?;
    let mut c3 = connect(&path)?;

    let p1 = *server
        .accept_pending(t0)?
        .first()
        .ok_or_else(|| io::Error::other("missing peer 1"))?;
    assert_eq!(server.peer_count(), 1);
    let p2 = *server
        .accept_pending(t0)?
        .first()
        .ok_or_else(|| io::Error::other("missing peer 2"))?;
    assert_eq!(server.peer_count(), 2);
    assert!(server.accept_pending(t0)?.is_empty());
    assert_eq!(server.peer_count(), 2);
    let mut eof = [0u8; 1];
    assert_eq!(c3.read(&mut eof)?, 0);

    c1.write_all(REQ.as_bytes())?;
    c1.shutdown(Shutdown::Write)?;
    assert_eq!(server.service_peer(p1, t0, &mut echo), PeerInterest::Read);
    assert!(!server.is_pending_decode(p1));
    // Tick 2 reads the final 8 bytes and EOF, leaving 8 < 16 so decode waits for a full tick.
    assert_eq!(server.service_peer(p1, t0, &mut echo), PeerInterest::Read);
    assert!(server.is_pending_decode(p1));
    assert_eq!(server.service_peer(p1, t0, &mut echo), PeerInterest::Write);
    assert!(!server.is_pending_decode(p1));
    assert_eq!(server.peer_interest(p1), PeerInterest::Write);
    drain_peer(&mut server, p1, t0 + Duration::from_secs(1), &mut echo);
    let Reply(status, value) = read_reply(c1)?;
    assert_eq!((status, value), (Status::Success, json!({"cmd": "status"})));

    let swept = server.sweep_idle(t0 + Duration::from_secs(5));
    assert_eq!(swept, vec![p2]);
    assert_eq!(server.peer_count(), 0);
    drop(c2);
    Ok(())
}

#[test]
fn stalled_reader_yields_write_interest_and_drains() -> io::Result<()> {
    let tmp = TempDir::new()?;
    let path = tmp.qtile_dir().join("qtilesocket.slow");
    let config = ServerConfig {
        max_io_bytes_per_tick: 1 << 20,
        ..ServerConfig::default()
    };
    let mut server = IpcServer::bind(path.clone(), config)?;
    let now = Instant::now();
    let mut slow = connect(&path)?;
    sockopt::set_socket_recv_buffer_size(&slow, 4096)?;
    let id = *server
        .accept_pending(now)?
        .first()
        .ok_or_else(|| io::Error::other("missing slow peer"))?;
    let fd = server
        .peer_fd(id)
        .ok_or_else(|| io::Error::other("missing slow peer fd"))?;
    sockopt::set_socket_send_buffer_size(fd, 4096)?;
    slow.write_all(REQ.as_bytes())?;
    slow.shutdown(Shutdown::Write)?;

    let expected = json!("y".repeat(256 * 1024));
    let mut reply = |_: Request| Reply(Status::Success, expected.clone());
    let mut budget = 1 << 20;
    assert_eq!(
        server.service_peer_budgeted(id, now, &mut budget, &mut reply),
        PeerInterest::Write
    );
    assert!(budget > 0, "expected send EAGAIN before budget ran out");

    slow.set_nonblocking(true)?;
    let (mut raw, mut chunk, mut eof) = (Vec::new(), [0u8; 8192], false);
    let mut interest = PeerInterest::Write;
    let deadline = Instant::now() + WAIT;
    while !eof || interest != PeerInterest::Closed {
        assert!(Instant::now() < deadline, "timed out draining slow reader");
        if !eof {
            match slow.read(&mut chunk) {
                Ok(0) => eof = true,
                Ok(n) => raw.extend_from_slice(chunk.get(..n).unwrap_or_default()),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(e) => return Err(e),
            }
        }
        if interest != PeerInterest::Closed {
            interest = server.service_peer(id, now, &mut reply);
        }
    }
    let Reply(status, value) = serde_json::from_slice(&raw)?;
    assert_eq!((status, value), (Status::Success, expected));
    Ok(())
}

#[test]
fn large_frames_defer_decode_until_budget_allows() -> io::Result<()> {
    let tmp = TempDir::new()?;
    let path = tmp.qtile_dir().join("qtilesocket.decode");
    let config = ServerConfig {
        max_io_bytes_per_tick: 64,
        ..ServerConfig::default()
    };
    let mut server = IpcServer::bind(path.clone(), config)?;
    let now = Instant::now();
    let mut open = |name: &str, pad: usize, want_len: usize| -> io::Result<(UnixStream, PeerId)> {
        let frame = format!(r#"[[],"{name}",["{}"],{{}},true]"#, "a".repeat(pad));
        assert_eq!(frame.len(), want_len);
        let mut stream = connect(&path)?;
        stream.write_all(frame.as_bytes())?;
        stream.shutdown(Shutdown::Write)?;
        let id = *server
            .accept_pending(now)?
            .first()
            .ok_or_else(|| io::Error::other("missing peer"))?;
        Ok((stream, id))
    };
    let (c1, p1) = open("l1", 128, 150)?;
    let (c2, p2) = open("l2", 128, 150)?;
    let (c3, p3) = open("m1", 28, 50)?;

    let mut seen = Vec::new();
    let mut step = |id: PeerId, budget: &mut usize| {
        let next = server.service_peer_budgeted(id, now, budget, &mut |req| {
            seen.push(req.1.clone());
            echo(req)
        });
        (next, server.is_pending_decode(id), seen.clone())
    };
    // Both 150-byte frames finish reading on tick 3 (22 bytes, 42 left < 64) without decoding.
    for id in [p1, p2] {
        for _ in 0..2 {
            let mut b = 64;
            assert_eq!(step(id, &mut b), (PeerInterest::Read, false, vec![]));
            assert_eq!(b, 0);
        }
        let mut b = 64;
        assert_eq!(step(id, &mut b), (PeerInterest::Read, true, vec![]));
        assert_eq!(b, 42);
    }
    // One byte shy of a full tick still defers a frame larger than the tick budget.
    let mut short = 63;
    assert_eq!(step(p1, &mut short), (PeerInterest::Read, true, vec![]));
    assert_eq!(short, 63);
    // One full tick decodes p1 and leaves p2 deferred until the next full tick.
    let mut tick = 64;
    assert_eq!(
        step(p1, &mut tick),
        (PeerInterest::Write, false, vec!["l1".into()])
    );
    assert_eq!(tick, 0);
    assert_eq!(
        step(p2, &mut tick),
        (PeerInterest::Read, true, vec!["l1".into()])
    );
    let mut next_tick = 64;
    assert_eq!(
        step(p2, &mut next_tick),
        (PeerInterest::Write, false, vec!["l1".into(), "l2".into()])
    );
    assert_eq!(next_tick, 0);
    // A 50-byte frame (<= 64) waits until remaining budget covers its exact length.
    let mut b = 64;
    assert_eq!(step(p3, &mut b).0, PeerInterest::Read);
    assert_eq!(b, 14);
    let mut b = 49;
    assert!(step(p3, &mut b).1);
    assert_eq!(b, 49);
    let mut b = 50;
    assert_eq!(
        step(p3, &mut b),
        (
            PeerInterest::Write,
            false,
            vec!["l1".into(), "l2".into(), "m1".into()]
        )
    );
    assert_eq!(b, 0);

    for (stream, id, name) in [(c1, p1, "l1"), (c2, p2, "l2"), (c3, p3, "m1")] {
        drain_peer(&mut server, id, now, &mut echo);
        let Reply(status, value) = read_reply(stream)?;
        assert_eq!((status, value), (Status::Success, json!({"cmd": name})));
    }
    Ok(())
}

#[test]
fn hands_off_subscribe_peer_only_after_half_close() -> io::Result<()> {
    let tmp = TempDir::new()?;
    let path = tmp.qtile_dir().join("qtilesocket.test");
    let mut server = IpcServer::bind(path.clone(), ServerConfig::default())?;
    let mut hub = SubscriberHub::with_limits(1, 4096, 8);
    let now = Instant::now();
    let mut route = |req: Request| match SubscribeRequest::from_request(&req) {
        Ok(Some(sub)) => RequestAction::Subscribe(sub),
        Err(msg) => RequestAction::Reply(Reply(Status::CommandError, json!(msg))),
        Ok(None) => RequestAction::Reply(echo(req)),
    };

    let mut client = connect(&path)?;
    client.write_all(br#"[[],"subscribe",["client_focus"],{},true]"#)?;
    let id = *server
        .accept_pending(now)?
        .first()
        .ok_or_else(|| io::Error::other("missing peer"))?;
    assert!(matches!(
        server.service_peer_with(id, now, &mut route),
        PeerOutcome::Interest(PeerInterest::Read)
    ));

    client.shutdown(Shutdown::Write)?;
    let PeerOutcome::Subscribe(stream, sub) = server.service_peer_with(id, now, &mut route) else {
        return Err(io::Error::other("expected subscribe handoff"));
    };
    assert_eq!(server.peer_count(), 0);
    assert!(server.peer_fd(id).is_none() && server.next_deadline().is_none());
    assert!(sub.events.contains(&EventKind::ClientFocus));
    assert!(hub.has_capacity());
    let sub_id = hub.add_subscriber(stream, sub.events)?;
    assert!(!hub.has_capacity());
    assert_eq!(hub.flush_subscriber(sub_id, 4096).0, SubscriberState::Idle);
    drop(hub);
    let mut ack = String::new();
    client.read_to_string(&mut ack)?;
    assert_eq!(ack, "{\"ok\":true,\"events\":[\"client_focus\"]}\n");

    let mut bad = connect(&path)?;
    bad.write_all(br#"[[],"subscribe",["nope"],{},true]"#)?;
    bad.shutdown(Shutdown::Write)?;
    let bad_id = *server
        .accept_pending(now)?
        .first()
        .ok_or_else(|| io::Error::other("missing bad peer"))?;
    assert!(matches!(
        server.service_peer_with(bad_id, now, &mut route),
        PeerOutcome::Interest(PeerInterest::Closed)
    ));
    let Reply(status, value) = read_reply(bad)?;
    assert_eq!(
        (status, value),
        (Status::CommandError, json!("unknown event: nope"))
    );
    Ok(())
}

#[test]
fn defers_and_completes_peer_and_handles_disconnect_and_close() -> io::Result<()> {
    // Keep the socket path short for macOS's 103-byte sun_path under long TMPDIRs.
    let tmp = TempDir::new()?;
    let path = tmp.qtile_dir().join("s");
    let config = ServerConfig {
        max_io_bytes_per_tick: 8,
        ..ServerConfig::default()
    };
    let mut server = IpcServer::bind(path.clone(), config)?;
    let now = Instant::now();
    let send_req = || -> io::Result<UnixStream> {
        let mut s = connect(&path)?;
        s.write_all(REQ.as_bytes())?;
        s.shutdown(Shutdown::Write)?;
        Ok(s)
    };
    let drain_to_wait = |srv: &mut IpcServer, id| {
        let deadline = Instant::now() + WAIT;
        let mut interest = PeerInterest::Read;
        while interest == PeerInterest::Read {
            assert!(Instant::now() < deadline, "peer did not reach Wait");
            interest = match srv.service_peer_with(id, now, &mut |_| RequestAction::Defer) {
                PeerOutcome::Interest(next) => next,
                PeerOutcome::Subscribe(_, _) => PeerInterest::Closed,
            };
        }
        interest
    };

    let slow = send_req()?;
    let fast = send_req()?;
    let accepted = server.accept_pending(now)?;
    let (Some(&p_slow), Some(&p_fast)) = (accepted.first(), accepted.get(1)) else {
        return Err(io::Error::other("expected two peers"));
    };
    // Completing a peer that is still reading is a no-op.
    let ok = Reply(Status::Success, json!(null));
    assert_eq!(server.complete_peer(p_slow, &ok, now), PeerInterest::Read);
    assert_eq!(drain_to_wait(&mut server, p_slow), PeerInterest::Wait);
    assert_eq!(server.peer_interest(p_slow), PeerInterest::Wait);
    assert_eq!(
        server.service_peer(p_slow, now, &mut echo),
        PeerInterest::Wait
    );

    // Another peer finishes normally while the deferred peer waits.
    drain_peer(&mut server, p_fast, now, &mut echo);
    let Reply(st, val) = read_reply(fast)?;
    assert_eq!((st, val), (Status::Success, json!({"cmd": "status"})));

    // Multi-tick deferred reply transitions Wait -> Write -> Closed.
    let err = Reply(Status::CommandError, json!("keys.toml: line 2: bad key"));
    assert_eq!(server.complete_peer(p_slow, &err, now), PeerInterest::Write);
    assert_eq!(server.complete_peer(p_slow, &ok, now), PeerInterest::Write);
    drain_peer(&mut server, p_slow, now, &mut echo);
    let Reply(st, val) = read_reply(slow)?;
    assert_eq!(
        (st, val),
        (Status::CommandError, json!("keys.toml: line 2: bad key"))
    );

    // Disconnected and explicitly closed deferred peers clean up without SIGPIPE.
    let gone = send_req()?;
    let closed = send_req()?;
    let accepted = server.accept_pending(now)?;
    let (Some(&p_gone), Some(&p_closed)) = (accepted.first(), accepted.get(1)) else {
        return Err(io::Error::other("expected two peers"));
    };
    assert_eq!(drain_to_wait(&mut server, p_gone), PeerInterest::Wait);
    assert_eq!(drain_to_wait(&mut server, p_closed), PeerInterest::Wait);
    drop(gone);
    assert_eq!(
        server.complete_peer(p_gone, &err, now),
        PeerInterest::Closed
    );
    assert!(server.close_peer(p_closed));
    assert!(!server.close_peer(p_closed));
    assert_eq!(
        server.complete_peer(p_closed, &ok, now),
        PeerInterest::Closed
    );
    assert_eq!(server.peer_count(), 0);
    drop(closed);
    Ok(())
}
