#![forbid(unsafe_code)]

mod cmd_obj;
mod events;
#[cfg(all(target_os = "linux", feature = "wayland"))]
mod start;
mod subscribe;

use std::{env, path::Path, process::ExitCode};

/// Validate a config file offline using the portable checks shared with `start` and `reload`.
///
/// `qtile_config::parse_file` checks the portable keysym subset and rejects
/// duplicate aliases on all targets. Linux builds with the `wayland` feature
/// also verify and canonicalize keysyms against `libxkbcommon` via
/// `qtile_wayland::reload::validate_keys`; portable builds skip that pass so
/// `qtile-config` stays free of Smithay and `libxkbcommon`.
fn check_config(path: &Path) -> Result<(), String> {
    let cfg = qtile_config::parse_file(path)?;
    cfg.validate_session()
        .map_err(|err| format!("{}: {err}", path.display()))?;
    #[cfg(all(target_os = "linux", feature = "wayland"))]
    qtile_wayland::reload::validate_keys(&cfg.keys, Some(path))?;
    #[cfg(not(all(target_os = "linux", feature = "wayland")))]
    for binding in &cfg.keys {
        binding
            .build()
            .map_err(|err| binding.format_error(&err, Some(path)))?;
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [cmd] if cmd == "check" => {
            match qtile_config::default_config_path(
                env::var_os("XDG_CONFIG_HOME").as_deref(),
                env::var_os("HOME").as_deref(),
            ) {
                Some(path) => match check_config(&path) {
                    Ok(_) => return ExitCode::SUCCESS,
                    Err(error) => eprintln!("{error}"),
                },
                None => eprintln!("could not determine default config path"),
            }
        }
        [cmd, flag, file] if cmd == "check" && flag == "--config" => {
            let path = Path::new(file);
            match check_config(path) {
                Ok(_) => return ExitCode::SUCCESS,
                Err(error) => eprintln!("{error}"),
            }
        }
        #[cfg(all(target_os = "linux", feature = "wayland"))]
        [cmd, backend, mode, flag, file]
            if cmd == "start"
                && backend == "--backend"
                && matches!(mode.to_str(), Some("headless" | "nested" | "drm"))
                && flag == "--config" =>
        {
            let kind = match mode.to_str() {
                Some("nested") => start::Backend::Nested,
                Some("drm") => start::Backend::Drm,
                _ => start::Backend::Headless,
            };
            match start::run(kind, Path::new(file)) {
                Ok(()) => return ExitCode::SUCCESS,
                Err(error) => eprintln!("start: {error}"),
            }
        }
        [cmd, rest @ ..] if cmd == "cmd-obj" => match cmd_obj::run(rest) {
            Ok(code) => return code,
            Err(error) => eprintln!("cmd-obj: {error}"),
        },
        [cmd, rest @ ..] if cmd == "subscribe" => match subscribe::run(rest) {
            Ok(code) => return code,
            Err(error) => eprintln!("subscribe: {error}"),
        },
        [cmd, rest @ ..] if cmd == "events" => match events::run(rest) {
            Ok(code) => return code,
            Err(error) => eprintln!("events: {error}"),
        },
        _ => {
            eprintln!(
                "usage: qtile-rs check [--config FILE] | cmd-obj [-s PATH] [-o OBJECT [SELECTOR]]... -f NAME [-a ARG ...] | subscribe [-s PATH | --socket PATH] EVENT ... | events [-s PATH | --socket PATH] [EVENT ...]"
            );
            #[cfg(all(target_os = "linux", feature = "wayland"))]
            eprintln!("       qtile-rs start --backend headless|nested|drm --config FILE");
        }
    }
    ExitCode::from(2)
}
