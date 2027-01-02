use qtile_config::{Config, GeneralConfig, IdleTimerConfig, InputConfig, WaylandConfig};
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

type SessionBundle = (
    Vec<OutputSize>,
    Core,
    KeyMatcher<KeyAction>,
    Vec<qtile_wayland::reload::RuntimeGesture>,
    GeneralConfig,
    BTreeMap<String, InputConfig>,
    WaylandConfig,
    Vec<IdleTimerConfig>,
);

fn build_session(config: Config, root: Option<&Path>) -> Result<SessionBundle, String> {
    let screens = config.screens.clone();
    let prepared = qtile_wayland::reload::prepare(config, root)?;
    let core = Core::with_groups(prepared.screen, prepared.groups).ok_or_else(|| match root {
        Some(path) => format!("{}: invalid groups", path.display()),
        None => "invalid groups".to_owned(),
    })?;
    Ok((
        screens,
        core,
        prepared.keys,
        prepared.gestures,
        prepared.general,
        prepared.inputs,
        prepared.wayland,
        prepared.idle_timers,
    ))
}

fn load_session(
    path: &Path,
    fallback: OutputSize,
) -> Result<(SessionBundle, Option<String>), String> {
    let (config, load_err) = qtile_config::load_or_default(path, fallback);
    if let Some(err) = load_err {
        return Ok((build_session(config, None)?, Some(err)));
    }
    match build_session(config, Some(path)) {
        Ok(built) => Ok((built, None)),
        Err(err) => Ok((
            build_session(Config::safe_default(fallback), None)?,
            Some(err),
        )),
    }
}

pub fn run(backend: Backend, path: &Path) -> Result<(), Box<dyn Error>> {
    let fallback =
        OutputSize::new(FALLBACK_WIDTH, FALLBACK_HEIGHT).ok_or("invalid fallback screen")?;
    let ((screens, core, keys, gestures, general, inputs, wayland, idle_timers), startup_err) =
        load_session(path, fallback)?;
    if let Some(err) = startup_err {
        qtile_wayland::reload::log_startup_error(&err);
    }
    let config_path = path.to_path_buf();
    let ready = io::stdout().lock();
    match backend {
        Backend::Nested => {
            let primary = *screens.first().ok_or("missing screen")?;
            qtile_wayland::nested::run(
                primary,
                core,
                keys,
                gestures,
                general,
                inputs,
                wayland,
                idle_timers,
                config_path,
                ready,
            )
        }
        Backend::Headless => qtile_wayland::display::run(
            &screens,
            core,
            keys,
            gestures,
            general,
            wayland,
            inputs,
            idle_timers,
            config_path,
            ready,
        ),
        Backend::Drm => {
            #[cfg(feature = "drm")]
            {
                qtile_wayland::drm::run(
                    core,
                    keys,
                    gestures,
                    general,
                    inputs,
                    wayland,
                    idle_timers,
                    config_path,
                    ready,
                )
            }
            #[cfg(not(feature = "drm"))]
            {
                let _ = (
                    core,
                    keys,
                    gestures,
                    general,
                    inputs,
                    wayland,
                    idle_timers,
                    config_path,
                    ready,
                );
                Err("DRM backend is not enabled in this build (rebuild with --features drm)".into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn invalid_config_falls_back_to_safe_default_xwayland_true() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bad.toml");
        // Valid TOML with xwayland = false, but fails validate_keys on the unknown XKB symbol.
        fs::write(
            &path,
            "[[screen]]\nwidth = 800\nheight = 600\n\
             [[group]]\nname = \"a\"\n\
             [[layout]]\ntype = \"max\"\n\
             [wayland]\nxwayland = false\n\
             [[key]]\nbind = \"mod4+NotARealKey\"\nrun = [{ cmd = \"root.next_layout\" }]\n",
        )?;
        let fallback =
            OutputSize::new(FALLBACK_WIDTH, FALLBACK_HEIGHT).ok_or("invalid fallback screen")?;
        let ((_, _, _, _, _, _, wayland, _), err) = load_session(&path, fallback)?;
        assert!(err.is_some());
        assert!(wayland.xwayland);
        Ok(())
    }
}
