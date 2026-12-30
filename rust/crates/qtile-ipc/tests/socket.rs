use qtile_ipc::{Reply, Request, Status, call, read_request, send_reply};
use serde_json::json;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(2);
const MESSAGE: &str =
    r#"[[["layout",null],["window",1],["group","1"]],"info",[2],{"key":true},false]"#;

#[test]
fn request_and_reply_end_at_eof() -> io::Result<()> {
    let (client, server) = UnixStream::pair()?;
    let request: Request = serde_json::from_str(MESSAGE)?;
    std::thread::scope(|s| {
        let worker = s.spawn(|| -> io::Result<()> {
            let received = read_request(&server, WAIT)?;
            assert_eq!(serde_json::to_string(&received)?, MESSAGE);
            send_reply(
                &server,
                &Reply(Status::Success, json!({"client":"two"})),
                WAIT,
            )
        });
        let Reply(code, result) = call(&client, &request, WAIT)?;
        assert_eq!(code, Status::Success);
        assert_eq!(result, json!({"client":"two"}));
        worker
            .join()
            .map_err(|_| io::Error::other("server panicked"))?
    })
}

fn receive(bytes: &[u8]) -> io::Result<Request> {
    let (mut peer, server) = UnixStream::pair()?;
    std::thread::scope(|s| {
        let sender = s.spawn(move || -> io::Result<()> {
            peer.set_write_timeout(Some(WAIT))?;
            for chunk in bytes.chunks(4096) {
                peer.write_all(chunk)?;
            }
            peer.shutdown(Shutdown::Write)
        });
        let result = read_request(&server, WAIT);
        sender
            .join()
            .map_err(|_| io::Error::other("sender panicked"))??;
        result
    })
}

#[test]
fn split_frame_at_limit_and_invalid_frames() -> io::Result<()> {
    let mut frame = MESSAGE.as_bytes().to_vec();
    frame.resize(1 << 20, b' ');
    receive(&frame)?;
    frame.push(b' ');
    let nested = MESSAGE.replace("[2]", &format!("{}0{}", "[".repeat(130), "]".repeat(130)));
    for invalid in [
        frame.as_slice(),
        nested.as_bytes(),
        br#"[[],"x",[],null,true]"#,
        br#"[[],"x",[],{},true,0]"#,
        br#"[[["window",1.5]],"x",[],{},true]"#,
        b"[",
        b"{!}",
        b"\xff",
        b"\0\0\0\x01N",
        b"[[],\"x\",[],{}]",
        b"[[],\"x\",[],{},0]",
        b"[[],\"x\",[],{},true]null",
        b"[[[\"group\",false]],\"x\",[],{},true]",
    ] {
        assert!(receive(invalid).is_err());
    }
    Ok(())
}

#[test]
fn no_eof_times_out_and_invalid_replies_fail() -> io::Result<()> {
    let (mut peer, server) = UnixStream::pair()?;
    peer.write_all(MESSAGE.as_bytes())?;
    assert!(read_request(&server, Duration::from_millis(30)).is_err());
    for reply in ["[0]", "[3,null]", "[0,1,2]", "[0,\"partial"] {
        let (client, mut peer) = UnixStream::pair()?;
        peer.set_read_timeout(Some(WAIT))?;
        peer.write_all(reply.as_bytes())?;
        peer.shutdown(Shutdown::Write)?;
        assert!(call(&client, &serde_json::from_str(MESSAGE)?, WAIT).is_err());
        let mut sent = String::new();
        peer.read_to_string(&mut sent)?;
        assert_eq!(sent, MESSAGE);
    }
    Ok(())
}

#[test]
fn drain_a_buffered_reply_after_both_writers_close() -> io::Result<()> {
    let (client, mut server) = UnixStream::pair()?;
    server.write_all(br#"[0,"OK"]"#)?;
    server.shutdown(Shutdown::Write)?;
    let Reply(status, value) = call(&client, &serde_json::from_str(MESSAGE)?, WAIT)?;
    assert_eq!((status, value), (Status::Success, json!("OK")));
    assert_eq!(client.read_timeout()?, None);
    assert_eq!(client.write_timeout()?, None);
    Ok(())
}

#[test]
fn blocked_sender_times_out_without_changing_socket_options() -> io::Result<()> {
    let (writer, _reader) = UnixStream::pair()?;
    rustix::net::sockopt::set_socket_send_buffer_size(&writer, 4096)?;
    let reply = Reply(Status::Success, json!("a".repeat(512 * 1024)));
    let start = Instant::now();
    let result = send_reply(&writer, &reply, Duration::from_millis(150));
    let elapsed = start.elapsed();
    assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::TimedOut));
    assert!(elapsed < Duration::from_secs(1), "elapsed {elapsed:?}");
    assert_eq!(writer.write_timeout()?, None);
    assert!(!rustix::fs::fcntl_getfl(&writer)?.contains(rustix::fs::OFlags::NONBLOCK));

    writer.set_nonblocking(true)?;
    let result = send_reply(&writer, &reply, Duration::from_millis(50));
    assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::TimedOut));
    assert!(rustix::fs::fcntl_getfl(&writer)?.contains(rustix::fs::OFlags::NONBLOCK));
    Ok(())
}

#[test]
fn call_shares_one_deadline_between_send_and_receive() -> io::Result<()> {
    let (client, mut server) = UnixStream::pair()?;
    rustix::net::sockopt::set_socket_send_buffer_size(&client, 4096)?;
    rustix::net::sockopt::set_socket_recv_buffer_size(&server, 4096)?;
    let request = Request(
        vec![],
        "x".into(),
        vec![json!("a".repeat(512 * 1024))],
        Default::default(),
        true,
    );
    let timeout = Duration::from_millis(300);
    let delay = Duration::from_millis(180);
    std::thread::scope(|s| {
        let peer = s.spawn(move || -> io::Result<()> {
            std::thread::sleep(delay);
            let mut buf = Vec::new();
            server.read_to_end(&mut buf)?;
            std::thread::sleep(Duration::from_millis(250));
            Ok(())
        });
        let start = Instant::now();
        let result = call(&client, &request, timeout);
        let elapsed = start.elapsed();
        assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::TimedOut));
        assert!(elapsed < timeout + delay, "elapsed {elapsed:?}");
        peer.join().map_err(|_| io::Error::other("peer panicked"))?
    })
}
