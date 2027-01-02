#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use qtile_config::{
    AccelProfile, ClickMethod, ScrollButton, ScrollButtonName, ScrollMethod, TapButtonMap,
    Transform, parse, parse_file,
};
use qtile_core::keys::KeyAction;
use std::{fs, path::Path, time::SystemTime};

const BASE: &str = "group = [{ name = 'a' }]\nlayout = [{ type = 'max' }]\n";

#[test]
fn parses_session_fixture_and_all_input_options() -> Result<(), String> {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/session.toml");
    let cfg = parse_file(&fixture)?;
    assert!(cfg.general.follow_mouse_focus && cfg.general.reconfigure_screens);
    assert!(!cfg.general.cursor_warp && !cfg.general.bring_front_click);
    assert_eq!(cfg.wayland.xcursor_theme.as_deref(), Some("default"));
    assert_eq!(cfg.wayland.xcursor_size.get(), 24);
    assert!(cfg.wayland.xwayland);
    assert_eq!(cfg.groups[0].screen_affinity, Some(0));
    assert_eq!(cfg.screen_configs[0].output.as_deref(), Some("eDP-1"));
    assert_eq!(cfg.screen_configs[0].scale, Some(1.0));
    assert_eq!(cfg.screen_configs[0].transform, Some(Transform::Normal));
    assert_eq!(cfg.idle_timers.len(), 1);
    assert_eq!(cfg.idle_timers[0].timeout.get(), 300);
    assert!(cfg.idle_timers[0].respect_inhibitors);
    assert_eq!(
        cfg.idle_timers[0].run,
        [KeyAction::Spawn {
            argv: vec!["swaylock".into()],
            when_layouts: vec![],
        }]
    );

    let full = format!(
        "{BASE}[input.\"1267:12377:ELAN:00 Touchpad\"]\n\
        accel_profile = 'flat'\nclick_method = 'clickfinger'\ndrag = true\n\
        drag_lock = false\ndwt = true\nleft_handed = false\nmiddle_emulation = true\n\
        natural_scroll = true\npointer_accel = -0.5\nscroll_button = 'Button8'\n\
        scroll_method = 'on_button_down'\ntap = true\ntap_button_map = 'lmr'\n\
        kb_layout = 'us,ro'\nkb_options = 'ctrl:nocaps'\nkb_variant = 'std'\n\
        kb_repeat_rate = 0\nkb_repeat_delay = 250\n\
        [input.'*']\nscroll_button = 276\n\
        [input.'type:touchpad']\nscroll_button = 'disable'\n"
    );
    let parsed = parse(&full)?;
    let exact = parsed
        .input_for("1267:12377:ELAN:00 Touchpad", "type:touchpad")
        .unwrap();
    assert_eq!(exact.accel_profile, Some(AccelProfile::Flat));
    assert_eq!(exact.click_method, Some(ClickMethod::Clickfinger));
    assert_eq!(exact.scroll_method, Some(ScrollMethod::OnButtonDown));
    assert_eq!(exact.tap_button_map, Some(TapButtonMap::Lmr));
    assert_eq!(
        exact.scroll_button,
        Some(ScrollButton::Name(ScrollButtonName::Button8))
    );
    assert_eq!(exact.scroll_button.unwrap().code(), 0x113);
    assert_eq!(exact.pointer_accel, Some(-0.5));
    assert_eq!(exact.kb_repeat_rate, 0);
    assert_eq!(exact.kb_repeat_delay.get(), 250);
    let by_type = parsed.input_for("1:2:other", "type:touchpad").unwrap();
    assert_eq!(by_type.scroll_button.unwrap().code(), 0);
    let wildcard = parsed.input_for("1:2:other", "type:pointer").unwrap();
    assert_eq!(wildcard.scroll_button, Some(ScrollButton::Code(276)));
    assert_eq!(wildcard.scroll_button.unwrap().code(), 276);
    Ok(())
}

