//! `libinput` backend wiring, device rule matching, and the 13 pointer config options.

use crate::{display::State, input};
use calloop::LoopHandle;
use qtile_config::{AccelProfile, ClickMethod, InputConfig, ScrollMethod, TapButtonMap};
use smithay::{
    backend::{
        input::InputEvent,
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        session::libseat::LibSeatSession,
    },
    reexports::input::{
        AccelProfile as LibAccel, ClickMethod as LibClick, Device, DeviceCapability as Cap,
        DeviceConfigError, Libinput, ScrollMethod as LibScroll, TapButtonMap as LibTapMap,
    },
};
use std::{collections::BTreeMap, error::Error};

/// Format a device identifier as `vendor:product:name`, matching `inputs.py:120-124`.
pub(crate) fn format_device_id(vendor: u32, product: u32, name: &str) -> String {
    let clean = if name == " " || name.chars().any(char::is_control) {
        "_"
    } else {
        name
    };
    format!("{vendor}:{product}:{clean}")
}

/// Classify a device into its `type:<kind>` rule key, distinguishing touchpads from pointers.
pub(crate) fn classify_type_key(caps: &[Cap], tap_fingers: u32) -> &'static str {
    let has = |c| caps.contains(&c);
    if has(Cap::Pointer) {
        if tap_fingers > 0 {
            "type:touchpad"
        } else {
            "type:pointer"
        }
    } else if has(Cap::Keyboard) {
        "type:keyboard"
    } else if has(Cap::Touch) {
        "type:touch"
    } else if has(Cap::TabletTool) {
        "type:tablet"
    } else if has(Cap::TabletPad) {
        "type:tablet_pad"
    } else if has(Cap::Switch) {
        "type:switch"
    } else {
        "type:unknown"
    }
}

/// Resolve `(identifier, matching_rule)` using `vendor:product:name` > `type:<kind>` > `*`.
pub(crate) fn select_rule<'a>(
    rules: &'a BTreeMap<String, InputConfig>,
    vendor: u32,
    product: u32,
    name: &str,
    type_key: &str,
) -> (String, Option<&'a InputConfig>) {
    let id = format_device_id(vendor, product, name);
    let rule = qtile_config::match_rule(rules, &id, type_key);
    (id, rule)
}

fn apply_pointer_config(dev: &mut Device, id: &str, cfg: &InputConfig) {
    let log = |opt: &str, res: Result<(), DeviceConfigError>| {
        if let Err(DeviceConfigError::Invalid) = res {
            eprintln!("qtile: invalid libinput value for {opt} on {id}");
        }
    };
    if let Some(p) = cfg.accel_profile
        && dev.config_accel_is_available()
    {
        let mapped = match p {
            AccelProfile::Adaptive => LibAccel::Adaptive,
            AccelProfile::Flat => LibAccel::Flat,
        };
        log("accel_profile", dev.config_accel_set_profile(mapped));
    }
    if let Some(v) = cfg.pointer_accel
        && dev.config_accel_is_available()
    {
        log("pointer_accel", dev.config_accel_set_speed(v));
    }
    if let Some(m) = cfg.click_method {
        match m {
            ClickMethod::ButtonAreas => log(
                "click_method",
                dev.config_click_set_method(LibClick::ButtonAreas),
            ),
            ClickMethod::Clickfinger => log(
                "click_method",
                dev.config_click_set_method(LibClick::Clickfinger),
            ),
            // shortcut: input 0.9.1 ClickMethod omits LIBINPUT_CONFIG_CLICK_METHOD_NONE; keep safe code and warn until input exposes None.
            ClickMethod::None => {
                eprintln!("qtile: click_method=none unsupported by input crate on {id}")
            }
        }
    }
    if let Some(v) = cfg.drag {
        log("drag", dev.config_tap_set_drag_enabled(v));
    }
    if let Some(v) = cfg.drag_lock {
        log("drag_lock", dev.config_tap_set_drag_lock_enabled(v));
    }
    if let Some(v) = cfg.tap
        && dev.config_tap_finger_count() > 1
    {
        log("tap", dev.config_tap_set_enabled(v));
    }
    if let Some(m) = cfg.tap_button_map
        && dev.config_tap_finger_count() > 1
    {
        let mapped = match m {
            TapButtonMap::Lrm => LibTapMap::LeftRightMiddle,
            TapButtonMap::Lmr => LibTapMap::LeftMiddleRight,
        };
        log("tap_button_map", dev.config_tap_set_button_map(mapped));
    }
    if let Some(v) = cfg.natural_scroll
        && dev.config_scroll_has_natural_scroll()
    {
        log(
            "natural_scroll",
            dev.config_scroll_set_natural_scroll_enabled(v),
        );
    }
    if let Some(m) = cfg.scroll_method {
        let mapped = match m {
            ScrollMethod::None => LibScroll::NoScroll,
            ScrollMethod::TwoFinger => LibScroll::TwoFinger,
            ScrollMethod::Edge => LibScroll::Edge,
            ScrollMethod::OnButtonDown => LibScroll::OnButtonDown,
        };
        log("scroll_method", dev.config_scroll_set_method(mapped));
    }
    if let Some(btn) = cfg.scroll_button
        && dev.config_scroll_method() == Some(LibScroll::OnButtonDown)
    {
        log("scroll_button", dev.config_scroll_set_button(btn.code()));
    }
    if let Some(v) = cfg.dwt
        && dev.config_dwt_is_available()
    {
        log("dwt", dev.config_dwt_set_enabled(v));
    }
    if let Some(v) = cfg.left_handed
        && dev.config_left_handed_is_available()
    {
        log("left_handed", dev.config_left_handed_set(v));
    }
    if let Some(v) = cfg.middle_emulation {
        log(
            "middle_emulation",
            dev.config_middle_emulation_set_enabled(v),
        );
    }
}

