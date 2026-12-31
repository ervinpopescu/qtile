#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use qtile_config::{GestureKind, KeyAction, Modifier, parse, parse_file};
use std::{fs, time::SystemTime};

const BASE: &str = "group = [{ name = 'a' }]\nlayout = [{ type = 'max' }]\n";

#[test]
fn parses_swipe_pinch_and_drag_bindings() -> Result<(), String> {
    let text = format!(
        "{BASE}\
        [[swipe]]\n\
        fingers = 4\n\
        modifiers = ['super', 'ctrl']\n\
        start = {{ cmd = 'root.next_layout' }}\n\
        run = [{{ cmd = 'root.prev_layout' }}]\n\
        [[pinch]]\n\
        fingers = 2\n\
        run = [{{ spawn = ['true'] }}]\n\
        [[drag]]\n\
        bind = 'alt+Button1'\n\
        warp_pointer = true\n\
        start = {{ cmd = 'root.next_layout' }}\n\
        run = [{{ cmd = 'root.prev_layout' }}]\n"
    );
    let cfg = parse(&text)?;
    assert_eq!(cfg.gestures.len(), 3);

    let swipe = &cfg.gestures[0];
    assert_eq!(swipe.kind, GestureKind::Swipe);
    assert_eq!(swipe.fingers, Some(4));
    assert_eq!(swipe.button, None);
    assert_eq!(swipe.modifiers, [Modifier::Control, Modifier::Mod4]);
    assert!(!swipe.warp_pointer);
    assert!(matches!(
        swipe.start,
        Some(KeyAction::Command { ref name, .. }) if name == "next_layout"
    ));
    let (start, run) = swipe.build_actions()?;
    assert!(start.is_some());
    assert_eq!(run.len(), 1);

    let pinch = &cfg.gestures[1];
    assert_eq!(pinch.kind, GestureKind::Pinch);
    assert_eq!(pinch.fingers, Some(2));
    assert!(pinch.modifiers.is_empty());
    assert!(pinch.start.is_none());

    let drag = &cfg.gestures[2];
    assert_eq!(drag.kind, GestureKind::Drag);
    assert_eq!(drag.button, Some(0x110));
    assert_eq!(drag.modifiers, [Modifier::Mod1]);
    assert!(drag.warp_pointer);

    // Separate kinds may share fingers and modifiers; drag accepts modifiers field.
    let ok = format!(
        "{BASE}\
        [[swipe]]\nfingers = 3\nrun = [{{ cmd = 'root.next_layout' }}]\n\
        [[pinch]]\nfingers = 3\nrun = [{{ cmd = 'root.next_layout' }}]\n\
        [[drag]]\nbind = 'Button3'\nmodifiers = ['mod4']\nrun = [{{ cmd = 'root.next_layout' }}]\n"
    );
    let parsed = parse(&ok)?;
    assert_eq!(parsed.gestures[2].button, Some(0x111));
    assert_eq!(parsed.gestures[2].modifiers, [Modifier::Mod4]);
    Ok(())
}

#[test]
fn rejects_invalid_fingers_duplicates_and_unknown_keys_with_lines() {
    for (body, needle, line) in [
        (
            "[[swipe]]\nfingers = 2\nrun = [{ cmd = 'root.next_layout' }]\n",
            "3 or 4",
            "line 4",
        ),
        (
            "[[swipe]]\nfingers = 5\nrun = [{ cmd = 'root.next_layout' }]\n",
            "3 or 4",
            "line 4",
        ),
        (
            "[[pinch]]\nfingers = 1\nrun = [{ cmd = 'root.next_layout' }]\n",
            "2, 3, or 4",
            "line 4",
        ),
        (
            "[[pinch]]\nfingers = 5\nrun = [{ cmd = 'root.next_layout' }]\n",
            "2, 3, or 4",
            "line 4",
        ),
        (
            "[[swipe]]\nfingers = 4\nrun = [{ cmd = 'root.next_layout' }]\n\
            [[swipe]]\nfingers = 4\nrun = [{ cmd = 'root.prev_layout' }]\n",
            "duplicate swipe binding",
            "line 7",
        ),
        (
            "[[pinch]]\nfingers = 2\nmodifiers = ['ctrl']\nrun = [{ cmd = 'root.next_layout' }]\n\
            [[pinch]]\nfingers = 2\nmodifiers = ['control']\nrun = [{ cmd = 'root.prev_layout' }]\n",
            "duplicate pinch binding",
            "line 8",
        ),
        (
            "[[drag]]\nbind = 'ctrl+Button1'\nrun = [{ cmd = 'root.next_layout' }]\n\
            [[drag]]\nbind = 'Button1'\nmodifiers = ['control']\nrun = [{ cmd = 'root.prev_layout' }]\n",
            "duplicate drag binding",
            "line 7",
        ),
        (
            "[[swipe]]\nfingers = 3\nextra = true\nrun = [{ cmd = 'root.next_layout' }]\n",
            "extra",
            "line 5",
        ),
        (
            "[[drag]]\nbind = 'mod4+Button4'\nrun = [{ cmd = 'root.next_layout' }]\n",
            "unknown drag button",
            "line 4",
        ),
        (
            "[[swipe]]\nfingers = 3\n",
            "at least one of start or run",
            "line 3",
        ),
        (
            "[[swipe]]\nfingers = 3\nrun = []\n",
            "cannot be empty",
            "line 5",
        ),
        (
            "[[drag]]\nbind = 'mod4+Button1'\nmodifiers = ['super']\nrun = [{ cmd = 'root.next_layout' }]\n",
            "duplicate modifier",
            "line 5",
        ),
    ] {
        let err = parse(&format!("{BASE}{body}")).unwrap_err();
        assert!(
            err.contains(needle) && err.contains(line),
            "body={body:?}\nerr={err}"
        );
    }

    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "qtile-gestures-{}-{stamp}.toml",
        std::process::id()
    ));
    fs::write(
        &path,
        format!("{BASE}[[pinch]]\nfingers = 0\nrun = [{{ cmd = 'root.next_layout' }}]\n"),
    )
    .unwrap();
    let err = parse_file(&path).unwrap_err();
    let _ = fs::remove_file(&path);
    assert!(
        err.contains(&path.display().to_string())
            && err.contains("2, 3, or 4")
            && err.contains("line 4"),
        "{err}"
    );
}
