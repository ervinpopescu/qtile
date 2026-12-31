use crate::envelope::{EventNotify, RawEnvelope, encode_framed_reply};
use crate::frame::{FrameRead, FrameReader, MAX_FRAME_BYTES};
use crate::{Reply, Request, Status, wire};
use rustix::{
    event::PollFlags,
    io::Errno,
    net::{self, RecvFlags, SendFlags},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{self, Read};
use std::os::unix::io::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const DEFAULT_MAX_SUBSCRIBERS: usize = 32;
pub const DEFAULT_MAX_QUEUE_BYTES: usize = 64 * 1024;
pub const DEFAULT_MAX_PENDING_EVENTS: usize = 128;

const MAX_LINE_BYTES: usize = 1 << 20;
const MAX_REPLY_QUEUE_BYTES: usize = 4 + MAX_FRAME_BYTES;
const LINE_TOO_LARGE: &str = "IPC event line exceeds 1 MiB";
const EMPTY_EVENTS: &str = "subscribe requires at least one event name";

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    ClientManaged,
    ClientFocus,
    ClientKilled,
    LayoutChange,
    SystemBell,
    Locked,
    Unlocked,
}

impl EventKind {
    pub const ALL: [Self; 4] = [
        Self::ClientManaged,
        Self::ClientFocus,
        Self::ClientKilled,
        Self::LayoutChange,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClientManaged => "client_managed",
            Self::ClientFocus => "client_focus",
            Self::ClientKilled => "client_killed",
            Self::LayoutChange => "layout_change",
            Self::SystemBell => "system_bell",
            Self::Locked => "locked",
            Self::Unlocked => "unlocked",
        }
    }
}

pub fn all_events() -> BTreeSet<EventKind> {
    EventKind::ALL.into_iter().collect()
}

