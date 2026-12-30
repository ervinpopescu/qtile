#![forbid(unsafe_code)]

mod cmd_obj;
#[cfg(all(target_os = "linux", feature = "wayland"))]
mod start;
mod subscribe;

use std::{env, path::Path, process::ExitCode};

fn config(path: &Path) -> Result<qtile_config::Config, String> {
    qtile_config::parse_file(path)
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [cmd] if cmd == "check" => {
            match qtile_config::default_config_path(
                env::var_os("XDG_CONFIG_HOME").as_deref(),
                env::var_os("HOME").as_deref(),
            ) {
                Some(path) => match config(&path) {
                    Ok(_) => return ExitCode::SUCCESS,
                    Err(error) => eprintln!("{error}"),
                },
                None => eprintln!("could not determine default config path"),
            }
        }
        [cmd, flag, file] if cmd == "check" && flag == "--config" => {
            let path = Path::new(file);
            match config(path) {
                Ok(_) => return ExitCode::SUCCESS,
                Err(error) => eprintln!("{error}"),
            }
        }
        #[cfg(all(target_os = "linux", feature = "wayland"))]
        [cmd, backend, mode, flag, file]
            if cmd == "start"
                && backend == "--backend"
                && (mode == "headless" || mode == "nested")
                && flag == "--config" =>
        {
            match start::run(mode == "nested", Path::new(file)) {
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
        _ => {
            eprintln!(
                "usage: qtile-rs check [--config FILE] | cmd-obj [-s PATH] [-o OBJECT [SELECTOR]]... -f NAME [-a ARG ...] | subscribe [-s PATH | --socket PATH] EVENT ..."
            );
            #[cfg(all(target_os = "linux", feature = "wayland"))]
            eprintln!("       qtile-rs start --backend headless|nested --config FILE");
        }
    }
    ExitCode::from(2)
}
