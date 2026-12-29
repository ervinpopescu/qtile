use qtile_ipc::{Reply, Request, Status, call};
use std::{
    ffi::OsStr, io, os::unix::net::UnixStream, path::Path, process::ExitCode, time::Duration,
};

pub fn run(path: &Path, name: &OsStr) -> io::Result<ExitCode> {
    let name = name
        .to_str()
        .filter(|s| !s.is_empty() && *s != "eval")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid root command"))?;
    let request = Request(vec![], name.into(), vec![], Default::default(), true);
    let peer = UnixStream::connect(path)?;
    let Reply(status, value) = call(&peer, &request, Duration::from_secs(10))?;
    if name == "status" && !value.is_string() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a string status",
        ));
    }
    let text = value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned);
    if status == Status::Success {
        println!("{text}");
    } else {
        eprintln!("{text}");
    }
    Ok(ExitCode::from(u8::from(status)))
}