#[test]
fn applies_input_rule_precedence_and_detects_xwayland_reload_diff() -> Result<(), String> {
    let cfg = parse(&format!(
        "{BASE}[input.'*']\ntap = false\n\
        [input.'type:touchpad']\ntap = true\n\
        [input.'1:2:My Pad']\ntap = false\nnatural_scroll = true\n"
    ))?;
    let exact = cfg.input_for("1:2:My Pad", "type:touchpad").unwrap();
    assert_eq!(exact.tap, Some(false));
    assert_eq!(exact.natural_scroll, Some(true));
    let kind = cfg.input_for("3:4:Other", "type:touchpad").unwrap();
    assert_eq!(kind.tap, Some(true));
    assert_eq!(kind.natural_scroll, None);
    let star = cfg.input_for("3:4:Other", "type:pointer").unwrap();
    assert_eq!(star.tap, Some(false));

    let same = parse(&format!("{BASE}[wayland]\nxwayland = true\n"))?;
    let changed = parse(&format!("{BASE}[wayland]\nxwayland = false\n"))?;
    assert!(!cfg.reload_diff(&same).xwayland_changed);
    assert!(same.reload_diff(&changed).xwayland_changed);
    Ok(())
}

#[test]
fn rejects_invalid_values_and_unknown_keys_with_location() {
    let cases = [
        ("[input.'type:pointer']", "pointer_accel", "1.1"),
        ("[input.'type:pointer']", "pointer_accel", "-1.1"),
        ("[input.'type:pointer']", "pointer_accel", "nan"),
        ("[input.'type:pointer']", "pointer_accel", "inf"),
        ("[input.'type:pointer']", "scroll_button", "'Button4'"),
        ("[input.'type:keyboard']", "kb_repeat_delay", "0"),
        ("[input.'type:keyboard']", "kb_repeat_delay", "-5"),
        ("[input.'type:keyboard']", "kb_repeat_rate", "-1"),
        ("[input.'type:touchpad']", "bogus_opt", "true"),
        ("[wayland]", "xcursor_theme", "''"),
        ("[wayland]", "xcursor_theme", "'   '"),
        ("[wayland]", "xcursor_size", "0"),
        ("[wayland]", "xcursor_size", "-1"),
        ("[wayland]", "extra_flag", "true"),
        ("[general]", "typo_flag", "false"),
        ("[[screen]]", "scale", "0.0"),
        ("[[screen]]", "scale", "-1.0"),
        ("[[screen]]", "scale", "nan"),
        ("[[screen]]", "scale", "inf"),
        ("[[screen]]", "transform", "'diagonal'"),
        ("[[screen]]", "width", "800"),
        ("[[idle_timer]]", "timeout", "0"),
        ("[[idle_timer]]", "timeout", "-10"),
    ];
    for (section, key, value) in cases {
        let text = format!("{BASE}{section}\n{key} = {value}\n");
        let err = parse(&text).unwrap_err();
        assert!(
            err.contains(key) && err.contains("line 4"),
            "{section} {key}={value}: {err}"
        );
    }
    let bad_rule = format!("{BASE}[input.'type:bogus']\ntap = true\n");
    assert!(parse(&bad_rule).unwrap_err().contains("invalid input rule"));
    let no_action = format!("{BASE}[[idle_timer]]\ntimeout = 10\n");
    assert!(parse(&no_action).unwrap_err().contains("run or resume"));
    let no_screens = parse(BASE).unwrap();
    assert!(
        no_screens
            .validate_session()
            .unwrap_err()
            .contains("expected at least one configured screen")
    );
    let two_screens = parse(&format!(
        "{BASE}[[screen]]\nwidth = 800\nheight = 600\n\
        [[screen]]\nwidth = 1024\nheight = 768\n"
    ))
    .unwrap();
    assert_eq!(
        two_screens.validate_session().unwrap().dimensions(),
        (800, 600)
    );
    let mixed_screens = parse(&format!(
        "{BASE}[[screen]]\noutput = 'eDP-1'\nmode = '1920x1080@60'\n\
        [[screen]]\nwidth = 800\nheight = 600\n"
    ))
    .unwrap();
    assert_eq!(mixed_screens.screen_configs.len(), 2);
    assert_eq!(mixed_screens.screens.len(), 1);
    assert!(
        mixed_screens
            .validate_session()
            .unwrap_err()
            .contains("width and height")
    );

    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path =
        std::env::temp_dir().join(format!("qtile-phase2-{}-{stamp}.toml", std::process::id()));
    fs::write(
        &path,
        format!("{BASE}[input.'type:touchpad']\nunknown_field = 1\n"),
    )
    .unwrap();
    let err = parse_file(&path).unwrap_err();
    let _ = fs::remove_file(&path);
    assert!(
        err.contains(&path.display().to_string())
            && err.contains("unknown_field")
            && err.contains("line 4"),
        "{err}"
    );
}
