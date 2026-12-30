use qtile_ipc::events::{
    EventKind, EventMessage, SubscribeRequest, SubscriberHub, SubscriberState, parse_event_kind,
    subscribe_stream,
};
use qtile_ipc::{Reply, Request, Status, read_request, send_reply};
use serde_json::{Map, json};
use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(2);

#[test]
fn rejects_unknown_empty_and_invalid_subscriptions() -> io::Result<()> {
    assert!(parse_event_kind("unknown_event").is_err());
    assert!(parse_event_kind("").is_err());
    let kwargs = Map::from_iter([("extra".into(), json!(true))]);
    for req in [
        Request(vec![], "subscribe".into(), vec![], Map::new(), true),
        Request(
            vec![],
            "subscribe".into(),
            vec![json!("x")],
            Map::new(),
            true,
        ),
        Request(vec![], "subscribe".into(), vec![json!(1)], Map::new(), true),
        Request(
            vec![],
            "subscribe".into(),
            vec![json!("client_managed")],
            kwargs,
            true,
        ),
    ] {
        assert!(SubscribeRequest::from_request(&req).is_err());
    }
    let non_root = Request(
        vec![("group".into(), None)],
        "subscribe".into(),
        vec![json!("client_managed")],
        Map::new(),
        true,
    );
    assert_eq!(SubscribeRequest::from_request(&non_root), Ok(None));
    let dedup = Request(
        vec![],
        "subscribe".into(),
        vec![json!("client_focus"), json!("client_focus")],
        Map::new(),
        true,
    );
    let parsed = SubscribeRequest::from_request(&dedup)
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other("missing subscribe request"))?;
    assert_eq!(parsed.events, BTreeSet::from([EventKind::ClientFocus]));
    let (client, _server) = UnixStream::pair()?;
    assert!(subscribe_stream(client, &[], WAIT).is_err());

    let (client, server) = UnixStream::pair()?;
    std::thread::scope(|s| {
        let srv = s.spawn(move || -> io::Result<()> {
            let _ = read_request(&server, WAIT)?;
            send_reply(&server, &Reply(Status::CommandError, json!("bad")), WAIT)
        });
        let err = subscribe_stream(client, &[EventKind::ClientManaged], WAIT)
            .err()
            .ok_or_else(|| io::Error::other("expected error reply"))?;
        assert!(err.to_string().contains("CommandError"), "{err}");
        srv.join()
            .map_err(|_| io::Error::other("server panicked"))?
    })
}

#[test]
fn delivers_ordered_events_and_handles_clean_disconnect() -> io::Result<()> {
    let (client, server) = UnixStream::pair()?;
    let mut hub = SubscriberHub::new();
    std::thread::scope(|s| {
        let srv = s.spawn(move || -> io::Result<()> {
            let req = read_request(&server, WAIT)?;
            let parsed = SubscribeRequest::from_request(&req)
                .map_err(io::Error::other)?
                .ok_or_else(|| io::Error::other("expected subscribe"))?;
            let id = hub.add_subscriber(server, parsed.events)?;
            assert_eq!(hub.subscriber_count(), 1);
            assert!(hub.subscriber_fd(id).is_some());
            assert_eq!(hub.subscriber_ids(), vec![id]);
            assert!(hub.wants_write(id));
            assert!(
                hub.publish(EventKind::ClientManaged, Some(10), Some("1".into()), None)
                    .is_empty()
            );
            assert!(
                hub.publish(EventKind::ClientFocus, Some(10), None, None)
                    .is_empty()
            );
            assert!(
                hub.publish(
                    EventKind::LayoutChange,
                    None,
                    Some("1".into()),
                    Some("max".into())
                )
                .is_empty()
            );
            assert!(
                hub.publish(EventKind::ClientKilled, Some(10), None, None)
                    .is_empty()
            );
            let (state, sent) = hub.flush_subscriber(id, 64 * 1024);
            assert_eq!(state, SubscriberState::Idle);
            assert!(sent > 0);
            assert!(!hub.wants_write(id));
            assert!(hub.remove_subscriber(id));
            Ok(())
        });

        let mut sub = subscribe_stream(
            client,
            &[
                EventKind::ClientManaged,
                EventKind::ClientFocus,
                EventKind::ClientKilled,
                EventKind::LayoutChange,
            ],
            WAIT,
        )?;
        let received: Vec<EventMessage> = sub.by_ref().collect::<io::Result<_>>()?;
        assert_eq!(
            received,
            vec![
                EventMessage {
                    seq: 1,
                    event: EventKind::ClientManaged,
                    window_id: Some(10),
                    group: Some("1".into()),
                    layout: None
                },
                EventMessage {
                    seq: 2,
                    event: EventKind::ClientFocus,
                    window_id: Some(10),
                    group: None,
                    layout: None
                },
                EventMessage {
                    seq: 3,
                    event: EventKind::LayoutChange,
                    window_id: None,
                    group: Some("1".into()),
                    layout: Some("max".into())
                },
                EventMessage {
                    seq: 4,
                    event: EventKind::ClientKilled,
                    window_id: Some(10),
                    group: None,
                    layout: None
                },
            ]
        );
        assert_eq!(sub.next_event()?, None);
        srv.join()
            .map_err(|_| io::Error::other("server panicked"))?
    })
}

