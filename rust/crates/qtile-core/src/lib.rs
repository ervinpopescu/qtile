#![forbid(unsafe_code)]

pub mod backend;
pub mod command;
pub mod geom;
pub mod idle;
pub mod keys;
pub mod layout;
mod screen;
mod state;
pub use backend::{Backend, BackendError, Capabilities, OutputId, OutputInfo, WindowMeta};
pub use geom::{Rect, ReserveSource, Struts};
pub use idle::{IdleState, IdleTimeout, InhibitorId, InhibitorKind};
pub use state::{Core, Effect, Event, Group, GroupId, LockState, ScreenId, WindowId, WindowState};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct OutputSize {
    width: i32,
    height: i32,
}

impl OutputSize {
    /// Require a nonempty output whose 32-bit pixel buffer fits a signed byte count.
    pub fn new(width: i32, height: i32) -> Option<Self> {
        if width <= 0 || height <= 0 {
            return None;
        }
        width.checked_mul(height)?.checked_mul(4)?;
        Some(Self { width, height })
    }

    pub fn dimensions(self) -> (i32, i32) {
        (self.width, self.height)
    }
}

#[cfg(test)]
mod tests {
    use super::OutputSize;

    #[test]
    fn rejects_empty_or_negative_dimensions() {
        for (w, h) in [(0, 1), (1, 0), (-1, 2), (2, -1)] {
            assert_eq!(OutputSize::new(w, h), None);
        }
    }

    #[test]
    fn checks_the_full_four_byte_buffer_before_allocation() {
        assert!(OutputSize::new(1, 1).is_some());
        assert!(OutputSize::new(7680, 4320).is_some());
        assert_eq!(OutputSize::new(i32::MAX, 1), None);
        assert_eq!(OutputSize::new(32768, 32768), None);
    }
}
