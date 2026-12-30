use qtile_config::{Config, GeneralConfig};
use qtile_core::{
    Core, OutputSize,
    keys::{KeyAction, KeyMatcher},
};
use std::{error::Error, io, path::Path};

const FALLBACK_WIDTH: i32 = 800;
const FALLBACK_HEIGHT: i32 = 600;

fn build_session(
    config: Config,
    root: Option<&Path>,
) -> Result<(Vec<OutputSize>, Core, KeyMatcher<KeyAction>, GeneralConfig), String> {
    let screens = config.screens.clone();
    let prepared = qtile_wayland::reload::prepare(config, root)?;
    let core = Core::with_groups(prepared.screen, prepared.groups).ok_or_else(|| match root {
        Some(path) => format!("{}: invalid groups", path.display()),
        None => "invalid groups".to_owned(),
    })?;
    Ok((screens, core, prepared.keys, prepared.general))
}

pub fn run(nested: bool, path: &Path) -> Result<(), Box<dyn Error>> {
    let fallback =
        OutputSize::new(FALLBACK_WIDTH, FALLBACK_HEIGHT).ok_or("invalid fallback screen")?;
    let (config, load_err) = qtile_config::load_or_default(path, fallback);
    let (screens, core, keys, general) = match load_err {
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
    if nested {
        let primary = *screens.first().ok_or("missing screen")?;
        qtile_wayland::nested::run(primary, core, keys, general, config_path, ready)
    } else {
        qtile_wayland::display::run(&screens, core, keys, general, config_path, ready)
    }
}
