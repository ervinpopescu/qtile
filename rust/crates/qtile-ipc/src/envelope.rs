//! Upstream JSON IPC envelope types and `$tuple` encoding helpers.

use crate::events::{EventKind, EventMessage, all_events, parse_event_kind};
use crate::{Reply, Request, Status, frame, wire};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::io;

pub const REPL_UNSUPPORTED: &str = "Python REPL is not supported in qtile-rs";
const MAX_TUPLE_DEPTH: usize = 128;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RawEnvelope {
    pub message_type: String,
    #[serde(default)]
    pub content: Value,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ReplyContent {
    pub status: Status,
    pub data: Value,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct EventNotify {
    pub event_name: String,
    #[serde(default)]
    pub args: Vec<Value>,
    #[serde(default)]
    pub kwargs: Map<String, Value>,
}

impl EventNotify {
    /// Convert a live compositor event into an upstream `events_notify` payload.
    pub fn from_event(msg: &EventMessage) -> Self {
        let mut kwargs = Map::new();
        kwargs.insert("seq".into(), json!(msg.seq));
        if let Some(id) = msg.window_id {
            kwargs.insert("window_id".into(), json!(id));
        }
        if let Some(group) = &msg.group {
            kwargs.insert("group".into(), json!(group));
        }
        if let Some(layout) = &msg.layout {
            kwargs.insert("layout".into(), json!(layout));
        }
        Self {
            event_name: msg.event.as_str().to_owned(),
            args: Vec::new(),
            kwargs,
        }
    }

    /// Encode this notification as one newline-terminated JSON line within the 1 MiB limit.
    pub fn to_json_line(&self) -> io::Result<Vec<u8>> {
        let mut bytes = serde_json::to_vec(self)?;
        if bytes.len() > wire::LIMIT {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, wire::TOO_LARGE));
        }
        bytes.push(b'\n');
        Ok(bytes)
    }
}

impl RawEnvelope {
    pub fn command(request: &Request) -> io::Result<Self> {
        Ok(Self {
            message_type: "command".into(),
            content: serde_json::to_value(request)?,
        })
    }

    pub fn reply(reply: &Reply) -> io::Result<Self> {
        Ok(Self {
            message_type: "reply".into(),
            content: serde_json::to_value(ReplyContent {
                status: reply.0,
                data: reply.1.clone(),
            })?,
        })
    }

    pub fn events_subscribe(events: &[EventKind]) -> Self {
        let list: Vec<Value> = events
            .iter()
            .map(|e| Value::String(e.as_str().to_owned()))
            .collect();
        Self {
            message_type: "events_subscribe".into(),
            content: json!({ "events": list }),
        }
    }

    pub fn events_unsubscribe(events: &[EventKind]) -> Self {
        let list: Vec<Value> = events
            .iter()
            .map(|e| Value::String(e.as_str().to_owned()))
            .collect();
        Self {
            message_type: "events_unsubscribe".into(),
            content: json!({ "events": list }),
        }
    }

    pub fn events_notify(notify: &EventNotify) -> io::Result<Self> {
        Ok(Self {
            message_type: "events_notify".into(),
            content: serde_json::to_value(notify)?,
        })
    }

    pub fn encode_frame(&self) -> io::Result<Vec<u8>> {
        let json = serde_json::to_vec(self)?;
        frame::encode_frame(&json)
    }

    pub fn decode_frame(bytes: &[u8]) -> Result<Self, String> {
        let text = std::str::from_utf8(bytes).map_err(|_| "invalid UTF-8 IPC request")?;
        serde_json::from_str(text).map_err(|_| "invalid JSON IPC envelope".into())
    }
}

pub fn encode_tuple(items: Vec<Value>) -> Value {
    let mut map = Map::new();
    map.insert("$tuple".into(), Value::Array(items));
    Value::Object(map)
}

/// Recursively decode `{"$tuple": [...]}` objects into JSON arrays with a depth guard.
pub fn decode_tuples(value: Value) -> Result<Value, String> {
    decode_tuples_at(value, 0)
}

fn decode_tuples_at(value: Value, depth: usize) -> Result<Value, String> {
    if depth > MAX_TUPLE_DEPTH {
        return Err("IPC tuple nesting exceeds limit".into());
    }
    match value {
        Value::Array(items) => items
            .into_iter()
            .map(|v| decode_tuples_at(v, depth + 1))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        Value::Object(mut map) => {
            if map.len() == 1
                && matches!(map.get("$tuple"), Some(Value::Array(_)))
                && let Some(Value::Array(items)) = map.remove("$tuple")
            {
                return decode_tuples_at(Value::Array(items), depth + 1);
            }
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k, decode_tuples_at(v, depth + 1)?);
            }
            Ok(Value::Object(out))
        }
        other => Ok(other),
    }
}

