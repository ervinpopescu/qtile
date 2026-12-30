use crate::geom::{Rect, Struts};
use crate::{Effect, WindowId};
use serde::Serialize;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct OutputId(pub u64);

/// `PartialEq` compares all fields; `same_hardware`/`identity_key` compare hardware identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OutputInfo {
    pub id: OutputId,
    pub port: Option<String>,
    pub make: Option<String>,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub rect: Rect,
    pub reserved: Struts,
}

pub type OutputIdentity<'a> = (
    Option<&'a str>,
    Option<&'a str>,
    Option<&'a str>,
    Option<&'a str>,
);

impl OutputInfo {
    /// Hardware identity tuple ignoring runtime geometry and reserved insets, or `None` if empty.
    pub fn identity_key(&self) -> Option<OutputIdentity<'_>> {
        let key = (
            self.port.as_deref(),
            self.make.as_deref(),
            self.model.as_deref(),
            self.serial.as_deref(),
        );
        (key != (None, None, None, None)).then_some(key)
    }

    pub fn same_hardware(&self, other: &Self) -> bool {
        match (self.identity_key(), other.identity_key()) {
            (Some(a), Some(b)) => a == b,
            (None, None) => self.id == other.id,
            _ => false,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Capabilities {
    pub supports_restart: bool,
    pub owns_clients: bool,
    pub borders: bool,
    pub wallpaper: bool,
    pub pointer_grab: bool,
    pub clear_focus: bool,
    pub output_control: bool,
    pub session_lock: bool,
    pub vt_switch: bool,
    pub workspace_export: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct WindowMeta {
    pub title: Option<String>,
    pub app_id: Option<String>,
    pub class: Option<String>,
    pub role: Option<String>,
    pub pid: Option<u32>,
    pub parent: Option<WindowId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendError {
    Unsupported,
    MissingWindow(WindowId),
    MissingOutput(OutputId),
    Failed(String),
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str("unsupported backend effect"),
            Self::MissingWindow(id) => write!(f, "missing window {}", id.0),
            Self::MissingOutput(id) => write!(f, "missing output {}", id.0),
            Self::Failed(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for BackendError {}

/// Portable platform contract without fd, event-loop, or `Send + Sync` bounds.
pub trait Backend {
    fn name(&self) -> &'static str;
    fn display_name(&self) -> &str;
    fn capabilities(&self) -> Capabilities;
    fn outputs(&self) -> Vec<OutputInfo>;
    fn apply(&mut self, effect: &Effect) -> Result<(), BackendError>;
}