pub fn parse_event_kind(name: &str) -> Result<EventKind, String> {
    match name {
        "client_managed" => Ok(EventKind::ClientManaged),
        "client_focus" => Ok(EventKind::ClientFocus),
        "client_killed" => Ok(EventKind::ClientKilled),
        "layout_change" => Ok(EventKind::LayoutChange),
        "system_bell" => Ok(EventKind::SystemBell),
        "locked" => Ok(EventKind::Locked),
        "unlocked" => Ok(EventKind::Unlocked),
        _ => Err(format!("unknown event: {name}")),
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubscribeRequest {
    pub events: BTreeSet<EventKind>,
    framed: bool,
}

impl SubscribeRequest {
    pub(crate) fn framed(events: BTreeSet<EventKind>) -> Self {
        Self {
            events,
            framed: true,
        }
    }

    pub fn is_framed(&self) -> bool {
        self.framed
    }

    pub fn from_request(request: &Request) -> Result<Option<Self>, String> {
        if !(request.0.is_empty() && request.1 == "subscribe") {
            return Ok(None);
        }
        if !request.3.is_empty() {
            return Err("subscribe does not accept keyword arguments".into());
        }
        if request.2.is_empty() {
            return Err(EMPTY_EVENTS.into());
        }
        let mut events = BTreeSet::new();
        for arg in &request.2 {
            let name = arg
                .as_str()
                .ok_or_else(|| "subscribe event names must be strings".to_owned())?;
            events.insert(parse_event_kind(name)?);
        }
        Ok(Some(Self {
            events,
            framed: false,
        }))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SubscribeAck {
    pub ok: bool,
    pub events: Vec<EventKind>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EventMessage {
    pub seq: u64,
    pub event: EventKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout: Option<String>,
}

impl EventMessage {
    /// Encode this event as one newline-terminated JSON line within the 1 MiB limit.
    pub fn to_json_line(&self) -> io::Result<Vec<u8>> {
        encode_line(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SubscriberId(pub u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SubscriberState {
    Writable,
    Idle,
    Dropped,
}

#[derive(Debug)]
pub enum SubscriberRead {
    Pending,
    Frame(Vec<u8>),
    Eof,
    Error,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum QueueKind {
    Ack,
    Event,
    Reply,
}

struct Subscriber {
    stream: UnixStream,
    events: BTreeSet<EventKind>,
    // Track event bytes and command reply bytes separately so valid replies fit up to 1 MiB.
    queue: VecDeque<(Arc<[u8]>, QueueKind)>,
    front_offset: usize,
    queued_bytes: usize,
    pending_events: usize,
    queued_reply_bytes: usize,
    pending_replies: usize,
    reader: Option<FrameReader>,
    read_closed: bool,
}

pub struct SubscriberHub {
    max_subscribers: usize,
    max_queue_bytes: usize,
    max_pending_events: usize,
    next_id: u64,
    next_seq: u64,
    subscribers: BTreeMap<SubscriberId, Subscriber>,
}

impl Default for SubscriberHub {
    fn default() -> Self {
        Self::new()
    }
}

impl SubscriberHub {
    pub fn new() -> Self {
        Self::with_limits(
            DEFAULT_MAX_SUBSCRIBERS,
            DEFAULT_MAX_QUEUE_BYTES,
            DEFAULT_MAX_PENDING_EVENTS,
        )
    }

    pub fn with_limits(
        max_subscribers: usize,
        max_queue_bytes: usize,
        max_pending_events: usize,
    ) -> Self {
        Self {
            max_subscribers,
            max_queue_bytes,
            max_pending_events,
            next_id: 1,
            next_seq: 1,
            subscribers: BTreeMap::new(),
        }
    }

    pub fn add_subscriber(
        &mut self,
        stream: UnixStream,
        events: BTreeSet<EventKind>,
    ) -> io::Result<SubscriberId> {
        let ack = SubscribeAck {
            ok: true,
            events: events.iter().copied().collect(),
        };
        self.insert_subscriber(stream, events, encode_line(&ack)?.into(), None)
    }

    pub fn add_framed_subscriber(
        &mut self,
        stream: UnixStream,
        events: BTreeSet<EventKind>,
    ) -> io::Result<SubscriberId> {
        let list: Vec<Value> = events
            .iter()
            .map(|e| Value::String(e.as_str().to_owned()))
            .collect();
        let ack = RawEnvelope::reply(&Reply(Status::Success, Value::Array(list)))?;
        self.insert_subscriber(
            stream,
            events,
            ack.encode_frame()?.into(),
            Some(FrameReader::new()),
        )
    }

    fn insert_subscriber(
        &mut self,
        stream: UnixStream,
        events: BTreeSet<EventKind>,
        frame: Arc<[u8]>,
        reader: Option<FrameReader>,
    ) -> io::Result<SubscriberId> {
        if self.subscribers.len() >= self.max_subscribers {
            return Err(io::Error::other("subscriber limit reached"));
        }
        if events.is_empty() {
            return Err(invalid_input(EMPTY_EVENTS));
        }
        if frame.len() > self.max_queue_bytes {
            return Err(invalid_input("subscribe ack exceeds queue limit"));
        }
        stream.set_nonblocking(true)?;
        #[cfg(target_vendor = "apple")]
        rustix::net::sockopt::set_socket_nosigpipe(&stream, true)?;

        let id = SubscriberId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        let queued_bytes = frame.len();
        let queue = VecDeque::from([(frame, QueueKind::Ack)]);
        self.subscribers.insert(
            id,
            Subscriber {
                stream,
                events,
                queue,
                front_offset: 0,
                queued_bytes,
                pending_events: 0,
                queued_reply_bytes: 0,
                pending_replies: 0,
                reader,
                read_closed: false,
            },
        );
        Ok(id)
    }

    pub fn publish(
        &mut self,
        event: EventKind,
        window_id: Option<u64>,
        group: Option<String>,
        layout: Option<String>,
    ) -> Vec<SubscriberId> {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        let mut need_legacy = false;
        let mut need_framed = false;
        for sub in self.subscribers.values() {
            if sub.events.contains(&event) {
                if sub.reader.is_some() {
                    need_framed = true;
                } else {
                    need_legacy = true;
                }
            }
        }
        if !need_legacy && !need_framed {
            return Vec::new();
        }
        let msg = EventMessage {
            seq,
            event,
            window_id,
            group,
            layout,
        };
        let legacy_frame = need_legacy
            .then(|| encode_line(&msg).ok().map(Arc::<[u8]>::from))
            .flatten();
        let framed_frame = need_framed
            .then(|| {
                RawEnvelope::events_notify(&EventNotify::from_event(&msg))
                    .and_then(|env| env.encode_frame())
                    .ok()
                    .map(Arc::<[u8]>::from)
            })
            .flatten();

        let mut dropped = Vec::new();
        for (&id, sub) in &mut self.subscribers {
            if !sub.events.contains(&event) {
                continue;
            }
            let frame = if sub.reader.is_some() {
                framed_frame.as_ref()
            } else {
                legacy_frame.as_ref()
            };
            let Some(frame) = frame else {
                dropped.push(id);
                continue;
            };
            let over_bytes = sub
                .queued_bytes
                .checked_add(frame.len())
                .is_none_or(|n| n > self.max_queue_bytes);
            if over_bytes || sub.pending_events >= self.max_pending_events {
                dropped.push(id);
                continue;
            }
            sub.queued_bytes += frame.len();
            sub.pending_events += 1;
            sub.queue.push_back((Arc::clone(frame), QueueKind::Event));
        }
        for id in &dropped {
            self.subscribers.remove(id);
        }
        dropped
    }

    pub fn flush_subscriber(
        &mut self,
        id: SubscriberId,
        max_bytes: usize,
    ) -> (SubscriberState, usize) {
        let Some(sub) = self.subscribers.get_mut(&id) else {
            return (SubscriberState::Dropped, 0);
        };
        let flags = nonblock_send_flags();
        let mut sent = 0;
        let mut dropped = false;
        while sent < max_bytes {
            let Some((front, kind)) = sub.queue.front().map(|(f, k)| (f, *k)) else {
                break;
            };
            let Some(chunk) = front
                .get(sub.front_offset..)
                .and_then(|r| r.get(..r.len().min(max_bytes - sent)))
            else {
                dropped = true;
                break;
            };
            match net::send(&sub.stream, chunk, flags) {
                Ok(0) => {
                    dropped = true;
                    break;
                }
                Ok(n) => {
                    sent += n;
                    sub.front_offset += n;
                    if kind == QueueKind::Reply {
                        sub.queued_reply_bytes = sub.queued_reply_bytes.saturating_sub(n);
                    } else {
                        sub.queued_bytes = sub.queued_bytes.saturating_sub(n);
                    }
                    if sub.front_offset >= front.len() {
                        sub.front_offset = 0;
                        match sub.queue.pop_front() {
                            Some((_, QueueKind::Event)) => {
                                sub.pending_events = sub.pending_events.saturating_sub(1);
                            }
                            Some((_, QueueKind::Reply)) => {
                                sub.pending_replies = sub.pending_replies.saturating_sub(1);
                            }
                            Some((_, QueueKind::Ack)) | None => {}
                        }
                    }
                }
                Err(Errno::AGAIN) => break,
                Err(Errno::INTR) => continue,
                Err(_) => {
                    dropped = true;
                    break;
                }
            }
        }
        let state = if dropped {
            self.subscribers.remove(&id);
            SubscriberState::Dropped
        } else if sub.queue.is_empty() {
            SubscriberState::Idle
        } else {
            SubscriberState::Writable
        };
        (state, sent)
    }

    pub fn remove_subscriber(&mut self, id: SubscriberId) -> bool {
        self.subscribers.remove(&id).is_some()
    }

    pub fn subscriber_fd(&self, id: SubscriberId) -> Option<BorrowedFd<'_>> {
        self.subscribers.get(&id).map(|s| s.stream.as_fd())
    }

    pub fn subscriber_ids(&self) -> Vec<SubscriberId> {
        self.subscribers.keys().copied().collect()
    }

    pub fn subscriber_count(&self) -> usize {
        self.subscribers.len()
    }

    pub fn has_capacity(&self) -> bool {
        self.subscribers.len() < self.max_subscribers
    }

    pub fn wants_write(&self, id: SubscriberId) -> bool {
        self.subscribers
            .get(&id)
            .is_some_and(|s| !s.queue.is_empty())
    }

    pub fn is_framed(&self, id: SubscriberId) -> bool {
        self.subscribers
            .get(&id)
            .is_some_and(|s| s.reader.is_some())
    }

    pub fn wants_read(&self, id: SubscriberId) -> bool {
        self.subscribers
            .get(&id)
            .is_some_and(|s| s.reader.is_some() && !s.read_closed)
    }

    pub fn is_read_closed(&self, id: SubscriberId) -> bool {
        self.subscribers.get(&id).is_some_and(|s| s.read_closed)
    }

    /// Read one incoming length-prefixed frame from a persistent subscriber without blocking.
    pub fn read_subscriber(&mut self, id: SubscriberId, budget: &mut usize) -> SubscriberRead {
        let Some(sub) = self.subscribers.get_mut(&id) else {
            return SubscriberRead::Error;
        };
        let Some(reader) = sub.reader.as_mut() else {
            return SubscriberRead::Pending;
        };
        if sub.read_closed {
            return SubscriberRead::Pending;
        }
        match reader.read_nonblocking(&sub.stream, budget) {
            FrameRead::Pending => SubscriberRead::Pending,
            FrameRead::Complete(bytes) => SubscriberRead::Frame(bytes),
            FrameRead::Eof => {
                sub.read_closed = true;
                SubscriberRead::Eof
            }
            FrameRead::Error(_) => {
                self.subscribers.remove(&id);
                SubscriberRead::Error
            }
        }
    }

    /// Add or remove events on an active subscriber and return its updated event list.
    pub fn update_subscription(
        &mut self,
        id: SubscriberId,
        events: &BTreeSet<EventKind>,
        add: bool,
    ) -> Option<Vec<EventKind>> {
        let sub = self.subscribers.get_mut(&id)?;
        if add {
            sub.events.extend(events.iter().copied());
        } else {
            sub.events.retain(|e| !events.contains(e));
        }
        Some(sub.events.iter().copied().collect())
    }

    /// Queue a framed reply separately from the event ring buffer, falling back on >1 MiB.
    pub fn enqueue_framed_reply(&mut self, id: SubscriberId, reply: &Reply) -> bool {
        let frame: Arc<[u8]> = encode_framed_reply(reply).into();
        let Some(sub) = self.subscribers.get_mut(&id) else {
            return false;
        };
        let allow = sub.pending_replies == 0
            || sub
                .queued_reply_bytes
                .checked_add(frame.len())
                .is_some_and(|n| n <= MAX_REPLY_QUEUE_BYTES);
        if !allow {
            self.subscribers.remove(&id);
            return false;
        }
        sub.queued_reply_bytes += frame.len();
        sub.pending_replies += 1;
        sub.queue.push_back((frame, QueueKind::Reply));
        true
    }
}

pub struct EventSubscription {
    stream: UnixStream,
    events: Vec<EventKind>,
    pending: Vec<u8>,
}

impl EventSubscription {
    pub fn events(&self) -> &[EventKind] {
        &self.events
    }

    pub fn next_event(&mut self) -> io::Result<Option<EventMessage>> {
        match read_line(&mut self.stream, &mut self.pending, None)? {
            LineFrame::Line(line) => Ok(Some(serde_json::from_str(utf8(&line)?)?)),
            LineFrame::Eof(rest) if rest.is_empty() => Ok(None),
            LineFrame::Eof(_) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated event line",
            )),
        }
    }
}

impl Iterator for EventSubscription {
    type Item = io::Result<EventMessage>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_event().transpose()
    }
}

pub fn subscribe_stream(
    mut stream: UnixStream,
    events: &[EventKind],
    timeout: Duration,
) -> io::Result<EventSubscription> {
    if events.is_empty() {
        return Err(invalid_input(EMPTY_EVENTS));
    }
    let end = wire::deadline(timeout)?;
    let unique: BTreeSet<EventKind> = events.iter().copied().collect();
    let args = unique
        .iter()
        .map(|e| Value::String(e.as_str().to_owned()))
        .collect();
    let req = Request(vec![], "subscribe".into(), args, Map::new(), true);
    wire::send(&stream, &req, end)?;

    let mut pending = Vec::new();
    let ack = match read_line(&mut stream, &mut pending, Some(end))? {
        LineFrame::Line(line) => parse_ack(&line)?,
        LineFrame::Eof(rest) if rest.is_empty() => {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "subscription closed before acknowledgment",
            ));
        }
        LineFrame::Eof(rest) => return Err(reply_error(&rest)),
    };
    if ack.events.len() != unique.len()
        || ack.events.iter().copied().collect::<BTreeSet<_>>() != unique
    {
        return Err(invalid_data(
            "subscription acknowledgment does not match requested events",
        ));
    }
    Ok(EventSubscription {
        stream,
        events: ack.events,
        pending,
    })
}

fn invalid_input(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

fn invalid_data(msg: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn utf8(bytes: &[u8]) -> io::Result<&str> {
    std::str::from_utf8(bytes).map_err(invalid_data)
}

fn encode_line(value: &impl Serialize) -> io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(value)?;
    if bytes.len() > MAX_LINE_BYTES {
        return Err(invalid_input(LINE_TOO_LARGE));
    }
    bytes.push(b'\n');
    Ok(bytes)
}

fn nonblock_send_flags() -> SendFlags {
    #[cfg(target_os = "linux")]
    return SendFlags::DONTWAIT | SendFlags::NOSIGNAL;
    #[cfg(not(target_os = "linux"))]
    SendFlags::DONTWAIT
}

enum LineFrame {
    Line(Vec<u8>),
    Eof(Vec<u8>),
}

fn read_line(
    stream: &mut UnixStream,
    pending: &mut Vec<u8>,
    deadline: Option<Instant>,
) -> io::Result<LineFrame> {
    let mut chunk = [0_u8; 8192];
    let mut scanned = 0;
    loop {
        if let Some(rel) = pending
            .get(scanned..)
            .and_then(|tail| tail.iter().position(|&b| b == b'\n'))
        {
            let pos = scanned + rel;
            if pos > MAX_LINE_BYTES {
                return Err(invalid_data(LINE_TOO_LARGE));
            }
            let mut line: Vec<u8> = pending.drain(..=pos).collect();
            line.pop();
            return Ok(LineFrame::Line(line));
        }
        scanned = pending.len();
        if pending.len() > MAX_LINE_BYTES {
            return Err(invalid_data(LINE_TOO_LARGE));
        }
        let room = (MAX_LINE_BYTES + 1 - pending.len()).min(chunk.len());
        let Some(buf) = chunk.get_mut(..room) else {
            return Err(invalid_data(LINE_TOO_LARGE));
        };
        let n = match deadline {
            Some(end) => wire::transfer(stream, PollFlags::IN, end, || {
                net::recv(&*stream, &mut *buf, RecvFlags::DONTWAIT).map(|(_, n)| n)
            })?,
            None => match stream.read(buf) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            },
        };
        if n == 0 {
            return Ok(LineFrame::Eof(std::mem::take(pending)));
        }
        pending.extend_from_slice(buf.split_at(n).0);
    }
}

fn parse_ack(line: &[u8]) -> io::Result<SubscribeAck> {
    if let Ok(ack) = serde_json::from_str::<SubscribeAck>(utf8(line)?) {
        return if ack.ok {
            Ok(ack)
        } else {
            Err(invalid_data("subscription rejected"))
        };
    }
    Err(reply_error(line))
}

fn reply_error(bytes: &[u8]) -> io::Error {
    if let Ok(text) = utf8(bytes)
        && let Ok(Reply(status, value)) = serde_json::from_str::<Reply>(text)
    {
        return io::Error::other(format!("subscribe failed ({status:?}): {value}"));
    }
    invalid_data("invalid subscription acknowledgment")
}
