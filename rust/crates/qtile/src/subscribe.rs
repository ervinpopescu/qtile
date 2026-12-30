use qtile_ipc::events::{self, subscribe_stream};
use std::io::{self, Write};
use std::time::Duration;
use std::{env, ffi::OsString, os::unix::net::UnixStream, path::Path, process::ExitCode};

pub fn run(argv: &[OsString]) -> io::Result<ExitCode> {
    let invalid = |m: &str| io::Error::new(io::ErrorKind::InvalidInput, m);
    let (mut socket, mut events, mut iter) = (None, Vec::new(), argv.iter());
    while let Some(arg) = iter.next() {
        match arg.to_str() {
            Some("-s" | "--socket") if socket.is_none() => {
                let p = iter.next().ok_or_else(|| invalid("missing socket path"))?;
                if p.is_empty() || matches!(p.to_str(), Some("-s" | "--socket")) {
                    return Err(invalid("missing socket path"));
                }
                socket = Some(Path::new(p));
            }
            Some("-s" | "--socket") => return Err(invalid("unexpected argument")),
            Some(name) => events.push(events::parse_event_kind(name).map_err(|e| invalid(&e))?),
            None => return Err(invalid("invalid event name")),
        }
    }
    if events.is_empty() {
        return Err(invalid("subscribe requires at least one event name"));
    }
    let path = match socket {
        Some(p) => p.to_path_buf(),
        None => qtile_ipc::server::discover_socket(
            None,
            env::var_os("XDG_CACHE_HOME").as_deref(),
            env::var_os("HOME").as_deref(),
            env::var("WAYLAND_DISPLAY").ok().as_deref(),
            env::var("DISPLAY").ok().as_deref(),
        )?,
    };
    let stream = UnixStream::connect(&path)?;
    let sub = subscribe_stream(stream, &events, Duration::from_secs(10))?;
    let mut out = io::stdout().lock();
    for item in sub {
        let line = item?.to_json_line()?;
        match out.write_all(&line).and_then(|()| out.flush()) {
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => break,
            res => res?,
        }
    }
    Ok(ExitCode::SUCCESS)
}
