#![forbid(unsafe_code)]

pub mod client;
pub mod envelope;
pub mod events;
pub mod frame;
pub mod selectors;
pub mod server;
mod wire;
pub use wire::{call, read_request, send_reply};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
pub enum Selector {
    Integer(i64),
    Unsigned(u64),
    Name(String),
}

/// Qtile sends one positional JSON array. A null selector means the active object.
#[derive(Deserialize, Serialize)]
pub struct Request(
    pub Vec<(String, Option<Selector>)>,
    pub String,
    pub Vec<Value>,
    pub Map<String, Value>,
    pub bool,
);

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(try_from = "u8", into = "u8")]
pub enum Status {
    Success = 0,
    CommandError = 1,
    Exception = 2,
}

impl TryFrom<u8> for Status {
    type Error = &'static str;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Success),
            1 => Ok(Self::CommandError),
            2 => Ok(Self::Exception),
            _ => Err("invalid IPC status"),
        }
    }
}

impl From<Status> for u8 {
    fn from(status: Status) -> Self {
        status as u8
    }
}

#[derive(Deserialize, Serialize)]
pub struct Reply(pub Status, pub Value);
