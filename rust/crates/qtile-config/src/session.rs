use crate::keys::{ActionInput, KeyAction};
use qtile_core::OutputSize;
use serde::{Deserialize, Deserializer, Serialize};
use std::num::{NonZeroU32, NonZeroU64};
use toml::Spanned;

const DEFAULT_XCURSOR_SIZE: NonZeroU32 = const { NonZeroU32::new(24).unwrap() };

const fn default_true() -> bool {
    true
}

fn deserialize_non_empty_opt<'de, D>(de: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<String>::deserialize(de)?;
    if value.as_deref().is_some_and(|s| s.trim().is_empty()) {
        return Err(serde::de::Error::custom("cannot be empty"));
    }
    Ok(value)
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
// shortcut: bool-only follow_mouse_focus and bring_front_click; add string
// variants ("click_or_drag_only", "floating_only") in Phase 3 focus/floating work.
pub struct GeneralConfig {
    pub follow_mouse_focus: bool,
    pub cursor_warp: bool,
    pub bring_front_click: bool,
    pub reconfigure_screens: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            follow_mouse_focus: true,
            cursor_warp: false,
            bring_front_click: false,
            reconfigure_screens: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct WaylandConfig {
    #[serde(deserialize_with = "deserialize_non_empty_opt")]
    pub xcursor_theme: Option<String>,
    pub xcursor_size: NonZeroU32,
    pub xwayland: bool,
}

impl Default for WaylandConfig {
    fn default() -> Self {
        Self {
            xcursor_theme: None,
            xcursor_size: DEFAULT_XCURSOR_SIZE,
            xwayland: true,
        }
    }
}

/// Differences between two configs that cannot apply live on reload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReloadDiff {
    pub xwayland_changed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum Transform {
    #[serde(rename = "normal")]
    Normal,
    #[serde(rename = "90")]
    Rotate90,
    #[serde(rename = "180")]
    Rotate180,
    #[serde(rename = "270")]
    Rotate270,
    #[serde(rename = "flipped")]
    Flipped,
    #[serde(rename = "flipped-90")]
    Flipped90,
    #[serde(rename = "flipped-180")]
    Flipped180,
    #[serde(rename = "flipped-270")]
    Flipped270,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ScreenConfig {
    pub output: Option<String>,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub mode: Option<String>,
    pub scale: Option<f64>,
    pub transform: Option<Transform>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScreenInput {
    output: Option<Spanned<String>>,
    x: Option<Spanned<i32>>,
    y: Option<Spanned<i32>>,
    width: Option<Spanned<i32>>,
    height: Option<Spanned<i32>>,
    mode: Option<Spanned<String>>,
    scale: Option<Spanned<f64>>,
    transform: Option<Spanned<Transform>>,
}

impl ScreenInput {
    pub(crate) fn into_config(
        self,
        at: impl Fn(usize, &str) -> String,
    ) -> Result<(ScreenConfig, Option<OutputSize>), String> {
        let output = match self.output {
            Some(s) if s.get_ref().trim().is_empty() => {
                return Err(at(s.span().start, "screen.output cannot be empty"));
            }
            Some(s) => Some(s.into_inner()),
            None => None,
        };
        let mode = match self.mode {
            Some(s) if s.get_ref().trim().is_empty() => {
                return Err(at(s.span().start, "screen.mode cannot be empty"));
            }
            Some(s) => Some(s.into_inner()),
            None => None,
        };
        let scale = match self.scale {
            Some(s) => {
                let value = *s.get_ref();
                if !value.is_finite() || value <= 0.0 {
                    return Err(at(
                        s.span().start,
                        "screen.scale must be finite and positive",
                    ));
                }
                Some(value)
            }
            None => None,
        };
        let (width, height, size) = match (self.width, self.height) {
            (Some(w), Some(h)) => {
                let size = OutputSize::new(*w.get_ref(), *h.get_ref()).ok_or_else(|| {
                    if *w.get_ref() <= 0 {
                        at(w.span().start, "invalid screen.width")
                    } else {
                        at(h.span().start, "invalid screen.height or buffer size")
                    }
                })?;
                (Some(w.into_inner()), Some(h.into_inner()), Some(size))
            }
            (Some(w), None) => {
                return Err(at(
                    w.span().start,
                    "screen.width and screen.height must be set together",
                ));
            }
            (None, Some(h)) => {
                return Err(at(
                    h.span().start,
                    "screen.width and screen.height must be set together",
                ));
            }
            (None, None) => (None, None, None),
        };
        Ok((
            ScreenConfig {
                output,
                x: self.x.map(Spanned::into_inner),
                y: self.y.map(Spanned::into_inner),
                width,
                height,
                mode,
                scale,
                transform: self.transform.map(Spanned::into_inner),
            },
            size,
        ))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct IdleTimerConfig {
    pub timeout: NonZeroU64,
    pub respect_inhibitors: bool,
    pub run: Vec<KeyAction>,
    pub resume: Vec<KeyAction>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IdleTimerInput {
    pub(crate) timeout: Spanned<NonZeroU64>,
    #[serde(default = "default_true")]
    pub(crate) respect_inhibitors: bool,
    pub(crate) run: Option<Spanned<Vec<Spanned<ActionInput>>>>,
    pub(crate) resume: Option<Spanned<Vec<Spanned<ActionInput>>>>,
}