/// Apply matching `[input."<rule>"]` libinput options to a newly added device.
pub(crate) fn configure_device(dev: &mut Device, rules: &BTreeMap<String, InputConfig>) {
    const ALL: [Cap; 6] = [
        Cap::Pointer,
        Cap::Keyboard,
        Cap::Touch,
        Cap::TabletTool,
        Cap::TabletPad,
        Cap::Switch,
    ];
    let caps: Vec<Cap> = ALL.into_iter().filter(|&c| dev.has_capability(c)).collect();
    let type_key = classify_type_key(&caps, dev.config_tap_finger_count());
    // Read vendor/product directly; Smithay 0.7.1's Device::usb_id swaps the pair.
    let (id, rule) = select_rule(
        rules,
        dev.id_vendor(),
        dev.id_product(),
        dev.name(),
        type_key,
    );
    if let Some(cfg) = rule
        && caps.contains(&Cap::Pointer)
    {
        apply_pointer_config(dev, &id, cfg);
    }
}

/// Initialize `libinput` on `seat_name`, attach it to calloop, and return a clone for pause/resume.
pub(crate) fn attach(
    handle: &LoopHandle<'static, State>,
    session: LibSeatSession,
    seat_name: &str,
    rules: BTreeMap<String, InputConfig>,
) -> Result<Libinput, Box<dyn Error>> {
    let mut ctx = Libinput::new_with_udev(LibinputSessionInterface::from(session));
    ctx.udev_assign_seat(seat_name)
        .map_err(|()| format!("failed to assign libinput seat {seat_name}"))?;
    let ctl = ctx.clone();
    // shortcut: rules are captured at startup; wire dynamic [input] reload and core.get_inputs in R10.
    let backend = LibinputInputBackend::new(ctx);
    handle
        .insert_source(backend, move |mut event, _, state| {
            if let InputEvent::DeviceAdded { device } = &mut event {
                configure_device(device, &rules);
            }
            input::handle_event::<LibinputInputBackend>(state, event);
        })
        .map_err(|err| err.error)?;
    Ok(ctl)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_ids_classifies_types_and_matches_precedence() {
        assert_eq!(
            format_device_id(1267, 12377, "ELAN1300:00 04F3:3059 Touchpad"),
            "1267:12377:ELAN1300:00 04F3:3059 Touchpad"
        );
        for bad in [" ", "bad\tname", "bad\0name"] {
            assert_eq!(format_device_id(1, 2, bad), "1:2:_");
        }
        for (caps, fingers, expected) in [
            (&[Cap::Pointer][..], 3, "type:touchpad"),
            (&[Cap::Pointer][..], 0, "type:pointer"),
            (&[Cap::Keyboard][..], 0, "type:keyboard"),
            (&[Cap::Touch][..], 0, "type:touch"),
            (&[Cap::TabletTool][..], 0, "type:tablet"),
            (&[Cap::TabletPad][..], 0, "type:tablet_pad"),
            (&[Cap::Switch][..], 0, "type:switch"),
            (&[][..], 0, "type:unknown"),
        ] {
            assert_eq!(classify_type_key(caps, fingers), expected);
        }
        let cfg = |tap, nat, dwt| InputConfig {
            tap,
            natural_scroll: nat,
            dwt,
            ..InputConfig::default()
        };
        let mut rules = BTreeMap::from([("*".into(), cfg(None, Some(false), None))]);
        let (id, m) = select_rule(&rules, 1267, 12377, "Pad", "type:touchpad");
        assert_eq!(id, "1267:12377:Pad");
        assert_eq!(m.and_then(|c| c.natural_scroll), Some(false));
        rules.insert("type:touchpad".into(), cfg(Some(true), None, None));
        let (_, m) = select_rule(&rules, 1267, 12377, "Pad", "type:touchpad");
        assert_eq!(
            (m.and_then(|c| c.tap), m.and_then(|c| c.natural_scroll)),
            (Some(true), None)
        );
        rules.insert("1267:12377:Pad".into(), cfg(None, None, Some(true)));
        let (_, m) = select_rule(&rules, 1267, 12377, "Pad", "type:touchpad");
        assert_eq!(
            (m.and_then(|c| c.dwt), m.and_then(|c| c.tap)),
            (Some(true), None)
        );
    }
}