pub fn decode_command(content: Value) -> Result<Request, String> {
    let decoded = decode_tuples(content)?;
    serde_json::from_value(decoded).map_err(|_| "invalid JSON IPC request".into())
}

/// Parse an explicit list of event names without expanding `[]` to all hooks.
pub fn parse_event_list(value: &Value) -> Result<Vec<EventKind>, String> {
    let items = value
        .as_array()
        .ok_or_else(|| "events must be a list of strings".to_owned())?;
    let mut events = Vec::with_capacity(items.len());
    for item in items {
        let name = item
            .as_str()
            .ok_or_else(|| "event names must be strings".to_owned())?;
        events.push(parse_event_kind(name)?);
    }
    Ok(events)
}

/// Parse an event filter (`null`, `[]`, list of names, or `{"events": ...}`); empty/null means all.
pub fn parse_event_filter(content: &Value) -> Result<BTreeSet<EventKind>, String> {
    let raw = match content {
        Value::Null => return Ok(all_events()),
        Value::Array(_) => content,
        Value::Object(map) => {
            if map.keys().any(|k| k != "events") {
                return Err("events filter only accepts 'events'".into());
            }
            match map.get("events") {
                None | Some(Value::Null) => return Ok(all_events()),
                Some(val @ Value::Array(_)) => val,
                Some(_) => return Err("events must be a list of strings or null".into()),
            }
        }
        _ => return Err("events must be a list of strings or null".into()),
    };
    let list = parse_event_list(raw)?;
    if list.is_empty() {
        return Ok(all_events());
    }
    Ok(list.into_iter().collect())
}

pub fn is_repl_message(message_type: &str) -> bool {
    matches!(message_type, "repl_start" | "repl_request" | "repl_stop")
}

/// Decoded client request envelope for the length-prefixed JSON IPC protocol.
pub enum FramedMessage {
    Command(Request),
    EventsSubscribe(BTreeSet<EventKind>),
    EventsUnsubscribe(BTreeSet<EventKind>),
}

/// Decode one framed envelope, returning a ready reply for invalid or unsupported messages.
pub fn decode_framed_message(bytes: &[u8]) -> Result<FramedMessage, Reply> {
    let env = match RawEnvelope::decode_frame(bytes) {
        Ok(env) => env,
        Err(msg) => return Err(Reply(Status::Exception, Value::String(msg))),
    };
    match env.message_type.as_str() {
        "command" => match decode_command(env.content) {
            Err(msg) => Err(Reply(Status::Exception, Value::String(msg))),
            Ok(req) if req.0.is_empty() && req.1 == "subscribe" => Err(Reply(
                Status::CommandError,
                Value::String("use events_subscribe on framed IPC connections".into()),
            )),
            Ok(req) => Ok(FramedMessage::Command(req)),
        },
        "events_subscribe" => parse_event_filter(&env.content)
            .map(FramedMessage::EventsSubscribe)
            .map_err(|msg| Reply(Status::CommandError, Value::String(msg))),
        "events_unsubscribe" => parse_event_filter(&env.content)
            .map(FramedMessage::EventsUnsubscribe)
            .map_err(|msg| Reply(Status::CommandError, Value::String(msg))),
        mt if is_repl_message(mt) => Err(Reply(
            Status::CommandError,
            Value::String(REPL_UNSUPPORTED.into()),
        )),
        _ => Err(Reply(
            Status::CommandError,
            Value::String("unknown message_type".into()),
        )),
    }
}

/// Encode a reply as a length-prefixed frame, falling back to a bounded error frame over 1 MiB.
pub fn encode_framed_reply(reply: &Reply) -> Vec<u8> {
    let fallback = |msg: &str| {
        RawEnvelope::reply(&Reply(Status::Exception, Value::String(msg.into())))
            .and_then(|e| e.encode_frame())
            .unwrap_or_default()
    };
    match RawEnvelope::reply(reply) {
        Ok(env) => env
            .encode_frame()
            .unwrap_or_else(|_| fallback("IPC reply exceeds 1 MiB")),
        Err(_) => fallback("IPC reply encoding failed"),
    }
}
