#![forbid(unsafe_code)]

use std::{env, fs, path::Path, process::ExitCode};

fn check(path: &Path) -> Result<(), String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    qtile_config::parse(&text).map(|_| ())
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [cmd, flag, file] if cmd == "check" && flag == "--config" => {
            let path = Path::new(file);
            match check(path) {
                Ok(()) => return ExitCode::SUCCESS,
                Err(error) => eprintln!("{}: {error}", path.display()),
            }
        }
        _ => eprintln!("usage: qtile-rs check --config FILE"),
    }
    ExitCode::from(2)
}
