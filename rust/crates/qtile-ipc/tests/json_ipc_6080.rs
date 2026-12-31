use qtile_ipc::client::{call_envelope, call_framed, subscribe_events};
use qtile_ipc::envelope::{
    REPL_UNSUPPORTED, RawEnvelope, ReplyContent, decode_command, decode_tuples, encode_tuple,
    parse_event_filter,
};
use qtile_ipc::events::{
    EventKind, EventMessage, SubscriberHub, SubscriberRead, SubscriberState, all_events,
};
use qtile_ipc::frame::{self, FrameRead, FrameReader, Framing};
use qtile_ipc::server::{IpcServer, PeerInterest, PeerOutcome, RequestAction, ServerConfig};
use qtile_ipc::{Reply, Request, Status, call};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::fs::{self, DirBuilder};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(2);
static NEXT: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> io::Result<Self> {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("qipc6080-{}-{id}", std::process::id()));
        DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(Self(dir))
    }

    fn sock(&self) -> PathBuf {
        self.0.join("qtilesocket.test")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn root_req(name: &str, args: Vec<Value>) -> Request {
    Request(vec![], name.into(), args, Map::new(), true)
}

fn echo(req: Request) -> Reply {
    Reply(Status::Success, json!({"cmd": req.1, "args": req.2}))
}

#[test]
fn detects_framing_concurrently_on_one_socket() -> io::Result<()> {
    let tmp = TempDir::new()?;
    let path = tmp.sock();
    let mut server = IpcServer::bind(path.clone(), ServerConfig::default())?;
    let now = Instant::now();

    assert_eq!(frame::detect_framing(0x00), Some(Framing::Framed));
    for b in *b"[{ \t\r\n" {
        assert_eq!(frame::detect_framing(b), Some(Framing::Legacy));
    }
    assert_eq!(frame::detect_framing(0x01), None);

    let legacy_stream = UnixStream::connect(&path)?;
    let framed_stream = UnixStream::connect(&path)?;
    let ids = server.accept_pending(now)?;
    assert_eq!(ids.len(), 2);

    std::thread::scope(|s| -> io::Result<()> {
        let legacy_job = s.spawn(move || call(&legacy_stream, &root_req("status", vec![]), WAIT));
        let framed_job = s.spawn(move || {
            let r1 = call_framed(&framed_stream, &root_req("status", vec![]), WAIT)?;
            let r2 = call_framed(&framed_stream, &root_req("windows", vec![]), WAIT)?;
            Ok::<_, io::Error>((r1, r2))
        });
        let end = Instant::now() + WAIT;
        while server.peer_count() > 0 && Instant::now() < end {
            for id in server.peer_ids() {
                server.service_peer(id, now, &mut echo);
            }
            if framed_job.is_finished() && server.peer_count() == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let legacy_reply = legacy_job
            .join()
            .map_err(|_| io::Error::other("legacy thread panicked"))??;
        let (f1, f2) = framed_job
            .join()
            .map_err(|_| io::Error::other("framed thread panicked"))??;
        assert_eq!(legacy_reply.0, Status::Success);
        assert_eq!(legacy_reply.1, json!({"cmd": "status", "args": []}));
        assert_eq!(
            (f1.0, f1.1),
            (Status::Success, json!({"cmd": "status", "args": []}))
        );
        assert_eq!(
            (f2.0, f2.1),
            (Status::Success, json!({"cmd": "windows", "args": []}))
        );
        Ok(())
    })
}

#[test]
fn rejects_oversized_and_empty_headers_before_allocating() -> io::Result<()> {
    let oversized = (frame::MAX_FRAME_BYTES as u32) + 1;
    let huge = 0x0100_0000_u32;
    for len in [0_u32, oversized, huge] {
        assert!(frame::decode_length(len.to_be_bytes()).is_err());
        let (client, mut peer) = UnixStream::pair()?;
        client.set_nonblocking(true)?;
        peer.write_all(&len.to_be_bytes())?;
        let mut reader = FrameReader::new();
        let mut budget = 64;
        assert!(matches!(
            reader.read_nonblocking(&client, &mut budget),
            FrameRead::Error(_)
        ));
    }

    let tmp = TempDir::new()?;
    let path = tmp.sock();
    let mut server = IpcServer::bind(path.clone(), ServerConfig::default())?;
    let now = Instant::now();
    for bad in [0_u32, oversized, huge] {
        let mut c = UnixStream::connect(&path)?;
        c.set_read_timeout(Some(WAIT))?;
        c.write_all(&bad.to_be_bytes())?;
        let id = *server
            .accept_pending(now)?
            .first()
            .ok_or_else(|| io::Error::other("missing peer"))?;
        let mut interest = server.service_peer(id, now, &mut echo);
        while matches!(interest, PeerInterest::Read | PeerInterest::Write) {
            interest = server.service_peer(id, now, &mut echo);
        }
        assert_eq!(interest, PeerInterest::Closed);
        if bad.to_be_bytes().first() == Some(&0x00) {
            let body = frame::read_frame(&c, Some(Instant::now() + WAIT))?
                .ok_or_else(|| io::Error::other("missing framed error"))?;
            let env = RawEnvelope::decode_frame(&body).map_err(io::Error::other)?;
            assert_eq!(env.message_type, "reply");
            assert_eq!(env.content.get("status"), Some(&json!(2)));
        } else {
            let mut raw = Vec::new();
            // Closing immediately after rejecting byte 0 leaves 3 unread bytes, so Linux may RST.
            match c.read_to_end(&mut raw) {
                Ok(_) => {
                    let Reply(status, _) = serde_json::from_slice(&raw)?;
                    assert_eq!(status, Status::Exception);
                }
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

#[test]
fn handles_split_header_and_body_across_nonblocking_reads() -> io::Result<()> {
    let (read_end, mut write_end) = UnixStream::pair()?;
    read_end.set_nonblocking(true)?;
    let env = RawEnvelope::command(&root_req("status", vec![json!("hi")]))?;
    let wire = env.encode_frame()?;
    let mut reader = FrameReader::new();
    let (head, tail) = wire.split_at(wire.len().saturating_sub(1));
    for byte in head {
        write_end.write_all(std::slice::from_ref(byte))?;
        let mut budget = 1;
        assert!(matches!(
            reader.read_nonblocking(&read_end, &mut budget),
            FrameRead::Pending
        ));
    }
    write_end.write_all(tail)?;
    let mut budget = 16;
    let FrameRead::Complete(decoded) = reader.read_nonblocking(&read_end, &mut budget) else {
        return Err(io::Error::other("expected complete frame"));
    };
    let parsed = RawEnvelope::decode_frame(&decoded).map_err(io::Error::other)?;
    assert_eq!(parsed.message_type, "command");
    let req = decode_command(parsed.content).map_err(io::Error::other)?;
    assert_eq!((req.1.as_str(), req.2), ("status", vec![json!("hi")]));
    Ok(())
}

#[test]
fn round_trips_tuple_encoding_and_rejects_deep_nesting() -> io::Result<()> {
    let nested = encode_tuple(vec![json!("a"), encode_tuple(vec![json!(1), json!(true)])]);
    assert_eq!(nested, json!({"$tuple": ["a", {"$tuple": [1, true]}]}));
    let decoded = decode_tuples(nested).map_err(io::Error::other)?;
    assert_eq!(decoded, json!(["a", [1, true]]));

    let cmd = json!({"$tuple": [[], "togroup", {"$tuple": ["b"]}, {}, true]});
    let req = decode_command(cmd).map_err(io::Error::other)?;
    assert_eq!((req.1.as_str(), req.2), ("togroup", vec![json!("b")]));

    let mut deep = json!(0);
    for _ in 0..130 {
        deep = encode_tuple(vec![deep]);
    }
    assert!(decode_tuples(deep).is_err());

    // Non-array "$tuple" values and multi-key objects containing "$tuple" must be preserved.
    for preserved in [
        json!({"$tuple": "literal"}),
        json!({"$tuple": 1}),
        json!({"$tuple": {"a": 1}}),
        json!({"$tuple": [1, 2], "extra": "x"}),
    ] {
        assert_eq!(
            decode_tuples(preserved.clone()).map_err(io::Error::other)?,
            preserved
        );
    }
    Ok(())
}

#[test]
fn handles_events_subscribe_notify_unsubscribe_and_all_filter() -> io::Result<()> {
    assert_eq!(parse_event_filter(&json!(null)), Ok(all_events()));
    assert_eq!(parse_event_filter(&json!([])), Ok(all_events()));
    assert_eq!(
        parse_event_filter(&json!({"events": null})),
        Ok(all_events())
    );
    assert_eq!(parse_event_filter(&json!({"events": []})), Ok(all_events()));
    assert!(parse_event_filter(&json!({"events": ["nope"]})).is_err());
    assert!(parse_event_filter(&json!({"extra": []})).is_err());

    let tmp = TempDir::new()?;
    let path = tmp.sock();
    let mut server = IpcServer::bind(path.clone(), ServerConfig::default())?;
    let mut hub = SubscriberHub::new();
    let now = Instant::now();

    let c = UnixStream::connect(&path)?;
    let id = *server
        .accept_pending(now)?
        .first()
        .ok_or_else(|| io::Error::other("missing peer"))?;
    let env = RawEnvelope {
        message_type: "events_subscribe".into(),
        content: Value::Null,
    };
    let wire = env.encode_frame()?;
    std::thread::scope(|s| -> io::Result<()> {
        let mut c = c;
        c.set_read_timeout(Some(WAIT))?;
        let job = s.spawn(move || -> io::Result<()> {
            c.write_all(&wire)?;
            let ack = frame::read_frame(&c, Some(Instant::now() + WAIT))?
                .ok_or_else(|| io::Error::other("missing ack"))?;
            let ack_env = RawEnvelope::decode_frame(&ack).map_err(io::Error::other)?;
            assert_eq!(ack_env.message_type, "reply");
            let rc: ReplyContent = serde_json::from_value(ack_env.content)?;
            assert_eq!(rc.status, Status::Success);
            assert_eq!(rc.data.as_array().map(Vec::len), Some(EventKind::ALL.len()));

            let ev = frame::read_frame(&c, Some(Instant::now() + WAIT))?
                .ok_or_else(|| io::Error::other("missing notify"))?;
            let ev_env = RawEnvelope::decode_frame(&ev).map_err(io::Error::other)?;
            assert_eq!(ev_env.message_type, "events_notify");
            assert_eq!(
                ev_env.content.get("event_name"),
                Some(&json!("layout_change"))
            );
            assert_eq!(ev_env.content.get("args"), Some(&json!([])));
            assert_eq!(ev_env.content.pointer("/kwargs/group"), Some(&json!("a")));

            // Send unsubscribe followed immediately by SHUT_WR to verify reply flushes first.
            let unsub = RawEnvelope::events_unsubscribe(&[]).encode_frame()?;
            c.write_all(&unsub)?;
            c.shutdown(Shutdown::Write)?;
            let reply = frame::read_frame(&c, Some(Instant::now() + WAIT))?
                .ok_or_else(|| io::Error::other("missing unsubscribe reply"))?;
            let r_env = RawEnvelope::decode_frame(&reply).map_err(io::Error::other)?;
            let rc: ReplyContent = serde_json::from_value(r_env.content)?;
            assert_eq!((rc.status, rc.data), (Status::Success, json!([])));
            assert_eq!(frame::read_frame(&c, Some(Instant::now() + WAIT))?, None);
            Ok(())
        });

        let end = Instant::now() + WAIT;
        let sub_id = loop {
            assert!(Instant::now() < end, "subscribe handoff timed out");
            match server.service_peer_with(id, now, &mut |req| RequestAction::Reply(echo(req))) {
                PeerOutcome::Subscribe(stream, req) => {
                    assert!(req.is_framed());
                    break hub.add_framed_subscriber(stream, req.events)?;
                }
                PeerOutcome::Interest(_) => std::thread::sleep(Duration::from_millis(1)),
            }
        };
        assert_eq!(hub.flush_subscriber(sub_id, 4096).0, SubscriberState::Idle);
        hub.publish(
            EventKind::LayoutChange,
            None,
            Some("a".into()),
            Some("columns".into()),
        );
        assert_eq!(hub.flush_subscriber(sub_id, 4096).0, SubscriberState::Idle);
        let unsub_bytes = loop {
            assert!(Instant::now() < end, "unsubscribe read timed out");
            let mut budget = 4096;
            match hub.read_subscriber(sub_id, &mut budget) {
                SubscriberRead::Frame(bytes) => break bytes,
                SubscriberRead::Pending => std::thread::sleep(Duration::from_millis(1)),
                other => return Err(io::Error::other(format!("unexpected read: {other:?}"))),
            }
        };
        let u_env = RawEnvelope::decode_frame(&unsub_bytes).map_err(io::Error::other)?;
        let filter = parse_event_filter(&u_env.content).map_err(io::Error::other)?;
        let remaining = hub
            .update_subscription(sub_id, &filter, false)
            .ok_or_else(|| io::Error::other("missing sub"))?;
        assert!(remaining.is_empty());
        assert!(hub.enqueue_framed_reply(sub_id, &Reply(Status::Success, json!([]))));
        assert_eq!(hub.flush_subscriber(sub_id, 4096).0, SubscriberState::Idle);
        // After unsubscribe, publishing produces no further event frames.
        hub.publish(EventKind::ClientFocus, Some(1), None, None);
        assert!(!hub.wants_write(sub_id));
        hub.remove_subscriber(sub_id);
        job.join()
            .map_err(|_| io::Error::other("client panicked"))?
    })
}

#[test]
fn rejects_repl_and_locked_commands_with_status_1() -> io::Result<()> {
    let tmp = TempDir::new()?;
    let path = tmp.sock();
    let mut server = IpcServer::bind(path.clone(), ServerConfig::default())?;
    let now = Instant::now();
    let client = UnixStream::connect(&path)?;
    let id = *server
        .accept_pending(now)?
        .first()
        .ok_or_else(|| io::Error::other("missing peer"))?;

    std::thread::scope(|s| -> io::Result<()> {
        let job = s.spawn(move || -> io::Result<()> {
            for mt in ["repl_start", "repl_request", "repl_stop"] {
                let env = RawEnvelope {
                    message_type: mt.into(),
                    content: json!({"code": "1+1"}),
                };
                let reply = call_envelope(&client, &env, WAIT)?;
                let rc: ReplyContent = serde_json::from_value(reply.content)?;
                assert_eq!(rc.status, Status::CommandError, "{mt}");
                assert_eq!(rc.data, json!(REPL_UNSUPPORTED), "{mt}");
            }
            let locked = call_framed(&client, &root_req("status", vec![]), WAIT)?;
            assert_eq!(locked.0, Status::CommandError);
            assert!(
                locked
                    .1
                    .as_str()
                    .is_some_and(|m| m.contains("session is locked"))
            );
            Ok(())
        });
        let end = Instant::now() + WAIT;
        while !job.is_finished() {
            assert!(Instant::now() < end);
            server.service_peer(id, now, &mut |req| {
                Reply(
                    Status::CommandError,
                    json!(format!(
                        "{} cannot be called when session is locked.",
                        req.1
                    )),
                )
            });
            std::thread::sleep(Duration::from_millis(1));
        }
        job.join()
            .map_err(|_| io::Error::other("client panicked"))?
    })
}

#[test]
fn drops_slow_framed_subscriber_without_blocking_healthy_ones() -> io::Result<()> {
    let (slow_c, slow_s) = UnixStream::pair()?;
    let (fast_framed_c, fast_framed_s) = UnixStream::pair()?;
    let (fast_legacy_c, fast_legacy_s) = UnixStream::pair()?;
    rustix::net::sockopt::set_socket_send_buffer_size(&slow_s, 4096)?;
    rustix::net::sockopt::set_socket_recv_buffer_size(&slow_c, 4096)?;
    fast_framed_c.set_read_timeout(Some(WAIT))?;
    fast_legacy_c.set_read_timeout(Some(WAIT))?;

    let mut hub = SubscriberHub::with_limits(8, 2048, 8);
    let set = BTreeSet::from([EventKind::LayoutChange]);
    let slow_id = hub.add_framed_subscriber(slow_s, set.clone())?;
    let fast_f_id = hub.add_framed_subscriber(fast_framed_s, set.clone())?;
    let fast_l_id = hub.add_subscriber(fast_legacy_s, set)?;

    let framed_reader = std::thread::spawn(move || -> io::Result<Vec<u64>> {
        let _ack = frame::read_frame(&fast_framed_c, Some(Instant::now() + WAIT))?;
        let mut seqs = Vec::new();
        while let Some(bytes) = frame::read_frame(&fast_framed_c, Some(Instant::now() + WAIT))? {
            let env = RawEnvelope::decode_frame(&bytes).map_err(io::Error::other)?;
            if let Some(seq) = env.content.pointer("/kwargs/seq").and_then(Value::as_u64) {
                seqs.push(seq);
            }
        }
        Ok(seqs)
    });
    let legacy_reader = std::thread::spawn(move || -> io::Result<Vec<u64>> {
        let mut text = String::new();
        let mut c = fast_legacy_c;
        c.read_to_string(&mut text)?;
        text.lines()
            .skip(1)
            .map(|l| serde_json::from_str::<EventMessage>(l).map(|m| m.seq))
            .collect::<serde_json::Result<_>>()
            .map_err(Into::into)
    });

    let total = 150_u64;
    let mut slow_dropped = false;
    for i in 0..total {
        let dropped = hub.publish(
            EventKind::LayoutChange,
            None,
            Some(format!("{i:04}-{}", "g".repeat(180))),
            Some("columns".into()),
        );
        assert!(!dropped.contains(&fast_f_id) && !dropped.contains(&fast_l_id));
        if dropped.contains(&slow_id) {
            slow_dropped = true;
        } else if !slow_dropped {
            let _ = hub.flush_subscriber(slow_id, 64 * 1024);
        }
        for healthy in [fast_f_id, fast_l_id] {
            let start = Instant::now();
            while hub.flush_subscriber(healthy, 64 * 1024).0 == SubscriberState::Writable {
                assert!(start.elapsed() < WAIT, "healthy subscriber stalled");
                std::thread::yield_now();
            }
        }
    }
    assert!(slow_dropped, "slow framed subscriber must drop");
    drop(hub);
    drop(slow_c);
    let want: Vec<u64> = (1..=total).collect();
    assert_eq!(
        framed_reader
            .join()
            .map_err(|_| io::Error::other("framed reader panicked"))??,
        want
    );
    assert_eq!(
        legacy_reader
            .join()
            .map_err(|_| io::Error::other("legacy reader panicked"))??,
        want
    );
    let (sub_c, mut sub_s) = UnixStream::pair()?;
    let ack =
        RawEnvelope::reply(&Reply(Status::Success, json!(["client_focus"])))?.encode_frame()?;
    let unsub_ack = RawEnvelope::reply(&Reply(Status::Success, json!([])))?.encode_frame()?;
    let unsub_ref = unsub_ack.as_slice();
    std::thread::scope(|s| -> io::Result<()> {
        let srv = s.spawn(move || -> io::Result<()> {
            let _ = frame::read_frame(&sub_s, Some(Instant::now() + WAIT))?;
            sub_s.write_all(&ack)?;
            let _ = frame::read_frame(&sub_s, Some(Instant::now() + WAIT))?;
            sub_s.write_all(unsub_ref)
        });
        let mut sub = subscribe_events(sub_c, &[EventKind::ClientFocus], WAIT)?;
        assert_eq!(sub.events(), &[EventKind::ClientFocus]);
        let r = sub.unsubscribe(&[], WAIT)?;
        assert_eq!((r.status, r.data), (Status::Success, json!([])));
        assert!(sub.events().is_empty());
        srv.join()
            .map_err(|_| io::Error::other("subscribe mock panicked"))?
    })?;

    // subscribe_events receiving [] must yield an empty list, not all events.
    let (empty_c, mut empty_s) = UnixStream::pair()?;
    std::thread::scope(|s| -> io::Result<()> {
        let srv = s.spawn(move || -> io::Result<()> {
            let _ = frame::read_frame(&empty_s, Some(Instant::now() + WAIT))?;
            empty_s.write_all(unsub_ref)
        });
        let sub = subscribe_events(empty_c, &[], WAIT)?;
        assert!(sub.events().is_empty());
        srv.join()
            .map_err(|_| io::Error::other("empty subscribe mock panicked"))?
    })?;
    Ok(())
}

#[test]
fn framed_replies_allow_up_to_limit_and_fallback_over_limit() -> io::Result<()> {
    let (client, server) = UnixStream::pair()?;
    client.set_read_timeout(Some(WAIT))?;
    let mut hub = SubscriberHub::with_limits(4, 64 * 1024, 8);
    let id = hub.add_framed_subscriber(server, all_events())?;
    assert_eq!(hub.flush_subscriber(id, 4096).0, SubscriberState::Idle);
    let _ack = frame::read_frame(&client, Some(Instant::now() + WAIT))?;

    let drain_all = |hub: &mut SubscriberHub| -> io::Result<()> {
        let end = Instant::now() + WAIT;
        while hub.flush_subscriber(id, 64 * 1024).0 == SubscriberState::Writable {
            assert!(Instant::now() < end, "reply flush timed out");
            std::thread::yield_now();
        }
        Ok(())
    };

    // Valid 128 KiB reply (> 64 KiB event queue limit) must succeed without dropping.
    let big_ok = "k".repeat(128 * 1024);
    let reader = std::thread::spawn(move || -> io::Result<(Vec<u8>, Vec<u8>)> {
        let r1 = frame::read_frame(&client, Some(Instant::now() + WAIT))?
            .ok_or_else(|| io::Error::other("missing 128 KiB reply"))?;
        let r2 = frame::read_frame(&client, Some(Instant::now() + WAIT))?
            .ok_or_else(|| io::Error::other("missing fallback error reply"))?;
        Ok((r1, r2))
    });
    assert!(hub.enqueue_framed_reply(id, &Reply(Status::Success, json!(big_ok))));
    drain_all(&mut hub)?;

    // Oversized > 1 MiB reply must emit a bounded error frame and keep subscriber alive.
    assert!(hub.enqueue_framed_reply(
        id,
        &Reply(Status::Success, json!("x".repeat((1 << 20) + 16)))
    ));
    assert_eq!(hub.subscriber_count(), 1);
    drain_all(&mut hub)?;

    let (r1, r2) = reader
        .join()
        .map_err(|_| io::Error::other("reader panicked"))??;
    let e1 = RawEnvelope::decode_frame(&r1).map_err(io::Error::other)?;
    assert_eq!(e1.content.get("status"), Some(&json!(0)));
    assert_eq!(
        e1.content.get("data").and_then(Value::as_str).map(str::len),
        Some(128 * 1024)
    );
    let e2 = RawEnvelope::decode_frame(&r2).map_err(io::Error::other)?;
    assert_eq!(e2.content.get("status"), Some(&json!(2)));

    // Multiple huge replies queued without draining drop once reply buffer exceeds 1 MiB + 4.
    let huge = "m".repeat(700 * 1024);
    assert!(hub.enqueue_framed_reply(id, &Reply(Status::Success, json!(huge))));
    assert!(!hub.enqueue_framed_reply(id, &Reply(Status::Success, json!(huge))));
    assert_eq!(hub.subscriber_count(), 0);
    Ok(())
}