#[test]
fn handles_fragmented_reads_and_rejects_bad_lines() -> io::Result<()> {
    let (client, mut server) = UnixStream::pair()?;
    let payload = "{\"ok\":true,\"events\":[\"layout_change\"]}\n{\"seq\":1,\"event\":\"layout_change\",\"group\":\"café\"}\n";
    std::thread::scope(|s| {
        let sender = s.spawn(move || -> io::Result<()> {
            let mut req_buf = Vec::new();
            server.read_to_end(&mut req_buf)?;
            for byte in payload.as_bytes() {
                server.write_all(std::slice::from_ref(byte))?;
            }
            server.shutdown(Shutdown::Write)
        });
        let mut sub = subscribe_stream(client, &[EventKind::LayoutChange], WAIT)?;
        assert_eq!(sub.next_event()?.and_then(|m| m.group), Some("café".into()));
        assert_eq!(sub.next_event()?, None);
        sender
            .join()
            .map_err(|_| io::Error::other("sender panicked"))?
    })?;

    let oversized = format!("{}\n", "a".repeat((1 << 20) + 1));
    for bad in [b"\xff\n".as_slice(), b"{bad\n", oversized.as_bytes()] {
        let (client, mut server) = UnixStream::pair()?;
        std::thread::scope(|s| {
            let sender = s.spawn(move || -> io::Result<()> {
                let mut req_buf = Vec::new();
                server.read_to_end(&mut req_buf)?;
                server.write_all(b"{\"ok\":true,\"events\":[\"client_focus\"]}\n")?;
                let _ = server.write_all(bad);
                let _ = server.shutdown(Shutdown::Write);
                Ok(())
            });
            let mut sub = subscribe_stream(client, &[EventKind::ClientFocus], WAIT)?;
            assert!(sub.next_event().is_err());
            drop(sub);
            sender
                .join()
                .map_err(|_| io::Error::other("sender panicked"))?
        })?;
    }
    Ok(())
}

