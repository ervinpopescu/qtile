use qtile_core::{
    Backend, BackendError, Capabilities, Effect, OutputId, OutputInfo, OutputSize, Rect,
    ReserveSource, Struts, WindowId, WindowMeta, layout::Placement,
};
use std::{collections::BTreeMap, marker::PhantomData};

type Result<T = ()> = std::result::Result<T, &'static str>;

fn r(x: i32, y: i32, w: i32, h: i32) -> Result<Rect> {
    let size = OutputSize::new(w, h).ok_or("size")?;
    Ok(Rect { x, y, size })
}

fn s(left: u32, right: u32, top: u32, bottom: u32) -> Struts {
    Struts {
        left,
        right,
        top,
        bottom,
    }
}

fn out(id: u64, port: &str, [make, model, serial]: [Option<&str>; 3], rect: Rect) -> OutputInfo {
    OutputInfo {
        id: OutputId(id),
        port: Some(port.into()),
        make: make.map(str::to_owned),
        model: model.map(str::to_owned),
        serial: serial.map(str::to_owned),
        rect,
        reserved: Struts::default(),
    }
}

struct FakeBackend {
    name: &'static str,
    display: &'static str,
    caps: Capabilities,
    outputs: Vec<OutputInfo>,
    fail_on: Option<WindowId>,
    applied: Vec<String>,
    _local: PhantomData<*const ()>, // Proves `Backend` requires neither `Send` nor `Sync`.
}

impl Backend for FakeBackend {
    fn name(&self) -> &'static str {
        self.name
    }
    fn display_name(&self) -> &str {
        self.display
    }
    fn capabilities(&self) -> Capabilities {
        self.caps
    }
    fn outputs(&self) -> Vec<OutputInfo> {
        self.outputs.clone()
    }
    fn apply(&mut self, effect: &Effect) -> std::result::Result<(), BackendError> {
        match effect {
            Effect::Focus(Some(id)) | Effect::Hide(id) | Effect::Raise(id)
                if self.fail_on == Some(*id) =>
            {
                Err(BackendError::MissingWindow(*id))
            }
            Effect::Show(_, _) | Effect::Place(_, _) => Err(BackendError::Unsupported),
            _ => {
                self.applied.push(format!("{effect:?}"));
                Ok(())
            }
        }
    }
}

#[test]
fn rect_inset_handles_negative_origins_oversized_struts_and_i32_bounds() -> Result {
    let cases = [
        (
            r(-1920, -1080, 1920, 1080)?,
            s(10, 20, 30, 40),
            r(-1910, -1050, 1890, 1010)?,
        ),
        (
            r(-1920, -1080, 1920, 1080)?,
            s(u32::MAX, u32::MAX, 1080, 500),
            r(-1, -1, 1, 1)?,
        ),
        (
            r(i32::MIN, i32::MIN, 800, 600)?,
            s(16, 0, 24, 0),
            r(i32::MIN + 16, i32::MIN + 24, 784, 576)?,
        ),
        (
            r(i32::MAX, i32::MAX, 100, 100)?,
            s(u32::MAX, 0, 50, u32::MAX),
            r(i32::MAX, i32::MAX, 1, 1)?,
        ),
    ];
    for (base, st, expected) in cases {
        assert_eq!(base.inset(st), expected);
    }
    let sum = s(u32::MAX - 2, 4, 10, 20).saturating_add(s(10, 6, u32::MAX, 5));
    assert_eq!(sum, s(u32::MAX, 10, u32::MAX, 25));
    let reserves = BTreeMap::from([
        (ReserveSource::LayerShell, s(0, 0, 30, 0)),
        (ReserveSource::Os, s(0, 0, 0, 48)),
        (ReserveSource::Bar, s(12, 0, 0, 0)),
    ]);
    assert_eq!(reserves.len(), 3);
    Ok(())
}

