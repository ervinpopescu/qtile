#![forbid(unsafe_code)]

mod cmd_obj;
#[cfg(all(target_os = "linux", feature = "wayland"))]
mod start;

use std::{env, fs, path::Path, process::ExitCode};

fn config(path: &Path) -> Result<qtile_config::Config, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    qtile_config::parse(&text)
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [cmd, flag, file] if cmd == "check" && flag == "--config" => {
            let path = Path::new(file);
            match config(path) {
                Ok(_) => return ExitCode::SUCCESS,
                Err(error) => eprintln!("{}: {error}", path.display()),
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
        [cmd, socket, path, object, root, function, name]
            if cmd == "cmd-obj"
                && socket == "-s"
                && object == "-o"
                && root == "root"
                && function == "-f" =>
        {
            match cmd_obj::run(Path::new(path), name) {
                Ok(code) => return code,
                Err(error) => eprintln!("cmd-obj: {error}"),
            }
        }
        _ => {
            eprintln!("usage: qtile-rs check --config FILE | cmd-obj -s PATH -o root -f NAME");
            #[cfg(all(target_os = "linux", feature = "wayland"))]
            eprintln!("       qtile-rs start --backend headless|nested --config FILE");
        }
    }
    ExitCode::from(2)
}
