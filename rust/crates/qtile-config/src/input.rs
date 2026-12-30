use serde::{Deserialize, Deserializer, Serialize};
use std::{collections::BTreeMap, num::NonZeroU32};

const DEVICE_TYPES: [&str; 7] = [
    "keyboard",
    "pointer",
    "touchpad",
    "touch",
    "tablet",
    "tablet_pad",
    "switch",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AccelProfile {
    Adaptive,
    Flat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClickMethod {
    None,
    ButtonAreas,
    Clickfinger,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollMethod {
    None,
    TwoFinger,
    Edge,
    OnButtonDown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TapButtonMap {
    Lrm,
    Lmr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum ScrollButtonName {
    #[serde(rename = "disable")]
    Disable,
    Button1,
    Button2,
    Button3,
    Button8,
    Button9,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(
    untagged,
    expecting = "\"disable\", \"Button[1-3,8,9]\", or a nonnegative button keycode"
)]
pub enum ScrollButton {
    Name(ScrollButtonName),
    Code(u32),
}

impl ScrollButton {
    /// Return the Linux input-event button code matching `qw_util_get_button_code`.
    pub fn code(self) -> u32 {
        match self {
            Self::Name(ScrollButtonName::Disable) => 0,
            Self::Name(ScrollButtonName::Button1) => 0x110,
            Self::Name(ScrollButtonName::Button2) => 0x112,
            Self::Name(ScrollButtonName::Button3) => 0x111,
            Self::Name(ScrollButtonName::Button8) => 0x113,
            Self::Name(ScrollButtonName::Button9) => 0x114,
            Self::Code(code) => code,
        }
    }
}

const DEFAULT_REPEAT_RATE: u32 = 25;
const DEFAULT_REPEAT_DELAY: NonZeroU32 = const { NonZeroU32::new(600).unwrap() };

fn deserialize_pointer_accel<'de, D>(de: D) -> Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<f64>::deserialize(de)?;
    if let Some(accel) = value
        && (!accel.is_finite() || !(-1.0..=1.0).contains(&accel))
    {
        return Err(serde::de::Error::custom(
            "pointer_accel must be finite and within [-1.0, 1.0]",
        ));
    }
    Ok(value)
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct InputConfig {
    pub accel_profile: Option<AccelProfile>,
    pub click_method: Option<ClickMethod>,
    pub drag: Option<bool>,
    pub drag_lock: Option<bool>,
    pub dwt: Option<bool>,
    pub left_handed: Option<bool>,
    pub middle_emulation: Option<bool>,
    pub natural_scroll: Option<bool>,
    #[serde(deserialize_with = "deserialize_pointer_accel")]
    pub pointer_accel: Option<f64>,
    pub scroll_button: Option<ScrollButton>,
    pub scroll_method: Option<ScrollMethod>,
    pub tap: Option<bool>,
    pub tap_button_map: Option<TapButtonMap>,
    pub kb_layout: Option<String>,
    pub kb_options: Option<String>,
    pub kb_variant: Option<String>,
    pub kb_repeat_rate: u32,
    pub kb_repeat_delay: NonZeroU32,
}

impl Default for InputConfig {
    fn default() -> Self {
        Self {
            accel_profile: None,
            click_method: None,
            drag: None,
            drag_lock: None,
            dwt: None,
            left_handed: None,
            middle_emulation: None,
            natural_scroll: None,
            pointer_accel: None,
            scroll_button: None,
            scroll_method: None,
            tap: None,
            tap_button_map: None,
            kb_layout: None,
            kb_options: None,
            kb_variant: None,
            kb_repeat_rate: DEFAULT_REPEAT_RATE,
            kb_repeat_delay: DEFAULT_REPEAT_DELAY,
        }
    }
}

pub(crate) fn is_valid_rule(key: &str) -> bool {
    if key == "*" {
        return true;
    }
    if let Some(kind) = key.strip_prefix("type:") {
        return DEVICE_TYPES.contains(&kind);
    }
    let mut parts = key.splitn(3, ':');
    let (Some(vendor), Some(product), Some(name)) = (parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let is_u32 = |s: &str| {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u32>().is_ok()
    };
    is_u32(vendor) && is_u32(product) && !name.is_empty()
}

/// Match an input rule with exact `vendor:product:name` > `type:<kind>` > `*` precedence.
pub fn match_rule<'a>(
    rules: &'a BTreeMap<String, InputConfig>,
    identifier: &str,
    type_key: &str,
) -> Option<&'a InputConfig> {
    rules
        .get(identifier)
        .or_else(|| rules.get(type_key))
        .or_else(|| rules.get("*"))
}
