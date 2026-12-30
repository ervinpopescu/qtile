//! Client helpers for upstream length-prefixed JSON IPC envelopes.

use crate::{
    Reply, Request, Status,
    envelope::{EventNotify, RawEnvelope, ReplyContent, parse_event_list},
    events::EventKind,
    frame, wire,
};
use std::io;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

fn invalid_data(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn read_envelope(
    stream: &UnixStream,
    deadline: Option<Instant>,
) -> io::Result<Option<RawEnvelope>> {
    let Some(bytes) = frame::read_frame(stream, deadline)? else {
        return Ok(None);
    };
    RawEnvelope::decode_frame(&bytes)
        .map(Some)
        .map_err(|msg| invalid_data(&msg))
}

fn parse_reply(env: RawEnvelope) -> io::Result<ReplyContent> {
    if env.message_type != "reply" {
        return Err(invalid_data("expected IPC reply envelope"));
    }
    serde_json::from_value(env.content).map_err(|_| invalid_data("invalid IPC reply content"))
}

/// Send one framed envelope and read one framed reply envelope.
pub fn call_envelope(
    peer: &UnixStream,
    envelope: &RawEnvelope,
    timeout: Duration,
) -> io::Result<RawEnvelope> {
    let end = wire::deadline(timeout)?;
    let payload = serde_json::to_vec(envelope)?;
    frame::write_frame(peer, &payload, end)?;
    read_envelope(peer, Some(end))?
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "closed before IPC reply"))
}

/// Send one framed command request and return its decoded reply.
pub fn call_framed(peer: &UnixStream, request: &Request, timeout: Duration) -> io::Result<Reply> {
    let env = RawEnvelope::command(request)?;
    let reply = parse_reply(call_envelope(peer, &env, timeout)?)?;
    Ok(Reply(reply.status, reply.data))
}

/// Persistent length-prefixed event subscription supporting `events_unsubscribe`.
pub struct FramedEventSubscription {
    stream: UnixStream,
    events: Vec<EventKind>,
}

impl FramedEventSubscription {
    pub fn events(&self) -> &[EventKind] {
        &self.events
    }

    pub fn next_event(&mut self) -> io::Result<Option<EventNotify>> {
        let Some(env) = read_envelope(&self.stream, None)? else {
            return Ok(None);
        };
        if env.message_type != "events_notify" {
            return Err(invalid_data("expected events_notify envelope"));
        }
        serde_json::from_value(env.content)
            .map(Some)
            .map_err(|_| invalid_data("invalid events_notify content"))
    }

    /// Send `events_unsubscribe` on the open stream and wait for its `reply`.
    pub fn unsubscribe(
        &mut self,
        events: &[EventKind],
        timeout: Duration,
    ) -> io::Result<ReplyContent> {
        let end = wire::deadline(timeout)?;
        let payload = serde_json::to_vec(&RawEnvelope::events_unsubscribe(events))?;
        frame::write_frame(&self.stream, &payload, end)?;
        loop {
            let env = read_envelope(&self.stream, Some(end))?.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "closed before unsubscribe reply",
                )
            })?;
            if env.message_type == "reply" {
                let reply = parse_reply(env)?;
                if reply.status == Status::Success
                    && let Ok(remaining) = parse_event_list(&reply.data)
                {
                    self.events = remaining;
                }
                return Ok(reply);
            }
            if env.message_type != "events_notify" {
                return Err(invalid_data("unexpected envelope during unsubscribe"));
            }
        }
    }
}

impl Iterator for FramedEventSubscription {
    type Item = io::Result<EventNotify>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_event().transpose()
    }
}

/// Subscribe to live hook events via the framed protocol; empty slice subscribes to all hooks.
pub fn subscribe_events(
    stream: UnixStream,
    events: &[EventKind],
    timeout: Duration,
) -> io::Result<FramedEventSubscription> {
    let reply = parse_reply(call_envelope(
        &stream,
        &RawEnvelope::events_subscribe(events),
        timeout,
    )?)?;
    if reply.status != Status::Success {
        return Err(io::Error::other(format!(
            "events_subscribe failed ({:?}): {}",
            reply.status, reply.data
        )));
    }
    let active = parse_event_list(&reply.data).map_err(|msg| invalid_data(&msg))?;
    Ok(FramedEventSubscription {
        stream,
        events: active,
    })
}