#[test]
fn output_identity_ignores_rect_and_reserves_and_handles_none_metadata() -> Result {
    let a = out(
        1,
        "eDP-1",
        [Some("Acme"), Some("Panel"), Some("001")],
        r(0, 0, 1920, 1080)?,
    );
    let moved = OutputInfo {
        id: OutputId(9),
        rect: r(-1920, 120, 1280, 720)?,
        reserved: s(0, 0, 32, 0),
        ..a.clone()
    };
    assert_ne!(a, moved);
    assert!(a.same_hardware(&moved) && a.identity_key() == moved.identity_key());
    assert!(!a.same_hardware(&OutputInfo {
        port: Some("DP-1".into()),
        ..a.clone()
    }));
    let mac_a = out(1, "display-1", [None; 3], a.rect);
    let mac_b = OutputInfo {
        id: OutputId(2),
        rect: moved.rect,
        ..mac_a.clone()
    };
    assert!(mac_a.same_hardware(&mac_b) && !mac_a.same_hardware(&a));
    let anon_a = OutputInfo {
        port: None,
        ..mac_a.clone()
    };
    let anon_b = OutputInfo {
        id: OutputId(2),
        ..anon_a.clone()
    };
    let anon_moved = OutputInfo {
        rect: moved.rect,
        ..anon_a.clone()
    };
    assert!(anon_a.identity_key().is_none() && anon_b.identity_key().is_none());
    assert!(!anon_a.same_hardware(&anon_b));
    assert!(!anon_a.same_hardware(&mac_a));
    assert!(anon_a.same_hardware(&anon_moved) && anon_a != anon_moved);
    Ok(())
}

#[test]
fn fake_wayland_and_macos_backends_continue_after_effect_errors() -> Result {
    let rect = r(0, 0, 1920, 1080)?;
    let wl_caps = Capabilities {
        supports_restart: false,
        owns_clients: true,
        borders: true,
        ..Capabilities::default()
    };
    let mk = |name, display, caps, o| FakeBackend {
        name,
        display,
        caps,
        outputs: vec![o],
        fail_on: Some(WindowId(2)),
        applied: vec![],
        _local: PhantomData,
    };
    let mut wl = mk(
        "wayland",
        "wayland-0",
        wl_caps,
        out(1, "eDP-1", [None; 3], rect),
    );
    let mut mac = mk(
        "macos",
        "macOS",
        Capabilities::default(),
        out(10, "display-1", [None; 3], rect),
    );
    assert!(wl.capabilities().owns_clients && !wl.capabilities().supports_restart);
    assert_eq!((mac.name(), mac.display_name()), ("macos", "macOS"));
    let mc = mac.capabilities();
    assert!(
        !(mc.owns_clients
            || mc.borders
            || mc.wallpaper
            || mc.pointer_grab
            || mc.clear_focus
            || mc.workspace_export)
    );
    assert_eq!((wl.outputs().len(), mac.outputs().len()), (1, 1));
    let batch = [
        Effect::Raise(WindowId(1)),
        Effect::Hide(WindowId(2)),
        Effect::Place(
            WindowId(1),
            Placement {
                x: 0,
                y: 0,
                border: 0,
                size: rect.size,
            },
        ),
        Effect::Focus(Some(WindowId(3))),
        Effect::ReloadConfig,
    ];
    for backend in [&mut wl, &mut mac] {
        let errs: Vec<_> = batch
            .iter()
            .filter_map(|e| (&mut *backend as &mut dyn Backend).apply(e).err())
            .collect();
        assert_eq!(
            errs,
            [
                BackendError::MissingWindow(WindowId(2)),
                BackendError::Unsupported,
            ]
        );
    }
    assert_eq!(
        wl.applied,
        [
            "Raise(WindowId(1))",
            "Focus(Some(WindowId(3)))",
            "ReloadConfig"
        ]
    );
    assert_eq!(mac.applied, wl.applied);
    let meta = WindowMeta {
        title: Some("term".into()),
        parent: Some(WindowId(1)),
        ..WindowMeta::default()
    };
    assert_eq!(meta.app_id, None);
    assert_eq!(
        BackendError::Unsupported.to_string(),
        "unsupported backend effect"
    );
    assert_eq!(
        BackendError::MissingOutput(OutputId(7)).to_string(),
        "missing output 7"
    );
    Ok(())
}
