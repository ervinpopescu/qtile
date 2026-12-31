use qtile_config::{Config, GeneralConfig, InputConfig};
use qtile_core::{
    Core, OutputSize,
    keys::{KeyAction, KeyMatcher},
};
use std::{collections::BTreeMap, error::Error, io, path::Path};

const FALLBACK_WIDTH: i32 = 800;
const FALLBACK_HEIGHT: i32 = 600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Headless,
    Nested,
    Drm,
}

type BuiltSession = (
    Vec<OutputSize>,
    Core,
    KeyMatcher<KeyAction>,
    GeneralConfig,
    BTreeMap<String, InputConfig>,
);

fn build_session(config: Config, root: Option<&Path>) -> Result<BuiltSession, String> {
    let screens = config.screens.clone();
    let inputs = config.inputs.clone();
    let prepared = qtile_wayland::reload::prepare(config, root)?;
    let core = Core::with_groups(prepared.screen, prepared.groups).ok_or_else(|| match root {
        Some(path) => format!("{}: invalid groups", path.display()),
        None => "invalid groups".to_owned(),
    })?;
    Ok((screens, core, prepared.keys, prepared.general, inputs))
}

pub fn run(backend: Backend, path: &Path) -> Result<(), Box<dyn Error>> {
    let fallback =
        OutputSize::new(FALLBACK_WIDTH, FALLBACK_HEIGHT).ok_or("invalid fallback screen")?;
    let (config, load_err) = qtile_config::load_or_default(path, fallback);
    let (screens, core, keys, general, inputs) = match load_err {
        Some(err) => {
            qtile_wayland::reload::log_startup_error(&err);
            build_session(config, None)?
        }
        None => match build_session(config, Some(path)) {
            Ok(built) => built,
            Err(err) => {
                qtile_wayland::reload::log_startup_error(&err);
                build_session(Config::safe_default(fallback), None)?
            }
        },
    };
    let config_path = path.to_path_buf();
    let ready = io::stdout().lock();
    match backend {
        Backend::Nested => {
            let primary = *screens.first().ok_or("missing screen")?;
            qtile_wayland::nested::run(primary, core, keys, general, config_path, ready)
        }
        Backend::Headless => {
            qtile_wayland::display::run(&screens, core, keys, general, config_path, ready)
        }
        Backend::Drm => {
            #[cfg(feature = "drm")]
            {
                qtile_wayland::drm::run(core, keys, general, inputs, config_path, ready)
            }
            #[cfg(not(feature = "drm"))]
            {
                let _ = (core, keys, general, inputs, config_path, ready);
                Err("DRM backend is not enabled in this build (rebuild with --features drm)".into())
            }
        }
    }
}