#[test]
fn drops_slow_subscriber_without_blocking_healthy_subscriber() -> io::Result<()> {
    let (slow_client, slow_server) = UnixStream::pair()?;
    let (fast_client, fast_server) = UnixStream::pair()?;
    fast_client.set_read_timeout(Some(WAIT))?;
    rustix::net::sockopt::set_socket_send_buffer_size(&slow_server, 4096)?;
    rustix::net::sockopt::set_socket_recv_buffer_size(&slow_client, 4096)?;

    let mut hub = SubscriberHub::with_limits(8, 2048, 8);
    let all = BTreeSet::from([EventKind::ClientFocus]);
    let slow_id = hub.add_subscriber(slow_server, all.clone())?;
    let fast_id = hub.add_subscriber(fast_server, all)?;
    let total = 200_u64;

    let reader = std::thread::spawn(move || -> io::Result<Vec<u64>> {
        let mut buf = Vec::new();
        let mut fast_client = fast_client;
        fast_client.read_to_end(&mut buf)?;
        let text =
            std::str::from_utf8(&buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        text.lines()
            .skip(1)
            .map(|line| serde_json::from_str::<EventMessage>(line).map(|m| m.seq))
            .collect::<serde_json::Result<Vec<_>>>()
            .map_err(Into::into)
    });

    let mut slow_dropped = false;
    let start = Instant::now();
    for i in 0..total {
        let group = format!("{i:04}-{}", "g".repeat(180));
        let dropped = hub.publish(EventKind::ClientFocus, Some(i), Some(group), None);
        assert!(!dropped.contains(&fast_id));
        if dropped.contains(&slow_id) {
            slow_dropped = true;
        } else if !slow_dropped {
            assert_ne!(
                hub.flush_subscriber(slow_id, 64 * 1024).0,
                SubscriberState::Dropped
            );
        }
        loop {
            match hub.flush_subscriber(fast_id, 64 * 1024).0 {
                SubscriberState::Idle => break,
                SubscriberState::Writable => {
                    assert!(start.elapsed() < WAIT, "healthy flush stalled");
                    std::thread::yield_now();
                }
                SubscriberState::Dropped => {
                    return Err(io::Error::other("healthy subscriber dropped"));
                }
            }
        }
    }
    assert!(slow_dropped, "slow subscriber must drop on queue overflow");
    assert_eq!(hub.subscriber_count(), 1);
    assert!(hub.subscriber_fd(slow_id).is_none());
    assert_eq!(
        hub.flush_subscriber(slow_id, 1024),
        (SubscriberState::Dropped, 0)
    );
    drop(hub);
    drop(slow_client);

    let seqs = reader
        .join()
        .map_err(|_| io::Error::other("reader panicked"))??;
    assert_eq!(seqs, (1..=total).collect::<Vec<_>>());
    Ok(())
}

#[test]
fn drops_matching_subscribers_on_oversized_event() -> io::Result<()> {
    let (mut matched_client, matched_server) = UnixStream::pair()?;
    let (mut other_client, other_server) = UnixStream::pair()?;
    matched_client.set_read_timeout(Some(WAIT))?;
    other_client.set_read_timeout(Some(WAIT))?;
    // Set queue limit above 1 MiB so the drop comes from encode_line, not over_bytes.
    let mut hub = SubscriberHub::with_limits(4, 2 << 20, 8);
    let matched = hub.add_subscriber(matched_server, BTreeSet::from([EventKind::LayoutChange]))?;
    let other = hub.add_subscriber(other_server, BTreeSet::from([EventKind::ClientFocus]))?;
    assert_eq!(hub.flush_subscriber(matched, 4096).0, SubscriberState::Idle);
    assert_eq!(hub.flush_subscriber(other, 4096).0, SubscriberState::Idle);

    // 600 KiB of quotes JSON-escapes past the 1 MiB event line limit.
    let huge = "\"".repeat(600 * 1024);
    assert_eq!(
        hub.publish(
            EventKind::LayoutChange,
            None,
            Some(huge),
            Some("max".into())
        ),
        vec![matched]
    );
    assert!(hub.subscriber_fd(matched).is_none());
    assert_eq!(hub.subscriber_ids(), vec![other]);
    let mut matched_out = String::new();
    matched_client.read_to_string(&mut matched_out)?;
    assert_eq!(
        matched_out,
        "{\"ok\":true,\"events\":[\"layout_change\"]}\n"
    );

    assert!(
        hub.publish(EventKind::ClientFocus, Some(7), None, None)
            .is_empty()
    );
    assert_eq!(hub.flush_subscriber(other, 4096).0, SubscriberState::Idle);
    drop(hub);
    let mut other_out = String::new();
    other_client.read_to_string(&mut other_out)?;
    let line = other_out
        .lines()
        .nth(1)
        .ok_or_else(|| io::Error::other("missing focus event"))?;
    let msg: EventMessage = serde_json::from_str(line)?;
    assert_eq!((msg.seq, msg.window_id), (2, Some(7)));
    Ok(())
}

#[test]
fn rejects_mismatched_subscribe_ack() -> io::Result<()> {
    let wanted = [
        EventKind::ClientFocus,
        EventKind::ClientManaged,
        EventKind::ClientFocus,
    ];
    for ack in [
        "{\"ok\":true,\"events\":[]}\n",
        "{\"ok\":true,\"events\":[\"client_managed\"]}\n",
        "{\"ok\":true,\"events\":[\"client_managed\",\"client_killed\"]}\n",
        "{\"ok\":true,\"events\":[\"client_managed\",\"client_focus\",\"client_killed\"]}\n",
        "{\"ok\":true,\"events\":[\"client_managed\",\"client_managed\",\"client_focus\"]}\n",
    ] {
        let (client, mut server) = UnixStream::pair()?;
        server.write_all(ack.as_bytes())?;
        // Keep server open so a mismatch fails at once instead of waiting for EOF.
        let err = subscribe_stream(client, &wanted, WAIT)
            .err()
            .ok_or_else(|| io::Error::other(format!("accepted mismatched ack: {ack}")))?;
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{ack}: {err}");
        assert!(err.to_string().contains("does not match"), "{ack}: {err}");
        drop(server);
    }

    let (client, mut server) = UnixStream::pair()?;
    server.write_all(b"{\"ok\":true,\"events\":[\"client_focus\",\"client_managed\"]}\n")?;
    let sub = subscribe_stream(client, &wanted, WAIT)?;
    assert_eq!(
        sub.events(),
        &[EventKind::ClientFocus, EventKind::ClientManaged]
    );
    Ok(())
}
