use qtile_ipc::{Reply, Request, Selector, Status, call, server};
use std::ffi::{OsStr, OsString};
use std::iter::Peekable;
use std::num::NonZeroU64;
use std::{env, io, os::unix::net::UnixStream, path::Path, process::ExitCode, time::Duration};

type Selectors = Vec<(String, Option<Selector>)>;

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

// shortcut: -a stops only at known flags (swallows unknown flags, blocks literal -s/-o/-f/-a), switch to strict -- escaping in phase 2.
fn is_flag(arg: &OsStr) -> bool {
    matches!(
        arg.to_str(),
        Some("-s" | "--socket" | "-o" | "-f" | "-a" | "--")
    )
}

fn next_value<'a>(
    iter: &mut Peekable<std::slice::Iter<'a, OsString>>,
    msg: &str,
) -> io::Result<&'a OsStr> {
    iter.next()
        .filter(|v| !is_flag(v))
        .map(OsString::as_os_str)
        .ok_or_else(|| invalid(msg))
}

fn parse_object(
    obj: &OsStr,
    sel: Option<&OsStr>,
    has_prefix: bool,
) -> io::Result<Option<(String, Option<Selector>)>> {
    let name = obj.to_str().ok_or_else(|| invalid("invalid object"))?;
    let sel = sel
        .map(|s| s.to_str().ok_or_else(|| invalid("invalid selector")))
        .transpose()?;
    let parsed = match name {
        "root" if !has_prefix && sel.is_none() => return Ok(None),
        "root" => return Err(invalid("root takes no prefix or selector")),
        "core" if !has_prefix && sel.is_none() => None,
        "core" => return Err(invalid("core takes no prefix or selector")),
        "group" => sel.map(|s| Selector::Name(s.into())),
        "window" => sel
            .map(|s| {
                s.parse::<NonZeroU64>()
                    .map(|id| Selector::Unsigned(id.get()))
            })
            .transpose()
            .map_err(|_| invalid("window selector must be a positive integer"))?,
        "screen" => sel
            .map(|s| s.parse::<u64>().map(Selector::Unsigned))
            .transpose()
            .map_err(|_| invalid("selector must be an unsigned integer"))?,
        "layout" => sel.map(|s| {
            s.parse::<u64>()
                .map_or_else(|_| Selector::Name(s.into()), Selector::Unsigned)
        }),
        _ => return Err(invalid("unknown object")),
    };
    Ok(Some((name.into(), parsed)))
}

fn parse_args(argv: &[OsString]) -> io::Result<(Option<&Path>, Selectors, &str, Vec<String>)> {
    let (mut socket, mut selectors, mut function, mut args) = (None, Vec::new(), None, Vec::new());
    let mut saw_object = false;
    let mut iter = argv.iter().peekable();
    while let Some(flag) = iter.next() {
        match flag.to_str() {
            Some("-s" | "--socket") if socket.is_none() => {
                let path = next_value(&mut iter, "missing socket path")?;
                socket = Some(Path::new(path)).filter(|p| !p.as_os_str().is_empty());
                if socket.is_none() {
                    return Err(invalid("missing socket path"));
                }
            }
            Some("-o") => {
                let obj = next_value(&mut iter, "missing object name")?;
                let sel = iter.next_if(|s| !is_flag(s)).map(OsString::as_os_str);
                if let Some(entry) = parse_object(obj, sel, saw_object)? {
                    selectors.push(entry);
                }
                saw_object = true;
            }
            Some("-f") if function.is_none() => {
                function = Some(next_value(&mut iter, "missing function name")?);
            }
            Some("-a") if args.is_empty() => {
                while let Some(arg) = iter.next_if(|a| !is_flag(a)) {
                    let text = arg.to_str().ok_or_else(|| invalid("invalid argument"))?;
                    args.push(text.to_owned());
                }
                if args.is_empty() {
                    return Err(invalid("missing argument after -a"));
                }
                let _ = iter.next_if(|a| *a == "--");
            }
            _ => return Err(invalid("unexpected argument")),
        }
    }
    let msg = if selectors.is_empty() {
        "invalid root command"
    } else {
        "invalid command"
    };
    let name = function
        .ok_or_else(|| invalid("missing -f function"))?
        .to_str()
        .filter(|s| !s.is_empty() && *s != "eval")
        .ok_or_else(|| invalid(msg))?;
    if selectors.is_empty() && name == "subscribe" {
        return Err(invalid("use 'qtile-rs subscribe' to stream events"));
    }
    Ok((socket, selectors, name, args))
}

fn display_env(key: &str) -> io::Result<Option<String>> {
    match env::var_os(key).filter(|v| !v.is_empty()) {
        None => Ok(None),
        Some(val) => val
            .into_string()
            .map(Some)
            .map_err(|_| invalid("invalid display name")),
    }
}

pub fn run(argv: &[OsString]) -> io::Result<ExitCode> {
    let (socket, selectors, name, args) = parse_args(argv)?;
    let path = match socket {
        Some(path) => path.to_path_buf(),
        None => {
            let wayland = display_env("WAYLAND_DISPLAY")?;
            let x11 = if wayland.is_none() {
                display_env("DISPLAY")?
            } else {
                None
            };
            server::discover_socket(
                None,
                env::var_os("XDG_CACHE_HOME").as_deref(),
                env::var_os("HOME").as_deref(),
                wayland.as_deref(),
                x11.as_deref(),
            )?
        }
    };
    let is_root = selectors.is_empty();
    let request = Request(
        selectors,
        name.to_owned(),
        args.into_iter().map(Into::into).collect(),
        Default::default(),
        true,
    );
    let peer = UnixStream::connect(&path)?;
    let Reply(status, value) = call(&peer, &request, Duration::from_secs(10))?;
    if is_root && name == "status" && !value.is_string() {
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
